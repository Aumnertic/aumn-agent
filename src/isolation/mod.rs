//! Linux multi-instance isolation baseline enforcement and provisioning.
//!
//! When a host registers instances in the `aumn-agents` supplementary group:
//! 1. Each instance refuses to run as `root`, refuses to use `aumn-agents` as primary group,
//!    requires `aumn-agents` in its live `getgroups()` set, and refuses to hold root-equivalent
//!    groups (`docker`, `lxd`, `incus`, `libvirt`, `disk`).
//! 2. `PR_SET_NO_NEW_PRIVS` is applied on daemon startup so no subprocess tree (including
//!    `danger-full-access` coding agents, MCP servers, or hooks) can escalate via `sudo`/`su`/`pkexec`.
//! 3. The daemon enforces `g:<isolation_gid>:---` POSIX ACL on its own home directory and
//!    `extra_private_roots`, and verifies via `faccessat(X_OK, AT_EACCESS)` that no peer
//!    instance's home directory is traversable.
//! 4. On single-instance hosts without the `aumn-agents` group (or an empty group), isolation
//!    enforcement stays inactive while still applying `NO_NEW_PRIVS` (unless setuid `bwrap` is detected).

#[cfg(target_os = "linux")]
pub mod acl;
#[cfg(target_os = "linux")]
pub mod instance;
#[cfg(target_os = "linux")]
pub mod peers;
#[cfg(target_os = "linux")]
pub mod privs;

use std::path::PathBuf;
use std::sync::Arc;

use crate::config::{AgentConfig, IsolationConfig};

#[derive(Debug, Clone)]
pub struct IsolationState {
    pub active: bool,
    pub group_name: String,
    pub group_gid: Option<u32>,
    pub no_new_privs: bool,
    pub own_roots: Vec<PathBuf>,
    pub isolated_peer_homes: Arc<[PathBuf]>,
}

impl Default for IsolationState {
    fn default() -> Self {
        Self {
            active: false,
            group_name: "aumn-agents".to_string(),
            group_gid: None,
            no_new_privs: false,
            own_roots: Vec::new(),
            isolated_peer_homes: Arc::from([]),
        }
    }
}

#[derive(Debug, Clone)]
pub struct IsolationDiagnosis {
    pub supported_os: bool,
    pub active: bool,
    pub group_name: String,
    pub group_gid: Option<u32>,
    pub member_count: usize,
    pub no_new_privs: bool,
    pub setuid_bwrap: Option<PathBuf>,
    /// `(label, result, fix_hint)` items for `aumn-agent doctor`.
    pub checks: Vec<(String, std::result::Result<String, String>, String)>,
    /// Informational hint when inactive on a host that appears to have other users/instances.
    pub inactive_hint: Option<String>,
}

#[cfg(not(target_os = "linux"))]
impl IsolationState {
    pub fn preflight(cfg: &AgentConfig) -> Result<Self> {
        Ok(Self {
            group_name: cfg.isolation.group.clone(),
            ..Self::default()
        })
    }

    pub fn recheck(&self) -> Result<Vec<String>> {
        Ok(Vec::new())
    }

    pub fn diagnose(cfg: &AgentConfig) -> IsolationDiagnosis {
        IsolationDiagnosis {
            supported_os: false,
            active: false,
            group_name: cfg.isolation.group.clone(),
            group_gid: None,
            member_count: 0,
            no_new_privs: false,
            setuid_bwrap: None,
            checks: Vec::new(),
            inactive_hint: Some("当前平台非 Linux，多实例 POSIX ACL 隔离未启用".into()),
        }
    }
}

#[cfg(target_os = "linux")]
mod linux_impl {
    use std::collections::BTreeSet;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use anyhow::{Context, Result, bail, ensure};
    use tracing::warn;

    use super::{
        AgentConfig, IsolationConfig, IsolationDiagnosis, IsolationState, acl, peers, privs,
    };
    use peers::{SystemGroup, SystemUser};

    /// Trait abstracting host queries so the full preflight decision matrix can be unit-tested
    /// without root or mutating `/etc/passwd` / `/etc/group`.
    pub trait IsolationEnv {
        fn euid(&self) -> u32;
        fn egid(&self) -> u32;
        fn current_user(&self, uid: u32) -> Result<Option<SystemUser>>;
        fn process_gids(&self) -> Result<BTreeSet<u32>>;
        fn lookup_group(&self, name: &str) -> Result<Option<SystemGroup>>;
        fn group_members(&self, group: &SystemGroup) -> Result<Vec<SystemUser>>;
        fn setuid_bwrap(&self) -> Option<PathBuf>;
        fn apply_no_new_privs(&self) -> Result<()>;
        fn get_no_new_privs(&self) -> Result<bool>;
        fn ensure_deny_acl(&self, dir: &Path, gid: u32) -> Result<acl::EnsureAclOutcome>;
        fn can_traverse(&self, dir: &Path) -> Result<bool>;
    }

    pub struct RealIsolationEnv;

    impl IsolationEnv for RealIsolationEnv {
        fn euid(&self) -> u32 {
            privs::current_euid()
        }
        fn egid(&self) -> u32 {
            privs::current_egid()
        }
        fn current_user(&self, uid: u32) -> Result<Option<SystemUser>> {
            peers::lookup_user_by_uid(uid)
        }
        fn process_gids(&self) -> Result<BTreeSet<u32>> {
            peers::current_process_gids()
        }
        fn lookup_group(&self, name: &str) -> Result<Option<SystemGroup>> {
            peers::lookup_group_by_name(name)
        }
        fn group_members(&self, group: &SystemGroup) -> Result<Vec<SystemUser>> {
            peers::list_group_member_users(group)
        }
        fn setuid_bwrap(&self) -> Option<PathBuf> {
            privs::detect_setuid_bubblewrap()
        }
        fn apply_no_new_privs(&self) -> Result<()> {
            privs::set_no_new_privs()
        }
        fn get_no_new_privs(&self) -> Result<bool> {
            privs::get_no_new_privs()
        }
        fn ensure_deny_acl(&self, dir: &Path, gid: u32) -> Result<acl::EnsureAclOutcome> {
            acl::ensure_group_deny_acl(dir, gid)
        }
        fn can_traverse(&self, dir: &Path) -> Result<bool> {
            peers::process_can_traverse(dir)
        }
    }

    pub fn preflight_with_env(
        iso: &IsolationConfig,
        env: &dyn IsolationEnv,
        mutate_process: bool,
    ) -> Result<IsolationState> {
        let group_name = iso.group.trim().to_string();
        let group_opt = if group_name.is_empty() {
            None
        } else {
            env.lookup_group(&group_name)?
        };
        let members = match &group_opt {
            Some(g) => env.group_members(g)?,
            None => Vec::new(),
        };
        let euid = env.euid();
        let egid = env.egid();
        let proc_gids = env.process_gids()?;
        let me = env.current_user(euid)?;

        let has_members = !members.is_empty();
        let is_listed_member = group_opt.as_ref().is_some_and(|g| {
            egid == g.gid
                || proc_gids.contains(&g.gid)
                || members.iter().any(|u| u.uid == euid)
        });

        let setuid_bwrap = env.setuid_bwrap();

        if !has_members && !is_listed_member {
            // Single-instance / legacy deployment mode: inactive.
            if euid == 0 {
                warn!("aumn-agent serve is running as root (UID 0); running under a dedicated non-privileged user is strongly recommended");
            }
            let mut nnp = env.get_no_new_privs().unwrap_or(false);
            if mutate_process && !nnp {
                if let Some(bwrap) = &setuid_bwrap {
                    warn!(
                        bwrap = %bwrap.display(),
                        "skipping PR_SET_NO_NEW_PRIVS in single-instance mode because bubblewrap is setuid-root; enable unprivileged user namespaces for full privilege hardening"
                    );
                } else {
                    env.apply_no_new_privs()?;
                    nnp = true;
                }
            }
            return Ok(IsolationState {
                active: false,
                group_name,
                group_gid: group_opt.map(|g| g.gid),
                no_new_privs: nnp,
                own_roots: Vec::new(),
                isolated_peer_homes: Arc::from([]),
            });
        }

        let group = group_opt.expect("group must exist when members or membership is non-empty");

        // Unregistered account running on a host where `aumn-agents` already has registered members!
        if !is_listed_member {
            let who = me
                .as_ref()
                .map_or_else(|| format!("UID {euid}"), |u| u.name.clone());
            bail!(
                "当前主机已启用 `{}` 多实例隔离（已有 {} 个登记实例），但当前账号 `{who}` 未登记入组。请由管理员执行 `sudo aumn-agent instance add {who}` 后再启动。",
                group.name,
                members.len()
            );
        }

        // C1: Never run as root when multi-instance isolation is active.
        ensure!(
            euid != 0,
            "多实例隔离已启用：禁止以 root (UID 0) 运行 `aumn-agent serve`，否则 POSIX ACL 家目录隔离将完全失效"
        );

        // Setuid bubblewrap conflicts with NO_NEW_PRIVS in active isolation mode.
        if let Some(bwrap) = &setuid_bwrap {
            bail!(
                "多实例隔离要求启用 `PR_SET_NO_NEW_PRIVS`，但当前 `{}` 为 setuid 安装，启用后沙箱将无法启动。请在系统开启非特权用户命名空间并使用非 setuid 的 bubblewrap。",
                bwrap.display()
            );
        }

        let mut nnp = env.get_no_new_privs().unwrap_or(false);
        if mutate_process && !nnp {
            env.apply_no_new_privs()?;
            nnp = true;
        }

        // C2: Primary group must NOT be `aumn-agents`.
        let primary_gid = me.as_ref().map_or(egid, |u| u.primary_gid);
        ensure!(
            egid != group.gid && primary_gid != group.gid,
            "账号的主组不能是隔离组 `{}` (gid={})，否则目录属组权限会与拒绝型组 ACL 取并集导致隔离失效。请将 `{}` 仅作为附加组 (`usermod -g <个人主组> -aG {} <用户>`)",
            group.name,
            group.gid,
            group.name,
            group.name
        );

        // C3: Current process credentials MUST hold `group.gid` in `getgroups()`.
        ensure!(
            proc_gids.contains(&group.gid),
            "当前进程尚未携带附加组 `{}` (gid={})，拒绝型组 ACL 对本进程不生效。请重启该实例的 systemd 服务或重新登录会话后再启动。",
            group.name,
            group.gid
        );

        // C4: Current account/process must NOT belong to root-equivalent groups.
        let uname_opt = me.as_ref().map(|u| u.name.as_str());
        for eq_name in &iso.root_equivalent_groups {
            let trimmed = eq_name.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Some(eq_grp) = env.lookup_group(trimmed)? {
                let in_grp = proc_gids.contains(&eq_grp.gid)
                    || primary_gid == eq_grp.gid
                    || uname_opt.is_some_and(|un| eq_grp.explicit_members.iter().any(|m| m == un));
                ensure!(
                    !in_grp,
                    "多实例隔离拒绝启动：当前账号属于等价于 root 的高危用户组 `{}` (gid={})，可通过守护进程套接字提权并绕过家目录 ACL。请执行 `sudo gpasswd -d {} {}` 并重启服务。",
                    eq_grp.name,
                    eq_grp.gid,
                    uname_opt.unwrap_or("<user>"),
                    eq_grp.name
                );
            }
        }

        // C5: Apply / verify `g:<group.gid>:---` on own home directory and `extra_private_roots`.
        let mut own_roots = Vec::new();
        if let Some(user) = &me
            && !user.home_dir.as_os_str().is_empty()
        {
            own_roots.push(user.home_dir.clone());
        } else if let Some(home) = std::env::home_dir() {
            own_roots.push(home);
        }
        for extra in &iso.extra_private_roots {
            if !extra.as_os_str().is_empty() && !own_roots.contains(extra) {
                own_roots.push(extra.clone());
            }
        }
        ensure!(
            !own_roots.is_empty(),
            "多实例隔离无法解析当前账号的家目录"
        );
        for root in &own_roots {
            if !root.exists() {
                bail!(
                    "受保护的实例私有目录 `{}` 不存在，无法设置隔离 ACL",
                    root.display()
                );
            }
            env.ensure_deny_acl(root, group.gid)
                .with_context(|| format!("设置或校验目录 `{}` 的隔离 ACL 失败", root.display()))?;
        }

        // C6: Verify no peer instance's home directory is traversable!
        let mut peer_homes = Vec::new();
        for peer in &members {
            if peer.uid == euid {
                continue;
            }
            if peer.home_dir.as_os_str().is_empty() || own_roots.contains(&peer.home_dir) {
                continue;
            }
            if env.can_traverse(&peer.home_dir)? {
                bail!(
                    "多实例隔离底线检查未通过：当前账号仍可进入同类实例 `{}` 的家目录 `{}`。请由管理员执行 `sudo aumn-agent instance add {}` 为其补齐隔离 ACL。",
                    peer.name,
                    peer.home_dir.display(),
                    peer.name
                );
            }
            let canon = peer
                .home_dir
                .canonicalize()
                .unwrap_or_else(|_| peer.home_dir.clone());
            if !peer_homes.contains(&peer.home_dir) {
                peer_homes.push(peer.home_dir.clone());
            }
            if !peer_homes.contains(&canon) {
                peer_homes.push(canon);
            }
        }

        Ok(IsolationState {
            active: true,
            group_name,
            group_gid: Some(group.gid),
            no_new_privs: nnp,
            own_roots,
            isolated_peer_homes: Arc::from(peer_homes),
        })
    }

    pub fn recheck_with_env(state: &IsolationState, env: &dyn IsolationEnv) -> Result<Vec<String>> {
        if !state.active {
            return Ok(Vec::new());
        }
        let Some(gid) = state.group_gid else {
            return Ok(Vec::new());
        };
        let mut issues = Vec::new();

        // Re-verify C5 on own roots (re-apply if accidentally stripped!)
        for root in &state.own_roots {
            if let Err(err) = env.ensure_deny_acl(root, gid) {
                issues.push(format!(
                    "自身私有目录 `{}` 的隔离 ACL 校验或自动修复失败：{err}",
                    root.display()
                ));
            }
        }

        // Re-discover current group members so newly added peers are also checked
        let peers_to_check: Vec<(String, PathBuf)> =
            if let Ok(Some(group)) = env.lookup_group(&state.group_name)
                && let Ok(members) = env.group_members(&group)
            {
                let euid = env.euid();
                members
                    .into_iter()
                    .filter(|u| u.uid != euid && !u.home_dir.as_os_str().is_empty())
                    .map(|u| (u.name, u.home_dir))
                    .collect()
            } else {
                state
                    .isolated_peer_homes
                    .iter()
                    .map(|p| (p.display().to_string(), p.clone()))
                    .collect()
            };

        for (name, home) in peers_to_check {
            if state.own_roots.contains(&home) {
                continue;
            }
            match env.can_traverse(&home) {
                Ok(true) => issues.push(format!(
                    "检测到可进入同类实例 `{name}` 的家目录 `{}`（对方 ACL 可能被移除），请管理员运行 `sudo aumn-agent instance add {name}` 修复",
                    home.display()
                )),
                Ok(false) => {}
                Err(err) => issues.push(format!(
                    "检查同类实例 `{name}` 家目录 `{}` 时出错：{err}",
                    home.display()
                )),
            }
        }

        Ok(issues)
    }

    pub fn diagnose_with_env(iso: &IsolationConfig, env: &dyn IsolationEnv) -> IsolationDiagnosis {
        let group_name = iso.group.trim().to_string();
        let setuid_bwrap = env.setuid_bwrap();
        let nnp = env.get_no_new_privs().unwrap_or(false);
        let euid = env.euid();
        let egid = env.egid();
        let proc_gids = env.process_gids().unwrap_or_default();
        let me = env.current_user(euid).ok().flatten();

        let group_opt = if group_name.is_empty() {
            None
        } else {
            env.lookup_group(&group_name).ok().flatten()
        };
        let members = match &group_opt {
            Some(g) => env.group_members(g).unwrap_or_default(),
            None => Vec::new(),
        };
        let is_listed = group_opt.as_ref().is_some_and(|g| {
            egid == g.gid
                || proc_gids.contains(&g.gid)
                || members.iter().any(|u| u.uid == euid)
        });
        let active = !members.is_empty() || is_listed;

        if !active {
            let other_homes = count_other_aumn_homes_hint(me.as_ref().map(|u| u.home_dir.as_path()));
            let hint = if other_homes > 0 {
                Some(format!(
                    "未创建 `{group_name}` 隔离组，但检测到主机上疑似存在其他用户的 `/home/*/.aumn` 目录；多开部署请运行 `sudo aumn-agent instance add <user>` 启用家目录 ACL 隔离"
                ))
            } else {
                Some(format!(
                    "未启用（主机无 `{group_name}` 组成员，按单实例运行）"
                ))
            };
            return IsolationDiagnosis {
                supported_os: true,
                active: false,
                group_name,
                group_gid: group_opt.map(|g| g.gid),
                member_count: 0,
                no_new_privs: nnp,
                setuid_bwrap,
                checks: Vec::new(),
                inactive_hint: hint,
            };
        }

        let mut checks = Vec::new();
        let group = group_opt.unwrap();

        // Check registration
        let who = me
            .as_ref()
            .map_or_else(|| format!("UID {euid}"), |u| u.name.clone());
        checks.push((
            "多实例隔离组登记".into(),
            if is_listed {
                Ok(format!("账号 `{who}` 已登记在 `{}` (gid={})", group.name, group.gid))
            } else {
                Err(format!("账号 `{who}` 未加入 `{}` 组", group.name))
            },
            format!("运行 sudo aumn-agent instance add {who}"),
        ));

        // C1: Non-root
        checks.push((
            "多实例非 root 运行".into(),
            if euid != 0 {
                Ok(format!("UID {euid}"))
            } else {
                Err("当前为 root (UID 0)".into())
            },
            "切换到普通实例服务账号运行".into(),
        ));

        // Setuid bwrap
        checks.push((
            "多实例 NO_NEW_PRIVS 兼容性".into(),
            match &setuid_bwrap {
                None => Ok("bubblewrap 非 setuid（兼容 NO_NEW_PRIVS）".into()),
                Some(p) => Err(format!("{} 为 setuid 安装", p.display())),
            },
            "启用系统非特权用户命名空间并改用非 setuid 的 bubblewrap".into(),
        ));

        // C2: Primary group != isolation group
        let primary_gid = me.as_ref().map_or(egid, |u| u.primary_gid);
        checks.push((
            "多实例主组检查".into(),
            if egid != group.gid && primary_gid != group.gid {
                Ok(format!("主组 gid={primary_gid} != {}", group.gid))
            } else {
                Err(format!("主组不能为隔离组 `{}`", group.name))
            },
            format!("将 `{}` 仅设为附加组，恢复账号独立主组", group.name),
        ));

        // C3: Process carries group
        checks.push((
            "多实例进程附加组凭证".into(),
            if proc_gids.contains(&group.gid) {
                Ok(format!("当前进程已携带 gid={}", group.gid))
            } else {
                Err(format!("当前进程未携带 `{}` (gid={})", group.name, group.gid))
            },
            "重新登录会话或重启 aumn-agent@<user> 服务以加载新附加组".into(),
        ));

        // C4: Root-equivalent groups
        let uname_opt = me.as_ref().map(|u| u.name.as_str());
        let mut bad_groups = Vec::new();
        for eq_name in &iso.root_equivalent_groups {
            let trimmed = eq_name.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Ok(Some(eq_grp)) = env.lookup_group(trimmed)
                && (proc_gids.contains(&eq_grp.gid)
                    || primary_gid == eq_grp.gid
                    || uname_opt.is_some_and(|un| eq_grp.explicit_members.iter().any(|m| m == un)))
            {
                bad_groups.push(eq_grp.name);
            }
        }
        checks.push((
            "多实例防提权组检查".into(),
            if bad_groups.is_empty() {
                Ok("未加入 docker/lxd/libvirt/disk 等高危组".into())
            } else {
                Err(format!("属于高危提权组: {}", bad_groups.join(", ")))
            },
            "使用 sudo gpasswd -d <user> <group> 将实例账号移出高危组".into(),
        ));

        // C5: Own home ACL status (read-only check in doctor so doctor never mutates filesystem ACLs unexpectedly)
        let mut own_roots = Vec::new();
        if let Some(user) = &me
            && !user.home_dir.as_os_str().is_empty()
        {
            own_roots.push(user.home_dir.clone());
        }
        for extra in &iso.extra_private_roots {
            if !extra.as_os_str().is_empty() && !own_roots.contains(extra) {
                own_roots.push(extra.clone());
            }
        }
        let mut c5_err = None;
        for root in &own_roots {
            match inspect_dir_deny_status(root, group.gid) {
                Ok(()) => {}
                Err(msg) => {
                    c5_err = Some(msg);
                    break;
                }
            }
        }
        checks.push((
            "多实例自身家目录 ACL".into(),
            match c5_err {
                None => Ok(format!("{} 个私有根目录已阻断 `{}` 组", own_roots.len(), group.name)),
                Some(e) => Err(e),
            },
            format!("启动 serve 会自动补齐，或运行 sudo aumn-agent instance add {who}"),
        ));

        // C6: Peer homes unreachable
        let mut reachable = Vec::new();
        let mut peer_checked = 0usize;
        for peer in &members {
            if peer.uid == euid || peer.home_dir.as_os_str().is_empty() || own_roots.contains(&peer.home_dir) {
                continue;
            }
            peer_checked += 1;
            if env.can_traverse(&peer.home_dir).unwrap_or(false) {
                reachable.push(format!("{} ({})", peer.name, peer.home_dir.display()));
            }
        }
        checks.push((
            "多实例同类家目录隔离验证".into(),
            if reachable.is_empty() {
                Ok(format!("已验证 {peer_checked} 个同类实例家目录均不可进入"))
            } else {
                Err(format!("仍可进入同类实例目录: {}", reachable.join(", ")))
            },
            "由管理员对可进入的账号运行 sudo aumn-agent instance add <peer>".into(),
        ));

        IsolationDiagnosis {
            supported_os: true,
            active: true,
            group_name,
            group_gid: Some(group.gid),
            member_count: members.len(),
            no_new_privs: nnp,
            setuid_bwrap,
            checks,
            inactive_hint: None,
        }
    }

    fn inspect_dir_deny_status(dir: &Path, gid: u32) -> std::result::Result<(), String> {
        use std::os::unix::fs::MetadataExt;
        let meta = std::fs::symlink_metadata(dir)
            .map_err(|e| format!("无法读取 `{}`: {e}", dir.display()))?;
        if !meta.is_dir() {
            return Err(format!("`{}` 不是目录", dir.display()));
        }
        let mode = meta.mode();
        if meta.gid() == gid && ((mode >> 3) & 0o7) != 0 {
            return Err(format!("`{}` 属组为隔离组且带有组权限 {:04o}", dir.display(), mode & 0o777));
        }
        match acl::read_access_acl_xattr(dir) {
            Ok(Some(raw)) => {
                let entries = acl::decode_acl(&raw)
                    .map_err(|e| format!("`{}` ACL 解析失败: {e}", dir.display()))?;
                if acl::has_group_deny_rule(&entries, gid) {
                    Ok(())
                } else {
                    Err(format!("`{}` 尚未写入 g:{gid}:--- 规则", dir.display()))
                }
            }
            Ok(None) => Err(format!("`{}` 尚未设置 POSIX ACL (mode {:04o})", dir.display(), mode & 0o777)),
            Err(acl::XattrError::Unsupported(_)) => {
                if (mode & 0o011) == 0 {
                    Ok(())
                } else {
                    Err(format!("`{}` 文件系统不支持 ACL 且权限 {:04o} 允许进入", dir.display(), mode & 0o777))
                }
            }
            Err(acl::XattrError::Io(e)) => Err(format!("读取 `{}` ACL 出错: {e}", dir.display())),
        }
    }

    fn count_other_aumn_homes_hint(own_home: Option<&Path>) -> usize {
        let Ok(rd) = std::fs::read_dir("/home") else {
            return 0;
        };
        let mut count = 0;
        for entry in rd.flatten() {
            let p = entry.path();
            if own_home.is_some_and(|own| own == p) {
                continue;
            }
            if p.join(".aumn").exists() {
                count += 1;
            }
        }
        count
    }

    impl IsolationState {
        pub fn preflight(cfg: &AgentConfig) -> Result<Self> {
            preflight_with_env(&cfg.isolation, &RealIsolationEnv, true)
        }

        pub fn recheck(&self) -> Result<Vec<String>> {
            recheck_with_env(self, &RealIsolationEnv)
        }

        pub fn diagnose(cfg: &AgentConfig) -> IsolationDiagnosis {
            diagnose_with_env(&cfg.isolation, &RealIsolationEnv)
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::cell::RefCell;
        use std::collections::HashMap;

        struct MockEnv {
            euid: u32,
            egid: u32,
            users: HashMap<u32, SystemUser>,
            proc_gids: BTreeSet<u32>,
            groups: HashMap<String, SystemGroup>,
            members: HashMap<String, Vec<SystemUser>>,
            setuid_bwrap: Option<PathBuf>,
            nnp: RefCell<bool>,
            acl_applied: RefCell<Vec<(PathBuf, u32)>>,
            traversable: BTreeSet<PathBuf>,
        }

        impl MockEnv {
            fn base_two_peers(alice_home: PathBuf, bob_home: PathBuf) -> Self {
                let alice = SystemUser {
                    name: "alice".into(),
                    uid: 1001,
                    primary_gid: 1001,
                    home_dir: alice_home,
                };
                let bob = SystemUser {
                    name: "bob".into(),
                    uid: 1002,
                    primary_gid: 1002,
                    home_dir: bob_home,
                };
                let mut users = HashMap::new();
                users.insert(1001, alice.clone());
                users.insert(1002, bob.clone());
                let mut groups = HashMap::new();
                groups.insert(
                    "aumn-agents".into(),
                    SystemGroup {
                        name: "aumn-agents".into(),
                        gid: 988,
                        explicit_members: vec!["alice".into(), "bob".into()],
                    },
                );
                let mut members = HashMap::new();
                members.insert("aumn-agents".into(), vec![alice, bob]);
                Self {
                    euid: 1001,
                    egid: 1001,
                    users,
                    proc_gids: BTreeSet::from([1001, 988]),
                    groups,
                    members,
                    setuid_bwrap: None,
                    nnp: RefCell::new(false),
                    acl_applied: RefCell::new(Vec::new()),
                    traversable: BTreeSet::new(),
                }
            }
        }

        impl IsolationEnv for MockEnv {
            fn euid(&self) -> u32 {
                self.euid
            }
            fn egid(&self) -> u32 {
                self.egid
            }
            fn current_user(&self, uid: u32) -> Result<Option<SystemUser>> {
                Ok(self.users.get(&uid).cloned())
            }
            fn process_gids(&self) -> Result<BTreeSet<u32>> {
                Ok(self.proc_gids.clone())
            }
            fn lookup_group(&self, name: &str) -> Result<Option<SystemGroup>> {
                Ok(self.groups.get(name).cloned())
            }
            fn group_members(&self, group: &SystemGroup) -> Result<Vec<SystemUser>> {
                Ok(self.members.get(&group.name).cloned().unwrap_or_default())
            }
            fn setuid_bwrap(&self) -> Option<PathBuf> {
                self.setuid_bwrap.clone()
            }
            fn apply_no_new_privs(&self) -> Result<()> {
                *self.nnp.borrow_mut() = true;
                Ok(())
            }
            fn get_no_new_privs(&self) -> Result<bool> {
                Ok(*self.nnp.borrow())
            }
            fn ensure_deny_acl(&self, dir: &Path, gid: u32) -> Result<acl::EnsureAclOutcome> {
                self.acl_applied.borrow_mut().push((dir.to_path_buf(), gid));
                Ok(acl::EnsureAclOutcome::Applied)
            }
            fn can_traverse(&self, dir: &Path) -> Result<bool> {
                Ok(self.traversable.contains(dir))
            }
        }

        #[test]
        fn preflight_decision_matrix_covers_legacy_unregistered_and_c1_through_c6() -> Result<()> {
            let tmp = tempfile::tempdir()?;
            let alice_home = tmp.path().join("alice");
            let bob_home = tmp.path().join("bob");
            std::fs::create_dir_all(&alice_home)?;
            std::fs::create_dir_all(&bob_home)?;
            let iso = IsolationConfig::default();

            // 1) Host without `aumn-agents` group -> inactive, sets NO_NEW_PRIVS
            let mut legacy = MockEnv::base_two_peers(alice_home.clone(), bob_home.clone());
            legacy.groups.clear();
            legacy.members.clear();
            legacy.proc_gids = BTreeSet::from([1001]);
            let st = preflight_with_env(&iso, &legacy, true)?;
            assert!(!st.active);
            assert!(st.no_new_privs);

            // 2) Host with active members, but current account (carol=1003) is unregistered -> REJECT
            let mut unreg = MockEnv::base_two_peers(alice_home.clone(), bob_home.clone());
            unreg.euid = 1003;
            unreg.egid = 1003;
            unreg.proc_gids = BTreeSet::from([1003]);
            unreg.users.insert(
                1003,
                SystemUser {
                    name: "carol".into(),
                    uid: 1003,
                    primary_gid: 1003,
                    home_dir: tmp.path().join("carol"),
                },
            );
            let err = preflight_with_env(&iso, &unreg, true).unwrap_err().to_string();
            assert!(err.contains("未登记入组") && err.contains("instance add carol"), "{err}");

            // 3) Valid registered peer -> PASS, applies ACL and records peer home
            let ok_env = MockEnv::base_two_peers(alice_home.clone(), bob_home.clone());
            let st = preflight_with_env(&iso, &ok_env, true)?;
            assert!(st.active);
            assert!(st.no_new_privs);
            assert_eq!(ok_env.acl_applied.borrow().len(), 1);
            assert!(st.isolated_peer_homes.contains(&bob_home));

            // 4) C1: root in active mode -> REJECT
            let mut as_root = MockEnv::base_two_peers(alice_home.clone(), bob_home.clone());
            as_root.euid = 0;
            as_root.proc_gids.insert(988);
            assert!(preflight_with_env(&iso, &as_root, true).is_err());

            // 5) C2: primary group == aumn-agents -> REJECT
            let mut bad_primary = MockEnv::base_two_peers(alice_home.clone(), bob_home.clone());
            bad_primary.egid = 988;
            assert!(preflight_with_env(&iso, &bad_primary, true).is_err());

            // 6) C3: process missing supplementary gid 988 -> REJECT
            let mut missing_sup = MockEnv::base_two_peers(alice_home.clone(), bob_home.clone());
            missing_sup.proc_gids.remove(&988);
            let err = preflight_with_env(&iso, &missing_sup, true).unwrap_err().to_string();
            assert!(err.contains("尚未携带附加组"), "{err}");

            // 7) C4: account in `docker` group -> REJECT
            let mut in_docker = MockEnv::base_two_peers(alice_home.clone(), bob_home.clone());
            in_docker.groups.insert(
                "docker".into(),
                SystemGroup {
                    name: "docker".into(),
                    gid: 999,
                    explicit_members: vec!["alice".into()],
                },
            );
            let err = preflight_with_env(&iso, &in_docker, true).unwrap_err().to_string();
            assert!(err.contains("docker"), "{err}");

            // 8) C6: peer home still traversable -> REJECT, and runtime recheck also flags it
            let mut peer_open = MockEnv::base_two_peers(alice_home.clone(), bob_home.clone());
            peer_open.traversable.insert(bob_home.clone());
            let err = preflight_with_env(&iso, &peer_open, true).unwrap_err().to_string();
            assert!(err.contains("bob"), "{err}");

            let issues = recheck_with_env(&st, &peer_open)?;
            assert_eq!(issues.len(), 1);
            assert!(issues[0].contains("bob"));

            Ok(())
        }
    }
}

//! `aumn-agent instance add|remove|list` provisioning commands for Linux multi-instance hosts.

use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, bail, ensure};

use super::{acl, peers, privs};

const SYSTEM_ADMIN_PATH: &str = "/usr/sbin:/usr/bin:/sbin:/bin";
const SYSTEMD_TEMPLATE_PATH: &str = "/etc/systemd/system/aumn-agent@.service";
pub const SYSTEMD_TEMPLATE_CONTENT: &str = include_str!("../../deploy/aumn-agent@.service");

fn ensure_root() -> Result<()> {
    ensure!(
        privs::current_euid() == 0,
        "`aumn-agent instance` 需要以 root 权限执行（例如 `sudo aumn-agent instance ...`）"
    );
    Ok(())
}

fn validate_unix_username(user: &str) -> Result<&str> {
    let trimmed = user.trim();
    ensure!(!trimmed.is_empty(), "用户名不能为空");
    ensure!(
        trimmed != "root",
        "不能将 root 登记为 aumn-agent 实例服务账号"
    );
    ensure!(
        trimmed.len() <= 32
            && trimmed
                .bytes()
                .next()
                .is_some_and(|b| b.is_ascii_lowercase() || b == b'_')
            && trimmed
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-'),
        "非法的系统用户名 `{trimmed}`（仅允许小写字母、数字、`_`、`-`，且以小写字母或 `_` 开头）"
    );
    Ok(trimmed)
}

fn admin_cmd(bin: &str) -> Command {
    let mut cmd = Command::new(bin);
    cmd.env_clear().env("PATH", SYSTEM_ADMIN_PATH);
    cmd
}

fn run_checked(mut cmd: Command, desc: &str) -> Result<()> {
    let out = cmd.output().with_context(|| format!("执行 {desc} 失败"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        bail!("{desc} 退出码 {:?}: {}", out.status.code(), stderr.trim());
    }
    Ok(())
}

fn install_systemd_template() -> Result<bool> {
    let dest = Path::new(SYSTEMD_TEMPLATE_PATH);
    let Some(parent) = dest.parent() else {
        return Ok(false);
    };
    if !parent.is_dir() {
        return Ok(false);
    }
    let needs_write = match std::fs::read_to_string(dest) {
        Ok(existing) => existing != SYSTEMD_TEMPLATE_CONTENT,
        Err(_) => true,
    };
    if needs_write {
        let mut tmp = tempfile::NamedTempFile::new_in(parent)
            .with_context(|| format!("创建临时单元文件于 {}", parent.display()))?;
        use std::io::Write;
        use std::os::unix::fs::PermissionsExt;
        tmp.write_all(SYSTEMD_TEMPLATE_CONTENT.as_bytes())?;
        tmp.as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o644))?;
        tmp.as_file().sync_all()?;
        tmp.persist(dest)
            .with_context(|| format!("写入 {}", dest.display()))?;
        let mut reload = admin_cmd("systemctl");
        reload.arg("daemon-reload");
        let _ = reload.output();
        return Ok(true);
    }
    Ok(false)
}

fn systemd_unit_state(unit: &str) -> String {
    let mut cmd = admin_cmd("systemctl");
    cmd.args(["is-active", unit]);
    match cmd.output() {
        Ok(out) => {
            let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if s.is_empty() {
                "unknown".into()
            } else {
                s
            }
        }
        Err(_) => "unavailable".into(),
    }
}

pub fn add_instance(
    group_name: &str,
    root_equivalent_groups: &[String],
    raw_user: &str,
    create_user: bool,
) -> Result<()> {
    ensure_root()?;
    let user_name = validate_unix_username(raw_user)?;
    let group_name = group_name.trim();
    ensure!(!group_name.is_empty(), "isolation.group 不能为空");

    // 1. Ensure system group exists
    let group = match peers::lookup_group_by_name(group_name)? {
        Some(g) => g,
        None => {
            let mut cmd = admin_cmd("groupadd");
            cmd.args(["--system", group_name]);
            run_checked(cmd, &format!("groupadd --system {group_name}"))?;
            peers::lookup_group_by_name(group_name)?
                .with_context(|| format!("创建组 `{group_name}` 后仍无法查询到该组"))?
        }
    };

    // 2. Ensure user exists (create with `-m` if `--create-user`)
    let user = match peers::lookup_user_by_name(user_name)? {
        Some(u) => u,
        None if create_user => {
            let mut cmd = admin_cmd("useradd");
            cmd.args(["-m", "-s", "/bin/bash", user_name]);
            run_checked(cmd, &format!("useradd -m {user_name}"))?;
            peers::lookup_user_by_name(user_name)?
                .with_context(|| format!("创建用户 `{user_name}` 后仍无法查询到该用户"))?
        }
        None => {
            bail!(
                "系统用户 `{user_name}` 不存在。如需自动创建账号和家目录，请加上 `--create-user`。"
            );
        }
    };

    // 3. Verify non-root, primary group != isolation group, and not in root-equivalent groups
    ensure!(user.uid != 0, "禁止将 UID 0 账号加入实例隔离组");
    ensure!(
        user.primary_gid != group.gid,
        "用户 `{user_name}` 的主组不能是 `{group_name}` (gid={})，请先为其分配独立主组",
        group.gid
    );
    for eq in root_equivalent_groups {
        let eq = eq.trim();
        if eq.is_empty() {
            continue;
        }
        if let Some(eq_grp) = peers::lookup_group_by_name(eq)?
            && (user.primary_gid == eq_grp.gid
                || eq_grp.explicit_members.iter().any(|m| m == user_name))
        {
            bail!(
                "用户 `{user_name}` 属于高危提权组 `{}`，违反多实例防提权底线。请先执行 `sudo gpasswd -d {user_name} {}`",
                eq_grp.name,
                eq_grp.name
            );
        }
    }

    // 4. Add user to supplementary group `aumn-agents`
    if !group.explicit_members.iter().any(|m| m == user_name) {
        let mut cmd = admin_cmd("usermod");
        cmd.args(["-aG", group_name, user_name]);
        run_checked(cmd, &format!("usermod -aG {group_name} {user_name}"))?;
    }

    // 5. Apply `g:<group.gid>:---` POSIX ACL on user's home directory
    ensure!(
        user.home_dir.is_dir(),
        "用户 `{user_name}` 的家目录 `{}` 不存在或不是目录",
        user.home_dir.display()
    );
    let acl_outcome = acl::ensure_group_deny_acl(&user.home_dir, group.gid)?;

    // 6. Install `/etc/systemd/system/aumn-agent@.service` if systemd is present
    let unit_installed = install_systemd_template()?;

    // 7. Restart running unit so live process picks up supplementary group immediately
    let unit = format!("aumn-agent@{user_name}.service");
    let state = systemd_unit_state(&unit);
    let restarted = if state == "active" {
        let mut cmd = admin_cmd("systemctl");
        cmd.args(["restart", &unit]);
        run_checked(cmd, &format!("systemctl restart {unit}"))?;
        true
    } else {
        false
    };

    println!(
        "已登记实例账号 `{user_name}` (uid={}, home={}) 加入隔离组 `{group_name}` (gid={})。",
        user.uid,
        user.home_dir.display(),
        group.gid
    );
    println!("  家目录隔离状态: {acl_outcome:?}");
    if unit_installed {
        println!("  已安装/更新 systemd 模板单元: {SYSTEMD_TEMPLATE_PATH}");
    }
    if restarted {
        println!("  已自动重启运行中的 `{unit}` 以加载新的附加组凭证。");
    } else {
        println!("\n后续初始化与启动步骤：");
        println!("  1. sudo -u {user_name} -H aumn-agent init");
        println!("  2. sudo -u {user_name} -H aumn-agent config wizard   # 为该实例配置独立 Telegram Bot");
        println!("  3. sudo systemctl enable --now aumn-agent@{user_name}");
        println!("  4. 私聊 Bot 发送 /pair 后，运行: sudo -u {user_name} -H aumn-agent telegram pair");
    }
    Ok(())
}

pub fn remove_instance(group_name: &str, raw_user: &str) -> Result<()> {
    ensure_root()?;
    let user_name = validate_unix_username(raw_user)?;
    let group_name = group_name.trim();
    ensure!(!group_name.is_empty(), "isolation.group 不能为空");

    let unit = format!("aumn-agent@{user_name}.service");
    if Path::new("/etc/systemd/system").is_dir() {
        let mut cmd = admin_cmd("systemctl");
        cmd.args(["disable", "--now", &unit]);
        let _ = cmd.output();
    }

    if let Some(group) = peers::lookup_group_by_name(group_name)? {
        if group.explicit_members.iter().any(|m| m == user_name) {
            let mut cmd = admin_cmd("gpasswd");
            cmd.args(["-d", user_name, group_name]);
            run_checked(cmd, &format!("gpasswd -d {user_name} {group_name}"))?;
        }
        if let Some(user) = peers::lookup_user_by_name(user_name)?
            && user.home_dir.is_dir()
        {
            let removed_acl = acl::remove_group_deny_acl(&user.home_dir, group.gid)?;
            println!(
                "已移除 `{user_name}` 的实例登记（停止 `{unit}`、移出 `{group_name}`{}；系统账号与家目录数据均已保留）。",
                if removed_acl {
                    "、移除家目录隔离 ACL"
                } else {
                    ""
                }
            );
            return Ok(());
        }
    }

    println!("已移除 `{user_name}` 的实例登记（系统账号与数据保留）。");
    Ok(())
}

pub fn list_instances(group_name: &str) -> Result<()> {
    let group_name = group_name.trim();
    let Some(group) = peers::lookup_group_by_name(group_name)? else {
        println!("未找到隔离组 `{group_name}`（当前主机尚未登记任何多开实例）。");
        return Ok(());
    };
    let members = peers::list_group_member_users(&group)?;
    if members.is_empty() {
        println!(
            "隔离组 `{}` (gid={}) 存在，但当前无登记成员。",
            group.name, group.gid
        );
        return Ok(());
    };

    println!(
        "隔离组 `{}` (gid={}) · 共 {} 个实例：",
        group.name,
        group.gid,
        members.len()
    );
    println!(
        "{:<16} {:<8} {:<24} {:<8} {:<16} {:<12} UNIT",
        "USER", "UID", "HOME", "MODE", "ACL", "PEER_ACCESS"
    );
    for user in &members {
        let unit = format!("aumn-agent@{}.service", user.name);
        let unit_state = systemd_unit_state(&unit);
        let (mode_str, acl_str, peer_str) = match std::fs::symlink_metadata(&user.home_dir) {
            Ok(meta) if meta.is_dir() => {
                let mode = meta.mode();
                let f_gid = meta.gid();
                let parsed_acl = match acl::read_access_acl_xattr(&user.home_dir) {
                    Ok(Some(raw)) => acl::decode_acl(&raw).ok(),
                    _ => None,
                };
                let has_deny = parsed_acl
                    .as_deref()
                    .is_some_and(|e| acl::has_group_deny_rule(e, group.gid));
                let acl_status = if has_deny {
                    format!("g:{}:--- (ok)", group.gid)
                } else if parsed_acl.is_some() {
                    "missing-deny!".to_string()
                } else {
                    "none".to_string()
                };
                // Check if any OTHER peer in `members` could traverse (`X=1`) or read (`R=4`) this home
                let any_peer_reachable = members
                    .iter()
                    .filter(|p| p.uid != user.uid)
                    .any(|p| {
                        acl::peer_effective_perm(
                            mode,
                            f_gid,
                            parsed_acl.as_deref(),
                            p.primary_gid,
                            group.gid,
                        ) != 0
                    });
                let peer_access = if members.len() <= 1 {
                    "n/a (1 peer)"
                } else if any_peer_reachable {
                    "REACHABLE!"
                } else {
                    "blocked"
                };
                (format!("{:04o}", mode & 0o777), acl_status, peer_access)
            }
            Ok(_) => ("not-dir".into(), "error".into(), "unknown"),
            Err(_) => ("missing".into(), "n/a".into(), "n/a"),
        };
        println!(
            "{:<16} {:<8} {:<24} {:<8} {:<16} {:<12} {}",
            user.name,
            user.uid,
            user.home_dir.display(),
            mode_str,
            acl_str,
            peer_str,
            unit_state
        );
    }
    Ok(())
}

//! Linux user, group, and supplementary group membership discovery for peer instance isolation.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{CStr, CString};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SystemUser {
    pub name: String,
    pub uid: u32,
    pub primary_gid: u32,
    pub home_dir: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SystemGroup {
    pub name: String,
    pub gid: u32,
    pub explicit_members: Vec<String>,
}

pub fn lookup_group_by_name(name: &str) -> Result<Option<SystemGroup>> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let c_name = CString::new(trimmed).context("group name contains interior NUL")?;
    let mut buf = vec![0u8; 4096];
    loop {
        let mut grp = unsafe { std::mem::zeroed::<libc::group>() };
        let mut result: *mut libc::group = std::ptr::null_mut();
        // SAFETY: grp, buf, and result are valid writable pointers; c_name is NUL-terminated.
        let rc = unsafe {
            libc::getgrnam_r(
                c_name.as_ptr(),
                &mut grp,
                buf.as_mut_ptr().cast(),
                buf.len(),
                &mut result,
            )
        };
        if rc == 0 {
            if result.is_null() {
                return Ok(None);
            }
            let group_name = unsafe { CStr::from_ptr(grp.gr_name) }
                .to_string_lossy()
                .into_owned();
            let mut members = Vec::new();
            let mut ptr = grp.gr_mem;
            if !ptr.is_null() {
                // SAFETY: gr_mem is a NULL-terminated array of NUL-terminated C strings inside buf.
                unsafe {
                    while !(*ptr).is_null() {
                        let m = CStr::from_ptr(*ptr).to_string_lossy().into_owned();
                        if !m.is_empty() {
                            members.push(m);
                        }
                        ptr = ptr.add(1);
                    }
                }
            }
            return Ok(Some(SystemGroup {
                name: group_name,
                gid: grp.gr_gid,
                explicit_members: members,
            }));
        }
        if rc == libc::ERANGE && buf.len() < 1024 * 1024 {
            buf.resize(buf.len() * 2, 0);
            continue;
        }
        return Err(io::Error::from_raw_os_error(rc))
            .with_context(|| format!("getgrnam_r({trimmed})"));
    }
}

pub fn lookup_user_by_uid(uid: u32) -> Result<Option<SystemUser>> {
    let mut buf = vec![0u8; 4096];
    loop {
        let mut pwd = unsafe { std::mem::zeroed::<libc::passwd>() };
        let mut result: *mut libc::passwd = std::ptr::null_mut();
        // SAFETY: pwd, buf, and result are valid writable pointers.
        let rc = unsafe {
            libc::getpwuid_r(
                uid,
                &mut pwd,
                buf.as_mut_ptr().cast(),
                buf.len(),
                &mut result,
            )
        };
        if rc == 0 {
            if result.is_null() {
                return Ok(None);
            }
            return Ok(Some( unsafe_passwd_to_user(&pwd) ));
        }
        if rc == libc::ERANGE && buf.len() < 1024 * 1024 {
            buf.resize(buf.len() * 2, 0);
            continue;
        }
        return Err(io::Error::from_raw_os_error(rc))
            .with_context(|| format!("getpwuid_r({uid})"));
    }
}

pub fn lookup_user_by_name(name: &str) -> Result<Option<SystemUser>> {
    let c_name = CString::new(name).context("user name contains interior NUL")?;
    let mut buf = vec![0u8; 4096];
    loop {
        let mut pwd = unsafe { std::mem::zeroed::<libc::passwd>() };
        let mut result: *mut libc::passwd = std::ptr::null_mut();
        // SAFETY: pwd, buf, and result are valid writable pointers; c_name is NUL-terminated.
        let rc = unsafe {
            libc::getpwnam_r(
                c_name.as_ptr(),
                &mut pwd,
                buf.as_mut_ptr().cast(),
                buf.len(),
                &mut result,
            )
        };
        if rc == 0 {
            if result.is_null() {
                return Ok(None);
            }
            return Ok(Some(unsafe_passwd_to_user(&pwd)));
        }
        if rc == libc::ERANGE && buf.len() < 1024 * 1024 {
            buf.resize(buf.len() * 2, 0);
            continue;
        }
        return Err(io::Error::from_raw_os_error(rc))
            .with_context(|| format!("getpwnam_r({name})"));
    }
}

fn unsafe_passwd_to_user(pwd: &libc::passwd) -> SystemUser {
    // SAFETY: pointers in libc::passwd populated by getpw*_r are non-null NUL-terminated strings.
    let name = unsafe { CStr::from_ptr(pwd.pw_name) }
        .to_string_lossy()
        .into_owned();
    let home_bytes = unsafe { CStr::from_ptr(pwd.pw_dir) }.to_bytes();
    let home_dir = PathBuf::from(std::ffi::OsStr::from_bytes(home_bytes));
    SystemUser {
        name,
        uid: pwd.pw_uid,
        primary_gid: pwd.pw_gid,
        home_dir,
    }
}

/// Lists all accounts belonging to `group` (either via `gr_mem` supplementary list or `pw_gid == group.gid`).
/// Reads `/etc/passwd` entries first and supplements any NSS-resolved explicit members via `getpwnam_r`
/// without calling thread-unsafe `getpwent`.
pub fn list_group_member_users(group: &SystemGroup) -> Result<Vec<SystemUser>> {
    let mut by_uid: BTreeMap<u32, SystemUser> = BTreeMap::new();
    let explicit: BTreeSet<&str> = group.explicit_members.iter().map(String::as_str).collect();

    if let Ok(raw_passwd) = std::fs::read_to_string("/etc/passwd") {
        for line in raw_passwd.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let fields: Vec<&str> = line.split(':').collect();
            if fields.len() < 7 {
                continue;
            }
            let uname = fields[0];
            let Ok(uid) = fields[2].parse::<u32>() else {
                continue;
            };
            let Ok(gid) = fields[3].parse::<u32>() else {
                continue;
            };
            if gid == group.gid || explicit.contains(uname) {
                by_uid.entry(uid).or_insert_with(|| SystemUser {
                    name: uname.to_string(),
                    uid,
                    primary_gid: gid,
                    home_dir: PathBuf::from(fields[5]),
                });
            }
        }
    }

    for uname in &group.explicit_members {
        if !by_uid.values().any(|u| &u.name == uname)
            && let Some(user) = lookup_user_by_name(uname)?
        {
            by_uid.entry(user.uid).or_insert(user);
        }
    }

    Ok(by_uid.into_values().collect())
}

/// Returns the effective GID plus all supplementary GIDs currently held by this process.
pub fn current_process_gids() -> Result<BTreeSet<u32>> {
    // SAFETY: getegid takes no arguments.
    let egid = unsafe { libc::getegid() };
    let mut set = BTreeSet::from([egid]);
    // SAFETY: getgroups(0, null) queries the count of supplementary groups.
    let count = unsafe { libc::getgroups(0, std::ptr::null_mut()) };
    if count < 0 {
        return Err(io::Error::last_os_error()).context("getgroups(0)");
    }
    if count > 0 {
        let mut gids = vec![0 as libc::gid_t; count as usize];
        // SAFETY: gids has capacity `count`.
        let got = unsafe { libc::getgroups(count, gids.as_mut_ptr()) };
        if got < 0 {
            return Err(io::Error::last_os_error()).context("getgroups");
        }
        for &g in &gids[..got as usize] {
            set.insert(g);
        }
    }
    Ok(set)
}

/// Checks whether the current process's effective credentials can traverse (`X_OK`) `dir`.
pub fn process_can_traverse(dir: &Path) -> Result<bool> {
    let c_path = CString::new(dir.as_os_str().as_bytes())
        .with_context(|| format!("path contains interior NUL: {}", dir.display()))?;
    // SAFETY: AT_FDCWD with valid NUL-terminated path and AT_EACCESS checks effective UID/GID/groups.
    let rc = unsafe { libc::faccessat(libc::AT_FDCWD, c_path.as_ptr(), libc::X_OK, libc::AT_EACCESS) };
    if rc == 0 {
        return Ok(true);
    }
    let err = io::Error::last_os_error();
    match err.raw_os_error() {
        Some(libc::EACCES | libc::ENOENT | libc::ENOTDIR) => Ok(false),
        _ => Err(err).with_context(|| format!("faccessat(X_OK) on {}", dir.display())),
    }
}

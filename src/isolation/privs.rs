//! Privilege hardening (`PR_SET_NO_NEW_PRIVS`, root check, setuid bubblewrap check).

use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

pub fn current_euid() -> u32 {
    // SAFETY: geteuid has no arguments or memory side effects.
    unsafe { libc::geteuid() }
}

pub fn current_egid() -> u32 {
    // SAFETY: getegid has no arguments or memory side effects.
    unsafe { libc::getegid() }
}

pub fn get_no_new_privs() -> Result<bool> {
    // SAFETY: prctl(PR_GET_NO_NEW_PRIVS, 0, 0, 0, 0) queries a single thread flag.
    let rc = unsafe { libc::prctl(libc::PR_GET_NO_NEW_PRIVS, 0, 0, 0, 0) };
    if rc < 0 {
        return Err(io::Error::last_os_error()).context("prctl(PR_GET_NO_NEW_PRIVS)");
    }
    Ok(rc != 0)
}

pub fn set_no_new_privs() -> Result<()> {
    // SAFETY: prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) irreversibly prevents setuid/file-cap privilege gain.
    let rc = unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) };
    if rc < 0 {
        return Err(io::Error::last_os_error()).context("prctl(PR_SET_NO_NEW_PRIVS, 1)");
    }
    Ok(())
}

/// Checks whether the host's bubblewrap binary is installed setuid-root (`mode & 0o4000 != 0`).
pub fn detect_setuid_bubblewrap() -> Option<PathBuf> {
    let path = crate::tools::workspace::bubblewrap_path()?;
    let p = Path::new(path);
    let meta = std::fs::metadata(p).ok()?;
    ((meta.mode() & 0o4000) != 0).then(|| p.to_path_buf())
}

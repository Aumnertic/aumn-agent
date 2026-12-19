//! POSIX ACL (`system.posix_acl_access` v2) binary codec and xattr operations.
//!
//! Linux stores POSIX access ACLs in the `system.posix_acl_access` extended attribute
//! using version 2 little-endian format:
//! - Header: `u32` version (`0x0000_0002`)
//! - Repeating 8-byte entries:
//!   - `tag: u16` (`ACL_USER_OBJ=0x01`, `ACL_USER=0x02`, `ACL_GROUP_OBJ=0x04`,
//!     `ACL_GROUP=0x08`, `ACL_MASK=0x10`, `ACL_OTHER=0x20`)
//!   - `perm: u16` (`0..=7`, bitmask of R=4, W=2, X=1)
//!   - `id: u32` (`uid` / `gid` for `ACL_USER` / `ACL_GROUP`; `0xFFFF_FFFF` (`ACL_UNDEFINED_ID`) otherwise)

use std::ffi::CString;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use anyhow::{Context, Result, bail, ensure};

pub const POSIX_ACL_XATTR_ACCESS: &str = "system.posix_acl_access";
pub const POSIX_ACL_XATTR_VERSION: u32 = 0x0002;
pub const ACL_UNDEFINED_ID: u32 = u32::MAX;

pub const ACL_USER_OBJ: u16 = 0x01;
pub const ACL_USER: u16 = 0x02;
pub const ACL_GROUP_OBJ: u16 = 0x04;
pub const ACL_GROUP: u16 = 0x08;
pub const ACL_MASK: u16 = 0x10;
pub const ACL_OTHER: u16 = 0x20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AclEntry {
    pub tag: u16,
    pub perm: u16,
    pub id: u32,
}

impl AclEntry {
    fn sort_key(self) -> (u16, u32) {
        let normalized_id = match self.tag {
            ACL_USER | ACL_GROUP => self.id,
            _ => 0,
        };
        (self.tag, normalized_id)
    }
}

pub fn decode_acl(bytes: &[u8]) -> Result<Vec<AclEntry>> {
    ensure!(
        bytes.len() >= 4 && (bytes.len() - 4).is_multiple_of(8),
        "invalid POSIX ACL length: {} bytes",
        bytes.len()
    );
    let version = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    ensure!(
        version == POSIX_ACL_XATTR_VERSION,
        "unsupported POSIX ACL xattr version: {version:#x}"
    );
    let mut entries = Vec::with_capacity((bytes.len() - 4) / 8);
    for chunk in bytes[4..].as_chunks::<8>().0 {
        let tag = u16::from_le_bytes([chunk[0], chunk[1]]);
        let perm = u16::from_le_bytes([chunk[2], chunk[3]]);
        let id = u32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]);
        ensure!(
            matches!(
                tag,
                ACL_USER_OBJ | ACL_USER | ACL_GROUP_OBJ | ACL_GROUP | ACL_MASK | ACL_OTHER
            ),
            "unknown POSIX ACL tag: {tag:#x}"
        );
        entries.push(AclEntry {
            tag,
            perm: perm & 0o7,
            id,
        });
    }
    Ok(entries)
}

pub fn encode_acl(entries: &[AclEntry]) -> Vec<u8> {
    let mut sorted = entries.to_vec();
    sorted.sort_by_key(|e| e.sort_key());
    let mut buf = Vec::with_capacity(4 + sorted.len() * 8);
    buf.extend_from_slice(&POSIX_ACL_XATTR_VERSION.to_le_bytes());
    for entry in sorted {
        let id = match entry.tag {
            ACL_USER | ACL_GROUP => entry.id,
            _ => ACL_UNDEFINED_ID,
        };
        buf.extend_from_slice(&entry.tag.to_le_bytes());
        buf.extend_from_slice(&(entry.perm & 0o7).to_le_bytes());
        buf.extend_from_slice(&id.to_le_bytes());
    }
    buf
}

pub fn minimal_acl_from_mode(mode: u32) -> Vec<AclEntry> {
    vec![
        AclEntry {
            tag: ACL_USER_OBJ,
            perm: ((mode >> 6) & 0o7) as u16,
            id: ACL_UNDEFINED_ID,
        },
        AclEntry {
            tag: ACL_GROUP_OBJ,
            perm: ((mode >> 3) & 0o7) as u16,
            id: ACL_UNDEFINED_ID,
        },
        AclEntry {
            tag: ACL_OTHER,
            perm: (mode & 0o7) as u16,
            id: ACL_UNDEFINED_ID,
        },
    ]
}

/// Inserts or updates `ACL_GROUP(gid) = perm` and recalculates `ACL_MASK` per `setfacl` semantics
/// (union of `ACL_GROUP_OBJ`, all `ACL_USER`, and all `ACL_GROUP` permissions).
pub fn upsert_group_entry(entries: &mut Vec<AclEntry>, gid: u32, perm: u16) {
    let perm = perm & 0o7;
    if let Some(existing) = entries
        .iter_mut()
        .find(|e| e.tag == ACL_GROUP && e.id == gid)
    {
        existing.perm = perm;
    } else {
        entries.push(AclEntry {
            tag: ACL_GROUP,
            perm,
            id: gid,
        });
    }
    recalculate_mask(entries);
}

/// Removes `ACL_GROUP(gid)` if present. If no named `ACL_USER` or `ACL_GROUP` entries remain,
/// drops `ACL_MASK` to return to a minimal 3-entry ACL; otherwise recalculates `ACL_MASK`.
pub fn remove_group_entry(entries: &mut Vec<AclEntry>, gid: u32) -> bool {
    let before = entries.len();
    entries.retain(|e| !(e.tag == ACL_GROUP && e.id == gid));
    if entries.len() == before {
        return false;
    }
    let has_named = entries
        .iter()
        .any(|e| matches!(e.tag, ACL_USER | ACL_GROUP));
    if !has_named {
        entries.retain(|e| e.tag != ACL_MASK);
    } else {
        recalculate_mask(entries);
    }
    true
}

fn recalculate_mask(entries: &mut Vec<AclEntry>) {
    let mut union_perm = 0u16;
    for e in entries.iter() {
        if matches!(e.tag, ACL_GROUP_OBJ | ACL_USER | ACL_GROUP) {
            union_perm |= e.perm & 0o7;
        }
    }
    if let Some(mask) = entries.iter_mut().find(|e| e.tag == ACL_MASK) {
        mask.perm = union_perm;
    } else {
        entries.push(AclEntry {
            tag: ACL_MASK,
            perm: union_perm,
            id: ACL_UNDEFINED_ID,
        });
    }
}

pub fn has_group_deny_rule(entries: &[AclEntry], gid: u32) -> bool {
    entries
        .iter()
        .any(|e| e.tag == ACL_GROUP && e.id == gid && (e.perm & 0o7) == 0)
}

/// Evaluates whether a peer user in supplementary group `peer_gid` (who is NOT `owner_uid`)
/// would have execute/traverse (`X=1`) or read (`R=4`) access under POSIX ACL evaluation order.
pub fn peer_effective_perm(
    mode: u32,
    file_gid: u32,
    acl: Option<&[AclEntry]>,
    peer_primary_gid: u32,
    isolation_gid: u32,
) -> u16 {
    let Some(entries) = acl else {
        let group_match = file_gid == peer_primary_gid || file_gid == isolation_gid;
        return if group_match {
            ((mode >> 3) & 0o7) as u16
        } else {
            (mode & 0o7) as u16
        };
    };
    let mask = entries
        .iter()
        .find(|e| e.tag == ACL_MASK)
        .map(|e| e.perm & 0o7)
        .unwrap_or(0o7);
    let mut matched_group = false;
    let mut union_perm = 0u16;
    for e in entries {
        match e.tag {
            ACL_GROUP_OBJ if file_gid == peer_primary_gid || file_gid == isolation_gid => {
                matched_group = true;
                union_perm |= e.perm & 0o7;
            }
            ACL_GROUP if e.id == peer_primary_gid || e.id == isolation_gid => {
                matched_group = true;
                union_perm |= e.perm & 0o7;
            }
            _ => {}
        }
    }
    if matched_group {
        union_perm & mask
    } else {
        entries
            .iter()
            .find(|e| e.tag == ACL_OTHER)
            .map(|e| e.perm & 0o7)
            .unwrap_or((mode & 0o7) as u16)
    }
}

#[derive(Debug)]
pub enum XattrError {
    Unsupported(io::Error),
    Io(io::Error),
}

impl std::fmt::Display for XattrError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unsupported(e) => write!(f, "filesystem does not support POSIX ACLs ({e})"),
            Self::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for XattrError {}

fn is_xattr_unsupported(raw_os_error: Option<i32>) -> bool {
    matches!(
        raw_os_error,
        Some(libc::EOPNOTSUPP | libc::ENOSYS)
    )
}

pub fn read_access_acl_xattr(path: &Path) -> std::result::Result<Option<Vec<u8>>, XattrError> {
    let c_path = CString::new(path.as_os_str().as_bytes())
        .map_err(|e| XattrError::Io(io::Error::new(io::ErrorKind::InvalidInput, e)))?;
    let c_name = CString::new(POSIX_ACL_XATTR_ACCESS).expect("static CString");

    let mut buf = vec![0u8; 512];
    loop {
        // SAFETY: c_path and c_name are valid NUL-terminated strings; buf points to writable memory of buf.len().
        let len = unsafe {
            libc::getxattr(
                c_path.as_ptr(),
                c_name.as_ptr(),
                buf.as_mut_ptr().cast(),
                buf.len(),
            )
        };
        if len >= 0 {
            buf.truncate(len as usize);
            return Ok(Some(buf));
        }
        let err = io::Error::last_os_error();
        match err.raw_os_error() {
            Some(libc::ENODATA) => return Ok(None),
            Some(libc::ERANGE) => {
                if buf.len() >= 64 * 1024 {
                    return Err(XattrError::Io(err));
                }
                buf.resize(buf.len() * 2, 0);
            }
            code if is_xattr_unsupported(code) => return Err(XattrError::Unsupported(err)),
            _ => return Err(XattrError::Io(err)),
        }
    }
}

pub fn write_access_acl_xattr(path: &Path, data: &[u8]) -> std::result::Result<(), XattrError> {
    let c_path = CString::new(path.as_os_str().as_bytes())
        .map_err(|e| XattrError::Io(io::Error::new(io::ErrorKind::InvalidInput, e)))?;
    let c_name = CString::new(POSIX_ACL_XATTR_ACCESS).expect("static CString");
    // SAFETY: c_path and c_name are valid NUL-terminated strings; data points to data.len() bytes.
    let rc = unsafe {
        libc::setxattr(
            c_path.as_ptr(),
            c_name.as_ptr(),
            data.as_ptr().cast(),
            data.len(),
            0,
        )
    };
    if rc == 0 {
        return Ok(());
    }
    let err = io::Error::last_os_error();
    if is_xattr_unsupported(err.raw_os_error()) {
        Err(XattrError::Unsupported(err))
    } else {
        Err(XattrError::Io(err))
    }
}

pub fn remove_access_acl_xattr(path: &Path) -> std::result::Result<(), XattrError> {
    let c_path = CString::new(path.as_os_str().as_bytes())
        .map_err(|e| XattrError::Io(io::Error::new(io::ErrorKind::InvalidInput, e)))?;
    let c_name = CString::new(POSIX_ACL_XATTR_ACCESS).expect("static CString");
    // SAFETY: c_path and c_name are valid NUL-terminated strings.
    let rc = unsafe { libc::removexattr(c_path.as_ptr(), c_name.as_ptr()) };
    if rc == 0 {
        return Ok(());
    }
    let err = io::Error::last_os_error();
    match err.raw_os_error() {
        Some(libc::ENODATA) => Ok(()),
        code if is_xattr_unsupported(code) => Err(XattrError::Unsupported(err)),
        _ => Err(XattrError::Io(err)),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnsureAclOutcome {
    AlreadyPresent,
    Applied,
    /// Filesystem does not support POSIX ACLs, but directory mode already denies group & other (`mode & 0o077 == 0` or `mode & 0o011 == 0`).
    FallbackModeSufficient,
}

/// Ensures `g:<gid>:---` is present on `dir`, reading back to verify.
/// If the directory's owning group is `gid` and its `ACL_GROUP_OBJ` grants execute/read,
/// returns an error because POSIX ACL union semantics would allow access.
pub fn ensure_group_deny_acl(dir: &Path, gid: u32) -> Result<EnsureAclOutcome> {
    let meta = std::fs::symlink_metadata(dir)
        .with_context(|| format!("inspect directory {}", dir.display()))?;
    ensure!(
        meta.is_dir(),
        "isolated root {} must be a directory (not a symlink or file)",
        dir.display()
    );
    let mode = meta.mode();
    ensure!(
        meta.gid() != gid || ((mode >> 3) & 0o7) == 0,
        "目录 {} 的属组不能是隔离组 (gid={gid}) 且带有组访问权限（当前 mode {:04o}），否则拒绝型 ACL 会因属组权限并集而失效",
        dir.display(),
        mode & 0o777
    );

    let existing_raw = match read_access_acl_xattr(dir) {
        Ok(raw) => raw,
        Err(XattrError::Unsupported(err)) => {
            if (mode & 0o011) == 0 {
                return Ok(EnsureAclOutcome::FallbackModeSufficient);
            }
            bail!(
                "目录 {} 所在文件系统不支持 POSIX ACL ({err})，且当前权限 {:04o} 允许非属主进入；请挂载 ACL 支持或执行 `chmod 700 {}`",
                dir.display(),
                mode & 0o777,
                dir.display()
            );
        }
        Err(XattrError::Io(err)) => {
            return Err(err).with_context(|| format!("read POSIX ACL on {}", dir.display()));
        }
    };

    let mut entries = match existing_raw {
        Some(raw) => decode_acl(&raw)
            .with_context(|| format!("decode POSIX ACL on {}", dir.display()))?,
        None => minimal_acl_from_mode(mode),
    };

    if meta.gid() == gid
        && entries
            .iter()
            .any(|e| e.tag == ACL_GROUP_OBJ && (e.perm & 0o7) != 0)
    {
        bail!(
            "目录 {} 的属组为隔离组 (gid={gid}) 且 ACL_GROUP_OBJ 非空，拒绝型组 ACL 无法生效",
            dir.display()
        );
    }

    if has_group_deny_rule(&entries, gid) {
        return Ok(EnsureAclOutcome::AlreadyPresent);
    }

    upsert_group_entry(&mut entries, gid, 0);
    let encoded = encode_acl(&entries);
    match write_access_acl_xattr(dir, &encoded) {
        Ok(()) => {}
        Err(XattrError::Unsupported(err)) => {
            if (mode & 0o011) == 0 {
                return Ok(EnsureAclOutcome::FallbackModeSufficient);
            }
            bail!(
                "目录 {} 所在文件系统不支持写入 POSIX ACL ({err})，且当前权限 {:04o} 允许其他实例进入；请执行 `chmod 700 {}`",
                dir.display(),
                mode & 0o777,
                dir.display()
            );
        }
        Err(XattrError::Io(err)) => {
            return Err(err).with_context(|| format!("write POSIX ACL on {}", dir.display()));
        }
    }

    // Read back and verify kernel stored the deny entry!
    let verify_raw = read_access_acl_xattr(dir)
        .map_err(|e| anyhow::anyhow!("read back POSIX ACL on {}: {e}", dir.display()))?
        .with_context(|| {
            format!(
                "POSIX ACL xattr disappeared after setxattr on {}",
                dir.display()
            )
        })?;
    let verified = decode_acl(&verify_raw)?;
    ensure!(
        has_group_deny_rule(&verified, gid),
        "POSIX ACL read-back verification failed on {}: missing g:{gid}:---",
        dir.display()
    );
    Ok(EnsureAclOutcome::Applied)
}

/// Removes `g:<gid>` from `dir`'s POSIX ACL (used by `instance remove`).
pub fn remove_group_deny_acl(dir: &Path, gid: u32) -> Result<bool> {
    let raw = match read_access_acl_xattr(dir) {
        Ok(Some(raw)) => raw,
        Ok(None) | Err(XattrError::Unsupported(_)) => return Ok(false),
        Err(XattrError::Io(err)) => {
            return Err(err).with_context(|| format!("read POSIX ACL on {}", dir.display()));
        }
    };
    let mut entries = decode_acl(&raw)?;
    if !remove_group_entry(&mut entries, gid) {
        return Ok(false);
    }
    if entries.len() == 3 && !entries.iter().any(|e| e.tag == ACL_MASK) {
        // Restore plain mode permissions when reverting to minimal 3-entry ACL.
        let _ = remove_access_acl_xattr(dir);
        let user_p = entries
            .iter()
            .find(|e| e.tag == ACL_USER_OBJ)
            .map_or(7, |e| e.perm as u32);
        let group_p = entries
            .iter()
            .find(|e| e.tag == ACL_GROUP_OBJ)
            .map_or(0, |e| e.perm as u32);
        let other_p = entries
            .iter()
            .find(|e| e.tag == ACL_OTHER)
            .map_or(0, |e| e.perm as u32);
        let meta = std::fs::symlink_metadata(dir)?;
        let special = meta.mode() & 0o7000;
        let new_mode = special | (user_p << 6) | (group_p << 3) | other_p;
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(new_mode))?;
    } else {
        let encoded = encode_acl(&entries);
        write_access_acl_xattr(dir, &encoded)
            .map_err(|e| anyhow::anyhow!("update POSIX ACL on {}: {e}", dir.display()))?;
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_decode_roundtrip_and_mask_recalculation() -> Result<()> {
        let mut entries = minimal_acl_from_mode(0o755);
        assert_eq!(entries.len(), 3);
        upsert_group_entry(&mut entries, 988, 0);
        assert!(has_group_deny_rule(&entries, 988));

        // Mask should be union of GROUP_OBJ (0o5) and GROUP(988)=0 -> 0o5
        let mask = entries.iter().find(|e| e.tag == ACL_MASK).unwrap();
        assert_eq!(mask.perm, 0o5);

        // Add another named user with rwx (0o7) -> mask becomes 0o7
        entries.push(AclEntry {
            tag: ACL_USER,
            perm: 0o7,
            id: 1005,
        });
        upsert_group_entry(&mut entries, 988, 0);
        let mask = entries.iter().find(|e| e.tag == ACL_MASK).unwrap();
        assert_eq!(mask.perm, 0o7);

        let bytes = encode_acl(&entries);
        assert_eq!(bytes.len(), 4 + 6 * 8);
        let decoded = decode_acl(&bytes)?;
        // Verify canonical tag order: USER_OBJ, USER, GROUP_OBJ, GROUP, MASK, OTHER
        let tags: Vec<u16> = decoded.iter().map(|e| e.tag).collect();
        assert_eq!(
            tags,
            vec![
                ACL_USER_OBJ,
                ACL_USER,
                ACL_GROUP_OBJ,
                ACL_GROUP,
                ACL_MASK,
                ACL_OTHER
            ]
        );
        assert!(has_group_deny_rule(&decoded, 988));

        // Peer in group 988 (primary group 1002 != file_gid 1001) gets 0 effective perm even on 0755!
        assert_eq!(peer_effective_perm(0o755, 1001, Some(&decoded), 1002, 988), 0);
        // Normal user (not in 988, primary group 1003) still gets OTHER = 0o5!
        assert_eq!(peer_effective_perm(0o755, 1001, Some(&decoded), 1003, 1003), 0o5);

        // Removing group 988 while named user 1005 still exists keeps ACL_MASK
        let mut copy = decoded.clone();
        assert!(remove_group_entry(&mut copy, 988));
        assert!(!has_group_deny_rule(&copy, 988));
        assert!(copy.iter().any(|e| e.tag == ACL_MASK));

        // Removing from a 5-entry ACL (USER_OBJ, GROUP_OBJ, GROUP, MASK, OTHER) drops ACL_MASK back to minimal 3 entries
        let mut simple = minimal_acl_from_mode(0o750);
        upsert_group_entry(&mut simple, 988, 0);
        assert_eq!(simple.len(), 5);
        assert!(remove_group_entry(&mut simple, 988));
        assert_eq!(simple.len(), 3);
        assert!(!simple.iter().any(|e| e.tag == ACL_MASK));
        Ok(())
    }

    #[test]
    fn real_filesystem_xattr_roundtrip_or_graceful_skip() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path().join("home_alice");
        std::fs::create_dir(&dir)?;
        use std::os::unix::fs::PermissionsExt;
        // Set 0705 (`rwx---r-x`) so `dir.gid()` (current egid, guaranteed mapped even inside single-gid userns sandboxes)
        // has GROUP_OBJ == 0 while OTHER == 5, letting us test real kernel `setxattr(system.posix_acl_access)`!
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o705))?;
        let test_gid = unsafe { libc::getegid() };

        // Probe whether tmpdir supports system.posix_acl_access
        match read_access_acl_xattr(&dir) {
            Err(XattrError::Unsupported(_)) => {
                // Verify fallback check rejects 0705 and accepts 0700
                assert!(ensure_group_deny_acl(&dir, test_gid).is_err());
                std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
                assert_eq!(
                    ensure_group_deny_acl(&dir, test_gid)?,
                    EnsureAclOutcome::FallbackModeSufficient
                );
                return Ok(());
            }
            Err(XattrError::Io(e)) => return Err(e.into()),
            Ok(_) => {}
        }

        let outcome1 = ensure_group_deny_acl(&dir, test_gid)?;
        assert_eq!(outcome1, EnsureAclOutcome::Applied);
        let outcome2 = ensure_group_deny_acl(&dir, test_gid)?;
        assert_eq!(outcome2, EnsureAclOutcome::AlreadyPresent);

        // If `getfacl` is installed on the host, cross-check against its output!
        if let Ok(out) = std::process::Command::new("getfacl")
            .arg("-n")
            .arg("-p")
            .arg(&dir)
            .output()
            && out.status.success()
        {
            let text = String::from_utf8_lossy(&out.stdout);
            assert!(
                text.contains(&format!("group:{test_gid}:---")),
                "unexpected getfacl output:\n{text}"
            );
        }

        assert!(remove_group_deny_acl(&dir, test_gid)?);
        assert!(!remove_group_deny_acl(&dir, test_gid)?);
        Ok(())
    }
}

use std::fs::{File, Metadata};
use std::io::{self, Read, Seek, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use rustix::fs::{self, AtFlags, FlockOperation, Gid, Mode, OFlags, RenameFlags, Uid};
use rustix::io::Errno;
use sha2::{Digest, Sha256};

use super::verify_elf_header;

const INSTALL_DIR: [&str; 3] = ["usr", "local", "bin"];
const TARGET: &str = "aumn-agent";
const LOCK: &str = ".aumn-agent-update.lock";
const PRIVATE_MODE: u32 = 0o600;
const EXECUTABLE_MODE: u32 = 0o755;
const READ_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::NOFOLLOW)
    .union(OFlags::NONBLOCK)
    .union(OFlags::NOCTTY)
    .union(OFlags::CLOEXEC);

pub(super) struct Installation {
    root: PathBuf,
    path: PathBuf,
    dir: File,
    owner: Owner,
    running: Inode,
    #[cfg(test)]
    fail_final_sync: bool,
}

pub(super) struct Backup {
    pub(super) target: PathBuf,
    pub(super) path: PathBuf,
    pub(super) digest: String,
}

pub(super) struct Transaction<'a> {
    installation: &'a Installation,
    _lock: File,
    old: File,
}

pub(super) struct StagedFile<'a> {
    file: File,
    entry: StagedEntry<'a>,
}

struct StagedEntry<'a> {
    dir: &'a File,
    name: String,
    moved: bool,
}

#[derive(Clone, Copy)]
struct Owner {
    uid: Uid,
    gid: Gid,
}

#[derive(PartialEq, Eq)]
struct Inode(u64, u64);

impl Inode {
    fn of(metadata: &Metadata) -> Self {
        Self(metadata.dev(), metadata.ino())
    }
}

impl Installation {
    pub(super) fn preflight() -> Result<Self> {
        ensure!(
            rustix::process::geteuid() == Uid::ROOT,
            "update requires effective UID 0"
        );
        let running =
            std::fs::metadata("/proc/self/exe").context("identify the running executable")?;
        Self::open(
            Path::new("/"),
            Owner {
                uid: Uid::ROOT,
                gid: Gid::ROOT,
            },
            &running,
        )
    }

    fn open(root: &Path, owner: Owner, running: &Metadata) -> Result<Self> {
        let path = INSTALL_DIR
            .iter()
            .fold(root.to_path_buf(), |path, part| path.join(part));
        let installation = Self {
            root: root.to_path_buf(),
            path,
            dir: open_directory(root, owner)?,
            owner,
            running: Inode::of(running),
            #[cfg(test)]
            fail_final_sync: false,
        };
        installation.open_target()?;
        Ok(installation)
    }

    #[cfg(test)]
    pub(super) fn fixture(root: &Path, running: &Metadata, fail_final_sync: bool) -> Result<Self> {
        let owner = Owner {
            uid: rustix::process::geteuid(),
            gid: rustix::process::getegid(),
        };
        let mut installation = Self::open(root, owner, running)?;
        installation.fail_final_sync = fail_final_sync;
        Ok(installation)
    }

    pub(super) fn lock(&self) -> Result<Transaction<'_>> {
        self.verify_directory()?;
        let lock = self.open_lock().context("open .aumn-agent-update.lock")?;
        match fs::flock(&lock, FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => {}
            Err(Errno::WOULDBLOCK) => bail!("installation lock is busy"),
            Err(error) => return Err(error).context("acquire installation lock"),
        }
        let old = self
            .open_target()
            .context("recheck installation under lock")?;
        Ok(Transaction {
            installation: self,
            _lock: lock,
            old,
        })
    }

    fn open_lock(&self) -> Result<File> {
        let lock = match open_entry(&self.dir, LOCK) {
            Ok(lock) => lock,
            Err(Errno::NOENT) => {
                // Publish the lock with its final owner and mode even under a strict umask.
                let mut staged = StagedFile::new(&self.dir, self.owner)?;
                match staged.entry.publish(LOCK) {
                    Ok(()) => staged.file,
                    Err(Errno::EXIST) => open_entry(&self.dir, LOCK)?,
                    Err(error) => return Err(error.into()),
                }
            }
            Err(error) => return Err(error.into()),
        };
        self.owner
            .verify(&lock.metadata()?, PRIVATE_MODE, "installation lock")?;
        Ok(lock)
    }

    fn open_target(&self) -> Result<File> {
        let path = self.path.join(TARGET);
        let file =
            open_entry(&self.dir, TARGET).with_context(|| format!("open {}", path.display()))?;
        let metadata = file.metadata()?;
        ensure!(
            Inode::of(&metadata) == self.running,
            "installation inode differs from the running executable; rerun from {}",
            path.display()
        );
        self.owner
            .verify(&metadata, EXECUTABLE_MODE, "installed executable")?;
        match fs::fgetxattr_query(&file, "security.capability") {
            Err(Errno::NODATA | Errno::OPNOTSUPP) => Ok(file),
            Ok(_) => bail!("installed executable has custom file capabilities"),
            Err(error) => Err(error).context("check installed executable file capabilities"),
        }
    }

    fn verify_directory(&self) -> Result<()> {
        let current = open_directory(&self.root, self.owner)?;
        ensure!(
            Inode::of(&current.metadata()?) == Inode::of(&self.dir.metadata()?),
            "installation directory changed; rerun from {}",
            self.path.join(TARGET).display()
        );
        Ok(())
    }

    fn sync_after_replace(&self) -> io::Result<()> {
        #[cfg(test)]
        if self.fail_final_sync {
            return Err(Errno::IO.into());
        }
        self.dir.sync_all()
    }
}

impl<'a> Transaction<'a> {
    pub(super) fn stage(&self) -> Result<StagedFile<'a>> {
        StagedFile::new(&self.installation.dir, self.installation.owner)
            .context("stage binary asset")
    }

    pub(super) fn commit(
        mut self,
        mut candidate: StagedFile<'a>,
        size: u64,
        digest: &str,
    ) -> Result<Backup> {
        let installation = self.installation;
        candidate
            .verify_binary(size, digest)
            .context("verify staged binary")?;
        installation
            .owner
            .set(&candidate.file, EXECUTABLE_MODE)
            .context("set executable owner and mode")?;
        candidate
            .file
            .sync_all()
            .context("sync staged executable")?;
        let StagedFile { file, mut entry } = candidate;
        // Closing the writable descriptor before rename allows immediate execve of the new file.
        drop(file);

        let backup = self.save_backup().context("save rollback backup")?;
        installation.verify_directory()?;
        installation
            .open_target()
            .context("recheck executable before replacement")?;
        fs::renameat(
            &installation.dir,
            entry.name.as_str(),
            &installation.dir,
            TARGET,
        )
        .context("atomically replace installed executable")?;
        entry.moved = true;
        installation.sync_after_replace().with_context(|| {
            format!(
                "已替换 {}，持久性未确认。备份 {}，SHA-256 {}",
                backup.target.display(),
                backup.path.display(),
                backup.digest
            )
        })?;
        Ok(backup)
    }

    fn save_backup(&mut self) -> Result<Backup> {
        let installation = self.installation;
        let dir = &installation.dir;
        let mut staged = StagedFile::new(dir, installation.owner)?;
        let digest =
            copy_and_hash(&mut self.old, &mut staged.file).context("copy old executable")?;
        let name = format!(".aumn-agent.previous.{digest}");
        staged.file.sync_all().context("sync rollback bytes")?;
        match staged.entry.publish(&name) {
            Ok(()) => {}
            Err(Errno::EXIST) => {
                let mut existing = open_entry(dir, &name).context("open existing backup")?;
                installation.owner.verify(
                    &existing.metadata()?,
                    PRIVATE_MODE,
                    "existing backup",
                )?;
                ensure!(
                    copy_and_hash(&mut existing, io::sink())? == digest,
                    "existing backup SHA-256 mismatch"
                );
                existing.sync_all().context("sync existing backup")?;
            }
            Err(error) => return Err(error).context("publish rollback backup"),
        }
        drop(staged);
        dir.sync_all().context("sync backup directory")?;
        Ok(Backup {
            target: installation.path.join(TARGET),
            path: installation.path.join(name),
            digest,
        })
    }
}

impl<'a> StagedFile<'a> {
    fn new(dir: &'a File, owner: Owner) -> Result<Self> {
        let name = format!(".aumn-agent-update.{:032x}.tmp", rand::random::<u128>());
        let file = fs::openat(
            dir,
            name.as_str(),
            READ_FLAGS | OFlags::RDWR | OFlags::CREATE | OFlags::EXCL,
            Mode::from_raw_mode(PRIVATE_MODE),
        )?;
        let staged = Self {
            file: file.into(),
            entry: StagedEntry {
                dir,
                name,
                moved: false,
            },
        };
        owner.set(&staged.file, PRIVATE_MODE)?;
        Ok(staged)
    }

    pub(super) fn file_mut(&mut self) -> &mut File {
        &mut self.file
    }

    fn verify_binary(&mut self, size: u64, digest: &str) -> Result<()> {
        ensure!(
            self.file.metadata()?.len() == size,
            "staged binary size mismatch"
        );
        self.file.rewind()?;
        let mut hash = Sha256::new();
        io::copy(&mut self.file, &mut hash)?;
        ensure!(
            format!("{:x}", hash.finalize()) == digest,
            "binary SHA-256 mismatch"
        );
        self.file.rewind()?;
        let mut header = [0; 64];
        self.file
            .read_exact(&mut header)
            .context("read complete ELF header")?;
        verify_elf_header(&header)
    }
}

impl StagedEntry<'_> {
    fn publish(&mut self, name: &str) -> rustix::io::Result<()> {
        fs::renameat_with(
            self.dir,
            self.name.as_str(),
            self.dir,
            name,
            RenameFlags::NOREPLACE,
        )?;
        self.moved = true;
        Ok(())
    }
}

impl Drop for StagedEntry<'_> {
    fn drop(&mut self) {
        if !self.moved {
            let _ = fs::unlinkat(self.dir, self.name.as_str(), AtFlags::empty());
        }
    }
}

impl Owner {
    fn verify(self, metadata: &Metadata, mode: u32, label: &str) -> Result<()> {
        ensure!(
            metadata.is_file()
                && self.matches(metadata)
                && metadata.mode() & 0o7777 == mode
                && metadata.nlink() == 1,
            "{label} needs a single-link regular file owned by {}:{} with mode {mode:04o}",
            self.uid.as_raw(),
            self.gid.as_raw()
        );
        Ok(())
    }

    fn set(self, file: &File, mode: u32) -> Result<()> {
        if !self.matches(&file.metadata()?) {
            fs::fchown(file, Some(self.uid), Some(self.gid))?;
        }
        fs::fchmod(file, Mode::from_raw_mode(mode))?;
        Ok(())
    }

    fn matches(self, metadata: &Metadata) -> bool {
        metadata.uid() == self.uid.as_raw() && metadata.gid() == self.gid.as_raw()
    }
}

fn open_entry(dir: &File, name: &str) -> rustix::io::Result<File> {
    Ok(fs::openat(dir, name, READ_FLAGS, Mode::empty())?.into())
}

fn open_directory(root: &Path, owner: Owner) -> Result<File> {
    let flags = READ_FLAGS | OFlags::DIRECTORY;
    let mut path = root.to_path_buf();
    let mut dir = File::from(
        fs::open(root, flags, Mode::empty()).with_context(|| format!("open {}", root.display()))?,
    );
    verify_directory_owner(&dir, &path, owner)?;
    for component in INSTALL_DIR {
        path.push(component);
        dir = fs::openat(&dir, component, flags, Mode::empty())
            .with_context(|| format!("open {}", path.display()))?
            .into();
        verify_directory_owner(&dir, &path, owner)?;
    }
    Ok(dir)
}

fn verify_directory_owner(dir: &File, path: &Path, owner: Owner) -> Result<()> {
    let metadata = dir.metadata()?;
    ensure!(
        metadata.uid() == owner.uid.as_raw() && metadata.mode() & 0o022 == 0,
        "unsafe ownership or permissions for installation directory {}",
        path.display()
    );
    Ok(())
}

fn copy_and_hash(mut source: impl Read, mut destination: impl Write) -> io::Result<String> {
    let mut hash = Sha256::new();
    let mut buffer = [0; 64 * 1024];
    loop {
        let size = match source.read(&mut buffer) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            result => result?,
        };
        if size == 0 {
            return Ok(format!("{:x}", hash.finalize()));
        }
        destination.write_all(&buffer[..size])?;
        hash.update(&buffer[..size]);
    }
}

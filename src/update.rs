mod github;
mod install;
#[cfg(test)]
mod tests;

use std::cmp::Ordering;

use anyhow::{Context, Result, ensure};
use semver::Version;

use self::github::GitHub;
use self::install::{Backup, Installation};

#[tokio::main(flavor = "current_thread")]
pub(super) async fn run(check: bool) -> Result<()> {
    let installation = if check {
        None
    } else {
        Some(Installation::preflight().context("update installation preflight")?)
    };
    let current = stable_version(env!("CARGO_PKG_VERSION")).context("invalid build version")?;
    let outcome = update(&GitHub::new()?, current, installation.as_ref()).await?;
    outcome.report();
    Ok(())
}

struct Outcome {
    current: Version,
    latest: Version,
    backup: Option<Backup>,
}

impl Outcome {
    fn report(self) {
        if let Some(backup) = self.backup {
            println!(
                "已从 {} 更新至 {}\n安装 {}\n备份 {}\nSHA-256 {}",
                self.current,
                self.latest,
                backup.target.display(),
                backup.path.display(),
                backup.digest
            );
            return;
        }
        let status = match self.latest.cmp(&self.current) {
            Ordering::Greater => "有可用更新",
            Ordering::Equal => "已是渠道版本",
            Ordering::Less => "本地版本领先",
        };
        println!("{status}（本地 {}，渠道 {}）", self.current, self.latest);
    }
}

async fn update(
    github: &GitHub,
    current: Version,
    installation: Option<&Installation>,
) -> Result<Outcome> {
    let release = github.latest().await?;
    let backup = if let Some(installation) = installation
        && release.version > current
    {
        let transaction = installation.lock()?;
        github.verify_checksum(&release).await?;
        let mut candidate = transaction.stage()?;
        github
            .download_binary(&release, candidate.file_mut())
            .await?;
        Some(transaction.commit(candidate, release.binary.size, &release.binary.digest)?)
    } else {
        None
    };
    Ok(Outcome {
        current,
        latest: release.version,
        backup,
    })
}

fn stable_version(text: &str) -> Result<Version> {
    let version = Version::parse(text).ok();
    version
        .filter(|v| v.pre.is_empty() && v.build.is_empty() && v.to_string() == text)
        .context("expected canonical stable MAJOR.MINOR.PATCH")
}

fn is_sha256(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn verify_elf_header(header: &[u8; 64]) -> Result<()> {
    let elf_type = u16::from_le_bytes([header[16], header[17]]);
    ensure!(
        header.starts_with(b"\x7fELF\x02\x01\x01")
            && matches!(elf_type, 2 | 3)
            && header[18..20] == [62, 0]
            && header[20..24] == [1, 0, 0, 0]
            && header[52..54] == [64, 0],
        "binary needs a valid little-endian ELF64 x86-64 executable header"
    );
    Ok(())
}

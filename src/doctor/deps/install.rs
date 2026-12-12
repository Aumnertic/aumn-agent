use std::env::consts::{ARCH, OS};
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{IsTerminal, Seek};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;

use super::releases::{Release, release};
use super::{CoderTool, Plan, available, clean_command, probe};

const MAX_ARCHIVE: u64 = 160 * 1024 * 1024;
const SYSTEM_PATH: &str = "/usr/bin:/bin:/usr/sbin:/sbin";

impl Plan {
    pub(super) fn check_unpacker(&mut self) {
        if self.tools.is_empty() {
            return;
        }
        for package in ["tar", "gzip"] {
            if !available(package, Some(OsStr::new(SYSTEM_PATH))) {
                self.system.insert(package);
            }
        }
    }

    pub(super) fn describe(&self) {
        if !self.system.is_empty() {
            match self.system_command() {
                Some(args) => println!("[SYSTEM] 需 --system · {}", args.join(" ")),
                None => println!(
                    "[MANUAL] 请用系统包管理器安装 {}",
                    self.system.iter().copied().collect::<Vec<_>>().join(" ")
                ),
            }
        }
        for &tool in &self.tools {
            match release(tool, OS, ARCH) {
                Some(pkg) => println!(
                    "[INSTALL] {} {} → {}",
                    tool.name(),
                    pkg.version,
                    tool.managed_path().display()
                ),
                None => println!("[MANUAL] 请为 {OS}/{ARCH} 安装 {}", tool.name()),
            }
        }
    }

    pub(super) async fn apply(&self, system: bool) -> bool {
        let mut installed = false;
        if system
            && !self.system.is_empty()
            && let Some(args) = self.system_command()
        {
            match install_system(&args).await {
                Ok(()) => installed = true,
                Err(err) => println!("[FAIL] 系统依赖 · {err}"),
            }
        }
        for &tool in &self.tools {
            let Some(pkg) = release(tool, OS, ARCH) else {
                continue;
            };
            match install(tool, &pkg).await {
                Ok(()) => {
                    installed = true;
                    println!("[OK] 已安装 {}", tool.managed_path().display());
                }
                Err(err) => println!("[FAIL] {} · {err}", tool.name()),
            }
        }
        installed
    }

    fn system_command(&self) -> Option<Vec<&'static str>> {
        let mut args = match OS {
            "macos" if available("brew", std::env::var_os("PATH").as_deref()) => {
                vec!["brew", "install"]
            }
            "linux" if available("/usr/bin/apt-get", None) => vec![
                "/usr/bin/apt-get",
                "install",
                "-y",
                "--no-remove",
                "--no-install-recommends",
            ],
            "linux" if available("/usr/bin/dnf", None) => vec!["/usr/bin/dnf", "install", "-y"],
            "linux" if available("/usr/bin/pacman", None) => {
                vec!["/usr/bin/pacman", "-S", "--needed", "--noconfirm"]
            }
            "linux" if available("/sbin/apk", None) => vec!["/sbin/apk", "add"],
            _ => return None,
        };
        let manager = args[0];
        for &package in &self.system {
            args.push(match (manager, package) {
                ("brew", "nodejs") => "node",
                ("brew" | "/usr/bin/pacman", "python3") => "python",
                _ => package,
            });
        }
        // SAFETY: geteuid takes no arguments and has no memory side effects.
        if OS == "linux" && unsafe { libc::geteuid() } != 0 {
            args.insert(0, "/usr/bin/sudo");
            if !std::io::stdin().is_terminal() {
                args.insert(1, "-n");
            }
        }
        Some(args)
    }
}

async fn install_system(args: &[&str]) -> Result<()> {
    let mut cmd = clean_command(args[0]);
    if OS == "linux" {
        cmd.env("PATH", SYSTEM_PATH);
    } else {
        cmd.env("HOMEBREW_NO_AUTO_UPDATE", "1");
    }
    let status = cmd
        .current_dir("/")
        .args(&args[1..])
        .status()
        .await
        .context("无法启动系统包管理器，请按计划手动安装")?;
    ensure!(status.success(), "安装失败，{status}");
    Ok(())
}

async fn install(tool: CoderTool, pkg: &Release) -> Result<()> {
    ensure!(
        ["tar", "gzip"]
            .iter()
            .all(|name| available(name, Some(OsStr::new(SYSTEM_PATH)))),
        "请先安装系统 tar 和 gzip，或使用 --system"
    );
    if tool == CoderTool::CodexAcp {
        ensure!(
            available("node", std::env::var_os("PATH").as_deref()),
            "适配器需要 Node.js，请先安装或使用 --system"
        );
    }
    let dest = tool.managed_path();
    let dir = dest.parent().context("缺少安装目录")?;
    ensure!(dir.is_absolute(), "需要有效的 HOME");
    for path in [dir.parent().context("缺少依赖目录")?, dir] {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path)?;
        ensure!(path.symlink_metadata()?.is_dir(), "安装目录不能是符号链接");
    }
    ensure!(
        fs::symlink_metadata(&dest).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound),
        "目标路径已存在或不可访问，未覆盖 {}",
        dest.display()
    );

    println!("[GET] {} {}", tool.name(), pkg.version);
    let client = reqwest::Client::builder()
        .user_agent(concat!("aumn-agent/", env!("CARGO_PKG_VERSION")))
        .https_only(true)
        .connect_timeout(Duration::from_secs(15))
        .read_timeout(Duration::from_secs(45))
        .timeout(Duration::from_secs(600))
        .build()?;
    let response = client
        .get(&pkg.url)
        .send()
        .await
        .context("下载失败，请检查网络连接")?;
    let archive = download(response, dir, pkg.sha256).await?;
    unpack(tool, archive, &pkg.member, &dest).await
}

async fn download(mut response: reqwest::Response, dir: &Path, expected: &str) -> Result<File> {
    ensure!(
        response.status() == reqwest::StatusCode::OK,
        "下载失败，HTTP {}",
        response.status()
    );
    let declared = response
        .headers()
        .get(reqwest::header::CONTENT_LENGTH)
        .map(|value| value.to_str()?.parse::<u64>().map_err(anyhow::Error::from))
        .transpose()
        .context("安装包长度无效")?;
    ensure!(declared.is_none_or(|n| n <= MAX_ARCHIVE), "安装包过大");
    let mut file = tokio::fs::File::from_std(tempfile::tempfile_in(dir)?);
    let mut received = 0u64;
    let mut sha = Sha256::new();
    while let Some(bytes) = response.chunk().await.context("安装包下载中断")? {
        received += bytes.len() as u64;
        ensure!(received <= declared.unwrap_or(MAX_ARCHIVE), "安装包过大");
        sha.update(&bytes);
        file.write_all(&bytes).await?;
    }
    ensure!(declared.is_none_or(|n| n == received), "安装包下载不完整");
    ensure!(
        format!("{:x}", sha.finalize()) == expected,
        "安装包 SHA-256 校验失败"
    );
    file.flush().await?;
    let mut file = file.into_std().await;
    file.rewind()?;
    Ok(file)
}

async fn unpack(tool: CoderTool, archive: File, member: &str, dest: &Path) -> Result<()> {
    // Extract exactly one member to an already-open file. tar never picks
    // the destination path, permissions or owner. Probe before publication.
    let dir = dest.parent().context("缺少安装目录")?;
    let suffix = if tool == CoderTool::CodexAcp {
        ".mjs"
    } else {
        ""
    };
    let tmp = tempfile::Builder::new().suffix(suffix).tempfile_in(dir)?;
    let status = tokio::time::timeout(
        Duration::from_secs(90),
        clean_command("tar")
            .env("PATH", SYSTEM_PATH)
            .args(["-xzOf", "-", member])
            .stdin(archive)
            .stdout(tmp.as_file().try_clone()?)
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .status(),
    )
    .await
    .context("解压超时")?
    .context("请安装系统 tar 和 gzip")?;
    ensure!(
        status.success() && tmp.as_file().metadata()?.len() > 0,
        "安装包解压失败"
    );
    tmp.as_file()
        .set_permissions(fs::Permissions::from_mode(0o700))?;
    tmp.as_file().sync_all()?;
    let tmp = tmp.into_temp_path();
    probe(tool, &tmp)
        .await
        .context("新程序试运行失败，未安装")?;
    tmp.persist_noclobber(dest)
        .context("无法发布安装文件，已有文件不会被覆盖")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    #[tokio::test]
    async fn validates_bytes_and_size_before_extraction() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let body = b"release-archive";
        let digest = format!("{:x}", Sha256::digest(body));
        let response = |status, size| {
            reqwest::Response::from(
                hyper::Response::builder()
                    .status(status)
                    .header("Content-Length", size)
                    .body(body.to_vec())
                    .unwrap(),
            )
        };
        for (status, size, hash) in [
            (404, body.len() as u64, digest.as_str()),
            (200, MAX_ARCHIVE + 1, digest.as_str()),
            (200, body.len() as u64 - 1, digest.as_str()),
            (200, body.len() as u64 + 1, digest.as_str()),
            (200, body.len() as u64, "wrong-digest"),
        ] {
            assert!(
                download(response(status, size), temp.path(), hash)
                    .await
                    .is_err()
            );
        }
        let mut checked = download(response(200, body.len() as u64), temp.path(), &digest).await?;
        let mut bytes = Vec::new();
        checked.read_to_end(&mut bytes)?;
        assert_eq!(bytes, body);
        drop(checked);
        assert_eq!(temp.path().read_dir()?.count(), 0);
        Ok(())
    }

    #[tokio::test]
    async fn publishes_only_working_binaries_and_never_clobbers_existing_files() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let dest = root.join("installed");
        let archive = |script: &str| -> Result<File> {
            fs::write(root.join("cli"), script)?;
            let status = std::process::Command::new("tar")
                .current_dir(root)
                .args(["-czf", "fixture.tgz", "cli"])
                .status()?;
            assert!(status.success());
            Ok(File::open(root.join("fixture.tgz"))?)
        };
        for (script, member) in [("#!/bin/sh\nexit 1\n", "cli"), ("data", "wrong-member")] {
            assert!(
                unpack(CoderTool::Codex, archive(script)?, member, &dest)
                    .await
                    .is_err()
            );
            assert!(!dest.exists());
            assert_eq!(root.read_dir()?.count(), 2);
        }
        let valid = "#!/bin/sh\ntest \"$1\" = --version\n";
        unpack(CoderTool::Codex, archive(valid)?, "cli", &dest).await?;
        assert_eq!(dest.metadata()?.permissions().mode() & 0o777, 0o700);
        assert!(
            unpack(
                CoderTool::Codex,
                archive("#!/bin/sh\nexit 0\n")?,
                "cli",
                &dest
            )
            .await
            .is_err()
        );
        assert_eq!(fs::read_to_string(&dest)?, valid);
        assert_eq!(root.read_dir()?.count(), 3);
        Ok(())
    }
}

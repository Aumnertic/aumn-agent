use std::collections::VecDeque;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use reqwest::Url;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

use super::github::{BINARY_NAME, CHECKSUM_NAME, GitHub};
use super::install::Installation;
use super::{stable_version, update};

const REPO_PATH: &str = "/repos/Aumnertic/aumn-agent";
const OLD: &[u8] = b"original installed bytes";
const LOCK: &str = ".aumn-agent-update.lock";
const CDN_URL: &str =
    "https://release-assets.githubusercontent.com/download?sig=private-fixture-url";

struct Reply {
    status: u16,
    body: Vec<u8>,
    headers: Vec<(&'static str, String)>,
    content_length: bool,
    delay: Duration,
}

impl Reply {
    fn bytes(bytes: &[u8]) -> Self {
        Self {
            status: 200,
            body: bytes.to_vec(),
            headers: Vec::new(),
            content_length: true,
            delay: Duration::ZERO,
        }
    }

    fn json(value: &Value) -> Self {
        Self::bytes(&serde_json::to_vec(value).unwrap())
    }

    fn status(status: u16) -> Self {
        Self {
            status,
            ..Self::bytes(b"fixture-token private-fixture-url")
        }
    }

    fn redirect(location: &str) -> Self {
        Self::status(302).header("Location", location)
    }

    fn header(mut self, name: &'static str, value: &str) -> Self {
        self.headers.push((name, value.to_owned()));
        self
    }

    fn without_length(mut self) -> Self {
        self.content_length = false;
        self
    }

    fn delay(mut self, millis: u64) -> Self {
        self.delay = Duration::from_millis(millis);
        self
    }
}

struct Server {
    origin: Url,
    requests: Arc<Mutex<Vec<String>>>,
    task: JoinHandle<()>,
}

impl Server {
    async fn start(replies: impl IntoIterator<Item = Reply>) -> Self {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let origin = Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
        let mut replies: VecDeque<_> = replies.into_iter().collect();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let trace = requests.clone();
        let task = tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") {
                    assert!(request.len() < 16 * 1024);
                    request.push(stream.read_u8().await.unwrap());
                }
                trace
                    .lock()
                    .unwrap()
                    .push(String::from_utf8(request).unwrap());
                let reply = replies.pop_front().unwrap_or_else(|| Reply::status(500));
                let mut head =
                    format!("HTTP/1.1 {} fixture\r\nConnection: close\r\n", reply.status);
                if reply.content_length {
                    head.push_str(&format!("Content-Length: {}\r\n", reply.body.len()));
                }
                for (name, value) in reply.headers {
                    head.push_str(&format!("{name}: {value}\r\n"));
                }
                head.push_str("\r\n");
                if stream.write_all(head.as_bytes()).await.is_ok() {
                    tokio::time::sleep(reply.delay).await;
                    let _ = stream.write_all(&reply.body).await;
                }
            }
        });
        Self {
            origin,
            requests,
            task,
        }
    }

    fn client(&self) -> GitHub {
        let secs = Duration::from_secs(5);
        GitHub::test_client(self.origin.clone(), secs, secs, secs)
    }

    fn count(&self) -> usize {
        self.requests.lock().unwrap().len()
    }

    fn request(&self, index: usize, path: &str, accept: Option<&str>) {
        let requests = self.requests.lock().unwrap();
        let request = requests[index].to_ascii_lowercase();
        assert!(request.starts_with(&format!("get {} http/1.1\r\n", path.to_ascii_lowercase())));
        assert!(request.contains("\r\naccept-encoding: identity\r\n"));
        assert!(request.contains("\r\nuser-agent: aumn-agent/"));
        assert!(!request.contains("\r\ncookie:") && !request.contains("\r\nreferer:"));
        if let Some(accept) = accept {
            assert!(request.contains(&format!("\r\naccept: {accept}\r\n")));
            assert!(request.contains("\r\nauthorization: bearer fixture-token\r\n"));
            assert!(request.contains("\r\nx-github-api-version: 2026-03-10\r\n"));
        } else {
            assert!(
                !request.contains("\r\nauthorization:")
                    && !request.contains("\r\nx-github-api-version:")
            );
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

struct Layout {
    root: TempDir,
    dir: PathBuf,
    target: PathBuf,
    old_inode: u64,
}

impl Layout {
    fn new() -> Result<Self> {
        let root = tempfile::tempdir()?;
        let dir = root.path().join("usr/local/bin");
        fs::create_dir_all(&dir)?;
        let target = dir.join("aumn-agent");
        write_mode(&target, OLD, 0o755)?;
        let old_inode = fs::metadata(&target)?.ino();
        Ok(Self {
            root,
            dir,
            target,
            old_inode,
        })
    }

    fn installation(&self) -> Result<Installation> {
        self.installation_with_final_sync_failure(false)
    }

    fn installation_with_final_sync_failure(&self, fail: bool) -> Result<Installation> {
        Installation::fixture(self.root.path(), &fs::symlink_metadata(&self.target)?, fail)
    }

    fn backup(&self) -> PathBuf {
        self.dir
            .join(format!(".aumn-agent.previous.{}", digest(OLD)))
    }

    fn assert_no_staging(&self) -> Result<()> {
        for entry in fs::read_dir(&self.dir)? {
            assert!(!entry?.file_name().to_string_lossy().ends_with(".tmp"));
        }
        Ok(())
    }

    fn assert_unchanged(&self) -> Result<()> {
        assert_eq!(fs::metadata(&self.target)?.ino(), self.old_inode);
        assert_eq!(fs::read(&self.target)?, OLD);
        self.assert_no_staging()
    }
}

fn write_mode(path: &Path, bytes: &[u8], mode: u32) -> Result<()> {
    fs::write(path, bytes)?;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
    Ok(())
}

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn candidate_header() -> Vec<u8> {
    let mut elf = vec![0; 64];
    elf[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
    elf[16] = 3;
    elf[18] = 62;
    elf[20] = 1;
    elf[52] = 64;
    elf
}

fn candidate_with_marker(root: &Path) -> Result<(Vec<u8>, PathBuf)> {
    let marker = root.join("candidate-ran");
    let source = root.join("candidate.c");
    let path = root.join("candidate");
    let name = marker
        .as_os_str()
        .as_encoded_bytes()
        .iter()
        .map(u8::to_string)
        .collect::<Vec<_>>()
        .join(",");
    fs::write(
        &source,
        format!(
            "#include <stdio.h>\nint main(void) {{ const char path[] = {{{name},0}}; FILE *f = fopen(path, \"w\"); if (f) fclose(f); return 0; }}\n"
        ),
    )?;
    let result = Command::new("cc")
        .arg(&source)
        .arg("-o")
        .arg(&path)
        .output()?;
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    Ok((fs::read(path)?, marker))
}

fn checksum(bytes: &[u8]) -> Vec<u8> {
    format!("{}  {BINARY_NAME}\n", digest(bytes)).into_bytes()
}

fn repository() -> Reply {
    Reply::json(&json!({"id": 1488098128_u64, "full_name": "aumnertic/AUMN-agent"}))
}

fn release(tag: &str, binary: &[u8], checksum: &[u8]) -> Value {
    json!({
        "id": 7,
        "tag_name": tag,
        "published_at": "2026-12-08T12:00:00Z",
        "draft": false,
        "prerelease": false,
        "assets": [
            {"name": BINARY_NAME, "id": 8, "size": binary.len(), "state": "uploaded", "digest": format!("sha256:{}", digest(binary))},
            {"name": CHECKSUM_NAME, "id": 9, "size": checksum.len(), "state": "uploaded", "digest": format!("sha256:{}", digest(checksum))},
            {"name": "unrelated", "size": "ignored", "digest": null}
        ],
        "url": "https://example.invalid/private-fixture-url"
    })
}

fn assert_error<T>(result: Result<T>, expected: &str) -> String {
    let Err(error) = result else {
        panic!("expected {expected}")
    };
    let error = format!("{error:#}");
    assert!(error.contains(expected), "{error}");
    assert!(
        !error.contains("fixture-token") && !error.contains("private-fixture-url"),
        "{error}"
    );
    error
}

#[tokio::test]
async fn public_update_checks_metadata_and_assets_without_authorization() -> Result<()> {
    let candidate = candidate_header();
    let sum = checksum(&candidate);
    let metadata = release("v0.4.2", &candidate, &sum);
    let server = Server::start([repository(), Reply::json(&metadata), Reply::bytes(&sum)]).await;
    let github = server.client().without_authorization();
    let release = github.latest().await?;
    github.verify_checksum(&release).await?;
    assert_eq!(server.count(), 3);
    for request in server.requests.lock().unwrap().iter() {
        let headers = request.to_ascii_lowercase();
        assert!(!headers.contains("\r\nauthorization:"));
        assert!(headers.contains("\r\nx-github-api-version:"));
    }
    Ok(())
}

#[tokio::test]
async fn compares_stable_semver_and_uses_only_metadata_for_check_equal_and_older() -> Result<()> {
    let fixture = Layout::new()?;
    let installation = fixture.installation()?;
    let candidate = candidate_header();
    let checksum = checksum(&candidate);
    for (current, tag, write) in [
        ("0.2.0", "v0.3.0", false),
        ("0.3.9", "v0.3.10", false),
        ("0.3.10", "v0.3.10", true),
        ("0.3.10", "v0.3.9", true),
    ] {
        let metadata = release(tag, &candidate, &checksum);
        let server = Server::start([repository(), Reply::json(&metadata)]).await;
        let outcome = update(
            &server.client(),
            stable_version(current)?,
            write.then_some(&installation),
        )
        .await?;
        assert_eq!(outcome.latest.to_string(), &tag[1..]);
        assert_eq!(outcome.current.to_string(), current);
        assert_eq!(outcome.latest > outcome.current, !write);
        assert!(outcome.backup.is_none());
        assert_eq!(server.count(), 2);
        server.request(0, REPO_PATH, Some("application/vnd.github+json"));
        server.request(
            1,
            &format!("{REPO_PATH}/releases/latest"),
            Some("application/vnd.github+json"),
        );
        assert!(!fixture.dir.join(LOCK).exists());
        fixture.assert_unchanged()?;
    }
    Ok(())
}

#[tokio::test]
async fn rejects_wrong_repository_http_errors_and_unstable_or_incomplete_metadata() {
    let candidate = candidate_header();
    let checksum = checksum(&candidate);
    let valid = release("v0.3.0", &candidate, &checksum);
    for reply in [
        Reply::json(&json!({"id": 1, "full_name": "Aumnertic/aumn-agent"})),
        Reply::json(&json!({"id": 1488098128_u64, "full_name": "other/repo"})),
    ] {
        let server = Server::start([reply]).await;
        assert_error(server.client().latest().await, "repository identity");
        assert_eq!(server.count(), 1);
    }
    for status in [301, 302, 401, 403, 404, 429] {
        let server = Server::start([
            repository(),
            Reply::status(status).header("Location", CDN_URL),
        ])
        .await;
        assert_error(server.client().latest().await, &format!("HTTP {status}"));
        assert_eq!(server.count(), 2);
    }
    for (field, value, reason) in [
        ("/tag_name", json!("0.3.0"), "v prefix"),
        ("/tag_name", json!("v0.03.0"), "stable Release tag"),
        (
            "/tag_name",
            json!("v0.3.0+private-fixture-url"),
            "stable Release tag",
        ),
        ("/tag_name", json!("v0.3.0-rc.1"), "stable Release tag"),
        ("/tag_name", json!("v0.3"), "stable Release tag"),
        ("/draft", json!(true), "published stable Release"),
        ("/prerelease", json!(true), "published stable Release"),
        ("/published_at", Value::Null, "published stable Release"),
        (
            "/published_at",
            json!("private-fixture-url"),
            "invalid JSON",
        ),
        ("/id", json!(0), "positive ID"),
        ("/assets/0/name", json!("other"), "missing Release asset"),
        ("/assets/0/state", json!("new"), "is not uploaded"),
        ("/assets/0/size", json!(268435457), "invalid size"),
        ("/assets/0/size", json!(0), "invalid size"),
        ("/assets/0/digest", Value::Null, "invalid SHA-256 digest"),
        (
            "/assets/0/digest",
            json!("sha256:private-fixture-url"),
            "invalid SHA-256 digest",
        ),
        ("/assets/1/size", json!(1024), "wrong checksum asset size"),
        ("/assets/1/id", json!(8), "IDs must be distinct"),
        ("/assets/1/id", json!(0), "invalid ID"),
        (
            "/assets/2",
            valid["assets"][0].clone(),
            "duplicate Release asset",
        ),
    ] {
        let mut metadata = valid.clone();
        *metadata.pointer_mut(field).unwrap() = value;
        let server = Server::start([repository(), Reply::json(&metadata)]).await;
        assert_error(server.client().latest().await, reason);
        assert_eq!(server.count(), 2);
    }
}

#[tokio::test]
async fn installs_verified_bytes_retains_old_inode_and_reuses_matching_backup() -> Result<()> {
    let layout = Layout::new()?;
    let (binary, marker) = candidate_with_marker(layout.root.path())?;
    let checksum = checksum(&binary);
    let metadata = release("v0.3.10", &binary, &checksum);
    for preexisting_backup in [false, true] {
        let layout = Layout::new()?;
        let backup = layout.backup();
        if preexisting_backup {
            write_mode(&backup, OLD, 0o600)?;
        }
        let original_backup_inode = fs::metadata(&backup).ok().map(|metadata| metadata.ino());
        let installation = layout.installation()?;
        let mut held_old = File::open(&layout.target)?;
        let server = if preexisting_backup {
            Server::start([
                repository(),
                Reply::json(&metadata),
                Reply::bytes(&checksum),
                Reply::bytes(&binary),
            ])
            .await
        } else {
            Server::start([
                repository(),
                Reply::json(&metadata),
                Reply::redirect(CDN_URL),
                Reply::bytes(&checksum).without_length(),
                Reply::redirect(CDN_URL),
                Reply::bytes(&binary).without_length(),
            ])
            .await
        };
        let (stop, done) = std::sync::mpsc::channel::<()>();
        let observer_target = layout.target.clone();
        let expected = binary.clone();
        let observer = std::thread::spawn(move || -> io::Result<()> {
            while matches!(done.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty)) {
                let bytes = fs::read(&observer_target)?;
                assert!(bytes == OLD || bytes == expected);
                std::thread::yield_now();
            }
            Ok(())
        });
        let outcome = update(
            &server.client(),
            stable_version("0.3.9")?,
            Some(&installation),
        )
        .await;
        drop(stop);
        observer.join().unwrap()?;
        let outcome = outcome?;
        let backup_result = outcome.backup.unwrap();
        assert_eq!(backup_result.target, layout.target);
        assert_eq!(backup_result.path, backup);
        assert_eq!(backup_result.digest, digest(OLD));
        let installed = fs::metadata(&layout.target)?;
        assert_ne!(installed.ino(), layout.old_inode);
        assert_eq!(installed.mode() & 0o7777, 0o755);
        assert_eq!(installed.uid(), rustix::process::geteuid().as_raw());
        assert_eq!(installed.gid(), rustix::process::getegid().as_raw());
        assert_eq!(installed.nlink(), 1);
        assert_eq!(fs::read(&layout.target)?, binary);
        assert_eq!(fs::read(&backup)?, OLD);
        assert_eq!(fs::metadata(&backup)?.mode() & 0o7777, 0o600);
        assert_eq!(fs::metadata(layout.dir.join(LOCK))?.mode() & 0o7777, 0o600);
        if let Some(inode) = original_backup_inode {
            assert_eq!(fs::metadata(&backup)?.ino(), inode);
        }
        let mut old = Vec::new();
        held_old.read_to_end(&mut old)?;
        assert_eq!(old, OLD);
        assert!(!marker.exists());
        layout.assert_no_staging()?;
        server.request(
            2,
            &format!("{REPO_PATH}/releases/assets/9"),
            Some("application/octet-stream"),
        );
        if preexisting_backup {
            assert_eq!(server.count(), 4);
            server.request(
                3,
                &format!("{REPO_PATH}/releases/assets/8"),
                Some("application/octet-stream"),
            );
        } else {
            assert_eq!(server.count(), 6);
            server.request(3, "/download?sig=private-fixture-url", None);
            server.request(
                4,
                &format!("{REPO_PATH}/releases/assets/8"),
                Some("application/octet-stream"),
            );
            server.request(5, "/download?sig=private-fixture-url", None);
        }
    }
    let invalid_backup = layout.backup();
    write_mode(&invalid_backup, b"backup collision", 0o600)?;
    let server = Server::start([
        repository(),
        Reply::json(&metadata),
        Reply::bytes(&checksum),
        Reply::bytes(&binary),
    ])
    .await;
    assert_error(
        update(
            &server.client(),
            stable_version("0.3.9")?,
            Some(&layout.installation()?),
        )
        .await,
        "existing backup SHA-256 mismatch",
    );
    assert!(!marker.exists());
    layout.assert_unchanged()?;
    Ok(())
}

#[tokio::test]
async fn refuses_untrusted_or_multiple_redirects_without_downloading_binary() -> Result<()> {
    let layout = Layout::new()?;
    let installation = layout.installation()?;
    let binary = candidate_header();
    let checksum = checksum(&binary);
    let metadata = release("v0.3.0", &binary, &checksum);
    for location in [
        "/download?sig=private-fixture-url",
        "https://example.invalid/download?sig=private-fixture-url",
        "http://release-assets.githubusercontent.com/download?sig=private-fixture-url",
        "https://release-assets.githubusercontent.com:8443/download?sig=private-fixture-url",
        "https://release-assets.githubusercontent.com.example.invalid/download?sig=private-fixture-url",
        "https://@release-assets.githubusercontent.com/download?sig=private-fixture-url",
        "https://release-assets.githubusercontent.com/download#private-fixture-url",
    ] {
        let server = Server::start([
            repository(),
            Reply::json(&metadata),
            Reply::redirect(location),
        ])
        .await;
        assert_error(
            update(
                &server.client(),
                stable_version("0.2.0")?,
                Some(&installation),
            )
            .await,
            "asset Location",
        );
        assert_eq!(server.count(), 3);
        layout.assert_unchanged()?;
    }
    let server = Server::start([
        repository(),
        Reply::json(&metadata),
        Reply::redirect(CDN_URL).header("Location", CDN_URL),
    ])
    .await;
    assert_error(
        update(
            &server.client(),
            stable_version("0.2.0")?,
            Some(&installation),
        )
        .await,
        "duplicate HTTP location",
    );
    assert_eq!(server.count(), 3);
    let server = Server::start([
        repository(),
        Reply::json(&metadata),
        Reply::redirect(CDN_URL),
        Reply::redirect(CDN_URL),
    ])
    .await;
    assert_error(
        update(
            &server.client(),
            stable_version("0.2.0")?,
            Some(&installation),
        )
        .await,
        "HTTP 302",
    );
    assert_eq!(server.count(), 4);
    layout.assert_unchanged()?;
    Ok(())
}

#[tokio::test]
async fn validates_checksum_before_binary_request_and_cleans_failed_binary_downloads() -> Result<()>
{
    let layout = Layout::new()?;
    let installation = layout.installation()?;
    let binary = candidate_header();
    let good_checksum = checksum(&binary);
    let metadata = release("v0.3.0", &binary, &good_checksum);
    let mut wrong_name = good_checksum.clone();
    wrong_name[66] = b'x';
    let disagrees = checksum(b"another binary");
    let mut other_binary = binary.clone();
    other_binary[18] = 3;

    for (metadata, reply, reason) in [
        (
            metadata.clone(),
            Reply::bytes(&wrong_name),
            "checksum asset SHA-256",
        ),
        (
            release("v0.3.0", &binary, &wrong_name),
            Reply::bytes(&wrong_name),
            "invalid checksum asset format",
        ),
        (
            release("v0.3.0", &binary, &disagrees),
            Reply::bytes(&disagrees),
            "disagrees with checksum",
        ),
    ] {
        let server = Server::start([repository(), Reply::json(&metadata), reply]).await;
        assert_error(
            update(
                &server.client(),
                stable_version("0.2.0")?,
                Some(&installation),
            )
            .await,
            reason,
        );
        assert_eq!(server.count(), 3);
        layout.assert_unchanged()?;
    }

    for (metadata, checksum, reply, reason) in [
        (
            metadata.clone(),
            good_checksum.clone(),
            Reply::bytes(&binary).header("Content-Encoding", "gzip"),
            "identity encoded",
        ),
        (
            metadata.clone(),
            good_checksum.clone(),
            Reply::bytes(b"short"),
            "Content-Length disagrees",
        ),
        (
            metadata.clone(),
            good_checksum.clone(),
            Reply::bytes(&binary)
                .without_length()
                .header("Content-Length", "-1"),
            "download binary",
        ),
        (
            metadata.clone(),
            good_checksum.clone(),
            Reply::bytes(b"short")
                .without_length()
                .header("Content-Length", "64"),
            "download binary",
        ),
        (
            metadata.clone(),
            good_checksum.clone(),
            Reply::bytes(b"short").without_length(),
            "body length disagrees",
        ),
        (
            metadata.clone(),
            good_checksum.clone(),
            Reply::bytes(&[0; 100]).without_length(),
            "body exceeds download limit",
        ),
        (
            metadata,
            good_checksum,
            Reply::bytes(&other_binary),
            "binary SHA-256 mismatch",
        ),
        (
            release("v0.3.0", &other_binary, &checksum(&other_binary)),
            checksum(&other_binary),
            Reply::bytes(&other_binary),
            "ELF64 x86-64",
        ),
    ] {
        let server = Server::start([
            repository(),
            Reply::json(&metadata),
            Reply::bytes(&checksum),
            reply,
        ])
        .await;
        assert_error(
            update(
                &server.client(),
                stable_version("0.2.0")?,
                Some(&installation),
            )
            .await,
            reason,
        );
        assert_eq!(server.count(), 4);
        layout.assert_unchanged()?;
        assert!(!layout.backup().exists());
    }
    Ok(())
}

#[tokio::test]
async fn limits_json_size_json_duration_idle_read_and_total_download_time() -> Result<()> {
    let large = vec![b' '; 256 * 1024 + 1];
    for reply in [Reply::bytes(&large), Reply::bytes(&large).without_length()] {
        let server = Server::start([reply]).await;
        assert_error(server.client().latest().await, "exceeds download limit");
        assert_eq!(server.count(), 1);
    }
    let short = Duration::from_millis(100);
    let long = Duration::from_secs(2);
    for (read, json, reason) in [
        (short, long, "read timed out"),
        (long, short, "deadline exceeded"),
    ] {
        let server = Server::start([repository().delay(600)]).await;
        let client = GitHub::test_client(server.origin.clone(), read, json, long);
        assert_error(client.latest().await, reason);
        assert_eq!(server.count(), 1);
    }

    let layout = Layout::new()?;
    let binary = candidate_header();
    let checksum = checksum(&binary);
    let metadata = release("v0.3.0", &binary, &checksum);
    let server = Server::start([
        repository(),
        Reply::json(&metadata),
        Reply::bytes(&checksum),
        Reply::redirect(CDN_URL),
        Reply::bytes(&binary).delay(850),
    ])
    .await;
    let client = GitHub::test_client(
        server.origin.clone(),
        long,
        long,
        Duration::from_millis(450),
    );
    assert_error(
        update(
            &client,
            stable_version("0.2.0")?,
            Some(&layout.installation()?),
        )
        .await,
        "HTTP deadline exceeded",
    );
    assert_eq!(server.count(), 5);
    layout.assert_unchanged()?;
    Ok(())
}

#[tokio::test]
async fn reports_tls_failure_without_exposing_request_data() -> Result<()> {
    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await?;
    let origin = Url::parse(&format!("https://{}", listener.local_addr()?))?;
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut hello = [0; 5];
        stream.read_exact(&mut hello).await.unwrap();
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
            .await
            .unwrap();
    });
    let limit = Duration::from_secs(3);
    let client = GitHub::test_client(origin, limit, limit, limit);
    assert_error(client.latest().await, "connection or TLS validation failed");
    server.await?;
    Ok(())
}

#[test]
fn rejects_unsafe_directories_current_files_locks_and_backups() -> Result<()> {
    let layout = Layout::new()?;
    fs::set_permissions(&layout.dir, fs::Permissions::from_mode(0o775))?;
    assert_error(layout.installation(), "unsafe ownership or permissions");
    fs::set_permissions(&layout.dir, fs::Permissions::from_mode(0o755))?;
    let moved = layout.root.path().join("moved");
    fs::rename(&layout.dir, &moved)?;
    symlink(&moved, &layout.dir)?;
    assert_error(layout.installation(), "open");
    fs::remove_file(&layout.dir)?;
    fs::rename(moved, &layout.dir)?;

    let linked = layout.dir.join("link-source");
    fs::hard_link(&layout.target, &linked)?;
    assert_error(layout.installation(), "single-link regular file");
    fs::remove_file(&linked)?;
    fs::rename(&layout.target, &linked)?;
    symlink(&linked, &layout.target)?;
    assert_error(layout.installation(), "open");
    fs::remove_file(&layout.target)?;
    fs::create_dir(&layout.target)?;
    assert_error(layout.installation(), "single-link regular file");
    fs::remove_dir(&layout.target)?;
    fs::rename(&linked, &layout.target)?;

    let installation = layout.installation()?;
    let lock = layout.dir.join(LOCK);
    write_mode(&linked, b"do not overwrite", 0o600)?;
    for make_link in [false, true] {
        if make_link {
            fs::hard_link(&linked, &lock)?;
        } else {
            symlink(&linked, &lock)?;
        }
        assert_error(installation.lock(), "open .aumn-agent-update.lock");
        assert_eq!(fs::read(&linked)?, b"do not overwrite");
        fs::remove_file(&lock)?;
    }
    write_mode(&lock, b"", 0o644)?;
    assert_error(installation.lock(), "with mode 0600");
    fs::remove_file(&lock)?;

    let binary = candidate_header();
    for make_link in [false, true] {
        let backup = layout.backup();
        if make_link {
            fs::hard_link(&linked, &backup)?;
        } else {
            symlink(&linked, &backup)?;
        }
        let transaction = installation.lock()?;
        let mut staged = transaction.stage()?;
        staged.file_mut().write_all(&binary)?;
        assert_error(
            transaction.commit(staged, binary.len() as u64, &digest(&binary)),
            "save rollback backup",
        );
        layout.assert_unchanged()?;
        assert_eq!(fs::read(&linked)?, b"do not overwrite");
        fs::remove_file(&backup)?;
    }
    Ok(())
}

#[test]
fn shared_nonblocking_lock_serializes_writers_and_stale_inodes_are_rejected() -> Result<()> {
    let layout = Layout::new()?;
    let installation = layout.installation()?;
    let transaction = installation.lock()?;
    assert_error(installation.lock(), "installation lock is busy");
    let status = Command::new("flock")
        .arg("-xn")
        .arg(layout.dir.join(LOCK))
        .arg("/bin/true")
        .status()?;
    assert_eq!(status.code(), Some(1));
    drop(transaction);
    let replaced = layout.dir.join("replacement");
    write_mode(&replaced, b"newer installed by a different writer", 0o755)?;
    fs::rename(replaced, &layout.target)?;
    assert_error(installation.lock(), "rerun from");
    assert_eq!(
        fs::read(&layout.target)?,
        b"newer installed by a different writer"
    );
    layout.assert_no_staging()?;
    Ok(())
}

#[test]
fn distinguishes_failed_rename_from_failed_directory_sync_after_replacement() -> Result<()> {
    let binary = candidate_header();
    let layout = Layout::new()?;
    let installation = layout.installation()?;
    let transaction = installation.lock()?;
    let mut staged = transaction.stage()?;
    staged.file_mut().write_all(&binary)?;
    let path = fs::read_dir(&layout.dir)?
        .find_map(|entry| {
            let path = entry.unwrap().path();
            (path.extension().is_some_and(|ext| ext == "tmp")).then_some(path)
        })
        .unwrap();
    fs::remove_file(path)?;
    assert_error(
        transaction.commit(staged, binary.len() as u64, &digest(&binary)),
        "atomically replace installed executable",
    );
    layout.assert_unchanged()?;
    assert_eq!(fs::read(layout.backup())?, OLD);

    let installation = layout.installation_with_final_sync_failure(true)?;
    let transaction = installation.lock()?;
    let mut staged = transaction.stage()?;
    staged.file_mut().write_all(&binary)?;
    let error = assert_error(
        transaction.commit(staged, binary.len() as u64, &digest(&binary)),
        "持久性未确认",
    );
    assert!(error.contains(layout.backup().to_str().unwrap()) && error.contains(&digest(OLD)));
    assert_ne!(fs::metadata(&layout.target)?.ino(), layout.old_inode);
    assert_eq!(fs::read(&layout.target)?, binary);
    assert_eq!(fs::read(layout.backup())?, OLD);
    layout.assert_no_staging()?;
    Ok(())
}

#[tokio::test]
async fn preserves_installed_bytes_when_staging_runs_out_of_space() -> Result<()> {
    struct FullDisk<'a>(&'a mut File);

    impl Write for FullDisk<'_> {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if self.0.metadata()?.len() == 0 {
                self.0.write(&bytes[..bytes.len().min(1)])
            } else {
                Err(io::Error::from_raw_os_error(libc::ENOSPC))
            }
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let layout = Layout::new()?;
    let installation = layout.installation()?;
    let binary = candidate_header();
    let checksum = checksum(&binary);
    let metadata = release("v0.3.0", &binary, &checksum);
    let server = Server::start([
        repository(),
        Reply::json(&metadata),
        Reply::bytes(&checksum),
        Reply::bytes(&binary),
    ])
    .await;
    let client = server.client();
    let release = client.latest().await?;
    let error = async {
        let transaction = installation.lock()?;
        client.verify_checksum(&release).await?;
        let mut staged = transaction.stage()?;
        client
            .download_binary(&release, &mut FullDisk(staged.file_mut()))
            .await
    }
    .await;
    assert_error(error, "write downloaded bytes");
    assert_eq!(server.count(), 4);
    layout.assert_unchanged()?;
    assert!(!layout.backup().exists());
    Ok(())
}

#[test]
fn abrupt_exit_before_replacement_leaves_old_bytes_and_releases_lock() -> Result<()> {
    const FIXTURE: &str = "AUMN_AGENT_TEST_UPDATE_CRASH_ROOT";
    if let Some(root) = std::env::var_os(FIXTURE) {
        let root = PathBuf::from(root);
        assert_eq!(fs::read(root.join("crash-fixture"))?, b"crash fixture");
        let target = root.join("usr/local/bin/aumn-agent");
        let installation = Installation::fixture(&root, &fs::metadata(target)?, false)?;
        let transaction = installation.lock()?;
        let mut staged = transaction.stage()?;
        staged.file_mut().write_all(&candidate_header())?;
        // A forced exit leaves the same staged inode and bypasses Rust destructors.
        std::process::exit(72);
    }

    let layout = Layout::new()?;
    fs::write(layout.root.path().join("crash-fixture"), b"crash fixture")?;
    let child = Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "update::tests::abrupt_exit_before_replacement_leaves_old_bytes_and_releases_lock",
        ])
        .env(FIXTURE, layout.root.path())
        .output()?;
    assert_eq!(
        child.status.code(),
        Some(72),
        "{}",
        String::from_utf8_lossy(&child.stdout)
    );
    assert_eq!(fs::metadata(&layout.target)?.ino(), layout.old_inode);
    assert_eq!(fs::read(&layout.target)?, OLD);
    let leftover = fs::read_dir(&layout.dir)?
        .find_map(|entry| {
            let path = entry.unwrap().path();
            (path.extension().is_some_and(|ext| ext == "tmp")).then_some(path)
        })
        .unwrap();
    assert_eq!(fs::metadata(&leftover)?.mode() & 0o7777, 0o600);
    let installation = layout.installation()?;
    let transaction = installation.lock()?;
    let mut staged = transaction.stage()?;
    let binary = candidate_header();
    staged.file_mut().write_all(&binary)?;
    transaction.commit(staged, binary.len() as u64, &digest(&binary))?;
    assert_eq!(fs::read(&layout.target)?, binary);
    assert_eq!(fs::read(layout.backup())?, OLD);
    assert!(leftover.is_file());
    Ok(())
}

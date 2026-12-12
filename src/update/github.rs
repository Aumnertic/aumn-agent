use std::env::VarError;
use std::future::Future;
use std::io::Write;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail, ensure};
use reqwest::header::{
    ACCEPT, ACCEPT_ENCODING, AUTHORIZATION, CONTENT_ENCODING, CONTENT_LENGTH, HeaderMap,
    HeaderName, HeaderValue, LOCATION,
};
use reqwest::{Certificate, Client, Response, StatusCode, Url};
use semver::Version;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::time::{Instant, timeout_at};

use super::{is_sha256, stable_version};

const REPOSITORY: &str = "Aumnertic/aumn-agent";
const REPOSITORY_ID: u64 = 1_488_098_128;
const API: &str = "https://api.github.com/repos/Aumnertic/aumn-agent";
const API_VERSION: &str = "2026-03-10";
const CDN: &str = "release-assets.githubusercontent.com";
const TOKEN_ENV: &str = "AUMN_AGENT_UPDATE_TOKEN";
const JSON_ACCEPT: &str = "application/vnd.github+json";
const ASSET_ACCEPT: &str = "application/octet-stream";
const JSON_LIMIT: u64 = 256 * 1024;
const CHECKSUM_LIMIT: u64 = 1024;
const BINARY_LIMIT: u64 = 256 * 1024 * 1024;
pub(super) const BINARY_NAME: &str = "aumn-agent-x86_64-unknown-linux-musl";
pub(super) const CHECKSUM_NAME: &str = "aumn-agent-x86_64-unknown-linux-musl.sha256";
const CHECKSUM_SIZE: u64 = (64 + 2 + BINARY_NAME.len() + 1) as u64;

pub(super) struct GitHub {
    client: Client,
    authorization: Option<HeaderValue>,
    deadline: Instant,
    json_timeout: Duration,
    #[cfg(test)]
    test_origin: Option<Url>,
}

pub(super) struct Release {
    pub(super) version: Version,
    pub(super) binary: Asset,
    checksum: Asset,
}

pub(super) struct Asset {
    id: u64,
    pub(super) size: u64,
    pub(super) digest: String,
}

#[derive(Deserialize)]
struct RepositoryMetadata {
    id: u64,
    full_name: String,
}

#[derive(Deserialize)]
struct ReleaseMetadata {
    id: u64,
    tag_name: String,
    published_at: Option<jiff::Timestamp>,
    draft: bool,
    prerelease: bool,
    assets: Vec<Value>,
}

impl GitHub {
    pub(super) fn new() -> Result<Self> {
        let authorization = optional_authorization(std::env::var(TOKEN_ENV))?;
        let client = client_builder(Duration::from_secs(10))?
            .https_only(true)
            .build()
            .map_err(|_| anyhow!("could not initialize GitHub HTTPS client"))?;
        Ok(Self {
            client,
            authorization,
            deadline: Instant::now() + Duration::from_secs(120),
            json_timeout: Duration::from_secs(15),
            #[cfg(test)]
            test_origin: None,
        })
    }

    #[cfg(test)]
    pub(super) fn without_authorization(mut self) -> Self {
        self.authorization = None;
        self
    }

    #[cfg(test)]
    pub(super) fn test_client(
        origin: Url,
        read: Duration,
        json: Duration,
        total: Duration,
    ) -> Self {
        Self {
            client: client_builder(read).unwrap().build().unwrap(),
            authorization: Some(authorization("fixture-token").unwrap()),
            deadline: Instant::now() + total,
            json_timeout: json,
            test_origin: Some(origin),
        }
    }

    pub(super) async fn latest(&self) -> Result<Release> {
        let repo: RepositoryMetadata = self.json("").await.context("query GitHub repository")?;
        ensure!(
            repo.id == REPOSITORY_ID && repo.full_name.eq_ignore_ascii_case(REPOSITORY),
            "GitHub repository identity does not match {REPOSITORY}"
        );
        let release: ReleaseMetadata = self
            .json("/releases/latest")
            .await
            .context("query latest GitHub Release")?;
        release.validate().context("validate latest GitHub Release")
    }

    pub(super) async fn verify_checksum(&self, release: &Release) -> Result<()> {
        let mut bytes = Vec::new();
        self.asset(&release.checksum, CHECKSUM_LIMIT, &mut bytes)
            .await
            .context("download checksum asset")?;
        ensure!(
            format!("{:x}", Sha256::digest(&bytes)) == release.checksum.digest,
            "checksum asset SHA-256 does not match Release digest"
        );
        let suffix = format!("  {BINARY_NAME}\n");
        let digest = std::str::from_utf8(&bytes)
            .ok()
            .and_then(|line| line.strip_suffix(&suffix))
            .filter(|digest| is_sha256(digest))
            .context("invalid checksum asset format")?;
        ensure!(
            digest == release.binary.digest,
            "binary SHA-256 disagrees with checksum asset"
        );
        Ok(())
    }

    pub(super) async fn download_binary(
        &self,
        release: &Release,
        file: &mut impl Write,
    ) -> Result<()> {
        self.asset(&release.binary, BINARY_LIMIT, file)
            .await
            .context("download binary asset")
    }

    async fn json<T: DeserializeOwned>(&self, path: &str) -> Result<T> {
        let deadline = self.deadline.min(Instant::now() + self.json_timeout);
        within(deadline, async {
            let response = self.get(api_url(path), Some(JSON_ACCEPT)).await?;
            require_ok(&response)?;
            let mut bytes = Vec::new();
            read_body(response, JSON_LIMIT, None, &mut bytes).await?;
            serde_json::from_slice(&bytes)
                .map_err(|_| anyhow!("invalid JSON or missing required metadata"))
        })
        .await
    }

    async fn asset(&self, asset: &Asset, limit: u64, file: &mut impl Write) -> Result<()> {
        within(self.deadline, async {
            let url = api_url(&format!("/releases/assets/{}", asset.id));
            let mut response = self.get(url, Some(ASSET_ACCEPT)).await?;
            if response.status() == StatusCode::FOUND {
                let cdn = redirect_url(response.headers())?;
                drop(response);
                response = self
                    .get(cdn, None)
                    .await
                    .context("fetch GitHub asset CDN")?;
            }
            require_ok(&response)?;
            read_body(response, limit, Some(asset.size), file).await
        })
        .await
    }

    async fn get(&self, url: Url, api_accept: Option<&str>) -> Result<Response> {
        ensure!(Instant::now() < self.deadline, "HTTP deadline exceeded");
        #[cfg(test)]
        let url = if let Some(origin) = &self.test_origin {
            let mut routed = origin.clone();
            routed.set_path(url.path());
            routed.set_query(url.query());
            routed
        } else {
            url
        };

        let mut request = self.client.get(url).header(ACCEPT_ENCODING, "identity");
        if let Some(accept) = api_accept {
            request = request
                .header("X-GitHub-Api-Version", API_VERSION)
                .header(ACCEPT, accept);
            if let Some(auth) = &self.authorization {
                request = request.header(AUTHORIZATION, auth.clone());
            }
        }
        request.send().await.map_err(transport_error)
    }
}

impl ReleaseMetadata {
    fn validate(self) -> Result<Release> {
        ensure!(
            self.id > 0 && self.published_at.is_some() && !self.draft && !self.prerelease,
            "expected a published stable Release with a positive ID"
        );
        let tag = self
            .tag_name
            .strip_prefix('v')
            .context("Release tag needs a v prefix")?;
        let version = stable_version(tag).context("invalid stable Release tag")?;
        let binary = self.asset(BINARY_NAME, BINARY_LIMIT)?;
        let checksum = self.asset(CHECKSUM_NAME, CHECKSUM_LIMIT)?;
        ensure!(
            binary.id != checksum.id,
            "Release asset IDs must be distinct"
        );
        ensure!(checksum.size == CHECKSUM_SIZE, "wrong checksum asset size");
        Ok(Release {
            version,
            binary,
            checksum,
        })
    }

    fn asset(&self, name: &str, limit: u64) -> Result<Asset> {
        let mut matches = self
            .assets
            .iter()
            .filter(|asset| asset["name"].as_str() == Some(name));
        let asset = matches
            .next()
            .with_context(|| format!("missing Release asset {name}"))?;
        ensure!(matches.next().is_none(), "duplicate Release asset {name}");
        ensure!(
            asset["state"].as_str() == Some("uploaded"),
            "Release asset {name} is not uploaded"
        );
        let id = asset["id"]
            .as_u64()
            .filter(|&id| id > 0)
            .with_context(|| format!("invalid ID for Release asset {name}"))?;
        let size = asset["size"]
            .as_u64()
            .filter(|&size| (1..=limit).contains(&size))
            .with_context(|| format!("invalid size for Release asset {name}"))?;
        let digest = asset["digest"]
            .as_str()
            .and_then(|digest| digest.strip_prefix("sha256:"))
            .filter(|digest| is_sha256(digest))
            .with_context(|| format!("invalid SHA-256 digest for Release asset {name}"))?
            .to_owned();
        Ok(Asset { id, size, digest })
    }
}

fn client_builder(read_timeout: Duration) -> Result<reqwest::ClientBuilder> {
    let roots = webpki_root_certs::TLS_SERVER_ROOT_CERTS
        .iter()
        .map(|cert| Certificate::from_der(cert.as_ref()))
        .collect::<reqwest::Result<Vec<_>>>()
        .map_err(|_| anyhow!("invalid compiled-in TLS trust roots"))?;
    Ok(Client::builder()
        .tls_backend_rustls()
        .tls_certs_only(roots)
        .user_agent(concat!("aumn-agent/", env!("CARGO_PKG_VERSION")))
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .pool_max_idle_per_host(0)
        .referer(false)
        .no_gzip()
        .no_brotli()
        .no_deflate()
        .no_zstd()
        .connect_timeout(Duration::from_secs(5))
        .read_timeout(read_timeout))
}

fn optional_authorization(token: Result<String, VarError>) -> Result<Option<HeaderValue>> {
    match token {
        Ok(value) => authorization(&value).map(Some),
        Err(VarError::NotPresent) => Ok(None),
        Err(VarError::NotUnicode(_)) => bail!("invalid {TOKEN_ENV}"),
    }
}

fn authorization(token: &str) -> Result<HeaderValue> {
    let token_chars = token.trim_end_matches('=');
    ensure!(
        !token_chars.is_empty()
            && token_chars
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-._~+/".contains(&b)),
        "invalid {TOKEN_ENV}"
    );
    let mut header = HeaderValue::from_str(&format!("Bearer {token}"))
        .map_err(|_| anyhow!("invalid {TOKEN_ENV}"))?;
    header.set_sensitive(true);
    Ok(header)
}

fn api_url(path: &str) -> Url {
    Url::parse(&format!("{API}{path}")).expect("fixed GitHub API URL")
}

fn single_header(headers: &HeaderMap, name: HeaderName) -> Result<Option<&HeaderValue>> {
    let mut values = headers.get_all(&name).into_iter();
    let value = values.next();
    ensure!(values.next().is_none(), "duplicate HTTP {name} header");
    Ok(value)
}

fn redirect_url(headers: &HeaderMap) -> Result<Url> {
    let location = single_header(headers, LOCATION)?
        .and_then(|value| value.to_str().ok())
        .context("missing or invalid GitHub asset Location")?;
    let (scheme, rest) = location
        .split_once("://")
        .context("asset Location needs an absolute HTTPS URL")?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let (host, port) = authority.split_once(':').unwrap_or((authority, "443"));
    ensure!(
        scheme.eq_ignore_ascii_case("https")
            && host.eq_ignore_ascii_case(CDN)
            && port == "443"
            && !location
                .bytes()
                .any(|b| b.is_ascii_whitespace() || matches!(b, b'\\' | b'#')),
        "asset Location is outside the allowed GitHub CDN origin"
    );
    Url::parse(location).map_err(|_| anyhow!("invalid GitHub asset Location"))
}

fn require_ok(response: &Response) -> Result<()> {
    ensure!(
        response.status() == StatusCode::OK,
        "HTTP {}",
        response.status().as_u16()
    );
    Ok(())
}

fn transport_error(error: reqwest::Error) -> anyhow::Error {
    if error.is_timeout() {
        anyhow!("HTTP connection or read timed out")
    } else if error.is_connect() {
        anyhow!("HTTP connection or TLS validation failed")
    } else {
        anyhow!("HTTP transport or response body failed")
    }
}

async fn within<T>(deadline: Instant, operation: impl Future<Output = Result<T>>) -> Result<T> {
    ensure!(Instant::now() < deadline, "HTTP deadline exceeded");
    timeout_at(deadline, operation)
        .await
        .map_err(|_| anyhow!("HTTP deadline exceeded"))?
}

async fn read_body(
    mut response: Response,
    limit: u64,
    expected: Option<u64>,
    output: &mut impl Write,
) -> Result<()> {
    if let Some(encoding) = single_header(response.headers(), CONTENT_ENCODING)? {
        ensure!(
            encoding.as_bytes().eq_ignore_ascii_case(b"identity"),
            "HTTP response is not identity encoded"
        );
    }
    let length = if let Some(header) = single_header(response.headers(), CONTENT_LENGTH)? {
        let length = header
            .to_str()
            .ok()
            .filter(|value| value.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|value| value.parse::<u64>().ok())
            .context("invalid HTTP Content-Length")?;
        ensure!(
            length <= limit,
            "HTTP Content-Length exceeds download limit"
        );
        ensure!(
            expected.is_none_or(|size| length == size),
            "HTTP Content-Length disagrees with asset size"
        );
        Some(length)
    } else {
        None
    };
    let exact_size = expected.or(length);
    let max_size = exact_size.unwrap_or(limit);
    let mut received = 0;
    while let Some(chunk) = response.chunk().await.map_err(transport_error)? {
        let size = chunk.len() as u64;
        if size > max_size - received {
            bail!("HTTP body exceeds download limit or declared size");
        }
        output.write_all(&chunk).context("write downloaded bytes")?;
        received += size;
    }
    ensure!(
        exact_size.is_none_or(|size| size == received),
        "HTTP body length disagrees with declared size"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::env::VarError;
    use std::ffi::OsString;
    use std::io;
    use std::os::unix::ffi::OsStringExt;
    use std::time::Duration;

    use tokio::time::{Instant, sleep_until};

    use super::{TOKEN_ENV, optional_authorization, within};

    #[test]
    fn public_by_default_and_rejects_invalid_explicit_tokens() {
        assert!(
            optional_authorization(Err(VarError::NotPresent))
                .unwrap()
                .is_none()
        );
        assert!(optional_authorization(Ok(String::new())).is_err());
        assert!(
            optional_authorization(Ok("fixture-token".into()))
                .unwrap()
                .unwrap()
                .is_sensitive()
        );

        let token = OsString::from_vec(b"fixture-invalid\xffvalue".to_vec());
        let non_unicode = optional_authorization(Err(VarError::NotUnicode(token))).unwrap_err();
        assert_eq!(format!("{non_unicode:#}"), format!("invalid {TOKEN_ENV}"));
    }

    #[tokio::test(start_paused = true)]
    async fn within_preserves_success_at_deadline() {
        let deadline = Instant::now() + Duration::from_secs(1);
        let result = within(deadline, async {
            sleep_until(deadline).await;
            Ok(42)
        })
        .await;
        assert_eq!(result.unwrap(), 42);
    }

    #[tokio::test(start_paused = true)]
    async fn within_preserves_error_at_deadline() {
        let deadline = Instant::now() + Duration::from_secs(1);
        let error = within::<()>(deadline, async {
            sleep_until(deadline).await;
            Err(io::Error::from_raw_os_error(libc::ENOSPC).into())
        })
        .await
        .unwrap_err();
        assert_eq!(
            error.downcast::<io::Error>().unwrap().raw_os_error(),
            Some(libc::ENOSPC)
        );
    }
}

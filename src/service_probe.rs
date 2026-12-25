use std::fmt;
use std::io::{self, ErrorKind};
use std::path::Path;
use std::time::Duration;

use anyhow::Result;
use bytes::{Bytes, BytesMut};
use http_body_util::{BodyExt, Limited};
use hyper::body::Incoming;
use hyper::header::{HeaderValue, InvalidHeaderValue};
use reqwest::{StatusCode, Url};

const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const PROBE_BODY_LIMIT: usize = 64 * 1024;
const NORMAL_BODY_LIMIT: usize = 16 * 1024 * 1024;

pub(crate) fn bearer_header(token: &str) -> Result<HeaderValue, InvalidHeaderValue> {
    let mut header = HeaderValue::from_str(&format!("Bearer {token}"))?;
    header.set_sensitive(true);
    Ok(header)
}

#[derive(Clone, Copy)]
pub(crate) enum RequestMode<'a> {
    Normal,
    Probe(Option<&'a Path>),
}

impl<'a> RequestMode<'a> {
    pub(crate) fn socket(self, configured: Option<&'a Path>) -> Option<&'a Path> {
        match self {
            Self::Normal => configured.filter(|path| path.exists()),
            Self::Probe(socket) => socket,
        }
    }

    pub(crate) async fn http_body(
        self,
        mut response: reqwest::Response,
        service: &'static str,
        path: &str,
    ) -> Result<Bytes> {
        let limit = if matches!(self, Self::Normal) {
            NORMAL_BODY_LIMIT
        } else {
            check_status(response.status(), service, path)?;
            PROBE_BODY_LIMIT
        };
        let mut bytes = BytesMut::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(reqwest::Error::without_url)?
        {
            if chunk.len() > limit - bytes.len() {
                return Err(ResponseTooLarge.into());
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok(bytes.freeze())
    }

    pub(crate) async fn uds_body(
        self,
        response: hyper::Response<Incoming>,
        service: &'static str,
        path: &str,
    ) -> Result<Bytes> {
        let limit = if matches!(self, Self::Normal) {
            NORMAL_BODY_LIMIT
        } else {
            check_status(response.status(), service, path)?;
            PROBE_BODY_LIMIT
        };
        let bytes = Limited::new(response.into_body(), limit)
            .collect()
            .await
            .map_err(|error| {
                if error.is::<http_body_util::LengthLimitError>() {
                    ResponseTooLarge.into()
                } else {
                    anyhow::Error::from_boxed(error)
                }
            })?;
        Ok(bytes.to_bytes())
    }
}

fn check_status(status: StatusCode, service: &'static str, path: &str) -> Result<()> {
    if status.is_success() {
        Ok(())
    } else {
        // Headers already identify the failure. The body may hang or contain private data.
        Err(crate::inbox_client::ServiceHttpError::new(service, status, path, &[]).into())
    }
}

#[derive(Debug, thiserror::Error)]
#[error("probe response exceeded the size limit")]
struct ResponseTooLarge;

#[derive(Debug, Clone, Copy)]
pub(crate) enum Transport {
    Uds,
    Http,
    HttpFallback,
}

impl fmt::Display for Transport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Uds => "UDS",
            Self::Http => "HTTP",
            Self::HttpFallback => "HTTP（配置的 UDS 缺失，使用后备地址）",
        })
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Failure {
    Configuration,
    SocketInspection,
    SocketPermission,
    Unreachable,
    Timeout,
    Status(StatusCode),
    InvalidResponse,
    ResponseTooLarge,
    Protocol,
}

impl Failure {
    fn from_error(error: &anyhow::Error) -> Self {
        if let Some(status) = crate::inbox_client::http_status(error) {
            return Self::Status(status);
        }
        if error.is::<serde_json::Error>() {
            return Self::InvalidResponse;
        }
        if error.is::<ResponseTooLarge>() {
            return Self::ResponseTooLarge;
        }
        if error.is::<tokio::time::error::Elapsed>() {
            return Self::Timeout;
        }
        if let Some(http) = error.downcast_ref::<reqwest::Error>() {
            if http.is_timeout() {
                return Self::Timeout;
            }
            if http.is_connect() {
                return Self::Unreachable;
            }
            if http.is_builder() {
                return Self::Configuration;
            }
        }
        if error.is::<hyper::http::Error>() || error.is::<InvalidHeaderValue>() {
            return Self::Configuration;
        }
        for io in error
            .chain()
            .filter_map(|cause| cause.downcast_ref::<io::Error>())
        {
            match io.kind() {
                ErrorKind::PermissionDenied => return Self::SocketPermission,
                ErrorKind::TimedOut => return Self::Timeout,
                ErrorKind::ConnectionRefused
                | ErrorKind::NotFound
                | ErrorKind::AddrNotAvailable
                | ErrorKind::NetworkUnreachable
                | ErrorKind::HostUnreachable => return Self::Unreachable,
                _ => {}
            }
        }
        Self::Protocol
    }
}

#[derive(Debug)]
pub(crate) struct ProbeError {
    pub(crate) transport: Option<Transport>,
    pub(crate) failure: Failure,
}

impl ProbeError {
    pub(crate) fn configuration() -> Self {
        Self {
            transport: None,
            failure: Failure::Configuration,
        }
    }
}

pub(crate) type ProbeResult = std::result::Result<Transport, ProbeError>;

pub(crate) async fn run<'a>(
    socket: Option<&'a Path>,
    http_base_url: &str,
    request: impl AsyncFnOnce(RequestMode<'a>) -> Result<()>,
) -> ProbeResult {
    let (socket, transport) = match socket {
        Some(path) => match path.try_exists() {
            Ok(true) => (Some(path), Transport::Uds),
            Ok(false) => (None, Transport::HttpFallback),
            Err(_) => {
                return Err(ProbeError {
                    transport: None,
                    failure: Failure::SocketInspection,
                });
            }
        },
        None => (None, Transport::Http),
    };
    if socket.is_none() && !configured_http_base_is_valid(http_base_url) {
        return Err(ProbeError::configuration());
    }
    let failure =
        match tokio::time::timeout(PROBE_TIMEOUT, request(RequestMode::Probe(socket))).await {
            Ok(Ok(())) => return Ok(transport),
            Ok(Err(error)) => Failure::from_error(&error),
            Err(_) => Failure::Timeout,
        };
    Err(ProbeError {
        transport: Some(transport),
        failure,
    })
}

fn configured_http_base_is_valid(base: &str) -> bool {
    Url::parse(base).is_ok_and(|url| allowed_http_endpoint(&url) && clean_http_base(&url))
}

pub(crate) fn allowed_http_endpoint(url: &Url) -> bool {
    url.scheme() == "https"
        || (url.scheme() == "http"
            && matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]")))
}

pub(crate) fn clean_http_base(url: &Url) -> bool {
    url.query().is_none()
        && url.fragment().is_none()
        && url.username().is_empty()
        && url.password().is_none()
}

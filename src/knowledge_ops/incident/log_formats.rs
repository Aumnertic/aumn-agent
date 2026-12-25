//! Multi-Format Server Log Normalizer & Pre-Masking Tokenizer.
//!
//! Parses systemd/journald lines, nginx access & error logs, RFC3164/5424 syslog,
//! and JSON structured application logs into a unified `NormalizedLogRecord`,
//! and masks volatile parameters (`<IP>`, `<UUID>`, `<HEX>`, `<PATH>`, `<STATUS>`,
//! `<DUR>`, `<NUM>`) prior to Drain parse-tree template mining.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// Canonical severity level normalized across journald, nginx, syslog, and JSON logs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum LogSeverity {
    Trace,
    Debug,
    Info,
    Warn,
    Error,
    Critical,
}

impl LogSeverity {
    pub fn is_error_or_critical(self) -> bool {
        matches!(self, Self::Error | Self::Critical)
    }

    pub fn from_token(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "trace" => Some(Self::Trace),
            "debug" | "dbg" => Some(Self::Debug),
            "info" | "information" | "notice" => Some(Self::Info),
            "warn" | "warning" => Some(Self::Warn),
            "err" | "error" => Some(Self::Error),
            "crit" | "critical" | "fatal" | "emerg" | "alert" | "panic" => Some(Self::Critical),
            _ => None,
        }
    }
}

/// Detected upstream wire format of a raw log line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LogSourceFormat {
    StructuredJson,
    NginxAccess,
    NginxError,
    SystemdJournal,
    GenericApplication,
}

/// Normalized log event extracted from heterogeneous server streams.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NormalizedLogRecord {
    pub timestamp_epoch_secs: Option<i64>,
    pub service_unit: String,
    pub pid: Option<u32>,
    pub severity: LogSeverity,
    pub format: LogSourceFormat,
    pub http_status: Option<u16>,
    pub duration_ms: Option<f64>,
    pub trace_id: Option<String>,
    pub message_body: String,
    /// Pre-masked whitespace-delimited tokens ready for Drain parse-tree routing.
    pub masked_tokens: Vec<String>,
    pub attributes: BTreeMap<String, String>,
}

/// Parses a single raw log line from journald, nginx, or structured JSON into `NormalizedLogRecord`.
pub fn parse_server_log_line(raw_line: &str, default_service: &str) -> Option<NormalizedLogRecord> {
    let trimmed = raw_line.trim();
    if trimmed.is_empty() {
        return None;
    }

    if trimmed.starts_with('{') && trimmed.ends_with('}')
        && let Some(rec) = try_parse_json_log(trimmed, default_service)
    {
        return Some(rec);
    }

    if let Some(rec) = try_parse_nginx_access(trimmed, default_service) {
        return Some(rec);
    }

    if let Some(rec) = try_parse_nginx_error(trimmed, default_service) {
        return Some(rec);
    }

    if let Some(rec) = try_parse_systemd_journal(trimmed) {
        return Some(rec);
    }

    Some(parse_generic_app_line(trimmed, default_service))
}

fn try_parse_json_log(trimmed: &str, default_service: &str) -> Option<NormalizedLogRecord> {
    let val: serde_json::Value = serde_json::from_str(trimmed).ok()?;
    let obj = val.as_object()?;

    let ts = obj
        .get("ts")
        .or_else(|| obj.get("timestamp"))
        .or_else(|| obj.get("time"))
        .and_then(|v| {
            v.as_i64()
                .or_else(|| v.as_str().and_then(parse_iso_or_epoch_secs))
        });

    let service = obj
        .get("service")
        .or_else(|| obj.get("unit"))
        .or_else(|| obj.get("app"))
        .or_else(|| obj.get("_SYSTEMD_UNIT"))
        .and_then(|v| v.as_str())
        .unwrap_or(default_service)
        .trim_end_matches(".service")
        .to_string();

    let severity = obj
        .get("level")
        .or_else(|| obj.get("severity"))
        .or_else(|| obj.get("PRIORITY"))
        .and_then(|v| {
            if let Some(s) = v.as_str() {
                LogSeverity::from_token(s).or_else(|| syslog_priority_to_severity(s))
            } else {
                v.as_u64()
                    .and_then(|p| syslog_priority_to_severity(&p.to_string()))
            }
        })
        .unwrap_or(LogSeverity::Info);

    let msg = obj
        .get("msg")
        .or_else(|| obj.get("message"))
        .or_else(|| obj.get("MESSAGE"))
        .and_then(|v| v.as_str())
        .unwrap_or(trimmed)
        .to_string();

    let http_status = obj
        .get("status")
        .or_else(|| obj.get("http_status"))
        .and_then(|v| v.as_u64())
        .map(|n| n as u16);

    let duration_ms = obj
        .get("duration_ms")
        .or_else(|| obj.get("latency_ms"))
        .and_then(|v| v.as_f64());

    let trace_id = obj
        .get("trace_id")
        .or_else(|| obj.get("request_id"))
        .and_then(|v| v.as_str())
        .map(ToOwned::to_owned);

    let pid = obj
        .get("pid")
        .or_else(|| obj.get("_PID"))
        .and_then(|v| {
            v.as_u64()
                .map(|n| n as u32)
                .or_else(|| v.as_str().and_then(|s| s.parse::<u32>().ok()))
        });

    let mut attributes = BTreeMap::new();
    for (k, v) in obj {
        if matches!(
            k.as_str(),
            "ts" | "timestamp" | "time" | "msg" | "message" | "MESSAGE" | "level" | "severity"
        ) {
            continue;
        }
        if let Some(s) = v.as_str() {
            attributes.insert(k.clone(), s.to_string());
        } else if v.is_number() || v.is_boolean() {
            attributes.insert(k.clone(), v.to_string());
        }
    }

    let masked_tokens = tokenize_and_premask(&msg);
    Some(NormalizedLogRecord {
        timestamp_epoch_secs: ts,
        service_unit: service,
        pid,
        severity,
        format: LogSourceFormat::StructuredJson,
        http_status,
        duration_ms,
        trace_id,
        message_body: msg,
        masked_tokens,
        attributes,
    })
}

/// Parses nginx combined/upstream access logs:
/// `10.0.1.4 - - [25/Dec/2026:11:02:14 +0000] "POST /api/v1/orders HTTP/1.1" 502 184 "-" "curl/8.5" rt=1.420`
fn try_parse_nginx_access(line: &str, default_service: &str) -> Option<NormalizedLogRecord> {
    let open_br = line.find(" [")?;
    let close_br = line[open_br + 2..].find("] \"")? + open_br + 2;
    let client_ip = line[..open_br].split_whitespace().next()?;
    if !looks_like_ip(client_ip) {
        return None;
    }

    let ts_raw = &line[open_br + 2..close_br];
    let ts_epoch = parse_clf_timestamp_approx(ts_raw);

    let req_start = close_br + 3;
    let req_end = line[req_start..].find('"')? + req_start;
    let req_line = &line[req_start..req_end];
    let mut req_parts = req_line.split_whitespace();
    let method = req_parts.next().unwrap_or("GET");
    let path = req_parts.next().unwrap_or("/");

    let after_req = line[req_end + 1..].trim_start();
    let mut after_tokens = after_req.split_whitespace();
    let status: u16 = after_tokens.next()?.parse().ok()?;

    let duration_ms = extract_kv_seconds_as_ms(after_req, "rt=")
        .or_else(|| extract_kv_seconds_as_ms(after_req, "urt="));

    let severity = match status {
        500..=599 => LogSeverity::Error,
        400..=499 => LogSeverity::Warn,
        _ => LogSeverity::Info,
    };

    let service = if default_service.is_empty() {
        "nginx"
    } else {
        default_service
    };
    let canonical_msg = format!("HTTP {method} {path} status={status}");
    let masked_tokens = tokenize_and_premask(&canonical_msg);

    let mut attributes = BTreeMap::new();
    attributes.insert("client_ip".to_string(), client_ip.to_string());
    attributes.insert("http_method".to_string(), method.to_string());
    attributes.insert("http_path".to_string(), path.to_string());

    Some(NormalizedLogRecord {
        timestamp_epoch_secs: ts_epoch,
        service_unit: service.to_string(),
        pid: None,
        severity,
        format: LogSourceFormat::NginxAccess,
        http_status: Some(status),
        duration_ms,
        trace_id: None,
        message_body: canonical_msg,
        masked_tokens,
        attributes,
    })
}

/// Parses nginx error logs:
/// `2026/12/25 11:03:01 [error] 1482#1482: *9912 connect() failed (111: Connection refused) while connecting to upstream`
fn try_parse_nginx_error(line: &str, default_service: &str) -> Option<NormalizedLogRecord> {
    if line.len() < 24 || line.as_bytes().get(4) != Some(&b'/') || line.as_bytes().get(7) != Some(&b'/') {
        return None;
    }
    let ts_part = &line[..19];
    let ts_epoch = parse_iso_or_epoch_secs(&ts_part.replace('/', "-"));
    let rest = line[19..].trim_start();
    if !rest.starts_with('[') {
        return None;
    }
    let close_sev = rest.find(']')?;
    let sev_token = &rest[1..close_sev];
    let severity = LogSeverity::from_token(sev_token)?;

    let after_sev = rest[close_sev + 1..].trim_start();
    let (pid, msg_body) = if let Some((pid_tid, body)) = after_sev.split_once(": ") {
        let p = pid_tid
            .split('#')
            .next()
            .and_then(|s| s.parse::<u32>().ok());
        (p, body.trim())
    } else {
        (None, after_sev)
    };

    // Strip leading nginx connection counter `*9912 `
    let clean_msg = if msg_body.starts_with('*') {
        msg_body
            .split_once(' ')
            .map(|(_, b)| b)
            .unwrap_or(msg_body)
    } else {
        msg_body
    };

    let service = if default_service.is_empty() {
        "nginx"
    } else {
        default_service
    };

    Some(NormalizedLogRecord {
        timestamp_epoch_secs: ts_epoch,
        service_unit: service.to_string(),
        pid,
        severity,
        format: LogSourceFormat::NginxError,
        http_status: None,
        duration_ms: None,
        trace_id: None,
        message_body: clean_msg.to_string(),
        masked_tokens: tokenize_and_premask(clean_msg),
        attributes: BTreeMap::new(),
    })
}

/// Parses systemd/journald & RFC3164/ISO syslog lines:
/// `2026-12-25T11:02:10Z prod-db-01 postgres[4192]: ERROR: deadlock detected on relation orders`
/// or `Dec 25 11:02:10 api-node-2 systemd[1]: aumn-worker.service: Main process exited, code=killed, status=9/KILL`
fn try_parse_systemd_journal(line: &str) -> Option<NormalizedLogRecord> {
    let (ts_epoch, after_ts) = if line.len() > 20
        && line.as_bytes().get(4) == Some(&b'-')
        && line.as_bytes().get(7) == Some(&b'-')
    {
        let (iso_tok, rem) = line.split_once(' ')?;
        (parse_iso_or_epoch_secs(iso_tok), rem.trim_start())
    } else if is_bsd_month_prefix(line) && line.len() > 16 {
        let ts_str = &line[..15];
        (parse_bsd_syslog_ts_approx(ts_str), line[15..].trim_start())
    } else {
        return None;
    };

    let (_host, unit_and_msg) = after_ts.split_once(' ')?;
    let (unit_raw, msg) = unit_and_msg.split_once(": ")?;

    let (unit_name, pid) = if let Some(br_open) = unit_raw.find('[')
        && unit_raw.ends_with(']')
    {
        let u = &unit_raw[..br_open];
        let p = unit_raw[br_open + 1..unit_raw.len() - 1]
            .parse::<u32>()
            .ok();
        (u, p)
    } else {
        (unit_raw, None)
    };

    let severity = infer_severity_from_body(msg);
    let duration_ms = extract_inline_duration_ms(msg);

    Some(NormalizedLogRecord {
        timestamp_epoch_secs: ts_epoch,
        service_unit: unit_name.trim_end_matches(".service").to_string(),
        pid,
        severity,
        format: LogSourceFormat::SystemdJournal,
        http_status: None,
        duration_ms,
        trace_id: None,
        message_body: msg.trim().to_string(),
        masked_tokens: tokenize_and_premask(msg),
        attributes: BTreeMap::new(),
    })
}

fn parse_generic_app_line(line: &str, default_service: &str) -> NormalizedLogRecord {
    let mut rest = line;
    let mut ts = None;
    if let Some((first, rem)) = rest.split_once(' ')
        && let Some(parsed_ts) = parse_iso_or_epoch_secs(first)
    {
        ts = Some(parsed_ts);
        rest = rem.trim_start();
    }

    let severity = infer_severity_from_body(rest);
    let duration_ms = extract_inline_duration_ms(rest);
    NormalizedLogRecord {
        timestamp_epoch_secs: ts,
        service_unit: default_service.to_string(),
        pid: None,
        severity,
        format: LogSourceFormat::GenericApplication,
        http_status: None,
        duration_ms,
        trace_id: None,
        message_body: rest.to_string(),
        masked_tokens: tokenize_and_premask(rest),
        attributes: BTreeMap::new(),
    }
}

/// Tokenizes a log message and replaces dynamic literals (IPs, UUIDs, hex pointers,
/// filesystem paths, durations, integers) with canonical placeholders for Drain mining.
pub fn tokenize_and_premask(message: &str) -> Vec<String> {
    message
        .split_whitespace()
        .map(mask_single_token)
        .filter(|t| !t.is_empty())
        .collect()
}

fn mask_single_token(raw: &str) -> String {
    let trimmed = raw.trim_matches(|c: char| matches!(c, ',' | ';' | '"' | '\'' | '(' | ')' | '[' | ']'));
    if trimmed.is_empty() {
        return String::new();
    }

    // Preserve `key=<MASK>` prefix on structured `key=value` tokens!
    if let Some((key, val)) = trimmed.split_once('=')
        && !key.is_empty()
        && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return format!("{key}={}", mask_scalar_value(val));
    }

    mask_scalar_value(trimmed)
}

fn mask_scalar_value(val: &str) -> String {
    if looks_like_uuid(val) {
        return "<UUID>".to_string();
    }
    if looks_like_ip(val) {
        return "<IP>".to_string();
    }
    if val.starts_with("0x") && val.len() >= 4 && val[2..].chars().all(|c| c.is_ascii_hexdigit()) {
        return "<HEX>".to_string();
    }
    if val.starts_with('/') && val.len() > 2 && val.matches('/').count() >= 2 {
        return "<PATH>".to_string();
    }
    if is_duration_token(val) {
        return "<DUR>".to_string();
    }
    if val.chars().all(|c| c.is_ascii_digit() || c == '.' || c == '-')
        && val.chars().any(|c| c.is_ascii_digit())
    {
        return "<NUM>".to_string();
    }
    // Long mixed hex/alphanumeric container or commit hash (>= 16 hex chars)
    if val.len() >= 16 && val.chars().all(|c| c.is_ascii_hexdigit()) {
        return "<HEX>".to_string();
    }
    val.to_string()
}

fn looks_like_ip(s: &str) -> bool {
    let host = s.split(':').next().unwrap_or(s);
    let parts: Vec<&str> = host.split('.').collect();
    parts.len() == 4
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.len() <= 3 && p.parse::<u8>().is_ok())
}

fn looks_like_uuid(s: &str) -> bool {
    let parts: Vec<&str> = s.split('-').collect();
    parts.len() == 5
        && parts[0].len() == 8
        && parts[1].len() == 4
        && parts[2].len() == 4
        && parts[3].len() == 4
        && parts[4].len() == 12
        && parts.iter().all(|p| p.chars().all(|c| c.is_ascii_hexdigit()))
}

fn is_duration_token(s: &str) -> bool {
    let lower = s.to_ascii_lowercase();
    for suffix in ["ms", "us", "ns", "sec", "s"] {
        if let Some(num) = lower.strip_suffix(suffix)
            && !num.is_empty()
            && num.parse::<f64>().is_ok()
        {
            return true;
        }
    }
    false
}

fn infer_severity_from_body(msg: &str) -> LogSeverity {
    let upper = msg.to_ascii_uppercase();
    if upper.contains("PANIC")
        || upper.contains("FATAL")
        || upper.contains("OUT OF MEMORY")
        || upper.contains("OOM-KILL")
        || upper.contains("STATUS=9/KILL")
        || upper.contains("SEGFAULT")
    {
        return LogSeverity::Critical;
    }
    if upper.contains("ERROR")
        || upper.contains("DEADLOCK")
        || upper.contains("REFUSED")
        || upper.contains("EXCEPTION")
        || upper.contains("FAILED")
        || upper.contains("TIMEOUT")
    {
        return LogSeverity::Error;
    }
    if upper.contains("WARN") || upper.contains("RETRY") || upper.contains("THROTTLE") {
        return LogSeverity::Warn;
    }
    if upper.contains("DEBUG") {
        return LogSeverity::Debug;
    }
    LogSeverity::Info
}

fn syslog_priority_to_severity(prio: &str) -> Option<LogSeverity> {
    match prio.parse::<u8>().ok()? {
        0..=2 => Some(LogSeverity::Critical),
        3 => Some(LogSeverity::Error),
        4 => Some(LogSeverity::Warn),
        5 | 6 => Some(LogSeverity::Info),
        7 => Some(LogSeverity::Debug),
        _ => None,
    }
}

fn extract_kv_seconds_as_ms(text: &str, key: &str) -> Option<f64> {
    let pos = text.find(key)?;
    let val_tok = text[pos + key.len()..].split_whitespace().next()?;
    val_tok.parse::<f64>().ok().map(|sec| sec * 1_000.0)
}

fn extract_inline_duration_ms(msg: &str) -> Option<f64> {
    for tok in msg.split_whitespace() {
        let clean = tok.trim_matches(|c: char| matches!(c, ',' | ';' | ')' | '('));
        let val = clean.split('=').next_back().unwrap_or(clean);
        if let Some(ms) = val.strip_suffix("ms")
            && let Ok(v) = ms.parse::<f64>()
        {
            return Some(v);
        }
    }
    None
}

fn parse_iso_or_epoch_secs(raw: &str) -> Option<i64> {
    let clean = raw.trim_matches(|c: char| c == '[' || c == ']');
    if let Ok(epoch) = clean.parse::<i64>() {
        return Some(if epoch > 10_000_000_000 {
            epoch / 1_000
        } else {
            epoch
        });
    }
    if let Ok(ts) = clean.parse::<jiff::Timestamp>() {
        return Some(ts.as_second());
    }
    // Handle `YYYY-MM-DD HH:MM:SS` without `T`/`Z`
    if clean.len() == 19 && clean.as_bytes().get(10) == Some(&b' ') {
        let iso = format!("{}T{}Z", &clean[..10], &clean[11..]);
        if let Ok(ts) = iso.parse::<jiff::Timestamp>() {
            return Some(ts.as_second());
        }
    }
    None
}

fn parse_clf_timestamp_approx(clf: &str) -> Option<i64> {
    // `25/Dec/2026:11:02:14 +0000`
    let (date_time, _) = clf.split_once(' ').unwrap_or((clf, "+0000"));
    let parts: Vec<&str> = date_time.split(':').collect();
    if parts.len() != 4 {
        return None;
    }
    let dmy: Vec<&str> = parts[0].split('/').collect();
    if dmy.len() != 3 {
        return None;
    }
    let month = month_num(dmy[1])?;
    let iso = format!(
        "{}-{month:02}-{:0>2}T{}:{}:{}Z",
        dmy[2], dmy[0], parts[1], parts[2], parts[3]
    );
    iso.parse::<jiff::Timestamp>().ok().map(|t| t.as_second())
}

fn is_bsd_month_prefix(line: &str) -> bool {
    line.len() >= 4 && month_num(&line[..3]).is_some() && line.as_bytes()[3] == b' '
}

fn parse_bsd_syslog_ts_approx(bsd: &str) -> Option<i64> {
    // `Dec 25 11:02:10` -> anchor to 2026
    let mut parts = bsd.split_whitespace();
    let m = month_num(parts.next()?)?;
    let day: u8 = parts.next()?.parse().ok()?;
    let hms = parts.next()?;
    let iso = format!("2026-{m:02}-{day:02}T{hms}Z");
    iso.parse::<jiff::Timestamp>().ok().map(|t| t.as_second())
}

fn month_num(abbr: &str) -> Option<u8> {
    match abbr {
        "Jan" => Some(1),
        "Feb" => Some(2),
        "Mar" => Some(3),
        "Apr" => Some(4),
        "May" => Some(5),
        "Jun" => Some(6),
        "Jul" => Some(7),
        "Aug" => Some(8),
        "Sep" => Some(9),
        "Oct" => Some(10),
        "Nov" => Some(11),
        "Dec" => Some(12),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_journald_nginx_and_json_logs_with_premasking() {
        let j = parse_server_log_line(
            "2026-12-25T11:02:10Z db-01 postgres[4192]: ERROR: connection from 10.24.8.19 timed out after 5000ms",
            "app",
        )
        .unwrap();
        assert_eq!(j.service_unit, "postgres");
        assert_eq!(j.pid, Some(4192));
        assert_eq!(j.severity, LogSeverity::Error);
        assert!(j.masked_tokens.contains(&"<IP>".to_string()));
        assert!(j.masked_tokens.contains(&"<DUR>".to_string()));

        let ng = parse_server_log_line(
            r#"192.168.1.44 - - [25/Dec/2026:11:02:14 +0000] "POST /api/checkout HTTP/1.1" 502 184 "-" "curl/8.5" rt=1.420"#,
            "nginx",
        )
        .unwrap();
        assert_eq!(ng.format, LogSourceFormat::NginxAccess);
        assert_eq!(ng.http_status, Some(502));
        assert_eq!(ng.severity, LogSeverity::Error);
        assert!((ng.duration_ms.unwrap() - 1420.0).abs() < 1e-6);

        let js = parse_server_log_line(
            r#"{"ts":"2026-12-25T11:03:00Z","service":"checkout-api","level":"critical","msg":"pool exhausted id=550e8400-e29b-41d4-a716-446655440000"}"#,
            "default",
        )
        .unwrap();
        assert_eq!(js.service_unit, "checkout-api");
        assert_eq!(js.severity, LogSeverity::Critical);
        assert!(js.masked_tokens.contains(&"id=<UUID>".to_string()));
    }
}

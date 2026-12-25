//! Pure-Rust RFC-Compliant Semantic `format` Validators for JSON Schema Draft 2020-12.
//!
//! Validates standard JSON Schema string `format` annotations (`date-time`, `date`, `time`,
//! `duration`, `email`, `uri`, `uri-reference`, `uuid`, `ipv4`, `ipv6`, `hostname`,
//! `json-pointer`, and `regex`) without external unsafe dependencies.

use std::net::{Ipv4Addr, Ipv6Addr};

use regex::Regex;

/// Validates `value` against a Draft-2020-12 `format` name.
///
/// Unknown custom format names succeed permissively per the JSON Schema Draft-2020-12
/// format-annotation / format-assertion specification.
pub fn validate_string_format(format_name: &str, value: &str) -> std::result::Result<(), String> {
    match format_name {
        "date-time" => check_rfc3339_date_time(value),
        "date" => check_rfc3339_full_date(value),
        "time" => check_rfc3339_full_time(value),
        "duration" => check_iso8601_duration(value),
        "email" | "idn-email" => check_email(value),
        "uri" | "iri" => check_uri(value, true),
        "uri-reference" | "iri-reference" => check_uri(value, false),
        "uuid" => check_uuid(value),
        "ipv4" => value
            .parse::<Ipv4Addr>()
            .map(|_| ())
            .map_err(|_| format!("`{value}` is not a valid IPv4 address")),
        "ipv6" => value
            .parse::<Ipv6Addr>()
            .map(|_| ())
            .map_err(|_| format!("`{value}` is not a valid IPv6 address")),
        "hostname" | "idn-hostname" => check_hostname(value),
        "json-pointer" => check_json_pointer(value),
        "regex" => Regex::new(value)
            .map(|_| ())
            .map_err(|e| format!("invalid regular expression: {e}")),
        _ => Ok(()),
    }
}

fn check_rfc3339_full_date(s: &str) -> std::result::Result<(), String> {
    let bytes = s.as_bytes();
    if bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return Err(format!("`{s}` must match YYYY-MM-DD"));
    }
    let year: u32 = s[0..4]
        .parse()
        .map_err(|_| format!("invalid year in `{s}`"))?;
    let month: u32 = s[5..7]
        .parse()
        .map_err(|_| format!("invalid month in `{s}`"))?;
    let day: u32 = s[8..10]
        .parse()
        .map_err(|_| format!("invalid day in `{s}`"))?;

    if !(1..=12).contains(&month) {
        return Err(format!("month {month:02} out of range 01..=12 in `{s}`"));
    }
    let is_leap = (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0);
    let max_day = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap {
                29
            } else {
                28
            }
        }
        _ => unreachable!(),
    };
    if day == 0 || day > max_day {
        return Err(format!(
            "day {day:02} out of valid calendar range 01..={max_day:02} for {year:04}-{month:02}"
        ));
    }
    Ok(())
}

fn check_rfc3339_full_time(s: &str) -> std::result::Result<(), String> {
    let bytes = s.as_bytes();
    if bytes.len() < 9 || bytes[2] != b':' || bytes[5] != b':' {
        return Err(format!("`{s}` must match HH:MM:SS[.fff](Z|+HH:MM|-HH:MM)"));
    }
    let hour: u32 = s[0..2]
        .parse()
        .map_err(|_| format!("invalid hour in `{s}`"))?;
    let minute: u32 = s[3..5]
        .parse()
        .map_err(|_| format!("invalid minute in `{s}`"))?;
    let second: u32 = s[6..8]
        .parse()
        .map_err(|_| format!("invalid second in `{s}`"))?;

    if hour > 23 || minute > 59 || second > 60 {
        return Err(format!("time component out of bounds in `{s}`"));
    }

    let mut rest = &s[8..];
    if let Some(after_dot) = rest.strip_prefix('.') {
        let frac_len = after_dot
            .bytes()
            .take_while(|b| b.is_ascii_digit())
            .count();
        if frac_len == 0 {
            return Err(format!("empty fractional seconds after `.` in `{s}`"));
        }
        rest = &after_dot[frac_len..];
    }

    if matches!(rest, "Z" | "z") {
        return Ok(());
    }
    let tz_bytes = rest.as_bytes();
    if tz_bytes.len() != 6 || !matches!(tz_bytes[0], b'+' | b'-') || tz_bytes[3] != b':' {
        return Err(format!("invalid or missing RFC 3339 timezone offset in `{s}`"));
    }
    let tz_h: u32 = rest[1..3]
        .parse()
        .map_err(|_| format!("invalid timezone hour in `{s}`"))?;
    let tz_m: u32 = rest[4..6]
        .parse()
        .map_err(|_| format!("invalid timezone minute in `{s}`"))?;
    if tz_h > 23 || tz_m > 59 {
        return Err(format!("timezone offset out of range in `{s}`"));
    }
    Ok(())
}

fn check_rfc3339_date_time(s: &str) -> std::result::Result<(), String> {
    if s.len() < 20 {
        return Err(format!("`{s}` is too short for RFC 3339 date-time"));
    }
    let sep = s.as_bytes().get(10).copied().unwrap_or(0);
    if !matches!(sep, b'T' | b't' | b' ') {
        return Err(format!("`{s}` missing `T` separator between date and time"));
    }
    check_rfc3339_full_date(&s[..10])?;
    check_rfc3339_full_time(&s[11..])
}

fn check_iso8601_duration(s: &str) -> std::result::Result<(), String> {
    if !s.starts_with('P') || s.len() < 3 {
        return Err(format!("ISO-8601 duration `{s}` must start with `P` and specify units"));
    }
    let body = &s[1..];
    if let Some(weeks) = body.strip_suffix('W') {
        if !weeks.is_empty() && weeks.bytes().all(|b| b.is_ascii_digit()) {
            return Ok(());
        }
        return Err(format!("invalid week duration `{s}`"));
    }

    let mut in_time = false;
    let mut saw_any_unit = false;
    let mut digit_run = 0_usize;

    for ch in body.chars() {
        if ch == 'T' {
            if in_time || digit_run > 0 {
                return Err(format!("malformed `T` designator in duration `{s}`"));
            }
            in_time = true;
            continue;
        }
        if ch.is_ascii_digit() {
            digit_run += 1;
            continue;
        }
        if digit_run == 0 {
            return Err(format!("unit `{ch}` missing preceding integer in duration `{s}`"));
        }
        let valid_unit = if in_time {
            matches!(ch, 'H' | 'M' | 'S')
        } else {
            matches!(ch, 'Y' | 'M' | 'D')
        };
        if !valid_unit {
            return Err(format!("invalid unit `{ch}` in duration `{s}`"));
        }
        saw_any_unit = true;
        digit_run = 0;
    }

    if !saw_any_unit || digit_run > 0 {
        return Err(format!("incomplete ISO-8601 duration `{s}`"));
    }
    Ok(())
}

fn check_email(s: &str) -> std::result::Result<(), String> {
    if s.is_empty() || s.len() > 254 || s.chars().any(char::is_whitespace) {
        return Err(format!("`{s}` is not a valid email address"));
    }
    let Some((local, domain)) = s.rsplit_once('@') else {
        return Err(format!("email `{s}` missing `@` separator"));
    };
    if local.is_empty()
        || local.len() > 64
        || local.starts_with('.')
        || local.ends_with('.')
        || local.contains("..")
        || local.contains('@')
    {
        return Err(format!("invalid email local-part in `{s}`"));
    }
    if !domain.contains('.') {
        return Err(format!("email domain `{domain}` must contain at least one dot"));
    }
    check_hostname(domain)?;
    let tld = domain.rsplit('.').next().unwrap_or_default();
    if tld.len() < 2 || !tld.chars().all(|c| c.is_ascii_alphabetic()) {
        return Err(format!("invalid top-level domain `{tld}` in email `{s}`"));
    }
    Ok(())
}

fn check_uri(s: &str, require_scheme: bool) -> std::result::Result<(), String> {
    if s.is_empty() || s.chars().any(char::is_whitespace) {
        return Err(format!("URI `{s}` must be non-empty without whitespace"));
    }
    if let Some((scheme, rest)) = s.split_once(':') {
        let mut chars = scheme.chars();
        let first_ok = chars.next().is_some_and(|c| c.is_ascii_alphabetic());
        let tail_ok = chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'));
        if !first_ok || !tail_ok {
            if require_scheme {
                return Err(format!("invalid URI scheme `{scheme}` in `{s}`"));
            }
        } else if rest.is_empty() {
            return Err(format!("URI `{s}` has empty scheme-specific part"));
        } else {
            return Ok(());
        }
    }
    if require_scheme {
        Err(format!("URI `{s}` missing required `scheme:` prefix"))
    } else {
        Ok(())
    }
}

fn check_uuid(s: &str) -> std::result::Result<(), String> {
    let b = s.as_bytes();
    if b.len() != 36
        || b[8] != b'-'
        || b[13] != b'-'
        || b[18] != b'-'
        || b[23] != b'-'
    {
        return Err(format!("UUID `{s}` must follow 8-4-4-4-12 hyphenated hex format"));
    }
    for (idx, &ch) in b.iter().enumerate() {
        if matches!(idx, 8 | 13 | 18 | 23) {
            continue;
        }
        if !ch.is_ascii_hexdigit() {
            return Err(format!("non-hex character at byte {idx} in UUID `{s}`"));
        }
    }
    Ok(())
}

fn check_hostname(s: &str) -> std::result::Result<(), String> {
    let trimmed = s.strip_suffix('.').unwrap_or(s);
    if trimmed.is_empty() || trimmed.len() > 253 {
        return Err(format!("hostname `{s}` length out of bounds 1..=253"));
    }
    for label in trimmed.split('.') {
        if label.is_empty()
            || label.len() > 63
            || label.starts_with('-')
            || label.ends_with('-')
            || !label
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-')
        {
            return Err(format!("invalid DNS label `{label}` in hostname `{s}`"));
        }
    }
    Ok(())
}

fn check_json_pointer(s: &str) -> std::result::Result<(), String> {
    if s.is_empty() {
        return Ok(());
    }
    if !s.starts_with('/') {
        return Err(format!("RFC 6901 JSON Pointer `{s}` must be empty or start with `/`"));
    }
    let bytes = s.as_bytes();
    let mut i = 0_usize;
    while i < bytes.len() {
        if bytes[i] == b'~' {
            if i + 1 >= bytes.len() || !matches!(bytes[i + 1], b'0' | b'1') {
                return Err(format!(
                    "unescaped `~` in JSON Pointer `{s}` (must be `~0` or `~1`)"
                ));
            }
            i += 2;
        } else {
            i += 1;
        }
    }
    Ok(())
}

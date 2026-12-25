//! Bilingual (English + Chinese/CJK) Temporal Expression, Span, Inline `.ics` (`VEVENT`),
//! and Deadline Parser anchored to message timestamp and `jiff::tz::TimeZone`.

use anyhow::{Context, Result, bail};
use jiff::tz::TimeZone;
use jiff::{Span, Timestamp, Zoned, civil};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::sync::OnceLock;

/// Default meeting duration when only a start time is specified (45 minutes).
pub const DEFAULT_MEETING_DURATION_MS: i64 = 45 * 60_000;
const MINUTE_MS: i64 = 60_000;
const HOUR_MS: i64 = 3_600_000;
const DAY_MS: i64 = 86_400_000;

/// Extracted temporal window or deadline parsed from natural language or inline `.ics`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ParsedTemporalAnchor {
    pub start_at_ms: i64,
    pub end_at_ms: i64,
    pub all_day: bool,
    pub is_deadline_only: bool,
    pub timezone: String,
    pub rrule_hint: Option<String>,
    pub matched_phrase: String,
    pub confidence: f64,
}

impl ParsedTemporalAnchor {
    pub const fn duration_mins(&self) -> i64 {
        self.end_at_ms.saturating_sub(self.start_at_ms) / MINUTE_MS
    }

    pub fn due_date_civil(&self) -> Result<String> {
        let tz = TimeZone::get(&self.timezone).unwrap_or(TimeZone::UTC);
        Ok(Timestamp::from_millisecond(self.start_at_ms)?.to_zoned(tz).date().to_string())
    }
}

/// Extracted RFC 5545 `VEVENT` summary from an inline `.ics` invitation block in email/IM body.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InlineIcsInvite {
    pub uid: Option<String>,
    pub summary: String,
    pub description: Option<String>,
    pub location: Option<String>,
    pub organizer: Option<String>,
    pub attendees: Vec<String>,
    pub rrule: Option<String>,
    pub method: Option<String>,
    pub status: Option<String>,
    pub temporal: ParsedTemporalAnchor,
}

struct TemporalRegexes {
    rfc3339: Regex,
    iso_datetime: Regex,
    cjk_month_day: Regex,
    slash_month_day: Regex,
    time_range_24h: Regex,
    en_clock: Regex,
    cjk_clock: Regex,
    en_duration: Regex,
    cjk_duration: Regex,
    en_weekday: Regex,
    cjk_weekday: Regex,
}

fn regexes() -> &'static TemporalRegexes {
    static RE: OnceLock<TemporalRegexes> = OnceLock::new();
    RE.get_or_init(|| TemporalRegexes {
        rfc3339: Regex::new(r"\b(\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}(?::\d{2})?(?:Z|[+-]\d{2}:?\d{2}))\b").expect("rfc3339 regex"),
        iso_datetime: Regex::new(r"\b(\d{4})[-/](\d{1,2})[-/](\d{1,2})(?:[T\s]+(\d{1,2}):(\d{2}))?\b").expect("iso regex"),
        cjk_month_day: Regex::new(r"(?:(\d{4})年)?(\d{1,2})月(\d{1,2})[日号]?(?:\s*(上午|早上|中午|下午|晚上|傍晚))?\s*(?:(\d{1,2})(?:[:点时](\d{1,2}|半))?)?").expect("cjk date regex"),
        slash_month_day: Regex::new(r"\b(\d{1,2})/(\d{1,2})(?:\s+(?:at\s+)?(\d{1,2})(?::(\d{2}))?\s*(am|pm|AM|PM)?)?\b").expect("slash date regex"),
        time_range_24h: Regex::new(r"\b(\d{1,2}):(\d{2})\s*(?:-|–|~|to|至|到)\s*(\d{1,2}):(\d{2})\b").expect("time range regex"),
        en_clock: Regex::new(r"(?i)\b(?:at\s+|from\s+|by\s+)?(\d{1,2})(?::(\d{2}))?\s*(am|pm)\b").expect("en clock regex"),
        cjk_clock: Regex::new(r"(上午|早上|明早|中午|下午|晚上|今晚|傍晚)?\s*(\d{1,2})\s*[点时](?:(\d{1,2})\s*分?|(半))?").expect("cjk clock regex"),
        en_duration: Regex::new(r"(?i)\b(?:for\s+)?(\d+(?:\.\d+)?)\s*(hours?|hrs?|h|minutes?|mins?|m)\b").expect("en duration regex"),
        cjk_duration: Regex::new(r"(半个?小时|(\d+(?:\.\d+)?)\s*个?小时|(\d+)\s*分钟)").expect("cjk duration regex"),
        en_weekday: Regex::new(r"(?i)\b(this|next)?\s*(monday|tuesday|wednesday|thursday|friday|saturday|sunday|mon|tue|tues|wed|thu|thur|thurs|fri|sat|sun)\b").expect("en weekday regex"),
        cjk_weekday: Regex::new(r"(本周|这周|下周|下星期)?(?:周|星期|礼拜)(一|二|三|四|五|六|日|天)").expect("cjk weekday regex"),
    })
}

/// Bilingual temporal parser resolving relative & civil timestamps against `(reference_ms, timezone)`.
#[derive(Debug, Clone)]
pub struct BilingualTemporalParser {
    default_timezone: String,
    default_duration_ms: i64,
}

impl Default for BilingualTemporalParser {
    fn default() -> Self {
        Self::new("Asia/Shanghai")
    }
}

impl BilingualTemporalParser {
    pub fn new(default_timezone: impl Into<String>) -> Self {
        Self {
            default_timezone: default_timezone.into(),
            default_duration_ms: DEFAULT_MEETING_DURATION_MS,
        }
    }

    pub fn with_default_duration_mins(mut self, mins: i64) -> Self {
        self.default_duration_ms = mins.clamp(10, 480) * MINUTE_MS;
        self
    }

    pub fn timezone(&self) -> &str {
        &self.default_timezone
    }

    /// Extract an inline RFC 5545 `BEGIN:VCALENDAR` / `BEGIN:VEVENT` invite if present in `text`.
    pub fn parse_inline_ics(&self, text: &str) -> Result<Option<InlineIcsInvite>> {
        if !text.contains("BEGIN:VEVENT") {
            return Ok(None);
        }
        // Unfold RFC 5545 folded lines (`\r\n ` or `\n ` or `\n\t`).
        let unfolded = text
            .replace("\r\n ", "")
            .replace("\r\n\t", "")
            .replace("\n ", "")
            .replace("\n\t", "");

        let mut in_vevent = false;
        let mut method: Option<String> = None;
        let mut uid: Option<String> = None;
        let mut summary: Option<String> = None;
        let mut description: Option<String> = None;
        let mut location: Option<String> = None;
        let mut organizer: Option<String> = None;
        let mut attendees = Vec::new();
        let mut rrule: Option<String> = None;
        let mut status: Option<String> = None;
        let mut dtstart_raw: Option<(String, Option<String>, bool)> = None;
        let mut dtend_raw: Option<(String, Option<String>, bool)> = None;

        for raw_line in unfolded.lines() {
            let line = raw_line.trim();
            if line.eq_ignore_ascii_case("BEGIN:VEVENT") {
                in_vevent = true;
                continue;
            }
            if line.eq_ignore_ascii_case("END:VEVENT") {
                break;
            }
            let Some((prop_part, val_part)) = line.split_once(':') else {
                continue;
            };
            let prop_upper = prop_part.to_ascii_uppercase();
            if !in_vevent {
                if prop_upper == "METHOD" {
                    method = Some(val_part.trim().to_ascii_uppercase());
                }
                continue;
            }

            let base_name = prop_upper.split(';').next().unwrap_or("");
            match base_name {
                "UID" => uid = Some(unescape_ics_text(val_part)),
                "SUMMARY" => summary = Some(unescape_ics_text(val_part)),
                "DESCRIPTION" => description = Some(unescape_ics_text(val_part)),
                "LOCATION" => location = Some(unescape_ics_text(val_part)),
                "RRULE" => rrule = Some(val_part.trim().to_owned()),
                "STATUS" => status = Some(val_part.trim().to_ascii_uppercase()),
                "ORGANIZER" => organizer = Some(clean_mailto(val_part)),
                "ATTENDEE" => attendees.push(clean_mailto(val_part)),
                "DTSTART" => dtstart_raw = Some(parse_ics_dt_prop(prop_part, val_part)),
                "DTEND" => dtend_raw = Some(parse_ics_dt_prop(prop_part, val_part)),
                _ => {}
            }
        }

        let Some((start_val, start_tz, all_day)) = dtstart_raw else {
            return Ok(None);
        };
        let eff_tz_name = start_tz.as_deref().unwrap_or(&self.default_timezone);
        let start_ms = decode_ics_datetime_ms(&start_val, eff_tz_name, all_day)?;
        let end_ms = match dtend_raw {
            Some((end_val, end_tz, end_all_day)) => {
                let etz = end_tz.as_deref().unwrap_or(eff_tz_name);
                decode_ics_datetime_ms(&end_val, etz, end_all_day)?
            }
            None if all_day => start_ms + DAY_MS,
            None => start_ms + self.default_duration_ms,
        };

        Ok(Some(InlineIcsInvite {
            uid,
            summary: summary.unwrap_or_else(|| "Calendar Invitation".to_owned()),
            description,
            location,
            organizer,
            attendees,
            rrule: rrule.clone(),
            method,
            status,
            temporal: ParsedTemporalAnchor {
                start_at_ms: start_ms,
                end_at_ms: end_ms.max(start_ms + 15 * MINUTE_MS),
                all_day,
                is_deadline_only: false,
                timezone: eff_tz_name.to_owned(),
                rrule_hint: rrule,
                matched_phrase: "BEGIN:VEVENT".to_owned(),
                confidence: 0.99,
            },
        }))
    }

    /// Parse natural-language English & Chinese temporal expressions from `text` relative to `reference_ms`.
    pub fn parse_natural(&self, text: &str, reference_ms: i64) -> Option<ParsedTemporalAnchor> {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return None;
        }
        if let Ok(Some(ics)) = self.parse_inline_ics(trimmed) {
            return Some(ics.temporal);
        }

        let tz = TimeZone::get(&self.default_timezone).unwrap_or(TimeZone::UTC);
        let ref_ts = Timestamp::from_millisecond(reference_ms).ok()?;
        let ref_zoned = ref_ts.to_zoned(tz.clone());
        let re = regexes();

        let is_deadline = detect_deadline_cue(trimmed);
        let rrule_hint = detect_recurrence_hint(trimmed);
        let explicit_duration_ms = extract_duration_ms(trimmed, re);

        // 1. Strict RFC 3339 timestamp (`2026-12-28T15:00:00+08:00`)
        if let Some(cap) = re.rfc3339.captures(trimmed) {
            let raw = cap.get(1)?.as_str();
            let norm = raw.replace(' ', "T");
            if let Ok(ts) = norm.parse::<Timestamp>() {
                let start = ts.as_millisecond();
                let dur = explicit_duration_ms.unwrap_or(self.default_duration_ms);
                return Some(ParsedTemporalAnchor {
                    start_at_ms: start,
                    end_at_ms: if is_deadline { start } else { start + dur },
                    all_day: false,
                    is_deadline_only: is_deadline,
                    timezone: self.default_timezone.clone(),
                    rrule_hint,
                    matched_phrase: raw.to_owned(),
                    confidence: 0.96,
                });
            }
        }

        // Resolve target civil Date first (explicit ISO date, CJK M月D日, slash M/D, relative day, or weekday).
        let (target_date, date_phrase, mut confidence) =
            resolve_target_date(trimmed, &ref_zoned, re)?;

        // Resolve time-of-day or explicit time range on `target_date`.
        if let Some(range_cap) = re.time_range_24h.captures(trimmed) {
            let h1: i8 = range_cap[1].parse().ok()?;
            let m1: i8 = range_cap[2].parse().ok()?;
            let h2: i8 = range_cap[3].parse().ok()?;
            let m2: i8 = range_cap[4].parse().ok()?;
            if (0..=23).contains(&h1) && (0..=59).contains(&m1) && (0..=23).contains(&h2) && (0..=59).contains(&m2) {
                let start_z = target_date.at(h1, m1, 0, 0).to_zoned(tz.clone()).ok()?;
                let mut end_z = target_date.at(h2, m2, 0, 0).to_zoned(tz).ok()?;
                if end_z.timestamp() <= start_z.timestamp() {
                    end_z = end_z.checked_add(Span::new().hours(12)).ok()?;
                }
                return Some(ParsedTemporalAnchor {
                    start_at_ms: start_z.timestamp().as_millisecond(),
                    end_at_ms: end_z.timestamp().as_millisecond(),
                    all_day: false,
                    is_deadline_only: is_deadline,
                    timezone: self.default_timezone.clone(),
                    rrule_hint,
                    matched_phrase: format!("{date_phrase} {}", &range_cap[0]).trim().to_owned(),
                    confidence: (confidence + 0.08_f64).min(0.97),
                });
            }
        }

        let resolved_hm = extract_clock_hm(trimmed, re).or_else(|| infer_period_default_hm(trimmed, is_deadline));

        match resolved_hm {
            Some((hour, minute, time_phrase)) => {
                let start_z = target_date.at(hour, minute, 0, 0).to_zoned(tz).ok()?;
                let start_ms = start_z.timestamp().as_millisecond();
                let dur = explicit_duration_ms.unwrap_or(self.default_duration_ms);
                confidence = (confidence + 0.06_f64).min(0.95);
                Some(ParsedTemporalAnchor {
                    start_at_ms: start_ms,
                    end_at_ms: if is_deadline { start_ms } else { start_ms + dur },
                    all_day: false,
                    is_deadline_only: is_deadline,
                    timezone: self.default_timezone.clone(),
                    rrule_hint,
                    matched_phrase: format!("{date_phrase} {time_phrase}").trim().to_owned(),
                    confidence,
                })
            }
            None => {
                // Date was mentioned without a clock time: treat deadline as 18:00 local, or event as all-day.
                if is_deadline {
                    let due_z = target_date.at(18, 0, 0, 0).to_zoned(tz).ok()?;
                    let due_ms = due_z.timestamp().as_millisecond();
                    Some(ParsedTemporalAnchor {
                        start_at_ms: due_ms,
                        end_at_ms: due_ms,
                        all_day: false,
                        is_deadline_only: true,
                        timezone: self.default_timezone.clone(),
                        rrule_hint,
                        matched_phrase: date_phrase,
                        confidence: confidence.min(0.84),
                    })
                } else {
                    let start_z = target_date.at(0, 0, 0, 0).to_zoned(tz.clone()).ok()?;
                    let next_d = target_date.tomorrow().ok()?;
                    let end_z = next_d.at(0, 0, 0, 0).to_zoned(tz).ok()?;
                    Some(ParsedTemporalAnchor {
                        start_at_ms: start_z.timestamp().as_millisecond(),
                        end_at_ms: end_z.timestamp().as_millisecond(),
                        all_day: true,
                        is_deadline_only: false,
                        timezone: self.default_timezone.clone(),
                        rrule_hint,
                        matched_phrase: date_phrase,
                        confidence: confidence.min(0.80),
                    })
                }
            }
        }
    }
}

fn resolve_target_date(
    text: &str,
    ref_zoned: &Zoned,
    re: &TemporalRegexes,
) -> Option<(civil::Date, String, f64)> {
    let base_date = ref_zoned.date();
    let lower = text.to_lowercase();

    // 1. Explicit YYYY-MM-DD or YYYY/MM/DD
    if let Some(cap) = re.iso_datetime.captures(text) {
        let y: i16 = cap[1].parse().ok()?;
        let m: i8 = cap[2].parse().ok()?;
        let d: i8 = cap[3].parse().ok()?;
        if let Ok(dt) = civil::Date::new(y, m, d) {
            return Some((dt, cap[0].to_owned(), 0.92));
        }
    }

    // 2. CJK `(YYYY年)?M月D日/号`
    if let Some(cap) = re.cjk_month_day.captures(text) {
        let mut y = cap.get(1).and_then(|m| m.as_str().parse::<i16>().ok()).unwrap_or_else(|| base_date.year());
        let m: i8 = cap[2].parse().ok()?;
        let d: i8 = cap[3].parse().ok()?;
        if let Ok(mut dt) = civil::Date::new(y, m, d) {
            if cap.get(1).is_none() && dt < base_date {
                y += 1;
                if let Ok(next_yr) = civil::Date::new(y, m, d) {
                    dt = next_yr;
                }
            }
            return Some((dt, cap[0].trim().to_owned(), 0.90));
        }
    }

    // 3. Relative day keywords (CJK & English)
    for (kw, offset_days) in [
        ("大后天", 3_i64),
        ("后天", 2),
        ("day after tomorrow", 2),
        ("明天", 1),
        ("明早", 1),
        ("明晚", 1),
        ("明日", 1),
        ("tomorrow", 1),
        ("tmrw", 1),
        ("今天", 0),
        ("今晚", 0),
        ("今日", 0),
        ("today", 0),
        ("tonight", 0),
    ] {
        if lower.contains(kw) {
            let dt = base_date.checked_add(Span::new().days(offset_days)).ok()?;
            return Some((dt, kw.to_owned(), 0.88));
        }
    }

    // 4. CJK weekday (`本周三`, `下周五`, `周二`)
    if let Some(cap) = re.cjk_weekday.captures(text) {
        let prefix = cap.get(1).map(|m| m.as_str()).unwrap_or("");
        let target_wd = parse_cjk_weekday(&cap[2])?;
        let force_next_week = matches!(prefix, "下周" | "下星期");
        let dt = advance_to_weekday(base_date, target_wd, force_next_week)?;
        return Some((dt, cap[0].to_owned(), 0.87));
    }

    // 5. English weekday (`next Tuesday`, `this Friday`, `Thursday`)
    if let Some(cap) = re.en_weekday.captures(text) {
        let prefix = cap.get(1).map(|m| m.as_str().to_ascii_lowercase()).unwrap_or_default();
        let target_wd = parse_en_weekday(&cap[2])?;
        let force_next_week = prefix == "next";
        let dt = advance_to_weekday(base_date, target_wd, force_next_week)?;
        return Some((dt, cap[0].trim().to_owned(), 0.87));
    }

    // 6. Slash `M/D` (`12/28 at 3pm`)
    if let Some(cap) = re.slash_month_day.captures(text) {
        let m: i8 = cap[1].parse().ok()?;
        let d: i8 = cap[2].parse().ok()?;
        if (1..=12).contains(&m) && (1..=31).contains(&d) {
            let mut y = base_date.year();
            if let Ok(mut dt) = civil::Date::new(y, m, d) {
                if dt < base_date && let Ok(ny) = civil::Date::new(y + 1, m, d) {
                    y += 1;
                    let _ = y;
                    dt = ny;
                }
                return Some((dt, cap[0].trim().to_owned(), 0.84));
            }
        }
    }

    // 7. Implicit today/tomorrow if an explicit clock expression (`at 3pm`, `下午4点`, `14:00-15:00`, `EOD`) exists!
    let has_clock = re.time_range_24h.is_match(text)
        || re.en_clock.is_match(text)
        || re.cjk_clock.is_match(text)
        || lower.contains("eod")
        || lower.contains("cob")
        || text.contains("下班前");
    if has_clock {
        if let Some((h, m, _)) = extract_clock_hm(text, re).or_else(|| infer_period_default_hm(text, true)) {
            let cur_hm = (ref_zoned.hour(), ref_zoned.minute());
            let dt = if (h, m) <= cur_hm {
                base_date.tomorrow().ok()?
            } else {
                base_date
            };
            return Some((dt, "implicit_day".to_owned(), 0.78));
        }
    }
    None
}

fn extract_clock_hm(text: &str, re: &TemporalRegexes) -> Option<(i8, i8, String)> {
    // 1. ISO `YYYY-MM-DD HH:MM`
    if let Some(cap) = re.iso_datetime.captures(text)
        && let (Some(hm), Some(mm)) = (cap.get(4), cap.get(5))
    {
        let h: i8 = hm.as_str().parse().ok()?;
        let m: i8 = mm.as_str().parse().ok()?;
        if (0..=23).contains(&h) && (0..=59).contains(&m) {
            return Some((h, m, format!("{h:02}:{m:02}")));
        }
    }

    // 2. English `3pm`, `3:30 PM`, `11:15am`
    if let Some(cap) = re.en_clock.captures(text) {
        let raw_h: i8 = cap[1].parse().ok()?;
        let m: i8 = cap.get(2).and_then(|v| v.as_str().parse().ok()).unwrap_or(0);
        let meridiem = cap[3].to_ascii_lowercase();
        if (1..=12).contains(&raw_h) && (0..=59).contains(&m) {
            let h = match (meridiem.as_str(), raw_h) {
                ("am", 12) => 0,
                ("am", v) => v,
                ("pm", 12) => 12,
                ("pm", v) => v + 12,
                _ => raw_h,
            };
            return Some((h, m, cap[0].trim().to_owned()));
        }
    }

    // 3. CJK `下午3点半`, `明早10点15分`, `晚上8点`
    if let Some(cap) = re.cjk_clock.captures(text) {
        let period = cap.get(1).map(|m| m.as_str()).unwrap_or("");
        let mut h: i8 = cap[2].parse().ok()?;
        let m: i8 = if cap.get(4).is_some() {
            30
        } else {
            cap.get(3).and_then(|v| v.as_str().parse().ok()).unwrap_or(0)
        };
        if (0..=23).contains(&h) && (0..=59).contains(&m) {
            if matches!(period, "下午" | "晚上" | "今晚" | "傍晚") && h < 12 {
                h += 12;
            } else if period == "中午" && h < 11 {
                h += 12;
            }
            return Some((h, m, cap[0].trim().to_owned()));
        }
    }
    None
}

fn infer_period_default_hm(text: &str, is_deadline: bool) -> Option<(i8, i8, String)> {
    let lower = text.to_lowercase();
    if lower.contains("eod") || lower.contains("cob") || text.contains("下班前") {
        return Some((18, 0, "EOD".to_owned()));
    }
    if text.contains("中午前") || lower.contains("by noon") || lower.contains("at noon") {
        return Some((12, 0, "noon".to_owned()));
    }
    if text.contains("明早") || text.contains("早上") || text.contains("上午") || lower.contains("morning") {
        return Some((if is_deadline { 11 } else { 10 }, 0, "morning".to_owned()));
    }
    if text.contains("下午") || lower.contains("afternoon") {
        return Some((15, 0, "afternoon".to_owned()));
    }
    if text.contains("今晚") || text.contains("晚上") || lower.contains("tonight") || lower.contains("evening") {
        return Some((20, 0, "evening".to_owned()));
    }
    None
}

fn extract_duration_ms(text: &str, re: &TemporalRegexes) -> Option<i64> {
    if let Some(cap) = re.cjk_duration.captures(text) {
        if cap[1].starts_with('半') {
            return Some(30 * MINUTE_MS);
        }
        if let Some(hrs) = cap.get(2).and_then(|m| m.as_str().parse::<f64>().ok()) {
            return Some(((hrs * HOUR_MS as f64) as i64).clamp(10 * MINUTE_MS, 12 * HOUR_MS));
        }
        if let Some(mins) = cap.get(3).and_then(|m| m.as_str().parse::<i64>().ok()) {
            return Some((mins * MINUTE_MS).clamp(10 * MINUTE_MS, 12 * HOUR_MS));
        }
    }
    if let Some(cap) = re.en_duration.captures(text) {
        let val: f64 = cap[1].parse().ok()?;
        let unit = cap[2].to_ascii_lowercase();
        let ms = if unit.starts_with('h') {
            (val * HOUR_MS as f64) as i64
        } else {
            (val * MINUTE_MS as f64) as i64
        };
        return Some(ms.clamp(10 * MINUTE_MS, 12 * HOUR_MS));
    }
    None
}

fn detect_deadline_cue(text: &str) -> bool {
    let lower = text.to_lowercase();
    if [
        "deadline", "due by", "due on", "submit by", "finish by", "send by", "before eod", "by eod",
        "by cob", "截止", "之前提交", "之前发", "下班前", "前完成", "前发我", "前确认", "前提交", "前审核",
    ]
    .iter()
    .any(|kw| lower.contains(kw))
    {
        return true;
    }
    let has_action_verb = ["submit ", "review ", "complete ", "deliver ", "send ", "finish "]
        .iter()
        .any(|v| lower.contains(v));
    let has_preposition = lower.contains(" by ") || lower.contains(" before ");
    has_action_verb && has_preposition
}

fn detect_recurrence_hint(text: &str) -> Option<String> {
    let lower = text.to_lowercase();
    for (kw, rrule) in [
        ("every weekday", "FREQ=WEEKLY;BYDAY=MO,TU,WE,TH,FR"),
        ("每个工作日", "FREQ=WEEKLY;BYDAY=MO,TU,WE,TH,FR"),
        ("every day", "FREQ=DAILY"),
        ("daily", "FREQ=DAILY"),
        ("每天", "FREQ=DAILY"),
        ("every monday", "FREQ=WEEKLY;BYDAY=MO"),
        ("每周一", "FREQ=WEEKLY;BYDAY=MO"),
        ("every tuesday", "FREQ=WEEKLY;BYDAY=TU"),
        ("每周二", "FREQ=WEEKLY;BYDAY=TU"),
        ("every wednesday", "FREQ=WEEKLY;BYDAY=WE"),
        ("每周三", "FREQ=WEEKLY;BYDAY=WE"),
        ("every thursday", "FREQ=WEEKLY;BYDAY=TH"),
        ("每周四", "FREQ=WEEKLY;BYDAY=TH"),
        ("every friday", "FREQ=WEEKLY;BYDAY=FR"),
        ("每周五", "FREQ=WEEKLY;BYDAY=FR"),
        ("weekly", "FREQ=WEEKLY"),
        ("每周", "FREQ=WEEKLY"),
    ] {
        if lower.contains(kw) {
            return Some(rrule.to_owned());
        }
    }
    None
}

fn parse_cjk_weekday(ch: &str) -> Option<civil::Weekday> {
    match ch {
        "一" => Some(civil::Weekday::Monday),
        "二" => Some(civil::Weekday::Tuesday),
        "三" => Some(civil::Weekday::Wednesday),
        "四" => Some(civil::Weekday::Thursday),
        "五" => Some(civil::Weekday::Friday),
        "六" => Some(civil::Weekday::Saturday),
        "日" | "天" => Some(civil::Weekday::Sunday),
        _ => None,
    }
}

fn parse_en_weekday(raw: &str) -> Option<civil::Weekday> {
    match raw.to_ascii_lowercase().as_str() {
        "monday" | "mon" => Some(civil::Weekday::Monday),
        "tuesday" | "tue" | "tues" => Some(civil::Weekday::Tuesday),
        "wednesday" | "wed" => Some(civil::Weekday::Wednesday),
        "thursday" | "thu" | "thur" | "thurs" => Some(civil::Weekday::Thursday),
        "friday" | "fri" => Some(civil::Weekday::Friday),
        "saturday" | "sat" => Some(civil::Weekday::Saturday),
        "sunday" | "sun" => Some(civil::Weekday::Sunday),
        _ => None,
    }
}

fn weekday_iso_num(wd: civil::Weekday) -> i64 {
    match wd {
        civil::Weekday::Monday => 1,
        civil::Weekday::Tuesday => 2,
        civil::Weekday::Wednesday => 3,
        civil::Weekday::Thursday => 4,
        civil::Weekday::Friday => 5,
        civil::Weekday::Saturday => 6,
        civil::Weekday::Sunday => 7,
    }
}

fn advance_to_weekday(base: civil::Date, target: civil::Weekday, force_next_week: bool) -> Option<civil::Date> {
    let cur_n = weekday_iso_num(base.weekday());
    let tgt_n = weekday_iso_num(target);
    let mut delta = tgt_n - cur_n;
    if force_next_week {
        let days_to_next_monday = 8 - cur_n;
        delta = days_to_next_monday + (tgt_n - 1);
    } else if delta <= 0 {
        delta += 7;
    }
    base.checked_add(Span::new().days(delta)).ok()
}

fn parse_ics_dt_prop(prop_part: &str, val_part: &str) -> (String, Option<String>, bool) {
    let mut tzid: Option<String> = None;
    let mut is_date_only = false;
    for param in prop_part.split(';').skip(1) {
        if let Some((k, v)) = param.split_once('=') {
            if k.eq_ignore_ascii_case("TZID") {
                tzid = Some(v.trim_matches('"').to_owned());
            } else if k.eq_ignore_ascii_case("VALUE") && v.eq_ignore_ascii_case("DATE") {
                is_date_only = true;
            }
        }
    }
    let clean_val = val_part.trim().to_owned();
    if clean_val.len() == 8 && clean_val.bytes().all(|b| b.is_ascii_digit()) {
        is_date_only = true;
    }
    (clean_val, tzid, is_date_only)
}

fn decode_ics_datetime_ms(val: &str, tz_name: &str, all_day: bool) -> Result<i64> {
    let tz = TimeZone::get(tz_name).unwrap_or(TimeZone::UTC);
    if all_day && val.len() >= 8 {
        let y: i16 = val[0..4].parse()?;
        let m: i8 = val[4..6].parse()?;
        let d: i8 = val[6..8].parse()?;
        let dt = civil::Date::new(y, m, d).context("invalid ICS DATE")?;
        return Ok(dt.at(0, 0, 0, 0).to_zoned(tz)?.timestamp().as_millisecond());
    }
    if val.len() >= 15 && val.as_bytes().get(8) == Some(&b'T') {
        let y: i16 = val[0..4].parse()?;
        let m: i8 = val[4..6].parse()?;
        let d: i8 = val[6..8].parse()?;
        let hh: i8 = val[9..11].parse()?;
        let mm: i8 = val[11..13].parse()?;
        let ss: i8 = val[13..15].parse()?;
        let dt = civil::Date::new(y, m, d).context("invalid ICS date")?.at(hh, mm, ss, 0);
        if val.ends_with('Z') {
            return Ok(dt.to_zoned(TimeZone::UTC)?.timestamp().as_millisecond());
        }
        return Ok(dt.to_zoned(tz)?.timestamp().as_millisecond());
    }
    bail!("unsupported ICS datetime `{val}`")
}

fn unescape_ics_text(raw: &str) -> String {
    raw.trim()
        .replace("\\n", "\n")
        .replace("\\N", "\n")
        .replace("\\,", ",")
        .replace("\\;", ";")
        .replace("\\\\", "\\")
}

fn clean_mailto(raw: &str) -> String {
    let after_colon = raw.rsplit_once(':').map(|(_, r)| r).unwrap_or(raw).trim();
    after_colon.strip_prefix("mailto:").or_else(|| after_colon.strip_prefix("MAILTO:")).unwrap_or(after_colon).trim().to_owned()
}

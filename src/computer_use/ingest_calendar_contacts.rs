//! RFC 5545 ICS / vCalendar and RFC 6350 vCard Contact Document Converters.
//!
//! Unfolds RFC content lines while preserving original start/end source line numbers, parses
//! property parameters (`TZID`, `CN`, `PARTSTAT`, `TYPE`), translates `RRULE` recurrence rules
//! into human-readable schedules, and renders calendar events, tasks, and vCard contact books
//! into clean Markdown sections.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use crate::computer_use::ingest_types::{
    DocumentFormat, IngestedDocument, IngestedSection, ProvenanceSpan,
};

#[derive(Debug, Clone)]
struct UnfoldedProp {
    name: String,
    params: BTreeMap<String, String>,
    value: String,
    start_line: u32,
    end_line: u32,
}

/// Unfold RFC 5545 / RFC 6350 lines (continuation lines starting with `' '` or `'\t'`)
/// while tracking exact `(start_line, end_line)` in the raw file.
fn unfold_rfc_properties(input: &str) -> Vec<UnfoldedProp> {
    let mut folded_lines: Vec<(u32, u32, String)> = Vec::new();
    for (idx, raw_line) in input.lines().enumerate() {
        let ln = (idx + 1) as u32;
        let line = raw_line.trim_end_matches('\r');
        if (line.starts_with(' ') || line.starts_with('\t')) && !folded_lines.is_empty() {
            if let Some(prev) = folded_lines.last_mut() {
                prev.1 = ln;
                prev.2.push_str(&line[1..]);
            }
        } else if !line.trim().is_empty() {
            folded_lines.push((ln, ln, line.to_owned()));
        }
    }

    let mut props = Vec::with_capacity(folded_lines.len());
    for (start_ln, end_ln, line) in folded_lines {
        let Some((lhs, value_raw)) = split_unquoted_colon(&line) else {
            continue;
        };
        let mut lhs_parts = split_unquoted_semicolons(lhs);
        let raw_name = lhs_parts.first().copied().unwrap_or("").trim();
        // Strip vCard group prefix like `item1.EMAIL` -> `EMAIL`
        let clean_name = raw_name
            .rsplit_once('.')
            .map_or(raw_name, |(_, base)| base)
            .to_ascii_uppercase();

        let mut params = BTreeMap::new();
        for param_str in lhs_parts.drain(1..) {
            if let Some((pk, pv)) = param_str.split_once('=') {
                let key = pk.trim().to_ascii_uppercase();
                let val = pv.trim().trim_matches('"').to_owned();
                params
                    .entry(key)
                    .and_modify(|e: &mut String| {
                        e.push(',');
                        e.push_str(&val);
                    })
                    .or_insert(val);
            } else {
                // vCard 2.1 bare type token e.g. `TEL;WORK;VOICE:...`
                let bare = param_str.trim().to_owned();
                params
                    .entry("TYPE".to_owned())
                    .and_modify(|e: &mut String| {
                        e.push(',');
                        e.push_str(&bare);
                    })
                    .or_insert(bare);
            }
        }

        props.push(UnfoldedProp {
            name: clean_name,
            params,
            value: unescape_rfc_text(value_raw),
            start_line: start_ln,
            end_line: end_ln,
        });
    }
    props
}

fn split_unquoted_colon(line: &str) -> Option<(&str, &str)> {
    let mut in_quotes = false;
    for (idx, ch) in line.char_indices() {
        if ch == '"' {
            in_quotes = !in_quotes;
        } else if ch == ':' && !in_quotes {
            return Some((&line[..idx], &line[idx + 1..]));
        }
    }
    None
}

fn split_unquoted_semicolons(lhs: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut in_quotes = false;
    for (idx, ch) in lhs.char_indices() {
        if ch == '"' {
            in_quotes = !in_quotes;
        } else if ch == ';' && !in_quotes {
            out.push(&lhs[start..idx]);
            start = idx + 1;
        }
    }
    out.push(&lhs[start..]);
    out
}

fn unescape_rfc_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('n' | 'N') => out.push('\n'),
                Some(',') => out.push(','),
                Some(';') => out.push(';'),
                Some('\\') => out.push('\\'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(ch);
        }
    }
    out
}

/// RFC 5545 `.ics` iCalendar to Markdown converter.
#[derive(Debug, Clone, Default)]
pub struct IcsCalendarConverter;

impl IcsCalendarConverter {
    pub fn convert(&self, source_name: &str, ics: &str) -> IngestedDocument {
        let props = unfold_rfc_properties(ics);
        let mut cal_name = None;
        let mut cal_tz = None;
        let mut sections = Vec::new();

        let mut in_component: Option<&'static str> = None;
        let mut comp_start = 1u32;
        let mut comp_props: Vec<UnfoldedProp> = Vec::new();

        for prop in props {
            if prop.name == "BEGIN" {
                let kind = prop.value.trim().to_ascii_uppercase();
                match kind.as_str() {
                    "VEVENT" => {
                        in_component = Some("VEVENT");
                        comp_start = prop.start_line;
                        comp_props.clear();
                    }
                    "VTODO" => {
                        in_component = Some("VTODO");
                        comp_start = prop.start_line;
                        comp_props.clear();
                    }
                    _ => {}
                }
                continue;
            }
            if prop.name == "END" {
                let kind = prop.value.trim().to_ascii_uppercase();
                if matches!(
                    (in_component, kind.as_str()),
                    (Some("VEVENT"), "VEVENT") | (Some("VTODO"), "VTODO")
                ) {
                    let comp_kind = in_component.take().unwrap();
                    let sec = render_calendar_component(
                        source_name,
                        comp_kind,
                        comp_start,
                        prop.end_line,
                        &comp_props,
                    );
                    sections.push(sec);
                    comp_props.clear();
                }
                continue;
            }

            if in_component.is_some() {
                comp_props.push(prop);
            } else {
                match prop.name.as_str() {
                    "X-WR-CALNAME" | "NAME" if cal_name.is_none() => {
                        cal_name = Some(prop.value);
                    }
                    "X-WR-TIMEZONE" | "TZID" if cal_tz.is_none() => {
                        cal_tz = Some(prop.value);
                    }
                    _ => {}
                }
            }
        }

        let title = cal_name.unwrap_or_else(|| format!("Calendar: {source_name}"));
        let mut metadata = BTreeMap::new();
        metadata.insert("item_count".to_owned(), sections.len().to_string());
        if let Some(tz) = &cal_tz {
            metadata.insert("timezone".to_owned(), tz.clone());
        }

        let mut header_md = format!("# {title}");
        if let Some(tz) = &cal_tz {
            let _ = write!(header_md, "\n\n- **Timezone**: `{tz}`");
        }
        let _ = write!(header_md, "\n- **Entries**: {}", sections.len());

        let mut all_sections = Vec::with_capacity(sections.len() + 1);
        all_sections.push(IngestedSection {
            heading_level: 1,
            heading: title.clone(),
            markdown_body: header_md,
            provenance: ProvenanceSpan::new(source_name, 1, 1, vec![title.clone()]),
        });
        for mut sec in sections {
            sec.provenance.section_path.insert(0, title.clone());
            all_sections.push(sec);
        }

        let markdown = all_sections
            .iter()
            .map(|s| s.markdown_body.as_str())
            .collect::<Vec<_>>()
            .join("\n\n");

        IngestedDocument {
            source_name: source_name.to_owned(),
            format: DocumentFormat::IcsCalendar,
            title: Some(title),
            metadata,
            markdown,
            sections: all_sections,
        }
    }
}

fn render_calendar_component(
    source_name: &str,
    comp_kind: &str,
    start_line: u32,
    end_line: u32,
    props: &[UnfoldedProp],
) -> IngestedSection {
    let find_val = |key: &str| -> Option<&UnfoldedProp> { props.iter().find(|p| p.name == key) };

    let summary = find_val("SUMMARY")
        .map(|p| p.value.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("Untitled {comp_kind}"));

    let prefix = if comp_kind == "VTODO" { "[Task] " } else { "" };
    let heading = format!("{prefix}{summary}");
    let mut md = format!("## {heading}\n");

    if let Some(dt_start) = find_val("DTSTART") {
        let _ = writeln!(md, "- **Start**: {}", format_ics_datetime(dt_start));
    }
    if let Some(dt_end) = find_val("DTEND").or_else(|| find_val("DUE")) {
        let label = if comp_kind == "VTODO" { "Due" } else { "End" };
        let _ = writeln!(md, "- **{label}**: {}", format_ics_datetime(dt_end));
    }
    if let Some(rrule) = find_val("RRULE") {
        let _ = writeln!(md, "- **Recurrence**: {}", humanize_rrule(&rrule.value));
    }
    if let Some(loc) = find_val("LOCATION").filter(|p| !p.value.trim().is_empty()) {
        let _ = writeln!(md, "- **Location**: {}", loc.value.trim());
    }
    if let Some(status) = find_val("STATUS").filter(|p| !p.value.trim().is_empty()) {
        let _ = writeln!(md, "- **Status**: {}", status.value.trim());
    }
    if let Some(org) = find_val("ORGANIZER") {
        let _ = writeln!(md, "- **Organizer**: {}", format_person_prop(org));
    }

    let attendees: Vec<String> = props
        .iter()
        .filter(|p| p.name == "ATTENDEE")
        .map(format_person_prop)
        .collect();
    if !attendees.is_empty() {
        let _ = writeln!(md, "- **Attendees**: {}", attendees.join("; "));
    }

    if let Some(desc) = find_val("DESCRIPTION").filter(|p| !p.value.trim().is_empty()) {
        let _ = write!(md, "\n{}", desc.value.trim());
    }

    IngestedSection {
        heading_level: 2,
        heading: heading.clone(),
        markdown_body: md.trim_end().to_owned(),
        provenance: ProvenanceSpan::new(source_name, start_line, end_line, vec![heading]),
    }
}

fn format_ics_datetime(prop: &UnfoldedProp) -> String {
    let v = prop.value.trim();
    let formatted = if v.len() >= 15 && v.as_bytes().get(8) == Some(&b'T') {
        let suffix = if v.ends_with('Z') { " UTC" } else { "" };
        format!(
            "{}-{}-{} {}:{}:{}{suffix}",
            &v[0..4],
            &v[4..6],
            &v[6..8],
            &v[9..11],
            &v[11..13],
            &v[13..15]
        )
    } else if v.len() == 8 && v.chars().all(|c| c.is_ascii_digit()) {
        format!("{}-{}-{} (all-day)", &v[0..4], &v[4..6], &v[6..8])
    } else {
        v.to_owned()
    };

    if let Some(tz) = prop.params.get("TZID") {
        format!("{formatted} [{tz}]")
    } else {
        formatted
    }
}

fn format_person_prop(prop: &UnfoldedProp) -> String {
    let email = prop
        .value
        .trim()
        .strip_prefix("mailto:")
        .or_else(|| prop.value.trim().strip_prefix("MAILTO:"))
        .unwrap_or(prop.value.trim());
    let mut out = match prop.params.get("CN") {
        Some(cn) if !cn.is_empty() => format!("{cn} <{email}>"),
        _ => email.to_owned(),
    };
    if let Some(stat) = prop.params.get("PARTSTAT") {
        let _ = write!(out, " ({})", stat.to_ascii_lowercase());
    }
    out
}

/// Translate an RFC 5545 `RRULE` string (e.g. `FREQ=WEEKLY;INTERVAL=2;BYDAY=MO,FR;COUNT=10`) into plain English.
pub fn humanize_rrule(rrule: &str) -> String {
    let mut kv = BTreeMap::new();
    for part in rrule.split(';') {
        if let Some((k, v)) = part.split_once('=') {
            kv.insert(k.trim().to_ascii_uppercase(), v.trim().to_owned());
        }
    }
    let Some(freq) = kv.get("FREQ") else {
        return rrule.to_owned();
    };
    let interval = kv
        .get("INTERVAL")
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(1);

    let mut summary = match (freq.as_str(), interval) {
        ("DAILY", 1) => "Daily".to_owned(),
        ("DAILY", n) => format!("Every {n} days"),
        ("WEEKLY", 1) => "Weekly".to_owned(),
        ("WEEKLY", n) => format!("Every {n} weeks"),
        ("MONTHLY", 1) => "Monthly".to_owned(),
        ("MONTHLY", n) => format!("Every {n} months"),
        ("YEARLY", 1) => "Yearly".to_owned(),
        ("YEARLY", n) => format!("Every {n} years"),
        (other, _) => other.to_owned(),
    };

    if let Some(days) = kv.get("BYDAY") {
        let _ = write!(summary, " on {days}");
    }
    if let Some(cnt) = kv.get("COUNT") {
        let _ = write!(summary, " ({cnt} occurrences)");
    } else if let Some(until) = kv.get("UNTIL") {
        let date_part = if until.len() >= 8 {
            format!("{}-{}-{}", &until[0..4], &until[4..6], &until[6..8])
        } else {
            until.clone()
        };
        let _ = write!(summary, " until {date_part}");
    }
    summary
}

/// RFC 6350 `.vcf` vCard to Markdown converter.
#[derive(Debug, Clone, Default)]
pub struct VCardConverter;

impl VCardConverter {
    pub fn convert(&self, source_name: &str, vcf: &str) -> IngestedDocument {
        let props = unfold_rfc_properties(vcf);
        let mut sections = Vec::new();
        let mut in_card = false;
        let mut card_start = 1u32;
        let mut card_props: Vec<UnfoldedProp> = Vec::new();

        for prop in props {
            if prop.name == "BEGIN" && prop.value.trim().eq_ignore_ascii_case("VCARD") {
                in_card = true;
                card_start = prop.start_line;
                card_props.clear();
                continue;
            }
            if prop.name == "END" && prop.value.trim().eq_ignore_ascii_case("VCARD") && in_card {
                in_card = false;
                sections.push(render_vcard_section(
                    source_name,
                    card_start,
                    prop.end_line,
                    &card_props,
                ));
                card_props.clear();
                continue;
            }
            if in_card {
                card_props.push(prop);
            }
        }

        let title = if sections.len() == 1 {
            sections[0].heading.clone()
        } else {
            format!("Contacts: {source_name}")
        };
        let mut metadata = BTreeMap::new();
        metadata.insert("contact_count".to_owned(), sections.len().to_string());

        let markdown = sections
            .iter()
            .map(|s| s.markdown_body.as_str())
            .collect::<Vec<_>>()
            .join("\n\n");

        IngestedDocument {
            source_name: source_name.to_owned(),
            format: DocumentFormat::VCard,
            title: Some(title),
            metadata,
            markdown,
            sections,
        }
    }
}

fn render_vcard_section(
    source_name: &str,
    start_line: u32,
    end_line: u32,
    props: &[UnfoldedProp],
) -> IngestedSection {
    let full_name = props
        .iter()
        .find(|p| p.name == "FN")
        .map(|p| p.value.trim().to_owned())
        .or_else(|| {
            props.iter().find(|p| p.name == "N").map(|p| {
                p.value
                    .split(';')
                    .filter(|s| !s.trim().is_empty())
                    .collect::<Vec<_>>()
                    .join(" ")
            })
        })
        .unwrap_or_else(|| "Unnamed Contact".to_owned());

    let mut md = format!("## {full_name}\n");
    for prop in props {
        let val = prop.value.trim();
        if val.is_empty() {
            continue;
        }
        let type_badge = prop
            .params
            .get("TYPE")
            .map(|t| format!(" ({})", t.to_ascii_lowercase()))
            .unwrap_or_default();

        match prop.name.as_str() {
            "ORG" => {
                let _ = writeln!(md, "- **Organization**: {}", val.replace(';', " / "));
            }
            "TITLE" => {
                let _ = writeln!(md, "- **Title**: {val}");
            }
            "ROLE" => {
                let _ = writeln!(md, "- **Role**: {val}");
            }
            "EMAIL" => {
                let _ = writeln!(md, "- **Email{type_badge}**: {val}");
            }
            "TEL" => {
                let _ = writeln!(md, "- **Phone{type_badge}**: {val}");
            }
            "ADR" => {
                let addr = val
                    .split(';')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
                    .join(", ");
                if !addr.is_empty() {
                    let _ = writeln!(md, "- **Address{type_badge}**: {addr}");
                }
            }
            "URL" => {
                let _ = writeln!(md, "- **Website**: {val}");
            }
            "NOTE" => {
                let _ = writeln!(md, "\n{val}");
            }
            _ => {}
        }
    }

    IngestedSection {
        heading_level: 2,
        heading: full_name.clone(),
        markdown_body: md.trim_end().to_owned(),
        provenance: ProvenanceSpan::new(source_name, start_line, end_line, vec![full_name]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_folded_ics_events_rrule_and_vcards() {
        let ics = concat!(
            "BEGIN:VCALENDAR\r\n",
            "X-WR-CALNAME:Engineering Syncs\r\n",
            "BEGIN:VEVENT\r\n",
            "SUMMARY:Architecture \r\n Review\r\n",
            "DTSTART;TZID=America/Los_Angeles:20261228T100000\r\n",
            "RRULE:FREQ=WEEKLY;BYDAY=MO,TH;COUNT=8\r\n",
            "ATTENDEE;CN=\"Grace Hopper\";PARTSTAT=ACCEPTED:mailto:grace@navy.mil\r\n",
            "DESCRIPTION:Agenda:\\n1. Memory safety\\, 2. Throughput\r\n",
            "END:VEVENT\r\n",
            "END:VCALENDAR\r\n"
        );
        let doc = IcsCalendarConverter.convert("team.ics", ics);
        assert!(doc.markdown.contains("## Architecture Review"));
        assert!(doc.markdown.contains("Weekly on MO,TH (8 occurrences)"));
        assert!(doc.markdown.contains("Grace Hopper <grace@navy.mil> (accepted)"));
        assert_eq!(doc.sections[1].provenance.start_line, 3);
        assert_eq!(doc.sections[1].provenance.end_line, 10);

        let vcf = "BEGIN:VCARD\nVERSION:4.0\nFN:Grace Hopper\nORG:US Navy\nEMAIL;TYPE=work:grace@navy.mil\nEND:VCARD\n";
        let vdoc = VCardConverter.convert("contacts.vcf", vcf);
        assert!(vdoc.markdown.contains("- **Email (work)**: grace@navy.mil"));
    }
}

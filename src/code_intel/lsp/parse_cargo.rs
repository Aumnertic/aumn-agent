use serde_json::Value;

use crate::code_intel::lsp::diag_model::{
    BuildCheckReport, DiagLevel, DiagTool, ParsedTestFailure, ReplacementEdit,
    StructuredDiagnostic,
};

/// Parses `cargo check --message-format=json`, raw `rustc --error-format=json` NDJSON,
/// and `cargo test` libtest stdout blocks into a unified [`BuildCheckReport`].
pub fn parse_cargo_output(output: &str) -> BuildCheckReport {
    let mut report = BuildCheckReport::empty(DiagTool::CargoRustc);
    let mut non_json_lines: Vec<&str> = Vec::new();

    for raw_line in output.lines() {
        let trimmed = raw_line.trim();
        if trimmed.starts_with('{')
            && let Ok(json_val) = serde_json::from_str::<Value>(trimmed)
        {
            parse_single_cargo_json_event(&json_val, &mut report);
            continue;
        }
        non_json_lines.push(raw_line.trim_end_matches('\r'));
    }

    parse_cargo_libtest_text(&non_json_lines, &mut report);
    report.deduplicate_and_sort();
    report
}

fn parse_single_cargo_json_event(val: &Value, report: &mut BuildCheckReport) {
    // Handle Cargo wrapper `{"reason":"compiler-message","message":{...}}`
    // as well as bare rustc `{"$message_type":"diagnostic","message":"...","level":"error",...}`.
    let diag_obj = if val.get("reason").and_then(Value::as_str) == Some("compiler-message") {
        val.get("message")
    } else if val.get("level").is_some() && val.get("spans").is_some() {
        Some(val)
    } else {
        None
    };

    let Some(msg_obj) = diag_obj else {
        return;
    };

    let level_str = msg_obj.get("level").and_then(Value::as_str).unwrap_or("");
    // Skip summary noise lines such as `"aborting due to 2 previous errors"`.
    let message = msg_obj
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if message.is_empty()
        || message.starts_with("aborting due to ")
        || message.starts_with("For more information about this error")
        || level_str == "failure-note"
    {
        return;
    }

    let level = match level_str {
        "error" | "error: internal compiler error" => DiagLevel::Error,
        "warning" => DiagLevel::Warning,
        "note" => DiagLevel::Info,
        _ => DiagLevel::Hint,
    };

    let code = msg_obj
        .get("code")
        .and_then(|c| c.get("code"))
        .and_then(Value::as_str)
        .map(str::to_string);

    let spans = msg_obj
        .get("spans")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let primary_span = spans
        .iter()
        .find(|s| s.get("is_primary").and_then(Value::as_bool) == Some(true))
        .or_else(|| spans.first());

    let (file_path, line, column, end_line, end_column) = if let Some(ps) = primary_span {
        (
            ps.get("file_name")
                .and_then(Value::as_str)
                .map(|s| s.replace('\\', "/")),
            ps.get("line_start").and_then(Value::as_u64).map(|v| v as usize),
            ps.get("column_start")
                .and_then(Value::as_u64)
                .map(|v| v as usize),
            ps.get("line_end").and_then(Value::as_u64).map(|v| v as usize),
            ps.get("column_end")
                .and_then(Value::as_u64)
                .map(|v| v as usize),
        )
    } else {
        (None, None, None, None, None)
    };

    let mut notes = Vec::new();
    let mut suggestions = Vec::new();

    for sp in &spans {
        if let Some(label) = sp.get("label").and_then(Value::as_str)
            && !label.trim().is_empty()
        {
            notes.push(label.trim().to_string());
        }
        collect_span_replacement(sp, None, &mut suggestions);
    }

    if let Some(children) = msg_obj.get("children").and_then(Value::as_array) {
        for child in children {
            let c_msg = child
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if !c_msg.is_empty() {
                notes.push(c_msg.to_string());
            }
            if let Some(c_spans) = child.get("spans").and_then(Value::as_array) {
                for csp in c_spans {
                    collect_span_replacement(
                        csp,
                        (!c_msg.is_empty()).then(|| c_msg.to_string()),
                        &mut suggestions,
                    );
                }
            }
        }
    }

    let rendered_snippet = msg_obj
        .get("rendered")
        .and_then(Value::as_str)
        .map(str::to_string);

    report.diagnostics.push(StructuredDiagnostic {
        tool: DiagTool::CargoRustc,
        level,
        code,
        message,
        file_path,
        line,
        column,
        end_line,
        end_column,
        notes,
        suggestions,
        rendered_snippet,
    });
}

fn collect_span_replacement(
    span: &Value,
    message: Option<String>,
    out: &mut Vec<ReplacementEdit>,
) {
    let Some(rep) = span.get("suggested_replacement").and_then(Value::as_str) else {
        return;
    };
    let Some(file_name) = span.get("file_name").and_then(Value::as_str) else {
        return;
    };
    let start_line = span
        .get("line_start")
        .and_then(Value::as_u64)
        .unwrap_or(1) as usize;
    let start_col = span
        .get("column_start")
        .and_then(Value::as_u64)
        .unwrap_or(1) as usize;
    let end_line = span
        .get("line_end")
        .and_then(Value::as_u64)
        .unwrap_or(start_line as u64) as usize;
    let end_col = span
        .get("column_end")
        .and_then(Value::as_u64)
        .unwrap_or(start_col as u64) as usize;
    let applicability = span
        .get("suggestion_applicability")
        .and_then(Value::as_str)
        .map(str::to_string);

    out.push(ReplacementEdit {
        file_path: file_name.replace('\\', "/"),
        start_line,
        start_col,
        end_line,
        end_col,
        replacement: rep.to_string(),
        applicability,
        message,
    });
}

fn parse_cargo_libtest_text(lines: &[&str], report: &mut BuildCheckReport) {
    let mut i = 0usize;
    while i < lines.len() {
        let line = lines[i].trim();

        // Parse summary line: `test result: FAILED. 12 passed; 2 failed; 0 ignored; ...`
        if let Some(rest) = line.strip_prefix("test result:") {
            for part in rest.split(['.', ';']) {
                let pt = part.trim();
                if let Some(n_str) = pt.strip_suffix(" passed")
                    && let Ok(n) = n_str.trim().parse::<usize>()
                {
                    report.passed_tests += n;
                } else if let Some(n_str) = pt.strip_suffix(" failed")
                    && let Ok(n) = n_str.trim().parse::<usize>()
                {
                    report.failed_tests += n;
                }
            }
            i += 1;
            continue;
        }

        // Parse failure stdout header: `---- module::tests::my_case stdout ----`
        if let Some(inner) = line
            .strip_prefix("---- ")
            .and_then(|s| s.strip_suffix(" stdout ----"))
        {
            let test_name = inner.trim().to_string();
            i += 1;
            let mut block_lines = Vec::new();
            let mut panic_file = None;
            let mut panic_line = None;
            let mut panic_msg = String::new();

            while i < lines.len() {
                let cur = lines[i];
                let ct = cur.trim();
                if ct.starts_with("---- ") || ct == "failures:" || ct.starts_with("test result:") {
                    break;
                }
                if let Some(at_pos) = ct.find("panicked at ") {
                    let after_at = &ct[at_pos + "panicked at ".len()..];
                    // Rust 2021/2024 panic format: `panicked at src/foo.rs:42:9:`
                    let loc_part = after_at.trim_end_matches(':');
                    if let Some((f, l, _)) = split_file_line_col(loc_part) {
                        panic_file = Some(f);
                        panic_line = Some(l);
                        if let Some(next_msg) = lines.get(i + 1) {
                            panic_msg = next_msg.trim().to_string();
                        }
                    } else if let Some((msg_part, loc_tail)) = after_at.rsplit_once(", ")
                        && let Some((f, l, _)) = split_file_line_col(loc_tail)
                    {
                        panic_file = Some(f);
                        panic_line = Some(l);
                        panic_msg = msg_part.trim_matches('\'').to_string();
                    }
                }
                block_lines.push(cur);
                i += 1;
            }

            if panic_msg.is_empty() {
                panic_msg = block_lines
                    .iter()
                    .map(|s| s.trim())
                    .find(|s| !s.is_empty() && !s.starts_with("note:"))
                    .unwrap_or("test panicked")
                    .to_string();
            }

            report.test_failures.push(ParsedTestFailure {
                tool: DiagTool::CargoRustc,
                suite_or_package: None,
                test_name,
                file_path: panic_file,
                line: panic_line,
                failure_summary: panic_msg,
                details: block_lines.join("\n").trim().to_string(),
            });
            continue;
        }

        i += 1;
    }

    if report.failed_tests < report.test_failures.len() {
        report.failed_tests = report.test_failures.len();
    }
}

pub(crate) fn split_file_line_col(raw: &str) -> Option<(String, usize, Option<usize>)> {
    let mut rparts = raw.trim().rsplitn(3, ':');
    let last = rparts.next()?.trim();
    let second = rparts.next()?.trim();
    if let Some(first) = rparts.next()
        && let (Ok(line), Ok(col)) = (second.parse::<usize>(), last.parse::<usize>())
    {
        return Some((first.trim().replace('\\', "/"), line, Some(col)));
    }
    if let Ok(line) = last.parse::<usize>() {
        return Some((second.replace('\\', "/"), line, None));
    }
    None
}

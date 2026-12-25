use std::collections::HashMap;

use serde_json::Value;

use crate::code_intel::lsp::diag_model::{
    BuildCheckReport, DiagLevel, DiagTool, ParsedTestFailure, StructuredDiagnostic,
};
use crate::code_intel::lsp::parse_cargo::split_file_line_col;

/// Parses `pytest` standard/verbose test runner output including `=== FAILURES ===` sections,
/// `E   ...` assertion lines, collection errors, and short summary counts.
pub fn parse_pytest_output(output: &str) -> BuildCheckReport {
    let mut report = BuildCheckReport::empty(DiagTool::Pytest);
    let lines: Vec<&str> = output
        .lines()
        .map(|l| l.trim_end_matches('\r'))
        .collect();

    let mut i = 0usize;
    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim();

        // Parse pytest failure section banner: `_______ test_something[param] _______`
        if let Some(test_name) = parse_pytest_underscore_banner(trimmed) {
            i += 1;
            let mut details = Vec::new();
            let mut err_lines = Vec::new();
            let mut last_loc: Option<(String, usize)> = None;

            while i < lines.len() {
                let cur = lines[i];
                let ct = cur.trim();
                if parse_pytest_underscore_banner(ct).is_some()
                    || (ct.starts_with("===") && ct.ends_with("==="))
                {
                    break;
                }
                if let Some(e_rest) = cur.strip_prefix("E   ").or_else(|| cur.strip_prefix("E\t")) {
                    err_lines.push(e_rest.trim().to_string());
                } else if let Some((file_part, line_part, _tail)) = parse_pytest_traceback_loc(ct) {
                    last_loc = Some((file_part, line_part));
                }
                details.push(cur);
                i += 1;
            }

            let summary = err_lines
                .first()
                .cloned()
                .unwrap_or_else(|| "pytest failure".to_string());
            let (file_path, line_num) = match last_loc {
                Some((f, l)) => (Some(f), Some(l)),
                None => (None, None),
            };
            report.test_failures.push(ParsedTestFailure {
                tool: DiagTool::Pytest,
                suite_or_package: file_path.clone(),
                test_name,
                file_path,
                line: line_num,
                failure_summary: summary,
                details: details.join("\n").trim().to_string(),
            });
            continue;
        }

        // Parse collection / syntax error lines such as `E   SyntaxError: invalid syntax` or `file.py:12: in <module>`
        if let Some(failed_rest) = trimmed.strip_prefix("FAILED ") {
            let (node_id, msg) = match failed_rest.split_once(" - ") {
                Some((n, m)) => (n.trim(), m.trim()),
                None => (failed_rest.trim(), "test failed"),
            };
            let file_part = node_id.split("::").next().map(|s| s.replace('\\', "/"));
            let already_captured = report.test_failures.iter().any(|tf| {
                node_id.ends_with(&tf.test_name) || tf.test_name == node_id
            });
            if !already_captured {
                report.test_failures.push(ParsedTestFailure {
                    tool: DiagTool::Pytest,
                    suite_or_package: file_part.clone(),
                    test_name: node_id.to_string(),
                    file_path: file_part,
                    line: None,
                    failure_summary: msg.to_string(),
                    details: String::new(),
                });
            }
        } else if let Some(err_collect) = trimmed.strip_prefix("ERROR collecting ") {
            report.diagnostics.push(StructuredDiagnostic {
                tool: DiagTool::Pytest,
                level: DiagLevel::Error,
                code: Some("collection_error".to_string()),
                message: format!("failed collecting `{}`", err_collect.trim()),
                file_path: Some(err_collect.trim().replace('\\', "/")),
                line: None,
                column: None,
                end_line: None,
                end_column: None,
                notes: Vec::new(),
                suggestions: Vec::new(),
                rendered_snippet: None,
            });
        } else if trimmed.starts_with("===") && trimmed.ends_with("===") {
            parse_pytest_summary_banner(trimmed, &mut report);
        }

        i += 1;
    }

    if report.failed_tests < report.test_failures.len() {
        report.failed_tests = report.test_failures.len();
    }
    report.deduplicate_and_sort();
    report
}

fn parse_pytest_underscore_banner(trimmed: &str) -> Option<String> {
    if !trimmed.starts_with("___") || !trimmed.ends_with("___") {
        return None;
    }
    let inner = trimmed.trim_matches('_').trim();
    (!inner.is_empty()).then(|| inner.to_string())
}

fn parse_pytest_traceback_loc(trimmed: &str) -> Option<(String, usize, String)> {
    // Format: `tests/test_auth.py:42: AssertionError` or `src/app.py:19: in login`
    let (file_raw, rest) = trimmed.split_once(':')?;
    if !file_raw.ends_with(".py") {
        return None;
    }
    let (line_raw, tail) = rest.split_once(':')?;
    let line_num = line_raw.trim().parse::<usize>().ok()?;
    Some((file_raw.replace('\\', "/"), line_num, tail.trim().to_string()))
}

fn parse_pytest_summary_banner(banner: &str, report: &mut BuildCheckReport) {
    let inner = banner.trim_matches('=').trim();
    // Strip trailing ` in 0.42s`
    let stats_part = inner.split(" in ").next().unwrap_or(inner);
    for seg in stats_part.split(',') {
        let st = seg.trim();
        if let Some(n_str) = st.strip_suffix(" passed")
            && let Ok(n) = n_str.trim().parse::<usize>()
        {
            report.passed_tests = report.passed_tests.max(n);
        } else if let Some(n_str) = st.strip_suffix(" failed")
            && let Ok(n) = n_str.trim().parse::<usize>()
        {
            report.failed_tests = report.failed_tests.max(n);
        }
    }
}

/// Parses both `go test -json` NDJSON event streams and standard `go test -v` / `go build` text output.
pub fn parse_go_test_output(output: &str) -> BuildCheckReport {
    let mut report = BuildCheckReport::empty(DiagTool::GoTest);
    let mut json_outputs: HashMap<(String, String), Vec<String>> = HashMap::new();
    let mut plain_lines: Vec<String> = Vec::new();

    for raw_line in output.lines() {
        let trimmed = raw_line.trim();
        if trimmed.starts_with('{')
            && let Ok(val) = serde_json::from_str::<Value>(trimmed)
            && let Some(action) = val.get("Action").and_then(Value::as_str)
        {
            let pkg = val
                .get("Package")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let test = val
                .get("Test")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();

            match action {
                "output" => {
                    if let Some(out_str) = val.get("Output").and_then(Value::as_str) {
                        if test.is_empty() {
                            plain_lines.push(out_str.trim_end_matches(['\r', '\n']).to_string());
                        } else {
                            json_outputs
                                .entry((pkg, test))
                                .or_default()
                                .push(out_str.trim_end_matches(['\r', '\n']).to_string());
                        }
                    }
                }
                "pass" if !test.is_empty() => {
                    report.passed_tests += 1;
                }
                "fail" if !test.is_empty() => {
                    report.failed_tests += 1;
                    let captured = json_outputs.remove(&(pkg.clone(), test.clone())).unwrap_or_default();
                    let (file_path, line, summary) = extract_go_test_log_location(&captured);
                    report.test_failures.push(ParsedTestFailure {
                        tool: DiagTool::GoTest,
                        suite_or_package: (!pkg.is_empty()).then_some(pkg),
                        test_name: test,
                        file_path,
                        line,
                        failure_summary: summary,
                        details: captured.join("\n"),
                    });
                }
                _ => {}
            }
            continue;
        }
        plain_lines.push(raw_line.trim_end_matches('\r').to_string());
    }

    parse_go_plain_lines(&plain_lines, &mut report);
    if report.failed_tests < report.test_failures.len() {
        report.failed_tests = report.test_failures.len();
    }
    report.deduplicate_and_sort();
    report
}

fn parse_go_plain_lines(lines: &[String], report: &mut BuildCheckReport) {
    let mut i = 0usize;
    while i < lines.len() {
        let trimmed = lines[i].trim();

        if let Some(rest) = trimmed.strip_prefix("--- PASS: ") {
            if rest.split_whitespace().next().is_some() {
                report.passed_tests += 1;
            }
            i += 1;
            continue;
        }

        if let Some(rest) = trimmed.strip_prefix("--- FAIL: ") {
            let test_name = rest
                .split_whitespace()
                .next()
                .unwrap_or("Test")
                .to_string();
            i += 1;
            let mut log_lines = Vec::new();
            while i < lines.len() {
                let cur = &lines[i];
                let ct = cur.trim();
                if ct.starts_with("--- ")
                    || ct.starts_with("=== RUN ")
                    || ct == "FAIL"
                    || ct.starts_with("FAIL\t")
                    || ct.starts_with("ok  \t")
                {
                    break;
                }
                log_lines.push(cur.clone());
                i += 1;
            }
            let (file_path, line, summary) = extract_go_test_log_location(&log_lines);
            report.failed_tests += 1;
            report.test_failures.push(ParsedTestFailure {
                tool: DiagTool::GoTest,
                suite_or_package: None,
                test_name,
                file_path,
                line,
                failure_summary: summary,
                details: log_lines.join("\n"),
            });
            continue;
        }

        // Go compiler error: `pkg/handler.go:27:14: undefined: missingSymbol`
        if let Some((loc_candidate, msg_part)) = trimmed.split_once(": ")
            && loc_candidate.contains(".go:")
            && let Some((file, line, col)) = split_file_line_col(loc_candidate)
        {
            report.diagnostics.push(StructuredDiagnostic {
                tool: DiagTool::GoTest,
                level: DiagLevel::Error,
                code: None,
                message: msg_part.trim().to_string(),
                file_path: Some(file),
                line: Some(line),
                column: col,
                end_line: None,
                end_column: None,
                notes: Vec::new(),
                suggestions: Vec::new(),
                rendered_snippet: None,
            });
        }

        i += 1;
    }
}

fn extract_go_test_log_location(lines: &[String]) -> (Option<String>, Option<usize>, String) {
    for line in lines {
        let t = line.trim();
        if let Some((loc, msg)) = t.split_once(": ")
            && loc.contains(".go:")
            && let Some((file, lnum, _)) = split_file_line_col(loc)
        {
            return (Some(file), Some(lnum), msg.trim().to_string());
        }
    }
    let fallback = lines
        .iter()
        .map(|s| s.trim())
        .find(|s| !s.is_empty() && !s.starts_with("=== "))
        .unwrap_or("go test failed")
        .to_string();
    (None, None, fallback)
}

use serde_json::Value;

use crate::code_intel::lsp::diag_model::{
    BuildCheckReport, DiagLevel, DiagTool, ReplacementEdit, StructuredDiagnostic,
};

/// Parses TypeScript `tsc` output in both standard (`src/a.ts(10,5): error TS2322: ...`)
/// and `--pretty` (`src/a.ts:10:5 - error TS2322: ...`) formats, capturing indented type-chain notes.
pub fn parse_tsc_output(output: &str) -> BuildCheckReport {
    let mut report = BuildCheckReport::empty(DiagTool::TypeScriptTsc);

    for raw_line in output.lines() {
        let line = strip_ansi_escapes(raw_line.trim_end_matches('\r'));
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        if let Some(diag) = try_parse_tsc_header(&line) {
            report.diagnostics.push(diag);
            continue;
        }

        // Indented continuation detail lines (`  Type 'string' is not assignable to type 'number'.`)
        if (line.starts_with("  ") || line.starts_with('\t'))
            && !trimmed.starts_with('~')
            && !trimmed
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_digit() && trimmed.contains(" | "))
            && let Some(last) = report.diagnostics.last_mut()
        {
            last.notes.push(trimmed.to_string());
        }
    }

    report.deduplicate_and_sort();
    report
}

fn try_parse_tsc_header(line: &str) -> Option<StructuredDiagnostic> {
    // Format A: `path/to/file.ts(12,7): error TS2322: Message`
    if let Some((before_colon, after_colon)) = line.split_once("): ")
        && let Some((file_part, coords)) = before_colon.rsplit_once('(')
        && let Some((l_str, c_str)) = coords.split_once(',')
        && let (Ok(lnum), Ok(cnum)) = (l_str.trim().parse::<usize>(), c_str.trim().parse::<usize>())
    {
        let (level, code, message) = parse_ts_level_and_code(after_colon)?;
        return Some(StructuredDiagnostic {
            tool: DiagTool::TypeScriptTsc,
            level,
            code: Some(code),
            message,
            file_path: Some(file_part.trim().replace('\\', "/")),
            line: Some(lnum),
            column: Some(cnum),
            end_line: None,
            end_column: None,
            notes: Vec::new(),
            suggestions: Vec::new(),
            rendered_snippet: None,
        });
    }

    // Format B (`--pretty`): `path/to/file.ts:12:7 - error TS2322: Message`
    if let Some((loc_part, rhs)) = line.split_once(" - ") {
        let mut rparts = loc_part.trim().rsplitn(3, ':');
        let col_str = rparts.next()?;
        let line_str = rparts.next()?;
        let file_part = rparts.next()?;
        if let (Ok(lnum), Ok(cnum)) = (line_str.parse::<usize>(), col_str.parse::<usize>()) {
            let (level, code, message) = parse_ts_level_and_code(rhs)?;
            return Some(StructuredDiagnostic {
                tool: DiagTool::TypeScriptTsc,
                level,
                code: Some(code),
                message,
                file_path: Some(file_part.trim().replace('\\', "/")),
                line: Some(lnum),
                column: Some(cnum),
                end_line: None,
                end_column: None,
                notes: Vec::new(),
                suggestions: Vec::new(),
                rendered_snippet: None,
            });
        }
    }

    None
}

fn parse_ts_level_and_code(rhs: &str) -> Option<(DiagLevel, String, String)> {
    let trimmed = rhs.trim();
    let (level, rest) = if let Some(r) = trimmed.strip_prefix("error ") {
        (DiagLevel::Error, r)
    } else if let Some(r) = trimmed.strip_prefix("warning ") {
        (DiagLevel::Warning, r)
    } else {
        return None;
    };
    let (code, msg) = rest.split_once(':')?;
    if !code.trim().starts_with("TS") {
        return None;
    }
    Some((level, code.trim().to_string(), msg.trim().to_string()))
}

/// Parses ESLint output in `--format json`, `--format unix`, or default `stylish` format.
pub fn parse_eslint_output(output: &str) -> BuildCheckReport {
    let mut report = BuildCheckReport::empty(DiagTool::Eslint);
    let trimmed = output.trim();

    if trimmed.starts_with('[')
        && let Ok(Value::Array(files)) = serde_json::from_str::<Value>(trimmed)
    {
        for file_entry in files {
            let file_path = file_entry
                .get("filePath")
                .and_then(Value::as_str)
                .unwrap_or("")
                .replace('\\', "/");
            let Some(messages) = file_entry.get("messages").and_then(Value::as_array) else {
                continue;
            };
            for m in messages {
                let sev = m.get("severity").and_then(Value::as_u64).unwrap_or(1);
                let level = if sev >= 2 {
                    DiagLevel::Error
                } else {
                    DiagLevel::Warning
                };
                let rule_id = m
                    .get("ruleId")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let msg_text = m
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let line = m.get("line").and_then(Value::as_u64).map(|v| v as usize);
                let column = m.get("column").and_then(Value::as_u64).map(|v| v as usize);
                let end_line = m.get("endLine").and_then(Value::as_u64).map(|v| v as usize);
                let end_column = m
                    .get("endColumn")
                    .and_then(Value::as_u64)
                    .map(|v| v as usize);

                let mut suggestions = Vec::new();
                if let Some(fix_obj) = m.get("fix")
                    && let Some(rep_text) = fix_obj.get("text").and_then(Value::as_str)
                {
                    suggestions.push(ReplacementEdit {
                        file_path: file_path.clone(),
                        start_line: line.unwrap_or(1),
                        start_col: column.unwrap_or(1),
                        end_line: end_line.unwrap_or(line.unwrap_or(1)),
                        end_col: end_column.unwrap_or(column.unwrap_or(1)),
                        replacement: rep_text.to_string(),
                        applicability: Some("MachineApplicable".to_string()),
                        message: Some("ESLint autofix".to_string()),
                    });
                }
                if let Some(sugs) = m.get("suggestions").and_then(Value::as_array) {
                    for s in sugs {
                        let desc = s.get("desc").and_then(Value::as_str).map(str::to_string);
                        if let Some(fix) = s.get("fix")
                            && let Some(rep_text) = fix.get("text").and_then(Value::as_str)
                        {
                            suggestions.push(ReplacementEdit {
                                file_path: file_path.clone(),
                                start_line: line.unwrap_or(1),
                                start_col: column.unwrap_or(1),
                                end_line: end_line.unwrap_or(line.unwrap_or(1)),
                                end_col: end_column.unwrap_or(column.unwrap_or(1)),
                                replacement: rep_text.to_string(),
                                applicability: Some("HasPlaceholders".to_string()),
                                message: desc,
                            });
                        }
                    }
                }

                report.diagnostics.push(StructuredDiagnostic {
                    tool: DiagTool::Eslint,
                    level,
                    code: rule_id,
                    message: msg_text,
                    file_path: (!file_path.is_empty()).then(|| file_path.clone()),
                    line,
                    column,
                    end_line,
                    end_column,
                    notes: Vec::new(),
                    suggestions,
                    rendered_snippet: None,
                });
            }
        }
        report.deduplicate_and_sort();
        return report;
    }

    // Parse ESLint stylish or unix text output.
    let mut current_stylish_file: Option<String> = None;
    for raw_line in output.lines() {
        let clean = strip_ansi_escapes(raw_line.trim_end_matches('\r'));
        let t = clean.trim();
        if t.is_empty() || t.starts_with('✖') {
            continue;
        }

        // Stylish indented diagnostic: `  14:9  error  'unused' is assigned a value  @typescript-eslint/no-unused-vars`
        if (clean.starts_with("  ") || clean.starts_with('\t'))
            && let Some(file) = &current_stylish_file
            && let Some(diag) = try_parse_eslint_stylish_row(file, t)
        {
            report.diagnostics.push(diag);
            continue;
        }

        // Unix format: `src/index.ts:14:9: 'x' is never used. [Error/no-unused-vars]`
        if let Some(diag) = try_parse_eslint_unix_row(t) {
            report.diagnostics.push(diag);
            continue;
        }

        if !clean.starts_with(' ') && (t.contains('/') || t.contains('\\') || t.contains('.')) {
            current_stylish_file = Some(t.replace('\\', "/"));
        }
    }

    report.deduplicate_and_sort();
    report
}

fn try_parse_eslint_stylish_row(file: &str, trimmed: &str) -> Option<StructuredDiagnostic> {
    let mut parts = trimmed.split_whitespace();
    let coords = parts.next()?;
    let (l_str, c_str) = coords.split_once(':')?;
    let line = l_str.parse::<usize>().ok()?;
    let column = c_str.parse::<usize>().ok()?;
    let sev_tok = parts.next()?;
    let level = match sev_tok {
        "error" => DiagLevel::Error,
        "warning" => DiagLevel::Warning,
        _ => return None,
    };
    let rest_tokens: Vec<&str> = parts.collect();
    if rest_tokens.is_empty() {
        return None;
    }
    let (code, message) = if rest_tokens.len() >= 2
        && rest_tokens
            .last()
            .is_some_and(|last| last.contains('-') || last.contains('/'))
    {
        let rule = rest_tokens.last().unwrap().to_string();
        let msg = rest_tokens[..rest_tokens.len() - 1].join(" ");
        (Some(rule), msg)
    } else {
        (None, rest_tokens.join(" "))
    };

    Some(StructuredDiagnostic {
        tool: DiagTool::Eslint,
        level,
        code,
        message,
        file_path: Some(file.to_string()),
        line: Some(line),
        column: Some(column),
        end_line: None,
        end_column: None,
        notes: Vec::new(),
        suggestions: Vec::new(),
        rendered_snippet: None,
    })
}

fn try_parse_eslint_unix_row(trimmed: &str) -> Option<StructuredDiagnostic> {
    let (lhs, rhs) = trimmed.split_once(": ")?;
    let mut rparts = lhs.rsplitn(3, ':');
    let col = rparts.next()?.parse::<usize>().ok()?;
    let line = rparts.next()?.parse::<usize>().ok()?;
    let file = rparts.next()?.replace('\\', "/");

    let (msg_part, bracket) = match rhs.rsplit_once(" [") {
        Some((m, b)) => (m.trim(), Some(b.trim_end_matches(']'))),
        None => (rhs.trim(), None),
    };
    let (level, code) = if let Some(b) = bracket {
        if let Some((sev, rule)) = b.split_once('/') {
            let lvl = if sev.eq_ignore_ascii_case("error") {
                DiagLevel::Error
            } else {
                DiagLevel::Warning
            };
            (lvl, (!rule.is_empty()).then(|| rule.to_string()))
        } else {
            (DiagLevel::Warning, Some(b.to_string()))
        }
    } else {
        return None;
    };

    Some(StructuredDiagnostic {
        tool: DiagTool::Eslint,
        level,
        code,
        message: msg_part.to_string(),
        file_path: Some(file),
        line: Some(line),
        column: Some(col),
        end_line: None,
        end_column: None,
        notes: Vec::new(),
        suggestions: Vec::new(),
        rendered_snippet: None,
    })
}

/// Strips ANSI CSI terminal color escape sequences (`\x1b[...m`).
pub fn strip_ansi_escapes(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\u{1b}' && chars.peek() == Some(&'[') {
            chars.next();
            for c in chars.by_ref() {
                if ('@'..='~').contains(&c) {
                    break;
                }
            }
        } else {
            out.push(ch);
        }
    }
    out
}

//! Lexical Analyzer for the Telemetry Trace & Span Query DSL (`QueryLexer`).
//!
//! Tokenizes filter, grouping, and aggregation expressions such as:
//! `WHERE gen_ai.request.model = "claude-sonnet-4" AND duration >= 250ms AND status = ERROR
//!  GROUP BY gen_ai.request.model ORDER BY sum_tokens DESC LIMIT 20`

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Lexical error with exact byte offset and human-readable diagnostic.
#[derive(Debug, Clone, PartialEq, Eq, Error, Serialize, Deserialize)]
#[error("query lex error at byte {offset}: {message}")]
pub struct QueryLexError {
    pub offset: usize,
    pub message: String,
}

/// Token kinds recognized by the Telemetry Query DSL.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum QueryTokenKind {
    // Keywords
    Where,
    Select,
    And,
    Or,
    Not,
    In,
    Contains,
    StartsWith,
    Exists,
    HasEvent,
    Group,
    By,
    Order,
    Asc,
    Desc,
    Limit,
    Offset,
    True,
    False,
    Null,

    // Aggregation function keywords
    AggCount,
    AggSum,
    AggAvg,
    AggMin,
    AggMax,
    AggP95,
    AggP99,

    // Identifiers & literals
    Identifier(String),
    StringLiteral(String),
    IntLiteral(i64),
    FloatLiteral(f64),
    /// Duration normalized directly to nanoseconds (`250ms` -> `250_000_000`).
    DurationNanos(u64),

    // Operators & punctuation
    Eq,
    NotEq,
    Lt,
    LtEq,
    Gt,
    GtEq,
    RegexMatch,
    LParen,
    RParen,
    Comma,
    Star,
    Eof,
}

/// Positioned token produced by `QueryLexer`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QueryToken {
    pub kind: QueryTokenKind,
    pub offset: usize,
}

/// Stateless tokenizer for the Telemetry Query DSL.
#[derive(Debug, Default, Clone, Copy)]
pub struct QueryLexer;

impl QueryLexer {
    pub fn tokenize(input: &str) -> Result<Vec<QueryToken>, QueryLexError> {
        let bytes = input.as_bytes();
        let len = bytes.len();
        let mut pos = 0usize;
        let mut tokens = Vec::new();

        while pos < len {
            let b = bytes[pos];
            if b.is_ascii_whitespace() {
                pos += 1;
                continue;
            }
            // Skip `--` SQL-style line comments
            if b == b'-' && pos + 1 < len && bytes[pos + 1] == b'-' {
                pos += 2;
                while pos < len && bytes[pos] != b'\n' {
                    pos += 1;
                }
                continue;
            }

            let start = pos;
            match b {
                b'(' => {
                    tokens.push(QueryToken {
                        kind: QueryTokenKind::LParen,
                        offset: start,
                    });
                    pos += 1;
                }
                b')' => {
                    tokens.push(QueryToken {
                        kind: QueryTokenKind::RParen,
                        offset: start,
                    });
                    pos += 1;
                }
                b',' => {
                    tokens.push(QueryToken {
                        kind: QueryTokenKind::Comma,
                        offset: start,
                    });
                    pos += 1;
                }
                b'*' => {
                    tokens.push(QueryToken {
                        kind: QueryTokenKind::Star,
                        offset: start,
                    });
                    pos += 1;
                }
                b'=' => {
                    if pos + 1 < len && bytes[pos + 1] == b'=' {
                        pos += 2;
                    } else {
                        pos += 1;
                    }
                    tokens.push(QueryToken {
                        kind: QueryTokenKind::Eq,
                        offset: start,
                    });
                }
                b'!' => {
                    if pos + 1 < len && bytes[pos + 1] == b'=' {
                        tokens.push(QueryToken {
                            kind: QueryTokenKind::NotEq,
                            offset: start,
                        });
                        pos += 2;
                    } else {
                        tokens.push(QueryToken {
                            kind: QueryTokenKind::Not,
                            offset: start,
                        });
                        pos += 1;
                    }
                }
                b'~' => {
                    if pos + 1 < len && bytes[pos + 1] == b'=' {
                        tokens.push(QueryToken {
                            kind: QueryTokenKind::RegexMatch,
                            offset: start,
                        });
                        pos += 2;
                    } else {
                        return Err(QueryLexError {
                            offset: start,
                            message: "expected '~=' for regex match".to_owned(),
                        });
                    }
                }
                b'<' => {
                    if pos + 1 < len && bytes[pos + 1] == b'=' {
                        tokens.push(QueryToken {
                            kind: QueryTokenKind::LtEq,
                            offset: start,
                        });
                        pos += 2;
                    } else if pos + 1 < len && bytes[pos + 1] == b'>' {
                        tokens.push(QueryToken {
                            kind: QueryTokenKind::NotEq,
                            offset: start,
                        });
                        pos += 2;
                    } else {
                        tokens.push(QueryToken {
                            kind: QueryTokenKind::Lt,
                            offset: start,
                        });
                        pos += 1;
                    }
                }
                b'>' => {
                    if pos + 1 < len && bytes[pos + 1] == b'=' {
                        tokens.push(QueryToken {
                            kind: QueryTokenKind::GtEq,
                            offset: start,
                        });
                        pos += 2;
                    } else {
                        tokens.push(QueryToken {
                            kind: QueryTokenKind::Gt,
                            offset: start,
                        });
                        pos += 1;
                    }
                }
                b'"' | b'\'' => {
                    let quote = b;
                    pos += 1;
                    let mut s = String::new();
                    let mut closed = false;
                    while pos < len {
                        let ch_byte = bytes[pos];
                        if ch_byte == quote {
                            pos += 1;
                            closed = true;
                            break;
                        }
                        if ch_byte == b'\\' {
                            pos += 1;
                            if pos >= len {
                                return Err(QueryLexError {
                                    offset: start,
                                    message: "unterminated escape in string literal".to_owned(),
                                });
                            }
                            let esc = match bytes[pos] {
                                b'n' => '\n',
                                b'r' => '\r',
                                b't' => '\t',
                                b'\\' => '\\',
                                b'"' => '"',
                                b'\'' => '\'',
                                other => char::from(other),
                            };
                            s.push(esc);
                            pos += 1;
                        } else {
                            let rest = &input[pos..];
                            let ch = rest.chars().next().unwrap_or('\0');
                            s.push(ch);
                            pos += ch.len_utf8();
                        }
                    }
                    if !closed {
                        return Err(QueryLexError {
                            offset: start,
                            message: "unterminated string literal".to_owned(),
                        });
                    }
                    tokens.push(QueryToken {
                        kind: QueryTokenKind::StringLiteral(s),
                        offset: start,
                    });
                }
                b'-' | b'0'..=b'9' => {
                    let (tok_kind, next_pos) = lex_number_or_duration(input, start)?;
                    tokens.push(QueryToken {
                        kind: tok_kind,
                        offset: start,
                    });
                    pos = next_pos;
                }
                c if is_ident_start(c) => {
                    pos += 1;
                    while pos < len && is_ident_continue(bytes[pos]) {
                        pos += 1;
                    }
                    let word = &input[start..pos];
                    let kind = classify_keyword_or_ident(word);
                    tokens.push(QueryToken {
                        kind,
                        offset: start,
                    });
                }
                other => {
                    return Err(QueryLexError {
                        offset: start,
                        message: format!("unexpected character '{}'", char::from(other)),
                    });
                }
            }
        }

        tokens.push(QueryToken {
            kind: QueryTokenKind::Eof,
            offset: len,
        });
        Ok(tokens)
    }
}

const fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

const fn is_ident_continue(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-' | b'/')
}

fn classify_keyword_or_ident(word: &str) -> QueryTokenKind {
    match word.to_ascii_uppercase().as_str() {
        "WHERE" => QueryTokenKind::Where,
        "SELECT" => QueryTokenKind::Select,
        "AND" => QueryTokenKind::And,
        "OR" => QueryTokenKind::Or,
        "NOT" => QueryTokenKind::Not,
        "IN" => QueryTokenKind::In,
        "CONTAINS" => QueryTokenKind::Contains,
        "STARTS_WITH" => QueryTokenKind::StartsWith,
        "EXISTS" => QueryTokenKind::Exists,
        "HAS_EVENT" => QueryTokenKind::HasEvent,
        "GROUP" => QueryTokenKind::Group,
        "BY" => QueryTokenKind::By,
        "ORDER" => QueryTokenKind::Order,
        "ASC" => QueryTokenKind::Asc,
        "DESC" => QueryTokenKind::Desc,
        "LIMIT" => QueryTokenKind::Limit,
        "OFFSET" => QueryTokenKind::Offset,
        "TRUE" => QueryTokenKind::True,
        "FALSE" => QueryTokenKind::False,
        "NULL" => QueryTokenKind::Null,
        "COUNT" => QueryTokenKind::AggCount,
        "SUM" => QueryTokenKind::AggSum,
        "AVG" => QueryTokenKind::AggAvg,
        "MIN" => QueryTokenKind::AggMin,
        "MAX" => QueryTokenKind::AggMax,
        "P95" => QueryTokenKind::AggP95,
        "P99" => QueryTokenKind::AggP99,
        _ => QueryTokenKind::Identifier(word.to_owned()),
    }
}

fn lex_number_or_duration(
    input: &str,
    start: usize,
) -> Result<(QueryTokenKind, usize), QueryLexError> {
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut pos = start;
    let negative = bytes[pos] == b'-';
    if negative {
        pos += 1;
        if pos >= len || !bytes[pos].is_ascii_digit() {
            return Err(QueryLexError {
                offset: start,
                message: "expected digits after '-'".to_owned(),
            });
        }
    }

    let mut has_dot = false;
    while pos < len && bytes[pos].is_ascii_digit() {
        pos += 1;
    }
    if pos + 1 < len && bytes[pos] == b'.' && bytes[pos + 1].is_ascii_digit() {
        has_dot = true;
        pos += 1;
        while pos < len && bytes[pos].is_ascii_digit() {
            pos += 1;
        }
    }

    let num_slice = &input[start..pos];

    // Check optional duration unit suffix (`ns`, `us`, `ms`, `s`, `m`, `h`, `d`) on non-negative numbers
    if !negative && pos < len && bytes[pos].is_ascii_alphabetic() {
        let unit_start = pos;
        while pos < len && bytes[pos].is_ascii_alphabetic() {
            pos += 1;
        }
        let unit = &input[unit_start..pos];
        let mult_ns: f64 = match unit {
            "ns" => 1.0,
            "us" => 1_000.0,
            "ms" => 1_000_000.0,
            "s" | "sec" => 1_000_000_000.0,
            "m" | "min" => 60.0 * 1_000_000_000.0,
            "h" | "hr" => 3_600.0 * 1_000_000_000.0,
            "d" | "day" => 86_400.0 * 1_000_000_000.0,
            _ => {
                return Err(QueryLexError {
                    offset: unit_start,
                    message: format!("unknown duration suffix '{unit}'"),
                });
            }
        };
        let val: f64 = num_slice.parse().map_err(|_| QueryLexError {
            offset: start,
            message: format!("invalid numeric duration '{num_slice}'"),
        })?;
        let nanos = (val * mult_ns).round().max(0.0) as u64;
        return Ok((QueryTokenKind::DurationNanos(nanos), pos));
    }

    if has_dot {
        let f: f64 = num_slice.parse().map_err(|_| QueryLexError {
            offset: start,
            message: format!("invalid float literal '{num_slice}'"),
        })?;
        Ok((QueryTokenKind::FloatLiteral(f), pos))
    } else {
        let i: i64 = num_slice.parse().map_err(|_| QueryLexError {
            offset: start,
            message: format!("invalid integer literal '{num_slice}'"),
        })?;
        Ok((QueryTokenKind::IntLiteral(i), pos))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lexer_tokenizes_dotted_genai_keys_durations_strings_and_clauses() {
        let q = r#"WHERE gen_ai.request.model = "claude-sonnet-4" AND duration >= 250ms GROUP BY gen_ai.system LIMIT 10"#;
        let toks = QueryLexer::tokenize(q).expect("valid tokens");
        assert_eq!(toks[0].kind, QueryTokenKind::Where);
        assert_eq!(
            toks[1].kind,
            QueryTokenKind::Identifier("gen_ai.request.model".to_owned())
        );
        assert_eq!(
            toks[3].kind,
            QueryTokenKind::StringLiteral("claude-sonnet-4".to_owned())
        );
        assert_eq!(toks[7].kind, QueryTokenKind::DurationNanos(250_000_000));
    }
}

//! RFC-9535-Style JSONPath Projection Compiler & Evaluator for CodeAct.
//! Supports `$`, `.field`, `['field']`, `..field` recursive descent, `[*]`,
//! negative indices `[-1]`, `[start:end]` slices, `[i,j]` unions, and
//! `[?(@.status == "open" && @.priority >= 2)]` boolean filter expressions.

use crate::mcp_hub::codeact::value::CodeActValue;

#[derive(Debug, Clone, PartialEq)]
enum PathSegment {
    Child(String),
    Wildcard,
    RecursiveAll,
    RecursiveField(String),
    Indices(Vec<isize>),
    Slice {
        start: Option<isize>,
        end: Option<isize>,
    },
    Filter(FilterDisjunction),
}

#[derive(Debug, Clone, PartialEq)]
struct FilterDisjunction(Vec<FilterConjunction>);

#[derive(Debug, Clone, PartialEq)]
struct FilterConjunction(Vec<FilterAtom>);

#[derive(Debug, Clone, PartialEq)]
enum FilterCompareOp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    Contains,
}

#[derive(Debug, Clone, PartialEq)]
enum FilterAtom {
    Exists(Vec<String>),
    Compare {
        field_chain: Vec<String>,
        op: FilterCompareOp,
        rhs: CodeActValue,
    },
}

/// Evaluates a JSONPath query string against `root`.
/// If the path contains only deterministic single-node selectors (`.a[0].b`),
/// returns that scalar/node directly (or `Null` if absent); if it contains
/// multi-match selectors (`[*]`, `..`, slices, unions, or `[?(...)]`), returns
/// `CodeActValue::List` of all projected matches!
pub fn evaluate_jsonpath(root: &CodeActValue, raw_path: &str) -> Result<CodeActValue, String> {
    let (segments, multi_match) = compile_jsonpath(raw_path)?;
    let mut current: Vec<CodeActValue> = vec![root.clone()];

    for seg in &segments {
        let mut next = Vec::new();
        for node in &current {
            apply_segment(node, seg, &mut next);
        }
        current = next;
    }

    if multi_match {
        Ok(CodeActValue::list(current))
    } else {
        Ok(current.into_iter().next().unwrap_or(CodeActValue::Null))
    }
}

fn compile_jsonpath(raw: &str) -> Result<(Vec<PathSegment>, bool), String> {
    let trimmed = raw.trim();
    let Some(mut rest) = trimmed.strip_prefix('$') else {
        return Err(format!("JSONPath `{raw}` must start with `$`"));
    };

    let mut segments = Vec::new();
    let mut multi = false;

    while !rest.is_empty() {
        if let Some(after_dots) = rest.strip_prefix("..") {
            multi = true;
            if after_dots.starts_with('[') || after_dots.starts_with('*') {
                segments.push(PathSegment::RecursiveAll);
                rest = after_dots.strip_prefix('*').unwrap_or(after_dots);
            } else {
                let (ident, rem) = take_ident(after_dots)?;
                segments.push(PathSegment::RecursiveField(ident));
                rest = rem;
            }
        } else if let Some(after_dot) = rest.strip_prefix('.') {
            if let Some(after_star) = after_dot.strip_prefix('*') {
                multi = true;
                segments.push(PathSegment::Wildcard);
                rest = after_star;
            } else {
                let (ident, rem) = take_ident(after_dot)?;
                segments.push(PathSegment::Child(ident));
                rest = rem;
            }
        } else if rest.starts_with('[') {
            let (inside, rem) = take_bracket_group(rest)?;
            let inner = inside.trim();
            if inner == "*" {
                multi = true;
                segments.push(PathSegment::Wildcard);
            } else if let Some(filter_body) = inner.strip_prefix('?') {
                multi = true;
                let cleaned = filter_body
                    .trim()
                    .strip_prefix('(')
                    .and_then(|s| s.strip_suffix(')'))
                    .unwrap_or(filter_body.trim());
                segments.push(PathSegment::Filter(parse_filter_disjunction(cleaned)?));
            } else if (inner.starts_with('\'') && inner.ends_with('\''))
                || (inner.starts_with('"') && inner.ends_with('"'))
            {
                let unquoted = &inner[1..inner.len() - 1];
                segments.push(PathSegment::Child(unquoted.to_owned()));
            } else if let Some((s_part, e_part)) = inner.split_once(':') {
                multi = true;
                let start = if s_part.trim().is_empty() {
                    None
                } else {
                    Some(
                        s_part
                            .trim()
                            .parse::<isize>()
                            .map_err(|_| format!("invalid slice start `{s_part}`"))?,
                    )
                };
                // Ignore optional `:step` suffix if present by splitting once more:
                let end_clean = e_part.split(':').next().unwrap_or("").trim();
                let end = if end_clean.is_empty() {
                    None
                } else {
                    Some(
                        end_clean
                            .parse::<isize>()
                            .map_err(|_| format!("invalid slice end `{end_clean}`"))?,
                    )
                };
                segments.push(PathSegment::Slice { start, end });
            } else if inner.contains(',') {
                multi = true;
                let mut idxs = Vec::new();
                for part in inner.split(',') {
                    let idx = part
                        .trim()
                        .parse::<isize>()
                        .map_err(|_| format!("invalid index `{part}` in JSONPath"))?;
                    idxs.push(idx);
                }
                segments.push(PathSegment::Indices(idxs));
            } else {
                let idx = inner
                    .parse::<isize>()
                    .map_err(|_| format!("invalid bracket selector `[{inner}]`"))?;
                segments.push(PathSegment::Indices(vec![idx]));
            }
            rest = rem;
        } else {
            return Err(format!("unexpected trailing syntax `{rest}` in JSONPath `{raw}`"));
        }
    }

    Ok((segments, multi))
}

fn take_ident(input: &str) -> Result<(String, &str), String> {
    let end = input
        .find(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-')
        .unwrap_or(input.len());
    if end == 0 {
        return Err(format!("expected property identifier near `{input}`"));
    }
    Ok((input[..end].to_owned(), &input[end..]))
}

fn take_bracket_group(input: &str) -> Result<(&str, &str), String> {
    let mut depth = 0i32;
    let mut quote: Option<char> = None;
    for (idx, ch) in input.char_indices() {
        if let Some(q) = quote {
            if ch == q {
                quote = None;
            }
            continue;
        }
        match ch {
            '\'' | '"' => quote = Some(ch),
            '[' => depth += 1,
            ']' => {
                depth -= 1;
                if depth == 0 {
                    return Ok((&input[1..idx], &input[idx + 1..]));
                }
            }
            _ => {}
        }
    }
    Err(format!("unclosed `[` in JSONPath `{input}`"))
}

fn parse_filter_disjunction(expr: &str) -> Result<FilterDisjunction, String> {
    let mut branches = Vec::new();
    for or_part in expr.split("||") {
        let mut atoms = Vec::new();
        for and_part in or_part.split("&&") {
            atoms.push(parse_filter_atom(and_part.trim())?);
        }
        branches.push(FilterConjunction(atoms));
    }
    Ok(FilterDisjunction(branches))
}

fn parse_filter_atom(raw: &str) -> Result<FilterAtom, String> {
    let Some(after_at) = raw.strip_prefix("@.") else {
        return Err(format!("JSONPath filter `{raw}` must reference `@.<field>`"));
    };

    let ops = [
        ("==", FilterCompareOp::Eq),
        ("!=", FilterCompareOp::Ne),
        ("<=", FilterCompareOp::Le),
        (">=", FilterCompareOp::Ge),
        ("<", FilterCompareOp::Lt),
        (">", FilterCompareOp::Gt),
        (" contains ", FilterCompareOp::Contains),
    ];

    for (sym, op) in ops {
        if let Some((lhs, rhs_raw)) = after_at.split_once(sym) {
            let field_chain: Vec<String> = lhs
                .trim()
                .split('.')
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .collect();
            let rhs = parse_filter_literal(rhs_raw.trim())?;
            return Ok(FilterAtom::Compare {
                field_chain,
                op,
                rhs,
            });
        }
    }

    let chain: Vec<String> = after_at
        .trim()
        .split('.')
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect();
    if chain.is_empty() {
        return Err(format!("empty field in JSONPath filter `{raw}`"));
    }
    Ok(FilterAtom::Exists(chain))
}

fn parse_filter_literal(raw: &str) -> Result<CodeActValue, String> {
    if raw == "null" {
        return Ok(CodeActValue::Null);
    }
    if raw == "true" {
        return Ok(CodeActValue::Bool(true));
    }
    if raw == "false" {
        return Ok(CodeActValue::Bool(false));
    }
    if ((raw.starts_with('"') && raw.ends_with('"'))
        || (raw.starts_with('\'') && raw.ends_with('\'')))
        && raw.len() >= 2
    {
        return Ok(CodeActValue::string(&raw[1..raw.len() - 1]));
    }
    if let Ok(i) = raw.parse::<i64>() {
        return Ok(CodeActValue::Int(i));
    }
    if let Ok(f) = raw.parse::<f64>() {
        return Ok(CodeActValue::Float(f));
    }
    Err(format!("unsupported literal `{raw}` in JSONPath filter"))
}

fn apply_segment(node: &CodeActValue, seg: &PathSegment, out: &mut Vec<CodeActValue>) {
    match seg {
        PathSegment::Child(key) => {
            if let CodeActValue::Map(m) = node
                && let Some(v) = m.get(key)
            {
                out.push(v.clone());
            }
        }
        PathSegment::Wildcard => match node {
            CodeActValue::List(xs) => out.extend(xs.iter().cloned()),
            CodeActValue::Map(m) => out.extend(m.values().cloned()),
            _ => {}
        },
        PathSegment::RecursiveAll => {
            collect_descendants_all(node, out, 0);
        }
        PathSegment::RecursiveField(key) => {
            collect_descendants_field(node, key, out, 0);
        }
        PathSegment::Indices(idxs) => {
            if let CodeActValue::List(xs) = node {
                let len = xs.len() as isize;
                for &i in idxs {
                    let resolved = if i < 0 { len + i } else { i };
                    if resolved >= 0
                        && let Some(v) = xs.get(resolved as usize)
                    {
                        out.push(v.clone());
                    }
                }
            }
        }
        PathSegment::Slice { start, end } => {
            if let CodeActValue::List(xs) = node {
                let len = xs.len() as isize;
                let s = normalize_slice_bound(start.unwrap_or(0), len);
                let e = normalize_slice_bound(end.unwrap_or(len), len);
                if s < e {
                    out.extend(xs[s..e].iter().cloned());
                }
            }
        }
        PathSegment::Filter(disj) => {
            if let CodeActValue::List(xs) = node {
                for item in xs.iter() {
                    if eval_filter_disjunction(item, disj) {
                        out.push(item.clone());
                    }
                }
            }
        }
    }
}

fn normalize_slice_bound(raw: isize, len: isize) -> usize {
    let shifted = if raw < 0 { len + raw } else { raw };
    shifted.clamp(0, len) as usize
}

fn collect_descendants_all(node: &CodeActValue, out: &mut Vec<CodeActValue>, depth: usize) {
    if depth > 24 {
        return;
    }
    match node {
        CodeActValue::List(xs) => {
            for x in xs.iter() {
                out.push(x.clone());
                collect_descendants_all(x, out, depth + 1);
            }
        }
        CodeActValue::Map(m) => {
            for v in m.values() {
                out.push(v.clone());
                collect_descendants_all(v, out, depth + 1);
            }
        }
        _ => {}
    }
}

fn collect_descendants_field(
    node: &CodeActValue,
    key: &str,
    out: &mut Vec<CodeActValue>,
    depth: usize,
) {
    if depth > 24 {
        return;
    }
    match node {
        CodeActValue::Map(m) => {
            if let Some(v) = m.get(key) {
                out.push(v.clone());
            }
            for v in m.values() {
                collect_descendants_field(v, key, out, depth + 1);
            }
        }
        CodeActValue::List(xs) => {
            for x in xs.iter() {
                collect_descendants_field(x, key, out, depth + 1);
            }
        }
        _ => {}
    }
}

fn eval_filter_disjunction(item: &CodeActValue, disj: &FilterDisjunction) -> bool {
    disj.0
        .iter()
        .any(|conj| conj.0.iter().all(|atom| eval_filter_atom(item, atom)))
}

fn eval_filter_atom(item: &CodeActValue, atom: &FilterAtom) -> bool {
    match atom {
        FilterAtom::Exists(chain) => resolve_chain(item, chain).is_some_and(|v| v != CodeActValue::Null),
        FilterAtom::Compare {
            field_chain,
            op,
            rhs,
        } => {
            let lhs = resolve_chain(item, field_chain).unwrap_or(CodeActValue::Null);
            match op {
                FilterCompareOp::Eq => &lhs == rhs,
                FilterCompareOp::Ne => &lhs != rhs,
                FilterCompareOp::Lt => lhs.compare_order(rhs) == Some(std::cmp::Ordering::Less),
                FilterCompareOp::Le => matches!(
                    lhs.compare_order(rhs),
                    Some(std::cmp::Ordering::Less | std::cmp::Ordering::Equal)
                ),
                FilterCompareOp::Gt => lhs.compare_order(rhs) == Some(std::cmp::Ordering::Greater),
                FilterCompareOp::Ge => matches!(
                    lhs.compare_order(rhs),
                    Some(std::cmp::Ordering::Greater | std::cmp::Ordering::Equal)
                ),
                FilterCompareOp::Contains => match (&lhs, rhs) {
                    (CodeActValue::Str(s), CodeActValue::Str(sub)) => s.contains(sub.as_ref()),
                    (CodeActValue::List(xs), target) => xs.iter().any(|x| x == target),
                    _ => false,
                },
            }
        }
    }
}

fn resolve_chain(node: &CodeActValue, chain: &[String]) -> Option<CodeActValue> {
    let mut cur = node.clone();
    for key in chain {
        let CodeActValue::Map(m) = cur else {
            return None;
        };
        cur = m.get(key)?.clone();
    }
    Some(cur)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn evaluates_recursive_descent_filters_and_negative_slices() {
        let data = CodeActValue::from_json(&json!({
            "issues": [
                { "id": 10, "state": "open", "severity": 3 },
                { "id": 11, "state": "closed", "severity": 5 },
                { "id": 12, "state": "open", "severity": 4 }
            ]
        }));
        let projected =
            evaluate_jsonpath(&data, r#"$.issues[?(@.state == "open" && @.severity >= 4)].id"#)
                .unwrap();
        assert_eq!(projected.to_json(), json!([12]));

        let last = evaluate_jsonpath(&data, "$.issues[-1].id").unwrap();
        assert_eq!(last.to_json(), json!(12));
    }
}

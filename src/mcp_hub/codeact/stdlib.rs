//! Pure Deterministic String, Math, Collection, Regex, Crypto, and JSON
//! Standard Library for the Safe CodeAct Interpreter.

use std::collections::{BTreeMap, BTreeSet};

use base64::{Engine, engine::general_purpose::STANDARD};
use regex::Regex;
use sha2::{Digest, Sha256};

use crate::mcp_hub::codeact::jsonpath::evaluate_jsonpath;
use crate::mcp_hub::codeact::value::CodeActValue;

/// Returns `true` if `name` is a built-in pure standard library function.
pub fn is_pure_stdlib_fn(name: &str) -> bool {
    matches!(
        name,
        "len"
            | "is_empty"
            | "type_of"
            | "keys"
            | "values"
            | "entries"
            | "has"
            | "get"
            | "pick"
            | "omit"
            | "merge"
            | "flatten"
            | "unique"
            | "reverse"
            | "take"
            | "skip"
            | "chunk"
            | "zip"
            | "pluck"
            | "group_by_key"
            | "sort"
            | "sum"
            | "min"
            | "max"
            | "avg"
            | "count"
            | "trim"
            | "lower"
            | "upper"
            | "split"
            | "join"
            | "contains"
            | "starts_with"
            | "ends_with"
            | "replace"
            | "slice_chars"
            | "regex_matches"
            | "regex_find_all"
            | "parse_json"
            | "to_json"
            | "jsonpath"
            | "sha256"
            | "base64_encode"
            | "base64_decode"
            | "abs"
            | "round"
            | "floor"
            | "ceil"
            | "clamp"
            | "int"
            | "float"
            | "str"
    )
}

/// Evaluates a pure deterministic stdlib function, returning `(result, extra_gas_cost)`.
pub fn call_pure_stdlib(name: &str, args: &[CodeActValue]) -> Result<(CodeActValue, u64), String> {
    match name {
        "len" | "count" => {
            let v = req_arg(name, args, 0)?;
            let n = match v {
                CodeActValue::Str(s) => s.chars().count() as i64,
                CodeActValue::List(xs) => xs.len() as i64,
                CodeActValue::Map(m) => m.len() as i64,
                CodeActValue::Null => 0,
                other => return Err(format!("`{name}` unsupported on {}", other.type_name())),
            };
            Ok((CodeActValue::Int(n), 2))
        }
        "is_empty" => {
            let (len_val, g) = call_pure_stdlib("len", args)?;
            Ok((CodeActValue::Bool(len_val == CodeActValue::Int(0)), g))
        }
        "type_of" => {
            let v = req_arg(name, args, 0)?;
            Ok((CodeActValue::string(v.type_name()), 1))
        }
        "keys" => {
            let m = req_map(name, args, 0)?;
            let ks = m.keys().map(|k| CodeActValue::string(k.clone())).collect();
            Ok((CodeActValue::list(ks), m.len() as u64 + 2))
        }
        "values" => {
            let m = req_map(name, args, 0)?;
            let vs = m.values().cloned().collect();
            Ok((CodeActValue::list(vs), m.len() as u64 + 2))
        }
        "entries" => {
            let m = req_map(name, args, 0)?;
            let pairs = m
                .iter()
                .map(|(k, v)| CodeActValue::list(vec![CodeActValue::string(k.clone()), v.clone()]))
                .collect();
            Ok((CodeActValue::list(pairs), m.len() as u64 * 2 + 2))
        }
        "has" => {
            let target = req_arg(name, args, 0)?;
            let key = req_str(name, args, 1)?;
            let present = match target {
                CodeActValue::Map(m) => m.contains_key(key),
                CodeActValue::List(xs) => xs.iter().any(|x| matches!(x, CodeActValue::Str(s) if s.as_ref() == key)),
                _ => false,
            };
            Ok((CodeActValue::Bool(present), 2))
        }
        "get" => {
            let target = req_arg(name, args, 0)?;
            let key = req_arg(name, args, 1)?;
            let fallback = args.get(2).cloned().unwrap_or(CodeActValue::Null);
            let found = match (target, key) {
                (CodeActValue::Map(m), CodeActValue::Str(k)) => m.get(k.as_ref()).cloned(),
                (CodeActValue::List(xs), CodeActValue::Int(i)) if *i >= 0 => {
                    xs.get(*i as usize).cloned()
                }
                _ => None,
            };
            Ok((found.unwrap_or(fallback), 2))
        }
        "pick" => {
            let m = req_map(name, args, 0)?;
            let wanted = req_list(name, args, 1)?;
            let mut out = BTreeMap::new();
            for k_val in wanted {
                if let CodeActValue::Str(k) = k_val
                    && let Some(v) = m.get(k.as_ref())
                {
                    out.insert(k.to_string(), v.clone());
                }
            }
            Ok((CodeActValue::map(out), wanted.len() as u64 + 2))
        }
        "omit" => {
            let m = req_map(name, args, 0)?;
            let drop_keys: BTreeSet<&str> = req_list(name, args, 1)?
                .iter()
                .filter_map(|v| match v {
                    CodeActValue::Str(s) => Some(s.as_ref()),
                    _ => None,
                })
                .collect();
            let mut out = BTreeMap::new();
            for (k, v) in m {
                if !drop_keys.contains(k.as_str()) {
                    out.insert(k.clone(), v.clone());
                }
            }
            Ok((CodeActValue::map(out), m.len() as u64 + 2))
        }
        "merge" => {
            let a = req_map(name, args, 0)?;
            let b = req_map(name, args, 1)?;
            let mut merged = a.clone();
            for (k, v) in b {
                merged.insert(k.clone(), v.clone());
            }
            let cost = (a.len() + b.len()) as u64 + 2;
            Ok((CodeActValue::map(merged), cost))
        }
        "flatten" => {
            let xs = req_list(name, args, 0)?;
            let mut flat = Vec::new();
            for item in xs {
                if let CodeActValue::List(inner) = item {
                    flat.extend(inner.iter().cloned());
                } else {
                    flat.push(item.clone());
                }
            }
            let cost = flat.len() as u64 + 2;
            Ok((CodeActValue::list(flat), cost))
        }
        "unique" => {
            let xs = req_list(name, args, 0)?;
            let mut out = Vec::new();
            for item in xs {
                if !out.contains(item) {
                    out.push(item.clone());
                }
            }
            Ok((CodeActValue::list(out), xs.len() as u64 * 2 + 2))
        }
        "reverse" => {
            let v = req_arg(name, args, 0)?;
            match v {
                CodeActValue::List(xs) => {
                    let mut rev: Vec<CodeActValue> = xs.iter().cloned().collect();
                    rev.reverse();
                    Ok((CodeActValue::list(rev), xs.len() as u64 + 2))
                }
                CodeActValue::Str(s) => {
                    let rev: String = s.chars().rev().collect();
                    Ok((CodeActValue::string(rev), s.len() as u64 + 2))
                }
                _ => Err("`reverse` requires list or string".into()),
            }
        }
        "take" => {
            let xs = req_list(name, args, 0)?;
            let n = req_int(name, args, 1)?.max(0) as usize;
            let sliced: Vec<CodeActValue> = xs.iter().take(n).cloned().collect();
            let cost = sliced.len() as u64 + 2;
            Ok((CodeActValue::list(sliced), cost))
        }
        "skip" => {
            let xs = req_list(name, args, 0)?;
            let n = req_int(name, args, 1)?.max(0) as usize;
            let sliced: Vec<CodeActValue> = xs.iter().skip(n).cloned().collect();
            let cost = sliced.len() as u64 + 2;
            Ok((CodeActValue::list(sliced), cost))
        }
        "chunk" => {
            let xs = req_list(name, args, 0)?;
            let size = req_int(name, args, 1)?;
            if size <= 0 {
                return Err("`chunk` size must be positive".into());
            }
            let chunks = xs
                .chunks(size as usize)
                .map(|c| CodeActValue::list(c.to_vec()))
                .collect();
            Ok((CodeActValue::list(chunks), xs.len() as u64 + 3))
        }
        "zip" => {
            let a = req_list(name, args, 0)?;
            let b = req_list(name, args, 1)?;
            let zipped: Vec<CodeActValue> = a
                .iter()
                .zip(b.iter())
                .map(|(x, y)| CodeActValue::list(vec![x.clone(), y.clone()]))
                .collect();
            let cost = zipped.len() as u64 + 2;
            Ok((CodeActValue::list(zipped), cost))
        }
        "pluck" => {
            let xs = req_list(name, args, 0)?;
            let field = req_str(name, args, 1)?;
            let out: Vec<CodeActValue> = xs
                .iter()
                .map(|item| match item {
                    CodeActValue::Map(m) => m.get(field).cloned().unwrap_or(CodeActValue::Null),
                    _ => CodeActValue::Null,
                })
                .collect();
            Ok((CodeActValue::list(out), xs.len() as u64 + 2))
        }
        "group_by_key" => {
            let xs = req_list(name, args, 0)?;
            let field = req_str(name, args, 1)?;
            let mut groups: BTreeMap<String, Vec<CodeActValue>> = BTreeMap::new();
            for item in xs {
                let key = match item {
                    CodeActValue::Map(m) => m
                        .get(field)
                        .map(ToString::to_string)
                        .unwrap_or_else(|| "null".into()),
                    _ => "null".into(),
                };
                groups.entry(key).or_default().push(item.clone());
            }
            let mapped = groups
                .into_iter()
                .map(|(k, v)| (k, CodeActValue::list(v)))
                .collect();
            Ok((CodeActValue::map(mapped), xs.len() as u64 * 2 + 3))
        }
        "sort" => {
            let xs = req_list(name, args, 0)?;
            let mut cloned = xs.clone();
            cloned.sort_by(|a, b| a.compare_order(b).unwrap_or(std::cmp::Ordering::Equal));
            Ok((CodeActValue::list(cloned), xs.len() as u64 * 2 + 3))
        }
        "sum" | "avg" | "min" | "max" => eval_numeric_agg(name, req_list(name, args, 0)?),
        "trim" => Ok((CodeActValue::string(req_str(name, args, 0)?.trim()), 2)),
        "lower" => Ok((CodeActValue::string(req_str(name, args, 0)?.to_lowercase()), 2)),
        "upper" => Ok((CodeActValue::string(req_str(name, args, 0)?.to_uppercase()), 2)),
        "split" => {
            let s = req_str(name, args, 0)?;
            let sep = req_str(name, args, 1)?;
            let parts: Vec<CodeActValue> = s.split(sep).map(CodeActValue::string).collect();
            let cost = parts.len() as u64 + 2;
            Ok((CodeActValue::list(parts), cost))
        }
        "join" => {
            let xs = req_list(name, args, 0)?;
            let sep = args
                .get(1)
                .and_then(|v| match v {
                    CodeActValue::Str(s) => Some(s.as_ref()),
                    _ => None,
                })
                .unwrap_or(",");
            let joined = xs
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(sep);
            let cost = xs.len() as u64 + 2;
            Ok((CodeActValue::string(joined), cost))
        }
        "contains" => {
            let target = req_arg(name, args, 0)?;
            let needle = req_arg(name, args, 1)?;
            let found = match (target, needle) {
                (CodeActValue::Str(s), CodeActValue::Str(sub)) => s.contains(sub.as_ref()),
                (CodeActValue::List(xs), item) => xs.contains(item),
                (CodeActValue::Map(m), CodeActValue::Str(k)) => m.contains_key(k.as_ref()),
                _ => false,
            };
            Ok((CodeActValue::Bool(found), 3))
        }
        "starts_with" => {
            let s = req_str(name, args, 0)?;
            let p = req_str(name, args, 1)?;
            Ok((CodeActValue::Bool(s.starts_with(p)), 2))
        }
        "ends_with" => {
            let s = req_str(name, args, 0)?;
            let p = req_str(name, args, 1)?;
            Ok((CodeActValue::Bool(s.ends_with(p)), 2))
        }
        "replace" => {
            let s = req_str(name, args, 0)?;
            let from = req_str(name, args, 1)?;
            let to = req_str(name, args, 2)?;
            Ok((CodeActValue::string(s.replace(from, to)), (s.len() / 16) as u64 + 3))
        }
        "slice_chars" => {
            let s = req_str(name, args, 0)?;
            let start = req_int(name, args, 1)?.max(0) as usize;
            let count = req_int(name, args, 2)?.max(0) as usize;
            let sub: String = s.chars().skip(start).take(count).collect();
            Ok((CodeActValue::string(sub), 3))
        }
        "regex_matches" => {
            let s = req_str(name, args, 0)?;
            let pat = req_str(name, args, 1)?;
            let re = Regex::new(pat).map_err(|e| format!("invalid regex `{pat}`: {e}"))?;
            Ok((CodeActValue::Bool(re.is_match(s)), 15))
        }
        "regex_find_all" => {
            let s = req_str(name, args, 0)?;
            let pat = req_str(name, args, 1)?;
            let re = Regex::new(pat).map_err(|e| format!("invalid regex `{pat}`: {e}"))?;
            let hits: Vec<CodeActValue> = re
                .find_iter(s)
                .take(1_000)
                .map(|m| CodeActValue::string(m.as_str()))
                .collect();
            let cost = 15 + hits.len() as u64;
            Ok((CodeActValue::list(hits), cost))
        }
        "parse_json" => {
            let s = req_str(name, args, 0)?;
            let parsed: serde_json::Value =
                serde_json::from_str(s).map_err(|e| format!("`parse_json` failed: {e}"))?;
            Ok((CodeActValue::from_json(&parsed), (s.len() / 32) as u64 + 5))
        }
        "to_json" => {
            let v = req_arg(name, args, 0)?;
            let out = serde_json::to_string(&v.to_json()).map_err(|e| e.to_string())?;
            Ok((CodeActValue::string(out), 5))
        }
        "jsonpath" => {
            let v = req_arg(name, args, 0)?;
            let p = req_str(name, args, 1)?;
            let res = evaluate_jsonpath(v, p)?;
            Ok((res, 10))
        }
        "sha256" => {
            let s = req_str(name, args, 0)?;
            let mut h = Sha256::new();
            h.update(s.as_bytes());
            let hex: String = h.finalize().iter().map(|b| format!("{b:02x}")).collect();
            Ok((CodeActValue::string(hex), (s.len() / 64) as u64 + 5))
        }
        "base64_encode" => {
            let s = req_str(name, args, 0)?;
            Ok((CodeActValue::string(STANDARD.encode(s.as_bytes())), 4))
        }
        "base64_decode" => {
            let s = req_str(name, args, 0)?;
            let bytes = STANDARD
                .decode(s.trim())
                .map_err(|e| format!("`base64_decode` error: {e}"))?;
            let decoded = String::from_utf8(bytes)
                .map_err(|e| format!("decoded base64 is not UTF-8: {e}"))?;
            Ok((CodeActValue::string(decoded), 4))
        }
        "abs" => match req_arg(name, args, 0)? {
            CodeActValue::Int(i) => Ok((CodeActValue::Int(i.saturating_abs()), 1)),
            CodeActValue::Float(f) => Ok((CodeActValue::Float(f.abs()), 1)),
            _ => Err("`abs` expects int or float".into()),
        },
        "round" | "floor" | "ceil" => {
            let f = req_arg(name, args, 0)?
                .as_f64()
                .ok_or_else(|| format!("`{name}` expects numeric value"))?;
            let out = match name {
                "round" => f.round(),
                "floor" => f.floor(),
                _ => f.ceil(),
            };
            Ok((CodeActValue::Int(out as i64), 1))
        }
        "clamp" => {
            let val = req_arg(name, args, 0)?
                .as_f64()
                .ok_or("`clamp` expects numeric value")?;
            let lo = req_arg(name, args, 1)?
                .as_f64()
                .ok_or("`clamp` min must be numeric")?;
            let hi = req_arg(name, args, 2)?
                .as_f64()
                .ok_or("`clamp` max must be numeric")?;
            Ok((CodeActValue::Float(val.clamp(lo, hi)), 1))
        }
        "int" => match req_arg(name, args, 0)? {
            CodeActValue::Int(i) => Ok((CodeActValue::Int(*i), 1)),
            CodeActValue::Float(f) => Ok((CodeActValue::Int(*f as i64), 1)),
            CodeActValue::Bool(b) => Ok((CodeActValue::Int(i64::from(*b)), 1)),
            CodeActValue::Str(s) => s
                .trim()
                .parse::<i64>()
                .map(|i| (CodeActValue::Int(i), 2))
                .map_err(|e| format!("`int` parse error: {e}")),
            other => Err(format!("cannot convert {} to int", other.type_name())),
        },
        "float" => match req_arg(name, args, 0)? {
            CodeActValue::Float(f) => Ok((CodeActValue::Float(*f), 1)),
            CodeActValue::Int(i) => Ok((CodeActValue::Float(*i as f64), 1)),
            CodeActValue::Str(s) => s
                .trim()
                .parse::<f64>()
                .map(|f| (CodeActValue::Float(f), 2))
                .map_err(|e| format!("`float` parse error: {e}")),
            other => Err(format!("cannot convert {} to float", other.type_name())),
        },
        "str" => Ok((CodeActValue::string(req_arg(name, args, 0)?.to_string()), 2)),
        _ => Err(format!("unknown stdlib function `{name}`")),
    }
}

fn eval_numeric_agg(name: &str, xs: &[CodeActValue]) -> Result<(CodeActValue, u64), String> {
    if xs.is_empty() {
        return Ok((
            if name == "sum" {
                CodeActValue::Int(0)
            } else {
                CodeActValue::Null
            },
            1,
        ));
    }
    let cost = xs.len() as u64 + 1;
    let mut all_ints = true;
    let mut nums = Vec::with_capacity(xs.len());
    for x in xs {
        match x {
            CodeActValue::Int(i) => nums.push(*i as f64),
            CodeActValue::Float(f) => {
                all_ints = false;
                nums.push(*f);
            }
            _ => return Err(format!("`{name}` requires numeric list elements")),
        }
    }
    match name {
        "sum" => {
            let s: f64 = nums.iter().sum();
            Ok((
                if all_ints {
                    CodeActValue::Int(s as i64)
                } else {
                    CodeActValue::Float(s)
                },
                cost,
            ))
        }
        "avg" => Ok((CodeActValue::Float(nums.iter().sum::<f64>() / nums.len() as f64), cost)),
        "min" => {
            let m = nums.into_iter().fold(f64::INFINITY, f64::min);
            Ok((
                if all_ints {
                    CodeActValue::Int(m as i64)
                } else {
                    CodeActValue::Float(m)
                },
                cost,
            ))
        }
        _ => {
            let m = nums.into_iter().fold(f64::NEG_INFINITY, f64::max);
            Ok((
                if all_ints {
                    CodeActValue::Int(m as i64)
                } else {
                    CodeActValue::Float(m)
                },
                cost,
            ))
        }
    }
}

fn req_arg<'a>(fn_name: &str, args: &'a [CodeActValue], idx: usize) -> Result<&'a CodeActValue, String> {
    args.get(idx)
        .ok_or_else(|| format!("`{fn_name}` missing argument #{}", idx + 1))
}

fn req_str<'a>(fn_name: &str, args: &'a [CodeActValue], idx: usize) -> Result<&'a str, String> {
    match req_arg(fn_name, args, idx)? {
        CodeActValue::Str(s) => Ok(s.as_ref()),
        other => Err(format!(
            "`{fn_name}` arg #{} expected string, got {}",
            idx + 1,
            other.type_name()
        )),
    }
}

fn req_int(fn_name: &str, args: &[CodeActValue], idx: usize) -> Result<i64, String> {
    match req_arg(fn_name, args, idx)? {
        CodeActValue::Int(n) => Ok(*n),
        other => Err(format!(
            "`{fn_name}` arg #{} expected int, got {}",
            idx + 1,
            other.type_name()
        )),
    }
}

fn req_list<'a>(
    fn_name: &str,
    args: &'a [CodeActValue],
    idx: usize,
) -> Result<&'a Vec<CodeActValue>, String> {
    match req_arg(fn_name, args, idx)? {
        CodeActValue::List(xs) => Ok(xs.as_ref()),
        other => Err(format!(
            "`{fn_name}` arg #{} expected list, got {}",
            idx + 1,
            other.type_name()
        )),
    }
}

fn req_map<'a>(
    fn_name: &str,
    args: &'a [CodeActValue],
    idx: usize,
) -> Result<&'a BTreeMap<String, CodeActValue>, String> {
    match req_arg(fn_name, args, idx)? {
        CodeActValue::Map(m) => Ok(m.as_ref()),
        other => Err(format!(
            "`{fn_name}` arg #{} expected map, got {}",
            idx + 1,
            other.type_name()
        )),
    }
}

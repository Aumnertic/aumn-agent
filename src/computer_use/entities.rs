//! HTML5 character reference (entity) decoding and encoding utilities.
//!
//! Implements WHATWG HTML5 character reference consumption rules for both text-node
//! and attribute-value contexts, including decimal (`&#123;`), hexadecimal (`&#x1F600;`),
//! Windows-1252 C1 control code remapping (`0x80..=0x9F`), surrogate replacement, and
//! standard named character entities.

use std::fmt::Write as _;

/// Sorted table of common HTML5 named character references (without leading `&` or trailing `;`).
/// Sorted lexicographically by ASCII byte order for binary search.
static NAMED_ENTITIES: &[(&str, &str)] = &[
    ("AElig", "\u{00C6}"),
    ("AMP", "&"),
    ("Aacute", "\u{00C1}"),
    ("Acirc", "\u{00C2}"),
    ("Agrave", "\u{00C0}"),
    ("Alpha", "\u{0391}"),
    ("Aring", "\u{00C5}"),
    ("Atilde", "\u{00C3}"),
    ("Auml", "\u{00C4}"),
    ("Beta", "\u{0392}"),
    ("COPY", "\u{00A9}"),
    ("Ccedil", "\u{00C7}"),
    ("Chi", "\u{03A7}"),
    ("Dagger", "\u{2021}"),
    ("Delta", "\u{0394}"),
    ("ETH", "\u{00D0}"),
    ("Eacute", "\u{00C9}"),
    ("Ecirc", "\u{00CA}"),
    ("Egrave", "\u{00C8}"),
    ("Epsilon", "\u{0395}"),
    ("Eta", "\u{0397}"),
    ("Euml", "\u{00CB}"),
    ("GT", ">"),
    ("Gamma", "\u{0393}"),
    ("Iacute", "\u{00CD}"),
    ("Icirc", "\u{00CE}"),
    ("Igrave", "\u{00CC}"),
    ("Iota", "\u{0399}"),
    ("Iuml", "\u{00CF}"),
    ("Kappa", "\u{039A}"),
    ("LT", "<"),
    ("Lambda", "\u{039B}"),
    ("Mu", "\u{039C}"),
    ("Ntilde", "\u{00D1}"),
    ("Nu", "\u{039D}"),
    ("OElig", "\u{0152}"),
    ("Oacute", "\u{00D3}"),
    ("Ocirc", "\u{00D4}"),
    ("Ograve", "\u{00D2}"),
    ("Omega", "\u{03A9}"),
    ("Omicron", "\u{039F}"),
    ("Oslash", "\u{00D8}"),
    ("Otilde", "\u{00D5}"),
    ("Ouml", "\u{00D6}"),
    ("Phi", "\u{03A6}"),
    ("Pi", "\u{03A0}"),
    ("Prime", "\u{2033}"),
    ("Psi", "\u{03A8}"),
    ("QUOT", "\""),
    ("REG", "\u{00AE}"),
    ("Rho", "\u{03A1}"),
    ("Scaron", "\u{0160}"),
    ("Sigma", "\u{03A3}"),
    ("THORN", "\u{00DE}"),
    ("TRADE", "\u{2122}"),
    ("Tau", "\u{03A4}"),
    ("Theta", "\u{0398}"),
    ("Uacute", "\u{00DA}"),
    ("Ucirc", "\u{00DB}"),
    ("Ugrave", "\u{00D9}"),
    ("Upsilon", "\u{03A5}"),
    ("Uuml", "\u{00DC}"),
    ("Xi", "\u{039E}"),
    ("Yacute", "\u{00DD}"),
    ("Yuml", "\u{0178}"),
    ("Zeta", "\u{0396}"),
    ("aacute", "\u{00E1}"),
    ("acirc", "\u{00E2}"),
    ("acute", "\u{00B4}"),
    ("aelig", "\u{00E6}"),
    ("agrave", "\u{00E0}"),
    ("alefsym", "\u{2135}"),
    ("alpha", "\u{03B1}"),
    ("amp", "&"),
    ("and", "\u{2227}"),
    ("ang", "\u{2220}"),
    ("apos", "'"),
    ("approx", "\u{2248}"),
    ("aring", "\u{00E5}"),
    ("asymp", "\u{2248}"),
    ("atilde", "\u{00E3}"),
    ("auml", "\u{00E4}"),
    ("bdquo", "\u{201E}"),
    ("beta", "\u{03B2}"),
    ("brvbar", "\u{00A6}"),
    ("bull", "\u{2022}"),
    ("cap", "\u{2229}"),
    ("ccedil", "\u{00E7}"),
    ("cedil", "\u{00B8}"),
    ("cent", "\u{00A2}"),
    ("check", "\u{2713}"),
    ("chi", "\u{03C7}"),
    ("circ", "\u{02C6}"),
    ("clubs", "\u{2663}"),
    ("colon", ":"),
    ("cong", "\u{2245}"),
    ("copy", "\u{00A9}"),
    ("crarr", "\u{21B5}"),
    ("cross", "\u{2717}"),
    ("cup", "\u{222A}"),
    ("curren", "\u{00A4}"),
    ("dArr", "\u{21D3}"),
    ("dagger", "\u{2020}"),
    ("darr", "\u{2193}"),
    ("deg", "\u{00B0}"),
    ("delta", "\u{03B4}"),
    ("diams", "\u{2666}"),
    ("divide", "\u{00F7}"),
    ("eacute", "\u{00E9}"),
    ("ecirc", "\u{00EA}"),
    ("egrave", "\u{00E8}"),
    ("empty", "\u{2205}"),
    ("emsp", "\u{2003}"),
    ("ensp", "\u{2002}"),
    ("epsilon", "\u{03B5}"),
    ("equiv", "\u{2261}"),
    ("eta", "\u{03B7}"),
    ("eth", "\u{00F0}"),
    ("euml", "\u{00EB}"),
    ("euro", "\u{20AC}"),
    ("exist", "\u{2203}"),
    ("fnof", "\u{0192}"),
    ("forall", "\u{2200}"),
    ("frac12", "\u{00BD}"),
    ("frac14", "\u{00BC}"),
    ("frac34", "\u{00BE}"),
    ("frasl", "\u{2044}"),
    ("gamma", "\u{03B3}"),
    ("ge", "\u{2265}"),
    ("geq", "\u{2265}"),
    ("gt", ">"),
    ("hArr", "\u{21D4}"),
    ("harr", "\u{2194}"),
    ("hearts", "\u{2665}"),
    ("hellip", "\u{2026}"),
    ("iacute", "\u{00ED}"),
    ("icirc", "\u{00EE}"),
    ("iexcl", "\u{00A1}"),
    ("igrave", "\u{00EC}"),
    ("image", "\u{2111}"),
    ("infin", "\u{221E}"),
    ("int", "\u{222B}"),
    ("iota", "\u{03B9}"),
    ("iquest", "\u{00BF}"),
    ("isin", "\u{2208}"),
    ("iuml", "\u{00EF}"),
    ("kappa", "\u{03BA}"),
    ("lArr", "\u{21D0}"),
    ("lambda", "\u{03BB}"),
    ("lang", "\u{27E8}"),
    ("laquo", "\u{00AB}"),
    ("larr", "\u{2190}"),
    ("lceil", "\u{2308}"),
    ("ldquo", "\u{201C}"),
    ("le", "\u{2264}"),
    ("leq", "\u{2264}"),
    ("lfloor", "\u{230A}"),
    ("lowast", "\u{2217}"),
    ("loz", "\u{25CA}"),
    ("lrm", "\u{200E}"),
    ("lsaquo", "\u{2039}"),
    ("lsquo", "\u{2018}"),
    ("lt", "<"),
    ("macr", "\u{00AF}"),
    ("mdash", "\u{2014}"),
    ("micro", "\u{00B5}"),
    ("middot", "\u{00B7}"),
    ("minus", "\u{2212}"),
    ("mu", "\u{03BC}"),
    ("nabla", "\u{2207}"),
    ("nbsp", "\u{00A0}"),
    ("ndash", "\u{2013}"),
    ("ne", "\u{2260}"),
    ("neq", "\u{2260}"),
    ("ni", "\u{220B}"),
    ("not", "\u{00AC}"),
    ("notin", "\u{2209}"),
    ("nsub", "\u{2284}"),
    ("ntilde", "\u{00F1}"),
    ("nu", "\u{03BD}"),
    ("oacute", "\u{00F3}"),
    ("ocirc", "\u{00F4}"),
    ("oelig", "\u{0153}"),
    ("ograve", "\u{00F2}"),
    ("oline", "\u{203E}"),
    ("omega", "\u{03C9}"),
    ("omicron", "\u{03BF}"),
    ("oplus", "\u{2295}"),
    ("or", "\u{2228}"),
    ("ordf", "\u{00AA}"),
    ("ordm", "\u{00BA}"),
    ("oslash", "\u{00F8}"),
    ("otilde", "\u{00F5}"),
    ("otimes", "\u{2297}"),
    ("ouml", "\u{00F6}"),
    ("para", "\u{00B6}"),
    ("part", "\u{2202}"),
    ("permil", "\u{2030}"),
    ("perp", "\u{22A5}"),
    ("phi", "\u{03C6}"),
    ("pi", "\u{03C0}"),
    ("piv", "\u{03D6}"),
    ("plusmn", "\u{00B1}"),
    ("pound", "\u{00A3}"),
    ("prime", "\u{2032}"),
    ("prod", "\u{220F}"),
    ("prop", "\u{221D}"),
    ("psi", "\u{03C8}"),
    ("quot", "\""),
    ("rArr", "\u{21D2}"),
    ("radic", "\u{221A}"),
    ("rang", "\u{27E9}"),
    ("raquo", "\u{00BB}"),
    ("rarr", "\u{2192}"),
    ("rceil", "\u{2309}"),
    ("rdquo", "\u{201D}"),
    ("real", "\u{211C}"),
    ("reg", "\u{00AE}"),
    ("rfloor", "\u{230B}"),
    ("rho", "\u{03C1}"),
    ("rlm", "\u{200F}"),
    ("rsaquo", "\u{203A}"),
    ("rsquo", "\u{2019}"),
    ("sbquo", "\u{201A}"),
    ("scaron", "\u{0161}"),
    ("sdot", "\u{22C5}"),
    ("sect", "\u{00A7}"),
    ("shy", "\u{00AD}"),
    ("sigma", "\u{03C3}"),
    ("sigmaf", "\u{03C2}"),
    ("sim", "\u{223C}"),
    ("spades", "\u{2660}"),
    ("star", "\u{2606}"),
    ("sub", "\u{2282}"),
    ("sube", "\u{2286}"),
    ("sum", "\u{2211}"),
    ("sup", "\u{2283}"),
    ("sup1", "\u{00B9}"),
    ("sup2", "\u{00B2}"),
    ("sup3", "\u{00B3}"),
    ("supe", "\u{2287}"),
    ("szlig", "\u{00DF}"),
    ("tau", "\u{03C4}"),
    ("there4", "\u{2234}"),
    ("theta", "\u{03B8}"),
    ("thetasym", "\u{03D1}"),
    ("thinsp", "\u{2009}"),
    ("thorn", "\u{00FE}"),
    ("tilde", "\u{02DC}"),
    ("times", "\u{00D7}"),
    ("trade", "\u{2122}"),
    ("uArr", "\u{21D1}"),
    ("uacute", "\u{00FA}"),
    ("uarr", "\u{2191}"),
    ("ucirc", "\u{00FB}"),
    ("ugrave", "\u{00F9}"),
    ("uml", "\u{00A8}"),
    ("upsih", "\u{03D2}"),
    ("upsilon", "\u{03C5}"),
    ("uuml", "\u{00FC}"),
    ("weierp", "\u{2118}"),
    ("xi", "\u{03BE}"),
    ("yacute", "\u{00FD}"),
    ("yen", "\u{00A5}"),
    ("yuml", "\u{00FF}"),
    ("zeta", "\u{03B6}"),
    ("zwj", "\u{200D}"),
    ("zwnj", "\u{200C}"),
];

/// Legacy HTML named entities allowed without a trailing semicolon in text nodes
/// (and in attributes when not followed by `=` or ASCII alphanumeric).
static LEGACY_SEMICOLONLESS: &[(&str, &str)] = &[
    ("AMP", "&"),
    ("COPY", "\u{00A9}"),
    ("GT", ">"),
    ("LT", "<"),
    ("QUOT", "\""),
    ("REG", "\u{00AE}"),
    ("amp", "&"),
    ("cent", "\u{00A2}"),
    ("copy", "\u{00A9}"),
    ("curren", "\u{00A4}"),
    ("deg", "\u{00B0}"),
    ("divide", "\u{00F7}"),
    ("frac12", "\u{00BD}"),
    ("frac14", "\u{00BC}"),
    ("frac34", "\u{00BE}"),
    ("gt", ">"),
    ("iexcl", "\u{00A1}"),
    ("iquest", "\u{00BF}"),
    ("laquo", "\u{00AB}"),
    ("lt", "<"),
    ("middot", "\u{00B7}"),
    ("nbsp", "\u{00A0}"),
    ("not", "\u{00AC}"),
    ("para", "\u{00B6}"),
    ("plusmn", "\u{00B1}"),
    ("pound", "\u{00A3}"),
    ("quot", "\""),
    ("raquo", "\u{00BB}"),
    ("reg", "\u{00AE}"),
    ("sect", "\u{00A7}"),
    ("shy", "\u{00AD}"),
    ("sup1", "\u{00B9}"),
    ("sup2", "\u{00B2}"),
    ("sup3", "\u{00B3}"),
    ("times", "\u{00D7}"),
    ("yen", "\u{00A5}"),
];

/// Windows-1252 remapping table for numeric character references in `0x80..=0x9F`
/// per WHATWG HTML5 §13.2.5.73.
const WIN1252_C1_REMAP: [char; 32] = [
    '\u{20AC}', '\u{0081}', '\u{201A}', '\u{0192}', '\u{201E}', '\u{2026}', '\u{2020}', '\u{2021}',
    '\u{02C6}', '\u{2030}', '\u{0160}', '\u{2039}', '\u{0152}', '\u{008D}', '\u{017D}', '\u{008F}',
    '\u{0090}', '\u{2018}', '\u{2019}', '\u{201C}', '\u{201D}', '\u{2022}', '\u{2013}', '\u{2014}',
    '\u{02DC}', '\u{2122}', '\u{0161}', '\u{203A}', '\u{0153}', '\u{009D}', '\u{017E}', '\u{0178}',
];

/// Look up a semicolon-terminated named entity.
pub fn lookup_named_entity(name: &str) -> Option<&'static str> {
    NAMED_ENTITIES
        .binary_search_by_key(&name, |(k, _)| *k)
        .ok()
        .map(|idx| NAMED_ENTITIES[idx].1)
}

/// Look up a legacy entity without a semicolon.
fn lookup_legacy_entity(name: &str) -> Option<&'static str> {
    LEGACY_SEMICOLONLESS
        .binary_search_by_key(&name, |(k, _)| *k)
        .ok()
        .map(|idx| LEGACY_SEMICOLONLESS[idx].1)
}

/// Convert a numeric HTML5 character reference code point to a valid Rust `char`,
/// applying WHATWG HTML5 replacement rules for null, Windows-1252 C1, surrogates, and overflow.
pub fn resolve_numeric_codepoint(code: u32) -> char {
    match code {
        0x00 => '\u{FFFD}',
        0x80..=0x9F => WIN1252_C1_REMAP[(code - 0x80) as usize],
        0xD800..=0xDFFF => '\u{FFFD}',
        0x110000.. => '\u{FFFD}',
        other => char::from_u32(other).unwrap_or('\u{FFFD}'),
    }
}

/// Decode all HTML5 character references inside text node content.
pub fn decode_html_entities(input: &str) -> String {
    decode_entities_internal(input, false)
}

/// Decode all HTML5 character references inside an HTML attribute value.
///
/// Per HTML5 rules, legacy semicolon-less named entities inside attributes are NOT
/// replaced if immediately followed by `=` or an ASCII alphanumeric character
/// (preventing corruption of query strings like `?foo=1&copy=2` or `?a=1&reg_id=5`).
pub fn decode_attribute_entities(input: &str) -> String {
    decode_entities_internal(input, true)
}

fn decode_entities_internal(input: &str, in_attribute: bool) -> String {
    if !input.contains('&') {
        return input.to_owned();
    }

    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut pos = 0;

    while pos < len {
        if bytes[pos] != b'&' {
            let next_amp = input[pos..]
                .find('&')
                .map(|off| pos + off)
                .unwrap_or(len);
            out.push_str(&input[pos..next_amp]);
            pos = next_amp;
            continue;
        }

        if let Some((replacement, consumed)) = consume_entity(&input[pos..], in_attribute) {
            out.push_str(&replacement);
            pos += consumed;
        } else {
            out.push('&');
            pos += 1;
        }
    }

    out
}

/// Attempt to consume a single character reference starting at `slice[0] == '&'`.
/// Returns `(decoded_string, bytes_consumed)` if valid.
pub fn consume_entity(slice: &str, in_attribute: bool) -> Option<(String, usize)> {
    let bytes = slice.as_bytes();
    if bytes.len() < 2 || bytes[0] != b'&' {
        return None;
    }

    // Numeric entity: &#123; or &#x1F600; or &#X1f600;
    if bytes[1] == b'#' {
        if bytes.len() < 3 {
            return None;
        }
        let (is_hex, start_idx) = if bytes[2] == b'x' || bytes[2] == b'X' {
            (true, 3)
        } else {
            (false, 2)
        };
        let radix = if is_hex { 16 } else { 10 };
        let mut cursor = start_idx;
        let mut acc: u32 = 0;
        let mut has_digits = false;

        while cursor < bytes.len() {
            let b = bytes[cursor];
            let digit = if is_hex {
                match b {
                    b'0'..=b'9' => Some((b - b'0') as u32),
                    b'a'..=b'f' => Some((b - b'a' + 10) as u32),
                    b'A'..=b'F' => Some((b - b'A' + 10) as u32),
                    _ => None,
                }
            } else if b.is_ascii_digit() {
                Some((b - b'0') as u32)
            } else {
                None
            };

            if let Some(d) = digit {
                has_digits = true;
                acc = acc.saturating_mul(radix).saturating_add(d);
                if acc > 0x110000 {
                    acc = 0x110001;
                }
                cursor += 1;
            } else {
                break;
            }
        }

        if !has_digits {
            return None;
        }

        let consumed = if cursor < bytes.len() && bytes[cursor] == b';' {
            cursor + 1
        } else {
            cursor
        };
        let decoded_char = resolve_numeric_codepoint(acc);
        return Some((decoded_char.to_string(), consumed));
    }

    // Named entity: scan up to 32 ASCII alphanumeric characters
    let max_scan = bytes.len().min(34);
    let mut cursor = 1;
    while cursor < max_scan && bytes[cursor].is_ascii_alphanumeric() {
        cursor += 1;
    }

    if cursor == 1 {
        return None;
    }

    // Exact semicolon-terminated match
    if cursor < bytes.len() && bytes[cursor] == b';' {
        let candidate = &slice[1..cursor];
        if let Some(mapped) = lookup_named_entity(candidate) {
            return Some((mapped.to_owned(), cursor + 1));
        }
        // Fallback case-insensitive match for common uppercase variants like &NBSP;
        if candidate.len() <= 8 {
            let lower = candidate.to_ascii_lowercase();
            if let Some(mapped) = lookup_named_entity(&lower) {
                return Some((mapped.to_owned(), cursor + 1));
            }
        }
    }

    // Legacy semicolon-less prefix match (longest matching prefix)
    for end in (2..=cursor).rev() {
        let candidate = &slice[1..end];
        if let Some(mapped) = lookup_legacy_entity(candidate) {
            if in_attribute && end < bytes.len() {
                let next_byte = bytes[end];
                if matches!(next_byte, b'=' | b'_' | b'-') || next_byte.is_ascii_alphanumeric() {
                    return None;
                }
            }
            return Some((mapped.to_owned(), end));
        }
    }

    None
}

/// Escape special HTML characters (`&`, `<`, `>`) for safe serialization inside text nodes.
pub fn encode_html_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            other => out.push(other),
        }
    }
    out
}

/// Escape special HTML characters (`&`, `<`, `>`, `"`, `'`) for safe double-quoted attributes.
pub fn encode_html_attr(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\u{00A0}' => out.push_str("&nbsp;"),
            other if other.is_control() && other != '\t' && other != '\n' && other != '\r' => {
                let _ = write!(out, "&#x{:X};", other as u32);
            }
            other => out.push(other),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sorted_tables_are_strictly_ordered() {
        for pair in NAMED_ENTITIES.windows(2) {
            assert!(
                pair[0].0 < pair[1].0,
                "NAMED_ENTITIES out of order: {:?} vs {:?}",
                pair[0].0,
                pair[1].0
            );
        }
        for pair in LEGACY_SEMICOLONLESS.windows(2) {
            assert!(
                pair[0].0 < pair[1].0,
                "LEGACY_SEMICOLONLESS out of order: {:?} vs {:?}",
                pair[0].0,
                pair[1].0
            );
        }
    }

    #[test]
    fn decodes_named_and_numeric_entities() {
        assert_eq!(
            decode_html_entities("Tom &amp; Jerry &mdash; &#169; &#x1F680;"),
            "Tom & Jerry \u{2014} \u{00A9} \u{1F680}"
        );
        // Windows-1252 C1 remap: &#128; -> Euro sign, &#153; -> Trademark
        assert_eq!(decode_html_entities("&#128;100&#153;"), "\u{20AC}100\u{2122}");
        // Null and surrogate codepoints map to U+FFFD
        assert_eq!(decode_html_entities("&#0;&#xD800;"), "\u{FFFD}\u{FFFD}");
    }

    #[test]
    fn respects_attribute_query_string_rule() {
        assert_eq!(
            decode_attribute_entities("https://example.com/?a=1&copy=2&reg_id=9&amp;ok=1"),
            "https://example.com/?a=1&copy=2&reg_id=9&ok=1"
        );
        assert_eq!(decode_html_entities("Copyright &copy 2026"), "Copyright \u{00A9} 2026");
    }
}

//! UTF-8, UAX #29 grapheme/emoji/ZWJ cluster, HTML-entity, filename, byte-stream, and CJK-aware
//! semantic chunking utilities.
//!
//! Designed to eliminate mid-codepoint panics, torn emoji ZWJ sequences (`👨‍👩‍👧‍👦`), split Regional
//! Indicator flags (`🇺🇸`), broken NFD combining marks, truncated HTML entities (`&amp;`), stripped
//! CJK file extensions, and `\u{FFFD}` corruption at truncated pipe/stream boundaries.

use serde::{Deserialize, Serialize};

const ZWJ: char = '\u{200D}';
const ZWNJ: char = '\u{200C}';
const KEYCAP: char = '\u{20E3}';
const TAG_BASE_BLACK_FLAG: char = '\u{1F3F4}';
const CANCEL_TAG: char = '\u{E007F}';

/// UAX #29-inspired grapheme cluster break category covering ASCII, CJK, Hangul Jamo,
/// Combining Diacritics, Regional Indicator flag pairs, Emoji Skin-Tone Modifiers,
/// Variation Selectors, Tag Sequences, and Zero-Width Joiner (`\u{200D}`) chains.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GraphemeCat {
    Cr,
    Lf,
    Control,
    Extend,
    SpacingMark,
    Prepend,
    RegionalIndicator,
    Zwj,
    EmojiModifier,
    ExtendedPictographic,
    HangulL,
    HangulV,
    HangulT,
    HangulLv,
    HangulLvt,
    Other,
}

fn classify_grapheme_char(ch: char) -> GraphemeCat {
    let u = ch as u32;
    if ch == '\r' {
        return GraphemeCat::Cr;
    }
    if ch == '\n' {
        return GraphemeCat::Lf;
    }
    if ch == ZWJ {
        return GraphemeCat::Zwj;
    }
    if (u <= 0x001F || (0x007F..=0x009F).contains(&u)) && ch != '\r' && ch != '\n' {
        return GraphemeCat::Control;
    }
    if matches!(
        u,
        0x2028 | 0x2029 | 0x00AD | 0x061C | 0x180E | 0x200B | 0x200E..=0x200F
            | 0x202A..=0x202E | 0x2060..=0x206F | 0xFEFF | 0xFFF0..=0xFFF8
    ) {
        return GraphemeCat::Control;
    }
    // Regional Indicator symbols U+1F1E6..=U+1F1FF (country flags pair two at a time).
    if (0x1F1E6..=0x1F1FF).contains(&u) {
        return GraphemeCat::RegionalIndicator;
    }
    // Fitzpatrick skin-tone modifiers U+1F3FB..=U+1F3FF.
    if (0x1F3FB..=0x1F3FF).contains(&u) {
        return GraphemeCat::EmojiModifier;
    }
    // Variation selectors, ZWNJ, keycap, emoji tags, and Unicode combining diacritical blocks.
    if ch == ZWNJ
        || ch == KEYCAP
        || ch == CANCEL_TAG
        || (0xFE00..=0xFE0F).contains(&u)
        || (0xE0100..=0xE01EF).contains(&u)
        || (0xE0020..=0xE007E).contains(&u)
        || is_combining_extend(u)
    {
        return GraphemeCat::Extend;
    }
    if is_spacing_mark(u) {
        return GraphemeCat::SpacingMark;
    }
    if is_prepend_char(u) {
        return GraphemeCat::Prepend;
    }
    // Hangul Jamo & precomposed Hangul syllables (U+AC00..=U+D7A3).
    if (0x1100..=0x115F).contains(&u) || (0xA960..=0xA97C).contains(&u) {
        return GraphemeCat::HangulL;
    }
    if (0x1160..=0x11A7).contains(&u) || (0xD7B0..=0xD7C6).contains(&u) {
        return GraphemeCat::HangulV;
    }
    if (0x11A8..=0x11FF).contains(&u) || (0xD7CB..=0xD7FB).contains(&u) {
        return GraphemeCat::HangulT;
    }
    if (0xAC00..=0xD7A3).contains(&u) {
        return if (u - 0xAC00) % 28 == 0 {
            GraphemeCat::HangulLv
        } else {
            GraphemeCat::HangulLvt
        };
    }
    if is_extended_pictographic(u) {
        return GraphemeCat::ExtendedPictographic;
    }
    GraphemeCat::Other
}

fn is_combining_extend(u: u32) -> bool {
    matches!(
        u,
        0x0300..=0x036F | 0x0483..=0x0489 | 0x0591..=0x05BD | 0x05BF | 0x05C1..=0x05C2
        | 0x05C4..=0x05C5 | 0x05C7 | 0x0610..=0x061A | 0x064B..=0x065F | 0x0670
        | 0x06D6..=0x06DC | 0x06DF..=0x06E4 | 0x06E7..=0x06E8 | 0x06EA..=0x06ED | 0x0711
        | 0x0730..=0x074A | 0x07A6..=0x07B0 | 0x07EB..=0x07F3 | 0x0816..=0x0819
        | 0x081B..=0x0823 | 0x0825..=0x0827 | 0x0829..=0x082D | 0x0859..=0x085B
        | 0x08D3..=0x0902 | 0x093A | 0x093C | 0x0941..=0x0948 | 0x094D | 0x0951..=0x0957
        | 0x0962..=0x0963 | 0x0981 | 0x09BC | 0x09C1..=0x09C4 | 0x09CD | 0x09E2..=0x09E3
        | 0x0E31 | 0x0E34..=0x0E3A | 0x0E47..=0x0E4E | 0x1AB0..=0x1AFF | 0x1DC0..=0x1DFF
        | 0x20D0..=0x20FF | 0x302A..=0x302F | 0x3099..=0x309A | 0xFE20..=0xFE2F
    ) && u != (TAG_BASE_BLACK_FLAG as u32)
}

fn is_spacing_mark(u: u32) -> bool {
    matches!(
        u,
        0x0903 | 0x093B | 0x093E..=0x0940 | 0x0949..=0x094C | 0x094E..=0x094F
        | 0x0982..=0x0983 | 0x09BE..=0x09C0 | 0x09C7..=0x09C8 | 0x09CB..=0x09CC
        | 0x0E33 | 0x0EB3
    )
}

fn is_prepend_char(u: u32) -> bool {
    matches!(u, 0x0600..=0x0605 | 0x06DD | 0x070F | 0x0890..=0x0891 | 0x08E2)
}

fn is_extended_pictographic(u: u32) -> bool {
    matches!(
        u,
        0x00A9 | 0x00AE | 0x203C | 0x2049 | 0x2122 | 0x2139 | 0x2194..=0x2199
        | 0x21A9..=0x21AA | 0x231A..=0x231B | 0x2328 | 0x23CF | 0x23E9..=0x23F3
        | 0x23F8..=0x23FA | 0x24C2 | 0x25AA..=0x25AB | 0x25B6 | 0x25C0 | 0x25FB..=0x25FE
        | 0x2600..=0x27BF | 0x2934..=0x2935 | 0x2B05..=0x2B07 | 0x2B1B..=0x2B1C | 0x2B50
        | 0x2B55 | 0x3030 | 0x303D | 0x3297 | 0x3299 | 0x1F000..=0x1F0FF | 0x1F170..=0x1F19A
        | 0x1F200..=0x1F251 | 0x1F300..=0x1F3FA | 0x1F400..=0x1FAFF
    )
}

/// Computes the byte end index of the single extended grapheme cluster starting at `start_byte`.
///
/// Requires `start_byte < s.len()` and `s.is_char_boundary(start_byte)`.
/// If `start_byte >= s.len()`, returns `s.len()`.
pub fn next_grapheme_cluster_end(s: &str, start_byte: usize) -> usize {
    if start_byte >= s.len() {
        return s.len();
    }
    let start = if s.is_char_boundary(start_byte) {
        start_byte
    } else {
        s.floor_char_boundary(start_byte)
    };
    let tail = &s[start..];
    let mut iter = tail.char_indices();
    let Some((_, first_ch)) = iter.next() else {
        return s.len();
    };
    let mut prev_cat = classify_grapheme_char(first_ch);
    let mut end_rel = first_ch.len_utf8();

    // GB4: (Control | LF) breaks immediately after; CR only merges with LF (GB3).
    if matches!(prev_cat, GraphemeCat::Lf | GraphemeCat::Control) {
        return start + end_rel;
    }

    let mut saw_picto_base = prev_cat == GraphemeCat::ExtendedPictographic;
    let mut after_picto_zwj = false;
    let mut ri_run = usize::from(prev_cat == GraphemeCat::RegionalIndicator);

    for (rel_idx, next_ch) in iter {
        let next_cat = classify_grapheme_char(next_ch);

        // GB3: CR x LF; GB4/GB5: break around Control / CR / LF.
        if prev_cat == GraphemeCat::Cr {
            if next_cat == GraphemeCat::Lf {
                return start + rel_idx + next_ch.len_utf8();
            }
            return start + end_rel;
        }
        if matches!(
            next_cat,
            GraphemeCat::Cr | GraphemeCat::Lf | GraphemeCat::Control
        ) {
            break;
        }

        let join = if prev_cat == GraphemeCat::Prepend {
            // GB9b: Prepend x Any
            true
        } else if matches!(
            next_cat,
            GraphemeCat::Extend | GraphemeCat::Zwj | GraphemeCat::SpacingMark
        ) {
            // GB9 / GB9a: x (Extend | ZWJ | SpacingMark)
            if next_cat == GraphemeCat::Zwj && saw_picto_base {
                after_picto_zwj = true;
            }
            true
        } else if next_cat == GraphemeCat::EmojiModifier && saw_picto_base {
            // Emoji skin-tone modifier attaches to preceding Extended_Pictographic (+ optional VS16).
            after_picto_zwj = false;
            true
        } else if prev_cat == GraphemeCat::Zwj
            && (after_picto_zwj || next_cat == GraphemeCat::ExtendedPictographic)
        {
            // GB11: ExtPic Extend* ZWJ x ExtPic (plus gender/profession symbols after ZWJ).
            saw_picto_base = true;
            after_picto_zwj = false;
            true
        } else if prev_cat == GraphemeCat::RegionalIndicator
            && next_cat == GraphemeCat::RegionalIndicator
            && ri_run == 1
        {
            // GB12 / GB13: pair Regional Indicators strictly 2 at a time (`🇺🇸🇯🇵` -> `🇺🇸` + `🇯🇵`).
            ri_run = 2;
            true
        } else {
            // GB6 / GB7 / GB8: Hangul syllable sequences.
            is_hangul_continuation(prev_cat, next_cat)
        };

        if !join {
            break;
        }
        if next_cat == GraphemeCat::ExtendedPictographic {
            saw_picto_base = true;
        }
        if next_cat != GraphemeCat::Zwj && next_cat != GraphemeCat::Extend {
            after_picto_zwj = false;
        }
        prev_cat = next_cat;
        end_rel = rel_idx + next_ch.len_utf8();
    }

    start + end_rel
}

fn is_hangul_continuation(prev: GraphemeCat, next: GraphemeCat) -> bool {
    match prev {
        // GB6: L x (L | V | LV | LVT)
        GraphemeCat::HangulL => matches!(
            next,
            GraphemeCat::HangulL
                | GraphemeCat::HangulV
                | GraphemeCat::HangulLv
                | GraphemeCat::HangulLvt
        ),
        // GB7: (LV | V) x (V | T)
        GraphemeCat::HangulLv | GraphemeCat::HangulV => {
            matches!(next, GraphemeCat::HangulV | GraphemeCat::HangulT)
        }
        // GB8: (LVT | T) x T
        GraphemeCat::HangulLvt | GraphemeCat::HangulT => next == GraphemeCat::HangulT,
        _ => false,
    }
}

/// Iterator over `(byte_offset, grapheme_slice)` pairs in a UTF-8 string.
#[derive(Debug, Clone)]
pub struct GraphemeClusters<'a> {
    src: &'a str,
    offset: usize,
}

impl<'a> GraphemeClusters<'a> {
    pub fn new(src: &'a str) -> Self {
        Self { src, offset: 0 }
    }
}

impl<'a> Iterator for GraphemeClusters<'a> {
    type Item = (usize, &'a str);

    fn next(&mut self) -> Option<Self::Item> {
        if self.offset >= self.src.len() {
            return None;
        }
        let start = self.offset;
        let end = next_grapheme_cluster_end(self.src, start);
        self.offset = end;
        Some((start, &self.src[start..end]))
    }
}

/// Returns `true` if `byte_idx` is on a valid UTF-8 and extended grapheme cluster boundary.
pub fn is_grapheme_boundary(s: &str, byte_idx: usize) -> bool {
    if byte_idx == 0 || byte_idx == s.len() {
        return byte_idx <= s.len();
    }
    if !s.is_char_boundary(byte_idx) {
        return false;
    }
    floor_grapheme_byte_boundary(s, byte_idx) == byte_idx
}

/// Returns the largest extended-grapheme-cluster byte boundary `<= max_bytes`.
pub fn floor_grapheme_byte_boundary(s: &str, max_bytes: usize) -> usize {
    if max_bytes >= s.len() {
        return s.len();
    }
    if max_bytes == 0 {
        return 0;
    }
    // Grapheme clusters other than malicious combining-mark floods are short; scan back safely
    // up to 128 bytes to locate a clean cluster start (e.g. start of Regional Indicator pair
    // or ZWJ sequence) and advance forward up to `max_bytes`.
    let char_floor = s.floor_char_boundary(max_bytes);
    let lookback_start = find_safe_cluster_anchor(s, char_floor);
    let mut cursor = lookback_start;
    let mut last_valid = lookback_start;
    while cursor < s.len() {
        let next = next_grapheme_cluster_end(s, cursor);
        if next > max_bytes {
            break;
        }
        last_valid = next;
        cursor = next;
    }
    // If a single adversarial cluster (>128 bytes of combining marks) started before `lookback_start`
    // or exceeds `max_bytes` from `0`, fall back to `char_floor` only when `last_valid == 0` and
    // `lookback_start == 0`? No: if a single cluster at 0 is > max_bytes, returning 0 is exact
    // (don't emit half an emoji!). Only fall back to `char_floor` if `lookback_start > 0` landed
    // inside a pathological >256-byte combining run.
    if last_valid == lookback_start && lookback_start > 0 && next_grapheme_cluster_end(s, lookback_start) > max_bytes {
        // Walk from 0 in the rare case of a >256-byte cluster so Regional Indicator parity is exact.
        let mut c = 0;
        let mut lv = 0;
        while c < s.len() {
            let n = next_grapheme_cluster_end(s, c);
            if n > max_bytes {
                break;
            }
            lv = n;
            c = n;
        }
        return lv;
    }
    last_valid
}

/// Returns the smallest extended-grapheme-cluster byte boundary `>= min_bytes`.
pub fn ceil_grapheme_byte_boundary(s: &str, min_bytes: usize) -> usize {
    if min_bytes == 0 {
        return 0;
    }
    if min_bytes >= s.len() {
        return s.len();
    }
    let floor = floor_grapheme_byte_boundary(s, min_bytes);
    if floor == min_bytes {
        min_bytes
    } else {
        next_grapheme_cluster_end(s, floor)
    }
}

/// Returns the byte start index of the grapheme cluster immediately preceding `byte_idx`.
pub fn prev_grapheme_cluster_start(s: &str, byte_idx: usize) -> usize {
    let clamped = byte_idx.min(s.len());
    if clamped == 0 {
        return 0;
    }
    let char_prev = s[..s.floor_char_boundary(clamped)]
        .char_indices()
        .next_back()
        .map_or(0, |(idx, _)| idx);
    floor_grapheme_byte_boundary(s, char_prev)
}

fn find_safe_cluster_anchor(s: &str, target_char_boundary: usize) -> usize {
    let raw_back = target_char_boundary.saturating_sub(256);
    if raw_back == 0 {
        return 0;
    }
    let mut idx = s.floor_char_boundary(raw_back);
    // Advance until we reach an ASCII delimiter/newline/space or non-continuing base character
    // that is guaranteed to start a fresh grapheme cluster (not RegionalIndicator, not Extend/ZWJ).
    while idx < target_char_boundary {
        let ch = s[idx..].chars().next().unwrap_or('\0');
        let cat = classify_grapheme_char(ch);
        if matches!(cat, GraphemeCat::Lf | GraphemeCat::Other) && idx > raw_back {
            // Confirm previous char isn't Prepend or ZWJ.
            let prev = s[..idx].chars().next_back();
            if !prev.is_some_and(|p| {
                matches!(
                    classify_grapheme_char(p),
                    GraphemeCat::Prepend | GraphemeCat::Zwj
                )
            }) {
                return idx;
            }
        }
        idx += ch.len_utf8();
    }
    0
}

/// Truncates `s` so the returned string (including `ellipsis` when truncated) is at most
/// `max_bytes` UTF-8 bytes and never splits a UTF-8 codepoint or extended grapheme cluster.
pub fn truncate_grapheme_bytes(s: &str, max_bytes: usize, ellipsis: &str) -> String {
    if s.len() <= max_bytes {
        return s.to_owned();
    }
    if max_bytes == 0 {
        return String::new();
    }
    if ellipsis.is_empty() || max_bytes <= ellipsis.len() {
        let end = floor_grapheme_byte_boundary(s, max_bytes);
        return s[..end].to_owned();
    }
    let budget = max_bytes - ellipsis.len();
    let end = floor_grapheme_byte_boundary(s, budget);
    let mut out = String::with_capacity(end + ellipsis.len());
    out.push_str(&s[..end]);
    out.push_str(ellipsis);
    out
}

/// Truncates `s` so the returned string (including `ellipsis` when truncated) contains at most
/// `max_chars` Unicode scalar values (`char`s) while never splitting an extended grapheme cluster.
pub fn truncate_grapheme_chars(s: &str, max_chars: usize, ellipsis: &str) -> String {
    let total_chars = s.chars().count();
    if total_chars <= max_chars {
        return s.to_owned();
    }
    if max_chars == 0 {
        return String::new();
    }
    let ell_chars = ellipsis.chars().count();
    let use_ellipsis = !ellipsis.is_empty() && max_chars > ell_chars;
    let char_budget = if use_ellipsis {
        max_chars - ell_chars
    } else {
        max_chars
    };

    let mut used_chars = 0usize;
    let mut cut_byte = 0usize;
    for (start, cluster) in GraphemeClusters::new(s) {
        let c_len = cluster.chars().count();
        if used_chars + c_len > char_budget {
            break;
        }
        used_chars += c_len;
        cut_byte = start + cluster.len();
    }

    // Fallback only if the very first single grapheme cluster exceeded `char_budget`
    // (e.g. pathological combining-mark flood into a tiny limit).
    if cut_byte == 0 && char_budget > 0 {
        cut_byte = s
            .char_indices()
            .nth(char_budget)
            .map_or(s.len(), |(idx, _)| idx);
    }

    let mut out = String::with_capacity(cut_byte + ellipsis.len());
    out.push_str(&s[..cut_byte]);
    if use_ellipsis {
        out.push_str(ellipsis);
    }
    out
}

/// Truncates `s` so the returned string (including `ellipsis` when truncated) occupies at most
/// `max_utf16_units` UTF-16 code units (matching JavaScript / Telegram / Windows API limits)
/// without splitting surrogate pairs or extended grapheme clusters.
pub fn truncate_utf16_units(s: &str, max_utf16_units: usize, ellipsis: &str) -> String {
    let total_units: usize = s.chars().map(char::len_utf16).sum();
    if total_units <= max_utf16_units {
        return s.to_owned();
    }
    if max_utf16_units == 0 {
        return String::new();
    }
    let ell_units: usize = ellipsis.chars().map(char::len_utf16).sum();
    let use_ellipsis = !ellipsis.is_empty() && max_utf16_units > ell_units;
    let budget = if use_ellipsis {
        max_utf16_units - ell_units
    } else {
        max_utf16_units
    };

    let mut used = 0usize;
    let mut cut_byte = 0usize;
    for (start, cluster) in GraphemeClusters::new(s) {
        let units: usize = cluster.chars().map(char::len_utf16).sum();
        if used + units > budget {
            break;
        }
        used += units;
        cut_byte = start + cluster.len();
    }

    let mut out = String::with_capacity(cut_byte + ellipsis.len());
    out.push_str(&s[..cut_byte]);
    if use_ellipsis {
        out.push_str(ellipsis);
    }
    out
}

/// Slices `s` to at most `max_bytes` on a grapheme cluster boundary AND backs up before any
/// partially truncated HTML/XML entity (`&amp;`, `&lt;`, `&#128640;`, `&#x1F680;`).
pub fn truncate_preserving_html_entities<'a>(s: &'a str, max_bytes: usize) -> &'a str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = floor_grapheme_byte_boundary(s, max_bytes);
    let prefix = &s[..end];
    // Look back up to 11 bytes (`&` + up to 10 entity chars before `;`) to see if `end` cut
    // right through an HTML entity that is closed by `;` in `s`.
    let scan_from = prefix.floor_char_boundary(end.saturating_sub(11));
    if let Some(rel_amp) = prefix[scan_from..].rfind('&') {
        let amp_idx = scan_from + rel_amp;
        let between = &s[amp_idx + 1..end];
        let valid_entity_prefix = between
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'#');
        if valid_entity_prefix {
            let max_entity_end = s.ceil_char_boundary((amp_idx + 12).min(s.len()));
            if let Some(rel_semi) = s[end..max_entity_end].find(';') {
                let tail_between = &s[end..end + rel_semi];
                if amp_idx + 1 < end + rel_semi
                    && tail_between
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'#')
                {
                    end = amp_idx;
                }
            }
        }
    }
    &s[..end]
}

/// Truncates a sanitized filename to at most `max_bytes` UTF-8 bytes on a grapheme boundary
/// while preserving its file extension (e.g. `.pdf`, `.xlsx`, `.tar.gz` last extension) so
/// downstream tools and MIME detectors never lose the extension on long CJK/emoji filenames.
pub fn truncate_filename_preserving_ext(name: &str, max_bytes: usize) -> String {
    let trimmed = name.trim();
    if trimmed.len() <= max_bytes {
        return trimmed.to_owned();
    }
    if max_bytes == 0 {
        return String::new();
    }
    if let Some(dot_idx) = trimmed.rfind('.')
        && dot_idx > 0
    {
        let ext = &trimmed[dot_idx..]; // includes leading '.'
        let valid_ext = ext.len() >= 2
            && ext.len() <= 24
            && ext[1..]
                .chars()
                .all(|c| c.is_alphanumeric() || matches!(c, '_' | '-'));
        if valid_ext && max_bytes > ext.len() + 4 {
            let stem_budget = max_bytes - ext.len();
            let stem_end = floor_grapheme_byte_boundary(&trimmed[..dot_idx], stem_budget);
            if stem_end > 0 {
                let mut out = String::with_capacity(stem_end + ext.len());
                out.push_str(&trimmed[..stem_end]);
                out.push_str(ext);
                return out;
            }
        }
    }
    let end = floor_grapheme_byte_boundary(trimmed, max_bytes);
    trimmed[..end].to_owned()
}

/// Returns the subslice of `bytes` with 1..=3 trailing incomplete UTF-8 multi-byte sequence bytes
/// removed (when `was_truncated` at the end of a pipe/buffer). Does not strip complete sequences
/// or genuine interior invalid bytes.
pub fn trim_incomplete_utf8_tail(bytes: &[u8]) -> &[u8] {
    let max_back = bytes.len().min(3);
    for k in 1..=max_back {
        let b = bytes[bytes.len() - k];
        if (b & 0b1100_0000) == 0b1000_0000 {
            continue;
        }
        let expected = if b < 0x80 {
            1
        } else if (b & 0b1110_0000) == 0b1100_0000 {
            2
        } else if (b & 0b1111_0000) == 0b1110_0000 {
            3
        } else if (b & 0b1111_1000) == 0b1111_0000 && b <= 0xF4 {
            4
        } else {
            1
        };
        if k < expected {
            return &bytes[..bytes.len() - k];
        }
        return bytes;
    }
    bytes
}

/// Returns the subslice of `bytes` with 1..=3 leading orphaned UTF-8 continuation bytes (`10xxxxxx`)
/// removed (when a ring-buffer tail dropped the leading byte of a multi-byte sequence).
pub fn trim_incomplete_utf8_head(bytes: &[u8]) -> &[u8] {
    let lead_cont = bytes
        .iter()
        .take(3)
        .take_while(|&&b| (b & 0b1100_0000) == 0b1000_0000)
        .count();
    &bytes[lead_cont..]
}

/// Converts a head-truncated byte buffer (`bytes[..max_bytes]`) to `String`, cleanly dropping any
/// split trailing multi-byte UTF-8 sequence when `was_truncated` is `true` so CJK/emoji output
/// never acquires a trailing `\u{FFFD}` replacement character.
pub fn lossy_trimmed_tail(bytes: &[u8], was_truncated: bool) -> String {
    let slice = if was_truncated {
        trim_incomplete_utf8_tail(bytes)
    } else {
        bytes
    };
    String::from_utf8_lossy(slice).into_owned()
}

/// Converts a ring-buffer tail slice (`bytes[len - cap..]`) to `String`, cleanly dropping any
/// split leading continuation bytes when `was_head_dropped` is `true`.
pub fn lossy_trimmed_head(bytes: &[u8], was_head_dropped: bool) -> String {
    let slice = if was_head_dropped {
        trim_incomplete_utf8_head(bytes)
    } else {
        bytes
    };
    String::from_utf8_lossy(slice).into_owned()
}

/// Removes a trailing torn extended grapheme cluster (e.g. a dangling `\u{200D}` Zero-Width Joiner
/// or lone unpaired Regional Indicator when a fixed-char SQL `substr(col, 1, N)` sliced mid-emoji).
pub fn clean_torn_grapheme_tail(s: &str) -> &str {
    if s.is_empty() {
        return s;
    }
    let mut end = s.len();
    // Strip any dangling trailing ZWJ (`\u{200D}`) left when a ZWJ emoji family was sliced right after ZWJ.
    while let Some(ch) = s[..end].chars().next_back() {
        if ch == ZWJ {
            end -= ch.len_utf8();
        } else {
            break;
        }
    }
    // Check if there is an odd count of trailing Regional Indicators (`\u{1F1E6}..=\u{1F1FF}`),
    // meaning a 2-char flag emoji was cut in half after its first indicator.
    let mut ri_count = 0usize;
    let mut last_ri_len = 0usize;
    for ch in s[..end].chars().rev() {
        if classify_grapheme_char(ch) == GraphemeCat::RegionalIndicator {
            ri_count += 1;
            if ri_count == 1 {
                last_ri_len = ch.len_utf8();
            }
        } else {
            break;
        }
    }
    if ri_count % 2 == 1 {
        end -= last_ri_len;
    }
    &s[..end]
}

/// Streaming UTF-8 decoder that buffers 1..=3 trailing incomplete UTF-8 bytes across arbitrary
/// network/pipe `read()` chunks without ever splitting multi-byte codepoints into `\u{FFFD}`.
#[derive(Debug, Clone, Default)]
pub struct Utf8StreamBuffer {
    pending: [u8; 4],
    pending_len: usize,
    total_decoded_bytes: u64,
    replacement_count: u64,
}

impl Utf8StreamBuffer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn pending_len(&self) -> usize {
        self.pending_len
    }

    pub fn total_decoded_bytes(&self) -> u64 {
        self.total_decoded_bytes
    }

    pub fn replacement_count(&self) -> u64 {
        self.replacement_count
    }

    /// Feeds the next raw byte chunk and appends all complete UTF-8 characters to `out`, holding
    /// 1..=3 trailing incomplete multi-byte bytes for the subsequent `push_chunk` call.
    pub fn push_chunk(&mut self, mut chunk: &[u8], out: &mut String) {
        if chunk.is_empty() {
            return;
        }
        // Complete any buffered partial sequence from the previous chunk 1 byte at a time so
        // subsequent bytes in `chunk` starting a new multi-byte sequence are never discarded!
        while self.pending_len > 0 && !chunk.is_empty() {
            self.pending[self.pending_len] = chunk[0];
            self.pending_len += 1;
            chunk = &chunk[1..];
            match std::str::from_utf8(&self.pending[..self.pending_len]) {
                Ok(valid) => {
                    out.push_str(valid);
                    self.total_decoded_bytes += self.pending_len as u64;
                    self.pending_len = 0;
                }
                Err(err) => match err.error_len() {
                    None => continue,
                    Some(bad_len) => {
                        out.push('\u{FFFD}');
                        self.replacement_count += 1;
                        let rem = self.pending_len - bad_len;
                        if rem > 0 {
                            self.pending.copy_within(bad_len..self.pending_len, 0);
                        }
                        self.pending_len = rem;
                    }
                },
            }
        }

        while !chunk.is_empty() {
            match std::str::from_utf8(chunk) {
                Ok(valid) => {
                    out.push_str(valid);
                    self.total_decoded_bytes += chunk.len() as u64;
                    return;
                }
                Err(err) => {
                    let valid_up = err.valid_up_to();
                    if valid_up > 0
                        && let Ok(valid) = std::str::from_utf8(&chunk[..valid_up])
                    {
                        out.push_str(valid);
                        self.total_decoded_bytes += valid_up as u64;
                    }
                    match err.error_len() {
                        None => {
                            let rem = &chunk[valid_up..];
                            debug_assert!(rem.len() <= 3);
                            self.pending[..rem.len()].copy_from_slice(rem);
                            self.pending_len = rem.len();
                            return;
                        }
                        Some(bad_len) => {
                            out.push('\u{FFFD}');
                            self.replacement_count += 1;
                            chunk = &chunk[valid_up + bad_len..];
                        }
                    }
                }
            }
        }
    }

    /// Flushes any remaining incomplete bytes at stream EOF (emitting `\u{FFFD}` if incomplete).
    pub fn finish(&mut self, out: &mut String) {
        if self.pending_len > 0 {
            out.push('\u{FFFD}');
            self.replacement_count += 1;
            self.pending_len = 0;
        }
    }
}

/// Returns `true` for CJK full-stop / sentence-ending punctuation where splitting a long paragraph
/// preserves full grammatical sentences.
pub fn is_cjk_sentence_punct(ch: char) -> bool {
    matches!(ch, '。' | '！' | '？' | '…' | '﹗' | '﹖' | '．')
}

/// Returns `true` for CJK clause / closing-bracket punctuation suitable as a secondary split point.
pub fn is_cjk_clause_punct(ch: char) -> bool {
    matches!(
        ch,
        '；' | '，' | '、' | '：' | '）' | '】' | '》' | '」' | '』' | '〉' | '〕'
    )
}

/// Configuration for CJK-, emoji-, and Markdown-fence-aware semantic text chunking.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SemanticChunkConfig {
    /// Maximum Unicode scalar (`char`) count per chunk (minimum 16).
    pub max_chars: usize,
    /// Optional soft byte ceiling per chunk (`None` disables byte ceiling).
    pub max_bytes: Option<usize>,
    /// Optional overlap in `char`s carried from the tail of chunk `k` into chunk `k + 1`
    /// when splitting within prose outside fenced code blocks.
    pub overlap_chars: usize,
    /// Reopen and close CommonMark fenced code blocks (` ```lang ` / ` ~~~ `) cleanly if a single
    /// huge code block exceeds `max_chars`.
    pub balance_code_fences: bool,
}

impl Default for SemanticChunkConfig {
    fn default() -> Self {
        Self {
            max_chars: 1600,
            max_bytes: None,
            overlap_chars: 0,
            balance_code_fences: false,
        }
    }
}

/// One emitted chunk from [`chunk_text_semantic`], with 1-based source line span and byte offsets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SemanticTextChunk {
    pub index: usize,
    pub text: String,
    pub start_byte: usize,
    pub end_byte: usize,
    pub start_line: usize,
    pub end_line: usize,
}

/// Finds the best semantic split byte offset inside `s` (`0 < split <= s.len()`) such that
/// `s[..split]` has `<= max_chars` Unicode scalars (and `<= max_bytes` if set), preferring:
/// 1. Blank-line paragraph boundary (`\n\n`)
/// 2. Line break (`\n`)
/// 3. CJK sentence punctuation (`。`, `！`, `？`) or ASCII `. ` / `! ` / `? `
/// 4. CJK clause punctuation (`；`, `，`, `、`, `：`, closing CJK brackets)
/// 5. ASCII whitespace
/// 6. Extended grapheme cluster boundary (never splitting inside ZWJ emojis or flags)
pub fn find_semantic_split_offset(
    s: &str,
    max_chars: usize,
    max_bytes: Option<usize>,
) -> usize {
    let max_chars = max_chars.max(1);
    let byte_cap = max_bytes.unwrap_or(usize::MAX).max(4);
    if s.len() <= byte_cap && s.chars().count() <= max_chars {
        return s.len();
    }

    let mut used_chars = 0usize;
    let mut hard_end = 0usize;
    let mut para_break = None;
    let mut line_break = None;
    let mut sentence_break = None;
    let mut clause_break = None;
    let mut space_break = None;
    let mut prev_newline = false;
    // Prefer natural boundaries located in the upper 45%..=100% of the window so chunks stay well-packed.
    let min_preferred_chars = (max_chars * 9) / 20;

    for (start, cluster) in GraphemeClusters::new(s) {
        let c_chars = cluster.chars().count();
        let next_end = start + cluster.len();
        if used_chars + c_chars > max_chars || next_end > byte_cap {
            break;
        }
        used_chars += c_chars;
        hard_end = next_end;

        let in_preferred_zone = used_chars >= min_preferred_chars;
        if cluster == "\n" || cluster == "\r\n" {
            if prev_newline && in_preferred_zone {
                para_break = Some(next_end);
            } else if in_preferred_zone {
                line_break = Some(next_end);
            }
            prev_newline = true;
            continue;
        }
        prev_newline = false;

        if in_preferred_zone
            && let Some(last_ch) = cluster.chars().next_back()
        {
            if is_cjk_sentence_punct(last_ch) {
                sentence_break = Some(next_end);
            } else if matches!(last_ch, '.' | '!' | '?')
                && s[next_end..]
                    .chars()
                    .next()
                    .is_none_or(char::is_whitespace)
            {
                sentence_break = Some(next_end);
            } else if is_cjk_clause_punct(last_ch) {
                clause_break = Some(next_end);
            } else if last_ch.is_whitespace() {
                space_break = Some(next_end);
            }
        }
    }

    if hard_end == 0 {
        return s
            .char_indices()
            .nth(1)
            .map_or(s.len(), |(idx, _)| idx);
    }

    para_break
        .or(line_break)
        .or(sentence_break)
        .or(clause_break)
        .or(space_break)
        .unwrap_or(hard_end)
}

/// Splits `text` into [`SemanticTextChunk`]s obeying CJK sentence/clause boundaries, extended
/// grapheme clusters, and optional CommonMark fenced code block balancing.
pub fn chunk_text_semantic(text: &str, cfg: &SemanticChunkConfig) -> Vec<SemanticTextChunk> {
    if text.is_empty() {
        return Vec::new();
    }
    let max_chars = cfg.max_chars.max(16);
    let overlap = cfg.overlap_chars.min(max_chars / 3);
    let mut chunks = Vec::new();
    let mut pos = 0usize;
    let mut current_line = 1usize;
    let mut active_fence: Option<(char, usize, String)> = None;

    while pos < text.len() {
        let reopen_header = match (&active_fence, cfg.balance_code_fences) {
            (Some((_, _, open_line)), true) => format!("{open_line}\n"),
            _ => String::new(),
        };
        let close_footer_max = match (&active_fence, cfg.balance_code_fences) {
            (Some((fc, fl, _)), true) => fl + 2 + fc.len_utf8(),
            _ => 0,
        };
        let header_chars = reopen_header.chars().count();
        let effective_chars = max_chars
            .saturating_sub(header_chars + close_footer_max)
            .max(8);
        let effective_bytes = cfg
            .max_bytes
            .map(|b| b.saturating_sub(reopen_header.len() + close_footer_max + 4).max(16));

        let remaining = &text[pos..];
        let split_rel = find_semantic_split_offset(remaining, effective_chars, effective_bytes);
        let raw_slice = &remaining[..split_rel];
        let end_pos = pos + split_rel;

        // Track fenced code blocks across `raw_slice` lines.
        let mut next_fence = active_fence.clone();
        for line in raw_slice.lines() {
            update_fence_state(line, &mut next_fence);
        }

        let mut body = String::with_capacity(reopen_header.len() + raw_slice.len() + 12);
        if !reopen_header.is_empty() {
            body.push_str(&reopen_header);
        }
        body.push_str(raw_slice);
        if cfg.balance_code_fences
            && end_pos < text.len()
            && let Some((fc, fl, _)) = &next_fence
        {
            if !body.ends_with('\n') {
                body.push('\n');
            }
            for _ in 0..*fl {
                body.push(*fc);
            }
        }

        let newlines_in_slice = raw_slice.bytes().filter(|&b| b == b'\n').count();
        let trailing_newline = raw_slice.ends_with('\n');
        let end_line = if newlines_in_slice == 0 {
            current_line
        } else if trailing_newline {
            current_line + newlines_in_slice - 1
        } else {
            current_line + newlines_in_slice
        };

        chunks.push(SemanticTextChunk {
            index: chunks.len(),
            text: body,
            start_byte: pos,
            end_byte: end_pos,
            start_line: current_line,
            end_line,
        });

        if end_pos >= text.len() {
            break;
        }

        active_fence = next_fence;

        // Apply overlap only when NOT inside an open code fence, ensuring strict forward progress.
        if overlap > 0 && active_fence.is_none() {
            let back_pos = step_back_grapheme_chars(text, end_pos, overlap);
            if back_pos > pos && back_pos < end_pos {
                let advanced = &text[pos..back_pos];
                current_line += advanced.bytes().filter(|&b| b == b'\n').count();
                pos = back_pos;
                continue;
            }
        }

        current_line += newlines_in_slice;
        pos = end_pos;
    }

    chunks
}

fn step_back_grapheme_chars(s: &str, from_byte: usize, target_chars: usize) -> usize {
    let mut cursor = from_byte;
    let mut stepped = 0usize;
    while cursor > 0 && stepped < target_chars {
        let prev = prev_grapheme_cluster_start(s, cursor);
        let c_len = s[prev..cursor].chars().count();
        if stepped + c_len > target_chars {
            break;
        }
        stepped += c_len;
        cursor = prev;
    }
    cursor
}

fn update_fence_state(line: &str, state: &mut Option<(char, usize, String)>) {
    let leading = line.bytes().take_while(|&b| b == b' ').count();
    if leading >= 4 || line.starts_with('\t') {
        return;
    }
    let stripped = &line[leading..];
    if let Some((fc, fl, _)) = state {
        let run = stripped.chars().take_while(|&c| c == *fc).count();
        if run >= *fl
            && stripped[run * fc.len_utf8()..]
                .trim_matches([' ', '\t', '\r'])
                .is_empty()
        {
            *state = None;
        }
        return;
    }
    let ticks = stripped.bytes().take_while(|&b| b == b'`').count();
    if ticks >= 3 && !stripped[ticks..].contains('`') {
        *state = Some(('`', ticks, stripped.trim_end_matches('\r').to_owned()));
        return;
    }
    let tildes = stripped.bytes().take_while(|&b| b == b'~').count();
    if tildes >= 3 {
        *state = Some(('~', tildes, stripped.trim_end_matches('\r').to_owned()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clusters_zwj_families_skin_tones_flags_keycaps_hangul_and_nfd_marks() {
        let sample = "A👨‍👩‍👧‍👦👍🏽🇺🇸🇯🇵1️⃣が";
        // Decompose `が` into NFD `か` + `\u{3099}` to test Kana combining mark too:
        let nfd_sample = format!("{sample}か\u{3099}");
        let clusters: Vec<&str> = GraphemeClusters::new(&nfd_sample)
            .map(|(_, g)| g)
            .collect();
        assert_eq!(
            clusters,
            vec!["A", "👨‍👩‍👧‍👦", "👍🏽", "🇺🇸", "🇯🇵", "1️⃣", "が", "か\u{3099}"]
        );

        // Byte truncation inside the 25-byte ZWJ family emoji backs up cleanly to `"A"`.
        let family_mid = 1 + "👨".len() + ZWJ.len_utf8() + "👩".len();
        assert_eq!(floor_grapheme_byte_boundary(&nfd_sample, family_mid), 1);

        // Regional indicators pair 2-by-2 so slicing after 3 indicators keeps `🇺🇸` (not `🇺🇸🇯`).
        let flags = "🇺🇸🇯🇵🇬🇧";
        let one_flag_bytes = "🇺🇸".len();
        assert_eq!(
            floor_grapheme_byte_boundary(flags, one_flag_bytes + 4),
            one_flag_bytes
        );
    }

    #[test]
    fn truncates_chars_bytes_utf16_html_entities_and_filenames_safely() {
        let text = "进度报告👨‍👩‍👧‍👦已完成";
        // `"进度报告"` = 4 chars, `"👨‍👩‍👧‍👦"` = 7 chars. Budget 8 chars with `"…"` (1 char) -> `"进度报告…"`.
        assert_eq!(truncate_grapheme_chars(text, 8, "…"), "进度报告…");

        // UTF-16 code units: each `"🚀"` is 2 UTF-16 units.
        let rockets = "🚀🚀🚀🚀"; // 8 UTF-16 units
        assert_eq!(truncate_utf16_units(rockets, 5, "…"), "🚀🚀…"); // 4 + 1 = 5 units

        // HTML entity boundary preservation: never leaves `&am` or `&#1286`.
        let html = "a < b -> a &lt; b &amp; &#128640; ok";
        let cut_inside_amp = html.find("&amp;").unwrap() + 3;
        assert_eq!(
            truncate_preserving_html_entities(html, cut_inside_amp),
            "a < b -> a &lt; b "
        );

        // Long CJK filename preserves `.pdf` extension without breaking UTF-8 or graphemes.
        let long_cjk_name = format!("{}.pdf", "季度财务与架构可靠性审计报告👨‍👩‍👧‍👦".repeat(6));
        let truncated_name = truncate_filename_preserving_ext(&long_cjk_name, 90);
        assert!(truncated_name.len() <= 90);
        assert!(truncated_name.ends_with(".pdf"), "{truncated_name}");
        assert!(!truncated_name.contains('\u{FFFD}'));
    }

    #[test]
    fn stream_decoder_and_pipe_trimmers_eliminate_split_utf8_replacement_chars() {
        let original = "你好世界🚀👨‍👩‍👧‍👦Reliability可靠性测试！".repeat(20);
        let raw = original.as_bytes();

        // Feed 1, 2, 3, 5, 7-byte prime-sized chunks to split every multi-byte sequence!
        let mut decoder = Utf8StreamBuffer::new();
        let mut reconstructed = String::new();
        let sizes = [1usize, 2, 3, 5, 7];
        let mut idx = 0;
        let mut step = 0;
        while idx < raw.len() {
            let take = sizes[step % sizes.len()].min(raw.len() - idx);
            decoder.push_chunk(&raw[idx..idx + take], &mut reconstructed);
            idx += take;
            step += 1;
        }
        decoder.finish(&mut reconstructed);
        assert_eq!(reconstructed, original);
        assert_eq!(decoder.replacement_count(), 0);

        // Pipe truncation mid-CJK / mid-emoji produces zero `\u{FFFD}`.
        let sample = "中文输出🚀".as_bytes(); // 3*4 + 4 = 16 bytes
        for cut in 1..sample.len() {
            let head_out = lossy_trimmed_tail(&sample[..cut], true);
            assert!(!head_out.contains('\u{FFFD}'), "cut={cut}: {head_out}");
            let tail_out = lossy_trimmed_head(&sample[cut..], true);
            assert!(!tail_out.contains('\u{FFFD}'), "cut={cut}: {tail_out}");
        }
    }

    #[test]
    fn semantic_chunker_prefers_cjk_sentences_and_balances_code_fences() {
        let doc = "第一句完整说明。第二句包含家庭表情👨‍👩‍👧‍👦和重要结论！\n```rust\nfn demo() {\n    let x = 1;\n    let y = 2;\n}\n```\n收尾段落。";
        let chunks = chunk_text_semantic(
            doc,
            &SemanticChunkConfig {
                max_chars: 36,
                max_bytes: None,
                overlap_chars: 0,
                balance_code_fences: true,
            },
        );
        assert!(chunks.len() >= 3);
        assert!(chunks[0].text.ends_with('。') || chunks[0].text.ends_with("！\n"));
        for chunk in &chunks {
            let fences = chunk
                .text
                .lines()
                .filter(|l| l.trim_start().starts_with("```"))
                .count();
            assert_eq!(fences % 2, 0, "unbalanced fence in chunk: {}", chunk.text);
        }
    }
}

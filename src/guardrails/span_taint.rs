use std::ops::Range;

use serde::{Deserialize, Serialize};

use super::taint_label::TaintLabel;

/// Half-open byte range `[start, end)` inside a composite prompt or tool buffer annotated with its `TaintLabel`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaintedByteSpan {
    pub start: usize,
    pub end: usize,
    pub label: TaintLabel,
}

impl TaintedByteSpan {
    pub fn len(&self) -> usize {
        self.end.saturating_sub(self.start)
    }

    pub fn is_empty(&self) -> bool {
        self.start >= self.end
    }

    pub fn overlaps(&self, range: &Range<usize>) -> bool {
        self.start < range.end && range.start < self.end
    }
}

/// String builder and slice tracker preserving exact byte-range taint provenance across concatenations and substrings.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaintedString {
    text: String,
    spans: Vec<TaintedByteSpan>,
}

impl TaintedString {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn from_labeled(text: impl Into<String>, label: TaintLabel) -> Self {
        let s = text.into();
        let mut spans = Vec::new();
        if !s.is_empty() {
            spans.push(TaintedByteSpan {
                start: 0,
                end: s.len(),
                label,
            });
        }
        Self { text: s, spans }
    }

    pub fn as_str(&self) -> &str {
        &self.text
    }

    pub fn len(&self) -> usize {
        self.text.len()
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    pub fn spans(&self) -> &[TaintedByteSpan] {
        &self.spans
    }

    /// Appends `segment` with `label`, coalescing with the previous span if labels are identical.
    pub fn push_labeled(&mut self, segment: &str, label: TaintLabel) {
        if segment.is_empty() {
            return;
        }
        let start = self.text.len();
        self.text.push_str(segment);
        let end = self.text.len();

        if let Some(last) = self.spans.last_mut()
            && last.end == start
            && last.label == label
        {
            last.end = end;
            return;
        }
        self.spans.push(TaintedByteSpan { start, end, label });
    }

    /// Appends another `TaintedString`, shifting all of its span offsets accurately.
    pub fn append(&mut self, other: &Self) {
        for span in &other.spans {
            let slice = &other.text[span.start..span.end];
            self.push_labeled(slice, span.label.clone());
        }
    }

    /// Computes the joined `TaintLabel` covering byte range `[range.start, range.end)`.
    pub fn label_for_range(&self, range: Range<usize>) -> TaintLabel {
        let mut acc = TaintLabel::system_clean();
        for span in &self.spans {
            if span.overlaps(&range) {
                acc = acc.join(&span.label);
            }
        }
        acc
    }

    /// Computes the aggregate `TaintLabel` across the entire string.
    pub fn aggregate_label(&self) -> TaintLabel {
        self.label_for_range(0..self.text.len())
    }

    /// Extracts a UTF-8 char-boundary-safe sub-slice preserving shifted taint spans.
    pub fn slice(&self, range: Range<usize>) -> Option<Self> {
        let sub = self.text.get(range.clone())?;
        let mut new_spans = Vec::new();
        for span in &self.spans {
            if span.overlaps(&range) {
                let clipped_start = span.start.max(range.start) - range.start;
                let clipped_end = span.end.min(range.end) - range.start;
                if clipped_start < clipped_end {
                    new_spans.push(TaintedByteSpan {
                        start: clipped_start,
                        end: clipped_end,
                        label: span.label.clone(),
                    });
                }
            }
        }
        Some(Self {
            text: sub.to_string(),
            spans: new_spans,
        })
    }

    /// Returns total bytes inside this string tainted by untrusted external sources.
    pub fn untrusted_byte_count(&self) -> usize {
        self.spans
            .iter()
            .filter(|s| s.label.is_tainted_untrusted())
            .map(TaintedByteSpan::len)
            .sum()
    }
}

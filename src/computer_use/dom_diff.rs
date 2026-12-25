//! DOM Mutation & Set-of-Marks Diff Tracker.
//!
//! Computes compact, LLM-friendly deltas between a pre-action [`DistilledPage`] and a
//! post-action [`DistilledPage`]. Instead of resending a 30,000-character full DOM after every
//! button click or form input, [`DomDiffEngine`] isolates added/removed/updated interactive
//! marks, newly surfaced `role="alert"` / `aria-live` notifications, validation errors, and
//! changed text blocks.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use serde::{Deserialize, Serialize};

use crate::computer_use::{
    DistilledPage,
    a11y::AriaRole,
    dom::{DomArena, NodeId},
    som::SomMark,
};

/// Granular change classification for an interactive mark between two snapshots.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "change", rename_all = "snake_case")]
pub enum MarkDelta {
    Added {
        new_mark_id: u32,
        summary_line: String,
    },
    Removed {
        old_mark_id: u32,
        label: String,
        tag: String,
    },
    Updated {
        old_mark_id: u32,
        new_mark_id: u32,
        label: String,
        changes: Vec<String>,
    },
}

/// Newly surfaced or modified live-region / dialog / alert message after an action.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveRegionDelta {
    pub role: AriaRole,
    pub text: String,
    pub is_new: bool,
}

/// Text block change inside the document body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextBlockDelta {
    pub container_key: String,
    pub before: Option<String>,
    pub after: Option<String>,
}

/// Structured mutation report comparing `before` and `after` [`DistilledPage`] snapshots.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DomMutationReport {
    pub url_changed: Option<(Option<String>, Option<String>)>,
    pub title_changed: Option<(Option<String>, Option<String>)>,
    pub safety_halt_emerged: bool,
    pub mark_deltas: Vec<MarkDelta>,
    pub live_alerts: Vec<LiveRegionDelta>,
    pub text_deltas: Vec<TextBlockDelta>,
    pub unchanged_mark_count: usize,
    pub is_no_op: bool,
}

impl DomMutationReport {
    /// Render a concise, token-efficient summary showing the LLM only what changed.
    pub fn render_llm_delta(&self, max_items: usize) -> String {
        if self.is_no_op {
            return "DOM Delta: No observable DOM or Set-of-Marks changes.".to_owned();
        }

        let mut out = String::from("DOM Delta Summary:\n");
        if let Some((old_u, new_u)) = &self.url_changed {
            let _ = writeln!(
                out,
                "- URL changed: {:?} -> {:?}",
                old_u.as_deref().unwrap_or(""),
                new_u.as_deref().unwrap_or("")
            );
        }
        if let Some((old_t, new_t)) = &self.title_changed {
            let _ = writeln!(
                out,
                "- Title changed: {:?} -> {:?}",
                old_t.as_deref().unwrap_or(""),
                new_t.as_deref().unwrap_or("")
            );
        }
        if self.safety_halt_emerged {
            let _ = writeln!(
                out,
                "- CRITICAL: Safety halt gate emerged on post-action page!"
            );
        }

        if !self.live_alerts.is_empty() {
            let _ = writeln!(out, "Live Alerts / Dialogs:");
            for alert in self.live_alerts.iter().take(max_items) {
                let badge = if alert.is_new { "NEW" } else { "UPDATED" };
                let _ = writeln!(
                    out,
                    "  [{badge} {}] {}",
                    alert.role.as_str(),
                    alert.text
                );
            }
        }

        if !self.mark_deltas.is_empty() {
            let _ = writeln!(
                out,
                "Interactive Marks ({} changed, {} unchanged):",
                self.mark_deltas.len(),
                self.unchanged_mark_count
            );
            for delta in self.mark_deltas.iter().take(max_items) {
                match delta {
                    MarkDelta::Added { summary_line, .. } => {
                        let _ = writeln!(out, "  + {summary_line}");
                    }
                    MarkDelta::Removed {
                        old_mark_id,
                        label,
                        tag,
                    } => {
                        let _ = writeln!(out, "  - (was [{old_mark_id}]) <{tag} {label:?}>");
                    }
                    MarkDelta::Updated {
                        old_mark_id,
                        new_mark_id,
                        label,
                        changes,
                    } => {
                        let _ = writeln!(
                            out,
                            "  ~ [{old_mark_id}]->[{new_mark_id}] {label:?}: {}",
                            changes.join(", ")
                        );
                    }
                }
            }
            if self.mark_deltas.len() > max_items {
                let _ = writeln!(
                    out,
                    "  ... ({} more mark changes omitted)",
                    self.mark_deltas.len() - max_items
                );
            }
        }

        if !self.text_deltas.is_empty() {
            let _ = writeln!(out, "Content Changes:");
            for td in self.text_deltas.iter().take(max_items) {
                match (&td.before, &td.after) {
                    (None, Some(after)) => {
                        let _ = writeln!(out, "  + [{}] {after}", td.container_key);
                    }
                    (Some(before), None) => {
                        let _ = writeln!(out, "  - [{}] {before}", td.container_key);
                    }
                    (Some(before), Some(after)) => {
                        let _ = writeln!(
                            out,
                            "  ~ [{}] {before:?} -> {after:?}",
                            td.container_key
                        );
                    }
                    (None, None) => {}
                }
            }
        }

        out.trim_end().to_owned()
    }
}

/// Engine comparing pre-action and post-action [`DistilledPage`] snapshots.
#[derive(Debug, Clone)]
pub struct DomDiffEngine {
    pub max_text_snippet_chars: usize,
}

impl Default for DomDiffEngine {
    fn default() -> Self {
        Self {
            max_text_snippet_chars: 140,
        }
    }
}

impl DomDiffEngine {
    pub fn diff(&self, before: &DistilledPage, after: &DistilledPage) -> DomMutationReport {
        let url_changed = (before.url != after.url).then(|| (before.url.clone(), after.url.clone()));
        let title_changed =
            (before.title != after.title).then(|| (before.title.clone(), after.title.clone()));
        let safety_halt_emerged =
            !before.halt_assessment.should_halt && after.halt_assessment.should_halt;

        let (mark_deltas, unchanged_mark_count) = self.diff_marks(&before.som.marks, &after.som.marks);
        let live_alerts = self.diff_live_regions(&before.cleaned_dom, &after.cleaned_dom);
        let text_deltas = self.diff_text_blocks(&before.cleaned_dom, &after.cleaned_dom);

        let is_no_op = url_changed.is_none()
            && title_changed.is_none()
            && !safety_halt_emerged
            && mark_deltas.is_empty()
            && live_alerts.is_empty()
            && text_deltas.is_empty();

        DomMutationReport {
            url_changed,
            title_changed,
            safety_halt_emerged,
            mark_deltas,
            live_alerts,
            text_deltas,
            unchanged_mark_count,
            is_no_op,
        }
    }

    fn diff_marks(&self, before: &[SomMark], after: &[SomMark]) -> (Vec<MarkDelta>, usize) {
        let mut before_by_key: BTreeMap<String, &SomMark> = BTreeMap::new();
        for m in before {
            before_by_key.insert(stable_mark_key(m), m);
        }

        let mut matched_before_keys: BTreeSet<String> = BTreeSet::new();
        let mut deltas = Vec::new();
        let mut unchanged = 0usize;

        for new_m in after {
            let key = stable_mark_key(new_m);
            if let Some(old_m) = before_by_key.get(&key) {
                matched_before_keys.insert(key);
                let changes = compare_mark_fields(old_m, new_m);
                if changes.is_empty() {
                    unchanged += 1;
                } else {
                    deltas.push(MarkDelta::Updated {
                        old_mark_id: old_m.mark_id,
                        new_mark_id: new_m.mark_id,
                        label: new_m.label.clone(),
                        changes,
                    });
                }
            } else {
                deltas.push(MarkDelta::Added {
                    new_mark_id: new_m.mark_id,
                    summary_line: new_m.format_compact_line(),
                });
            }
        }

        for old_m in before {
            let key = stable_mark_key(old_m);
            if !matched_before_keys.contains(&key) {
                deltas.push(MarkDelta::Removed {
                    old_mark_id: old_m.mark_id,
                    label: old_m.label.clone(),
                    tag: old_m.tag.clone(),
                });
            }
        }

        (deltas, unchanged)
    }

    fn diff_live_regions(&self, before: &DomArena, after: &DomArena) -> Vec<LiveRegionDelta> {
        let old_alerts = collect_live_texts(before);
        let new_alerts = collect_live_texts(after);
        let mut out = Vec::new();

        for (key, (role, text)) in new_alerts {
            match old_alerts.get(&key) {
                None => out.push(LiveRegionDelta {
                    role,
                    text: self.clip(&text),
                    is_new: true,
                }),
                Some((_, old_txt)) if old_txt != &text => out.push(LiveRegionDelta {
                    role,
                    text: self.clip(&text),
                    is_new: false,
                }),
                _ => {}
            }
        }
        out
    }

    fn diff_text_blocks(&self, before: &DomArena, after: &DomArena) -> Vec<TextBlockDelta> {
        let old_blocks = collect_keyed_text_blocks(before);
        let new_blocks = collect_keyed_text_blocks(after);
        let mut deltas = Vec::new();

        for (key, new_txt) in &new_blocks {
            match old_blocks.get(key) {
                None => deltas.push(TextBlockDelta {
                    container_key: key.clone(),
                    before: None,
                    after: Some(self.clip(new_txt)),
                }),
                Some(old_txt) if old_txt != new_txt => deltas.push(TextBlockDelta {
                    container_key: key.clone(),
                    before: Some(self.clip(old_txt)),
                    after: Some(self.clip(new_txt)),
                }),
                _ => {}
            }
        }

        for (key, old_txt) in &old_blocks {
            if !new_blocks.contains_key(key) {
                deltas.push(TextBlockDelta {
                    container_key: key.clone(),
                    before: Some(self.clip(old_txt)),
                    after: None,
                });
            }
        }

        deltas
    }

    fn clip(&self, s: &str) -> String {
        if s.chars().count() <= self.max_text_snippet_chars {
            return s.to_owned();
        }
        let mut out: String = s.chars().take(self.max_text_snippet_chars - 1).collect();
        out.push('…');
        out
    }
}

fn stable_mark_key(m: &SomMark) -> String {
    if let Some(tid) = &m.selectors.test_id {
        return format!("testid:{tid}");
    }
    if m.selectors.primary_css.starts_with('#') || m.selectors.primary_css.contains("[name=") {
        return format!("css:{}", m.selectors.primary_css);
    }
    format!(
        "sem:{}:{}:{}:{}",
        m.tag,
        m.role.as_str(),
        m.label,
        m.href.as_deref().unwrap_or("")
    )
}

fn compare_mark_fields(old_m: &SomMark, new_m: &SomMark) -> Vec<String> {
    let mut changes = Vec::new();
    if old_m.value != new_m.value {
        changes.push(format!(
            "value {:?} -> {:?}",
            old_m.value.as_deref().unwrap_or(""),
            new_m.value.as_deref().unwrap_or("")
        ));
    }
    if old_m.checked != new_m.checked {
        changes.push(format!("checked {:?} -> {:?}", old_m.checked, new_m.checked));
    }
    if old_m.expanded != new_m.expanded {
        changes.push(format!(
            "expanded {:?} -> {:?}",
            old_m.expanded, new_m.expanded
        ));
    }
    if old_m.disabled != new_m.disabled {
        changes.push(format!(
            "disabled {} -> {}",
            old_m.disabled, new_m.disabled
        ));
    }
    if old_m.label != new_m.label {
        changes.push(format!("label {:?} -> {:?}", old_m.label, new_m.label));
    }
    changes
}

fn collect_live_texts(arena: &DomArena) -> BTreeMap<String, (AriaRole, String)> {
    let mut map = BTreeMap::new();
    let root = arena.body_element().unwrap_or(NodeId::DOCUMENT_ROOT);
    for (ord, nid) in arena.descendants(root).into_iter().enumerate() {
        let Some(el) = arena.element(nid) else {
            continue;
        };
        let role_attr = el.get_attr("role").unwrap_or("");
        let role = if el.tag == "dialog" && el.has_attr("open") {
            Some(AriaRole::Dialog)
        } else if role_attr.eq_ignore_ascii_case("alert") {
            Some(AriaRole::Alert)
        } else if role_attr.eq_ignore_ascii_case("status") || el.tag == "output" {
            Some(AriaRole::Status)
        } else if role_attr.eq_ignore_ascii_case("dialog")
            || role_attr.eq_ignore_ascii_case("alertdialog")
        {
            Some(AriaRole::AlertDialog)
        } else if el
            .get_attr("aria-live")
            .is_some_and(|v| !v.eq_ignore_ascii_case("off") && !v.is_empty())
        {
            Some(AriaRole::Status)
        } else {
            None
        };

        if let Some(r) = role {
            let txt = arena.normalized_text(nid);
            if !txt.is_empty() {
                let key = el
                    .id()
                    .map(|id| format!("#{id}"))
                    .unwrap_or_else(|| format!("{}:{ord}", r.as_str()));
                map.insert(key, (r, txt));
            }
        }
    }
    map
}

fn collect_keyed_text_blocks(arena: &DomArena) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let root = arena.body_element().unwrap_or(NodeId::DOCUMENT_ROOT);
    let mut counters: BTreeMap<String, usize> = BTreeMap::new();

    for nid in arena.descendants(root) {
        let Some(el) = arena.element(nid) else {
            continue;
        };
        if !matches!(
            el.tag.as_str(),
            "h1" | "h2" | "h3" | "p" | "li" | "blockquote" | "figcaption"
        ) {
            continue;
        }
        let txt = arena.normalized_text(nid);
        if txt.is_empty() {
            continue;
        }
        let key = if let Some(id) = el.id() {
            format!("{}#{id}", el.tag)
        } else {
            let count = counters.entry(el.tag.clone()).or_insert(0);
            *count += 1;
            format!("{}[{count}]", el.tag)
        };
        out.insert(key, txt);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::computer_use::DomDistiller;

    #[test]
    fn isolates_toast_alerts_and_updated_marks_after_click() {
        let distiller = DomDistiller::default();
        let before_html = r#"
            <html><body>
              <h1>Cart</h1>
              <input id="qty" name="qty" type="number" value="1" />
              <button id="save-btn">Update Cart</button>
            </body></html>
        "#;
        let after_html = r#"
            <html><body>
              <h1>Cart</h1>
              <div id="toast" role="alert">Cart quantity updated to 2!</div>
              <input id="qty" name="qty" type="number" value="2" />
              <button id="save-btn" disabled>Update Cart</button>
              <a href="/checkout">Proceed</a>
            </body></html>
        "#;

        let before = distiller.distill_html(before_html, Some("https://shop.example/cart"));
        let after = distiller.distill_html(after_html, Some("https://shop.example/cart"));
        let report = DomDiffEngine::default().diff(&before, &after);

        assert!(!report.is_no_op);
        assert_eq!(report.live_alerts.len(), 1);
        assert!(report.live_alerts[0].text.contains("Cart quantity updated to 2!"));

        let rendered = report.render_llm_delta(20);
        assert!(rendered.contains("value \"1\" -> \"2\""));
        assert!(rendered.contains("disabled false -> true"));
        assert!(rendered.contains("+ [3] <a \"Proceed\""));
    }
}

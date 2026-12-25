//! Multi-tab web navigation state machine and snapshot-versioned action sequencer.
//!
//! Manages multiple browser tabs, back/forward navigation stacks, relative URL resolution,
//! monotonic Set-of-Marks snapshot revisions (preventing stale mark interactions after a page
//! mutates), modal dialog queues, and mandatory [`SafetyHaltDetector`] gating before any action
//! can execute.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::computer_use::{
    ComputerUseError, DistilledPage, DistillerConfig, DomDistiller,
    halt_detector::HaltCategory,
};

/// Strongly typed tab identifier inside a [`BrowserSession`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct TabId(pub u64);

/// Monotonically increasing DOM snapshot revision preventing stale Set-of-Marks clicks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize)]
pub struct SnapshotRev(pub u64);

/// Lifecycle state of a managed browser tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TabLifecycle {
    Blank,
    Interactive,
    HaltedBySafetyGate,
    Closed,
}

/// Intercepted JavaScript dialog (`alert`, `confirm`, `prompt`, `beforeunload`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModalDialogState {
    pub dialog_kind: DialogKind,
    pub message: String,
    pub default_prompt_value: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DialogKind {
    Alert,
    Confirm,
    Prompt,
    BeforeUnload,
}

/// Entry stored in a tab's back/forward navigation history stack.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistoryEntry {
    pub url: String,
    pub title: Option<String>,
    pub html_snapshot: String,
    pub scroll_y: i32,
}

/// High-level web interaction dispatched against a tab's active [`SnapshotRev`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum WebAction {
    Navigate {
        url: String,
    },
    Reload,
    GoBack,
    GoForward,
    ClickMark {
        expected_rev: SnapshotRev,
        mark_id: u32,
    },
    FillMark {
        expected_rev: SnapshotRev,
        mark_id: u32,
        text: String,
        press_enter: bool,
    },
    SelectMarkOption {
        expected_rev: SnapshotRev,
        mark_id: u32,
        option_value: String,
    },
    ScrollViewport {
        delta_y: i32,
    },
    DismissDialog {
        accept: bool,
        prompt_text: Option<String>,
    },
}

/// Validated, resolved dispatch descriptor returned after sequencing a [`WebAction`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SequencedActionPlan {
    pub tab_id: TabId,
    pub snapshot_rev: SnapshotRev,
    pub target_url: Option<String>,
    pub target_css_selector: Option<String>,
    pub target_xpath: Option<String>,
    pub description: String,
}

/// Per-tab navigation state and active distilled DOM snapshot.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TabState {
    pub id: TabId,
    pub lifecycle: TabLifecycle,
    pub current_url: String,
    pub snapshot_rev: SnapshotRev,
    pub current_page: Option<DistilledPage>,
    pub back_stack: Vec<HistoryEntry>,
    pub forward_stack: Vec<HistoryEntry>,
    pub scroll_y: i32,
    pub active_dialog: Option<ModalDialogState>,
    pub opener_tab: Option<TabId>,
}

impl TabState {
    fn new(id: TabId, opener_tab: Option<TabId>) -> Self {
        Self {
            id,
            lifecycle: TabLifecycle::Blank,
            current_url: "about:blank".to_owned(),
            snapshot_rev: SnapshotRev(0),
            current_page: None,
            back_stack: Vec::new(),
            forward_stack: Vec::new(),
            scroll_y: 0,
            active_dialog: None,
            opener_tab,
        }
    }
}

/// Multi-tab browser session coordinator and action sequencer.
#[derive(Debug, Clone)]
pub struct BrowserSession {
    distiller: DomDistiller,
    tabs: BTreeMap<TabId, TabState>,
    active_tab: Option<TabId>,
    next_tab_num: u64,
    next_rev_num: u64,
    pub max_tabs: usize,
    pub max_history_per_tab: usize,
}

impl Default for BrowserSession {
    fn default() -> Self {
        Self::new(DistillerConfig::standard())
    }
}

impl BrowserSession {
    pub fn new(distiller_config: DistillerConfig) -> Self {
        let mut session = Self {
            distiller: DomDistiller::new(distiller_config),
            tabs: BTreeMap::new(),
            active_tab: None,
            next_tab_num: 1,
            next_rev_num: 1,
            max_tabs: 16,
            max_history_per_tab: 50,
        };
        let _ = session.open_tab(None);
        session
    }

    pub fn active_tab_id(&self) -> Option<TabId> {
        self.active_tab
    }

    pub fn active_tab(&self) -> Option<&TabState> {
        self.active_tab.and_then(|id| self.tabs.get(&id))
    }

    pub fn tab(&self, id: TabId) -> Option<&TabState> {
        self.tabs.get(&id)
    }

    pub fn open_tabs(&self) -> Vec<&TabState> {
        self.tabs
            .values()
            .filter(|t| t.lifecycle != TabLifecycle::Closed)
            .collect()
    }

    /// Open a new blank tab and focus it.
    pub fn open_tab(&mut self, opener: Option<TabId>) -> Result<TabId, ComputerUseError> {
        let live_count = self
            .tabs
            .values()
            .filter(|t| t.lifecycle != TabLifecycle::Closed)
            .count();
        if live_count >= self.max_tabs {
            return Err(ComputerUseError::DistillationError(format!(
                "tab limit ({}) reached",
                self.max_tabs
            )));
        }
        let id = TabId(self.next_tab_num);
        self.next_tab_num += 1;
        self.tabs.insert(id, TabState::new(id, opener));
        self.active_tab = Some(id);
        Ok(id)
    }

    /// Switch active focus to an existing open tab.
    pub fn switch_tab(&mut self, id: TabId) -> Result<(), ComputerUseError> {
        match self.tabs.get(&id) {
            Some(tab) if tab.lifecycle != TabLifecycle::Closed => {
                self.active_tab = Some(id);
                Ok(())
            }
            _ => Err(ComputerUseError::DistillationError(format!(
                "tab {} is not open",
                id.0
            ))),
        }
    }

    /// Close `id` and fall back to its opener or the most recent open tab.
    pub fn close_tab(&mut self, id: TabId) -> Result<(), ComputerUseError> {
        let opener = self
            .tabs
            .get_mut(&id)
            .ok_or_else(|| ComputerUseError::DistillationError(format!("unknown tab {}", id.0)))
            .map(|t| {
                t.lifecycle = TabLifecycle::Closed;
                t.current_page = None;
                t.opener_tab
            })?;

        if self.active_tab == Some(id) {
            self.active_tab = opener
                .filter(|oid| {
                    self.tabs
                        .get(oid)
                        .is_some_and(|t| t.lifecycle != TabLifecycle::Closed)
                })
                .or_else(|| {
                    self.tabs
                        .values()
                        .rev()
                        .find(|t| t.lifecycle != TabLifecycle::Closed)
                        .map(|t| t.id)
                });
        }
        Ok(())
    }

    /// Commit a newly loaded HTML document to `tab_id`, updating history and running safety halt checks.
    pub fn commit_navigation(
        &mut self,
        tab_id: TabId,
        raw_url: &str,
        html: &str,
        push_history: bool,
    ) -> Result<SnapshotRev, ComputerUseError> {
        let base = self
            .tabs
            .get(&tab_id)
            .map(|t| t.current_url.clone())
            .ok_or_else(|| ComputerUseError::DistillationError(format!("unknown tab {}", tab_id.0)))?;
        let resolved_url = resolve_relative_url(&base, raw_url);
        let distilled = self.distiller.distill_html(html, Some(&resolved_url));
        let halted = distilled.halt_assessment.should_halt;

        let rev = SnapshotRev(self.next_rev_num);
        self.next_rev_num += 1;

        let tab = self.tabs.get_mut(&tab_id).unwrap();
        if push_history && tab.lifecycle != TabLifecycle::Blank {
            if let Some(prev_page) = &tab.current_page {
                if tab.back_stack.len() >= self.max_history_per_tab {
                    tab.back_stack.remove(0);
                }
                tab.back_stack.push(HistoryEntry {
                    url: tab.current_url.clone(),
                    title: prev_page.title.clone(),
                    html_snapshot: prev_page.cleaned_dom.outer_html(prev_page.cleaned_dom.document_root()),
                    scroll_y: tab.scroll_y,
                });
                tab.forward_stack.clear();
            }
        }

        tab.current_url = resolved_url;
        tab.snapshot_rev = rev;
        tab.scroll_y = 0;
        tab.lifecycle = if halted {
            TabLifecycle::HaltedBySafetyGate
        } else {
            TabLifecycle::Interactive
        };
        tab.current_page = Some(distilled);
        Ok(rev)
    }

    /// Apply an in-page DOM mutation (e.g. SPA click response) without pushing a new URL history entry.
    pub fn commit_dom_mutation(
        &mut self,
        tab_id: TabId,
        updated_html: &str,
    ) -> Result<SnapshotRev, ComputerUseError> {
        let url = self
            .tabs
            .get(&tab_id)
            .map(|t| t.current_url.clone())
            .ok_or_else(|| ComputerUseError::DistillationError(format!("unknown tab {}", tab_id.0)))?;
        self.commit_navigation(tab_id, &url, updated_html, false)
    }

    /// Register a blocking JavaScript modal dialog on `tab_id`.
    pub fn push_dialog(&mut self, tab_id: TabId, dialog: ModalDialogState) {
        if let Some(tab) = self.tabs.get_mut(&tab_id) {
            tab.active_dialog = Some(dialog);
        }
    }

    /// Validate and sequence a [`WebAction`] against `tab_id`, enforcing:
    /// 1. Safety halt gate (`CAPTCHA`, `BOT_CHECK`, `AUTH`, `PAYMENT` -> immediate hard refusal!),
    /// 2. Blocking modal dialog check,
    /// 3. Snapshot revision freshness (`expected_rev == tab.snapshot_rev`),
    /// 4. Mark existence and enabled/interactive state.
    pub fn plan_action(
        &mut self,
        tab_id: TabId,
        action: &WebAction,
    ) -> Result<SequencedActionPlan, ComputerUseError> {
        // Handle history navigation & dialog dismissal directly when permitted
        let tab = self
            .tabs
            .get(&tab_id)
            .ok_or_else(|| ComputerUseError::DistillationError(format!("unknown tab {}", tab_id.0)))?;

        if tab.lifecycle == TabLifecycle::Closed {
            return Err(ComputerUseError::DistillationError(format!(
                "tab {} is closed",
                tab_id.0
            )));
        }

        // Unconditional safety gate check on active page (except GoBack to retreat from a gated page!)
        if !matches!(action, WebAction::GoBack) {
            if let Some(page) = &tab.current_page {
                page.ensure_safe_to_act()?;
            }
            if tab.lifecycle == TabLifecycle::HaltedBySafetyGate {
                return Err(ComputerUseError::SafetyHaltTriggered {
                    category: HaltCategory::CaptchaChallenge,
                    headline: "Tab is halted by safety gate".to_owned(),
                });
            }
        }

        // Modal dialog blocks DOM actions until dismissed
        if tab.active_dialog.is_some() && !matches!(action, WebAction::DismissDialog { .. }) {
            return Err(ComputerUseError::DistillationError(
                "active modal dialog must be dismissed before interacting with DOM".to_owned(),
            ));
        }

        match action {
            WebAction::Navigate { url } => {
                let resolved = resolve_relative_url(&tab.current_url, url);
                Ok(SequencedActionPlan {
                    tab_id,
                    snapshot_rev: tab.snapshot_rev,
                    target_url: Some(resolved.clone()),
                    target_css_selector: None,
                    target_xpath: None,
                    description: format!("Navigate to {resolved}"),
                })
            }
            WebAction::Reload => Ok(SequencedActionPlan {
                tab_id,
                snapshot_rev: tab.snapshot_rev,
                target_url: Some(tab.current_url.clone()),
                target_css_selector: None,
                target_xpath: None,
                description: format!("Reload {}", tab.current_url),
            }),
            WebAction::GoBack => {
                let prev = self
                    .tabs
                    .get_mut(&tab_id)
                    .and_then(|t| t.back_stack.pop())
                    .ok_or_else(|| {
                        ComputerUseError::DistillationError("back history stack is empty".to_owned())
                    })?;
                if let Some(t) = self.tabs.get_mut(&tab_id) {
                    if let Some(cur_page) = &t.current_page {
                        t.forward_stack.push(HistoryEntry {
                            url: t.current_url.clone(),
                            title: cur_page.title.clone(),
                            html_snapshot: cur_page
                                .cleaned_dom
                                .outer_html(cur_page.cleaned_dom.document_root()),
                            scroll_y: t.scroll_y,
                        });
                    }
                }
                let new_rev =
                    self.commit_navigation(tab_id, &prev.url, &prev.html_snapshot, false)?;
                if let Some(t) = self.tabs.get_mut(&tab_id) {
                    t.scroll_y = prev.scroll_y;
                }
                Ok(SequencedActionPlan {
                    tab_id,
                    snapshot_rev: new_rev,
                    target_url: Some(prev.url.clone()),
                    target_css_selector: None,
                    target_xpath: None,
                    description: format!("Navigated back to {}", prev.url),
                })
            }
            WebAction::GoForward => {
                let next_entry = self
                    .tabs
                    .get_mut(&tab_id)
                    .and_then(|t| t.forward_stack.pop())
                    .ok_or_else(|| {
                        ComputerUseError::DistillationError(
                            "forward history stack is empty".to_owned(),
                        )
                    })?;
                let new_rev = self.commit_navigation(
                    tab_id,
                    &next_entry.url,
                    &next_entry.html_snapshot,
                    true,
                )?;
                Ok(SequencedActionPlan {
                    tab_id,
                    snapshot_rev: new_rev,
                    target_url: Some(next_entry.url.clone()),
                    target_css_selector: None,
                    target_xpath: None,
                    description: format!("Navigated forward to {}", next_entry.url),
                })
            }
            WebAction::ScrollViewport { delta_y } => {
                let t = self.tabs.get_mut(&tab_id).unwrap();
                t.scroll_y = (t.scroll_y + delta_y).max(0);
                let rev = t.snapshot_rev;
                let sy = t.scroll_y;
                Ok(SequencedActionPlan {
                    tab_id,
                    snapshot_rev: rev,
                    target_url: None,
                    target_css_selector: None,
                    target_xpath: None,
                    description: format!("Scrolled viewport to y={sy}"),
                })
            }
            WebAction::DismissDialog {
                accept,
                prompt_text,
            } => {
                let t = self.tabs.get_mut(&tab_id).unwrap();
                let dlg = t.active_dialog.take().ok_or_else(|| {
                    ComputerUseError::DistillationError("no active dialog to dismiss".to_owned())
                })?;
                Ok(SequencedActionPlan {
                    tab_id,
                    snapshot_rev: t.snapshot_rev,
                    target_url: None,
                    target_css_selector: None,
                    target_xpath: None,
                    description: format!(
                        "Dismissed {:?} dialog (accept={accept}, has_prompt={})",
                        dlg.dialog_kind,
                        prompt_text.is_some()
                    ),
                })
            }
            WebAction::ClickMark {
                expected_rev,
                mark_id,
            } => {
                self.verify_mark_action(tab, *expected_rev, *mark_id, "Click")
            }
            WebAction::FillMark {
                expected_rev,
                mark_id,
                text,
                press_enter,
            } => {
                let mut plan = self.verify_mark_action(tab, *expected_rev, *mark_id, "Fill")?;
                plan.description = format!(
                    "{} ({} chars, enter={press_enter})",
                    plan.description,
                    text.chars().count()
                );
                Ok(plan)
            }
            WebAction::SelectMarkOption {
                expected_rev,
                mark_id,
                option_value,
            } => {
                let mut plan = self.verify_mark_action(tab, *expected_rev, *mark_id, "Select")?;
                plan.description = format!("{} option={option_value:?}", plan.description);
                Ok(plan)
            }
        }
    }

    fn verify_mark_action(
        &self,
        tab: &TabState,
        expected_rev: SnapshotRev,
        mark_id: u32,
        verb: &str,
    ) -> Result<SequencedActionPlan, ComputerUseError> {
        if tab.snapshot_rev != expected_rev {
            return Err(ComputerUseError::DistillationError(format!(
                "stale snapshot revision: action targeted rev {}, but tab is at rev {}",
                expected_rev.0, tab.snapshot_rev.0
            )));
        }
        let page = tab.current_page.as_ref().ok_or_else(|| {
            ComputerUseError::DistillationError("tab has no loaded DOM snapshot".to_owned())
        })?;
        let mark = page
            .som
            .get_mark(mark_id)
            .ok_or(ComputerUseError::UnknownMarkId(mark_id))?;
        if mark.disabled {
            return Err(ComputerUseError::DistillationError(format!(
                "mark [{mark_id}] ({:?}) is disabled",
                mark.label
            )));
        }
        let target_url = mark
            .href
            .as_deref()
            .filter(|h| !h.is_empty() && !h.starts_with("javascript:"))
            .map(|href| resolve_relative_url(&tab.current_url, href));

        Ok(SequencedActionPlan {
            tab_id: tab.id,
            snapshot_rev: tab.snapshot_rev,
            target_url,
            target_css_selector: Some(mark.selectors.primary_css.clone()),
            target_xpath: Some(mark.selectors.robust_xpath.clone()),
            description: format!("{verb} [{mark_id}] <{} {:?}>", mark.tag, mark.label),
        })
    }
}

/// Resolve a relative or scheme-relative reference against a base URL per RFC 3986 basics.
pub fn resolve_relative_url(base_url: &str, reference: &str) -> String {
    let trimmed = reference.trim();
    if trimmed.is_empty() {
        return base_url.to_owned();
    }
    if trimmed.starts_with("https://")
        || trimmed.starts_with("http://")
        || trimmed.starts_with("about:")
        || trimmed.starts_with("mailto:")
    {
        return trimmed.to_owned();
    }

    let Some((scheme, after_scheme)) = base_url.split_once("://") else {
        return trimmed.to_owned();
    };
    if let Some(scheme_rel) = trimmed.strip_prefix("//") {
        return format!("{scheme}://{scheme_rel}");
    }

    let (authority, path_and_rest) = match after_scheme.find('/') {
        Some(slash_idx) => (&after_scheme[..slash_idx], &after_scheme[slash_idx..]),
        None => (after_scheme, "/"),
    };
    let origin = format!("{scheme}://{authority}");

    if trimmed.starts_with('/') {
        return format!("{origin}{trimmed}");
    }
    if trimmed.starts_with('?') {
        let base_path = path_and_rest
            .split(['?', '#'])
            .next()
            .unwrap_or("/");
        return format!("{origin}{base_path}{trimmed}");
    }
    if trimmed.starts_with('#') {
        let without_frag = path_and_rest.split('#').next().unwrap_or("/");
        return format!("{origin}{without_frag}{trimmed}");
    }

    let base_path_only = path_and_rest.split(['?', '#']).next().unwrap_or("/");
    let dir_end = base_path_only.rfind('/').map_or(1, |i| i + 1);
    let combined = format!("{}{trimmed}", &base_path_only[..dir_end]);
    let normalized_path = normalize_dot_segments(&combined);
    format!("{origin}{normalized_path}")
}

fn normalize_dot_segments(path: &str) -> String {
    let (raw_path, suffix) = match path.find(['?', '#']) {
        Some(idx) => (&path[..idx], &path[idx..]),
        None => (path, ""),
    };
    let trailing_slash = raw_path.ends_with('/');
    let mut stack: Vec<&str> = Vec::new();
    for seg in raw_path.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                let _ = stack.pop();
            }
            normal => stack.push(normal),
        }
    }
    let mut out = String::from("/");
    out.push_str(&stack.join("/"));
    if trailing_slash && !out.ends_with('/') {
        out.push('/');
    }
    out.push_str(suffix);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sequences_actions_prevents_stale_marks_and_blocks_gated_tabs() {
        let mut session = BrowserSession::default();
        let tab = session.active_tab_id().unwrap();

        let rev1 = session
            .commit_navigation(
                tab,
                "https://docs.example/guide/index.html",
                r#"<html><body><a href="../api/v2.html">API v2</a></body></html>"#,
                true,
            )
            .unwrap();

        let plan = session
            .plan_action(
                tab,
                &WebAction::ClickMark {
                    expected_rev: rev1,
                    mark_id: 1,
                },
            )
            .unwrap();
        assert_eq!(
            plan.target_url.as_deref(),
            Some("https://docs.example/api/v2.html")
        );

        // Navigating to a CAPTCHA page halts subsequent DOM actions but still permits GoBack!
        let rev2 = session
            .commit_navigation(
                tab,
                "https://docs.example/api/v2.html",
                r#"<html><body><div class="g-recaptcha" data-sitekey="abc"></div></body></html>"#,
                true,
            )
            .unwrap();
        assert!(session
            .plan_action(
                tab,
                &WebAction::ClickMark {
                    expected_rev: rev2,
                    mark_id: 1,
                },
            )
            .is_err());

        // Retreating via GoBack restores interactive state on the previous safe page
        let back_plan = session.plan_action(tab, &WebAction::GoBack).unwrap();
        assert_eq!(
            back_plan.target_url.as_deref(),
            Some("https://docs.example/guide/index.html")
        );
        // Old rev1 is rejected as stale because GoBack minted rev3
        assert!(session
            .plan_action(
                tab,
                &WebAction::ClickMark {
                    expected_rev: rev1,
                    mark_id: 1,
                },
            )
            .is_err());
    }
}

//! Replayable Site Action Macros and Parameterized Web Playbook Engine.
//!
//! Records verified browser interactions into deterministic [`WebPlaybook`] definitions with
//! `{{parameter}}` template interpolation, resilient multi-locator element resolution
//! (`data-testid` -> CSS -> ARIA role+name -> text match), pre/post-step DOM assertions, and
//! immediate safety gate halting.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::computer_use::{
    ComputerUseError, DistilledPage,
    a11y::AriaRole,
    dom::NodeId,
    selectors::DomQuery,
    som::SomMark,
};

/// Resilient multi-strategy element locator stored inside a replayable [`MacroStep`].
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ResilientLocator {
    pub test_id_css: Option<String>,
    pub primary_css: Option<String>,
    pub aria_role: Option<AriaRole>,
    pub accessible_name: Option<String>,
    pub tag_and_text: Option<(String, String)>,
}

impl ResilientLocator {
    /// Capture a [`ResilientLocator`] from an indexed [`SomMark`].
    pub fn from_mark(mark: &SomMark) -> Self {
        let test_id_css = mark
            .selectors
            .primary_css
            .starts_with("[data-")
            .then(|| mark.selectors.primary_css.clone());
        Self {
            test_id_css,
            primary_css: Some(mark.selectors.primary_css.clone()),
            aria_role: Some(mark.role),
            accessible_name: (!mark.label.is_empty()).then(|| mark.label.clone()),
            tag_and_text: (!mark.label.is_empty())
                .then(|| (mark.tag.clone(), mark.label.clone())),
        }
    }

    /// Resolve this locator against a newly distilled [`DistilledPage`], returning the matched
    /// `(NodeId, Option<u32>, matched_strategy_name)`.
    pub fn resolve(&self, page: &DistilledPage) -> Option<(NodeId, Option<u32>, &'static str)> {
        // 1. Explicit test-id CSS hook
        if let Some(tid_sel) = &self.test_id_css {
            let hits = DomQuery::query_all(&page.cleaned_dom, tid_sel);
            if hits.len() == 1 {
                let nid = hits[0];
                return Some((nid, page.som.node_to_mark.get(&nid).copied(), "test_id"));
            }
        }

        // 2. Primary CSS selector
        if let Some(css) = &self.primary_css {
            let hits = DomQuery::query_all(&page.cleaned_dom, css);
            if hits.len() == 1 {
                let nid = hits[0];
                return Some((nid, page.som.node_to_mark.get(&nid).copied(), "primary_css"));
            }
        }

        // 3. ARIA role + accessible name match across live Set-of-Marks
        if let (Some(role), Some(name)) = (self.aria_role, self.accessible_name.as_deref()) {
            let mark_hits: Vec<&SomMark> = page
                .som
                .marks
                .iter()
                .filter(|m| m.role == role && m.label.eq_ignore_ascii_case(name))
                .collect();
            if mark_hits.len() == 1 {
                let m = mark_hits[0];
                return Some((m.dom_node, Some(m.mark_id), "aria_role_and_name"));
            }
        }

        // 4. Tag + normalized text fallback
        if let Some((tag, expected_txt)) = &self.tag_and_text {
            let candidates: Vec<NodeId> = page
                .cleaned_dom
                .elements_by_tag(page.cleaned_dom.document_root(), tag)
                .into_iter()
                .filter(|&nid| {
                    page.cleaned_dom
                        .normalized_text(nid)
                        .eq_ignore_ascii_case(expected_txt)
                })
                .collect();
            if candidates.len() == 1 {
                let nid = candidates[0];
                return Some((nid, page.som.node_to_mark.get(&nid).copied(), "tag_and_text"));
            }
        }

        None
    }
}

/// Declarative DOM or URL assertion checked before or after a [`MacroStep`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "check", rename_all = "snake_case")]
pub enum StepCondition {
    UrlStartsWith { prefix: String },
    SelectorExists { selector: String },
    SelectorAbsent { selector: String },
    PageContainsText { substring: String },
}

impl StepCondition {
    pub fn evaluate(&self, page: &DistilledPage, params: &BTreeMap<String, String>) -> Result<(), String> {
        match self {
            Self::UrlStartsWith { prefix } => {
                let expected = interpolate_template(prefix, params)?;
                let actual = page.url.as_deref().unwrap_or("");
                if actual.starts_with(&expected) {
                    Ok(())
                } else {
                    Err(format!("URL {actual:?} does not start with {expected:?}"))
                }
            }
            Self::SelectorExists { selector } => {
                let sel = interpolate_template(selector, params)?;
                if DomQuery::query_first(&page.cleaned_dom, &sel).is_some() {
                    Ok(())
                } else {
                    Err(format!("expected selector {sel:?} to exist"))
                }
            }
            Self::SelectorAbsent { selector } => {
                let sel = interpolate_template(selector, params)?;
                if DomQuery::query_first(&page.cleaned_dom, &sel).is_none() {
                    Ok(())
                } else {
                    Err(format!("expected selector {sel:?} to be absent"))
                }
            }
            Self::PageContainsText { substring } => {
                let needle = interpolate_template(substring, params)?;
                let text = page
                    .cleaned_dom
                    .normalized_text(page.cleaned_dom.document_root());
                if text.contains(&needle) {
                    Ok(())
                } else {
                    Err(format!("page text missing expected substring {needle:?}"))
                }
            }
        }
    }
}

/// Action kind inside a replayable [`MacroStep`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum MacroOperation {
    Navigate {
        url_template: String,
    },
    Click {
        locator: ResilientLocator,
    },
    Fill {
        locator: ResilientLocator,
        value_template: String,
        submit_enter: bool,
    },
    SelectOption {
        locator: ResilientLocator,
        option_value_template: String,
    },
    AssertOnly,
}

/// Single step in a [`WebPlaybook`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MacroStep {
    pub step_name: String,
    pub preconditions: Vec<StepCondition>,
    pub operation: MacroOperation,
    pub postconditions: Vec<StepCondition>,
}

/// Parameterized, serializable web action playbook (JSON / TOML compatible).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebPlaybook {
    pub name: String,
    pub allowed_origin_prefix: String,
    pub required_params: Vec<String>,
    pub steps: Vec<MacroStep>,
}

/// Concrete resolved step instruction emitted during playbook dry-run / replay binding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoundMacroStep {
    pub step_index: usize,
    pub step_name: String,
    pub resolved_mark_id: Option<u32>,
    pub matched_strategy: Option<String>,
    pub bound_payload: Option<String>,
}

impl WebPlaybook {
    pub fn to_json_pretty(&self) -> Result<String, ComputerUseError> {
        serde_json::to_string_pretty(self)
            .map_err(|e| ComputerUseError::DistillationError(e.to_string()))
    }

    pub fn from_json(raw: &str) -> Result<Self, ComputerUseError> {
        serde_json::from_str(raw).map_err(|e| ComputerUseError::DistillationError(e.to_string()))
    }

    /// Validate that all `required_params` are provided.
    pub fn validate_params(&self, params: &BTreeMap<String, String>) -> Result<(), ComputerUseError> {
        for req in &self.required_params {
            if !params.contains_key(req) {
                return Err(ComputerUseError::DistillationError(format!(
                    "playbook {:?} missing required parameter {{{{{req}}}}}",
                    self.name
                )));
            }
        }
        Ok(())
    }

    /// Bind and verify step `step_index` against `current_page` (checking safety gates, origin confinement,
    /// preconditions, resilient element resolution, and `{{param}}` interpolation).
    pub fn bind_step(
        &self,
        step_index: usize,
        current_page: &DistilledPage,
        params: &BTreeMap<String, String>,
    ) -> Result<BoundMacroStep, ComputerUseError> {
        self.validate_params(params)?;
        current_page.ensure_safe_to_act()?;

        if let Some(url) = &current_page.url {
            if !url.starts_with(&self.allowed_origin_prefix) && url != "about:blank" {
                return Err(ComputerUseError::DistillationError(format!(
                    "page URL {url:?} violates playbook origin confinement {:?}",
                    self.allowed_origin_prefix
                )));
            }
        }

        let step = self.steps.get(step_index).ok_or_else(|| {
            ComputerUseError::DistillationError(format!("step index {step_index} out of bounds"))
        })?;

        for pre in &step.preconditions {
            pre.evaluate(current_page, params).map_err(|msg| {
                ComputerUseError::DistillationError(format!(
                    "step {:?} precondition failed: {msg}",
                    step.step_name
                ))
            })?;
        }

        let (resolved_mark_id, matched_strategy, bound_payload) = match &step.operation {
            MacroOperation::Navigate { url_template } => {
                let url = interpolate_template(url_template, params)
                    .map_err(ComputerUseError::DistillationError)?;
                if !url.starts_with(&self.allowed_origin_prefix) {
                    return Err(ComputerUseError::DistillationError(format!(
                        "navigate target {url:?} escapes allowed origin {:?}",
                        self.allowed_origin_prefix
                    )));
                }
                (None, None, Some(url))
            }
            MacroOperation::Click { locator } => {
                let (_, mark_id, strat) = locator.resolve(current_page).ok_or_else(|| {
                    ComputerUseError::DistillationError(format!(
                        "step {:?} could not resolve target element",
                        step.step_name
                    ))
                })?;
                (mark_id, Some(strat.to_owned()), None)
            }
            MacroOperation::Fill {
                locator,
                value_template,
                ..
            } => {
                let (_, mark_id, strat) = locator.resolve(current_page).ok_or_else(|| {
                    ComputerUseError::DistillationError(format!(
                        "step {:?} could not resolve input element",
                        step.step_name
                    ))
                })?;
                let val = interpolate_template(value_template, params)
                    .map_err(ComputerUseError::DistillationError)?;
                (mark_id, Some(strat.to_owned()), Some(val))
            }
            MacroOperation::SelectOption {
                locator,
                option_value_template,
            } => {
                let (_, mark_id, strat) = locator.resolve(current_page).ok_or_else(|| {
                    ComputerUseError::DistillationError(format!(
                        "step {:?} could not resolve select element",
                        step.step_name
                    ))
                })?;
                let opt = interpolate_template(option_value_template, params)
                    .map_err(ComputerUseError::DistillationError)?;
                (mark_id, Some(strat.to_owned()), Some(opt))
            }
            MacroOperation::AssertOnly => (None, None, None),
        };

        Ok(BoundMacroStep {
            step_index,
            step_name: step.step_name.clone(),
            resolved_mark_id,
            matched_strategy,
            bound_payload,
        })
    }

    /// Verify postconditions for `step_index` against `post_action_page`.
    pub fn verify_postconditions(
        &self,
        step_index: usize,
        post_action_page: &DistilledPage,
        params: &BTreeMap<String, String>,
    ) -> Result<(), ComputerUseError> {
        post_action_page.ensure_safe_to_act()?;
        let step = self.steps.get(step_index).ok_or_else(|| {
            ComputerUseError::DistillationError(format!("step index {step_index} out of bounds"))
        })?;
        for post in &step.postconditions {
            post.evaluate(post_action_page, params).map_err(|msg| {
                ComputerUseError::DistillationError(format!(
                    "step {:?} postcondition failed: {msg}",
                    step.step_name
                ))
            })?;
        }
        Ok(())
    }
}

/// Recorder building a [`WebPlaybook`] from live [`DistilledPage`] Set-of-Marks actions.
#[derive(Debug, Clone)]
pub struct MacroRecorder {
    playbook: WebPlaybook,
}

impl MacroRecorder {
    pub fn new(name: impl Into<String>, allowed_origin_prefix: impl Into<String>) -> Self {
        Self {
            playbook: WebPlaybook {
                name: name.into(),
                allowed_origin_prefix: allowed_origin_prefix.into(),
                required_params: Vec::new(),
                steps: Vec::new(),
            },
        }
    }

    pub fn declare_param(&mut self, param_name: impl Into<String>) {
        let p = param_name.into();
        if !self.playbook.required_params.contains(&p) {
            self.playbook.required_params.push(p);
        }
    }

    pub fn record_fill_mark(
        &mut self,
        step_name: impl Into<String>,
        page: &DistilledPage,
        mark_id: u32,
        value_template: impl Into<String>,
        submit_enter: bool,
    ) -> Result<(), ComputerUseError> {
        let mark = page
            .som
            .get_mark(mark_id)
            .ok_or(ComputerUseError::UnknownMarkId(mark_id))?;
        self.playbook.steps.push(MacroStep {
            step_name: step_name.into(),
            preconditions: Vec::new(),
            operation: MacroOperation::Fill {
                locator: ResilientLocator::from_mark(mark),
                value_template: value_template.into(),
                submit_enter,
            },
            postconditions: Vec::new(),
        });
        Ok(())
    }

    pub fn record_click_mark(
        &mut self,
        step_name: impl Into<String>,
        page: &DistilledPage,
        mark_id: u32,
        postconditions: Vec<StepCondition>,
    ) -> Result<(), ComputerUseError> {
        let mark = page
            .som
            .get_mark(mark_id)
            .ok_or(ComputerUseError::UnknownMarkId(mark_id))?;
        self.playbook.steps.push(MacroStep {
            step_name: step_name.into(),
            preconditions: Vec::new(),
            operation: MacroOperation::Click {
                locator: ResilientLocator::from_mark(mark),
            },
            postconditions,
        });
        Ok(())
    }

    pub fn finish(self) -> WebPlaybook {
        self.playbook
    }
}

/// Interpolate `{{key}}` placeholders inside `template` using `params`.
pub fn interpolate_template(
    template: &str,
    params: &BTreeMap<String, String>,
) -> Result<String, String> {
    if !template.contains("{{") {
        return Ok(template.to_owned());
    }
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(open) = rest.find("{{") {
        out.push_str(&rest[..open]);
        let after_open = &rest[open + 2..];
        let Some(close) = after_open.find("}}") else {
            return Err(format!("unclosed '{{{{' in template {template:?}"));
        };
        let key = after_open[..close].trim();
        let val = params
            .get(key)
            .ok_or_else(|| format!("missing template parameter {{{{{key}}}}}"))?;
        out.push_str(val);
        rest = &after_open[close + 2..];
    }
    out.push_str(rest);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::computer_use::DomDistiller;

    #[test]
    fn records_and_replays_macro_surviving_css_redesign_via_aria_fallback() {
        let distiller = DomDistiller::default();
        let v1_html = r#"
            <html><body>
              <form>
                <label for="search-box">Query</label>
                <input id="search-box" type="search" />
                <button id="go-btn" type="submit">Run Search</button>
              </form>
            </body></html>
        "#;
        let v1_page = distiller.distill_html(v1_html, Some("https://docs.example/search"));

        let mut recorder = MacroRecorder::new("doc_search", "https://docs.example");
        recorder.declare_param("topic");
        recorder
            .record_fill_mark("enter_query", &v1_page, 1, "{{topic}}", false)
            .unwrap();
        recorder
            .record_click_mark(
                "submit_search",
                &v1_page,
                2,
                vec![StepCondition::PageContainsText {
                    substring: "Results for {{topic}}".to_owned(),
                }],
            )
            .unwrap();
        let playbook = recorder.finish();

        // Site redesign changes `#search-box` and `#go-btn` IDs, keeping ARIA labels!
        let v2_html = r#"
            <html><body>
              <div>
                <input aria-label="Query" type="search" />
                <button class="new-btn">Run Search</button>
              </div>
            </body></html>
        "#;
        let v2_page = distiller.distill_html(v2_html, Some("https://docs.example/search"));
        let mut params = BTreeMap::new();
        params.insert("topic".to_owned(), "async traits".to_owned());

        let step0 = playbook.bind_step(0, &v2_page, &params).unwrap();
        assert_eq!(step0.resolved_mark_id, Some(1));
        assert_eq!(step0.matched_strategy.as_deref(), Some("aria_role_and_name"));
        assert_eq!(step0.bound_payload.as_deref(), Some("async traits"));

        let results_page = distiller.distill_html(
            "<html><body><h1>Results for async traits</h1></body></html>",
            Some("https://docs.example/search?q=async+traits"),
        );
        assert!(playbook.verify_postconditions(1, &results_page, &params).is_ok());
    }
}

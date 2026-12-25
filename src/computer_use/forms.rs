//! HTML5 Form State Inspector, Constraint Validator, and Sensitive Field Redactor.
//!
//! Extracts structured [`FormSnapshot`] models for `<form>` elements as well as form-associated
//! (`form="id"`) and SPA orphan control clusters. Automatically classifies sensitive fields
//! (passwords, payment cards, OTP codes, tokens, government IDs), redacts secret values by
//! default, checks HTML5 client-side validation constraints, and previews submission payloads.

use std::collections::{BTreeMap, HashMap, HashSet};

use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::computer_use::a11y::{
    compute_accessible_name, index_explicit_labels, infer_aria_role,
};
use crate::computer_use::dom::{DomArena, ElementData, NodeId};
use crate::computer_use::selectors::SelectorGenerator;

/// Normalized HTML5 form control type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FieldKind {
    Text,
    Email,
    Password,
    Number,
    Tel,
    Url,
    Search,
    Date,
    Time,
    DateTimeLocal,
    Month,
    Week,
    Checkbox,
    Radio,
    SelectOne,
    SelectMultiple,
    Textarea,
    File,
    Range,
    Color,
    Hidden,
    SubmitButton,
    ResetButton,
    ActionButton,
}

impl FieldKind {
    pub fn is_submittable_data_field(self) -> bool {
        !matches!(
            self,
            Self::SubmitButton | Self::ResetButton | Self::ActionButton
        )
    }
}

/// Sensitivity classification controlling redaction and confirmation policies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SensitivityClass {
    Normal,
    PersonalContact,
    OneTimeCode,
    SecretCredential,
    PaymentCard,
    GovernmentId,
}

impl SensitivityClass {
    pub fn requires_redaction(self) -> bool {
        matches!(
            self,
            Self::OneTimeCode
                | Self::SecretCredential
                | Self::PaymentCard
                | Self::GovernmentId
        )
    }
}

/// Single `<option>` choice inside a `<select>` or `<datalist>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelectOption {
    pub value: String,
    pub label: String,
    pub selected: bool,
    pub disabled: bool,
}

/// Declarative HTML5 validation constraints extracted from a form control.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct FieldConstraint {
    pub required: bool,
    pub min_length: Option<usize>,
    pub max_length: Option<usize>,
    pub min_value: Option<f64>,
    pub max_value: Option<f64>,
    pub step: Option<f64>,
    pub pattern: Option<String>,
    pub accept_mime: Option<String>,
}

/// Distilled state of an individual form control.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FormField {
    pub field_index: usize,
    pub dom_node: NodeId,
    pub mark_id: Option<u32>,
    pub tag: String,
    pub kind: FieldKind,
    pub name: Option<String>,
    pub id: Option<String>,
    pub label: String,
    pub value: String,
    pub is_redacted: bool,
    pub checked: Option<bool>,
    pub disabled: bool,
    pub readonly: bool,
    pub placeholder: Option<String>,
    pub autocomplete: Option<String>,
    pub sensitivity: SensitivityClass,
    pub constraints: FieldConstraint,
    pub options: Vec<SelectOption>,
    pub css_selector: String,
}

/// Categorized client-side validation failure detected prior to submission.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ValidationIssueKind {
    MissingRequired,
    MissingRadioGroupSelection,
    TooShort,
    TooLong,
    BelowMinValue,
    AboveMaxValue,
    InvalidNumber,
    InvalidEmailFormat,
    InvalidUrlFormat,
    PatternMismatch,
}

/// Specific validation defect on a field in a [`FormSnapshot`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FormValidationIssue {
    pub field_index: usize,
    pub field_name: Option<String>,
    pub label: String,
    pub css_selector: String,
    pub kind: ValidationIssueKind,
    pub message: String,
}

/// Snapshot of a `<form>` (or SPA orphan control cluster) and all associated controls.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FormSnapshot {
    pub form_index: usize,
    pub dom_node: Option<NodeId>,
    pub id: Option<String>,
    pub name: Option<String>,
    pub action: Option<String>,
    pub method: String,
    pub enctype: String,
    pub novalidate: bool,
    pub is_orphan_cluster: bool,
    pub fields: Vec<FormField>,
    pub submit_marks: Vec<u32>,
    pub contains_sensitive_fields: bool,
    pub highest_sensitivity: SensitivityClass,
    pub validation_issues: Vec<FormValidationIssue>,
    pub is_ready_to_submit: bool,
}

impl FormSnapshot {
    /// Preview key-value pairs that would be submitted in `application/x-www-form-urlencoded`
    /// or `multipart/form-data`, preserving redaction markers on sensitive fields.
    pub fn submission_preview(&self) -> Vec<(String, String)> {
        let mut pairs = Vec::new();
        for field in &self.fields {
            if field.disabled || !field.kind.is_submittable_data_field() {
                continue;
            }
            let Some(name) = &field.name else {
                continue;
            };
            if name.is_empty() {
                continue;
            }
            match field.kind {
                FieldKind::Checkbox | FieldKind::Radio => {
                    if field.checked == Some(true) {
                        let val = if field.value.is_empty() {
                            "on".to_owned()
                        } else {
                            field.value.clone()
                        };
                        pairs.push((name.clone(), val));
                    }
                }
                FieldKind::SelectMultiple => {
                    for opt in &field.options {
                        if opt.selected && !opt.disabled {
                            pairs.push((name.clone(), opt.value.clone()));
                        }
                    }
                }
                _ => {
                    pairs.push((name.clone(), field.value.clone()));
                }
            }
        }
        pairs
    }

    /// Preview submission payload grouped by field name into JSON-friendly map entries.
    pub fn submission_preview_map(&self) -> BTreeMap<String, Vec<String>> {
        let mut map: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (k, v) in self.submission_preview() {
            map.entry(k).or_default().push(v);
        }
        map
    }
}

/// Configuration for [`FormInspector`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FormInspectorConfig {
    /// Redact secret/payment/OTP values with `[REDACTED:<class>]` (strongly recommended).
    pub redact_sensitive_values: bool,
    /// Collect unparented SPA `<input>`/`<select>`/`<textarea>` controls into a synthetic cluster.
    pub collect_orphan_controls: bool,
    /// Include `<input type="hidden">` controls in snapshots.
    pub include_hidden_inputs: bool,
}

impl Default for FormInspectorConfig {
    fn default() -> Self {
        Self {
            redact_sensitive_values: true,
            collect_orphan_controls: true,
            include_hidden_inputs: true,
        }
    }
}

/// Inspector extracting all [`FormSnapshot`]s from a [`DomArena`].
#[derive(Debug, Clone, Default)]
pub struct FormInspector {
    pub config: FormInspectorConfig,
}

impl FormInspector {
    pub fn new(config: FormInspectorConfig) -> Self {
        Self { config }
    }

    pub fn inspect_all(
        &self,
        arena: &DomArena,
        node_to_mark: &HashMap<NodeId, u32>,
    ) -> Vec<FormSnapshot> {
        let label_map = index_explicit_labels(arena);
        let sel_builder = SelectorGenerator::new();
        let form_nodes = arena.elements_by_tag(NodeId::DOCUMENT_ROOT, "form");

        let mut form_id_lookup: HashMap<String, NodeId> = HashMap::new();
        for &fid in &form_nodes {
            if let Some(id) = arena.element(fid).and_then(ElementData::id) {
                form_id_lookup.insert(id.to_owned(), fid);
            }
        }

        let mut claimed_controls: HashSet<NodeId> = HashSet::new();
        let mut snapshots = Vec::new();

        for (form_index, &fid) in form_nodes.iter().enumerate() {
            let Some(form_el) = arena.element(fid) else {
                continue;
            };
            let form_html_id = form_el.id().map(str::to_owned);
            let mut control_nodes = Vec::new();

            // 1. Descendant form controls (unless explicitly overriding `form="other"`)
            for desc in arena.descendants(fid) {
                let Some(el) = arena.element(desc) else {
                    continue;
                };
                if !is_form_control_tag(&el.tag) {
                    continue;
                }
                if let Some(explicit_owner) = el.get_attr("form") {
                    if form_id_lookup.get(explicit_owner).copied() != Some(fid) {
                        continue;
                    }
                }
                claimed_controls.insert(desc);
                control_nodes.push(desc);
            }

            // 2. External controls referencing `form="<this-form-id>"`
            if let Some(ref f_id) = form_html_id {
                for nid in arena.descendants(NodeId::DOCUMENT_ROOT) {
                    if claimed_controls.contains(&nid) {
                        continue;
                    }
                    let Some(el) = arena.element(nid) else {
                        continue;
                    };
                    if is_form_control_tag(&el.tag) && el.get_attr("form") == Some(f_id.as_str()) {
                        claimed_controls.insert(nid);
                        control_nodes.push(nid);
                    }
                }
            }

            let snap = self.build_snapshot(
                arena,
                Some(fid),
                form_index,
                false,
                &control_nodes,
                &label_map,
                &sel_builder,
                node_to_mark,
            );
            snapshots.push(snap);
        }

        // 3. Collect unparented SPA controls if present
        if self.config.collect_orphan_controls {
            let orphans: Vec<NodeId> = arena
                .descendants(arena.body_element().unwrap_or(NodeId::DOCUMENT_ROOT))
                .into_iter()
                .filter(|nid| !claimed_controls.contains(nid))
                .filter(|&nid| {
                    arena
                        .element(nid)
                        .is_some_and(|el| is_form_control_tag(&el.tag))
                })
                .collect();

            // Only emit an orphan cluster if there is at least one data-entry field (not just stray buttons)
            let has_input = orphans.iter().any(|&nid| {
                arena
                    .element(nid)
                    .is_some_and(|el| matches!(el.tag.as_str(), "input" | "select" | "textarea"))
            });
            if has_input {
                let idx = snapshots.len();
                snapshots.push(self.build_snapshot(
                    arena,
                    None,
                    idx,
                    true,
                    &orphans,
                    &label_map,
                    &sel_builder,
                    node_to_mark,
                ));
            }
        }

        snapshots
    }

    #[allow(clippy::too_many_arguments)]
    fn build_snapshot(
        &self,
        arena: &DomArena,
        form_node: Option<NodeId>,
        form_index: usize,
        is_orphan_cluster: bool,
        control_nodes: &[NodeId],
        label_map: &HashMap<String, String>,
        sel_builder: &SelectorGenerator,
        node_to_mark: &HashMap<NodeId, u32>,
    ) -> FormSnapshot {
        let form_el = form_node.and_then(|fid| arena.element(fid));
        let id = form_el.and_then(ElementData::id).map(str::to_owned);
        let name = form_el
            .and_then(|e| e.get_attr("name"))
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let action = form_el
            .and_then(|e| e.get_attr("action"))
            .map(str::to_owned);
        let method = form_el
            .and_then(|e| e.get_attr("method"))
            .unwrap_or("get")
            .to_ascii_uppercase();
        let enctype = form_el
            .and_then(|e| e.get_attr("enctype"))
            .unwrap_or("application/x-www-form-urlencoded")
            .to_ascii_lowercase();
        let novalidate = form_el.is_some_and(|e| e.has_attr("novalidate"));

        let mut fields = Vec::new();
        let mut submit_marks = Vec::new();
        let mut highest_sensitivity = SensitivityClass::Normal;
        // Track raw unredacted values solely during in-memory constraint checks, never stored in FormField!
        let mut raw_values_for_validation: Vec<String> = Vec::new();

        for &cid in control_nodes {
            let Some(el) = arena.element(cid) else {
                continue;
            };
            let kind = classify_field_kind(el);
            if kind == FieldKind::Hidden && !self.config.include_hidden_inputs {
                continue;
            }

            let mark_id = node_to_mark.get(&cid).copied();
            if kind == FieldKind::SubmitButton {
                if let Some(m) = mark_id {
                    submit_marks.push(m);
                }
            }

            let (role, _) = infer_aria_role(arena, cid, el);
            let label = compute_accessible_name(arena, cid, el, role, label_map, 120);
            let field_name = el
                .get_attr("name")
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let field_id = el.id().map(str::to_owned);
            let autocomplete = el
                .get_attr("autocomplete")
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let placeholder = el
                .get_attr("placeholder")
                .filter(|s| !s.is_empty())
                .map(str::to_owned);

            let sensitivity = classify_sensitivity(
                kind,
                field_name.as_deref(),
                field_id.as_deref(),
                &label,
                autocomplete.as_deref(),
                placeholder.as_deref(),
            );
            if sensitivity > highest_sensitivity {
                highest_sensitivity = sensitivity;
            }

            let (raw_value, options) = extract_raw_field_value_and_options(arena, cid, el, kind);
            let should_redact = self.config.redact_sensitive_values
                && sensitivity.requires_redaction()
                && !raw_value.is_empty();
            let stored_value = if should_redact {
                format!("[REDACTED:{:?}]", sensitivity)
            } else {
                raw_value.clone()
            };

            let checked = matches!(kind, FieldKind::Checkbox | FieldKind::Radio)
                .then(|| el.has_attr("checked"));
            let disabled = is_field_disabled(arena, cid, el);
            let readonly = el.has_attr("readonly");
            let constraints = extract_constraints(el);
            let css_selector = sel_builder
                .generate(arena, cid)
                .map_or_else(|| el.tag.clone(), |b| b.primary_css);

            let field_index = fields.len();
            raw_values_for_validation.push(raw_value);
            fields.push(FormField {
                field_index,
                dom_node: cid,
                mark_id,
                tag: el.tag.clone(),
                kind,
                name: field_name,
                id: field_id,
                label,
                value: stored_value,
                is_redacted: should_redact,
                checked,
                disabled,
                readonly,
                placeholder,
                autocomplete,
                sensitivity,
                constraints,
                options,
                css_selector,
            });
        }

        let validation_issues = if novalidate {
            Vec::new()
        } else {
            validate_form_fields(&fields, &raw_values_for_validation)
        };
        let is_ready_to_submit = validation_issues.is_empty();
        let contains_sensitive_fields = highest_sensitivity.requires_redaction();

        FormSnapshot {
            form_index,
            dom_node: form_node,
            id,
            name,
            action,
            method,
            enctype,
            novalidate,
            is_orphan_cluster,
            fields,
            submit_marks,
            contains_sensitive_fields,
            highest_sensitivity,
            validation_issues,
            is_ready_to_submit,
        }
    }
}

fn is_form_control_tag(tag: &str) -> bool {
    matches!(tag, "input" | "select" | "textarea" | "button")
}

fn is_field_disabled(arena: &DomArena, nid: NodeId, el: &ElementData) -> bool {
    if el.has_attr("disabled") {
        return true;
    }
    arena.ancestors(nid).into_iter().any(|aid| {
        arena
            .element(aid)
            .is_some_and(|ae| ae.tag == "fieldset" && ae.has_attr("disabled"))
    })
}

fn classify_field_kind(el: &ElementData) -> FieldKind {
    match el.tag.as_str() {
        "textarea" => FieldKind::Textarea,
        "select" => {
            if el.has_attr("multiple") {
                FieldKind::SelectMultiple
            } else {
                FieldKind::SelectOne
            }
        }
        "button" => match el
            .get_attr("type")
            .unwrap_or("submit")
            .to_ascii_lowercase()
            .as_str()
        {
            "reset" => FieldKind::ResetButton,
            "button" => FieldKind::ActionButton,
            _ => FieldKind::SubmitButton,
        },
        "input" => match el
            .get_attr("type")
            .unwrap_or("text")
            .to_ascii_lowercase()
            .as_str()
        {
            "email" => FieldKind::Email,
            "password" => FieldKind::Password,
            "number" => FieldKind::Number,
            "tel" => FieldKind::Tel,
            "url" => FieldKind::Url,
            "search" => FieldKind::Search,
            "date" => FieldKind::Date,
            "time" => FieldKind::Time,
            "datetime-local" => FieldKind::DateTimeLocal,
            "month" => FieldKind::Month,
            "week" => FieldKind::Week,
            "checkbox" => FieldKind::Checkbox,
            "radio" => FieldKind::Radio,
            "file" => FieldKind::File,
            "range" => FieldKind::Range,
            "color" => FieldKind::Color,
            "hidden" => FieldKind::Hidden,
            "submit" | "image" => FieldKind::SubmitButton,
            "reset" => FieldKind::ResetButton,
            "button" => FieldKind::ActionButton,
            _ => FieldKind::Text,
        },
        _ => FieldKind::Text,
    }
}

fn classify_sensitivity(
    kind: FieldKind,
    name: Option<&str>,
    id: Option<&str>,
    label: &str,
    autocomplete: Option<&str>,
    placeholder: Option<&str>,
) -> SensitivityClass {
    if kind == FieldKind::Password {
        return SensitivityClass::SecretCredential;
    }

    let ac = autocomplete.unwrap_or("").to_ascii_lowercase();
    if ac.contains("cc-number")
        || ac.contains("cc-csc")
        || ac.contains("cc-exp")
        || ac.contains("cc-name")
    {
        return SensitivityClass::PaymentCard;
    }
    if ac.contains("one-time-code") {
        return SensitivityClass::OneTimeCode;
    }
    if ac.contains("current-password") || ac.contains("new-password") {
        return SensitivityClass::SecretCredential;
    }

    let bag = format!(
        "{} {} {} {}",
        name.unwrap_or(""),
        id.unwrap_or(""),
        label,
        placeholder.unwrap_or("")
    )
    .to_ascii_lowercase();

    if ["card_number", "cardnumber", "credit card", "cvv", "cvc", "iban", "routing_number"]
        .iter()
        .any(|k| bag.contains(k))
    {
        return SensitivityClass::PaymentCard;
    }
    if ["ssn", "social security", "tax_id", "passport_number", "national_id"]
        .iter()
        .any(|k| bag.contains(k))
    {
        return SensitivityClass::GovernmentId;
    }
    if ["api_key", "apikey", "secret_key", "access_token", "private_key", "passwd", "password"]
        .iter()
        .any(|k| bag.contains(k))
    {
        return SensitivityClass::SecretCredential;
    }
    if ["otp", "2fa", "totp", "verification code", "security code"]
        .iter()
        .any(|k| bag.contains(k))
    {
        return SensitivityClass::OneTimeCode;
    }
    if matches!(kind, FieldKind::Email | FieldKind::Tel)
        || ["email", "phone", "mobile"].iter().any(|k| bag.contains(k))
    {
        return SensitivityClass::PersonalContact;
    }

    SensitivityClass::Normal
}

fn extract_raw_field_value_and_options(
    arena: &DomArena,
    nid: NodeId,
    el: &ElementData,
    kind: FieldKind,
) -> (String, Vec<SelectOption>) {
    match kind {
        FieldKind::Textarea => (arena.inner_text_raw(nid), Vec::new()),
        FieldKind::SelectOne | FieldKind::SelectMultiple => {
            let opt_nodes = arena.elements_by_tag(nid, "option");
            let mut options = Vec::with_capacity(opt_nodes.len());
            for oid in opt_nodes {
                let Some(oel) = arena.element(oid) else {
                    continue;
                };
                let label = arena.normalized_text(oid);
                let value = oel
                    .get_attr("value")
                    .map(str::to_owned)
                    .unwrap_or_else(|| label.clone());
                options.push(SelectOption {
                    value,
                    label,
                    selected: oel.has_attr("selected"),
                    disabled: oel.has_attr("disabled"),
                });
            }
            // HTML5 default: single-select without explicit `selected` defaults to first enabled option
            if kind == FieldKind::SelectOne
                && !options.iter().any(|o| o.selected)
                && el.get_attr("size").and_then(|s| s.parse::<u32>().ok()).unwrap_or(1) <= 1
            {
                if let Some(first_enabled) = options.iter_mut().find(|o| !o.disabled) {
                    first_enabled.selected = true;
                }
            }
            let current_val = options
                .iter()
                .filter(|o| o.selected)
                .map(|o| o.value.as_str())
                .collect::<Vec<_>>()
                .join(",");
            (current_val, options)
        }
        _ => (el.get_attr("value").unwrap_or("").to_owned(), Vec::new()),
    }
}

fn extract_constraints(el: &ElementData) -> FieldConstraint {
    FieldConstraint {
        required: el.has_attr("required")
            || el
                .get_attr("aria-required")
                .is_some_and(|v| v.eq_ignore_ascii_case("true")),
        min_length: el
            .get_attr("minlength")
            .and_then(|v| v.parse::<usize>().ok()),
        max_length: el
            .get_attr("maxlength")
            .and_then(|v| v.parse::<usize>().ok()),
        min_value: el.get_attr("min").and_then(|v| v.parse::<f64>().ok()),
        max_value: el.get_attr("max").and_then(|v| v.parse::<f64>().ok()),
        step: el.get_attr("step").and_then(|v| v.parse::<f64>().ok()),
        pattern: el
            .get_attr("pattern")
            .filter(|p| !p.is_empty())
            .map(str::to_owned),
        accept_mime: el
            .get_attr("accept")
            .filter(|a| !a.is_empty())
            .map(str::to_owned),
    }
}

fn validate_form_fields(fields: &[FormField], raw_values: &[String]) -> Vec<FormValidationIssue> {
    let mut issues = Vec::new();
    let mut checked_radio_groups: HashSet<String> = HashSet::new();
    let mut required_radio_groups: BTreeMap<String, usize> = BTreeMap::new();

    for (idx, field) in fields.iter().enumerate() {
        if field.disabled || field.readonly || !field.kind.is_submittable_data_field() {
            continue;
        }
        let raw = raw_values.get(idx).map_or("", String::as_str);

        if field.kind == FieldKind::Radio {
            if let Some(group_name) = &field.name {
                if field.checked == Some(true) {
                    checked_radio_groups.insert(group_name.clone());
                }
                if field.constraints.required {
                    required_radio_groups
                        .entry(group_name.clone())
                        .or_insert(idx);
                }
            }
            continue;
        }

        if field.kind == FieldKind::Checkbox {
            if field.constraints.required && field.checked != Some(true) {
                issues.push(make_issue(
                    field,
                    ValidationIssueKind::MissingRequired,
                    "Required checkbox must be checked",
                ));
            }
            continue;
        }

        if field.constraints.required && raw.trim().is_empty() {
            issues.push(make_issue(
                field,
                ValidationIssueKind::MissingRequired,
                "Required field is empty",
            ));
            continue;
        }

        if raw.is_empty() {
            continue;
        }

        let char_len = raw.chars().count();
        if let Some(min_len) = field.constraints.min_length {
            if char_len < min_len {
                issues.push(make_issue(
                    field,
                    ValidationIssueKind::TooShort,
                    format!("Length {char_len} is shorter than minlength={min_len}"),
                ));
            }
        }
        if let Some(max_len) = field.constraints.max_length {
            if char_len > max_len {
                issues.push(make_issue(
                    field,
                    ValidationIssueKind::TooLong,
                    format!("Length {char_len} exceeds maxlength={max_len}"),
                ));
            }
        }

        if field.kind == FieldKind::Email && !looks_like_valid_email(raw) {
            issues.push(make_issue(
                field,
                ValidationIssueKind::InvalidEmailFormat,
                "Value is not a valid email address",
            ));
        }

        if field.kind == FieldKind::Url
            && !(raw.starts_with("https://") || raw.starts_with("http://"))
        {
            issues.push(make_issue(
                field,
                ValidationIssueKind::InvalidUrlFormat,
                "URL field must start with http:// or https://",
            ));
        }

        if matches!(field.kind, FieldKind::Number | FieldKind::Range) {
            match raw.trim().parse::<f64>() {
                Ok(num) => {
                    if let Some(min_v) = field.constraints.min_value {
                        if num < min_v {
                            issues.push(make_issue(
                                field,
                                ValidationIssueKind::BelowMinValue,
                                format!("Value {num} is below min={min_v}"),
                            ));
                        }
                    }
                    if let Some(max_v) = field.constraints.max_value {
                        if num > max_v {
                            issues.push(make_issue(
                                field,
                                ValidationIssueKind::AboveMaxValue,
                                format!("Value {num} exceeds max={max_v}"),
                            ));
                        }
                    }
                }
                Err(_) => {
                    issues.push(make_issue(
                        field,
                        ValidationIssueKind::InvalidNumber,
                        "Numeric field contains non-numeric text",
                    ));
                }
            }
        }

        if let Some(pat) = &field.constraints.pattern {
            let anchored = format!("^(?:{pat})$");
            if let Ok(re) = Regex::new(&anchored) {
                if !re.is_match(raw) {
                    issues.push(make_issue(
                        field,
                        ValidationIssueKind::PatternMismatch,
                        format!("Value does not match pattern {pat:?}"),
                    ));
                }
            }
        }
    }

    for (group_name, first_idx) in required_radio_groups {
        if !checked_radio_groups.contains(&group_name) {
            let field = &fields[first_idx];
            issues.push(make_issue(
                field,
                ValidationIssueKind::MissingRadioGroupSelection,
                format!("Required radio group {group_name:?} has no selected option"),
            ));
        }
    }

    issues
}

fn make_issue(
    field: &FormField,
    kind: ValidationIssueKind,
    message: impl Into<String>,
) -> FormValidationIssue {
    FormValidationIssue {
        field_index: field.field_index,
        field_name: field.name.clone(),
        label: field.label.clone(),
        css_selector: field.css_selector.clone(),
        kind,
        message: message.into(),
    }
}

fn looks_like_valid_email(raw: &str) -> bool {
    let trimmed = raw.trim();
    let Some((local, domain)) = trimmed.split_once('@') else {
        return false;
    };
    !local.is_empty()
        && !domain.is_empty()
        && domain.contains('.')
        && !domain.starts_with('.')
        && !domain.ends_with('.')
        && !trimmed.chars().any(char::is_whitespace)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_secrets_and_validates_html5_constraints() {
        let html = r#"
            <form id="login" action="/session" method="post">
              <label for="u">Work Email</label>
              <input id="u" name="email" type="email" value="not-an-email" required />
              <label for="p">Password</label>
              <input id="p" name="password" type="password" value="super-secret-123" minlength="8" required />
              <input id="zip" name="postal" type="text" pattern="[0-9]{5}" value="12A45" />
              <button type="submit">Sign In</button>
            </form>
        "#;
        let dom = DomArena::parse(html);
        let inspector = FormInspector::default();
        let snaps = inspector.inspect_all(&dom, &HashMap::new());

        assert_eq!(snaps.len(), 1);
        let form = &snaps[0];
        assert_eq!(form.method, "POST");
        assert!(form.contains_sensitive_fields);
        assert_eq!(form.highest_sensitivity, SensitivityClass::SecretCredential);

        // Password value MUST be redacted in snapshot and submission preview
        let pw_field = &form.fields[1];
        assert!(pw_field.is_redacted);
        assert!(!pw_field.value.contains("super-secret"));
        assert!(pw_field.value.starts_with("[REDACTED:"));

        // Email format + zip pattern defects caught, while 16-char password passes minlength=8
        assert!(!form.is_ready_to_submit);
        assert_eq!(form.validation_issues.len(), 2);
        assert_eq!(
            form.validation_issues[0].kind,
            ValidationIssueKind::InvalidEmailFormat
        );
        assert_eq!(
            form.validation_issues[1].kind,
            ValidationIssueKind::PatternMismatch
        );
    }
}

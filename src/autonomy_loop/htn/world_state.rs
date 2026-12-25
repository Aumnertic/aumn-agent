use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::autonomy_loop::{AutonomyError, AutonomyResult};

/// Canonical key naming a symbolic predicate or typed fluent in the planner's world model.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct FluentKey(String);

impl FluentKey {
    pub fn new(raw: impl Into<String>) -> Self {
        Self(raw.into().trim().to_string())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn namespace(&self) -> Option<&str> {
        self.0.split_once('.').map(|(ns, _)| ns)
    }
}

impl From<&str> for FluentKey {
    fn from(value: &str) -> Self {
        Self::new(value)
    }
}

impl From<String> for FluentKey {
    fn from(value: String) -> Self {
        Self::new(value)
    }
}

impl fmt::Display for FluentKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Strongly typed value stored in a world-state fluent slot.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum StateValue {
    Bool(bool),
    Int(i64),
    Float(f64),
    Text(String),
    StringSet(BTreeSet<String>),
}

impl StateValue {
    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(v) => Some(*v),
            _ => None,
        }
    }

    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Self::Int(v) => Some(*v as f64),
            Self::Float(v) => Some(*v),
            _ => None,
        }
    }

    pub fn as_int(&self) -> Option<i64> {
        match self {
            Self::Int(v) => Some(*v),
            _ => None,
        }
    }

    pub fn as_text(&self) -> Option<&str> {
        match self {
            Self::Text(v) => Some(v.as_str()),
            _ => None,
        }
    }

    pub fn as_set(&self) -> Option<&BTreeSet<String>> {
        match self {
            Self::StringSet(v) => Some(v),
            _ => None,
        }
    }

    pub fn is_truthy(&self) -> bool {
        match self {
            Self::Bool(b) => *b,
            Self::Int(n) => *n != 0,
            Self::Float(x) => x.abs() > f64::EPSILON,
            Self::Text(s) => !s.is_empty(),
            Self::StringSet(set) => !set.is_empty(),
        }
    }

    pub fn canonical_repr(&self) -> String {
        match self {
            Self::Bool(v) => format!("bool:{v}"),
            Self::Int(v) => format!("int:{v}"),
            Self::Float(v) => {
                let normalized = if *v == 0.0 { 0.0 } else { *v };
                format!("float:{normalized:.8}")
            }
            Self::Text(v) => format!("text:{v}"),
            Self::StringSet(items) => {
                let joined: Vec<&str> = items.iter().map(String::as_str).collect();
                format!("set:[{}]", joined.join(","))
            }
        }
    }
}

impl fmt::Display for StateValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Bool(v) => write!(f, "{v}"),
            Self::Int(v) => write!(f, "{v}"),
            Self::Float(v) => write!(f, "{v:.4}"),
            Self::Text(v) => write!(f, "\"{v}\""),
            Self::StringSet(set) => {
                let items: Vec<&str> = set.iter().map(String::as_str).collect();
                write!(f, "{{{}}}", items.join(", "))
            }
        }
    }
}

impl From<bool> for StateValue {
    fn from(value: bool) -> Self {
        Self::Bool(value)
    }
}

impl From<i64> for StateValue {
    fn from(value: i64) -> Self {
        Self::Int(value)
    }
}

impl From<f64> for StateValue {
    fn from(value: f64) -> Self {
        Self::Float(value)
    }
}

impl From<&str> for StateValue {
    fn from(value: &str) -> Self {
        Self::Text(value.to_string())
    }
}

impl From<String> for StateValue {
    fn from(value: String) -> Self {
        Self::Text(value)
    }
}

/// Variable binding map used during HTN unification and parameter substitution.
/// Variable names are stored without a leading `?` sigil (e.g., `"target_branch"`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VariableBindings {
    entries: BTreeMap<String, String>,
}

impl VariableBindings {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn normalize_var_name(raw: &str) -> &str {
        raw.strip_prefix('?').unwrap_or(raw)
    }

    pub fn bind(&mut self, var: impl AsRef<str>, value: impl Into<String>) -> bool {
        let key = Self::normalize_var_name(var.as_ref()).to_string();
        let val = value.into();
        match self.entries.get(&key) {
            Some(existing) => existing == &val,
            None => {
                self.entries.insert(key, val);
                true
            }
        }
    }

    pub fn overwrite(&mut self, var: impl AsRef<str>, value: impl Into<String>) {
        let key = Self::normalize_var_name(var.as_ref()).to_string();
        self.entries.insert(key, value.into());
    }

    pub fn get(&self, var: &str) -> Option<&str> {
        let key = Self::normalize_var_name(var);
        self.entries.get(key).map(String::as_str)
    }

    pub fn contains(&self, var: &str) -> bool {
        self.get(var).is_some()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.entries
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
    }

    /// Merge another binding table consistently. Returns `None` on conflicting ground assignments.
    pub fn unify_with(&self, other: &Self) -> Option<Self> {
        let mut merged = self.clone();
        for (k, v) in &other.entries {
            if !merged.bind(k, v.clone()) {
                return None;
            }
        }
        Some(merged)
    }

    /// Interpolates `?var` or `${var}` placeholders inside template strings (such as fluent keys).
    pub fn substitute_template(&self, template: &str) -> AutonomyResult<String> {
        let mut output = String::with_capacity(template.len());
        let chars: Vec<char> = template.chars().collect();
        let mut idx = 0;

        while idx < chars.len() {
            if chars[idx] == '$' && idx + 1 < chars.len() && chars[idx + 1] == '{' {
                let start = idx + 2;
                let mut end = start;
                while end < chars.len() && chars[end] != '}' {
                    end += 1;
                }
                if end < chars.len() {
                    let var_name: String = chars[start..end].iter().collect();
                    let val = self.get(&var_name).ok_or_else(|| {
                        AutonomyError::UnboundVariable {
                            variable: var_name,
                            context: template.to_string(),
                        }
                    })?;
                    output.push_str(val);
                    idx = end + 1;
                    continue;
                }
            } else if chars[idx] == '?'
                && idx + 1 < chars.len()
                && (chars[idx + 1].is_ascii_alphabetic() || chars[idx + 1] == '_')
            {
                let start = idx + 1;
                let mut end = start;
                while end < chars.len()
                    && (chars[end].is_ascii_alphanumeric() || chars[end] == '_')
                {
                    end += 1;
                }
                let var_name: String = chars[start..end].iter().collect();
                let val =
                    self.get(&var_name)
                        .ok_or_else(|| AutonomyError::UnboundVariable {
                            variable: var_name,
                            context: template.to_string(),
                        })?;
                output.push_str(val);
                idx = end;
                continue;
            }
            output.push(chars[idx]);
            idx += 1;
        }
        Ok(output)
    }
}

/// Immutable point-in-time checkpoint of a `WorldState`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StateSnapshot {
    pub revision: u64,
    pub label: String,
    pub fingerprint: String,
    pub fluents: BTreeMap<FluentKey, StateValue>,
}

/// Structured diff between two world states for causal auditing and discrepancy analysis.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct StateDiff {
    pub added: BTreeMap<FluentKey, StateValue>,
    pub modified: BTreeMap<FluentKey, (StateValue, StateValue)>,
    pub removed: BTreeMap<FluentKey, StateValue>,
}

impl StateDiff {
    pub fn is_empty(&self) -> bool {
        self.added.is_empty() && self.modified.is_empty() && self.removed.is_empty()
    }

    pub fn changed_keys(&self) -> BTreeSet<FluentKey> {
        let mut keys = BTreeSet::new();
        keys.extend(self.added.keys().cloned());
        keys.extend(self.modified.keys().cloned());
        keys.extend(self.removed.keys().cloned());
        keys
    }

    pub fn total_changes(&self) -> usize {
        self.added.len() + self.modified.len() + self.removed.len()
    }
}

/// Mutable symbolic and numeric world model maintained by the HTN planner and replanner.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorldState {
    revision: u64,
    fluents: BTreeMap<FluentKey, StateValue>,
    checkpoints: Vec<StateSnapshot>,
    max_checkpoints: usize,
}

impl Default for WorldState {
    fn default() -> Self {
        Self::new()
    }
}

impl WorldState {
    pub fn new() -> Self {
        Self {
            revision: 0,
            fluents: BTreeMap::new(),
            checkpoints: Vec::new(),
            max_checkpoints: 64,
        }
    }

    pub fn with_checkpoint_cap(mut self, max_checkpoints: usize) -> Self {
        self.max_checkpoints = max_checkpoints.max(1);
        self
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn len(&self) -> usize {
        self.fluents.len()
    }

    pub fn is_empty(&self) -> bool {
        self.fluents.is_empty()
    }

    pub fn get(&self, key: impl AsRef<str>) -> Option<&StateValue> {
        self.fluents.get(&FluentKey::new(key.as_ref()))
    }

    pub fn get_bool(&self, key: impl AsRef<str>) -> bool {
        self.get(key)
            .and_then(StateValue::as_bool)
            .unwrap_or(false)
    }

    pub fn get_int(&self, key: impl AsRef<str>) -> Option<i64> {
        self.get(key).and_then(StateValue::as_int)
    }

    pub fn get_f64(&self, key: impl AsRef<str>) -> Option<f64> {
        self.get(key).and_then(StateValue::as_f64)
    }

    pub fn get_text(&self, key: impl AsRef<str>) -> Option<&str> {
        self.get(key).and_then(StateValue::as_text)
    }

    pub fn set(&mut self, key: impl Into<FluentKey>, value: impl Into<StateValue>) {
        let fluent_key = key.into();
        let next_val = value.into();
        let changed = self.fluents.get(&fluent_key) != Some(&next_val);
        if changed {
            self.fluents.insert(fluent_key, next_val);
            self.revision += 1;
        }
    }

    pub fn remove(&mut self, key: impl AsRef<str>) -> Option<StateValue> {
        let removed = self.fluents.remove(&FluentKey::new(key.as_ref()));
        if removed.is_some() {
            self.revision += 1;
        }
        removed
    }

    pub fn add_numeric(&mut self, key: impl Into<FluentKey>, delta: f64) {
        let fluent_key = key.into();
        match self.fluents.get(&fluent_key).cloned() {
            Some(StateValue::Int(cur)) if delta.fract() == 0.0 => {
                self.fluents
                    .insert(fluent_key, StateValue::Int(cur + delta as i64));
            }
            Some(StateValue::Int(cur)) => {
                self.fluents
                    .insert(fluent_key, StateValue::Float(cur as f64 + delta));
            }
            Some(StateValue::Float(cur)) => {
                self.fluents
                    .insert(fluent_key, StateValue::Float(cur + delta));
            }
            _ => {
                if delta.fract() == 0.0 {
                    self.fluents
                        .insert(fluent_key, StateValue::Int(delta as i64));
                } else {
                    self.fluents.insert(fluent_key, StateValue::Float(delta));
                }
            }
        }
        self.revision += 1;
    }

    pub fn insert_into_set(&mut self, key: impl Into<FluentKey>, member: impl Into<String>) {
        let fluent_key = key.into();
        let member_str = member.into();
        match self.fluents.get_mut(&fluent_key) {
            Some(StateValue::StringSet(set)) => {
                if set.insert(member_str) {
                    self.revision += 1;
                }
            }
            _ => {
                let mut set = BTreeSet::new();
                set.insert(member_str);
                self.fluents.insert(fluent_key, StateValue::StringSet(set));
                self.revision += 1;
            }
        }
    }

    pub fn remove_from_set(&mut self, key: impl AsRef<str>, member: &str) -> bool {
        let fluent_key = FluentKey::new(key.as_ref());
        if let Some(StateValue::StringSet(set)) = self.fluents.get_mut(&fluent_key)
            && set.remove(member)
        {
            self.revision += 1;
            return true;
        }
        false
    }

    pub fn fluents(&self) -> &BTreeMap<FluentKey, StateValue> {
        &self.fluents
    }

    pub fn keys_in_namespace(&self, namespace: &str) -> Vec<&FluentKey> {
        self.fluents
            .keys()
            .filter(|k| k.namespace() == Some(namespace))
            .collect()
    }

    /// Computes a deterministic SHA-256 hex digest over all sorted fluent keys and values.
    pub fn fingerprint(&self) -> String {
        let mut hasher = Sha256::new();
        for (k, v) in &self.fluents {
            hasher.update(k.as_str().as_bytes());
            hasher.update(b"=");
            hasher.update(v.canonical_repr().as_bytes());
            hasher.update(b";");
        }
        let digest = hasher.finalize();
        let mut hex = String::with_capacity(64);
        for byte in digest {
            use std::fmt::Write as _;
            let _ = write!(&mut hex, "{byte:02x}");
        }
        hex
    }

    /// Captures and stores an internal snapshot for rollback during backtracking or failed steps.
    pub fn checkpoint(&mut self, label: impl Into<String>) -> StateSnapshot {
        let snap = StateSnapshot {
            revision: self.revision,
            label: label.into(),
            fingerprint: self.fingerprint(),
            fluents: self.fluents.clone(),
        };
        if self.checkpoints.len() >= self.max_checkpoints {
            self.checkpoints.remove(0);
        }
        self.checkpoints.push(snap.clone());
        snap
    }

    /// Restores the world state from a previously captured snapshot without discarding history.
    pub fn restore_snapshot(&mut self, snapshot: &StateSnapshot) {
        self.fluents = snapshot.fluents.clone();
        self.revision = self.revision.max(snapshot.revision) + 1;
    }

    /// Rolls back to the most recent internal checkpoint matching `label`, if present.
    pub fn rollback_to_label(&mut self, label: &str) -> bool {
        if let Some(pos) = self.checkpoints.iter().rposition(|c| c.label == label) {
            let snap = self.checkpoints[pos].clone();
            self.checkpoints.truncate(pos);
            self.fluents = snap.fluents;
            self.revision += 1;
            true
        } else {
            false
        }
    }

    /// Computes a forward diff from `self` (baseline) to `other` (target).
    pub fn diff_to(&self, other: &Self) -> StateDiff {
        let mut diff = StateDiff::default();
        for (k, v_new) in &other.fluents {
            match self.fluents.get(k) {
                None => {
                    diff.added.insert(k.clone(), v_new.clone());
                }
                Some(v_old) if v_old != v_new => {
                    diff.modified
                        .insert(k.clone(), (v_old.clone(), v_new.clone()));
                }
                Some(_) => {}
            }
        }
        for (k, v_old) in &self.fluents {
            if !other.fluents.contains_key(k) {
                diff.removed.insert(k.clone(), v_old.clone());
            }
        }
        diff
    }

    /// Merges observed facts and cleared keys from external environment feedback.
    pub fn apply_observations(
        &mut self,
        observed: &BTreeMap<String, StateValue>,
        cleared: &[String],
    ) {
        for key in cleared {
            self.remove(key);
        }
        for (k, v) in observed {
            self.set(FluentKey::new(k), v.clone());
        }
    }

    /// Clones a detached fork without carrying the full checkpoint stack (fast for MCTS/HTN search).
    pub fn fork_lightweight(&self) -> Self {
        Self {
            revision: self.revision,
            fluents: self.fluents.clone(),
            checkpoints: Vec::new(),
            max_checkpoints: 8,
        }
    }
}

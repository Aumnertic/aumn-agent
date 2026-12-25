use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};

use serde::{Deserialize, Serialize};

use super::entity::{AttrValue, EntityError, EntityUid};

/// Node in the entity hierarchy DAG holding attributes, parent memberships, and string tags.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EntityNode {
    pub uid: EntityUid,
    pub attrs: BTreeMap<String, AttrValue>,
    pub parents: BTreeSet<EntityUid>,
    pub tags: BTreeMap<String, AttrValue>,
}

impl EntityNode {
    pub fn new(uid: EntityUid) -> Self {
        Self {
            uid,
            attrs: BTreeMap::new(),
            parents: BTreeSet::new(),
            tags: BTreeMap::new(),
        }
    }

    pub fn with_attr(mut self, key: impl Into<String>, value: AttrValue) -> Self {
        self.attrs.insert(key.into(), value);
        self
    }

    pub fn with_parent(mut self, parent: EntityUid) -> Self {
        self.parents.insert(parent);
        self
    }

    pub fn with_tag(mut self, key: impl Into<String>, value: AttrValue) -> Self {
        self.tags.insert(key.into(), value);
        self
    }

    pub fn get_attr(&self, key: &str) -> Option<&AttrValue> {
        self.attrs.get(key)
    }

    pub fn get_tag(&self, key: &str) -> Option<&AttrValue> {
        self.tags.get(key)
    }
}

/// In-memory DAG store supporting reflexive-transitive `in` hierarchy checks and cycle validation.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EntityHierarchyStore {
    entities: HashMap<EntityUid, EntityNode>,
}

impl EntityHierarchyStore {
    pub fn new() -> Self {
        Self {
            entities: HashMap::new(),
        }
    }

    pub fn len(&self) -> usize {
        self.entities.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entities.is_empty()
    }

    pub fn get(&self, uid: &EntityUid) -> Option<&EntityNode> {
        self.entities.get(uid)
    }

    /// Inserts an entity node after verifying that adding its parent edges introduces no cycle.
    pub fn insert(&mut self, node: EntityNode) -> Result<(), EntityError> {
        if self.entities.contains_key(&node.uid) {
            return Err(EntityError::DuplicateEntity {
                uid: node.uid.to_string(),
            });
        }
        if node.parents.contains(&node.uid) {
            return Err(EntityError::HierarchyCycle {
                uid: node.uid.to_string(),
            });
        }
        for parent in &node.parents {
            if self.is_in_hierarchy(parent, &node.uid) && parent != &node.uid {
                return Err(EntityError::HierarchyCycle {
                    uid: node.uid.to_string(),
                });
            }
        }
        self.entities.insert(node.uid.clone(), node);
        Ok(())
    }

    /// Upserts an entity node while preserving DAG acyclicity.
    pub fn upsert(&mut self, node: EntityNode) -> Result<(), EntityError> {
        let previous = self.entities.remove(&node.uid);
        match self.insert(node) {
            Ok(()) => Ok(()),
            Err(err) => {
                if let Some(prev) = previous {
                    self.entities.insert(prev.uid.clone(), prev);
                }
                Err(err)
            }
        }
    }

    /// Reflexive-transitive Cedar `child in ancestor` relation.
    pub fn is_in_hierarchy(&self, child: &EntityUid, ancestor: &EntityUid) -> bool {
        if child == ancestor {
            return true;
        }
        let mut visited = HashSet::new();
        let mut queue = VecDeque::new();
        visited.insert(child.clone());
        queue.push_back(child.clone());

        while let Some(current) = queue.pop_front() {
            if let Some(node) = self.entities.get(&current) {
                for parent in &node.parents {
                    if parent == ancestor {
                        return true;
                    }
                    if visited.insert(parent.clone()) {
                        queue.push_back(parent.clone());
                    }
                }
            }
        }
        false
    }

    pub fn is_in_any<'a, I>(&self, child: &EntityUid, ancestors: I) -> bool
    where
        I: IntoIterator<Item = &'a EntityUid>,
    {
        ancestors
            .into_iter()
            .any(|anc| self.is_in_hierarchy(child, anc))
    }

    pub fn ancestors_of(&self, uid: &EntityUid) -> BTreeSet<EntityUid> {
        let mut result = BTreeSet::new();
        let mut queue = VecDeque::new();
        result.insert(uid.clone());
        queue.push_back(uid.clone());
        while let Some(current) = queue.pop_front() {
            if let Some(node) = self.entities.get(&current) {
                for parent in &node.parents {
                    if result.insert(parent.clone()) {
                        queue.push_back(parent.clone());
                    }
                }
            }
        }
        result
    }

    pub fn load_from_json_array(&mut self, json_str: &str) -> Result<usize, EntityError> {
        let parsed: serde_json::Value = serde_json::from_str(json_str)
            .map_err(|e| EntityError::JsonHydration(e.to_string()))?;
        let arr = parsed.as_array().ok_or_else(|| {
            EntityError::JsonHydration("expected top-level JSON array of entities".to_string())
        })?;
        let mut loaded = 0usize;
        for entry in arr {
            let obj = entry.as_object().ok_or_else(|| {
                EntityError::JsonHydration("entity entry must be a JSON object".to_string())
            })?;
            let uid_val = obj.get("uid").ok_or_else(|| {
                EntityError::JsonHydration("entity entry missing `uid` field".to_string())
            })?;
            let uid = parse_uid_json(uid_val)?;
            let mut node = EntityNode::new(uid);

            if let Some(attrs_obj) = obj.get("attrs").and_then(|v| v.as_object()) {
                for (k, v) in attrs_obj {
                    node.attrs.insert(k.clone(), AttrValue::from_json(v)?);
                }
            }
            if let Some(parents_arr) = obj.get("parents").and_then(|v| v.as_array()) {
                for p in parents_arr {
                    node.parents.insert(parse_uid_json(p)?);
                }
            }
            if let Some(tags_obj) = obj.get("tags").and_then(|v| v.as_object()) {
                for (k, v) in tags_obj {
                    node.tags.insert(k.clone(), AttrValue::from_json(v)?);
                }
            }
            self.upsert(node)?;
            loaded += 1;
        }
        Ok(loaded)
    }
}

fn parse_uid_json(val: &serde_json::Value) -> Result<EntityUid, EntityError> {
    if let Some(s) = val.as_str() {
        return EntityUid::parse(s);
    }
    if let Some(obj) = val.as_object() {
        if let Some(inner) = obj.get("__entity") {
            return parse_uid_json(inner);
        }
        let ty = obj.get("type").and_then(|v| v.as_str()).ok_or_else(|| {
            EntityError::JsonHydration("entity UID object missing `type`".to_string())
        })?;
        let id = obj.get("id").and_then(|v| v.as_str()).ok_or_else(|| {
            EntityError::JsonHydration("entity UID object missing `id`".to_string())
        })?;
        return EntityUid::from_parts(ty, id);
    }
    Err(EntityError::JsonHydration(
        "entity UID must be string or `{\"type\": ..., \"id\": ...}`".to_string(),
    ))
}

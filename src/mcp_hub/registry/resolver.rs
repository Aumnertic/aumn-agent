//! Backtracking SemVer Dependency & Constraint Resolver.
//! Computes conflict-free, cycle-checked, topologically ordered installation
//! plans across transitive plugin dependencies with locked-version preference
//! and human-readable incompatibility explanations.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::mcp_hub::registry::manifest::PluginManifest;
use crate::mcp_hub::registry::semver_engine::{SemVer, VersionReq};

/// Strategy guiding candidate ordering during dependency resolution.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResolutionStrategy {
    /// Prefer already-locked versions when they still satisfy all active
    /// constraints (minimizing lockfile churn).
    #[default]
    PreferLocked,
    /// Prefer highest compatible SemVer versions across the catalog.
    UpgradeAll,
}

/// Concrete resolved plugin release inside an installation plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedPluginRelease {
    pub id: String,
    pub version: SemVer,
    pub dependencies: BTreeMap<String, SemVer>,
    pub manifest: PluginManifest,
}

/// Complete conflict-free, topologically sorted resolution output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolutionPlan {
    /// Ordered from leaf dependencies first up to root plugins last.
    pub install_order: Vec<ResolvedPluginRelease>,
    pub backtracks: usize,
}

impl ResolutionPlan {
    pub fn get(&self, plugin_id: &str) -> Option<&ResolvedPluginRelease> {
        self.install_order.iter().find(|p| p.id == plugin_id)
    }
}

/// In-memory marketplace catalog indexing all available releases per plugin ID.
#[derive(Debug, Clone, Default)]
pub struct PluginVersionIndex {
    releases: BTreeMap<String, BTreeMap<SemVer, PluginManifest>>,
}

impl PluginVersionIndex {
    pub fn publish(&mut self, manifest: PluginManifest) {
        self.releases
            .entry(manifest.plugin.id.clone())
            .or_default()
            .insert(manifest.plugin.version.clone(), manifest);
    }

    pub fn available_versions(&self, plugin_id: &str) -> Vec<&PluginManifest> {
        self.releases
            .get(plugin_id)
            .map(|m| m.values().rev().collect())
            .unwrap_or_default()
    }
}

#[derive(Debug, Clone)]
struct RequirementConstraint {
    required_by: String,
    req: VersionReq,
}

/// Resolves `root_requirements` against `catalog`, honoring `locked_pins` when
/// `strategy == PreferLocked` and rejecting dependency cycles.
pub fn resolve_dependencies(
    catalog: &PluginVersionIndex,
    root_requirements: &BTreeMap<String, VersionReq>,
    locked_pins: &BTreeMap<String, SemVer>,
    include_optional: bool,
    strategy: ResolutionStrategy,
    agent_version: Option<&SemVer>,
) -> Result<ResolutionPlan, String> {
    if root_requirements.is_empty() {
        return Ok(ResolutionPlan {
            install_order: Vec::new(),
            backtracks: 0,
        });
    }

    let mut initial_constraints: BTreeMap<String, Vec<RequirementConstraint>> = BTreeMap::new();
    for (pkg, req) in root_requirements {
        initial_constraints
            .entry(pkg.clone())
            .or_default()
            .push(RequirementConstraint {
                required_by: "root".to_owned(),
                req: req.clone(),
            });
    }

    let mut state = BacktrackState {
        catalog,
        locked_pins,
        include_optional,
        strategy,
        agent_version,
        backtracks: 0,
        max_backtracks: 5_000,
        last_conflict: None,
    };

    let selected = state
        .search(BTreeMap::new(), initial_constraints)
        .ok_or_else(|| {
            state
                .last_conflict
                .unwrap_or_else(|| "unsatisfiable plugin dependency graph".to_owned())
        })?;

    let install_order = topological_sort_releases(&selected, include_optional)?;
    Ok(ResolutionPlan {
        install_order,
        backtracks: state.backtracks,
    })
}

struct BacktrackState<'a> {
    catalog: &'a PluginVersionIndex,
    locked_pins: &'a BTreeMap<String, SemVer>,
    include_optional: bool,
    strategy: ResolutionStrategy,
    agent_version: Option<&'a SemVer>,
    backtracks: usize,
    max_backtracks: usize,
    last_conflict: Option<String>,
}

impl<'a> BacktrackState<'a> {
    fn search(
        &mut self,
        chosen: BTreeMap<String, PluginManifest>,
        constraints: BTreeMap<String, Vec<RequirementConstraint>>,
    ) -> Option<BTreeMap<String, PluginManifest>> {
        if self.backtracks > self.max_backtracks {
            self.last_conflict = Some("dependency solver exceeded maximum backtrack budget".into());
            return None;
        }

        // Verify all already-chosen packages still satisfy newly added constraints:
        for (pkg_id, chosen_manifest) in &chosen {
            if let Some(reqs) = constraints.get(pkg_id) {
                for c in reqs {
                    if !c.req.matches(&chosen_manifest.plugin.version) {
                        self.last_conflict = Some(format!(
                            "version conflict on `{pkg_id}`: selected `{}@{}` does not satisfy `{}` required by `{}`",
                            pkg_id,
                            chosen_manifest.plugin.version,
                            c.req.as_str(),
                            c.required_by
                        ));
                        return None;
                    }
                }
            }
        }

        // Pick next undecided package (most-constrained heuristic: fewest matching candidates first!):
        let undecided: Vec<(&String, &Vec<RequirementConstraint>)> = constraints
            .iter()
            .filter(|(pkg, _)| !chosen.contains_key(*pkg))
            .collect();

        if undecided.is_empty() {
            return Some(chosen);
        }

        let mut best_choice: Option<(String, Vec<PluginManifest>)> = None;
        for (pkg_id, reqs) in undecided {
            let candidates = self.matching_candidates(pkg_id, reqs)?;
            if best_choice
                .as_ref()
                .is_none_or(|(_, prev)| candidates.len() < prev.len())
            {
                best_choice = Some((pkg_id.clone(), candidates));
            }
        }

        let (target_pkg, candidates) = best_choice?;
        for cand in candidates {
            let mut next_chosen = chosen.clone();
            let mut next_constraints = constraints.clone();

            for (dep_id, dep_spec) in &cand.dependencies {
                if dep_spec.is_optional() && !self.include_optional {
                    continue;
                }
                next_constraints
                    .entry(dep_id.clone())
                    .or_default()
                    .push(RequirementConstraint {
                        required_by: format!("{}@{}", cand.plugin.id, cand.plugin.version),
                        req: dep_spec.version_req().clone(),
                    });
            }
            next_chosen.insert(target_pkg.clone(), cand);

            if let Some(solution) = self.search(next_chosen, next_constraints) {
                return Some(solution);
            }
            self.backtracks += 1;
        }
        None
    }

    fn matching_candidates(
        &mut self,
        pkg_id: &str,
        reqs: &[RequirementConstraint],
    ) -> Option<Vec<PluginManifest>> {
        let all = self.catalog.available_versions(pkg_id);
        if all.is_empty() {
            let callers: Vec<&str> = reqs.iter().map(|r| r.required_by.as_str()).collect();
            self.last_conflict = Some(format!(
                "package `{pkg_id}` not found in registry (required by {})",
                callers.join(", ")
            ));
            return None;
        }

        let mut compatible: Vec<PluginManifest> = all
            .into_iter()
            .filter(|m| {
                let agent_ok = match (self.agent_version, &m.plugin.min_agent_version) {
                    (Some(av), Some(min_req)) => min_req.matches(av),
                    _ => true,
                };
                agent_ok && reqs.iter().all(|c| c.req.matches(&m.plugin.version))
            })
            .cloned()
            .collect();

        if compatible.is_empty() {
            let summary: Vec<String> = reqs
                .iter()
                .map(|r| format!("`{}` (from `{}`)", r.req.as_str(), r.required_by))
                .collect();
            self.last_conflict = Some(format!(
                "no version of `{pkg_id}` satisfies combined constraints: {}",
                summary.join(" AND ")
            ));
            return None;
        }

        if self.strategy == ResolutionStrategy::PreferLocked
            && let Some(pinned) = self.locked_pins.get(pkg_id)
            && let Some(pos) = compatible.iter().position(|m| &m.plugin.version == pinned)
        {
            let locked_manifest = compatible.remove(pos);
            compatible.insert(0, locked_manifest);
        }

        Some(compatible)
    }
}

fn topological_sort_releases(
    chosen: &BTreeMap<String, PluginManifest>,
    include_optional: bool,
) -> Result<Vec<ResolvedPluginRelease>, String> {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum VisitMark {
        Temporary,
        Permanent,
    }

    fn dfs(
        id: &str,
        chosen: &BTreeMap<String, PluginManifest>,
        include_optional: bool,
        marks: &mut BTreeMap<String, VisitMark>,
        stack: &mut Vec<String>,
        ordered: &mut Vec<ResolvedPluginRelease>,
    ) -> Result<(), String> {
        if let Some(&mark) = marks.get(id) {
            if mark == VisitMark::Permanent {
                return Ok(());
            }
            stack.push(id.to_owned());
            return Err(format!(
                "cyclic dependency detected: {}",
                stack.join(" -> ")
            ));
        }

        let Some(manifest) = chosen.get(id) else {
            return Ok(());
        };
        marks.insert(id.to_owned(), VisitMark::Temporary);
        stack.push(id.to_owned());

        let mut resolved_deps = BTreeMap::new();
        for (dep_id, spec) in &manifest.dependencies {
            if spec.is_optional() && !include_optional {
                continue;
            }
            if let Some(dep_m) = chosen.get(dep_id) {
                resolved_deps.insert(dep_id.clone(), dep_m.plugin.version.clone());
                dfs(dep_id, chosen, include_optional, marks, stack, ordered)?;
            }
        }

        stack.pop();
        marks.insert(id.to_owned(), VisitMark::Permanent);
        ordered.push(ResolvedPluginRelease {
            id: id.to_owned(),
            version: manifest.plugin.version.clone(),
            dependencies: resolved_deps,
            manifest: manifest.clone(),
        });
        Ok(())
    }

    let mut marks = BTreeMap::new();
    let mut stack = Vec::new();
    let mut ordered = Vec::new();
    let keys: BTreeSet<&String> = chosen.keys().collect();
    for id in keys {
        dfs(
            id,
            chosen,
            include_optional,
            &mut marks,
            &mut stack,
            &mut ordered,
        )?;
    }
    Ok(ordered)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp_hub::registry::manifest::{DependencySpec, PluginCapabilities, PluginMetadata};

    fn dummy_manifest(id: &str, ver: &str, deps: &[(&str, &str)]) -> PluginManifest {
        let mut dmap = BTreeMap::new();
        for (k, r) in deps {
            dmap.insert((*k).to_owned(), DependencySpec::Simple(VersionReq::parse(r).unwrap()));
        }
        PluginManifest {
            plugin: PluginMetadata {
                id: id.into(),
                name: id.into(),
                version: SemVer::parse(ver).unwrap(),
                description: String::new(),
                authors: Vec::new(),
                license: None,
                homepage: None,
                min_agent_version: None,
                tags: Vec::new(),
            },
            dependencies: dmap,
            capabilities: PluginCapabilities::default(),
            env: BTreeMap::new(),
            mcp_servers: Vec::new(),
            skills: Vec::new(),
        }
    }

    #[test]
    fn backtracks_across_diamond_conflict_and_produces_topological_order() {
        let mut index = PluginVersionIndex::default();
        // app@2.0.0 requires auth@^2.0, while billing@1.0.0 requires auth@^1.0!
        // Solver must backtrack to app@1.5.0 which accepts auth@^1.0.
        index.publish(dummy_manifest("app", "2.0.0", &[("auth", "^2.0.0")]));
        index.publish(dummy_manifest("app", "1.5.0", &[("auth", "^1.2.0")]));
        index.publish(dummy_manifest("billing", "1.0.0", &[("auth", "^1.0.0")]));
        index.publish(dummy_manifest("auth", "2.0.0", &[]));
        index.publish(dummy_manifest("auth", "1.4.0", &[]));

        let mut root = BTreeMap::new();
        root.insert("app".into(), VersionReq::parse(">=1.0.0").unwrap());
        root.insert("billing".into(), VersionReq::parse("^1.0.0").unwrap());

        let plan = resolve_dependencies(
            &index,
            &root,
            &BTreeMap::new(),
            false,
            ResolutionStrategy::UpgradeAll,
            None,
        )
        .unwrap();

        assert_eq!(plan.get("app").unwrap().version, SemVer::parse("1.5.0").unwrap());
        assert_eq!(plan.get("auth").unwrap().version, SemVer::parse("1.4.0").unwrap());
        // `auth` must be installed before both `app` and `billing`:
        assert_eq!(plan.install_order[0].id, "auth");
        assert!(plan.backtracks >= 1);
    }
}

//! Bounding-Box Spatial Safety Zones and Liang-Barsky Drag Segment Guardrail Geometry.
//!
//! Enforces spatial `Allow`, `ReadOnly`, `RequireConfirmation`, and `Deny` regions in logical
//! desktop space (e.g. confining automation to an application sandbox viewport while protecting
//! the OS system tray, browser security chrome, or adjacent desktop areas). Uses exact
//! **Liang-Barsky line-box clipping** to ensure drag trajectories cannot cross *through* a
//! forbidden zone even when both endpoints lie outside it.

use serde::{Deserialize, Serialize};

use crate::computer_use::display_coords::LogicalDesktopPoint;

/// Axis-aligned rectangle in global logical desktop coordinates `[left..right, top..bottom]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesktopRect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl DesktopRect {
    pub const fn from_xywh(x: i32, y: i32, width: u32, height: u32) -> Self {
        Self {
            left: x,
            top: y,
            right: x + width as i32,
            bottom: y + height as i32,
        }
    }

    pub const fn contains_point(&self, pt: LogicalDesktopPoint) -> bool {
        pt.x >= self.left && pt.x < self.right && pt.y >= self.top && pt.y < self.bottom
    }

    /// Exact Liang-Barsky parametric segment-AABB intersection test for `p0 -> p1`.
    pub fn intersects_segment(&self, p0: LogicalDesktopPoint, p1: LogicalDesktopPoint) -> bool {
        if self.contains_point(p0) || self.contains_point(p1) {
            return true;
        }
        let x0 = p0.x as f64;
        let y0 = p0.y as f64;
        let dx = (p1.x - p0.x) as f64;
        let dy = (p1.y - p0.y) as f64;

        let min_x = self.left as f64;
        let max_x = (self.right - 1).max(self.left) as f64;
        let min_y = self.top as f64;
        let max_y = (self.bottom - 1).max(self.top) as f64;

        let mut t0 = 0.0f64;
        let mut t1 = 1.0f64;

        for (p, q) in [
            (-dx, x0 - min_x),
            (dx, max_x - x0),
            (-dy, y0 - min_y),
            (dy, max_y - y0),
        ] {
            if p.abs() < 1e-12 {
                if q < 0.0 {
                    return false;
                }
            } else {
                let r = q / p;
                if p < 0.0 {
                    if r > t1 {
                        return false;
                    }
                    if r > t0 {
                        t0 = r;
                    }
                } else {
                    if r < t0 {
                        return false;
                    }
                    if r < t1 {
                        t1 = r;
                    }
                }
            }
        }
        t0 <= t1
    }
}

/// Enforcement disposition of a [`SpatialZone`], ordered from most permissive to most restrictive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ZoneDisposition {
    Allow,
    ReadOnly,
    RequireConfirmation,
    Deny,
}

/// Named spatial guardrail rule in desktop coordinates.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpatialZone {
    pub zone_id: String,
    pub disposition: ZoneDisposition,
    pub bounds: DesktopRect,
    pub reason: String,
}

/// Spatial evaluation result for a point or drag action.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ZoneVerdict {
    pub disposition: ZoneDisposition,
    pub matched_zone_id: Option<String>,
    pub reason: String,
}

/// Policy evaluating pointer targets and drag trajectories against configured [`SpatialZone`]s.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpatialZonePolicy {
    /// Default disposition when a point falls outside all explicit `Allow` zones.
    /// Set to `ZoneDisposition::Deny` for strict sandbox viewport confinement!
    pub default_outside_allow_zones: ZoneDisposition,
    pub zones: Vec<SpatialZone>,
}

impl Default for SpatialZonePolicy {
    fn default() -> Self {
        Self {
            default_outside_allow_zones: ZoneDisposition::Allow,
            zones: Vec::new(),
        }
    }
}

impl SpatialZonePolicy {
    /// Build a strict sandbox policy permitting interaction ONLY inside `viewport` while
    /// explicitly denying any additional `denied_subregions` (e.g. close button / security bar).
    pub fn strict_viewport_sandbox(viewport: DesktopRect) -> Self {
        Self {
            default_outside_allow_zones: ZoneDisposition::Deny,
            zones: vec![SpatialZone {
                zone_id: "sandbox_viewport".to_owned(),
                disposition: ZoneDisposition::Allow,
                bounds: viewport,
                reason: "Permitted application viewport".to_owned(),
            }],
        }
    }

    pub fn add_zone(&mut self, zone: SpatialZone) {
        self.zones.push(zone);
    }

    /// Evaluate a single point interaction (`is_mutating = false` for hover/scroll, `true` for click).
    pub fn evaluate_point(&self, pt: LogicalDesktopPoint, is_mutating: bool) -> ZoneVerdict {
        let mut inside_any_allow = false;
        let mut strictest_match: Option<&SpatialZone> = None;

        for zone in &self.zones {
            if !zone.bounds.contains_point(pt) {
                continue;
            }
            if zone.disposition == ZoneDisposition::Allow {
                inside_any_allow = true;
            }
            if strictest_match.is_none_or(|prev| zone.disposition > prev.disposition) {
                strictest_match = Some(zone);
            }
        }

        if let Some(matched) = strictest_match {
            if matched.disposition == ZoneDisposition::ReadOnly && !is_mutating {
                return ZoneVerdict {
                    disposition: ZoneDisposition::Allow,
                    matched_zone_id: Some(matched.zone_id.clone()),
                    reason: format!("Non-mutating action permitted in read-only zone {:?}", matched.zone_id),
                };
            }
            if matched.disposition > ZoneDisposition::Allow {
                return ZoneVerdict {
                    disposition: matched.disposition,
                    matched_zone_id: Some(matched.zone_id.clone()),
                    reason: matched.reason.clone(),
                };
            }
        }

        if inside_any_allow {
            return ZoneVerdict {
                disposition: ZoneDisposition::Allow,
                matched_zone_id: strictest_match.map(|z| z.zone_id.clone()),
                reason: "Inside permitted spatial zone".to_owned(),
            };
        }

        ZoneVerdict {
            disposition: self.default_outside_allow_zones,
            matched_zone_id: None,
            reason: if self.default_outside_allow_zones == ZoneDisposition::Allow {
                "Default desktop policy allow".to_owned()
            } else {
                format!(
                    "Point ({}, {}) lies outside permitted sandbox viewport",
                    pt.x, pt.y
                )
            },
        }
    }

    /// Evaluate a full mouse drag `start -> end`, checking both endpoints AND any intermediate
    /// crossing through `Deny`, `RequireConfirmation`, or `ReadOnly` zones via Liang-Barsky clipping.
    pub fn evaluate_drag(
        &self,
        start: LogicalDesktopPoint,
        end: LogicalDesktopPoint,
    ) -> ZoneVerdict {
        let start_v = self.evaluate_point(start, true);
        let end_v = self.evaluate_point(end, true);
        let mut worst = if start_v.disposition >= end_v.disposition {
            start_v
        } else {
            end_v
        };

        for zone in &self.zones {
            if zone.disposition > ZoneDisposition::Allow
                && zone.disposition > worst.disposition
                && zone.bounds.intersects_segment(start, end)
            {
                worst = ZoneVerdict {
                    disposition: zone.disposition,
                    matched_zone_id: Some(zone.zone_id.clone()),
                    reason: format!(
                        "Drag path crosses restricted zone {:?}: {}",
                        zone.zone_id, zone.reason
                    ),
                };
            }
        }
        worst
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enforces_viewport_confinement_and_blocks_drags_crossing_forbidden_zones() {
        let mut policy =
            SpatialZonePolicy::strict_viewport_sandbox(DesktopRect::from_xywh(0, 0, 1000, 800));
        policy.add_zone(SpatialZone {
            zone_id: "system_danger_strip".to_owned(),
            disposition: ZoneDisposition::Deny,
            bounds: DesktopRect::from_xywh(400, 300, 200, 200),
            reason: "Protected credential overlay".to_owned(),
        });

        // Click outside sandbox (1200, 400) -> Denied
        assert_eq!(
            policy
                .evaluate_point(LogicalDesktopPoint { x: 1200, y: 400 }, true)
                .disposition,
            ZoneDisposition::Deny
        );

        // Drag from (100, 400) to (900, 400): BOTH endpoints are allowed, but segment slices
        // straight through `system_danger_strip` [400..600, 300..500] -> Denied via Liang-Barsky!
        let drag_verdict = policy.evaluate_drag(
            LogicalDesktopPoint { x: 100, y: 400 },
            LogicalDesktopPoint { x: 900, y: 400 },
        );
        assert_eq!(drag_verdict.disposition, ZoneDisposition::Deny);
        assert_eq!(
            drag_verdict.matched_zone_id.as_deref(),
            Some("system_danger_strip")
        );

        // Safe drag above the strip (100, 100) -> (900, 100) -> Allowed
        assert_eq!(
            policy
                .evaluate_drag(
                    LogicalDesktopPoint { x: 100, y: 100 },
                    LogicalDesktopPoint { x: 900, y: 100 }
                )
                .disposition,
            ZoneDisposition::Allow
        );
    }
}

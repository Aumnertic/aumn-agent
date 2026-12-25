//! Multi-Monitor & HiDPI Coordinate Normalizer for Computer-Use Vision Models.
//!
//! Translates coordinates deterministically across four spaces:
//! 1. **Model Screenshot Space** (`ScreenshotPoint`) — downscaled/letterboxed vision frame
//!    (e.g. `1024x768` or `1280x800`) inspected by the LLM;
//! 2. **Normalized 1000-Grid Space** (`NormalizedGridPoint`) — resolution-independent `[0, 1000]`
//!    relative monitor coordinates;
//! 3. **Logical Desktop Space** (`LogicalDesktopPoint`) — OS global coordinates supporting
//!    negative secondary-monitor offsets and taskbar/dock work-area insets;
//! 4. **Physical Device Space** (`PhysicalPixelPoint`) — per-monitor HiDPI (`1.0x`, `1.5x`, `2.0x`)
//!    backing framebuffer coordinates.

use serde::{Deserialize, Serialize};

use crate::computer_use::ComputerUseError;

/// Pixel coordinate inside the downscaled screenshot shown to the vision model.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ScreenshotPoint {
    pub x: f64,
    pub y: f64,
}

/// Resolution-independent coordinate on a `[0.0, 1000.0]` per-monitor grid.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct NormalizedGridPoint {
    pub monitor_id: u32,
    pub u_permille: f64,
    pub v_permille: f64,
}

/// Global OS logical desktop coordinate (may be negative on monitors left/above primary).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogicalDesktopPoint {
    pub x: i32,
    pub y: i32,
}

/// Backing framebuffer physical pixel coordinate on a specific monitor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PhysicalPixelPoint {
    pub monitor_id: u32,
    pub px: i32,
    pub py: i32,
}

/// Aspect-ratio handling used when capturing a monitor into a model screenshot frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScreenshotScalingMode {
    /// Uniform scale preserving aspect ratio with centered letterbox/pillarbox padding bars.
    #[default]
    LetterboxAspectFit,
    /// Independent X/Y stretch filling the entire target screenshot dimensions.
    AnamorphicStretch,
}

/// Work-area insets (taskbar, top menu bar, dock) reserved by the window manager in logical px.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct WorkAreaInsets {
    pub top: u32,
    pub right: u32,
    pub bottom: u32,
    pub left: u32,
}

/// Geometry and HiDPI scale descriptor for a single physical or virtual display monitor.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MonitorSpec {
    pub monitor_id: u32,
    pub name: String,
    pub is_primary: bool,
    pub logical_origin_x: i32,
    pub logical_origin_y: i32,
    pub logical_width: u32,
    pub logical_height: u32,
    pub dpi_scale_factor: f64,
    pub insets: WorkAreaInsets,
}

impl MonitorSpec {
    pub fn contains_logical(&self, pt: LogicalDesktopPoint) -> bool {
        let max_x = self.logical_origin_x + self.logical_width as i32;
        let max_y = self.logical_origin_y + self.logical_height as i32;
        pt.x >= self.logical_origin_x && pt.x < max_x && pt.y >= self.logical_origin_y && pt.y < max_y
    }

    pub fn is_within_work_area(&self, pt: LogicalDesktopPoint) -> bool {
        let min_x = self.logical_origin_x + self.insets.left as i32;
        let min_y = self.logical_origin_y + self.insets.top as i32;
        let max_x = self.logical_origin_x + self.logical_width as i32 - self.insets.right as i32;
        let max_y = self.logical_origin_y + self.logical_height as i32 - self.insets.bottom as i32;
        pt.x >= min_x && pt.x < max_x && pt.y >= min_y && pt.y < max_y
    }

    pub fn physical_dimensions(&self) -> (u32, u32) {
        let pw = (self.logical_width as f64 * self.dpi_scale_factor).round() as u32;
        let ph = (self.logical_height as f64 * self.dpi_scale_factor).round() as u32;
        (pw, ph)
    }
}

/// Complete multi-monitor desktop layout.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DisplayTopology {
    pub monitors: Vec<MonitorSpec>,
}

impl DisplayTopology {
    pub fn single_primary(logical_width: u32, logical_height: u32, dpi_scale: f64) -> Self {
        Self {
            monitors: vec![MonitorSpec {
                monitor_id: 0,
                name: "Primary-0".to_owned(),
                is_primary: true,
                logical_origin_x: 0,
                logical_origin_y: 0,
                logical_width: logical_width.max(1),
                logical_height: logical_height.max(1),
                dpi_scale_factor: dpi_scale.clamp(0.5, 4.0),
                insets: WorkAreaInsets::default(),
            }],
        }
    }

    pub fn primary_monitor(&self) -> Option<&MonitorSpec> {
        self.monitors
            .iter()
            .find(|m| m.is_primary)
            .or_else(|| self.monitors.first())
    }

    pub fn monitor_by_id(&self, id: u32) -> Option<&MonitorSpec> {
        self.monitors.iter().find(|m| m.monitor_id == id)
    }

    /// Find which monitor owns `pt` (returns `None` if `pt` falls in dead space between staggered monitors).
    pub fn monitor_containing(&self, pt: LogicalDesktopPoint) -> Option<&MonitorSpec> {
        self.monitors.iter().find(|m| m.contains_logical(pt))
    }
}

/// Normalizer mapping model screenshot and `[0, 1000]` coordinates onto desktop displays.
#[derive(Debug, Clone)]
pub struct CoordinateNormalizer {
    pub topology: DisplayTopology,
    pub screenshot_width: u32,
    pub screenshot_height: u32,
    pub scaling_mode: ScreenshotScalingMode,
    pub clamp_to_work_area: bool,
}

/// Full resolved coordinate quad across all 4 coordinate systems.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ResolvedCoordinate {
    pub monitor_id: u32,
    pub screenshot: ScreenshotPoint,
    pub grid: NormalizedGridPoint,
    pub logical: LogicalDesktopPoint,
    pub physical: PhysicalPixelPoint,
    pub inside_work_area: bool,
}

impl CoordinateNormalizer {
    pub fn new(
        topology: DisplayTopology,
        screenshot_width: u32,
        screenshot_height: u32,
        scaling_mode: ScreenshotScalingMode,
    ) -> Self {
        Self {
            topology,
            screenshot_width: screenshot_width.max(1),
            screenshot_height: screenshot_height.max(1),
            scaling_mode,
            clamp_to_work_area: false,
        }
    }

    /// Map a model screenshot coordinate `(x, y)` on `monitor_id` to logical & physical coordinates,
    /// rejecting clicks inside letterbox black bars!
    pub fn resolve_screenshot_point(
        &self,
        monitor_id: u32,
        pt: ScreenshotPoint,
    ) -> Result<ResolvedCoordinate, ComputerUseError> {
        if !pt.x.is_finite() || !pt.y.is_finite() {
            return Err(ComputerUseError::DistillationError(
                "non-finite screenshot coordinate".to_owned(),
            ));
        }
        let mon = self.topology.monitor_by_id(monitor_id).ok_or_else(|| {
            ComputerUseError::DistillationError(format!("unknown monitor_id {monitor_id}"))
        })?;

        let sw = self.screenshot_width as f64;
        let sh = self.screenshot_height as f64;
        if pt.x < 0.0 || pt.x > sw || pt.y < 0.0 || pt.y > sh {
            return Err(ComputerUseError::DistillationError(format!(
                "screenshot point ({:.1}, {:.1}) outside frame {}x{}",
                pt.x, pt.y, self.screenshot_width, self.screenshot_height
            )));
        }

        let mw = mon.logical_width as f64;
        let mh = mon.logical_height as f64;

        let (u_norm, v_norm) = match self.scaling_mode {
            ScreenshotScalingMode::AnamorphicStretch => (pt.x / sw, pt.y / sh),
            ScreenshotScalingMode::LetterboxAspectFit => {
                let scale = (sw / mw).min(sh / mh);
                let active_w = mw * scale;
                let active_h = mh * scale;
                let pad_x = (sw - active_w) * 0.5;
                let pad_y = (sh - active_h) * 0.5;

                if pt.x < pad_x - 0.5
                    || pt.x > pad_x + active_w + 0.5
                    || pt.y < pad_y - 0.5
                    || pt.y > pad_y + active_h + 0.5
                {
                    return Err(ComputerUseError::DistillationError(format!(
                        "screenshot point ({:.1}, {:.1}) landed inside letterbox padding bar",
                        pt.x, pt.y
                    )));
                }
                (
                    ((pt.x - pad_x) / active_w).clamp(0.0, 1.0),
                    ((pt.y - pad_y) / active_h).clamp(0.0, 1.0),
                )
            }
        };

        self.resolve_unit_uv(mon, u_norm, v_norm, Some(pt))
    }

    /// Map a `[0.0, 1000.0]` normalized permille grid point to logical, physical, and screenshot coordinates.
    pub fn resolve_grid_point(
        &self,
        grid: NormalizedGridPoint,
    ) -> Result<ResolvedCoordinate, ComputerUseError> {
        if !grid.u_permille.is_finite()
            || !grid.v_permille.is_finite()
            || !(0.0..=1_000.0).contains(&grid.u_permille)
            || !(0.0..=1_000.0).contains(&grid.v_permille)
        {
            return Err(ComputerUseError::DistillationError(format!(
                "grid permille ({:.1}, {:.1}) out of [0, 1000] bounds",
                grid.u_permille, grid.v_permille
            )));
        }
        let mon = self
            .topology
            .monitor_by_id(grid.monitor_id)
            .ok_or_else(|| {
                ComputerUseError::DistillationError(format!(
                    "unknown monitor_id {}",
                    grid.monitor_id
                ))
            })?;
        self.resolve_unit_uv(mon, grid.u_permille / 1_000.0, grid.v_permille / 1_000.0, None)
    }

    /// Project a global logical desktop coordinate back into its owning monitor's screenshot & grid space.
    pub fn project_logical_point(
        &self,
        logical: LogicalDesktopPoint,
    ) -> Result<ResolvedCoordinate, ComputerUseError> {
        let mon = self.topology.monitor_containing(logical).ok_or_else(|| {
            ComputerUseError::DistillationError(format!(
                "logical coordinate ({}, {}) falls in unmapped multi-monitor dead space",
                logical.x, logical.y
            ))
        })?;
        let rel_x = (logical.x - mon.logical_origin_x) as f64;
        let rel_y = (logical.y - mon.logical_origin_y) as f64;
        let u_norm = (rel_x / (mon.logical_width.saturating_sub(1).max(1) as f64)).clamp(0.0, 1.0);
        let v_norm = (rel_y / (mon.logical_height.saturating_sub(1).max(1) as f64)).clamp(0.0, 1.0);
        self.resolve_unit_uv(mon, u_norm, v_norm, None)
    }

    fn resolve_unit_uv(
        &self,
        mon: &MonitorSpec,
        u_norm: f64,
        v_norm: f64,
        explicit_screenshot: Option<ScreenshotPoint>,
    ) -> Result<ResolvedCoordinate, ComputerUseError> {
        let max_rel_x = mon.logical_width.saturating_sub(1) as f64;
        let max_rel_y = mon.logical_height.saturating_sub(1) as f64;

        let mut lx = mon.logical_origin_x + (u_norm * max_rel_x).round() as i32;
        let mut ly = mon.logical_origin_y + (v_norm * max_rel_y).round() as i32;

        if self.clamp_to_work_area {
            let min_wx = mon.logical_origin_x + mon.insets.left as i32;
            let max_wx =
                (mon.logical_origin_x + mon.logical_width as i32 - mon.insets.right as i32 - 1)
                    .max(min_wx);
            let min_wy = mon.logical_origin_y + mon.insets.top as i32;
            let max_wy =
                (mon.logical_origin_y + mon.logical_height as i32 - mon.insets.bottom as i32 - 1)
                    .max(min_wy);
            lx = lx.clamp(min_wx, max_wx);
            ly = ly.clamp(min_wy, max_wy);
        }

        let logical = LogicalDesktopPoint { x: lx, y: ly };
        let inside_work_area = mon.is_within_work_area(logical);

        let local_x = (lx - mon.logical_origin_x) as f64;
        let local_y = (ly - mon.logical_origin_y) as f64;
        let physical = PhysicalPixelPoint {
            monitor_id: mon.monitor_id,
            px: (local_x * mon.dpi_scale_factor).round() as i32,
            py: (local_y * mon.dpi_scale_factor).round() as i32,
        };

        let screenshot = explicit_screenshot.unwrap_or_else(|| {
            let sw = self.screenshot_width as f64;
            let sh = self.screenshot_height as f64;
            let mw = mon.logical_width as f64;
            let mh = mon.logical_height as f64;
            match self.scaling_mode {
                ScreenshotScalingMode::AnamorphicStretch => ScreenshotPoint {
                    x: u_norm * sw,
                    y: v_norm * sh,
                },
                ScreenshotScalingMode::LetterboxAspectFit => {
                    let scale = (sw / mw).min(sh / mh);
                    let active_w = mw * scale;
                    let active_h = mh * scale;
                    let pad_x = (sw - active_w) * 0.5;
                    let pad_y = (sh - active_h) * 0.5;
                    ScreenshotPoint {
                        x: pad_x + u_norm * active_w,
                        y: pad_y + v_norm * active_h,
                    }
                }
            }
        });

        Ok(ResolvedCoordinate {
            monitor_id: mon.monitor_id,
            screenshot,
            grid: NormalizedGridPoint {
                monitor_id: mon.monitor_id,
                u_permille: u_norm * 1_000.0,
                v_permille: v_norm * 1_000.0,
            },
            logical,
            physical,
            inside_work_area,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_letterboxed_screenshots_negative_secondary_monitors_and_hidpi() {
        let topo = DisplayTopology {
            monitors: vec![
                MonitorSpec {
                    monitor_id: 0,
                    name: "Main-Retina".to_owned(),
                    is_primary: true,
                    logical_origin_x: 0,
                    logical_origin_y: 0,
                    logical_width: 1920,
                    logical_height: 1080,
                    dpi_scale_factor: 2.0,
                    insets: WorkAreaInsets {
                        top: 28,
                        right: 0,
                        bottom: 48,
                        left: 0,
                    },
                },
                MonitorSpec {
                    monitor_id: 1,
                    name: "Left-Aux".to_owned(),
                    is_primary: false,
                    logical_origin_x: -1280,
                    logical_origin_y: 0,
                    logical_width: 1280,
                    logical_height: 1024,
                    dpi_scale_factor: 1.0,
                    insets: WorkAreaInsets::default(),
                },
            ],
        };

        // 1920x1080 (16:9) letterboxed into 1024x768 (4:3): active height = 576, top/bottom pad = 96px
        let norm = CoordinateNormalizer::new(
            topo,
            1024,
            768,
            ScreenshotScalingMode::LetterboxAspectFit,
        );

        // Clicking inside top letterbox bar (y = 40 < 96) is rejected!
        assert!(
            norm.resolve_screenshot_point(0, ScreenshotPoint { x: 512.0, y: 40.0 })
                .is_err()
        );

        // Center of frame (512, 384) -> logical (~960, ~540), physical (~1920, ~1080)
        let center = norm
            .resolve_screenshot_point(0, ScreenshotPoint { x: 512.0, y: 384.0 })
            .unwrap();
        assert!((center.logical.x - 960).abs() <= 1);
        assert!((center.logical.y - 540).abs() <= 1);
        assert!((center.physical.px - 1920).abs() <= 2);
        assert!(center.inside_work_area);

        // Negative secondary monitor round-trip
        let left_resolved = norm
            .resolve_grid_point(NormalizedGridPoint {
                monitor_id: 1,
                u_permille: 500.0,
                v_permille: 500.0,
            })
            .unwrap();
        assert!(left_resolved.logical.x < 0);

        // Dead space above left monitor (-500, -200) rejected
        assert!(
            norm.project_logical_point(LogicalDesktopPoint { x: -500, y: -200 })
                .is_err()
        );
    }
}

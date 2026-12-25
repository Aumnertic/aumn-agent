//! Anthropic-Style Typed GUI Action Protocol, Waypoint Interpolator, and Key-Chord Classifier.
//!
//! Defines strongly typed desktop/GUI actions (`Click`, `DoubleClick`, `TripleClick`, `MouseMove`,
//! `MouseDrag`, `Scroll`, `TypeText`, `KeyCombo`, `Wait`, `Screenshot`, `CursorPosition`) with
//! structural parameter bounds, smooth drag trajectory interpolation, and dangerous OS key-chord
//! classification (`Alt+F4`, `Ctrl+Alt+Delete`, `Super+L`, terminal spawn chords, etc.).

use serde::{Deserialize, Serialize};

use crate::computer_use::{ComputerUseError, display_coords::ScreenshotPoint};

/// Mouse button identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MouseButton {
    #[default]
    Left,
    Right,
    Middle,
}

/// Cardinal scroll direction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScrollDirection {
    Up,
    Down,
    Left,
    Right,
}

/// Keyboard modifier bitmask flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct ModifierMask {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub meta: bool,
}

impl ModifierMask {
    pub const fn none() -> Self {
        Self {
            ctrl: false,
            alt: false,
            shift: false,
            meta: false,
        }
    }

    pub const fn has_primary_accelerator(self) -> bool {
        self.ctrl || self.alt || self.meta
    }
}

/// Risk category assigned to system-wide or destructive keyboard shortcuts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeyChordHazard {
    Benign,
    TabOrNavigationChange,
    ClipboardOrSaveOperation,
    ProcessOrWindowTermination,
    SystemSessionOrShellInvoke,
}

/// Parsed canonical key combination (e.g. `"Ctrl+Shift+P"` or `"Return"`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyComboSpec {
    pub modifiers: ModifierMask,
    pub key: String,
}

impl KeyComboSpec {
    /// Parse a chord string such as `"ctrl+shift+t"`, `"Alt+F4"`, `"cmd+q"`, or `"Escape"`.
    pub fn parse(chord: &str) -> Result<Self, ComputerUseError> {
        let trimmed = chord.trim();
        if trimmed.is_empty() {
            return Err(ComputerUseError::DistillationError(
                "key chord cannot be empty".to_owned(),
            ));
        }
        let mut modifiers = ModifierMask::none();
        let mut main_key: Option<String> = None;

        for raw_part in trimmed.split('+') {
            let tok = raw_part.trim();
            if tok.is_empty() {
                return Err(ComputerUseError::DistillationError(format!(
                    "malformed key chord {chord:?}"
                )));
            }
            match tok.to_ascii_lowercase().as_str() {
                "ctrl" | "control" => modifiers.ctrl = true,
                "alt" | "option" | "opt" => modifiers.alt = true,
                "shift" => modifiers.shift = true,
                "meta" | "cmd" | "command" | "super" | "win" => modifiers.meta = true,
                other => {
                    if main_key.is_some() {
                        return Err(ComputerUseError::DistillationError(format!(
                            "key chord {chord:?} specifies multiple non-modifier keys"
                        )));
                    }
                    main_key = Some(canonicalize_key_name(other));
                }
            }
        }

        let key = main_key.ok_or_else(|| {
            ComputerUseError::DistillationError(format!(
                "key chord {chord:?} contains only modifiers without a primary key"
            ))
        })?;

        Ok(Self { modifiers, key })
    }

    pub fn canonical_string(&self) -> String {
        let mut parts = Vec::new();
        if self.modifiers.ctrl {
            parts.push("Ctrl");
        }
        if self.modifiers.alt {
            parts.push("Alt");
        }
        if self.modifiers.shift {
            parts.push("Shift");
        }
        if self.modifiers.meta {
            parts.push("Meta");
        }
        parts.push(&self.key);
        parts.join("+")
    }

    /// Classify potential desktop/system hazard of executing this key combination.
    pub fn classify_hazard(&self) -> KeyChordHazard {
        let m = self.modifiers;
        let k = self.key.as_str();

        // OS session lock, VT switch, Secure Attention Sequence, or global launcher/terminal spawn
        if (m.ctrl && m.alt && (k == "Delete" || k.starts_with('F') || k == "T"))
            || (m.meta && matches!(k, "L" | "R" | "Space" | "Return"))
            || (m.alt && k == "F2")
        {
            return KeyChordHazard::SystemSessionOrShellInvoke;
        }

        // Application quit / force-kill / window close
        if (m.alt && k == "F4")
            || ((m.ctrl || m.meta) && k == "Q")
            || ((m.ctrl || m.meta) && m.shift && k == "W")
        {
            return KeyChordHazard::ProcessOrWindowTermination;
        }

        if (m.ctrl || m.meta) && matches!(k, "W" | "T" | "N" | "R" | "L") {
            return KeyChordHazard::TabOrNavigationChange;
        }

        if (m.ctrl || m.meta) && matches!(k, "C" | "V" | "X" | "S" | "O" | "P") {
            return KeyChordHazard::ClipboardOrSaveOperation;
        }

        KeyChordHazard::Benign
    }
}

fn canonicalize_key_name(lower: &str) -> String {
    match lower {
        "enter" | "return" => "Return".to_owned(),
        "esc" | "escape" => "Escape".to_owned(),
        "tab" => "Tab".to_owned(),
        "space" | "spacebar" => "Space".to_owned(),
        "backspace" | "bksp" => "Backspace".to_owned(),
        "del" | "delete" => "Delete".to_owned(),
        "up" | "arrowup" => "ArrowUp".to_owned(),
        "down" | "arrowdown" => "ArrowDown".to_owned(),
        "left" | "arrowleft" => "ArrowLeft".to_owned(),
        "right" | "arrowright" => "ArrowRight".to_owned(),
        "pgup" | "pageup" => "PageUp".to_owned(),
        "pgdn" | "pagedown" => "PageDown".to_owned(),
        "home" => "Home".to_owned(),
        "end" => "End".to_owned(),
        s if s.len() == 1 => s.to_ascii_uppercase(),
        s if s.starts_with('f') && s[1..].parse::<u8>().is_ok_and(|n| (1..=24).contains(&n)) => {
            s.to_ascii_uppercase()
        }
        other => other.to_owned(),
    }
}

/// Anthropic Computer-Use compatible typed GUI action protocol.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum GuiAction {
    Screenshot {
        monitor_id: u32,
    },
    CursorPosition,
    MouseMove {
        monitor_id: u32,
        coordinate: ScreenshotPoint,
    },
    Click {
        monitor_id: u32,
        coordinate: ScreenshotPoint,
        #[serde(default)]
        button: MouseButton,
        #[serde(default)]
        modifiers: ModifierMask,
    },
    DoubleClick {
        monitor_id: u32,
        coordinate: ScreenshotPoint,
    },
    TripleClick {
        monitor_id: u32,
        coordinate: ScreenshotPoint,
    },
    MouseDrag {
        monitor_id: u32,
        start: ScreenshotPoint,
        end: ScreenshotPoint,
        duration_ms: u64,
    },
    Scroll {
        monitor_id: u32,
        coordinate: ScreenshotPoint,
        direction: ScrollDirection,
        ticks: u32,
    },
    TypeText {
        text: String,
        delay_per_char_ms: u64,
    },
    KeyCombo {
        chord: String,
    },
    Wait {
        duration_ms: u64,
    },
}

/// Safety bounds enforced on structural [`GuiAction`] parameters prior to coordinate resolution.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GuiProtocolLimits {
    pub max_typed_chars_per_step: usize,
    pub max_wait_ms: u64,
    pub min_drag_duration_ms: u64,
    pub max_drag_duration_ms: u64,
    pub max_scroll_ticks: u32,
}

impl Default for GuiProtocolLimits {
    fn default() -> Self {
        Self {
            max_typed_chars_per_step: 2_000,
            max_wait_ms: 15_000,
            min_drag_duration_ms: 80,
            max_drag_duration_ms: 10_000,
            max_scroll_ticks: 50,
        }
    }
}

impl GuiAction {
    pub fn is_read_only(&self) -> bool {
        matches!(self, Self::Screenshot { .. } | Self::CursorPosition | Self::Wait { .. })
    }

    /// Validate structural bounds and key chord syntax against `limits`.
    pub fn validate(&self, limits: &GuiProtocolLimits) -> Result<(), ComputerUseError> {
        match self {
            Self::Screenshot { .. } | Self::CursorPosition => Ok(()),
            Self::MouseMove { coordinate, .. }
            | Self::Click { coordinate, .. }
            | Self::DoubleClick { coordinate, .. }
            | Self::TripleClick { coordinate, .. } => validate_point(*coordinate),
            Self::MouseDrag {
                start,
                end,
                duration_ms,
                ..
            } => {
                validate_point(*start)?;
                validate_point(*end)?;
                if *duration_ms < limits.min_drag_duration_ms
                    || *duration_ms > limits.max_drag_duration_ms
                {
                    return Err(ComputerUseError::DistillationError(format!(
                        "drag duration {duration_ms}ms outside allowed [{}..={}]ms",
                        limits.min_drag_duration_ms, limits.max_drag_duration_ms
                    )));
                }
                Ok(())
            }
            Self::Scroll {
                coordinate, ticks, ..
            } => {
                validate_point(*coordinate)?;
                if *ticks == 0 || *ticks > limits.max_scroll_ticks {
                    return Err(ComputerUseError::DistillationError(format!(
                        "scroll ticks {ticks} outside allowed 1..={}",
                        limits.max_scroll_ticks
                    )));
                }
                Ok(())
            }
            Self::TypeText { text, .. } => {
                let len = text.chars().count();
                if len == 0 || len > limits.max_typed_chars_per_step {
                    return Err(ComputerUseError::DistillationError(format!(
                        "TypeText length {len} outside allowed 1..={}",
                        limits.max_typed_chars_per_step
                    )));
                }
                if text.chars().any(|c| c == '\0') {
                    return Err(ComputerUseError::DistillationError(
                        "TypeText payload cannot contain NUL bytes".to_owned(),
                    ));
                }
                Ok(())
            }
            Self::KeyCombo { chord } => {
                let _ = KeyComboSpec::parse(chord)?;
                Ok(())
            }
            Self::Wait { duration_ms } => {
                if *duration_ms > limits.max_wait_ms {
                    return Err(ComputerUseError::DistillationError(format!(
                        "wait duration {duration_ms}ms exceeds max_wait_ms={}",
                        limits.max_wait_ms
                    )));
                }
                Ok(())
            }
        }
    }
}

fn validate_point(pt: ScreenshotPoint) -> Result<(), ComputerUseError> {
    if !pt.x.is_finite() || !pt.y.is_finite() || pt.x < 0.0 || pt.y < 0.0 {
        return Err(ComputerUseError::DistillationError(format!(
            "invalid negative or non-finite coordinate ({}, {})",
            pt.x, pt.y
        )));
    }
    Ok(())
}

/// Generate smooth ease-in-out (`3t^2 - 2t^3` smoothstep) waypoints between `start` and `end`.
pub fn interpolate_drag_waypoints(
    start: (i32, i32),
    end: (i32, i32),
    steps: usize,
) -> Vec<(i32, i32)> {
    let n = steps.clamp(2, 128);
    let mut out = Vec::with_capacity(n + 1);
    let dx = (end.0 - start.0) as f64;
    let dy = (end.1 - start.1) as f64;

    for i in 0..=n {
        let t = i as f64 / n as f64;
        let smooth = t * t * (3.0 - 2.0 * t);
        let x = start.0 + (dx * smooth).round() as i32;
        let y = start.1 + (dy * smooth).round() as i32;
        if out.last().copied() != Some((x, y)) {
            out.push((x, y));
        }
    }
    if out.last().copied() != Some(end) {
        out.push(end);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_key_chords_classifies_hazards_and_interpolates_drags() {
        let alt_f4 = KeyComboSpec::parse("alt + f4").unwrap();
        assert_eq!(alt_f4.canonical_string(), "Alt+F4");
        assert_eq!(
            alt_f4.classify_hazard(),
            KeyChordHazard::ProcessOrWindowTermination
        );

        let sas = KeyComboSpec::parse("Ctrl+Alt+Delete").unwrap();
        assert_eq!(
            sas.classify_hazard(),
            KeyChordHazard::SystemSessionOrShellInvoke
        );

        let waypoints = interpolate_drag_waypoints((100, 100), (300, 250), 10);
        assert_eq!(waypoints.first().copied(), Some((100, 100)));
        assert_eq!(waypoints.last().copied(), Some((300, 250)));
        assert!(waypoints.len() >= 5);
    }
}

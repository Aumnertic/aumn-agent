//! Sensitive-Window Blocklist and Z-Order Occlusion Guard.
//!
//! Protects credential vaults (`1Password`, `Bitwarden`, `KeePassXC`, OS Keychain / `polkit` /
//! `sudo` privilege prompts), financial/wallet apps, root terminals, and CAPTCHA/SSO challenge
//! popups from automated GUI actions. Performs **front-to-back Z-order hit-testing** so clicking
//! or dragging over `(x, y)` on a benign background window is blocked whenever a sensitive or
//! untrusted foreground popup occludes `(x, y)`.

use serde::{Deserialize, Serialize};

use crate::computer_use::{
    display_coords::LogicalDesktopPoint,
    safety_zones::DesktopRect,
};

/// Metadata describing a visible OS desktop window in Z-order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowDescriptor {
    pub window_id: u64,
    pub title: String,
    pub app_class: String,
    pub process_name: String,
    pub bounds: DesktopRect,
    pub is_focused: bool,
    pub is_minimized: bool,
    pub is_elevated_root: bool,
    /// `0` = topmost foreground window; larger values lie deeper in the stack.
    pub z_order: u32,
}

/// Classification category of a blocked sensitive window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BlockedWindowCategory {
    PasswordManagerOrVault,
    OsPrivilegeOrKeychainPrompt,
    ElevatedRootShell,
    FinancialOrCryptoWallet,
    CaptchaOrAuthChallengePopup,
    ExplicitCustomBlock,
}

/// Custom pattern rule matching window title, `app_class`, or `process_name` case-insensitively.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowBlockRule {
    pub rule_id: String,
    pub category: BlockedWindowCategory,
    pub substring_match: String,
}

/// Outcome of evaluating desktop window focus and Z-order hit-testing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "verdict", rename_all = "snake_case")]
pub enum WindowGuardVerdict {
    Allowed {
        target_window_id: Option<u64>,
        target_app: Option<String>,
    },
    Blocked {
        window_id: u64,
        window_title: String,
        category: BlockedWindowCategory,
        rule_id: String,
        occluded_pointer: bool,
    },
}

impl WindowGuardVerdict {
    pub const fn is_allowed(&self) -> bool {
        matches!(self, Self::Allowed { .. })
    }
}

/// Policy enforcing sensitive-window blocklists and Z-order pointer occlusion checks.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WindowBlocklistPolicy {
    pub block_elevated_root_windows: bool,
    pub rules: Vec<WindowBlockRule>,
    /// Optional allowlist of `app_class` names (if non-empty, any window outside this list is blocked).
    pub strict_app_allowlist: Vec<String>,
}

impl Default for WindowBlocklistPolicy {
    fn default() -> Self {
        Self {
            block_elevated_root_windows: true,
            strict_app_allowlist: Vec::new(),
            rules: default_sensitive_window_rules(),
        }
    }
}

impl WindowBlocklistPolicy {
    /// Inspect a single [`WindowDescriptor`] against elevated privilege checks, allowlists, and block rules.
    pub fn check_window(
        &self,
        win: &WindowDescriptor,
    ) -> Option<(BlockedWindowCategory, String)> {
        if self.block_elevated_root_windows && win.is_elevated_root {
            return Some((
                BlockedWindowCategory::ElevatedRootShell,
                "elevated_root_window".to_owned(),
            ));
        }

        if !self.strict_app_allowlist.is_empty() {
            let allowed = self
                .strict_app_allowlist
                .iter()
                .any(|a| a.eq_ignore_ascii_case(&win.app_class));
            if !allowed {
                return Some((
                    BlockedWindowCategory::ExplicitCustomBlock,
                    "outside_strict_app_allowlist".to_owned(),
                ));
            }
        }

        let bag = format!(
            "{} | {} | {}",
            win.title, win.app_class, win.process_name
        )
        .to_ascii_lowercase();

        for rule in &self.rules {
            if bag.contains(&rule.substring_match.to_ascii_lowercase()) {
                return Some((rule.category, rule.rule_id.clone()));
            }
        }
        None
    }

    /// Evaluate keyboard input against the currently focused window in `windows`.
    pub fn evaluate_keyboard_focus(&self, windows: &[WindowDescriptor]) -> WindowGuardVerdict {
        let focused = windows
            .iter()
            .filter(|w| !w.is_minimized)
            .find(|w| w.is_focused)
            .or_else(|| {
                windows
                    .iter()
                    .filter(|w| !w.is_minimized)
                    .min_by_key(|w| w.z_order)
            });

        let Some(win) = focused else {
            return WindowGuardVerdict::Allowed {
                target_window_id: None,
                target_app: None,
            };
        };

        if let Some((category, rule_id)) = self.check_window(win) {
            return WindowGuardVerdict::Blocked {
                window_id: win.window_id,
                window_title: redact_window_title(&win.title),
                category,
                rule_id,
                occluded_pointer: false,
            };
        }

        WindowGuardVerdict::Allowed {
            target_window_id: Some(win.window_id),
            target_app: Some(win.app_class.clone()),
        }
    }

    /// Evaluate pointer click/hover at `pt` by finding the **topmost visible window** covering `pt`.
    pub fn evaluate_pointer_target(
        &self,
        windows: &[WindowDescriptor],
        pt: LogicalDesktopPoint,
    ) -> WindowGuardVerdict {
        let mut covering: Vec<&WindowDescriptor> = windows
            .iter()
            .filter(|w| !w.is_minimized && w.bounds.contains_point(pt))
            .collect();
        covering.sort_by_key(|w| w.z_order);

        let Some(top_win) = covering.first().copied() else {
            return WindowGuardVerdict::Allowed {
                target_window_id: None,
                target_app: None,
            };
        };

        if let Some((category, rule_id)) = self.check_window(top_win) {
            return WindowGuardVerdict::Blocked {
                window_id: top_win.window_id,
                window_title: redact_window_title(&top_win.title),
                category,
                rule_id,
                occluded_pointer: !top_win.is_focused,
            };
        }

        WindowGuardVerdict::Allowed {
            target_window_id: Some(top_win.window_id),
            target_app: Some(top_win.app_class.clone()),
        }
    }

    /// Evaluate a drag segment `start -> end`, ensuring no blocked window intersects the segment
    /// at a Z-order above or equal to the drag origin window!
    pub fn evaluate_drag_target(
        &self,
        windows: &[WindowDescriptor],
        start: LogicalDesktopPoint,
        end: LogicalDesktopPoint,
    ) -> WindowGuardVerdict {
        let start_v = self.evaluate_pointer_target(windows, start);
        if !start_v.is_allowed() {
            return start_v;
        }
        let end_v = self.evaluate_pointer_target(windows, end);
        if !end_v.is_allowed() {
            return end_v;
        }

        let origin_z = windows
            .iter()
            .filter(|w| !w.is_minimized && w.bounds.contains_point(start))
            .map(|w| w.z_order)
            .min()
            .unwrap_or(u32::MAX);

        for win in windows.iter().filter(|w| !w.is_minimized && w.z_order <= origin_z) {
            if win.bounds.intersects_segment(start, end) {
                if let Some((category, rule_id)) = self.check_window(win) {
                    return WindowGuardVerdict::Blocked {
                        window_id: win.window_id,
                        window_title: redact_window_title(&win.title),
                        category,
                        rule_id,
                        occluded_pointer: true,
                    };
                }
            }
        }

        start_v
    }
}

fn redact_window_title(title: &str) -> String {
    if title.chars().count() <= 48 {
        title.to_owned()
    } else {
        let prefix: String = title.chars().take(45).collect();
        format!("{prefix}…")
    }
}

fn default_sensitive_window_rules() -> Vec<WindowBlockRule> {
    let entries: &[(&str, BlockedWindowCategory, &str)] = &[
        ("vault_1password", BlockedWindowCategory::PasswordManagerOrVault, "1password"),
        ("vault_bitwarden", BlockedWindowCategory::PasswordManagerOrVault, "bitwarden"),
        ("vault_keepass", BlockedWindowCategory::PasswordManagerOrVault, "keepass"),
        ("vault_lastpass", BlockedWindowCategory::PasswordManagerOrVault, "lastpass"),
        ("vault_dashlane", BlockedWindowCategory::PasswordManagerOrVault, "dashlane"),
        ("vault_gnome_keyring", BlockedWindowCategory::OsPrivilegeOrKeychainPrompt, "keyring"),
        ("os_keychain_access", BlockedWindowCategory::OsPrivilegeOrKeychainPrompt, "keychain access"),
        ("os_polkit_agent", BlockedWindowCategory::OsPrivilegeOrKeychainPrompt, "polkit"),
        ("os_gcr_prompter", BlockedWindowCategory::OsPrivilegeOrKeychainPrompt, "gcr-prompter"),
        ("os_authentication_required", BlockedWindowCategory::OsPrivilegeOrKeychainPrompt, "authentication required"),
        ("os_sudo_password", BlockedWindowCategory::OsPrivilegeOrKeychainPrompt, "[sudo] password"),
        ("os_ssh_askpass", BlockedWindowCategory::OsPrivilegeOrKeychainPrompt, "ssh-askpass"),
        ("os_pinentry", BlockedWindowCategory::OsPrivilegeOrKeychainPrompt, "pinentry"),
        ("wallet_metamask", BlockedWindowCategory::FinancialOrCryptoWallet, "metamask"),
        ("wallet_ledger_live", BlockedWindowCategory::FinancialOrCryptoWallet, "ledger live"),
        ("captcha_verify_human", BlockedWindowCategory::CaptchaOrAuthChallengePopup, "verify you are human"),
        ("captcha_security_check", BlockedWindowCategory::CaptchaOrAuthChallengePopup, "just a moment..."),
    ];

    entries
        .iter()
        .map(|&(id, cat, pat)| WindowBlockRule {
            rule_id: id.to_owned(),
            category: cat,
            substring_match: pat.to_owned(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_occluding_polkit_popup_over_allowed_editor_window() {
        let windows = vec![
            // Topmost Z=0 polkit authentication dialog popping up at (300..700, 200..450)
            WindowDescriptor {
                window_id: 99,
                title: "Authentication Required — PolicyKit".to_owned(),
                app_class: "polkit-gnome-authentication-agent-1".to_owned(),
                process_name: "polkit-agent".to_owned(),
                bounds: DesktopRect::from_xywh(300, 200, 400, 250),
                is_focused: false,
                is_minimized: false,
                is_elevated_root: false,
                z_order: 0,
            },
            // Background Z=1 code editor covering full screen (0..1920, 0..1080)
            WindowDescriptor {
                window_id: 10,
                title: "main.rs - Code Editor".to_owned(),
                app_class: "code-editor".to_owned(),
                process_name: "editor".to_owned(),
                bounds: DesktopRect::from_xywh(0, 0, 1920, 1080),
                is_focused: true,
                is_minimized: false,
                is_elevated_root: false,
                z_order: 1,
            },
        ];

        let policy = WindowBlocklistPolicy::default();

        // Clicking at (100, 100) hits unoccluded editor -> Allowed
        assert!(
            policy
                .evaluate_pointer_target(&windows, LogicalDesktopPoint { x: 100, y: 100 })
                .is_allowed()
        );

        // Clicking at (450, 300) hits Z=0 polkit dialog occluding the editor -> Blocked!
        let verdict =
            policy.evaluate_pointer_target(&windows, LogicalDesktopPoint { x: 450, y: 300 });
        assert!(matches!(
            verdict,
            WindowGuardVerdict::Blocked {
                window_id: 99,
                category: BlockedWindowCategory::OsPrivilegeOrKeychainPrompt,
                occluded_pointer: true,
                ..
            }
        ));
    }
}

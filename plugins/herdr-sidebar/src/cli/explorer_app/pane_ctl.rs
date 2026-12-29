//! Talking to the sidebar's own herdr pane: its label, tokens and width.

use super::*;

/// Handle for resizing our own pane through the herdr socket API.
pub(super) struct PaneCtl {
    /// Our own pane; in dock mode, the viewed pane we act beside (we have
    /// no pane of our own to rename or resize).
    pub(super) pane_id: String,
    pub(super) dock: bool,
}

impl PaneCtl {
    pub(super) fn from_env() -> Option<Self> {
        if herdr_sidebar::host::is_dock() {
            let pane_id = herdr_sidebar::dock::fetch_viewed()
                .and_then(|viewed| viewed.pane_id)
                .unwrap_or_default();
            return Some(Self {
                pane_id,
                dock: true,
            });
        }
        let pane_id = std::env::var("HERDR_PANE_ID")
            .ok()
            .filter(|id| !id.is_empty())?;
        Some(Self {
            pane_id,
            dock: false,
        })
    }

    /// Report identity tokens: always our own (so the ensure logic recognizes
    /// this pane even while the cosmetic label is cleared); in merged mode
    /// also the other view's — one Sidebar pane satisfies both plugins'
    /// launchers — otherwise clear the other view's token.
    pub(super) fn report_tokens(&self, my: View, merged: bool) {
        if self.dock {
            return;
        }
        herdr_sidebar::ipc::report_identity(&self.pane_id, my, merged);
    }

    /// Set or clear the pane label.
    pub(super) fn set_label(&self, label: Option<&str>) {
        if self.dock {
            return;
        }
        let mut params = serde_json::json!({ "pane_id": self.pane_id });
        if let Some(label) = label {
            params["label"] = serde_json::Value::String(label.to_string());
        }
        let _ = herdr_sidebar::ipc::call_text("pane.rename", params);
    }

    /// Resize our pane to `target` terminal columns over the socket API.
    /// `pane.resize`'s amount is a split-RATIO delta, so the exact amount comes
    /// from the live layout via [`herdr_sidebar::launch::resize_plan`].
    pub(super) fn resize_to(&self, current: u16, target: u16, dock_right: bool) {
        if self.dock {
            return;
        }
        let Ok(layout) = herdr_sidebar::ipc::call_text(
            "pane.layout",
            serde_json::json!({ "pane_id": self.pane_id }),
        ) else {
            return;
        };
        let Some(step) =
            herdr_sidebar::launch::resize_plan(&layout, &self.pane_id, current, target, dock_right)
        else {
            return;
        };
        let _ = herdr_sidebar::ipc::call_text(
            "pane.resize",
            serde_json::json!({
                "pane_id": self.pane_id,
                "direction": step.direction,
                "amount": step.amount,
            }),
        );
    }

    pub(super) fn resize_preferred(&self, current: u16, target: u16, dock_right: bool) {
        if self.dock {
            return;
        }
        let Ok(layout) = herdr_sidebar::ipc::call_text(
            "pane.layout",
            serde_json::json!({ "pane_id": self.pane_id }),
        ) else {
            return;
        };
        let Some(step) = herdr_sidebar::launch::preferred_resize_plan(
            &layout,
            &self.pane_id,
            current,
            target,
            dock_right,
        ) else {
            return;
        };
        let _ = herdr_sidebar::ipc::call_text(
            "pane.resize",
            serde_json::json!({
                "pane_id": self.pane_id,
                "direction": step.direction,
                "amount": step.amount,
            }),
        );
    }

    pub(super) fn layout_width(&self) -> Option<i64> {
        if self.dock {
            return None;
        }
        let layout = herdr_sidebar::ipc::call_text(
            "pane.layout",
            serde_json::json!({ "pane_id": self.pane_id }),
        )
        .ok()?;
        herdr_sidebar::launch::layout_width(&layout)
    }
}

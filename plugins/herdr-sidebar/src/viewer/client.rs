//! Client side: how the sidebar views open things in the viewer pane — the
//! request format plus the ensure-a-viewer-pane logic both sidebar views share.

use super::*;

/// What a file click may do to a stale preview in its space.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum StaleCleanup {
    CloseTab { tab_id: String, control: PathBuf },
    ClosePane { pane_id: String, control: PathBuf },
}

/// Only label-only panes left by a server resume are provably dead — their
/// process metadata is gone, so nothing unsaved can live there. A pane that
/// still carries a (stale) heartbeat may be a suspended or stalled viewer
/// holding an unsaved editor buffer, including a temporary takeover viewer;
/// a click never kills it. It is simply not routed to, and its own close
/// (q / Esc / ✕) still works once it responds.
pub(crate) fn stale_cleanup(previews: &[PreviewPane], pane_list_json: &str) -> Vec<StaleCleanup> {
    previews
        .iter()
        .filter(|preview| preview.stale && preview.resumed)
        .map(|preview| {
            if tab_is_plugin_only(pane_list_json, &preview.tab_id) {
                StaleCleanup::CloseTab {
                    tab_id: preview.tab_id.clone(),
                    control: preview.control.clone(),
                }
            } else {
                StaleCleanup::ClosePane {
                    pane_id: preview.pane_id.clone(),
                    control: preview.control.clone(),
                }
            }
        })
        .collect()
}

/// Can a click route its document into `preview`? Stale viewers are never
/// routed to (and never killed, see [`stale_cleanup`]); an inline viewer
/// belongs to ONE tab, and a tab-mode click never adopts one. Pure and
/// non-blocking: a stale viewer anywhere else in the workspace costs a click
/// nothing.
pub(crate) fn routable(preview: &PreviewPane, inline: bool, caller_tab: &str) -> bool {
    !preview.stale && preview.inline == inline && (!inline || preview.tab_id == caller_tab)
}

/// Inline placement only: a present-but-unresponsive viewer already in the
/// caller's own tab. Spawning another beside it would split the tab again on
/// every click, so the click hands it the request and reports instead.
pub(crate) fn unresponsive_inline_in<'a>(
    previews: &'a [PreviewPane],
    inline: bool,
    caller_tab: &str,
) -> Option<&'a PreviewPane> {
    if !inline {
        return None;
    }
    previews.iter().find(|preview| {
        preview.inline && preview.tab_id == caller_tab && preview.stale && !preview.resumed
    })
}

/// Open `payload` (identified by `doc_key`) where the `Preview placement`
/// setting says.
///
/// In `Tab` placement this follows VS Code tab rules: jump to the document's
/// existing tab, else overwrite the one ephemeral tab, else create a tab.
///
/// In `Pane` placement there is exactly ONE viewer pane per tab, split in
/// beside the sidebar and reused for every later click. Pinning is meaningless
/// without a tab of its own, so an inline viewer is always reusable — a dirty
/// editor is protected by the viewer's own unsaved-changes prompt on the
/// control-file switch, not by refusing to route to it (refusing would split
/// the tab again on every click).
pub fn open_in_pane(
    my_pane_id: &str,
    spawn_cwd: &Path,
    doc_key: &str,
    payload: &str,
) -> Result<PreviewTarget, String> {
    let state = crate::state::load_state();
    let inline = state.preview_placement.is_inline();
    let list = ipc::call_text("pane.list", serde_json::json!({}))
        .map_err(|e| format!("preview failed: {e}"))?;
    let caller_tab_id = crate::launch::tab_of(&list, my_pane_id);
    // An unrestorable journal must never block ordinary previews in this
    // tab. The takeover path below retries the restore and reports it.
    if let Err(error) = crate::takeover::recover(&caller_tab_id) {
        eprintln!("herdr-sidebar: temporary preview restore deferred: {error}");
    }
    let list =
        ipc::call_text("pane.list", serde_json::json!({})).map_err(|error| error.to_string())?;
    // Route only within OUR space. A session-wide search reused another
    // project's ephemeral tab and focus jumped there, which reads as the
    // tree refusing to change.
    let my_workspace = crate::launch::workspace_of(&list, my_pane_id);
    sweep_orphan_controls(&list);
    let mut previews: Vec<PreviewPane> = previews_in(&list)
        .into_iter()
        .filter(|p| p.workspace_id == my_workspace)
        .collect();
    for action in stale_cleanup(&previews, &list) {
        match action {
            StaleCleanup::CloseTab { tab_id, control } => {
                remove_control_file(&control);
                let _ = ipc::call_text("tab.close", serde_json::json!({ "tab_id": tab_id }));
            }
            StaleCleanup::ClosePane { pane_id, control } => {
                remove_control_file(&control);
                let _ = ipc::call_text("pane.close", serde_json::json!({ "pane_id": pane_id }));
            }
        }
    }
    if let Some(frozen) = unresponsive_inline_in(&previews, inline, &caller_tab_id) {
        // Never wait here and never kill it: queue the document for when it
        // responds (its own unsaved-changes prompt still guards a dirty buffer).
        let _ = write_scratch_file(&frozen.control, payload);
        return Err(
            "the preview in this tab is not responding; it will show this file when it does \
             (or close its pane from herdr)"
                .into(),
        );
    }
    previews.retain(|preview| routable(preview, inline, &caller_tab_id));
    previews.sort_by(|a, b| a.tab_id.cmp(&b.tab_id).then(a.pane_id.cmp(&b.pane_id)));
    let origin_tab_id = preview_origin_tab(&previews, &caller_tab_id);

    // 1. Already open — jump to it, pinned or not.
    if let Some(p) = preview_for_doc(&previews, doc_key) {
        write_scratch_file(&p.control, payload).map_err(|e| format!("preview failed: {e}"))?;
        remember_origin(&p.pane_id, &origin_tab_id);
        if !inline {
            focus_tab_for_client(&p.tab_id, Some(&p.pane_id));
        }
        return Ok(PreviewTarget {
            pane_id: p.pane_id,
            tab_id: p.tab_id,
            origin_tab_id,
            inline,
        });
    }

    // 2. Overwrite the ephemeral tab (inline: the tab's one viewer pane).
    if let Some(p) = reusable_preview(&previews, inline) {
        write_scratch_file(&p.control, payload).map_err(|e| format!("preview failed: {e}"))?;
        remember_origin(&p.pane_id, &origin_tab_id);
        if !inline {
            focus_tab_for_client(&p.tab_id, Some(&p.pane_id));
        }
        return Ok(PreviewTarget {
            pane_id: p.pane_id,
            tab_id: p.tab_id,
            origin_tab_id,
            inline,
        });
    }

    // 3. Nothing reusable — a pane beside the sidebar, or a tab of its own.
    if state.preview_placement == crate::state::PreviewPlacement::Replace {
        crate::takeover::open(
            my_pane_id,
            spawn_cwd,
            doc_key,
            payload,
            &caller_tab_id,
            state.dock_right,
            state.sidebar_width,
        )
    } else if inline {
        spawn_inline_pane(
            my_pane_id,
            spawn_cwd,
            doc_key,
            payload,
            &caller_tab_id,
            state.dock_right,
            state.sidebar_width,
        )
    } else {
        spawn_preview_tab(my_pane_id, spawn_cwd, doc_key, payload, &origin_tab_id)
    }
}

/// Where a preview request landed. Handed back so a double click can pin
/// exactly the tab its first click used — searching by document key would
/// race the viewer, which only stamps `hs-preview-path` once it has started.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreviewTarget {
    pub pane_id: String,
    pub tab_id: String,
    pub origin_tab_id: String,
    /// The viewer shares the caller's tab, so it has no tab of its own to pin
    /// or rename.
    pub inline: bool,
}

/// Mark a preview's tab pinned: wait briefly for a clean viewer to acknowledge
/// the first click, then stamp the token so it stops being reusable. Dirty
/// editors deliberately do not acknowledge a switch until the user resolves
/// their unsaved-change prompt. Idempotent.
///
/// Inline placement has no second tab for the next file to land in, so there
/// is nothing to pin — report success so a double click stays a plain
/// "show me this" instead of raising a bogus confirmation warning.
pub fn pin_target(target: &PreviewTarget, doc_key: &str) -> bool {
    if target.inline {
        return true;
    }
    let deadline = Instant::now() + Duration::from_millis(800);
    loop {
        let Ok(list) = ipc::call_text("pane.list", serde_json::json!({})) else {
            return false;
        };
        if target_is_showing(&previews_in(&list), target, doc_key) {
            break;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let _ = ipc::call_text(
        "pane.report_metadata",
        serde_json::json!({
            "pane_id": target.pane_id,
            "source": METADATA_SOURCE,
            "tokens": { TOKEN_PINNED: "1" },
        }),
    );
    let _ = ipc::call_text(
        "tab.rename",
        serde_json::json!({ "tab_id": target.tab_id, "label": tab_label(doc_key, true) }),
    );
    true
}

pub(super) fn target_is_showing(
    previews: &[PreviewPane],
    target: &PreviewTarget,
    doc_key: &str,
) -> bool {
    let expected = document_token(doc_key);
    previews.iter().any(|preview| {
        !preview.stale && preview.pane_id == target.pane_id && preview.doc_token == expected
    })
}

/// Spawn a preview in a tab of its own. The viewer is the new tab's ROOT
/// pane (`tab.create` with the viewer's cwd/env), so the origin tab is never
/// split into and never has a pane moved out of it — on herdr 0.9 those two
/// layout changes reached the client as a visible flicker, and its re-fit of
/// the origin tab lagged. The `tab.created` hook docks a sidebar alongside,
/// so the tree stays reachable.
pub(super) fn spawn_preview_tab(
    my_pane_id: &str,
    spawn_cwd: &Path,
    doc_key: &str,
    payload: &str,
    origin_tab_id: &str,
) -> Result<PreviewTarget, String> {
    let (new_pane, tab_id, control) = create_viewer_tab(my_pane_id, spawn_cwd, doc_key, payload)?;
    if !mark_dedicated_preview(&new_pane) {
        cleanup_moved_spawn(&new_pane, &tab_id, &control);
        return Err("preview tab could not record ownership".into());
    }
    remember_origin(&new_pane, origin_tab_id);
    if !start_viewer_pane(&new_pane) {
        cleanup_moved_spawn(&new_pane, &tab_id, &control);
        return Err("preview process failed to start".into());
    }
    // Bring the client along. `tab.create` ran with `focus: false` so this
    // is a real focus transition — the only kind a 0.9 client follows.
    focus_tab_for_client(&tab_id, Some(&new_pane));
    Ok(PreviewTarget {
        pane_id: new_pane,
        tab_id,
        origin_tab_id: origin_tab_id.to_string(),
        inline: false,
    })
}

/// Spawn the tab's one inline viewer pane, beside the sidebar on the side
/// away from its dock edge, and leave focus in the sidebar: the preview is
/// visible right there, so stealing focus would only stop the user from
/// walking the tree with the arrow keys.
pub(crate) fn spawn_inline_pane(
    my_pane_id: &str,
    spawn_cwd: &Path,
    doc_key: &str,
    payload: &str,
    caller_tab_id: &str,
    dock_right: bool,
    sidebar_cols: u16,
) -> Result<PreviewTarget, String> {
    let (new_pane, control) = spawn_viewer_pane(
        my_pane_id,
        spawn_cwd,
        doc_key,
        payload,
        Some(InlineSpawn {
            dock_right,
            sidebar_cols,
        }),
    )?;
    // A swap moves the FOCUSED SLOT's occupant, not the focus: when the plan
    // swapped us out of our own slot, focus is now sitting on the brand-new
    // pane. Put it back before the shell there starts consuming keystrokes.
    let _ = ipc::call_text("pane.focus", serde_json::json!({ "pane_id": my_pane_id }));
    remember_origin(&new_pane, caller_tab_id);
    if !start_viewer_pane(&new_pane) {
        cleanup_spawn(&new_pane, &control);
        return Err("preview process failed to start".into());
    }
    Ok(PreviewTarget {
        pane_id: new_pane,
        tab_id: caller_tab_id.to_string(),
        origin_tab_id: caller_tab_id.to_string(),
        inline: true,
    })
}

pub(super) fn remember_origin(pane_id: &str, tab_id: &str) {
    if tab_id.is_empty() {
        return;
    }
    let _ = ipc::call_text(
        "pane.report_metadata",
        serde_json::json!({
            "pane_id": pane_id,
            "source": METADATA_SOURCE,
            "tokens": { TOKEN_ORIGIN_TAB: tab_id },
        }),
    );
}

/// How the sidebar's Esc treats this tab's viewer.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum EscClose {
    /// Ask the viewer to close itself, so a dirty editor can confirm first.
    Request,
    /// A label-only pane from a server resume: provably no process left.
    Kill,
}

/// Only a resumed husk (no heartbeat token at all) is killed. A stale stamp
/// may be a suspended or stalled viewer with unsaved edits.
pub(super) fn esc_close_action(stale: bool, resumed: bool) -> EscClose {
    if stale && resumed {
        EscClose::Kill
    } else {
        EscClose::Request
    }
}

/// Ask this tab's viewer to close (Esc from the sidebar). A viewer owns its
/// close so an editor with unsaved changes can confirm first. Returns a
/// notice for the sidebar when the viewer does not respond.
pub fn close_in_tab(my_pane_id: &str) -> Option<String> {
    let Ok(json) = ipc::call_text("pane.list", serde_json::json!({})) else {
        return None;
    };
    let tab = crate::launch::tab_of(&json, my_pane_id);
    let Some((id, stale)) = viewer_pane_in_tab(&json, my_pane_id) else {
        // Nothing to close, but an orphaned takeover journal (its viewer was
        // closed from herdr) can still bring the working panes back.
        return crate::takeover::recover(&tab)
            .err()
            .map(|error| format!("cannot restore the working panes: {error}"));
    };
    let preview = previews_in(&json)
        .into_iter()
        .find(|preview| preview.pane_id == id);
    let resumed = preview.as_ref().is_some_and(|preview| preview.resumed);
    match esc_close_action(stale, resumed) {
        EscClose::Kill => {
            match preview {
                Some(preview)
                    if (preview.dedicated || preview.resumed)
                        && tab_is_plugin_only(&json, &preview.tab_id) =>
                {
                    close_preview_tab(&preview);
                }
                _ => {
                    let _ = ipc::call_text("pane.close", serde_json::json!({ "pane_id": id }));
                }
            }
            crate::takeover::recover(&tab)
                .err()
                .map(|error| format!("cannot restore the working panes: {error}"))
        }
        EscClose::Request => {
            let control = preview
                .map(|preview| preview.control)
                .unwrap_or_else(|| control_path_for_pane(&id));
            let _ = write_scratch_file(&control, "close");
            // No waiting: the request applies as soon as the viewer responds.
            stale.then(|| {
                "preview is not responding; it will close when it does (or close its pane \
                 from herdr)"
                    .to_string()
            })
        }
    }
}

/// The viewer pane in the same tab, by metadata token, plus whether its
/// heartbeat says it is DEAD (`(pane_id, stale)`).
pub(super) fn viewer_pane_in_tab(pane_list_json: &str, my_pane_id: &str) -> Option<(String, bool)> {
    #[derive(serde::Deserialize)]
    struct Msg {
        result: Res,
    }
    #[derive(serde::Deserialize)]
    struct Res {
        #[serde(default)]
        panes: Vec<Pane>,
    }
    #[derive(serde::Deserialize)]
    struct Pane {
        pane_id: Option<String>,
        tab_id: Option<String>,
        label: Option<String>,
        #[serde(default)]
        tokens: serde_json::Map<String, serde_json::Value>,
    }
    let msg: Msg = serde_json::from_str(pane_list_json.trim_start_matches('\u{feff}')).ok()?;
    let panes = &msg.result.panes;
    let my_tab = panes
        .iter()
        .find(|p| p.pane_id.as_deref() == Some(my_pane_id))?
        .tab_id
        .clone()?;
    // Token match finds a live viewer; a preview-labelled pane WITHOUT the
    // token is a resumed corpse (labels survive server restarts, tokens
    // don't) — report it too, with a missing token, so the stale check
    // below flags it and the caller closes it instead of spawning a twin.
    let viewer = panes
        .iter()
        .filter(|p| p.tab_id.as_deref() == Some(my_tab.as_str()))
        .find(|p| {
            p.tokens.contains_key(METADATA_SOURCE)
                || p.label
                    .as_deref()
                    .is_some_and(crate::launch::is_preview_label)
        })?;
    let id = viewer.pane_id.clone()?;
    let now = crate::state::unix_now();
    let stale = viewer
        .tokens
        .get(METADATA_SOURCE)
        .and_then(|v| v.as_str())
        .and_then(|s| s.parse::<u64>().ok())
        .map(|ts| now.saturating_sub(ts) > crate::launch::HEARTBEAT_STALE_SECS)
        .unwrap_or(true);
    Some((id, stale))
}

pub const TOKEN_PATH: &str = "hs-preview-path";
pub const TOKEN_PINNED: &str = "hs-preview-pinned";
pub const TOKEN_CONTROL: &str = "hs-preview-control";
pub const TOKEN_DEDICATED: &str = "hs-preview-dedicated";
pub const TOKEN_ORIGIN_TAB: &str = "hs-preview-origin-tab";
/// This viewer shares the sidebar's tab instead of owning one
/// (`PreviewPlacement::Pane`). Routing needs it on the PANE so flipping the
/// setting cannot hand a tab-mode click an inline pane, or the reverse.
pub const TOKEN_INLINE: &str = "hs-preview-inline";

/// A live preview pane and the document it is showing. State lives on the
/// pane, so it cannot outlive what it describes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreviewPane {
    pub pane_id: String,
    pub tab_id: String,
    /// The space this preview belongs to. Routing is scoped to it: the
    /// ephemeral tab is per project, and reusing another workspace's would
    /// yank focus into a different project.
    pub workspace_id: String,
    pub doc_token: String,
    pub pinned: bool,
    pub control: PathBuf,
    pub stale: bool,
    pub dedicated: bool,
    /// Shares the sidebar's tab (see [`TOKEN_INLINE`]).
    pub inline: bool,
    pub origin_tab_id: String,
    /// Herdr restored the pane label but not its process metadata. This is a
    /// dead shell left behind by server resume, not a live unsaved editor.
    pub resumed: bool,
}

/// Every preview pane in the session, from one `pane.list` payload.
pub(crate) fn previews_in(pane_list_json: &str) -> Vec<PreviewPane> {
    #[derive(serde::Deserialize)]
    struct Msg {
        result: Res,
    }
    #[derive(serde::Deserialize)]
    struct Res {
        #[serde(default)]
        panes: Vec<Pane>,
    }
    #[derive(serde::Deserialize)]
    struct Pane {
        pane_id: Option<String>,
        tab_id: Option<String>,
        workspace_id: Option<String>,
        label: Option<String>,
        #[serde(default)]
        tokens: std::collections::BTreeMap<String, serde_json::Value>,
    }
    let Ok(msg) = serde_json::from_str::<Msg>(crate::launch::strip_bom(pane_list_json)) else {
        return Vec::new();
    };
    msg.result
        .panes
        .into_iter()
        .filter_map(|p| {
            let preview_label = p
                .label
                .as_deref()
                .is_some_and(crate::launch::is_preview_label);
            let raw_doc_token = p.tokens.get(TOKEN_PATH).and_then(|value| value.as_str());
            if raw_doc_token.is_none() && !preview_label {
                return None;
            }
            let doc_token = raw_doc_token
                .map(|raw| {
                    if raw.len() == 16 && raw.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                        raw.to_string()
                    } else {
                        document_token(raw)
                    }
                })
                .unwrap_or_default();
            let pane_id = p.pane_id?;
            let control = p
                .tokens
                .get(TOKEN_CONTROL)
                .and_then(|value| value.as_str())
                .map(control_from_token)
                .unwrap_or_else(|| control_path_for_pane(&pane_id));
            let heartbeat = p
                .tokens
                .get(METADATA_SOURCE)
                .and_then(|value| value.as_str())
                .and_then(|value| value.parse::<u64>().ok());
            let resumed = preview_label && heartbeat.is_none();
            let stale = heartbeat
                .map(|stamp| {
                    crate::state::unix_now().saturating_sub(stamp)
                        > crate::launch::HEARTBEAT_STALE_SECS
                })
                .unwrap_or(true);
            Some(PreviewPane {
                pane_id,
                tab_id: p.tab_id?,
                workspace_id: p.workspace_id.unwrap_or_default(),
                doc_token,
                pinned: p.tokens.contains_key(TOKEN_PINNED),
                control,
                stale,
                dedicated: p.tokens.contains_key(TOKEN_DEDICATED),
                inline: p.tokens.contains_key(TOKEN_INLINE),
                origin_tab_id: p
                    .tokens
                    .get(TOKEN_ORIGIN_TAB)
                    .and_then(|value| value.as_str())
                    .unwrap_or_default()
                    .to_string(),
                resumed,
            })
        })
        .collect()
}

pub(super) fn tab_is_plugin_only(pane_list_json: &str, tab_id: &str) -> bool {
    #[derive(serde::Deserialize)]
    struct Msg {
        result: Res,
    }
    #[derive(serde::Deserialize)]
    struct Res {
        #[serde(default)]
        panes: Vec<Pane>,
    }
    #[derive(serde::Deserialize)]
    struct Pane {
        tab_id: Option<String>,
        label: Option<String>,
        #[serde(default)]
        tokens: std::collections::BTreeMap<String, serde_json::Value>,
    }
    let Ok(msg) = serde_json::from_str::<Msg>(crate::launch::strip_bom(pane_list_json)) else {
        return false;
    };
    let panes: Vec<_> = msg
        .result
        .panes
        .into_iter()
        .filter(|pane| pane.tab_id.as_deref() == Some(tab_id))
        .collect();
    let resumed_preview = panes.iter().any(|pane| {
        pane.label
            .as_deref()
            .is_some_and(crate::launch::is_preview_label)
            && !pane.tokens.contains_key(METADATA_SOURCE)
    });
    !panes.is_empty()
        && panes.iter().all(|pane| {
            pane.tokens.contains_key(METADATA_SOURCE)
                || pane.tokens.contains_key("herdr-sidebar-explorer")
                || pane.tokens.contains_key("herdr-sidebar-git")
                || pane
                    .label
                    .as_deref()
                    .is_some_and(crate::launch::is_preview_label)
                || (resumed_preview
                    && matches!(
                        pane.label.as_deref(),
                        Some("Sidebar" | "Explorer" | "Source Control")
                    ))
        })
}

/// The tab already showing `doc_key`, pinned or not — checked FIRST so
/// re-selecting an open file jumps instead of clobbering the ephemeral tab.
pub(super) fn preview_for_doc(previews: &[PreviewPane], doc_key: &str) -> Option<PreviewPane> {
    let expected = document_token(doc_key);
    previews
        .iter()
        .find(|p| !p.stale && p.doc_token == expected)
        .cloned()
}

/// The ephemeral tab, if one exists. Pinned tabs are never overwritten —
/// except inline, where the pane IS the tab's single viewer and pinning never
/// happens (see [`open_in_pane`]).
pub(super) fn reusable_preview(previews: &[PreviewPane], inline: bool) -> Option<PreviewPane> {
    previews
        .iter()
        .find(|p| !p.stale && (inline || !p.pinned))
        .cloned()
}

/// An ephemeral preview's sidebar is itself a valid launch surface. Preserve
/// the tab that originally opened it rather than recording the preview tab as
/// its own return destination. A pinned preview is a normal caller tab.
pub(super) fn preview_origin_tab(previews: &[PreviewPane], caller_tab_id: &str) -> String {
    previews
        .iter()
        .find(|preview| {
            !preview.stale
                && !preview.pinned
                && preview.tab_id == caller_tab_id
                && !preview.origin_tab_id.is_empty()
        })
        .map(|preview| preview.origin_tab_id.clone())
        .unwrap_or_else(|| caller_tab_id.to_string())
}

/// Split a viewer pane directly to the caller's right: split the right
/// NEIGHBOR and swap the fresh pane into its left slot (split only goes
/// right/down), so the layout reads sidebar | preview | rest.
/// Geometry inputs for an inline spawn: which edge the sidebar is docked at
/// and how wide it wants to stay.
#[derive(Clone, Copy)]
pub(super) struct InlineSpawn {
    pub(super) dock_right: bool,
    pub(super) sidebar_cols: u16,
}

/// One `pane.split` invocation: what to split, the ORIGINAL pane's share, and
/// whether the fresh pane has to be swapped into the split target's slot.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct SplitPlan {
    pub(super) target: String,
    pub(super) ratio: f64,
    pub(super) swap: bool,
}

/// A legal self-split when `pane.layout` cannot describe the real geometry.
/// Keep the historical 30% sidebar share and mirror the split for a right
/// dock: after swapping occupants, the sidebar lands in the 30% right slot.
pub(super) fn fallback_inline_split_plan(pane_id: &str, inline: InlineSpawn) -> SplitPlan {
    SplitPlan {
        target: pane_id.to_string(),
        ratio: if inline.dock_right { 0.7 } else { 0.3 },
        swap: inline.dock_right,
    }
}

pub(super) fn spawn_viewer_pane(
    my_pane_id: &str,
    spawn_cwd: &Path,
    doc_key: &str,
    payload: &str,
    inline: Option<InlineSpawn>,
) -> Result<(String, PathBuf), String> {
    crate::rundir::ensure_private(&scratch_dir()).map_err(|e| format!("preview failed: {e}"))?;
    let control = fresh_control_path();
    write_scratch_file(&control, payload).map_err(|e| format!("preview failed: {e}"))?;
    let layout = ipc::call_text("pane.layout", serde_json::json!({ "pane_id": my_pane_id })).ok();
    let plan = match inline {
        Some(inline) => layout
            .as_deref()
            .and_then(|json| inline_split_plan(json, my_pane_id, inline))
            .unwrap_or_else(|| fallback_inline_split_plan(my_pane_id, inline)),
        // Tab placement: the pane is moved out immediately, so this geometry
        // only has to be legal, never pretty.
        None => {
            let neighbor = layout
                .as_deref()
                .and_then(|json| side_neighbor(json, my_pane_id, false));
            match neighbor {
                Some(target) => SplitPlan {
                    target,
                    ratio: 0.5,
                    swap: true,
                },
                None => SplitPlan {
                    target: my_pane_id.to_string(),
                    ratio: 0.3,
                    swap: false,
                },
            }
        }
    };
    let response = ipc::call_text(
        "pane.split",
        serde_json::json!({
            "target_pane_id": plan.target,
            "direction": "right",
            "ratio": plan.ratio,
            "focus": false,
            "cwd": spawn_cwd.display().to_string(),
            "env": preview_spawn_env(&control, inline.is_some()),
        }),
    );
    let new_pane = response
        .ok()
        .and_then(|r| crate::launch::split_pane_id(&r))
        .ok_or_else(|| {
            remove_control_file(&control);
            "preview pane failed to open".to_string()
        })?;
    if plan.swap
        && !ipc::call_text(
            "pane.swap",
            serde_json::json!({ "source_pane_id": new_pane, "target_pane_id": plan.target }),
        )
        .is_ok_and(|response| ipc_succeeded(&response))
    {
        cleanup_spawn(&new_pane, &control);
        return Err("preview pane could not be positioned".into());
    }
    register_viewer_pane(&new_pane, &control, doc_key, inline.is_some())?;
    Ok((new_pane, control))
}

/// Spawn the viewer's shell pane as the ROOT pane of a brand-new tab. This is
/// the tab-placement counterpart of `spawn_viewer_pane`: nothing is split into
/// the origin tab and nothing is moved out of it again, so the tab the user
/// clicked from never changes shape (herdr 0.9 clients redraw those two
/// layout changes as a visible flicker, and re-fit lazily). `tab.create`
/// takes the same cwd/env as `pane.split`, so the root pane is driven exactly
/// like a split one; `focus: false` keeps the later `pane.focus` a real
/// transition. Returns (pane_id, tab_id, control).
pub(super) fn create_viewer_tab(
    my_pane_id: &str,
    spawn_cwd: &Path,
    doc_key: &str,
    payload: &str,
) -> Result<(String, String, PathBuf), String> {
    crate::rundir::ensure_private(&scratch_dir()).map_err(|e| format!("preview failed: {e}"))?;
    let control = fresh_control_path();
    write_scratch_file(&control, payload).map_err(|e| format!("preview failed: {e}"))?;
    let workspace_id = ipc::call_text("pane.list", serde_json::json!({}))
        .map(|list| crate::launch::workspace_of(&list, my_pane_id))
        .unwrap_or_default();
    let mut params = serde_json::json!({
        "label": tab_label(doc_key, false),
        "focus": false,
        "cwd": spawn_cwd.display().to_string(),
        "env": preview_spawn_env(&control, false),
    });
    if !workspace_id.is_empty() {
        params["workspace_id"] = serde_json::Value::String(workspace_id);
    }
    let response = ipc::call_text("tab.create", params).ok();
    let Some((tab_id, new_pane)) = response
        .as_deref()
        .and_then(crate::launch::created_tab_root_pane)
    else {
        remove_control_file(&control);
        return Err("preview tab failed to open".into());
    };
    if let Err(error) = register_viewer_pane(&new_pane, &control, doc_key, false) {
        let _ = ipc::call_text("tab.close", serde_json::json!({ "tab_id": tab_id }));
        return Err(error);
    }
    Ok((new_pane, tab_id, control))
}

/// Stamp a freshly spawned shell pane as ours: the document/control tokens
/// the sidebar routes clicks by, plus the "Preview" label. Closes the pane
/// (and drops the control file) when the stamp does not land, so an unowned
/// shell never lingers.
pub(super) fn register_viewer_pane(
    new_pane: &str,
    control: &Path,
    doc_key: &str,
    inline: bool,
) -> Result<(), String> {
    let mut tokens = serde_json::json!({
        METADATA_SOURCE: crate::state::unix_now().to_string(),
        TOKEN_PATH: document_token(doc_key),
        TOKEN_CONTROL: control_token(control),
    });
    if inline {
        tokens[TOKEN_INLINE] = serde_json::Value::String("1".into());
    }
    if !ipc::call_text(
        "pane.report_metadata",
        serde_json::json!({
            "pane_id": new_pane,
            "source": METADATA_SOURCE,
            "tokens": tokens,
        }),
    )
    .is_ok_and(|response| ipc_succeeded(&response))
    {
        cleanup_spawn(new_pane, control);
        return Err("preview pane could not be identified".into());
    }
    let _ = ipc::call_text(
        "pane.rename",
        serde_json::json!({ "pane_id": new_pane, "label": "Preview" }),
    );
    Ok(())
}

pub(super) fn start_viewer_pane(pane_id: &str) -> bool {
    let command = crate::host::shell_line(&["--preview"]);
    ipc::call_text(
        "pane.send_input",
        serde_json::json!({ "pane_id": pane_id, "text": command, "keys": ["Enter"] }),
    )
    .is_ok_and(|response| ipc_succeeded(&response))
}

pub(super) fn mark_dedicated_preview(pane_id: &str) -> bool {
    ipc::call_text(
        "pane.report_metadata",
        serde_json::json!({
            "pane_id": pane_id,
            "source": METADATA_SOURCE,
            "tokens": { TOKEN_DEDICATED: "1" },
        }),
    )
    .is_ok_and(|response| ipc_succeeded(&response))
}

pub(super) fn cleanup_spawn(pane_id: &str, control: &Path) {
    remove_control_file(control);
    let _ = ipc::call_text("pane.close", serde_json::json!({ "pane_id": pane_id }));
}

pub(super) fn cleanup_moved_spawn(pane_id: &str, tab_id: &str, control: &Path) {
    remove_control_file(control);
    let plugin_only = ipc::call_text("pane.list", serde_json::json!({}))
        .ok()
        .is_some_and(|list| tab_is_plugin_only(&list, tab_id));
    if plugin_only {
        let _ = ipc::call_text("tab.close", serde_json::json!({ "tab_id": tab_id }));
    } else {
        let _ = ipc::call_text("pane.close", serde_json::json!({ "pane_id": pane_id }));
    }
}

pub(super) fn ipc_succeeded(response: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(crate::launch::strip_bom(response))
        .ok()
        .is_some_and(|value| value.get("result").is_some() && value.get("error").is_none())
}

pub(super) fn pane_close_succeeded(response: std::io::Result<String>) -> bool {
    response.is_ok_and(|response| ipc_succeeded(&response))
}

pub(super) fn preview_spawn_env(control: &Path, inline: bool) -> serde_json::Value {
    let mut env = crate::state::spawn_env();
    env[crate::state::PREVIEW_CONTROL_ENV] =
        serde_json::Value::String(control.display().to_string());
    if inline {
        env[crate::state::PREVIEW_INLINE_ENV] = serde_json::Value::String("1".into());
    }
    env
}

/// Where an inline viewer pane goes: on the side of the sidebar AWAY from its
/// dock edge, so the sidebar stays on its edge and the layout reads
/// `sidebar | preview | rest` (or the mirror image when docked right).
///
/// Splitting only goes right, so the two cases differ:
/// - a neighbour on that side is split in half and the fresh pane takes the
///   slot nearest us (a right dock needs no swap: splitting the LEFT
///   neighbour already lands the new pane between it and the sidebar);
/// - with no neighbour we split ourselves and give away everything past the
///   sidebar's column target, swapping only when the sidebar must end up on
///   the right.
///
/// `None` when the layout can't be read — the caller falls back to a plain
/// self-split.
pub(super) fn inline_split_plan(
    layout_json: &str,
    pane_id: &str,
    inline: InlineSpawn,
) -> Option<SplitPlan> {
    if let Some(target) = side_neighbor(layout_json, pane_id, inline.dock_right) {
        return Some(SplitPlan {
            target,
            ratio: 0.5,
            swap: !inline.dock_right,
        });
    }
    let my_width = pane_width(layout_json, pane_id)?;
    let share = (f64::from(inline.sidebar_cols) / my_width).clamp(0.15, 0.5);
    Some(SplitPlan {
        target: pane_id.to_string(),
        // `ratio` is the ORIGINAL pane's share, and a swap moves us into the
        // other slot — so keeping the sidebar's share means asking for its
        // complement when we are about to swap.
        ratio: if inline.dock_right {
            1.0 - share
        } else {
            share
        },
        swap: inline.dock_right,
    })
}

#[derive(serde::Deserialize)]
pub(super) struct LayoutMsg {
    pub(super) result: LayoutRes,
}
#[derive(serde::Deserialize)]
pub(super) struct LayoutRes {
    pub(super) layout: LayoutTree,
}
#[derive(serde::Deserialize)]
pub(super) struct LayoutTree {
    #[serde(default)]
    pub(super) panes: Vec<LayoutPane>,
}
#[derive(serde::Deserialize)]
pub(super) struct LayoutPane {
    pub(super) pane_id: Option<String>,
    pub(super) rect: Option<LayoutRect>,
}
#[derive(serde::Deserialize)]
pub(super) struct LayoutRect {
    pub(super) x: i64,
    pub(super) y: i64,
    pub(super) width: i64,
    pub(super) height: i64,
}

pub(super) fn layout_panes(layout_json: &str) -> Option<Vec<LayoutPane>> {
    serde_json::from_str::<LayoutMsg>(layout_json.trim_start_matches('\u{feff}'))
        .ok()
        .map(|msg| msg.result.layout.panes)
}

/// Width of `pane_id`'s rect from a `pane.layout` response; `None` if it is
/// missing or degenerate.
pub(super) fn pane_width(layout_json: &str, pane_id: &str) -> Option<f64> {
    let panes = layout_panes(layout_json)?;
    let rect = panes
        .iter()
        .find(|p| p.pane_id.as_deref() == Some(pane_id))?
        .rect
        .as_ref()?;
    (rect.width > 0).then_some(rect.width as f64)
}

/// The pane directly beside `pane_id` (sharing vertical overlap), from a
/// `pane.layout` response — to its left when `on_the_left`, else its right.
pub(super) fn side_neighbor(layout_json: &str, pane_id: &str, on_the_left: bool) -> Option<String> {
    let panes = layout_panes(layout_json)?;
    let me = panes
        .iter()
        .find(|p| p.pane_id.as_deref() == Some(pane_id))?
        .rect
        .as_ref()?;
    let (my_top, my_bottom) = (me.y, me.y + me.height);
    panes
        .iter()
        .filter(|p| p.pane_id.as_deref() != Some(pane_id))
        .filter_map(|p| Some((p.pane_id.clone()?, p.rect.as_ref()?)))
        .find(|(_, r)| {
            let touches = if on_the_left {
                r.x + r.width == me.x
            } else {
                r.x == me.x + me.width
            };
            touches && r.y < my_bottom && r.y + r.height > my_top
        })
        .map(|(id, _)| id)
}

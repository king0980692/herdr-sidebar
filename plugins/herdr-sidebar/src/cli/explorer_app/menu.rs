//! The context menu and the actions its entries run.

use super::*;

impl App {
    /// Open the file context menu at the click position, targeting the row
    /// under the cursor (or the workspace root on empty space).
    pub(super) fn open_context_menu(&mut self, x: u16, y: u16) {
        let target = self.row_at(y).map(|index| {
            self.select(index);
            let row = &self.rows[index];
            (row.path.clone(), row.is_dir)
        });
        self.show_menu(x, y, target);
    }

    /// `m`: the same context menu, opened from the KEYBOARD on the current
    /// selection (issue #18 — mobile herdr clients and terminals that swallow
    /// right-click have no other way in). With nothing selected it targets the
    /// workspace root, exactly like a right-click on empty space.
    pub(super) fn open_menu_for_selection(&mut self) {
        let target = self
            .selected_row()
            .map(|row| (row.path.clone(), row.is_dir));
        let (x, y) = self.selection_anchor();
        self.show_menu(x, y, target);
    }

    /// Where a keyboard-opened popup anchors: just under the selected row when
    /// it is on screen, else the top of the body.
    pub(super) fn selection_anchor(&self) -> (u16, u16) {
        let Some(index) = self.selected else {
            return (0, self.body.top);
        };
        let visible =
            index >= self.body.offset && index < self.body.offset + usize::from(self.body.height);
        let y = if visible {
            self.body.top + (index - self.body.offset) as u16
        } else {
            self.body.top
        };
        let depth = self.rows.get(index).map(|r| r.depth).unwrap_or(0);
        let x = ((depth * 2) as u16).min(self.last_width.saturating_sub(1));
        (x, y)
    }

    /// Build and show the menu popup for a resolved target.
    pub(super) fn show_menu(&mut self, x: u16, y: u16, target: Option<(PathBuf, bool)>) {
        let in_repo = target
            .as_ref()
            .is_some_and(|(path, _)| Git::owner_of(path).is_ok());
        let entries = actions::menu_entries(
            target.as_ref().map(|(_, is_dir)| *is_dir),
            in_repo,
            actions::ssh_origin().is_some(),
        );
        let selected = entries
            .iter()
            .position(|e| matches!(e, MenuEntry::Action(..)))
            .unwrap_or(0);
        self.overlay = Some(Overlay::Menu {
            x,
            y,
            target,
            entries,
            selected,
            rect: Rect::default(),
        });
    }

    pub(super) fn activate_menu_entry(&mut self) {
        let Some(Overlay::Menu {
            target,
            entries,
            selected,
            ..
        }) = self.overlay.take()
        else {
            return;
        };
        let MenuEntry::Action(action, _) = entries[selected] else {
            return;
        };
        self.perform_menu_action(action, target);
    }

    /// A context-menu action on the selected row, straight from a key (`dd`,
    /// `R`) — the same path the menu takes.
    pub(super) fn act_on_selection(&mut self, action: MenuAction) {
        let Some(row) = self.selected_row() else {
            self.notice = Some("select something first".into());
            return;
        };
        let target = Some((row.path.clone(), row.is_dir));
        self.perform_menu_action(action, target);
    }

    pub(super) fn perform_menu_action(
        &mut self,
        action: MenuAction,
        target: Option<(PathBuf, bool)>,
    ) {
        // Creation targets: the folder itself, a file's parent, or the root.
        let create_dir = match &target {
            Some((path, true)) => path.clone(),
            Some((path, false)) => path
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| self.tree.root_path()),
            None => self.tree.root_path(),
        };
        match action {
            MenuAction::NewFile => {
                self.overlay = Some(Overlay::Prompt {
                    title: "New file".into(),
                    input: String::new(),
                    kind: PromptKind::NewFile(create_dir),
                });
            }
            MenuAction::NewFolder => {
                self.overlay = Some(Overlay::Prompt {
                    title: "New folder".into(),
                    input: String::new(),
                    kind: PromptKind::NewFolder(create_dir),
                });
            }
            MenuAction::CopyPath | MenuAction::CopyRelativePath => {
                let Some((path, _)) = &target else { return };
                let text = if action == MenuAction::CopyPath {
                    path.display().to_string()
                } else {
                    path.strip_prefix(self.tree.root_path())
                        .unwrap_or(path)
                        .display()
                        .to_string()
                };
                self.notice = Some(match actions::copy_to_clipboard(&text) {
                    Ok(actions::ClipboardWrite::Native) => format!("copied: {text}"),
                    Ok(actions::ClipboardWrite::Osc52Unacknowledged) => {
                        format!("sent to terminal clipboard: {text}")
                    }
                    Err(err) => format!("copy failed: {err}"),
                });
            }
            MenuAction::OpenInBrowser => {
                let Some((path, false)) = &target else { return };
                let Some(ip) = actions::ssh_origin().and_then(|c| actions::ssh_server_ip(&c))
                else {
                    self.notice = Some("not in an ssh / ET session: no browser to open in".into());
                    return;
                };
                self.copy_browser_link(path, &ip);
            }
            MenuAction::UploadHere => {
                let Some(ip) = actions::ssh_origin().and_then(|c| actions::ssh_server_ip(&c))
                else {
                    self.notice = Some("not in an ssh / ET session: nowhere to upload from".into());
                    return;
                };
                // Into the folder itself, a file's folder, or the root.
                self.notice = Some(match herdr_sidebar::upload::start(&create_dir, &ip) {
                    Err(err) => format!("upload server failed: {err}"),
                    Ok(url) => match actions::write_osc52_stdout(&url) {
                        Ok(_) => "upload link copied: paste it into your browser (stops after 10 min idle or Done)".into(),
                        Err(err) => format!("copy failed: {err} — link: {url}"),
                    },
                });
            }
            MenuAction::DownloadViaBrowser => {
                let Some((path, _)) = &target else { return };
                let Some(ip) = actions::ssh_origin().and_then(|c| actions::ssh_server_ip(&c))
                else {
                    self.notice = Some("not in an ssh / ET session: nowhere to download to".into());
                    return;
                };
                // The link goes to the CONNECTING machine's clipboard, so
                // straight to OSC 52 (see DownloadToLocal).
                self.notice = Some(match herdr_sidebar::serve::start(path, &ip) {
                    Err(err) => format!("download server failed: {err}"),
                    Ok(url) => match actions::write_osc52_stdout(&url) {
                        Ok(_) => {
                            "download link copied (valid 10 min): paste it into your browser".into()
                        }
                        Err(err) => format!("copy failed: {err} — link: {url}"),
                    },
                });
            }
            MenuAction::DownloadToLocal => {
                let Some((path, _)) = &target else { return };
                let user = std::env::var("USER").unwrap_or_default();
                let command = actions::ssh_origin().and_then(|conn| {
                    actions::scp_back_command(std::slice::from_ref(path), &user, &conn)
                });
                // Straight to OSC 52, never a native clipboard tool: the
                // command is for the CONNECTING machine's clipboard, and a
                // tool here would write this box's own clipboard instead.
                self.notice = Some(match command {
                    None => "not in an ssh / ET session: nowhere to download to".into(),
                    Some(cmd) => match actions::write_osc52_stdout(&cmd) {
                        Ok(_) => "scp command copied to your local clipboard: paste it in a terminal there".into(),
                        Err(err) => format!("copy failed: {err}"),
                    },
                });
            }
            MenuAction::Rename => {
                let Some((path, _)) = target else { return };
                let current = path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                self.overlay = Some(Overlay::Prompt {
                    title: "Rename".into(),
                    input: current,
                    kind: PromptKind::Rename(path),
                });
            }
            MenuAction::Delete => {
                let Some((path, is_dir)) = target else { return };
                self.overlay = Some(Overlay::ConfirmDelete { path, is_dir });
            }
            MenuAction::OpenExternal => {
                let Some((path, _)) = target else { return };
                let name = path
                    .file_name()
                    .unwrap_or(path.as_os_str())
                    .to_string_lossy();
                self.notice = Some(match actions::open_external(&path) {
                    Ok(()) => format!("opened: {name}"),
                    Err(err) => format!("open failed: {err}"),
                });
            }
            MenuAction::Stage => {
                let Some((path, _)) = target else { return };
                self.stage(&path);
            }
            MenuAction::OpenInNewTab => self.open_in_new_tab(&create_dir),
            MenuAction::Reveal => {
                let (path, directory) = target.unwrap_or_else(|| (self.tree.root_path(), true));
                actions::reveal(&path, directory);
            }
            MenuAction::ChangeFolder => self.change_folder_dialog(),
            MenuAction::ChangeFolderTyped => self.change_folder_prompt(),
        }
    }

    /// Render the context-menu popup near its anchor, clamped inside the pane,
    /// and remember its rect for mouse hit-testing.
    pub(super) fn draw_menu(&mut self, frame: &mut Frame) {
        let Some(Overlay::Menu {
            x,
            y,
            entries,
            selected,
            rect,
            ..
        }) = self.overlay.as_mut()
        else {
            return;
        };
        let area = frame.area();
        let label_width = entries
            .iter()
            .map(|e| match e {
                MenuEntry::Action(_, label) => label.chars().count(),
                MenuEntry::Separator => 0,
            })
            .max()
            .unwrap_or(0) as u16;
        let width = (label_width + 4).min(area.width);
        let height = (entries.len() as u16 + 2).min(area.height);
        let px = (*x).min(area.width.saturating_sub(width));
        let py = (*y + 1).min(area.height.saturating_sub(height));
        let popup = Rect::new(px, py, width, height);
        *rect = popup;

        let items: Vec<ListItem> = entries
            .iter()
            .enumerate()
            .map(|(i, entry)| match entry {
                MenuEntry::Separator => {
                    ListItem::new(Line::from("─".repeat(usize::from(width - 2)).dim()))
                }
                MenuEntry::Action(_, label) => {
                    let line = Line::raw(format!(" {label}"));
                    if i == *selected {
                        ListItem::new(line).style(selection_style(true))
                    } else {
                        ListItem::new(line)
                    }
                }
            })
            .collect();
        frame.render_widget(Clear, popup);
        frame.render_widget(
            List::new(items)
                .block(ratatui::widgets::Block::bordered().border_style(Style::default().dim())),
            popup,
        );
    }
}

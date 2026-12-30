//! The settings page: its rows, toggles and drawing.

use super::*;

impl App {
    pub(super) fn open_settings(&mut self) {
        if herdr_sidebar::host::is_dock() {
            self.notice = Some("Settings: herdr's settings page, Files section".into());
            return;
        }
        herdr_sidebar::updates::check();
        self.suspend_search_for_modal();
        self.overlay = Some(Overlay::Settings {
            selected: 0,
            rect: Rect::default(),
            scroll: 0,
        });
    }

    /// The modal's rows for the current state.
    pub(super) fn settings_rows(&self) -> Vec<SettingRow> {
        let update = herdr_sidebar::updates::row();
        vec![
            (
                Setting::Version,
                "Sidebar version",
                herdr_sidebar::updates::VERSION.into(),
                false,
            ),
            (Setting::Update, update.0, update.1, update.2),
            (
                Setting::UnifiedSidebar,
                "Unified sidebar",
                if self.merged() { "on" } else { "off" }.to_string(),
                self.other_exe.is_some(),
            ),
            (
                Setting::DockRight,
                "Dock on the right",
                if self.sidebar_state.dock_right {
                    "on"
                } else {
                    "off"
                }
                .to_string(),
                true,
            ),
            (
                Setting::SidebarWidth,
                "Sidebar width",
                format!("{} cols", self.sidebar_state.sidebar_width),
                true,
            ),
            (
                Setting::AutoHideBelow,
                "Auto-hide below",
                sidebar::auto_hide_below_label(self.sidebar_state.auto_hide_below),
                true,
            ),
            (
                Setting::IconTheme,
                "Icon theme",
                match self.theme {
                    IconTheme::Material => "material",
                    IconTheme::Emoji => "emoji",
                }
                .to_string(),
                true,
            ),
            (
                Setting::ColorTheme,
                "Color theme",
                self.sidebar_state.color_theme.label().to_string(),
                true,
            ),
            {
                let (label, value) = self.sidebar_state.syntax_theme_row();
                (Setting::SyntaxTheme, label, value, true)
            },
            (
                Setting::PreviewPlacement,
                "Preview opens in",
                self.sidebar_state.preview_placement.label().to_string(),
                true,
            ),
            (
                Setting::CustomEditorCommand,
                "Custom editor...",
                actions::configured_editor()
                    .map(|command| truncate_to(command, 24))
                    .unwrap_or_else(|| "not set".into()),
                true,
            ),
            (
                Setting::CustomEditorClick,
                "Use editor on click",
                if self.sidebar_state.custom_editor_on_click {
                    "on"
                } else {
                    "off"
                }
                .to_string(),
                actions::configured_editor().is_some(),
            ),
            (
                Setting::HiddenFiles,
                "Hidden files",
                if self.tree.show_hidden {
                    "shown"
                } else {
                    "hidden"
                }
                .to_string(),
                true,
            ),
            (
                Setting::Hotkeys,
                "Footer hotkeys",
                if self.show_hotkeys() {
                    "shown"
                } else {
                    "hidden"
                }
                .to_string(),
                true,
            ),
            (
                Setting::LetterHotkeys,
                sidebar::LETTER_HOTKEYS_LABEL,
                if self.sidebar_state.letter_hotkeys {
                    "on"
                } else {
                    "off"
                }
                .into(),
                true,
            ),
            (
                Setting::AutoOpen,
                "Auto-open sidebar",
                if self.sidebar_state.auto_open {
                    "on"
                } else {
                    "off"
                }
                .to_string(),
                true,
            ),
            (
                Setting::CloseLonelyTab,
                sidebar::CLOSE_LONELY_TAB_LABEL,
                if self.sidebar_state.close_lonely_tab {
                    "on"
                } else {
                    "off"
                }
                .to_string(),
                true,
            ),
            (
                Setting::StrictToggle,
                "Strict toggle",
                if self.sidebar_state.strict_toggle {
                    "on"
                } else {
                    "off"
                }
                .to_string(),
                true,
            ),
            (
                Setting::SyncView,
                "Same view everywhere",
                if self.sidebar_state.sync_view {
                    "on"
                } else {
                    "off"
                }
                .to_string(),
                true,
            ),
            (
                Setting::FocusOnOpen,
                "Focus on open",
                if self.sidebar_state.focus_on_open {
                    "on"
                } else {
                    "off"
                }
                .to_string(),
                true,
            ),
            (
                Setting::FollowCwd,
                "Follow pane folder",
                sidebar::follow_cwd_setting_value(self.sidebar_state.follow_cwd),
                true,
            ),
            (
                Setting::GitDecorations,
                "Git decorations",
                if self.sidebar_state.git_deco {
                    "on"
                } else {
                    "off"
                }
                .to_string(),
                true,
            ),
            (
                Setting::GitFooter,
                "Git footer",
                if self.sidebar_state.show_git_footer {
                    "shown"
                } else {
                    "hidden"
                }
                .to_string(),
                true,
            ),
            (
                Setting::ConfirmGitOps,
                gitconfirm::SETTING_LABEL,
                if self.sidebar_state.confirm_git_ops {
                    "on"
                } else {
                    "off"
                }
                .to_string(),
                true,
            ),
            (
                Setting::Folder,
                "Change folder…",
                self.tree.root_name(),
                true,
            ),
        ]
    }

    pub(super) fn toggle_setting(&mut self, index: usize) {
        let rows = self.settings_rows();
        let Some(row) = rows.get(index) else { return };
        let (setting, enabled) = (row.0, row.3);
        if !enabled {
            return;
        }
        match setting {
            Setting::Version => {}
            Setting::Update => {
                self.notice = Some(
                    herdr_sidebar::updates::activate()
                        .map(|_| "Update requested".into())
                        .unwrap_or_else(|error| error),
                );
            }
            Setting::UnifiedSidebar => {
                // The pane layout changes underneath the modal; close it.
                self.overlay = None;
                let on = !self.merged();
                self.set_unified(on);
            }
            Setting::DockRight => {
                self.sidebar_state =
                    sidebar::update_state(|state| state.dock_right = !state.dock_right);
            }
            Setting::SidebarWidth => self.adjust_sidebar_width(true),
            Setting::AutoHideBelow => self.adjust_auto_hide_below(true),
            Setting::IconTheme => self.set_theme(self.theme.toggled()),
            Setting::ColorTheme => {
                self.sidebar_state = sidebar::update_state(|state| {
                    state.color_theme = state.color_theme.next();
                });
                set_color_theme(self.sidebar_state.color_theme);
            }
            Setting::SyntaxTheme => {
                self.sidebar_state = sidebar::update_state(sidebar::State::cycle_syntax_theme);
            }
            Setting::PreviewPlacement => {
                self.sidebar_state = sidebar::update_state(|state| {
                    state.preview_placement = state.preview_placement.other();
                });
            }
            Setting::CustomEditorCommand => {
                self.overlay = Some(Overlay::Prompt {
                    title: "Custom editor".into(),
                    input: actions::configured_editor().unwrap_or_default(),
                    kind: PromptKind::CustomEditor,
                });
            }
            Setting::CustomEditorClick => {
                self.sidebar_state = sidebar::update_state(|state| {
                    state.custom_editor_on_click = !state.custom_editor_on_click;
                });
            }
            Setting::HiddenFiles => {
                self.tree.show_hidden = !self.tree.show_hidden;
                self.invalidate_quick_index();
                self.rebuild();
            }
            Setting::Hotkeys => {
                self.sidebar_state =
                    sidebar::update_state(|state| state.show_hotkeys = !state.show_hotkeys);
            }
            Setting::LetterHotkeys => {
                self.sidebar_state =
                    sidebar::update_state(|state| state.letter_hotkeys = !state.letter_hotkeys);
            }
            Setting::AutoOpen => {
                self.sidebar_state =
                    sidebar::update_state(|state| state.auto_open = !state.auto_open);
            }
            Setting::CloseLonelyTab => {
                self.sidebar_state = sidebar::update_state(|state| {
                    state.close_lonely_tab = !state.close_lonely_tab;
                });
            }
            Setting::StrictToggle => {
                self.sidebar_state =
                    sidebar::update_state(|state| state.strict_toggle = !state.strict_toggle);
            }
            Setting::SyncView => {
                self.sidebar_state =
                    sidebar::update_state(|state| state.sync_view = !state.sync_view);
            }
            Setting::FocusOnOpen => {
                self.sidebar_state =
                    sidebar::update_state(|state| state.focus_on_open = !state.focus_on_open);
            }
            Setting::FollowCwd => {
                self.sidebar_state =
                    sidebar::update_state(|state| state.follow_cwd = !state.follow_cwd);
                self.sidebar_activity.borrow_mut().reset_follower();
            }
            Setting::GitDecorations => {
                self.sidebar_state =
                    sidebar::update_state(|state| state.git_deco = !state.git_deco);
                self.rediscover_repos();
                self.request_decorations(true);
            }
            Setting::GitFooter => {
                self.sidebar_state = sidebar::update_state(|state| {
                    state.show_git_footer = !state.show_git_footer;
                });
                self.rediscover_repos();
                self.request_decorations(true);
            }
            Setting::ConfirmGitOps => {
                self.sidebar_state = sidebar::update_state(|state| {
                    state.confirm_git_ops = !state.confirm_git_ops;
                });
            }
            Setting::Folder => {
                self.overlay = None;
                self.change_folder_dialog();
            }
        }
    }

    pub(super) fn adjust_sidebar_width(&mut self, wider: bool) {
        self.sidebar_state = sidebar::update_state(|state| {
            state.sidebar_width = sidebar::step_sidebar_width(state.sidebar_width, wider);
        });
        if let Some(ctl) = &self.pane_ctl {
            ctl.resize_preferred(
                self.last_width,
                self.sidebar_state.sidebar_width,
                self.sidebar_state.dock_right,
            );
        }
    }

    /// Render the centered Settings popup and remember its rect for clicks.
    pub(super) fn draw_settings(&mut self, frame: &mut Frame) {
        let rows = self.settings_rows();
        let area = frame.area();
        let desired_width = rows
            .iter()
            .map(|(_, label, value, _)| label.chars().count() + value.chars().count() + 5)
            .max()
            .unwrap_or(30)
            .max(30) as u16;
        let width = desired_width.min(area.width);
        // The hotkey reference lives here now; the footer chips are opt-in.
        let hint_lines = wrap_hints(&self.hints(), width.saturating_sub(2), 0);
        let Some(Overlay::Settings {
            selected,
            rect,
            scroll,
        }) = self.overlay.as_mut()
        else {
            return;
        };
        let height = (rows.len() as u16 + 5 + hint_lines.len() as u16).min(area.height);
        let popup = Rect::new(
            (area.width.saturating_sub(width)) / 2,
            (area.height.saturating_sub(height)) / 3,
            width,
            height,
        );
        *rect = popup;
        let inner_height = usize::from(height.saturating_sub(2));
        let content_height = rows.len() + 3 + hint_lines.len();
        *scroll = keep_visible_scroll(*selected, inner_height, content_height);

        let inner_w = usize::from(width.saturating_sub(2));
        let mut lines: Vec<Line> = Vec::new();
        for (i, (_, label, value, enabled)) in rows.iter().enumerate() {
            let pad = inner_w.saturating_sub(label.chars().count() + value.chars().count() + 2);
            let text = format!(" {label}{}{value} ", " ".repeat(pad.max(1)));
            let style = if !enabled {
                Style::default().dim()
            } else if i == *selected {
                selection_style(true)
            } else {
                Style::default()
            };
            lines.push(Line::styled(text, style));
        }
        lines.push(Line::default());
        lines.push(Line::from(Span::styled(
            " Hotkeys",
            Style::default().bold(),
        )));
        lines.extend(hint_lines);
        lines.push(Line::from(" click/⏎ · ←/→ adjust · esc".dim()));

        frame.render_widget(Clear, popup);
        frame.render_widget(
            Paragraph::new(lines).scroll((*scroll as u16, 0)).block(
                ratatui::widgets::Block::bordered()
                    .title(" Settings ")
                    .border_style(Style::default().dim()),
            ),
            popup,
        );
    }
}

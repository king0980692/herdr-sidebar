//! Drawing the sidebar: the body, header, activity bar and footer.

use super::*;

impl App {
    pub fn draw(&mut self, frame: &mut Frame) {
        self.last_width = frame.area().width;
        self.last_height = frame.area().height;
        // No own border/title: herdr already frames the pane and titles it with
        // the pane label ("Explorer"/"Sidebar") — a second border read as a
        // double frame.
        let search_active = matches!(self.overlay, Some(Overlay::ContentSearch { .. }));
        let search_notice = if search_active && let Some(notice) = &self.notice {
            wrap_footer_message(notice, frame.area().width, 4)
                .into_iter()
                .map(|line| Line::styled(line, Style::default().fg(palette().modified)))
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        let footer_height = if search_active {
            1 + search_notice.len() as u16
        } else if matches!(
            self.overlay,
            Some(Overlay::Usage | Overlay::Tools | Overlay::GitGraph(_))
        ) {
            1
        } else {
            self.footer_height(frame.area().width)
        };
        // A breathing row above and below the icons keeps the activity bar
        // from crowding the pane border.
        let activity_height = if self.merged() { 3 } else { 0 };
        let [activity, header, body, footer] = Layout::vertical([
            Constraint::Length(activity_height),
            Constraint::Length(1),
            Constraint::Min(0),
            Constraint::Length(footer_height),
        ])
        .areas(frame.area());
        self.page = body.height.saturating_sub(1).max(1) as usize;

        if self.merged() {
            self.draw_activity_bar(frame, activity);
        }
        if let Some(Overlay::GitGraph(graph)) = &mut self.overlay {
            let area = Rect::new(
                header.x,
                header.y,
                header.width,
                header.height.saturating_add(body.height),
            );
            graph.draw(frame, area);
            let hint_text = graph.hint();
            let [hint, button] =
                Layout::horizontal([Constraint::Min(0), Constraint::Length(3)]).areas(footer);
            let text = self.notice.clone().unwrap_or_else(|| hint_text.to_string());
            frame.render_widget(Paragraph::new(text.dim()), hint);
            frame.render_widget(
                Paragraph::new("«".bold().fg(palette().header_accent)).alignment(Alignment::Center),
                button,
            );
            self.body = BodyGeom::default();
            return;
        }
        if matches!(self.overlay, Some(Overlay::Tools)) {
            let area = Rect::new(
                header.x,
                header.y,
                header.width,
                header.height.saturating_add(body.height),
            );
            self.draw_tools(frame, area);
            let [hint, button] =
                Layout::horizontal([Constraint::Min(0), Constraint::Length(3)]).areas(footer);
            frame.render_widget(Paragraph::new(self.tools_hint().dim()), hint);
            frame.render_widget(
                Paragraph::new("«".bold().fg(palette().header_accent)).alignment(Alignment::Center),
                button,
            );
            self.body = BodyGeom::default();
            return;
        }
        if matches!(self.overlay, Some(Overlay::Usage)) {
            let area = Rect::new(
                header.x,
                header.y,
                header.width,
                header.height.saturating_add(body.height),
            );
            self.draw_usage(frame, area);
            let [hint, button] =
                Layout::horizontal([Constraint::Min(0), Constraint::Length(3)]).areas(footer);
            frame.render_widget(
                Paragraph::new(" ⏎ fold · j/k card · r refresh · esc back".dim()),
                hint,
            );
            frame.render_widget(
                Paragraph::new("«".bold().fg(palette().header_accent)).alignment(Alignment::Center),
                button,
            );
            self.body = BodyGeom::default();
            return;
        }
        if search_active {
            let search_area = Rect::new(
                header.x,
                header.y,
                header.width,
                header.height.saturating_add(body.height),
            );
            self.draw_content_search(frame, search_area);
            let [notice_area, last_line] =
                Layout::vertical([Constraint::Min(0), Constraint::Length(1)]).areas(footer);
            frame.render_widget(Paragraph::new(search_notice), notice_area);
            let [hint, button] =
                Layout::horizontal([Constraint::Min(0), Constraint::Length(3)]).areas(last_line);
            self.git_footer_zones = FooterZones::default();
            if self.sidebar_state.show_git_footer
                && let Some(status) = &self.git_footer_status
            {
                self.git_footer_zones = draw_git_footer(
                    frame,
                    hint,
                    self.theme,
                    status,
                    self.git_syncing.is_some(),
                    self.mouse_pos,
                );
            }
            frame.render_widget(
                Paragraph::new("«".bold().fg(palette().header_accent)).alignment(Alignment::Center),
                button,
            );
            self.body = BodyGeom::default();
            return;
        }
        self.draw_header(frame, header);

        if self.rows.is_empty() {
            frame.render_widget(Paragraph::new("  (empty)".dim().italic()), body);
        } else {
            let h = (body.height as usize).max(1);
            self.scroll = self.scroll.min(self.rows.len().saturating_sub(h));
            if self.snap {
                if let Some(sel) = self.selected {
                    if sel < self.scroll {
                        self.scroll = sel;
                    } else if sel >= self.scroll + h {
                        self.scroll = sel + 1 - h;
                    }
                }
                self.snap = false;
            }
            let theme = self.theme;
            let hovered = self.hovered;
            let selected = self.selected;
            let path_at =
                |i: Option<usize>| i.and_then(|i| self.rows.get(i)).map(|r| r.path.clone());
            let (selected_path, hovered_path) = (path_at(selected), path_at(hovered));
            track_marquee(&mut self.marquee_selected, selected_path);
            track_marquee(&mut self.marquee_hovered, hovered_path);
            let since = |slot: &Option<(PathBuf, std::time::Instant)>, i: usize| {
                slot.as_ref()
                    .filter(|(path, _)| self.rows.get(i).is_some_and(|r| &r.path == path))
                    .map(|(_, at)| at.elapsed())
            };
            let visible = self.scroll..self.scroll + h;
            self.marquee_live = [selected, hovered].into_iter().flatten().any(|i| {
                visible.contains(&i)
                    && self
                        .rows
                        .get(i)
                        .is_some_and(|r| name_overflows(r, theme, self.row_deco(r), body.width))
            });
            let items: Vec<ListItem> = self
                .rows
                .iter()
                .enumerate()
                .skip(self.scroll)
                .take(h)
                .map(|(i, r)| {
                    row_item(
                        r,
                        theme,
                        hovered == Some(i),
                        selected == Some(i),
                        self.find
                            .as_ref()
                            .is_some_and(|f| f.matches.contains(&r.path)),
                        self.row_deco(r),
                        body.width,
                        since(&self.marquee_selected, i)
                            .or_else(|| since(&self.marquee_hovered, i)),
                    )
                })
                .collect();
            frame.render_widget(List::new(items), body);
            draw_scrollbar(frame, body, self.rows.len(), h, self.scroll);
        }
        self.body = BodyGeom {
            top: body.y,
            height: body.height,
            offset: self.scroll,
        };

        // Collapse button at the bottom-right of the LAST footer line,
        // mirroring herdr's own sidebar. hits_collapse_button targets the
        // pane's bottom row, which is exactly that line.
        let last_line = Rect::new(
            footer.x,
            footer.y + footer.height.saturating_sub(1),
            footer.width,
            1,
        );
        let [_, footer_button] =
            Layout::horizontal([Constraint::Min(0), Constraint::Length(3)]).areas(last_line);
        frame.render_widget(
            Paragraph::new("«".bold().fg(palette().header_accent)).alignment(Alignment::Center),
            footer_button,
        );
        let footer_lines: Vec<Line> = if let Some((msg, color)) = self.footer_message() {
            wrap_footer_message(&msg, footer.width, 4)
                .into_iter()
                .map(|l| l.fg(color).into())
                .collect()
        } else {
            match &self.overlay {
                Some(Overlay::Prompt { title, input, .. }) => {
                    // One line, always: drop the hint when narrow, and show
                    // the TAIL of a long input so the cursor stays visible.
                    let head = format!(" {title}: ");
                    let hint = "  (⏎ ok · esc cancel)";
                    let fixed = Span::raw(head.as_str()).width() + 1 + 4;
                    let width = usize::from(footer.width);
                    let hint_fits =
                        fixed + Span::raw(hint).width() + Span::raw(input.as_str()).width()
                            <= width;
                    let avail = width
                        .saturating_sub(fixed)
                        .saturating_sub(if hint_fits {
                            Span::raw(hint).width()
                        } else {
                            0
                        })
                        .max(4);
                    let mut spans = vec![
                        Span::styled(head, Style::default().bold()),
                        Span::raw(input_tail(input, avail)),
                        Span::styled("█", Style::default().dim()),
                    ];
                    if hint_fits {
                        spans.push(Span::styled(hint, Style::default().dim()));
                    }
                    vec![Line::from(spans)]
                }
                _ if self.show_hotkeys() => wrap_hints(&self.hints(), frame.area().width, 3),
                _ => Vec::new(),
            }
        };
        let git_footer = self.sidebar_state.show_git_footer && self.git_footer_status.is_some();
        let menu_hint = git_footer && footer_lines.is_empty();
        let footer_empty = footer_lines.is_empty();
        let content_height = footer.height.saturating_sub(u16::from(git_footer));
        let footer_content = Rect::new(footer.x, footer.y, footer.width, content_height);
        frame.render_widget(Paragraph::new(footer_lines), footer_content);
        if menu_hint {
            frame.render_widget(
                Paragraph::new(fit_menu_hint(
                    footer_content.width,
                    self.sidebar_state.letter_hotkeys,
                ))
                .style(Style::default().fg(Color::DarkGray))
                .alignment(Alignment::Right),
                footer_content,
            );
        }
        self.git_footer_zones = FooterZones::default();
        if git_footer {
            let status_area = Rect::new(
                last_line.x,
                last_line.y,
                last_line.width.saturating_sub(3),
                1,
            );
            if let Some(status) = &self.git_footer_status {
                self.git_footer_zones = draw_git_footer(
                    frame,
                    status_area,
                    self.theme,
                    status,
                    self.git_syncing.is_some(),
                    self.mouse_pos,
                );
            }
        } else if footer_empty {
            let hint_area = Rect::new(
                last_line.x,
                last_line.y,
                last_line.width.saturating_sub(3),
                1,
            );
            frame.render_widget(
                Paragraph::new(
                    format!(
                        " {}",
                        fit_menu_hint(
                            hint_area.width.saturating_sub(1),
                            self.sidebar_state.letter_hotkeys
                        )
                    )
                    .dim()
                    .italic(),
                ),
                hint_area,
            );
        }

        match self.overlay {
            Some(Overlay::BranchPicker(_)) => {
                if let Some(Overlay::BranchPicker(picker)) = self.overlay.as_mut() {
                    picker.draw(frame);
                }
            }
            Some(Overlay::Menu { .. }) => self.draw_menu(frame),
            Some(Overlay::Settings { .. }) => self.draw_settings(frame),
            Some(Overlay::QuickOpen { .. }) => self.draw_quick_open(frame),
            _ => {}
        }
    }

    /// The workspace-name header (the root folder's name, uppercase like VS
    /// Code); standalone mode puts the ⚙ at its right edge (unified mode's ⚙
    /// lives in the activity bar instead), and the hover title-action buttons
    /// sit just left of it.
    pub(super) fn draw_header(&mut self, frame: &mut Frame, area: Rect) {
        // In dock mode the settings are herdr-native's (its settings page).
        let gear = (!self.merged() && !herdr_sidebar::host::is_dock()).then(|| {
            Span::styled(
                format!("{} ", gear_icon(self.theme)),
                Style::default().dim(),
            )
        });
        let gear_w = gear.as_ref().map(Span::width).unwrap_or(0) as u16;
        self.title_zones.clear();
        let (action_spans, actions_w) = if title_actions_visible(self.last_mouse) {
            let actions = [
                TitleAction::NewFile,
                TitleAction::NewFolder,
                TitleAction::Refresh,
                TitleAction::CollapseAll,
            ];
            let w = title_actions_width(self.theme, &actions);
            let ax = area.x + area.width.saturating_sub(gear_w + w);
            let (spans, zones) =
                title_action_spans(self.theme, &actions, ax, area.y, self.mouse_pos);
            self.title_zones = zones;
            (spans, w)
        } else {
            (Vec::new(), 0)
        };
        // The name yields to the buttons and gear in narrow panes.
        let avail = usize::from(area.width.saturating_sub(gear_w + actions_w));
        let root_label = format!(
            " {}",
            truncate_left(&self.header_path, avail.saturating_sub(1))
        );
        let name = Span::styled(
            root_label,
            Style::default().bold().fg(palette().header_accent),
        );
        let pad = usize::from(area.width)
            .saturating_sub(name.width() + usize::from(actions_w) + usize::from(gear_w));
        let mut spans = vec![name, Span::raw(" ".repeat(pad))];
        spans.extend(action_spans);
        if let Some(gear) = gear {
            let gx = area.x + area.width.saturating_sub(gear_w);
            self.gear = Rect::new(gx, area.y, gear_w, 1);
            spans.push(gear);
        }
        frame.render_widget(Paragraph::new(Line::from(spans)), area);
    }

    /// The hotkey hints for the current mode.
    pub(super) fn hints(&self) -> Vec<(&'static str, &'static str)> {
        let searching = self.suspended_search.is_some()
            || matches!(self.overlay, Some(Overlay::ContentSearch { .. }));
        if searching {
            let mut hints = vec![
                ("↑↓", "results"),
                ("⏎", "open match"),
                ("tab", "change focus"),
                ("ctrl+f", "query"),
                ("F8", "settings"),
                ("esc", "close search"),
            ];
            if self.merged() {
                if self.sidebar_state.letter_hotkeys {
                    hints.extend([("1", "files"), ("2", "search"), ("3", "git")]);
                } else {
                    hints.extend([("ctrl+1", "files"), ("ctrl+2", "search"), ("ctrl+3", "git")]);
                }
            }
            return hints;
        }
        if !self.sidebar_state.letter_hotkeys {
            let mut hints = vec![
                ("↑↓", "move"),
                ("←→", "fold"),
                ("⏎", "toggle"),
                ("F8", "settings"),
                ("ctrl+p", "files"),
                ("ctrl+f", "text"),
                ("ctrl+q", "close"),
            ];
            if self.merged() {
                hints.extend([("ctrl+1", "files"), ("ctrl+2", "search"), ("ctrl+3", "git")]);
            }
            return hints;
        }
        let mut hints = vec![
            ("↑↓", "move"),
            ("←→", "fold"),
            ("⏎", "toggle"),
            ("r", "refresh"),
            (".", "dotfiles"),
            ("c", "folder"),
            ("/", "find"),
            ("e", "edit"),
            ("a", "new"),
            ("R", "rename"),
            ("dd", "delete"),
            ("yy/p", "copy"),
            ("ctrl+p", "files"),
            ("ctrl+f", "text"),
            ("m", "menu"),
            ("s/F8", "settings"),
            ("b", "hide"),
            ("q", "quit"),
        ];
        if self.merged() {
            hints.extend([
                ("1", "usage"),
                ("2", "files"),
                ("3", "git"),
                ("4", "search"),
                ("5", "tools"),
            ]);
        }
        // The dock switches between Usage, Files, the graph and Tools. Herdr owns its settings and visibility.
        if herdr_sidebar::host::is_dock() {
            hints.retain(|(key, _)| !matches!(*key, "s" | "b" | "q" | "4" | "ctrl+f"));
        }
        hints
    }

    /// Rows the footer needs at `width`: notices and confirms WRAP in narrow
    /// panes (a one-line assumption used to clip "Delete '…' permanently?
    /// (y/N)" mid-question); the name prompt stays one line (its input
    /// shrinks instead); hints wrap as before.
    pub(super) fn footer_height(&self, width: u16) -> u16 {
        let git_footer = self.sidebar_state.show_git_footer && self.git_footer_status.is_some();
        let content = if let Some((msg, _)) = self.footer_message() {
            wrap_footer_message(&msg, width, 4).len() as u16
        } else if matches!(self.overlay, Some(Overlay::Prompt { .. })) {
            1
        } else if self.show_hotkeys() {
            wrap_hints(&self.hints(), width, 3).len() as u16
        } else if git_footer {
            2
        } else {
            0
        };
        (content + u16::from(git_footer)).max(1)
    }

    /// The uniform-style footer message, if one is active: a notice, or the
    /// delete confirm. Shared by footer_height and draw so they agree.
    pub(super) fn footer_message(&self) -> Option<(String, Color)> {
        if let Some(notice) = &self.notice {
            return Some((notice.clone(), palette().modified));
        }
        if let Some(Overlay::ConfirmDelete { path, .. }) = &self.overlay {
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            return Some((
                format!("Delete '{name}' permanently? (y/N)"),
                palette().deleted,
            ));
        }
        if let Some(Overlay::ConfirmSync { prompt, .. }) = &self.overlay {
            return Some((prompt.clone(), palette().deleted));
        }
        None
    }

    /// The VS Code activity bar: view-switcher icons plus a detach button.
    /// The area is three rows tall; the outer rows stay in the pane
    /// background, and only the ACTIVE icon's highlight chip extends into
    /// them by a half block — a tall button with built-in breathing room,
    /// no strip container.
    pub(super) fn draw_activity_bar(&mut self, frame: &mut Frame, area: Rect) {
        let outer_top = area.y;
        let outer_bottom = area.y + 2;
        let area = Rect::new(area.x, area.y + 1, area.width, 1);
        let docked = herdr_sidebar::host::is_dock();
        let (exp_icon, search_icon, git_icon) = activity_icons(self.theme);
        let usage_icon = herdr_sidebar::ui::usage_icon(self.theme);
        let tools_icon = herdr_sidebar::ui::tools_icon(self.theme);
        let search_active = matches!(self.overlay, Some(Overlay::ContentSearch { .. }));
        let usage_active = matches!(self.overlay, Some(Overlay::Usage));
        let git_active = matches!(self.overlay, Some(Overlay::GitGraph(_)));
        let tools_active = matches!(self.overlay, Some(Overlay::Tools));
        let explorer_active = !(search_active || usage_active || git_active || tools_active);
        // FA glyphs (folder, code-fork, wrench) render two cells wide in the
        // non-Mono Nerd Font; reserve the second cell in each chip so the
        // highlights are equal-sized with centered icons.
        let slack = if self.theme == IconTheme::Material {
            " "
        } else {
            ""
        };
        #[derive(Clone, Copy, PartialEq)]
        enum Button {
            Usage,
            Explorer,
            Git,
            Search,
            Tools,
        }
        // In key order, 1 to 5. Docked: no Search, which needs a full pane.
        let buttons = [
            (Button::Usage, usage_icon, usage_active),
            (Button::Explorer, exp_icon, explorer_active),
            (Button::Git, git_icon, git_active),
            (Button::Search, search_icon, search_active),
            (Button::Tools, tools_icon, tools_active),
        ];
        // Hit zones from the actual chip widths (emoji vs nerd-glyph widths differ).
        let mut zones = ActivityZones {
            row: area.y,
            ..ActivityZones::default()
        };
        let mut line = Vec::new();
        let mut x = area.x;
        for (button, icon, active) in buttons {
            if docked && button == Button::Search {
                continue;
            }
            let chip = format!(" {icon}{slack} ");
            x += 1;
            let bounds = (x, x + Span::raw(chip.as_str()).width() as u16);
            x = bounds.1;
            match button {
                Button::Usage => zones.usage = bounds,
                Button::Explorer => zones.explorer = bounds,
                Button::Git => zones.source_control = bounds,
                Button::Search => zones.search = bounds,
                Button::Tools => zones.tools = bounds,
            }
            let is_hovered = self
                .mouse_pos
                .is_some_and(|(mx, my)| hits_activity_button(bounds, area.y, mx, my));
            // The active chip (or a hovered one) extends half a block into
            // the rows above and below.
            if active {
                draw_activity_caps(
                    frame,
                    bounds,
                    outer_top,
                    outer_bottom,
                    palette().selection_bg,
                );
            } else if is_hovered {
                draw_activity_caps(
                    frame,
                    bounds,
                    outer_top,
                    outer_bottom,
                    palette().activity_hover_bg,
                );
            }
            line.push(Span::raw(" "));
            line.push(Span::styled(
                chip,
                activity_button_style(active, is_hovered),
            ));
        }
        self.activity = zones;
        // In dock mode the settings are herdr-native's (its settings page).
        let gear_text = if docked {
            String::new()
        } else {
            format!(" {} ", gear_icon(self.theme))
        };
        let gear_w = Span::raw(gear_text.as_str()).width() as u16;
        let gear_x = area.x + area.width.saturating_sub(gear_w);
        self.gear = Rect::new(gear_x, outer_top, gear_w, 3);
        let gear_hovered = self.mouse_pos.is_some_and(|(x, y)| hits(self.gear, x, y));
        let gear = Span::styled(gear_text, activity_button_style(false, gear_hovered));
        if gear_hovered {
            draw_activity_caps(
                frame,
                (gear_x, gear_x + gear_w),
                outer_top,
                outer_bottom,
                palette().activity_hover_bg,
            );
        }

        let pad = usize::from(area.width)
            .saturating_sub(line.iter().map(Span::width).sum::<usize>() + usize::from(gear_w));
        line.push(Span::raw(" ".repeat(pad)));
        line.push(gear);
        frame.render_widget(Paragraph::new(Line::from(line)), area);
    }
}

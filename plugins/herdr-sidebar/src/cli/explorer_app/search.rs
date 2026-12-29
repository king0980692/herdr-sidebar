//! Quick open and content search: the file index, the background search, and
//! their overlays.

use super::*;

pub(super) fn search_input_line(
    value: &str,
    placeholder: &str,
    focused: bool,
    width: u16,
) -> Line<'static> {
    let available = usize::from(width).saturating_sub(usize::from(focused));
    let mut spans = if value.is_empty() && !focused {
        vec![Span::styled(
            truncate_to(placeholder.to_string(), available),
            Style::default().dim(),
        )]
    } else if value.is_empty() {
        Vec::new()
    } else {
        vec![Span::raw(input_tail(value, available))]
    };
    if focused {
        spans.push(Span::raw("█"));
    }
    Line::from(spans)
}

pub(super) fn search_toolbar_icons(theme: IconTheme) -> (&'static str, &'static str, &'static str) {
    match theme {
        IconTheme::Material => (
            title_action_icon(theme, TitleAction::Refresh),
            "\u{eabf}",
            "\u{ea7c}",
        ),
        IconTheme::Emoji => (title_action_icon(theme, TitleAction::Refresh), "×", "⋯"),
    }
}

pub(super) fn highlighted_search_context(
    context: &str,
    matches: &[(usize, usize)],
    max_width: usize,
    match_style: Style,
) -> Vec<Span<'static>> {
    let context_width = Span::raw(context).width();
    let (visible_end, truncated) = if context_width <= max_width {
        (context.len(), false)
    } else if max_width < 2 {
        (0, false)
    } else {
        let mut width = 0;
        let mut end = 0;
        for (index, character) in context.char_indices() {
            let character_width = character.width().unwrap_or(0);
            if width + character_width + 1 > max_width {
                break;
            }
            width += character_width;
            end = index + character.len_utf8();
        }
        (end, true)
    };
    let mut spans = Vec::new();
    let mut cursor = 0;
    for &(start, end) in matches {
        if start >= visible_end {
            break;
        }
        let start = start.max(cursor);
        let end = end.min(visible_end);
        if start >= end {
            continue;
        }
        if start > cursor {
            spans.push(Span::raw(context[cursor..start].to_string()));
        }
        spans.push(Span::styled(context[start..end].to_string(), match_style));
        cursor = end;
    }
    if cursor < visible_end {
        spans.push(Span::raw(context[cursor..visible_end].to_string()));
    }
    if truncated {
        spans.push(Span::raw("…"));
    }
    spans
}

pub(super) const QUICK_OPEN_FILE_LIMIT: usize = 20_000;

pub(super) const CONTENT_SEARCH_MATCH_LIMIT: usize = 1_000;

pub(super) const CONTENT_SEARCH_FILE_LIMIT: usize = 20_000;

pub(super) const CONTENT_SEARCH_MAX_BYTES: u64 = 1024 * 1024;

pub(super) fn collect_quick_files(
    root: &Path,
    show_hidden: bool,
    limit: usize,
) -> (Vec<QuickFile>, bool) {
    let mut files = Vec::new();
    let mut truncated = false;
    let mut builder = ignore::WalkBuilder::new(root);
    builder
        .hidden(!show_hidden)
        .follow_links(false)
        .require_git(false)
        .filter_entry(|entry| entry.file_name() != ".git");
    for entry in builder.build().flatten() {
        if !entry.file_type().is_some_and(|kind| kind.is_file()) {
            continue;
        }
        let path = entry.into_path();
        let label = path
            .strip_prefix(root)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        let label_lower = label.to_lowercase();
        files.push(QuickFile {
            path,
            label,
            label_lower,
        });
        if files.len() >= limit {
            truncated = true;
            break;
        }
    }
    files.sort_by(|left, right| left.label_lower.cmp(&right.label_lower));
    (files, truncated)
}

pub(super) fn collect_content_hits(
    root: &Path,
    show_hidden: bool,
    query: &str,
    include: &str,
    exclude: &str,
    options: SearchOptions,
    limit: usize,
) -> Result<(Vec<ContentHit>, bool), String> {
    if query.is_empty() || limit == 0 {
        return Ok((Vec::new(), false));
    }
    let pattern = if options.regex {
        let pattern = if options.whole_word {
            format!(r"\b(?:{query})\b")
        } else {
            query.to_string()
        };
        Some(
            RegexBuilder::new(&pattern)
                .case_insensitive(!options.match_case)
                .build()
                .map_err(|error| format!("Invalid regular expression: {error}"))?,
        )
    } else {
        None
    };
    let includes = build_search_globs(include, "include")?;
    let excludes = build_search_globs(exclude, "exclude")?;
    let (files, file_limit_reached) =
        collect_quick_files(root, show_hidden, CONTENT_SEARCH_FILE_LIMIT);
    let mut hits = Vec::new();
    for file in files {
        if includes
            .as_ref()
            .is_some_and(|patterns| !patterns.is_match(&file.label))
            || excludes
                .as_ref()
                .is_some_and(|patterns| patterns.is_match(&file.label))
        {
            continue;
        }
        if std::fs::metadata(&file.path)
            .map(|metadata| metadata.len() > CONTENT_SEARCH_MAX_BYTES)
            .unwrap_or(true)
        {
            continue;
        }
        let Ok(bytes) = std::fs::read(&file.path) else {
            continue;
        };
        if bytes.contains(&0) {
            continue;
        }
        let Ok(text) = std::str::from_utf8(&bytes) else {
            continue;
        };
        for (index, line) in text.lines().enumerate() {
            let ranges = content_line_match_ranges(line, query, options, pattern.as_ref());
            let matched = pattern
                .as_ref()
                .is_some_and(|pattern| pattern.is_match(line))
                || !ranges.is_empty();
            if !matched {
                continue;
            }
            let (context, matches) = content_hit_context(line, &ranges);
            hits.push(ContentHit {
                path: file.path.clone(),
                label: file.label.clone(),
                line: index + 1,
                context,
                matches,
            });
            if hits.len() >= limit {
                return Ok((hits, true));
            }
        }
    }
    Ok((hits, file_limit_reached))
}

pub(super) fn build_search_globs(raw: &str, label: &str) -> Result<Option<GlobSet>, String> {
    let patterns = raw
        .split(',')
        .map(str::trim)
        .filter(|pattern| !pattern.is_empty())
        .collect::<Vec<_>>();
    if patterns.is_empty() {
        return Ok(None);
    }
    let mut builder = GlobSetBuilder::new();
    for pattern in patterns {
        let glob =
            Glob::new(pattern).map_err(|error| format!("Invalid {label} pattern: {error}"))?;
        builder.add(glob);
        if !pattern.contains(['*', '?', '[', '{']) {
            let directory = pattern.trim_end_matches(['/', '\\']);
            let descendant = format!("{directory}/**");
            builder.add(
                Glob::new(&descendant)
                    .map_err(|error| format!("Invalid {label} pattern: {error}"))?,
            );
            if !directory.contains(['/', '\\']) {
                let nested_descendant = format!("**/{directory}/**");
                builder.add(
                    Glob::new(&nested_descendant)
                        .map_err(|error| format!("Invalid {label} pattern: {error}"))?,
                );
            }
        }
    }
    builder
        .build()
        .map(Some)
        .map_err(|error| format!("Invalid {label} pattern: {error}"))
}

impl App {
    pub(super) fn collect_quick_index(&mut self) {
        let result = self
            .quick_index_rx
            .as_ref()
            .map(std::sync::mpsc::Receiver::try_recv);
        match result {
            Some(Ok(index)) => {
                self.quick_index_rx = None;
                if index.root != self.tree.root_path() || index.show_hidden != self.tree.show_hidden
                {
                    if let Some(Overlay::QuickOpen { loading, .. }) = self.overlay.as_mut() {
                        *loading = false;
                    }
                    return;
                }
                if let Some(Overlay::QuickOpen {
                    query,
                    files,
                    matches,
                    selected,
                    truncated,
                    loading,
                }) = self.overlay.as_mut()
                {
                    *files = std::sync::Arc::clone(&index.files);
                    *matches = quick_matches(files, query);
                    *selected = 0;
                    *truncated = index.truncated;
                    *loading = false;
                }
                self.quick_index = Some(index);
            }
            Some(Err(std::sync::mpsc::TryRecvError::Disconnected)) => {
                self.quick_index_rx = None;
                if let Some(Overlay::QuickOpen { loading, .. }) = self.overlay.as_mut() {
                    *loading = false;
                }
            }
            Some(Err(std::sync::mpsc::TryRecvError::Empty)) | None => {}
        }
    }

    pub(super) fn invalidate_quick_index(&mut self) {
        self.quick_index = None;
        self.quick_index_rx = None;
    }

    pub fn open_quick_open(&mut self) {
        let root = self.tree.root_path();
        let show_hidden = self.tree.show_hidden;
        let cached = self
            .quick_index
            .as_ref()
            .filter(|index| index.root == root && index.show_hidden == show_hidden)
            .map(|index| (std::sync::Arc::clone(&index.files), index.truncated));
        let (files, truncated, loading) = if let Some((files, truncated)) = cached {
            (files, truncated, false)
        } else {
            if self.quick_index_rx.is_none() {
                let (tx, rx) = std::sync::mpsc::channel();
                let worker_root = root.clone();
                std::thread::spawn(move || {
                    let (files, truncated) =
                        collect_quick_files(&worker_root, show_hidden, QUICK_OPEN_FILE_LIMIT);
                    let _ = tx.send(QuickIndex {
                        root: worker_root,
                        show_hidden,
                        files: std::sync::Arc::new(files),
                        truncated,
                    });
                });
                self.quick_index_rx = Some(rx);
            }
            (std::sync::Arc::new(Vec::new()), false, true)
        };
        let matches = quick_matches(&files, "");
        self.overlay = Some(Overlay::QuickOpen {
            query: String::new(),
            files,
            matches,
            selected: 0,
            truncated,
            loading,
        });
    }

    /// True when the search overlay is open and its focused field holds no
    /// text (Results focus counts as empty — nothing is being typed there), so
    /// True when the search overlay is open with NO text field focused (the
    /// Results list), so a bare 1/2/3 is a view switch. Switching into Search
    /// lands here; a focused input (Ctrl+F, Tab, or a click) captures digits as
    /// text so you can search for "3".
    pub(super) fn search_text_unfocused(&self) -> bool {
        matches!(
            self.overlay,
            Some(Overlay::ContentSearch {
                focus: SearchFocus::Results,
                ..
            })
        )
    }

    /// Open the Search view. `focus_query` puts the caret in the search box
    /// ready to type (the Ctrl+F "find" gesture); switching in via 2 / the
    /// activity bar passes `false`, so the box is not focused and bare 1/2/3
    /// keep switching views until the user deliberately focuses it.
    pub fn open_content_search(&mut self, focus_query: bool) {
        if herdr_sidebar::host::is_dock()
            || matches!(self.overlay, Some(Overlay::ContentSearch { .. }))
        {
            return;
        }
        self.overlay = Some(Overlay::ContentSearch {
            query: String::new(),
            replace: String::new(),
            include: String::new(),
            exclude: String::new(),
            hits: std::sync::Arc::new(Vec::new()),
            selected: 0,
            truncated: false,
            loading: false,
            searched: false,
            details_expanded: false,
            focus: if focus_query {
                SearchFocus::Query
            } else {
                SearchFocus::Results
            },
            options: SearchOptions::default(),
            error: None,
            dirty_since: None,
        });
        self.search_scroll = 0;
        self.search_snap = false;
        if self.merged() {
            self.sidebar_state = sidebar::update_state(|state| {
                state.active = View::Explorer;
                state.search_active = true;
            });
        }
    }

    pub(super) fn start_content_search_if_due(&mut self) {
        let due = matches!(
            self.overlay,
            Some(Overlay::ContentSearch {
                dirty_since: Some(started),
                ..
            }) if started.elapsed() >= std::time::Duration::from_millis(300)
        );
        if due && self.content_search_rx.is_none() {
            self.start_content_search();
        }
    }

    pub(super) fn search_mouse(&mut self, mouse: MouseEvent) {
        enum Cmd {
            Nothing,
            Search,
            Open(PathBuf, usize),
            Scroll(isize),
        }
        let zones = self.search_zones;
        let clicked_result = self
            .search_result_rows
            .iter()
            .find(|(area, _)| hits(*area, mouse.column, mouse.row))
            .map(|(_, index)| *index);
        let Some(Overlay::ContentSearch {
            query,
            replace,
            include,
            exclude,
            hits: search_hits,
            selected,
            truncated,
            loading,
            searched,
            details_expanded,
            focus,
            options,
            error,
            dirty_since,
            ..
        }) = self.overlay.as_mut()
        else {
            return;
        };
        let mut dirty = false;
        let cmd = match mouse.kind {
            MouseEventKind::ScrollUp => Cmd::Scroll(-3),
            MouseEventKind::ScrollDown => Cmd::Scroll(3),
            MouseEventKind::Down(MouseButton::Left)
                if hits(zones.refresh, mouse.column, mouse.row) =>
            {
                Cmd::Search
            }
            MouseEventKind::Down(MouseButton::Left)
                if hits(zones.clear, mouse.column, mouse.row) =>
            {
                query.clear();
                replace.clear();
                include.clear();
                exclude.clear();
                *search_hits = std::sync::Arc::new(Vec::new());
                *selected = 0;
                *truncated = false;
                *loading = false;
                *searched = false;
                *error = None;
                *dirty_since = None;
                *focus = SearchFocus::Query;
                Cmd::Nothing
            }
            MouseEventKind::Down(MouseButton::Left)
                if hits(zones.details, mouse.column, mouse.row) =>
            {
                *details_expanded = !*details_expanded;
                if !*details_expanded
                    && matches!(*focus, SearchFocus::Include | SearchFocus::Exclude)
                {
                    *focus = SearchFocus::Query;
                }
                Cmd::Nothing
            }
            MouseEventKind::Down(MouseButton::Left)
                if hits(zones.match_case, mouse.column, mouse.row) =>
            {
                options.match_case = !options.match_case;
                dirty = true;
                Cmd::Nothing
            }
            MouseEventKind::Down(MouseButton::Left)
                if hits(zones.whole_word, mouse.column, mouse.row) =>
            {
                options.whole_word = !options.whole_word;
                dirty = true;
                Cmd::Nothing
            }
            MouseEventKind::Down(MouseButton::Left)
                if hits(zones.regex, mouse.column, mouse.row) =>
            {
                options.regex = !options.regex;
                dirty = true;
                Cmd::Nothing
            }
            MouseEventKind::Down(MouseButton::Left)
                if hits(zones.query, mouse.column, mouse.row) =>
            {
                *focus = SearchFocus::Query;
                Cmd::Nothing
            }
            MouseEventKind::Down(MouseButton::Left)
                if hits(zones.replace, mouse.column, mouse.row) =>
            {
                *focus = SearchFocus::Replace;
                Cmd::Nothing
            }
            MouseEventKind::Down(MouseButton::Left)
                if *details_expanded && hits(zones.include, mouse.column, mouse.row) =>
            {
                *focus = SearchFocus::Include;
                Cmd::Nothing
            }
            MouseEventKind::Down(MouseButton::Left)
                if *details_expanded && hits(zones.exclude, mouse.column, mouse.row) =>
            {
                *focus = SearchFocus::Exclude;
                Cmd::Nothing
            }
            MouseEventKind::Down(MouseButton::Left) => clicked_result
                .and_then(|index| {
                    *selected = index;
                    *focus = SearchFocus::Results;
                    search_hits
                        .get(index)
                        .map(|hit| Cmd::Open(hit.path.clone(), hit.line))
                })
                .unwrap_or(Cmd::Nothing),
            _ => Cmd::Nothing,
        };
        if dirty {
            *search_hits = std::sync::Arc::new(Vec::new());
            *selected = 0;
            *truncated = false;
            *loading = false;
            *searched = false;
            *error = None;
            *dirty_since = (!query.trim().is_empty()).then(std::time::Instant::now);
        }
        match cmd {
            Cmd::Nothing => {}
            Cmd::Search => self.start_content_search(),
            Cmd::Open(path, line) => self.open_preview_at(&path, Some(line)),
            Cmd::Scroll(delta) => {
                self.search_snap = false;
                self.search_scroll = if delta < 0 {
                    self.search_scroll.saturating_sub(delta.unsigned_abs())
                } else {
                    self.search_scroll.saturating_add(delta as usize)
                };
            }
        }
    }

    pub(super) fn start_content_search(&mut self) {
        let Some(Overlay::ContentSearch {
            query,
            include,
            exclude,
            hits,
            selected,
            truncated,
            loading,
            searched,
            options,
            error,
            dirty_since,
            ..
        }) = self.overlay.as_mut()
        else {
            return;
        };
        let query = query.clone();
        let include = include.clone();
        let exclude = exclude.clone();
        if query.is_empty() || self.content_search_rx.is_some() {
            return;
        }
        *hits = std::sync::Arc::new(Vec::new());
        *selected = 0;
        *truncated = false;
        *loading = true;
        *searched = true;
        *error = None;
        *dirty_since = None;
        self.search_scroll = 0;
        self.search_snap = true;
        let options = *options;
        let root = self.tree.root_path();
        let show_hidden = self.tree.show_hidden;
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let result = collect_content_hits(
                &root,
                show_hidden,
                &query,
                &include,
                &exclude,
                options,
                CONTENT_SEARCH_MATCH_LIMIT,
            );
            let (hits, truncated, error) = match result {
                Ok((hits, truncated)) => (hits, truncated, None),
                Err(error) => (Vec::new(), false, Some(error)),
            };
            let _ = tx.send(ContentSearchResult {
                root,
                show_hidden,
                query,
                include,
                exclude,
                options,
                hits: std::sync::Arc::new(hits),
                truncated,
                error,
            });
        });
        self.content_search_rx = Some(rx);
    }

    pub(super) fn collect_content_search(&mut self) {
        let result = self
            .content_search_rx
            .as_ref()
            .map(std::sync::mpsc::Receiver::try_recv);
        match result {
            Some(Ok(result)) => {
                self.content_search_rx = None;
                if result.root != self.tree.root_path()
                    || result.show_hidden != self.tree.show_hidden
                {
                    return;
                }
                if let Some(Overlay::ContentSearch {
                    query,
                    include,
                    exclude,
                    hits,
                    selected,
                    truncated,
                    loading,
                    searched,
                    options,
                    error,
                    dirty_since,
                    ..
                }) = self.overlay.as_mut()
                    && *query == result.query
                    && *include == result.include
                    && *exclude == result.exclude
                    && *options == result.options
                {
                    *hits = result.hits;
                    *selected = 0;
                    *truncated = result.truncated;
                    *loading = false;
                    *searched = true;
                    *error = result.error;
                    *dirty_since = None;
                }
            }
            Some(Err(std::sync::mpsc::TryRecvError::Disconnected)) => {
                self.content_search_rx = None;
                if let Some(Overlay::ContentSearch { loading, .. }) = self.overlay.as_mut() {
                    *loading = false;
                }
            }
            Some(Err(std::sync::mpsc::TryRecvError::Empty)) | None => {}
        }
    }

    pub(super) fn draw_quick_open(&mut self, frame: &mut Frame) {
        let Some(Overlay::QuickOpen {
            query,
            files,
            matches,
            selected,
            truncated,
            loading,
        }) = self.overlay.as_ref()
        else {
            return;
        };
        let area = frame.area();
        let width = area.width.clamp(1, 82);
        let visible = usize::from(area.height.saturating_sub(5))
            .min(matches.len())
            .max(1);
        let height = (visible as u16 + 5).min(area.height).max(1);
        let popup = Rect::new(
            (area.width.saturating_sub(width)) / 2,
            (area.height.saturating_sub(height)) / 4,
            width,
            height,
        );
        let inner = popup.inner(ratatui::layout::Margin::new(1, 1));
        let query_area = Rect::new(inner.x, inner.y, inner.width, inner.height.min(1));
        let list_area = Rect::new(
            inner.x,
            inner.y.saturating_add(2),
            inner.width,
            inner.height.saturating_sub(3),
        );
        let start = selected.saturating_sub(usize::from(list_area.height).saturating_sub(1));
        let items = matches
            .iter()
            .enumerate()
            .skip(start)
            .take(usize::from(list_area.height))
            .filter_map(|(match_index, file_index)| {
                let file = files.get(*file_index)?;
                let label =
                    truncate_path_tail(&file.label, usize::from(list_area.width).saturating_sub(1));
                let line = Line::raw(format!(" {label}"));
                Some(if match_index == *selected {
                    ListItem::new(line).style(selection_style(true))
                } else {
                    ListItem::new(line)
                })
            })
            .collect::<Vec<_>>();
        let status = if *loading {
            "indexing files…".to_string()
        } else if matches.is_empty() {
            "no matching files".to_string()
        } else if *truncated {
            format!(
                "{} matches · first {QUICK_OPEN_FILE_LIMIT} files indexed",
                matches.len()
            )
        } else {
            format!("{} matches", matches.len())
        };

        frame.render_widget(Clear, popup);
        frame.render_widget(
            ratatui::widgets::Block::bordered()
                .title(" Quick Open ")
                .border_style(Style::default().dim()),
            popup,
        );
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled(" > ", Style::default().bold()),
                Span::raw(query),
                Span::styled("█", Style::default().dim()),
            ])),
            query_area,
        );
        frame.render_widget(List::new(items), list_area);
        if inner.height > 1 {
            frame.render_widget(
                Paragraph::new(status.dim()).alignment(Alignment::Right),
                Rect::new(inner.x, inner.y + inner.height - 1, inner.width, 1),
            );
        }
    }

    pub(super) fn draw_content_search(&mut self, frame: &mut Frame, area: Rect) {
        let Some(Overlay::ContentSearch {
            query,
            replace,
            include,
            exclude,
            hits,
            selected,
            truncated,
            loading,
            searched,
            details_expanded,
            focus,
            options,
            error,
            ..
        }) = self.overlay.as_ref()
        else {
            return;
        };
        let query = query.clone();
        let replace = replace.clone();
        let include = include.clone();
        let exclude = exclude.clone();
        let hits = std::sync::Arc::clone(hits);
        let selected = *selected;
        let truncated = *truncated;
        let loading = *loading;
        let searched = *searched;
        let details_expanded = *details_expanded;
        let focus = *focus;
        let options = *options;
        let error = error.clone();
        let has_error = error.is_some();

        self.search_zones = SearchZones::default();
        self.search_result_rows.clear();
        if area.height == 0 || area.width == 0 {
            return;
        }

        let title = Rect::new(area.x, area.y, area.width, 1);
        let toolbar_width = 9.min(area.width);
        let toolbar_x = area.x + area.width.saturating_sub(toolbar_width);
        let (refresh_icon, clear_icon, details_icon) = search_toolbar_icons(self.theme);
        frame.render_widget(Paragraph::new(" Search").bold(), title);
        self.search_zones.refresh = Rect::new(toolbar_x, title.y, 3.min(toolbar_width), 1);
        self.search_zones.clear = Rect::new(toolbar_x.saturating_add(3), title.y, 3, 1);
        self.search_zones.details = Rect::new(toolbar_x.saturating_add(6), title.y, 3, 1);
        let hovered = |rect: Rect| {
            self.mouse_pos.is_some_and(|(x, y)| {
                x >= rect.x && x < rect.right() && y >= rect.y && y < rect.bottom()
            })
        };
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled(
                    format!(" {refresh_icon} "),
                    chrome_button_style(hovered(self.search_zones.refresh)),
                ),
                Span::styled(
                    format!(" {clear_icon} "),
                    chrome_button_style(hovered(self.search_zones.clear)),
                ),
                Span::styled(
                    format!(" {details_icon} "),
                    chrome_button_style(hovered(self.search_zones.details)),
                ),
            ]))
            .alignment(Alignment::Right),
            Rect::new(toolbar_x, title.y, toolbar_width, 1),
        );

        let query_y = area.y.saturating_add(2);
        let query_box = Rect::new(
            area.x.saturating_add(2),
            query_y,
            area.width.saturating_sub(3),
            3,
        );
        let option_width = query_box.width.min(9);
        let option_x = query_box.x
            + query_box
                .width
                .saturating_sub(option_width.saturating_add(1));
        let query_border = if focus == SearchFocus::Query {
            Style::default().fg(palette().accent_focus)
        } else {
            Style::default().dim()
        };
        frame.render_widget(Block::bordered().border_style(query_border), query_box);
        let query_inner = Rect::new(
            query_box.x.saturating_add(1),
            query_box.y.saturating_add(1),
            query_box
                .width
                .saturating_sub(option_width.saturating_add(2)),
            1,
        );
        self.search_zones.query = query_inner;
        frame.render_widget(
            Paragraph::new(search_input_line(
                &query,
                "Search",
                focus == SearchFocus::Query,
                query_inner.width,
            )),
            query_inner,
        );

        let option_style = |active: bool| {
            if active {
                selection_style(true)
            } else {
                Style::default().dim()
            }
        };
        let options_area = Rect::new(option_x, query_box.y.saturating_add(1), option_width, 1);
        let option_spans = [
            Span::styled("Aa ", option_style(options.match_case)),
            Span::styled("ab ", option_style(options.whole_word)),
            Span::styled(".* ", option_style(options.regex)),
        ];
        let mut option_cursor = options_area.x;
        let mut option_bounds = Vec::new();
        for span in &option_spans {
            let width = span.width() as u16;
            option_bounds.push(Rect::new(option_cursor, options_area.y, width, 1));
            option_cursor = option_cursor.saturating_add(width);
        }
        self.search_zones.match_case = option_bounds[0];
        self.search_zones.whole_word = option_bounds[1];
        self.search_zones.regex = option_bounds[2];
        frame.render_widget(
            Paragraph::new(Line::from(option_spans.to_vec())),
            options_area,
        );

        let replace_y = query_box.y.saturating_add(query_box.height);
        let replace_box = Rect::new(
            area.x.saturating_add(2),
            replace_y,
            area.width.saturating_sub(3),
            3,
        );
        let replace_border = if focus == SearchFocus::Replace {
            Style::default().fg(palette().accent_focus)
        } else {
            Style::default().dim()
        };
        frame.render_widget(Block::bordered().border_style(replace_border), replace_box);
        let replace_inner = Rect::new(
            replace_box.x.saturating_add(1),
            replace_box.y.saturating_add(1),
            replace_box.width.saturating_sub(2),
            1,
        );
        self.search_zones.replace = replace_inner;
        frame.render_widget(
            Paragraph::new(search_input_line(
                &replace,
                "Replace",
                focus == SearchFocus::Replace,
                replace_inner.width,
            )),
            replace_inner,
        );
        let mut results_y = replace_box
            .y
            .saturating_add(replace_box.height)
            .saturating_add(1);

        if details_expanded {
            let include_label = Rect::new(
                area.x.saturating_add(2),
                results_y,
                area.width.saturating_sub(3),
                1,
            );
            frame.render_widget(Paragraph::new("files to include").dim(), include_label);
            let include_box = Rect::new(
                area.x.saturating_add(2),
                results_y.saturating_add(1),
                area.width.saturating_sub(3),
                3,
            );
            frame.render_widget(
                Block::bordered().border_style(if focus == SearchFocus::Include {
                    Style::default().fg(palette().accent_focus)
                } else {
                    Style::default().dim()
                }),
                include_box,
            );
            let include_inner = Rect::new(
                include_box.x.saturating_add(1),
                include_box.y.saturating_add(1),
                include_box.width.saturating_sub(2),
                1,
            );
            self.search_zones.include = include_inner;
            frame.render_widget(
                Paragraph::new(search_input_line(
                    &include,
                    "e.g. *.ts, src/**/include",
                    focus == SearchFocus::Include,
                    include_inner.width,
                )),
                include_inner,
            );

            let exclude_label_y = include_box.y.saturating_add(include_box.height);
            let exclude_label = Rect::new(
                area.x.saturating_add(2),
                exclude_label_y,
                area.width.saturating_sub(3),
                1,
            );
            frame.render_widget(Paragraph::new("files to exclude").dim(), exclude_label);
            let exclude_box = Rect::new(
                area.x.saturating_add(2),
                exclude_label_y.saturating_add(1),
                area.width.saturating_sub(3),
                3,
            );
            frame.render_widget(
                Block::bordered().border_style(if focus == SearchFocus::Exclude {
                    Style::default().fg(palette().accent_focus)
                } else {
                    Style::default().dim()
                }),
                exclude_box,
            );
            let exclude_inner = Rect::new(
                exclude_box.x.saturating_add(1),
                exclude_box.y.saturating_add(1),
                exclude_box.width.saturating_sub(2),
                1,
            );
            self.search_zones.exclude = exclude_inner;
            frame.render_widget(
                Paragraph::new(search_input_line(
                    &exclude,
                    "e.g. node_modules, **/*.min.js",
                    focus == SearchFocus::Exclude,
                    exclude_inner.width,
                )),
                exclude_inner,
            );
            results_y = exclude_box
                .y
                .saturating_add(exclude_box.height)
                .saturating_add(1);
        }

        let status = if let Some(error) = error {
            Some(error)
        } else if loading {
            Some("Searching…".to_string())
        } else if !searched {
            None
        } else if hits.is_empty() {
            Some("No results found".to_string())
        } else if truncated {
            Some(format!("{} results · result limit reached", hits.len()))
        } else {
            Some(format!("{} results", hits.len()))
        };
        if results_y >= area.y.saturating_add(area.height) {
            return;
        }
        let list_y = if let Some(status) = status {
            let status_area = Rect::new(
                area.x.saturating_add(1),
                results_y,
                area.width.saturating_sub(2),
                1,
            );
            frame.render_widget(
                Paragraph::new(status).style(if has_error {
                    Style::default().fg(palette().deleted)
                } else {
                    Style::default().dim()
                }),
                status_area,
            );
            results_y.saturating_add(1)
        } else {
            results_y
        };
        let list_area = Rect::new(
            area.x,
            list_y,
            area.width,
            area.y.saturating_add(area.height).saturating_sub(list_y),
        );
        let mut rows: Vec<(Option<usize>, Line<'static>)> = Vec::new();
        let mut hit_index = 0;
        while hit_index < hits.len() {
            let label = &hits[hit_index].label;
            let mut end = hit_index + 1;
            while end < hits.len() && hits[end].label == *label {
                end += 1;
            }
            let count = end - hit_index;
            let count_text = format!(" {count}");
            let label_width =
                usize::from(list_area.width).saturating_sub(2 + Span::raw(&count_text).width());
            rows.push((
                None,
                Line::from(vec![
                    Span::styled("⌄ ", Style::default().dim()),
                    Span::styled(
                        truncate_path_tail(label, label_width),
                        Style::default().bold(),
                    ),
                    Span::styled(count_text, Style::default().dim()),
                ]),
            ));
            for index in hit_index..end {
                let hit = &hits[index];
                let prefix = format!("   {}: ", hit.line);
                let context_width =
                    usize::from(list_area.width).saturating_sub(Span::raw(&prefix).width());
                let mut spans = vec![Span::styled(
                    prefix,
                    Style::default().fg(palette().accent_focus),
                )];
                spans.extend(highlighted_search_context(
                    &hit.context,
                    &hit.matches,
                    context_width,
                    Style::default().fg(palette().header_accent).bold(),
                ));
                rows.push((Some(index), Line::from(spans)));
            }
            hit_index = end;
        }
        let selected_row = rows
            .iter()
            .position(|(index, _)| *index == Some(selected))
            .unwrap_or(0);
        let viewport = usize::from(list_area.height);
        let max_start = rows.len().saturating_sub(viewport);
        let mut start = if self.search_snap {
            selected_row.saturating_sub(viewport / 2).min(max_start)
        } else {
            self.search_scroll.min(max_start)
        };
        if self.search_snap {
            while start > 0 && rows[start].0.is_some() {
                start -= 1;
            }
        }
        self.search_scroll = start;
        self.search_snap = false;
        for (row_offset, (index, line)) in rows.into_iter().skip(start).take(viewport).enumerate() {
            let row_area = Rect::new(
                list_area.x,
                list_area.y + row_offset as u16,
                list_area.width,
                1,
            );
            if let Some(index) = index {
                self.search_result_rows.push((row_area, index));
                frame.render_widget(
                    Paragraph::new(line).style(if index == selected {
                        selection_style(focus == SearchFocus::Results)
                    } else {
                        Style::default()
                    }),
                    row_area,
                );
            } else {
                frame.render_widget(Paragraph::new(line), row_area);
            }
        }
    }
}

#[cfg(test)]
pub(super) fn content_line_matches(
    line: &str,
    query: &str,
    options: SearchOptions,
    pattern: Option<&Regex>,
) -> bool {
    if let Some(pattern) = pattern {
        return pattern.is_match(line);
    }
    !literal_match_ranges(line, query, options).is_empty()
}

//! The Source Control activity: a read-only commit graph for a narrow
//! sidebar, graph first. Every commit takes two rows: its node with its refs
//! (and, when wide enough, hash, age and author), then the lanes running on
//! down beside its subject. Lanes are two cells apart, so merges and forks
//! read as real edges even in a 24-column dock. The selected commit's hash,
//! author and age sit in a strip at the bottom; Enter grows that strip into
//! the full message and changed files, and `d` opens the patch in the
//! preview pane.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, TryRecvError};
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Paragraph};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use herdr_sidebar::gitgraph::{
    self, BranchFilter, CommitDetail, GraphCell, GraphRow, RefKind, classify_ref,
};
use herdr_sidebar::ui::{draw_scrollbar, hits, palette, selection_style};

/// How often HEAD and the refs are checked for movement.
const POLL_EVERY: Duration = Duration::from_secs(2);
/// Commits loaded at first, and added each time the end comes into view.
const PAGE_COMMITS: usize = 200;
/// Terminal rows per commit at least: the node row and the subject row.
const ROW_HEIGHT: u16 = 2;
/// A subject wraps onto at most this many rows before it is cut.
const MAX_SUBJECT_LINES: usize = 3;
/// Commits one wheel notch moves.
const WHEEL_COMMITS: usize = 2;

const NODE: char = '●';
/// HEAD's node: a different shape, not only a different color.
const HEAD_NODE: char = '◉';
/// Below a commit whose parent is outside the loaded history.
const BOUNDARY: char = '┆';
const LANE_OVERFLOW: char = '…';

/// What the sidebar must do for the graph.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GraphAction {
    None,
    /// Leave the graph for the file tree.
    Close,
    /// Show `git show <hash>` in the preview pane.
    OpenShow {
        root: PathBuf,
        hash: String,
    },
    Copy(String),
}

struct Loaded {
    dir: PathBuf,
    filter: BranchFilter,
    limit: usize,
    root: Result<PathBuf, String>,
    signature: Option<String>,
    /// `None`: nothing moved since the last load.
    rows: Option<Result<Vec<GraphRow>, String>>,
}

/// The bottom strip grown to the whole commit (Enter).
struct Expanded {
    hash: String,
    detail: Option<Result<CommitDetail, String>>,
    job: Option<Receiver<Result<CommitDetail, String>>>,
    scroll: usize,
    lines: usize,
}

struct Picker {
    options: Vec<BranchFilter>,
    selected: usize,
    scroll: usize,
    rect: Rect,
}

#[derive(Default)]
struct Search {
    query: String,
    editing: bool,
    /// Rows that match, in order. The graph keeps every row.
    matches: Vec<usize>,
}

pub struct GraphView {
    dir: PathBuf,
    root: Option<PathBuf>,
    filter: BranchFilter,
    limit: usize,
    rows: Vec<GraphRow>,
    /// Rows with a parent outside the loaded history.
    boundary: Vec<bool>,
    error: Option<String>,
    signature: Option<String>,
    job: Option<Receiver<Loaded>>,
    last_poll: Option<Instant>,
    loaded_once: bool,
    selected: usize,
    selected_hash: Option<String>,
    /// First commit shown.
    scroll: usize,
    /// Bring the selection into view on the next draw: set by keys and
    /// clicks, never by the wheel, which scrolls freely.
    snap: bool,
    expanded: Option<Expanded>,
    picker: Option<Picker>,
    search: Search,
    pending_g: bool,
    // Geometry from the last draw.
    list: Rect,
    strip: Rect,
    title: Rect,
    filter_zone: (u16, u16),
    hovered: Option<usize>,
    /// Screen rows `[start, end)` of each commit drawn last frame.
    drawn: Vec<(u16, u16, usize)>,
    /// Commits that fully fit, and the furthest scroll, from the last draw.
    fit: Option<usize>,
    max_scroll_cache: Option<usize>,
}

impl GraphView {
    pub fn new(dir: PathBuf) -> Self {
        let mut view = Self::empty(dir);
        view.request(true);
        view
    }

    fn empty(dir: PathBuf) -> Self {
        Self {
            dir,
            root: None,
            filter: BranchFilter::All,
            limit: PAGE_COMMITS,
            rows: Vec::new(),
            boundary: Vec::new(),
            error: None,
            signature: None,
            job: None,
            last_poll: None,
            loaded_once: false,
            selected: 0,
            selected_hash: None,
            scroll: 0,
            snap: true,
            expanded: None,
            picker: None,
            search: Search::default(),
            pending_g: false,
            list: Rect::default(),
            strip: Rect::default(),
            title: Rect::default(),
            filter_zone: (0, 0),
            hovered: None,
            drawn: Vec::new(),
            fit: None,
            max_scroll_cache: None,
        }
    }

    /// The sidebar's folder moved: follow it to its repository.
    pub fn set_dir(&mut self, dir: &Path) {
        if self.dir == dir {
            return;
        }
        self.dir = dir.to_path_buf();
        self.limit = PAGE_COMMITS;
        self.request(true);
    }

    /// Whether keys like `1`–`4` go to a text box instead of switching views.
    pub fn captures_text(&self) -> bool {
        self.search.editing
    }

    /// Take finished work; check for moved refs every [`POLL_EVERY`]; load
    /// more history once its end is in view.
    pub fn tick(&mut self) {
        if let Some(rx) = &self.job {
            match rx.try_recv() {
                Ok(loaded) => {
                    self.job = None;
                    self.apply(loaded);
                }
                Err(TryRecvError::Disconnected) => self.job = None,
                Err(TryRecvError::Empty) => {}
            }
        }
        if let Some(expanded) = &mut self.expanded
            && let Some(rx) = &expanded.job
        {
            match rx.try_recv() {
                Ok(detail) => {
                    expanded.detail = Some(detail);
                    expanded.job = None;
                }
                Err(TryRecvError::Disconnected) => expanded.job = None,
                Err(TryRecvError::Empty) => {}
            }
        }
        if self.wants_more() {
            self.limit += PAGE_COMMITS;
            self.request(true);
        } else if self.last_poll.is_none_or(|at| at.elapsed() >= POLL_EVERY) {
            self.request(false);
        }
    }

    /// The loaded history is full and its end is (nearly) on screen.
    fn wants_more(&self) -> bool {
        self.job.is_none()
            && self.rows.len() >= self.limit
            && self.scroll + self.page() + 5 >= self.rows.len()
    }

    /// Start a background check (and reload when something moved, or `force`).
    fn request(&mut self, force: bool) {
        if self.job.is_some() {
            return;
        }
        self.last_poll = Some(Instant::now());
        let dir = self.dir.clone();
        let filter = self.filter.clone();
        let limit = self.limit;
        let previous = (!force).then(|| self.signature.clone()).flatten();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let root = gitgraph::repo_root(&dir);
            let (signature, rows) = match &root {
                Ok(root) => match gitgraph::signature(root) {
                    Ok(sig) if previous.as_ref() == Some(&sig) => (Some(sig), None),
                    Ok(sig) => (Some(sig), Some(gitgraph::load(root, &filter, limit))),
                    Err(e) => (None, Some(Err(e))),
                },
                Err(_) => (None, None),
            };
            let _ = tx.send(Loaded {
                dir,
                filter,
                limit,
                root,
                signature,
                rows,
            });
        });
        self.job = Some(rx);
    }

    fn apply(&mut self, loaded: Loaded) {
        // Stale: the folder, filter or page size changed while it ran.
        if loaded.dir != self.dir || loaded.filter != self.filter || loaded.limit != self.limit {
            self.request(true);
            return;
        }
        self.loaded_once = true;
        match loaded.root {
            Err(_) => {
                self.root = None;
                self.set_rows(Vec::new());
                self.signature = None;
                self.error = Some("not a git repository".into());
            }
            Ok(root) => {
                if self.root.as_ref() != Some(&root) {
                    self.expanded = None;
                    self.selected_hash = None;
                    self.scroll = 0;
                    self.snap = true;
                }
                self.root = Some(root);
                self.signature = loaded.signature;
                match loaded.rows {
                    None => {}
                    Some(Ok(rows)) => {
                        self.error = None;
                        self.set_rows(rows);
                    }
                    Some(Err(e)) => {
                        self.error = Some(e);
                        self.set_rows(Vec::new());
                    }
                }
            }
        }
    }

    fn set_rows(&mut self, rows: Vec<GraphRow>) {
        let loaded: HashSet<&str> = rows.iter().map(|r| r.commit.hash.as_str()).collect();
        self.boundary = rows
            .iter()
            .map(|r| {
                r.commit
                    .parents
                    .iter()
                    .any(|p| !loaded.contains(p.as_str()))
            })
            .collect();
        self.rows = rows;
        // Keep the selected commit by its hash.
        let kept = self
            .selected_hash
            .as_deref()
            .and_then(|hash| self.rows.iter().position(|r| r.commit.hash == hash));
        self.selected = kept
            .unwrap_or(self.selected)
            .min(self.rows.len().saturating_sub(1));
        self.selected_hash = self.rows.get(self.selected).map(|r| r.commit.hash.clone());
        self.rematch();
        self.refresh_expanded();
    }

    fn select(&mut self, index: usize) {
        if self.rows.is_empty() {
            return;
        }
        self.selected = index.min(self.rows.len() - 1);
        self.selected_hash = Some(self.rows[self.selected].commit.hash.clone());
        self.snap = true;
        self.refresh_expanded();
    }

    fn step(&mut self, delta: isize) {
        self.select(self.selected.saturating_add_signed(delta));
    }

    /// Commits that fit in the list.
    fn page(&self) -> usize {
        self.fit
            .unwrap_or(usize::from(self.list.height / ROW_HEIGHT))
            .max(1)
    }

    fn max_scroll(&self) -> usize {
        self.max_scroll_cache
            .unwrap_or_else(|| self.rows.len().saturating_sub(self.page()))
    }

    fn selected_row(&self) -> Option<&GraphRow> {
        self.rows.get(self.selected)
    }

    fn toggle_expanded(&mut self) {
        if self.expanded.is_some() {
            self.expanded = None;
        } else {
            self.open_expanded();
        }
    }

    /// Load the selected commit's details off the UI thread.
    fn open_expanded(&mut self) {
        let (Some(root), Some(row)) = (self.root.clone(), self.selected_row()) else {
            return;
        };
        let hash = row.commit.hash.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let wanted = hash.clone();
        std::thread::spawn(move || {
            let _ = tx.send(gitgraph::detail(&root, &wanted));
        });
        self.expanded = Some(Expanded {
            hash,
            detail: None,
            job: Some(rx),
            scroll: 0,
            lines: 0,
        });
    }

    /// While the full details show, they follow the selection.
    fn refresh_expanded(&mut self) {
        let Some(expanded) = &self.expanded else {
            return;
        };
        if self.selected_hash.as_deref() != Some(expanded.hash.as_str()) {
            self.open_expanded();
        }
    }

    fn open_picker(&mut self) {
        let Some(root) = &self.root else { return };
        let mut options = vec![BranchFilter::All, BranchFilter::Local];
        options.extend(
            gitgraph::branches(root)
                .into_iter()
                .map(BranchFilter::Branch),
        );
        let selected = options.iter().position(|o| *o == self.filter).unwrap_or(0);
        self.picker = Some(Picker {
            options,
            selected,
            scroll: 0,
            rect: Rect::default(),
        });
    }

    fn set_filter(&mut self, filter: BranchFilter) {
        self.picker = None;
        if filter != self.filter {
            self.filter = filter;
            self.limit = PAGE_COMMITS;
            self.request(true);
        }
    }

    fn rematch(&mut self) {
        let query = self.search.query.trim();
        self.search.matches = if query.is_empty() {
            Vec::new()
        } else {
            (0..self.rows.len())
                .filter(|&i| gitgraph::matches_query(&self.rows[i], query))
                .collect()
        };
    }

    /// Select the next (or previous) match, wrapping; `from_here` counts
    /// the selected commit itself.
    fn jump_match(&mut self, forward: bool, from_here: bool) {
        let matches = &self.search.matches;
        if matches.is_empty() {
            return;
        }
        let at = self.selected;
        let target = if forward {
            matches
                .iter()
                .copied()
                .find(|&m| if from_here { m >= at } else { m > at })
                .unwrap_or(matches[0])
        } else {
            matches
                .iter()
                .rev()
                .copied()
                .find(|&m| m < at)
                .unwrap_or(matches[matches.len() - 1])
        };
        self.select(target);
    }

    fn show_selected(&self) -> GraphAction {
        match (&self.root, self.selected_row()) {
            (Some(root), Some(row)) => GraphAction::OpenShow {
                root: root.clone(),
                hash: row.commit.hash.clone(),
            },
            _ => GraphAction::None,
        }
    }

    fn copy_selected(&self) -> GraphAction {
        self.selected_row().map_or(GraphAction::None, |row| {
            GraphAction::Copy(row.commit.hash.clone())
        })
    }

    pub fn hint(&self) -> &'static str {
        if self.search.editing {
            " ⏎ keep · esc clear"
        } else if self.picker.is_some() {
            " ⏎ pick · esc cancel"
        } else if self.expanded.is_some() {
            " d diff · y copy · esc close"
        } else if !self.search.matches.is_empty() {
            " n/N next · esc clear"
        } else {
            " ⏎ detail · / find · f scope"
        }
    }

    pub fn on_key(&mut self, key: KeyEvent) -> GraphAction {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let pending_g = std::mem::take(&mut self.pending_g);
        if self.search.editing {
            match key.code {
                KeyCode::Esc => {
                    self.search = Search::default();
                }
                KeyCode::Enter => self.search.editing = false,
                KeyCode::Backspace => {
                    self.search.query.pop();
                    self.rematch();
                    self.jump_match(true, true);
                }
                KeyCode::Down => self.jump_match(true, false),
                KeyCode::Up => self.jump_match(false, false),
                KeyCode::Char('u') if ctrl => {
                    self.search.query.clear();
                    self.rematch();
                }
                KeyCode::Char(c) if !ctrl && !c.is_control() => {
                    self.search.query.push(c);
                    self.rematch();
                    self.jump_match(true, true);
                }
                _ => {}
            }
            return GraphAction::None;
        }
        if let Some(picker) = &mut self.picker {
            let len = picker.options.len();
            match key.code {
                KeyCode::Esc | KeyCode::Char('q' | 'b') => self.picker = None,
                KeyCode::Down | KeyCode::Char('j') => {
                    picker.selected = (picker.selected + 1).min(len.saturating_sub(1));
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    picker.selected = picker.selected.saturating_sub(1);
                }
                KeyCode::Enter | KeyCode::Char(' ') => {
                    let choice = picker.options.get(picker.selected).cloned();
                    if let Some(choice) = choice {
                        self.set_filter(choice);
                    }
                }
                _ => {}
            }
            return GraphAction::None;
        }
        if let Some(expanded) = &mut self.expanded {
            match key.code {
                KeyCode::Char('J') => {
                    expanded.scroll = expanded.scroll.saturating_add(1);
                    return GraphAction::None;
                }
                KeyCode::Char('K') => {
                    expanded.scroll = expanded.scroll.saturating_sub(1);
                    return GraphAction::None;
                }
                KeyCode::Esc | KeyCode::Char('q') => {
                    self.expanded = None;
                    return GraphAction::None;
                }
                _ => {}
            }
        }
        let half = (self.page() / 2).max(1) as isize;
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => {
                if self.search.query.is_empty() {
                    return GraphAction::Close;
                }
                self.search = Search::default();
            }
            KeyCode::Down | KeyCode::Char('j') => self.step(1),
            KeyCode::Up | KeyCode::Char('k') => self.step(-1),
            KeyCode::PageDown => self.step(self.page() as isize),
            KeyCode::PageUp => self.step(-(self.page() as isize)),
            KeyCode::Char('d') if ctrl => self.step(half),
            KeyCode::Char('u') if ctrl => self.step(-half),
            KeyCode::Char('g') if pending_g => self.select(0),
            KeyCode::Char('g') => self.pending_g = true,
            KeyCode::Home => self.select(0),
            KeyCode::End | KeyCode::Char('G') => self.select(usize::MAX),
            KeyCode::Enter | KeyCode::Char(' ') => self.toggle_expanded(),
            KeyCode::Char('d') => return self.show_selected(),
            KeyCode::Char('y') => return self.copy_selected(),
            KeyCode::Char('b') => self.open_picker(),
            KeyCode::Char('f') => {
                let next = match self.filter {
                    BranchFilter::All => BranchFilter::Local,
                    _ => BranchFilter::All,
                };
                self.set_filter(next);
            }
            KeyCode::Char('/') => {
                self.search.editing = true;
            }
            KeyCode::Char('n') => self.jump_match(true, false),
            KeyCode::Char('N') => self.jump_match(false, false),
            KeyCode::Char('r') => self.request(true),
            _ => {}
        }
        GraphAction::None
    }

    /// The commit drawn at screen row `y`, if any.
    fn commit_at(&self, y: u16) -> Option<usize> {
        if y < self.list.y || y >= self.list.bottom() {
            return None;
        }
        self.drawn
            .iter()
            .find(|(start, end, _)| y >= *start && y < *end)
            .map(|(_, _, index)| *index)
    }

    pub fn on_mouse(&mut self, mouse: MouseEvent) -> GraphAction {
        let (x, y) = (mouse.column, mouse.row);
        if let Some(picker) = &mut self.picker {
            let inner = inner(picker.rect);
            match mouse.kind {
                MouseEventKind::ScrollDown => {
                    picker.selected =
                        (picker.selected + 1).min(picker.options.len().saturating_sub(1));
                }
                MouseEventKind::ScrollUp => picker.selected = picker.selected.saturating_sub(1),
                MouseEventKind::Down(MouseButton::Left) => {
                    if hits(inner, x, y) {
                        let index = usize::from(y - inner.y) + picker.scroll;
                        let choice = picker.options.get(index).cloned();
                        if let Some(choice) = choice {
                            self.set_filter(choice);
                        }
                    } else {
                        self.picker = None;
                    }
                }
                _ => {}
            }
            return GraphAction::None;
        }
        if hits(self.strip, x, y) {
            if let Some(expanded) = &mut self.expanded {
                match mouse.kind {
                    MouseEventKind::ScrollDown => expanded.scroll += 2,
                    MouseEventKind::ScrollUp => {
                        expanded.scroll = expanded.scroll.saturating_sub(2);
                    }
                    _ => {}
                }
            }
            if mouse.kind == MouseEventKind::Down(MouseButton::Left) {
                self.toggle_expanded();
            }
            return GraphAction::None;
        }
        self.hovered = None;
        match mouse.kind {
            MouseEventKind::ScrollDown if hits(self.list, x, y) => {
                self.scroll = (self.scroll + WHEEL_COMMITS).min(self.max_scroll());
                self.snap = false;
            }
            MouseEventKind::ScrollUp if hits(self.list, x, y) => {
                self.scroll = self.scroll.saturating_sub(WHEEL_COMMITS);
                self.snap = false;
            }
            MouseEventKind::Moved => self.hovered = self.commit_at(y),
            MouseEventKind::Down(MouseButton::Left) => {
                if hits(self.title, x, y) {
                    if x >= self.filter_zone.0 && x < self.filter_zone.1 {
                        self.open_picker();
                    } else {
                        self.search.editing = true;
                    }
                } else if let Some(index) = self.commit_at(y) {
                    if index == self.selected {
                        self.toggle_expanded();
                    } else {
                        self.select(index);
                    }
                }
            }
            MouseEventKind::Down(MouseButton::Right) => {
                if let Some(index) = self.commit_at(y) {
                    self.select(index);
                    return self.show_selected();
                }
            }
            _ => {}
        }
        GraphAction::None
    }

    pub fn draw(&mut self, frame: &mut Frame, area: Rect) {
        if area.height < 4 || area.width < 8 {
            return;
        }
        let title = Rect::new(area.x, area.y, area.width, 1);
        let body = Rect::new(area.x, area.y + 1, area.width, area.height - 1);
        // The strip: two rows (rule + hash · author · age) when there is
        // room, or most of the pane while expanded.
        let strip_height = if self.expanded.is_some() {
            (body.height * 3 / 5)
                .max(6)
                .min(body.height.saturating_sub(4))
        } else if body.height >= 12 {
            2
        } else {
            0
        };
        let list = Rect::new(body.x, body.y, body.width, body.height - strip_height);
        let strip = Rect::new(body.x, list.bottom(), body.width, strip_height);
        self.title = title;
        self.list = list;
        self.strip = strip;
        self.draw_title(frame, title);

        if self.rows.is_empty() {
            let text = if !self.loaded_once {
                "loading…".to_string()
            } else if let Some(e) = &self.error {
                e.clone()
            } else {
                "no commits yet".into()
            };
            frame.render_widget(Paragraph::new(format!(" {text}")).dim(), list);
            self.draw_picker(frame, list);
            return;
        }

        let width = usize::from(list.width.saturating_sub(1));
        let height = usize::from(list.height);
        let lanes_from = |scroll: usize| {
            self.rows[scroll.min(self.rows.len() - 1)..(scroll + height).min(self.rows.len())]
                .iter()
                .map(|r| r.cells.len().max(r.below.len()))
                .max()
                .unwrap_or(1)
                .clamp(1, lane_cap(width))
        };
        let room = |lanes: usize| text_room(width, lanes);
        let rows_of = |i: usize, lanes: usize| commit_height(&self.rows[i], room(lanes));
        if self.snap {
            if self.selected < self.scroll {
                self.scroll = self.selected;
            } else {
                let lanes = lanes_from(self.scroll);
                while self.scroll < self.selected
                    && (self.scroll..=self.selected)
                        .map(|i| rows_of(i, lanes))
                        .sum::<usize>()
                        > height
                {
                    self.scroll += 1;
                }
            }
            self.snap = false;
        }
        // The furthest scroll that still fills the list.
        let end_lanes = lanes_from(self.rows.len().saturating_sub(height));
        let (mut first, mut used) = (self.rows.len(), 0);
        while first > 0 && used + rows_of(first - 1, end_lanes) <= height {
            used += rows_of(first - 1, end_lanes);
            first -= 1;
        }
        self.max_scroll_cache = Some(first);
        self.scroll = self.scroll.min(first);

        let lanes = lanes_from(self.scroll);
        let now = now();
        let matched: HashSet<usize> = self.search.matches.iter().copied().collect();
        let mut lines = Vec::with_capacity(height);
        self.drawn.clear();
        let mut fit = 0;
        for index in self.scroll..self.rows.len() {
            if lines.len() >= height {
                break;
            }
            // Focus is on the node, not the row: no row background.
            let style = Style::default();
            let look = RowLook {
                lanes,
                width,
                boundary: self.boundary.get(index).copied().unwrap_or(false),
                selected: index == self.selected,
                hovered: self.hovered == Some(index),
                matched: matched.contains(&index),
                now,
            };
            let start = lines.len();
            lines.extend(
                commit_lines(&self.rows[index], &look)
                    .into_iter()
                    .map(|line| line.style(style)),
            );
            if lines.len() <= height {
                fit += 1;
            }
            let end = lines.len().min(height);
            self.drawn
                .push((list.y + start as u16, list.y + end as u16, index));
        }
        lines.truncate(height);
        self.fit = Some(fit);
        frame.render_widget(Paragraph::new(lines), list);
        draw_scrollbar(frame, list, self.rows.len(), fit.max(1), self.scroll);
        self.draw_strip(frame, strip, width);
        self.draw_picker(frame, list);
    }

    fn draw_title(&mut self, frame: &mut Frame, area: Rect) {
        let colors = palette();
        let width = usize::from(area.width);
        if self.search.editing || !self.search.query.is_empty() {
            let position = self
                .search
                .matches
                .iter()
                .position(|&m| m == self.selected)
                .map_or(0, |p| p + 1);
            let count = format!("{position}/{} ", self.search.matches.len());
            let cursor = if self.search.editing { "▏" } else { "" };
            let room = width.saturating_sub(count.width() + 3 + cursor.width());
            let query = tail_to(&self.search.query, room);
            let used = 3 + query.width() + cursor.width();
            let line = Line::from(vec![
                Span::styled(" / ", Style::default().fg(colors.accent).bold()),
                Span::raw(query),
                Span::styled(cursor, Style::default().fg(colors.accent)),
                Span::raw(" ".repeat(width.saturating_sub(used + count.width()))),
                Span::raw(count).dim(),
            ]);
            frame.render_widget(Paragraph::new(line), area);
            self.filter_zone = (0, 0);
            return;
        }
        let right = if !self.loaded_once {
            "… ".to_string()
        } else if self.rows.len() >= self.limit {
            format!("{}+ ", self.rows.len())
        } else {
            format!("{} ", self.rows.len())
        };
        let label = truncate(
            &format!("{} ▾", self.filter.label()),
            width.saturating_sub(right.width() + 9),
        );
        let start = area.x + 7;
        self.filter_zone = (start, start + label.width() as u16);
        let pad = width.saturating_sub(7 + label.width() + right.width());
        let line = Line::from(vec![
            Span::styled(" Graph ", Style::default().bold()),
            Span::styled(label, Style::default().fg(colors.header_accent)),
            Span::raw(" ".repeat(pad)),
            Span::raw(right).dim(),
        ]);
        frame.render_widget(Paragraph::new(line), area);
    }

    /// The bottom strip: a rule over the selected commit's hash, author
    /// and age; expanded, its whole message and changed files.
    fn draw_strip(&mut self, frame: &mut Frame, area: Rect, width: usize) {
        if area.height == 0 {
            return;
        }
        let Some(row) = self.rows.get(self.selected) else {
            return;
        };
        let colors = palette();
        let rule = Line::styled(
            "─".repeat(usize::from(area.width)),
            Style::default().fg(colors.accent).dim(),
        );
        let Some(expanded) = &mut self.expanded else {
            let meta = meta_line(row, now(), usize::from(area.width).saturating_sub(1));
            frame.render_widget(Paragraph::new(vec![rule, meta]), area);
            return;
        };
        let mut lines = vec![rule];
        let body: Vec<Line> = match &expanded.detail {
            None => vec![Line::raw(" loading…").dim()],
            Some(detail) => detail_lines(Some(row), detail, width.saturating_sub(1))
                .into_iter()
                .map(|line| {
                    let mut spans = vec![Span::raw(" ")];
                    spans.extend(line.spans);
                    Line::from(spans).style(line.style)
                })
                .collect(),
        };
        expanded.lines = body.len();
        let visible = usize::from(area.height - 1);
        expanded.scroll = expanded.scroll.min(body.len().saturating_sub(visible));
        lines.extend(body.into_iter().skip(expanded.scroll).take(visible));
        frame.render_widget(Clear, area);
        frame.render_widget(Paragraph::new(lines), area);
        draw_scrollbar(
            frame,
            Rect::new(area.x, area.y + 1, area.width, area.height - 1),
            expanded.lines,
            visible,
            expanded.scroll,
        );
    }

    fn draw_picker(&mut self, frame: &mut Frame, list: Rect) {
        let Some(picker) = &mut self.picker else {
            return;
        };
        let height = (picker.options.len() as u16 + 2).min(list.height);
        if height < 3 {
            return;
        }
        let rect = Rect::new(list.x, list.y, list.width, height);
        picker.rect = rect;
        let visible = usize::from(height - 2);
        if picker.selected < picker.scroll {
            picker.scroll = picker.selected;
        } else if picker.selected >= picker.scroll + visible {
            picker.scroll = picker.selected + 1 - visible;
        }
        let width = usize::from(rect.width.saturating_sub(2));
        let lines: Vec<Line> = picker
            .options
            .iter()
            .enumerate()
            .skip(picker.scroll)
            .take(visible)
            .map(|(i, option)| {
                let text = truncate(&format!(" {}", option.label()), width);
                let pad = width.saturating_sub(text.width());
                let style = if i == picker.selected {
                    selection_style(true)
                } else {
                    Style::default()
                };
                Line::styled(format!("{text}{}", " ".repeat(pad)), style)
            })
            .collect();
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(palette().accent))
            .title(" scope ");
        frame.render_widget(Clear, rect);
        frame.render_widget(Paragraph::new(lines).block(block), rect);
    }
}

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

/// At most this many lanes: three fifths of the row (half under 32
/// columns, where the words need the room), two cells each.
fn lane_cap(width: usize) -> usize {
    let cells = if width < 32 { width / 2 } else { width * 3 / 5 };
    cells.div_ceil(2).clamp(2, 24)
}

fn lane_color(index: u8) -> Color {
    let colors = palette();
    match index % gitgraph::LANE_PALETTE_SIZE {
        0 => colors.accent,
        1 => colors.added,
        2 => colors.modified,
        3 => colors.renamed,
        4 => colors.deleted,
        5 => colors.untracked,
        6 => colors.header_accent,
        _ => colors.conflict,
    }
}

fn is_node(ch: char) -> bool {
    matches!(ch, NODE | HEAD_NODE)
}

/// Glyphs with an arm reaching to the right / the left.
fn reaches_right(ch: char) -> bool {
    matches!(ch, '─' | '╭' | '├' | '╰' | '┴' | '┬' | '┼') || is_node(ch)
}

fn reaches_left(ch: char) -> bool {
    matches!(ch, '─' | '╮' | '┤' | '╯' | '┴' | '┬' | '┼') || is_node(ch)
}

/// `cells` cut to `lanes` with a mark at the cut.
fn clip(cells: &[GraphCell], lanes: usize) -> Vec<GraphCell> {
    if cells.len() <= lanes {
        return cells.to_vec();
    }
    let mut out = cells[..lanes].to_vec();
    if let Some(last) = out.last_mut() {
        last.ch = LANE_OVERFLOW;
    }
    out
}

/// One lane per two cells: the gap between two lanes is a line when both
/// sides reach into it, so merges and forks draw as connected edges.
fn widen(cells: &[GraphCell], lanes: usize) -> Vec<GraphCell> {
    let blank = GraphCell { ch: ' ', color: 0 };
    let mut out = Vec::with_capacity(lanes * 2);
    for (i, cell) in cells.iter().enumerate() {
        out.push(*cell);
        if let Some(next) = cells.get(i + 1) {
            out.push(if reaches_right(cell.ch) && reaches_left(next.ch) {
                GraphCell {
                    ch: '─',
                    color: if is_node(cell.ch) {
                        next.color
                    } else {
                        cell.color
                    },
                }
            } else {
                blank
            });
        }
    }
    out.resize((lanes * 2).saturating_sub(1).max(out.len()), blank);
    out
}

fn graph_spans(cells: &[GraphCell]) -> Vec<Span<'static>> {
    cells
        .iter()
        .map(|cell| {
            let style = Style::default().fg(lane_color(cell.color));
            let style = if is_node(cell.ch) {
                style.add_modifier(Modifier::BOLD)
            } else if cell.ch == BOUNDARY || cell.ch == LANE_OVERFLOW {
                style.add_modifier(Modifier::DIM)
            } else {
                style
            };
            Span::styled(cell.ch.to_string(), style)
        })
        .collect()
}

fn is_head(row: &GraphRow) -> bool {
    row.commit
        .refs
        .iter()
        .any(|r| classify_ref(r).0 == RefKind::Head)
}

fn ref_style(kind: RefKind) -> Style {
    let colors = palette();
    let color = match kind {
        RefKind::Head => colors.header_accent,
        RefKind::Local => colors.added,
        RefKind::Remote => colors.renamed,
        RefKind::Tag => colors.modified,
    };
    let style = Style::default().fg(color);
    if kind == RefKind::Head {
        style.add_modifier(Modifier::BOLD)
    } else {
        style
    }
}

/// Refs in the order they deserve the room: HEAD's branch, local branches,
/// remote branches, tags.
fn ordered_refs(refs: &[String]) -> Vec<(RefKind, &str)> {
    let mut refs: Vec<(RefKind, &str)> = refs.iter().map(|r| classify_ref(r)).collect();
    refs.sort_by_key(|(kind, _)| match kind {
        RefKind::Head => 0,
        RefKind::Local => 1,
        RefKind::Remote => 2,
        RefKind::Tag => 3,
    });
    refs
}

/// How one commit is drawn.
struct RowLook {
    lanes: usize,
    /// Columns for the row (the scrollbar column excluded).
    width: usize,
    boundary: bool,
    /// The focused commit: its node is filled, its words stand out.
    selected: bool,
    hovered: bool,
    matched: bool,
    now: i64,
}

/// Columns left for refs and the subject beside `lanes` lanes.
fn text_room(width: usize, lanes: usize) -> usize {
    width.saturating_sub(1 + lanes * 2 - 1 + 1)
}

/// The subject wrapped to `room` columns: at most [`MAX_SUBJECT_LINES`]
/// rows, the last cut with `…` when it still does not fit.
fn subject_lines(subject: &str, room: usize) -> Vec<String> {
    let mut lines = wrap(subject, room.max(1));
    if lines.len() > MAX_SUBJECT_LINES {
        let rest = lines[MAX_SUBJECT_LINES - 1..].join(" ");
        lines.truncate(MAX_SUBJECT_LINES - 1);
        lines.push(truncate(&format!("{rest}…"), room));
    }
    lines
}

/// Terminal rows one commit takes.
fn commit_height(row: &GraphRow, room: usize) -> usize {
    1 + subject_lines(&row.commit.subject, room).len()
}

/// The node row, then the subject wrapped beside the lanes running on;
/// every line exactly `look.width` columns.
fn commit_lines(row: &GraphRow, look: &RowLook) -> Vec<Line<'static>> {
    let colors = palette();
    let head = is_head(row);
    let mut node_cells = row.clipped_cells(look.lanes);
    if head {
        for cell in &mut node_cells {
            if is_node(cell.ch) {
                cell.ch = HEAD_NODE;
            }
        }
    }
    let mut below = clip(&row.below, look.lanes);
    if look.boundary
        && let Some(lane) = row.cells.iter().position(|c| is_node(c.ch))
        && lane < look.lanes
    {
        if below.len() <= lane {
            below.resize(lane + 1, GraphCell { ch: ' ', color: 0 });
        }
        if below[lane].ch == ' ' {
            below[lane] = GraphCell {
                ch: BOUNDARY,
                color: row.cells[lane].color,
            };
        }
    }
    let graph_width = look.lanes * 2 - 1;
    // ▌ marks the selection by shape too, not only by its background.
    let gutter = || Span::raw(" ");
    let text_room = text_room(look.width, look.lanes);
    debug_assert_eq!(look.width.saturating_sub(graph_width + 2), text_room);

    // Row 1: node, refs, and the hash (40+) with age and author (60+).
    let mut first = vec![gutter()];
    let node_color = node_cells
        .iter()
        .find(|c| is_node(c.ch))
        .map_or(colors.accent, |c| lane_color(c.color));
    first.extend(
        graph_spans(&widen(&node_cells, look.lanes))
            .into_iter()
            .map(|span| {
                // The focused node is filled with its lane's color: shape and
                // brightness change, not only a hue.
                if look.selected && span.content.chars().any(is_node) {
                    Span::styled(
                        span.content,
                        Style::default()
                            .fg(node_color)
                            .add_modifier(Modifier::REVERSED | Modifier::BOLD),
                    )
                } else if look.hovered && span.content.chars().any(is_node) {
                    Span::styled(
                        span.content,
                        Style::default()
                            .fg(node_color)
                            .add_modifier(Modifier::UNDERLINED | Modifier::BOLD),
                    )
                } else {
                    span
                }
            }),
    );
    first.push(Span::raw(" "));
    let right = if look.width >= 60 {
        let age = gitgraph::relative_age(row.commit.timestamp, look.now);
        let author = truncate(&row.commit.author, 14);
        format!("{author} · {age}  {}", row.short_hash())
    } else if look.width >= 40 {
        row.short_hash().to_string()
    } else {
        String::new()
    };
    let right = if right.width() + 8 <= text_room {
        right
    } else {
        String::new()
    };
    let ref_room = text_room.saturating_sub(right.width() + usize::from(!right.is_empty()));
    let (ref_spans, ref_width) = ref_pills(&row.commit.refs, ref_room, look.width < 40);
    first.extend(ref_spans);
    first.push(Span::raw(
        " ".repeat(text_room.saturating_sub(ref_width + right.width())),
    ));
    first.push(Span::raw(right).dim());

    // Then the lanes running on, and the subject wrapped beside them.
    let subject_style = if look.selected {
        Style::default().fg(node_color).add_modifier(Modifier::BOLD)
    } else if look.matched {
        Style::default()
            .fg(colors.accent)
            .add_modifier(Modifier::UNDERLINED)
    } else if look.hovered {
        Style::default().add_modifier(Modifier::UNDERLINED)
    } else {
        Style::default()
    };
    let mut lines = vec![Line::from(first)];
    for text in subject_lines(&row.commit.subject, text_room) {
        let mut spans = vec![gutter()];
        spans.extend(graph_spans(&widen(&below, look.lanes)));
        spans.push(Span::raw(" "));
        let used = text.width();
        spans.push(Span::styled(text, subject_style));
        spans.push(Span::raw(" ".repeat(text_room.saturating_sub(used))));
        lines.push(Line::from(spans));
    }
    lines
}

/// Ref names that fit in `room`, most important first; the rest are
/// counted as `+N`. `one` shows only the first, as narrow docks need.
fn ref_pills(refs: &[String], room: usize, one: bool) -> (Vec<Span<'static>>, usize) {
    let refs = ordered_refs(refs);
    let mut spans = Vec::new();
    let mut used = 0;
    for (shown, (kind, name)) in refs.iter().enumerate() {
        let rest = refs.len() - shown - 1;
        let more = if rest > 0 {
            format!("+{rest}")
        } else {
            String::new()
        };
        let gap = usize::from(shown > 0);
        let fits_all = gap + name.width() + more.width() <= room.saturating_sub(used);
        let last_allowed = one || !fits_all;
        if last_allowed {
            // The last one shown: truncated if it must be, then the count.
            let name_room = room.saturating_sub(used + gap + more.width());
            if name_room >= 3 || (shown == 0 && name_room >= 2) {
                let name = truncate(name, name_room);
                used += gap + name.width();
                if gap > 0 {
                    spans.push(Span::raw(" "));
                }
                spans.push(Span::styled(name, ref_style(*kind)));
                if !more.is_empty() {
                    used += more.width();
                    spans.push(Span::raw(more).dim());
                }
            } else if !more.is_empty() || shown > 0 {
                let more = format!("+{}", refs.len() - shown);
                if more.width() + gap <= room.saturating_sub(used) {
                    used += gap + more.width();
                    if gap > 0 {
                        spans.push(Span::raw(" "));
                    }
                    spans.push(Span::raw(more).dim());
                }
            }
            break;
        }
        if gap > 0 {
            spans.push(Span::raw(" "));
        }
        used += gap + name.width();
        spans.push(Span::styled(name.to_string(), ref_style(*kind)));
    }
    (spans, used)
}

/// `a1b2c3d · Sam Rivera · 3h` for the bottom strip.
fn meta_line(row: &GraphRow, now: i64, width: usize) -> Line<'static> {
    let colors = palette();
    let hash = row.short_hash().to_string();
    let age = gitgraph::relative_age(row.commit.timestamp, now);
    let author_room = width.saturating_sub(hash.width() + age.width() + 7);
    let author = truncate(&row.commit.author, author_room);
    Line::from(vec![
        Span::raw(" "),
        Span::styled(hash, Style::default().fg(colors.modified).bold()),
        Span::raw(" · ").dim(),
        Span::raw(author),
        Span::raw(" · ").dim(),
        Span::raw(age).dim(),
    ])
}

fn detail_lines(
    row: Option<&GraphRow>,
    detail: &Result<CommitDetail, String>,
    width: usize,
) -> Vec<Line<'static>> {
    let detail = match detail {
        Ok(detail) => detail,
        Err(e) => return wrap(e, width).into_iter().map(Line::raw).collect(),
    };
    let colors = palette();
    let mut lines = vec![Line::from(vec![Span::styled(
        truncate(&detail.hash, width),
        Style::default().fg(colors.modified).bold(),
    )])];
    if let Some(row) = row {
        let mut spans: Vec<Span> = Vec::new();
        let mut used = 0;
        for (kind, name) in ordered_refs(&row.commit.refs) {
            if used > 0 && used + 1 + name.width() > width {
                lines.push(Line::from(std::mem::take(&mut spans)));
                used = 0;
            }
            if used > 0 {
                spans.push(Span::raw(" "));
                used += 1;
            }
            let text = truncate(name, width);
            used += text.width();
            spans.push(Span::styled(text, ref_style(kind)));
        }
        if !spans.is_empty() {
            lines.push(Line::from(spans));
        }
    }
    let age = row
        .map(|r| format!(" · {}", gitgraph::relative_age(r.commit.timestamp, now())))
        .unwrap_or_default();
    lines.push(Line::raw(truncate(&gitgraph::sanitize(&detail.author), width)).bold());
    if !detail.email.is_empty() {
        lines.push(Line::raw(truncate(&gitgraph::sanitize(&detail.email), width)).dim());
    }
    lines.push(Line::raw(truncate(&format!("{}{age}", detail.date), width)).dim());
    lines.push(Line::raw(""));
    for (i, paragraph) in detail.message.lines().enumerate() {
        for line in wrap(&gitgraph::sanitize(paragraph), width) {
            lines.push(if i == 0 {
                Line::raw(line).bold()
            } else {
                Line::raw(line)
            });
        }
    }
    if !detail.stat.is_empty() {
        lines.push(Line::raw(""));
        for stat in &detail.stat {
            lines.push(stat_line(&gitgraph::sanitize(stat), width));
        }
    }
    lines
}

/// ` path | 12 +++--`, path kept from its end, the bars colored.
fn stat_line(stat: &str, width: usize) -> Line<'static> {
    let colors = palette();
    let Some((path, change)) = stat.rsplit_once('|') else {
        return Line::raw(truncate(stat, width)).dim();
    };
    let change = change.trim();
    let (count, bars) = change.split_once(' ').unwrap_or((change, ""));
    let tail = 1 + count.width() + usize::from(!bars.is_empty()) + bars.width().min(10);
    let path = tail_to(path.trim(), width.saturating_sub(tail + 1));
    let mut spans = vec![
        Span::raw(path),
        Span::raw(" "),
        Span::raw(count.to_string()).dim(),
    ];
    if !bars.is_empty() {
        spans.push(Span::raw(" "));
        for ch in bars.chars().take(10) {
            let color = if ch == '+' {
                colors.added
            } else {
                colors.deleted
            };
            spans.push(Span::styled(ch.to_string(), Style::default().fg(color)));
        }
    }
    Line::from(spans)
}

/// `s` cut to `max` columns with a trailing `…`.
fn truncate(s: &str, max: usize) -> String {
    if s.width() <= max {
        return s.to_string();
    }
    if max == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut used = 0;
    for ch in s.chars() {
        let w = ch.width().unwrap_or(0);
        if used + w + 1 > max {
            break;
        }
        out.push(ch);
        used += w;
    }
    out.push('…');
    out
}

/// The end of `s` in at most `max` columns, with a leading `…`.
fn tail_to(s: &str, max: usize) -> String {
    if s.width() <= max {
        return s.to_string();
    }
    if max == 0 {
        return String::new();
    }
    let mut kept = Vec::new();
    let mut used = 0;
    for ch in s.chars().rev() {
        let w = ch.width().unwrap_or(0);
        if used + w + 1 > max {
            break;
        }
        kept.push(ch);
        used += w;
    }
    std::iter::once('…').chain(kept.into_iter().rev()).collect()
}

/// Word-wrap by display width; words longer than a line are broken.
fn wrap(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut lines = Vec::new();
    let mut line = String::new();
    let mut used = 0;
    for word in text.split(' ') {
        let w = word.width();
        if used > 0 && used + 1 + w > width {
            lines.push(std::mem::take(&mut line));
            used = 0;
        }
        if used > 0 {
            line.push(' ');
            used += 1;
        }
        for ch in word.chars() {
            let cw = ch.width().unwrap_or(0);
            if used + cw > width {
                lines.push(std::mem::take(&mut line));
                used = 0;
            }
            line.push(ch);
            used += cw;
        }
    }
    lines.push(line);
    lines
}

fn inner(rect: Rect) -> Rect {
    Rect::new(
        rect.x + 1,
        rect.y + 1,
        rect.width.saturating_sub(2),
        rect.height.saturating_sub(2),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use herdr_sidebar::gitgraph::{CommitNode, layout_graph};

    fn node(hash: &str, parents: &[&str]) -> CommitNode {
        CommitNode {
            hash: format!("{hash}0000000"),
            parents: parents.iter().map(|p| format!("{p}0000000")).collect(),
            refs: Vec::new(),
            subject: format!("subject {hash}"),
            author: "A".into(),
            timestamp: 0,
        }
    }

    fn text(line: &Line) -> String {
        line.spans.iter().map(|s| s.content.as_ref()).collect()
    }

    fn look(lanes: usize, width: usize) -> RowLook {
        RowLook {
            lanes,
            width,
            boundary: false,
            selected: false,
            hovered: false,
            matched: false,
            now: 0,
        }
    }

    fn graph_of(commits: Vec<CommitNode>, lanes: usize) -> Vec<String> {
        layout_graph(commits)
            .iter()
            .flat_map(|row| {
                commit_lines(row, &look(lanes, 30))
                    .iter()
                    .map(text)
                    .collect::<Vec<_>>()
            })
            .map(|line| line.chars().skip(1).take(lanes * 2 - 1).collect::<String>())
            .map(|line| line.trim_end().to_string())
            .collect()
    }

    #[test]
    fn a_merge_draws_connected_two_cell_lanes() {
        let rows = graph_of(
            vec![
                node("m", &["a", "b"]),
                node("b", &["r"]),
                node("a", &["r"]),
                node("r", &[]),
            ],
            2,
        );
        assert_eq!(
            rows,
            vec!["●─╮", "│ │", "│ ●", "│ │", "● │", "│ │", "●─╯", ""]
        );
    }

    #[test]
    fn head_is_a_different_shape() {
        let mut commit = node("h", &[]);
        commit.refs = vec!["HEAD -> main".into()];
        let rows = layout_graph(vec![commit]);
        let first = commit_lines(&rows[0], &look(1, 30)).remove(0);
        assert!(text(&first).contains(HEAD_NODE), "{:?}", text(&first));
    }

    #[test]
    fn a_missing_parent_marks_the_boundary() {
        let rows = layout_graph(vec![node("b", &["outside"])]);
        let mut l = look(1, 30);
        l.boundary = true;
        let second = commit_lines(&rows[0], &l).remove(1);
        assert!(text(&second).contains(BOUNDARY));
    }

    #[test]
    fn both_rows_fill_exactly_the_width_at_every_dock_width() {
        let mut commit = node("x", &[]);
        commit.refs = vec![
            "HEAD -> feature/very-long-branch-name".into(),
            "origin/main".into(),
            "tag: v1.0".into(),
        ];
        commit.subject = "修正 sidebar 的寬度計算問題 🚀 and more words".into();
        commit.author = "林小明".into();
        let rows = layout_graph(vec![commit]);
        for width in [19, 23, 31, 39, 59, 79] {
            for lanes in [1, 3] {
                for line in commit_lines(&rows[0], &look(lanes, width)) {
                    assert_eq!(text(&line).width(), width, "{width}: {:?}", text(&line));
                }
            }
        }
    }

    #[test]
    fn a_narrow_dock_wraps_the_subject_instead_of_hiding_it() {
        let mut commit = node("w", &[]);
        commit.subject = "Fix slow timeout handling on flaky networks".into();
        let rows = layout_graph(vec![commit]);
        let lines = commit_lines(&rows[0], &look(1, 20));
        let words: String = lines[1..]
            .iter()
            .map(|l| {
                text(l)
                    .chars()
                    .skip(3)
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(words, "Fix slow timeout handling on flaky networks");
        assert!(lines.iter().all(|l| text(l).width() == 20));
        // Very long subjects stop at three rows and say so.
        let mut long = node("l", &[]);
        long.subject = "word ".repeat(40);
        let rows = layout_graph(vec![long]);
        let lines = commit_lines(&rows[0], &look(1, 20));
        assert_eq!(lines.len(), 1 + MAX_SUBJECT_LINES);
        assert!(text(&lines[MAX_SUBJECT_LINES]).contains('…'));
    }

    #[test]
    fn narrow_rows_show_one_ref_and_count_the_rest() {
        let refs: Vec<String> = vec![
            "origin/main".into(),
            "tag: v1".into(),
            "HEAD -> main".into(),
        ];
        let (spans, _) = ref_pills(&refs, 20, true);
        let shown: String = spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(shown, "main+2");
        let (spans, _) = ref_pills(&refs, 40, false);
        let shown: String = spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(shown, "main origin/main v1");
    }

    #[test]
    fn wide_rows_add_hash_then_author_and_age() {
        let rows = layout_graph(vec![node("abcdef1", &[])]);
        let narrow = commit_lines(&rows[0], &look(1, 32)).remove(0);
        assert!(!text(&narrow).contains("abcdef1"));
        let mid = commit_lines(&rows[0], &look(1, 44)).remove(0);
        assert!(text(&mid).trim_end().ends_with("abcdef1"));
        let wide = commit_lines(&rows[0], &look(1, 70)).remove(0);
        assert!(text(&wide).contains("A · now"), "{:?}", text(&wide));
    }

    #[test]
    fn lanes_keep_most_of_a_narrow_dock() {
        assert_eq!(lane_cap(20), 5);
        assert_eq!(lane_cap(31), 8);
        assert_eq!(lane_cap(40), 12);
        assert_eq!(lane_cap(200), 24);
    }

    fn loaded_view(commits: usize) -> GraphView {
        let mut view = GraphView::empty(PathBuf::from("/nonexistent"));
        view.loaded_once = true;
        view.root = Some(PathBuf::from("/nonexistent"));
        let mut nodes: Vec<CommitNode> = (0..commits)
            .map(|i| node(&format!("c{i:03}"), &[&format!("c{:03}", i + 1)]))
            .collect();
        if let Some(last) = nodes.last_mut() {
            last.parents.clear();
        }
        nodes[3].subject = "needle one".into();
        nodes[9].subject = "needle two".into();
        view.set_rows(layout_graph(nodes));
        view
    }

    fn render(view: &mut GraphView) {
        let backend = ratatui::backend::TestBackend::new(32, 24);
        let mut terminal = ratatui::Terminal::new(backend).expect("terminal");
        terminal
            .draw(|frame| view.draw(frame, frame.area()))
            .expect("draw");
    }

    fn wheel(kind: MouseEventKind, row: u16) -> MouseEvent {
        MouseEvent {
            kind,
            column: 5,
            row,
            modifiers: KeyModifiers::NONE,
        }
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn the_wheel_scrolls_without_snapping_back_to_the_selection() {
        let mut view = loaded_view(50);
        render(&mut view);
        for _ in 0..3 {
            view.on_mouse(wheel(MouseEventKind::ScrollDown, 5));
            render(&mut view);
        }
        assert_eq!(view.scroll, 3 * WHEEL_COMMITS);
        assert_eq!(view.selected, 0);
        // A key brings the selection back into view.
        view.on_key(key(KeyCode::Char('j')));
        render(&mut view);
        assert!(view.scroll <= 1);
    }

    #[test]
    fn a_click_selects_the_commit_under_either_of_its_rows() {
        let mut view = loaded_view(20);
        render(&mut view);
        let list = view.list;
        view.on_mouse(wheel(MouseEventKind::Down(MouseButton::Left), list.y + 5));
        assert_eq!(view.selected, 2);
        view.on_mouse(wheel(MouseEventKind::Down(MouseButton::Left), list.y + 4));
        assert_eq!(view.selected, 2);
    }

    #[test]
    fn search_keeps_every_row_and_jumps_between_matches() {
        let mut view = loaded_view(20);
        render(&mut view);
        view.on_key(key(KeyCode::Char('/')));
        for c in "needle".chars() {
            view.on_key(key(KeyCode::Char(c)));
        }
        view.on_key(key(KeyCode::Enter));
        assert_eq!(view.rows.len(), 20);
        assert_eq!(view.selected, 3);
        view.on_key(key(KeyCode::Char('n')));
        assert_eq!(view.selected, 9);
        view.on_key(key(KeyCode::Char('n')));
        assert_eq!(view.selected, 3);
        view.on_key(key(KeyCode::Char('N')));
        assert_eq!(view.selected, 9);
    }

    #[test]
    fn gg_and_g_jump_to_the_ends() {
        let mut view = loaded_view(20);
        view.on_key(key(KeyCode::Char('G')));
        assert_eq!(view.selected, 19);
        view.on_key(key(KeyCode::Char('g')));
        assert_eq!(view.selected, 19);
        view.on_key(key(KeyCode::Char('g')));
        assert_eq!(view.selected, 0);
    }

    #[test]
    fn wrapping_respects_display_width() {
        for line in wrap("一二三四五六七八九十 alpha beta", 7) {
            assert!(line.width() <= 7, "{line:?}");
        }
    }
}

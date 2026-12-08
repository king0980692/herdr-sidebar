//! The Source Control activity: a read-only commit graph laid out for a
//! narrow sidebar. Nearly every cell goes to the graph — lanes, one ref pill
//! and the subject per row. Hash, author, date, the full message and the
//! changed files float over it on demand, anchored to the selected row;
//! the patch itself opens in the preview pane, which has the width for it.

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
use herdr_sidebar::ui::{
    draw_scrollbar, hits, hover_style, keep_visible_scroll, palette, selection_style,
};

/// How often HEAD and the refs are checked for movement.
const POLL_EVERY: Duration = Duration::from_secs(2);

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
    root: Result<PathBuf, String>,
    signature: Option<String>,
    /// `None`: nothing moved since the last load.
    rows: Option<Result<Vec<GraphRow>, String>>,
}

struct Details {
    hash: String,
    detail: Result<CommitDetail, String>,
    scroll: usize,
    /// Drawn rect, for clicks and the wheel.
    rect: Rect,
    /// Lines from the last draw, for clamping the scroll.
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
}

pub struct GraphView {
    dir: PathBuf,
    root: Option<PathBuf>,
    filter: BranchFilter,
    rows: Vec<GraphRow>,
    error: Option<String>,
    signature: Option<String>,
    job: Option<Receiver<Loaded>>,
    last_poll: Option<Instant>,
    loaded_once: bool,
    /// Indices into `rows` that pass the search.
    visible: Vec<usize>,
    /// Index into `visible`.
    selected: usize,
    selected_hash: Option<String>,
    scroll: usize,
    details: Option<Details>,
    picker: Option<Picker>,
    search: Search,
    // Geometry from the last draw.
    list: Rect,
    title: Rect,
    filter_zone: (u16, u16),
    hovered: Option<usize>,
}

impl GraphView {
    pub fn new(dir: PathBuf) -> Self {
        let mut view = Self {
            dir,
            root: None,
            filter: BranchFilter::All,
            rows: Vec::new(),
            error: None,
            signature: None,
            job: None,
            last_poll: None,
            loaded_once: false,
            visible: Vec::new(),
            selected: 0,
            selected_hash: None,
            scroll: 0,
            details: None,
            picker: None,
            search: Search::default(),
            list: Rect::default(),
            title: Rect::default(),
            filter_zone: (0, 0),
            hovered: None,
        };
        view.request(true);
        view
    }

    /// The sidebar's folder moved: follow it to its repository.
    pub fn set_dir(&mut self, dir: &Path) {
        if self.dir == dir {
            return;
        }
        self.dir = dir.to_path_buf();
        self.request(true);
    }

    /// Whether keys like `1`–`4` go to a text box instead of switching views.
    pub fn captures_text(&self) -> bool {
        self.search.editing
    }

    /// Take a finished load; check for moved refs every [`POLL_EVERY`].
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
        if self.last_poll.is_none_or(|at| at.elapsed() >= POLL_EVERY) {
            self.request(false);
        }
    }

    /// Start a background check (and reload when something moved, or `force`).
    fn request(&mut self, force: bool) {
        if self.job.is_some() {
            return;
        }
        self.last_poll = Some(Instant::now());
        let dir = self.dir.clone();
        let filter = self.filter.clone();
        let previous = (!force).then(|| self.signature.clone()).flatten();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let root = gitgraph::repo_root(&dir);
            let (signature, rows) = match &root {
                Ok(root) => match gitgraph::signature(root) {
                    Ok(sig) if previous.as_ref() == Some(&sig) => (Some(sig), None),
                    Ok(sig) => (
                        Some(sig),
                        Some(gitgraph::load(root, &filter, gitgraph::COMMIT_LIMIT)),
                    ),
                    Err(e) => (None, Some(Err(e))),
                },
                Err(_) => (None, None),
            };
            let _ = tx.send(Loaded {
                dir,
                filter,
                root,
                signature,
                rows,
            });
        });
        self.job = Some(rx);
    }

    fn apply(&mut self, loaded: Loaded) {
        // Stale: the folder or filter changed while it ran.
        if loaded.dir != self.dir || loaded.filter != self.filter {
            self.request(true);
            return;
        }
        self.loaded_once = true;
        match loaded.root {
            Err(_) => {
                self.root = None;
                self.rows.clear();
                self.signature = None;
                self.error = Some("not a git repository".into());
                self.details = None;
            }
            Ok(root) => {
                if self.root.as_ref() != Some(&root) {
                    self.details = None;
                    self.selected_hash = None;
                    self.scroll = 0;
                }
                self.root = Some(root);
                self.signature = loaded.signature;
                match loaded.rows {
                    None => return,
                    Some(Ok(rows)) => {
                        self.rows = rows;
                        self.error = None;
                    }
                    Some(Err(e)) => {
                        self.rows.clear();
                        self.error = Some(e);
                    }
                }
            }
        }
        self.refilter();
        self.refresh_details();
    }

    /// Recompute the visible rows, keeping the selected commit.
    fn refilter(&mut self) {
        let query = self.search.query.trim();
        self.visible = (0..self.rows.len())
            .filter(|&i| query.is_empty() || gitgraph::matches_query(&self.rows[i], query))
            .collect();
        self.selected = self
            .selected_hash
            .as_deref()
            .and_then(|hash| {
                self.visible
                    .iter()
                    .position(|&i| self.rows[i].commit.hash == hash)
            })
            .unwrap_or(0)
            .min(self.visible.len().saturating_sub(1));
        self.remember_selection();
    }

    fn remember_selection(&mut self) {
        self.selected_hash = self.selected_row().map(|row| row.commit.hash.clone());
    }

    fn selected_row(&self) -> Option<&GraphRow> {
        self.visible.get(self.selected).map(|&i| &self.rows[i])
    }

    fn select(&mut self, index: usize) {
        if self.visible.is_empty() {
            return;
        }
        self.selected = index.min(self.visible.len() - 1);
        self.remember_selection();
        self.refresh_details();
    }

    fn step(&mut self, delta: isize) {
        let index = self.selected.saturating_add_signed(delta);
        self.select(index);
    }

    fn page(&self) -> usize {
        usize::from(self.list.height).max(1)
    }

    /// While the details float, they follow the selection.
    fn refresh_details(&mut self) {
        let Some(details) = &self.details else { return };
        let Some(hash) = self.selected_hash.clone() else {
            self.details = None;
            return;
        };
        if details.hash != hash {
            self.open_details();
        }
    }

    fn open_details(&mut self) {
        let (Some(root), Some(row)) = (self.root.clone(), self.selected_row()) else {
            return;
        };
        let hash = row.commit.hash.clone();
        let detail = gitgraph::detail(&root, &hash);
        self.details = Some(Details {
            hash,
            detail,
            scroll: 0,
            rect: Rect::default(),
            lines: 0,
        });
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
        self.details = None;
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
            self.request(true);
        }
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
        } else if self.details.is_some() {
            " d diff · y copy · esc close"
        } else {
            " ⏎ info · / find · b branch · esc back"
        }
    }

    pub fn on_key(&mut self, key: KeyEvent) -> GraphAction {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if self.search.editing {
            match key.code {
                KeyCode::Esc => {
                    self.search = Search::default();
                    self.refilter();
                }
                KeyCode::Enter => self.search.editing = false,
                KeyCode::Backspace => {
                    self.search.query.pop();
                    self.refilter();
                }
                KeyCode::Down => self.step(1),
                KeyCode::Up => self.step(-1),
                KeyCode::Char('u') if ctrl => {
                    self.search.query.clear();
                    self.refilter();
                }
                KeyCode::Char(c) if !ctrl => {
                    self.search.query.push(c);
                    self.refilter();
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
        if let Some(details) = &mut self.details {
            match key.code {
                KeyCode::Char('d') if ctrl => {
                    details.scroll = details.scroll.saturating_add(5);
                    return GraphAction::None;
                }
                KeyCode::Char('u') if ctrl => {
                    details.scroll = details.scroll.saturating_sub(5);
                    return GraphAction::None;
                }
                KeyCode::Char('J') => {
                    details.scroll = details.scroll.saturating_add(1);
                    return GraphAction::None;
                }
                KeyCode::Char('K') => {
                    details.scroll = details.scroll.saturating_sub(1);
                    return GraphAction::None;
                }
                KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q') => {
                    self.details = None;
                    return GraphAction::None;
                }
                _ => {}
            }
        }
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => {
                if self.search.query.is_empty() {
                    return GraphAction::Close;
                }
                self.search = Search::default();
                self.refilter();
            }
            KeyCode::Down | KeyCode::Char('j') => self.step(1),
            KeyCode::Up | KeyCode::Char('k') => self.step(-1),
            KeyCode::PageDown => self.step(self.page() as isize),
            KeyCode::PageUp => self.step(-(self.page() as isize)),
            KeyCode::Char('d') if ctrl => self.step(self.page() as isize / 2),
            KeyCode::Char('u') if ctrl => self.step(-(self.page() as isize / 2)),
            KeyCode::Home | KeyCode::Char('g') => self.select(0),
            KeyCode::End | KeyCode::Char('G') => self.select(usize::MAX),
            KeyCode::Enter | KeyCode::Char(' ') => self.open_details(),
            KeyCode::Char('d') => return self.show_selected(),
            KeyCode::Char('y') => return self.copy_selected(),
            KeyCode::Char('b') => self.open_picker(),
            KeyCode::Char('/') => {
                self.details = None;
                self.search.editing = true;
            }
            KeyCode::Char('r') => self.request(true),
            _ => {}
        }
        GraphAction::None
    }

    pub fn on_mouse(&mut self, mouse: MouseEvent) -> GraphAction {
        let (x, y) = (mouse.column, mouse.row);
        if let Some(picker) = &mut self.picker {
            let inner = inner(picker.rect);
            match mouse.kind {
                MouseEventKind::ScrollDown => {
                    picker.selected = (picker.selected + 1).min(picker.options.len() - 1);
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
        if let Some(details) = &mut self.details
            && hits(details.rect, x, y)
        {
            match mouse.kind {
                MouseEventKind::ScrollDown => details.scroll = details.scroll.saturating_add(2),
                MouseEventKind::ScrollUp => details.scroll = details.scroll.saturating_sub(2),
                _ => {}
            }
            return GraphAction::None;
        }
        self.hovered = None;
        match mouse.kind {
            MouseEventKind::ScrollDown if hits(self.list, x, y) => {
                self.scroll = (self.scroll + 3).min(self.max_scroll());
            }
            MouseEventKind::ScrollUp if hits(self.list, x, y) => {
                self.scroll = self.scroll.saturating_sub(3);
            }
            MouseEventKind::Moved if hits(self.list, x, y) => {
                self.hovered = Some(usize::from(y - self.list.y) + self.scroll);
            }
            MouseEventKind::Down(MouseButton::Left) => {
                if hits(self.title, x, y) {
                    self.details = None;
                    if x >= self.filter_zone.0 && x < self.filter_zone.1 {
                        self.open_picker();
                    } else {
                        self.search.editing = true;
                    }
                } else if hits(self.list, x, y) {
                    let index = usize::from(y - self.list.y) + self.scroll;
                    if index < self.visible.len() {
                        // A second click on the open commit closes it again.
                        let reopen = !(index == self.selected && self.details.is_some());
                        self.select(index);
                        if reopen {
                            self.open_details();
                        } else {
                            self.details = None;
                        }
                    } else {
                        self.details = None;
                    }
                } else {
                    self.details = None;
                }
            }
            MouseEventKind::Down(MouseButton::Right) if hits(self.list, x, y) => {
                let index = usize::from(y - self.list.y) + self.scroll;
                if index < self.visible.len() {
                    self.select(index);
                    return self.show_selected();
                }
            }
            _ => {}
        }
        GraphAction::None
    }

    fn max_scroll(&self) -> usize {
        self.visible.len().saturating_sub(self.page())
    }

    pub fn draw(&mut self, frame: &mut Frame, area: Rect) {
        if area.height < 2 || area.width < 8 {
            return;
        }
        let title = Rect::new(area.x, area.y, area.width, 1);
        let list = Rect::new(area.x, area.y + 1, area.width, area.height - 1);
        self.title = title;
        self.list = list;
        self.draw_title(frame, title);

        if self.visible.is_empty() {
            let text = if !self.loaded_once {
                "loading…".to_string()
            } else if let Some(e) = &self.error {
                e.clone()
            } else if !self.search.query.is_empty() {
                "no matching commits".into()
            } else {
                "no commits yet".into()
            };
            frame.render_widget(Paragraph::new(format!(" {text}")).dim(), list);
            self.draw_picker(frame, list);
            return;
        }

        let page = usize::from(list.height);
        // Keyboard moves keep the selection in view; the wheel scrolls freely.
        if self.selected < self.scroll || self.selected >= self.scroll + page {
            self.scroll = keep_visible_scroll(self.selected, page, self.visible.len())
                .max(self.selected.saturating_sub(page.saturating_sub(1)))
                .min(self.selected);
        }
        self.scroll = self.scroll.min(self.max_scroll());
        let width = usize::from(list.width.saturating_sub(1));
        let rows: Vec<&GraphRow> = self.visible[self.scroll..]
            .iter()
            .take(page)
            .map(|&i| &self.rows[i])
            .collect();
        let lane_cap = lane_cap(width);
        let lanes = rows
            .iter()
            .map(|r| r.cells.len())
            .max()
            .unwrap_or(1)
            .min(lane_cap);
        let lines: Vec<Line> = rows
            .iter()
            .enumerate()
            .map(|(i, row)| {
                let index = self.scroll + i;
                let style = if index == self.selected {
                    selection_style(true)
                } else if self.hovered == Some(index) {
                    hover_style()
                } else {
                    Style::default()
                };
                row_line(row, lanes, width, style)
            })
            .collect();
        frame.render_widget(Paragraph::new(lines), list);
        draw_scrollbar(frame, list, self.visible.len(), page, self.scroll);

        let anchor = self
            .selected
            .checked_sub(self.scroll)
            .filter(|&r| r < page)
            .map(|r| list.y + r as u16);
        if let Some(anchor) = anchor {
            self.draw_details(frame, list, anchor);
        } else if let Some(details) = &mut self.details {
            details.rect = Rect::default();
        }
        self.draw_picker(frame, list);
    }

    fn draw_title(&mut self, frame: &mut Frame, area: Rect) {
        let colors = palette();
        let width = usize::from(area.width);
        if self.search.editing || !self.search.query.is_empty() {
            let count = format!("{} ", self.visible.len());
            let cursor = if self.search.editing { "▏" } else { "" };
            let room = width.saturating_sub(count.width() + 3 + cursor.width());
            let query = tail_to(&self.search.query, room);
            let mut spans = vec![
                Span::styled(" / ", Style::default().fg(colors.accent).bold()),
                Span::raw(query.clone()),
                Span::styled(cursor, Style::default().fg(colors.accent)),
            ];
            let used = 3 + query.width() + cursor.width();
            spans.push(Span::raw(
                " ".repeat(width.saturating_sub(used + count.width())),
            ));
            spans.push(Span::raw(count).dim());
            frame.render_widget(Paragraph::new(Line::from(spans)), area);
            self.filter_zone = (0, 0);
            return;
        }
        let right = if self.job.is_some() && !self.loaded_once {
            "… ".to_string()
        } else {
            format!("{} ", self.rows.len())
        };
        let label = truncate(
            &format!("⎇ {} ▾", self.filter.label()),
            width.saturating_sub(right.width() + 2),
        );
        let start = area.x + 1;
        self.filter_zone = (start, start + label.width() as u16);
        let pad = width.saturating_sub(1 + label.width() + right.width());
        let line = Line::from(vec![
            Span::raw(" "),
            Span::styled(label, Style::default().fg(colors.header_accent).bold()),
            Span::raw(" ".repeat(pad)),
            Span::raw(right).dim(),
        ]);
        frame.render_widget(Paragraph::new(line), area);
    }

    fn draw_details(&mut self, frame: &mut Frame, list: Rect, anchor: u16) {
        let Some(details) = &mut self.details else {
            return;
        };
        let row = self.visible.get(self.selected).map(|&i| &self.rows[i]);
        let inner_width = usize::from(list.width.saturating_sub(2));
        if inner_width < 6 {
            return;
        }
        let lines = detail_lines(row, &details.detail, inner_width);
        details.lines = lines.len();
        // Below the row when it fits, else above, else whichever side is bigger.
        let below = (list.bottom() - anchor).saturating_sub(1);
        let above = anchor - list.y;
        let wanted = (lines.len() as u16 + 2).min(list.height.max(4));
        let cap = (list.height * 2 / 3).max(6);
        let (y, height) = if wanted.min(cap) <= below || below >= above {
            let height = wanted.min(cap).min(below);
            (anchor + 1, height)
        } else {
            let height = wanted.min(cap).min(above);
            (anchor - height, height)
        };
        if height < 3 {
            details.rect = Rect::default();
            return;
        }
        let rect = Rect::new(list.x, y, list.width, height);
        details.rect = rect;
        let visible = usize::from(height - 2);
        details.scroll = details.scroll.min(lines.len().saturating_sub(visible));
        let short: String = details.hash.chars().take(7).collect();
        let colors = palette();
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(colors.accent))
            .title(Line::from(vec![
                Span::raw(" "),
                Span::styled(short, Style::default().fg(colors.modified).bold()),
                Span::raw(" "),
            ]))
            .title_bottom(Line::from(" d diff · y copy ".dim()).right_aligned());
        frame.render_widget(Clear, rect);
        let body: Vec<Line> = lines.into_iter().skip(details.scroll).collect();
        frame.render_widget(Paragraph::new(body).block(block), rect);
        draw_scrollbar(
            frame,
            Rect::new(rect.x, rect.y + 1, rect.width, height - 2),
            details.lines,
            visible,
            details.scroll,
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
        picker.scroll = keep_visible_scroll(picker.selected, visible, picker.options.len())
            .max(picker.scroll.min(picker.selected))
            .min(picker.selected);
        if picker.selected >= picker.scroll + visible {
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
            .title(" branch ");
        frame.render_widget(Clear, rect);
        frame.render_widget(Paragraph::new(lines).block(block), rect);
    }
}

/// At most this many lane columns: the subjects keep the rest.
fn lane_cap(width: usize) -> usize {
    (width * 2 / 5).clamp(3, 16)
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

/// The ref a row leads with: HEAD's branch, else a local branch, else any.
fn lead_ref(refs: &[String]) -> Option<(RefKind, &str)> {
    let classified: Vec<(RefKind, &str)> = refs.iter().map(|r| classify_ref(r)).collect();
    [RefKind::Head, RefKind::Local, RefKind::Remote, RefKind::Tag]
        .into_iter()
        .find_map(|kind| classified.iter().copied().find(|(k, _)| *k == kind))
}

fn row_line(row: &GraphRow, lanes: usize, width: usize, style: Style) -> Line<'static> {
    let mut spans = Vec::new();
    let cells = row.clipped_cells(lanes);
    let mut used = 0;
    for GraphCell { ch, color } in &cells {
        spans.push(Span::styled(
            ch.to_string(),
            Style::default().fg(lane_color(*color)),
        ));
        used += 1;
    }
    let pad = lanes.saturating_sub(cells.len()) + 1;
    spans.push(Span::raw(" ".repeat(pad)));
    used += pad;
    if let Some((kind, name)) = lead_ref(&row.commit.refs) {
        let room = width.saturating_sub(used);
        // The pill takes a third of what is left at most: the subject is
        // what tells commits apart in a narrow dock.
        let more = row.commit.refs.len() - 1;
        let suffix = if more > 0 {
            format!("+{more}")
        } else {
            String::new()
        };
        let name = truncate(name, (room / 3).clamp(4, 24).saturating_sub(suffix.width()));
        let pill = format!("{name}{suffix}");
        if pill.width() + 1 < room {
            used += pill.width() + 1;
            spans.push(Span::styled(name, ref_style(kind)));
            if !suffix.is_empty() {
                spans.push(Span::raw(suffix).dim());
            }
            spans.push(Span::raw(" "));
        }
    }
    let subject = truncate(&row.commit.subject, width.saturating_sub(used));
    used += subject.width();
    spans.push(Span::raw(subject));
    spans.push(Span::raw(" ".repeat(width.saturating_sub(used))));
    Line::from(spans).style(style)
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
    let mut lines = Vec::new();
    if let Some(row) = row {
        let mut spans: Vec<Span> = Vec::new();
        let mut used = 0;
        for raw in &row.commit.refs {
            let (kind, name) = classify_ref(raw);
            let text = if kind == RefKind::Tag {
                format!("◆{name}")
            } else {
                name.to_string()
            };
            if used > 0 && used + 1 + text.width() > width {
                lines.push(Line::from(std::mem::take(&mut spans)));
                used = 0;
            }
            if used > 0 {
                spans.push(Span::raw(" "));
                used += 1;
            }
            let text = truncate(&text, width);
            used += text.width();
            spans.push(Span::styled(text, ref_style(kind)));
        }
        if !spans.is_empty() {
            lines.push(Line::from(spans));
        }
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    let age = row
        .map(|r| format!(" · {}", gitgraph::relative_age(r.commit.timestamp, now)))
        .unwrap_or_default();
    lines.push(Line::raw(truncate(&detail.author, width)).bold());
    if !detail.email.is_empty() {
        lines.push(Line::raw(truncate(&detail.email, width)).dim());
    }
    lines.push(Line::raw(truncate(&format!("{}{age}", detail.date), width)).dim());
    lines.push(Line::raw(""));
    for (i, paragraph) in detail.message.lines().enumerate() {
        for line in wrap(paragraph, width) {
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
            lines.push(stat_line(stat, width));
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
    use herdr_sidebar::gitgraph::CommitNode;

    fn row(cells: &str, refs: &[&str], subject: &str) -> GraphRow {
        GraphRow {
            cells: cells.chars().map(|ch| GraphCell { ch, color: 0 }).collect(),
            commit: CommitNode {
                hash: "abcdef0123".into(),
                parents: Vec::new(),
                refs: refs.iter().map(|s| s.to_string()).collect(),
                subject: subject.into(),
                author: "A".into(),
                timestamp: 0,
            },
        }
    }

    fn text(line: &Line) -> String {
        line.spans.iter().map(|s| s.content.as_ref()).collect()
    }

    #[test]
    fn a_row_fills_exactly_the_width_even_with_wide_subjects() {
        for width in [20, 31, 79] {
            let line = row_line(
                &row(
                    "●│",
                    &["HEAD -> main", "origin/main"],
                    "修正 sidebar 的寬度計算問題 and more",
                ),
                3,
                width,
                Style::default(),
            );
            assert_eq!(text(&line).width(), width, "{:?}", text(&line));
        }
    }

    #[test]
    fn the_head_branch_leads_the_pill_and_others_are_counted() {
        let line = row_line(
            &row("●", &["origin/main", "tag: v1", "HEAD -> main"], "s"),
            1,
            40,
            Style::default(),
        );
        assert!(text(&line).starts_with("● main+2 s"), "{:?}", text(&line));
    }

    #[test]
    fn subjects_align_across_rows_of_different_lane_counts() {
        let a = text(&row_line(&row("●", &[], "one"), 3, 20, Style::default()));
        let b = text(&row_line(&row("│●╮", &[], "two"), 3, 20, Style::default()));
        let column = |line: &str, word: &str| line.find(word).map(|at| line[..at].width());
        assert_eq!(column(&a, "one"), column(&b, "two"));
    }

    #[test]
    fn lanes_take_at_most_two_fifths_of_a_narrow_dock() {
        assert_eq!(lane_cap(23), 9);
        assert_eq!(lane_cap(5), 3);
        assert_eq!(lane_cap(200), 16);
    }

    #[test]
    fn wrapping_respects_display_width() {
        for line in wrap("一二三四五六七八九十 alpha beta", 7) {
            assert!(line.width() <= 7, "{line:?}");
        }
        assert_eq!(wrap("", 5), vec![String::new()]);
    }

    #[test]
    fn stat_paths_keep_their_end() {
        let line = stat_line("src/very/long/path/to/module.rs | 12 ++++----", 24);
        let t = text(&line);
        assert!(t.width() <= 24, "{t:?}");
        assert!(t.contains("module.rs"), "{t:?}");
    }
}

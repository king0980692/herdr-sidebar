//! The Source Control activity: a read-only commit graph for a narrow
//! sidebar, graph first. Every line takes two rows: its node, then the
//! lanes running on down. Lanes are two cells apart and start at the left
//! edge, so merges and forks read as real edges even in a 24-column dock,
//! and the columns right of the graph carry inline labels.
//!
//! Graph shows structure, labels show importance, the cursor reveals
//! context, the inspector gives details:
//! - Labels: HEAD, branches and tags always; remotes, merges and forks
//!   when they fit; the selected commit's subject, and dimmer subjects for
//!   the commits next to it. Plain commits say nothing (see
//!   `graphlabels`); which commit is what comes from refs and the DAG
//!   (see `graphsemantic`), never from message wording.
//! - `v` cycles Semantic (the default), Detailed (every subject) and
//!   Overview (plain linear runs folded into `⋮ N commits`; `z` opens one).
//! - The inspector at the bottom keeps one height: refs, subject, hash ·
//!   author · age, and the commit's size once the cursor rests. Enter grows
//!   it into the full message and changed files; `d` opens the patch in the
//!   preview pane.

use std::collections::{HashMap, HashSet};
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
    self, BranchFilter, CommitDetail, Divergence, GraphCell, GraphRow, RefKind, ShortStat,
    classify_ref,
};
use herdr_sidebar::graphlabels::{self, LabelKind, Placed, RowState};
use herdr_sidebar::graphsemantic::{self, Entry, Roles, Semantics};
use herdr_sidebar::ui::{draw_scrollbar, hits, is_light, palette, selection_style};

/// How often HEAD and the refs are checked for movement.
const POLL_EVERY: Duration = Duration::from_secs(2);
/// Commits loaded at first, and added each time the end comes into view.
const PAGE_COMMITS: usize = 200;
/// Terminal rows per commit at least: the node row and the subject row.
const ROW_HEIGHT: u16 = 2;
/// Commits one wheel notch moves.
const WHEEL_COMMITS: usize = 2;
/// How long the cursor rests before the inspector asks for a commit's size.
const STAT_AFTER: Duration = Duration::from_millis(300);

/// The node `layout_graph` draws; the view swaps in a glyph per role.
const NODE: char = '●';
/// HEAD's node: a different shape, not only a different color.
const HEAD_NODE: char = '◉';
/// A merge's node.
const MERGE_NODE: char = '◆';
/// A commit with no structural role: small and dim.
const PLAIN_NODE: char = '•';
/// A folded run of plain commits.
const FOLD_NODE: char = '⋮';
/// Blank columns left of the graph.
const GRAPH_LEFT: usize = 1;
/// Blank columns between the graph and its labels.
const LABEL_GAP: usize = 2;
/// Label columns the graph leaves at least, while it can; past that, extra
/// lanes are cut with `…` (the inspector still describes every commit).
const MIN_LABEL_ROOM: usize = 12;
/// Fewer label columns than this and the graph draws alone.
const MIN_LABELS: usize = 4;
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
    /// Upstream distances, read with every reload of `rows`.
    divergence: HashMap<String, Divergence>,
}

/// How much the graph says.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ViewMode {
    /// Only structural nodes; plain linear runs folded.
    Overview,
    /// Every node; structural labels and the cursor's context.
    #[default]
    Semantic,
    /// Every node and every subject.
    Detailed,
}

impl ViewMode {
    fn next(self) -> ViewMode {
        match self {
            ViewMode::Semantic => ViewMode::Detailed,
            ViewMode::Detailed => ViewMode::Overview,
            ViewMode::Overview => ViewMode::Semantic,
        }
    }

    fn name(self) -> &'static str {
        match self {
            ViewMode::Overview => "overview",
            ViewMode::Semantic => "semantic",
            ViewMode::Detailed => "detailed",
        }
    }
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
    /// Roles, chains and lane count of `rows`: computed once per load.
    semantics: Semantics,
    divergence: HashMap<String, Divergence>,
    mode: ViewMode,
    /// The lines drawn: every row, or (Overview) rows and folds.
    entries: Vec<Entry>,
    /// For each row, the entry showing it.
    entry_of: Vec<usize>,
    /// The cursor is on the fold that starts at `selected`.
    on_fold: bool,
    /// Chains opened with `z`, by their first commit.
    opened: HashSet<String>,
    /// Commits Overview shows although plain: the selection it was entered
    /// with, so switching modes never hides the selected commit.
    pinned: HashSet<String>,
    /// Commit sizes for the inspector, loaded once each.
    stats: HashMap<String, Result<ShortStat, String>>,
    stat_job: Option<(String, Receiver<Result<ShortStat, String>>)>,
    /// When the selection last moved.
    moved_at: Instant,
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
    mode_zone: (u16, u16),
    /// The entry under the mouse.
    hovered: Option<usize>,
    /// Screen rows `[start, end)` of each entry drawn last frame.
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
            semantics: Semantics::default(),
            divergence: HashMap::new(),
            mode: ViewMode::default(),
            entries: Vec::new(),
            entry_of: Vec::new(),
            on_fold: false,
            opened: HashSet::new(),
            pinned: HashSet::new(),
            stats: HashMap::new(),
            stat_job: None,
            moved_at: Instant::now(),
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
            mode_zone: (0, 0),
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
        self.tick_stats();
        if self.wants_more() {
            self.limit += PAGE_COMMITS;
            self.request(true);
        } else if self.last_poll.is_none_or(|at| at.elapsed() >= POLL_EVERY) {
            self.request(false);
        }
    }

    /// Take a finished commit size; once the cursor has rested on a commit
    /// whose size is unknown, ask for it in the background. Never on a key.
    fn tick_stats(&mut self) {
        if let Some((hash, rx)) = &self.stat_job {
            match rx.try_recv() {
                Ok(stat) => {
                    self.stats.insert(hash.clone(), stat);
                    self.stat_job = None;
                }
                Err(TryRecvError::Disconnected) => self.stat_job = None,
                Err(TryRecvError::Empty) => return,
            }
        }
        if self.on_fold || self.moved_at.elapsed() < STAT_AFTER {
            return;
        }
        let (Some(root), Some(row)) = (self.root.clone(), self.rows.get(self.selected)) else {
            return;
        };
        let hash = row.commit.hash.clone();
        if self.stats.contains_key(&hash) {
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let wanted = hash.clone();
        std::thread::spawn(move || {
            let _ = tx.send(gitgraph::shortstat(&root, &wanted));
        });
        self.stat_job = Some((hash, rx));
    }

    /// The loaded history is full and its end is (nearly) on screen. In
    /// Overview, where folds make a few hundred commits fit on one page,
    /// only when the cursor reaches the last line: otherwise every tick
    /// would load another page until the whole history was in.
    fn wants_more(&self) -> bool {
        let at_end = if self.mode == ViewMode::Overview {
            self.selected_entry() + 1 >= self.entries.len()
        } else {
            self.scroll + self.page() + 5 >= self.entries.len()
        };
        self.job.is_none() && self.rows.len() >= self.limit && at_end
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
            let mut divergence = HashMap::new();
            let (signature, rows) = match &root {
                Ok(root) => match gitgraph::signature(root) {
                    Ok(sig) if previous.as_ref() == Some(&sig) => (Some(sig), None),
                    Ok(sig) => {
                        divergence = gitgraph::divergence(root);
                        (Some(sig), Some(gitgraph::load(root, &filter, limit)))
                    }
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
                divergence,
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
                    self.stats.clear();
                    self.opened.clear();
                    self.pinned.clear();
                }
                self.root = Some(root);
                self.signature = loaded.signature;
                match loaded.rows {
                    None => {}
                    Some(Ok(rows)) => {
                        self.error = None;
                        self.divergence = loaded.divergence;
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
        self.semantics = Semantics::analyze(&self.rows);
        // Keep the selected commit by its hash; when it is gone, stay at
        // the same place in the history.
        let kept = self
            .selected_hash
            .as_deref()
            .and_then(|hash| self.rows.iter().position(|r| r.commit.hash == hash));
        self.selected = kept
            .unwrap_or(self.selected)
            .min(self.rows.len().saturating_sub(1));
        self.selected_hash = self.rows.get(self.selected).map(|r| r.commit.hash.clone());
        let hashes: HashSet<&str> = self.rows.iter().map(|r| r.commit.hash.as_str()).collect();
        self.opened.retain(|h| hashes.contains(h.as_str()));
        self.pinned.retain(|h| hashes.contains(h.as_str()));
        self.rematch();
        self.refresh_expanded();
    }

    /// Rebuild the drawn lines: on a load, a search, a mode change or `z`,
    /// never on cursor movement.
    fn rebuild_entries(&mut self) {
        let rows = &self.rows;
        let matched: HashSet<usize> = self.search.matches.iter().copied().collect();
        let keep =
            |row: usize| matched.contains(&row) || self.pinned.contains(&rows[row].commit.hash);
        let opened = |chain: usize| {
            self.semantics
                .chain_start(chain)
                .is_some_and(|start| self.opened.contains(&rows[start].commit.hash))
        };
        self.entries = graphsemantic::entries(
            rows.len(),
            &self.semantics,
            self.mode == ViewMode::Overview,
            keep,
            opened,
        );
        self.entry_of = graphsemantic::entry_of_row(rows.len(), &self.entries);
        if self.rows.is_empty() {
            self.on_fold = false;
            return;
        }
        self.place_cursor(self.selected);
    }

    /// Put the cursor on the entry showing `row`: the commit itself, or
    /// the fold hiding it.
    fn place_cursor(&mut self, row: usize) {
        let row = row.min(self.rows.len().saturating_sub(1));
        let entry = self.entry_of.get(row).and_then(|&e| self.entries.get(e));
        match entry {
            Some(Entry::Fold { rows, .. }) => {
                self.selected = rows[0];
                self.on_fold = true;
            }
            _ => {
                self.selected = row;
                self.on_fold = false;
            }
        }
        self.selected_hash = self.rows.get(self.selected).map(|r| r.commit.hash.clone());
    }

    /// The entry the cursor is on.
    fn selected_entry(&self) -> usize {
        self.entry_of.get(self.selected).copied().unwrap_or(0)
    }

    /// Select `index` in the history (a search match, an end, HEAD, …).
    fn select(&mut self, index: usize) {
        if self.rows.is_empty() {
            return;
        }
        self.place_cursor(index);
        self.moved();
    }

    /// Drop the search. In Overview, its matches fold away again, but the
    /// selected commit stays where it is.
    fn clear_search(&mut self) {
        if self.mode == ViewMode::Overview
            && !self.on_fold
            && let Some(row) = self.rows.get(self.selected)
        {
            self.pinned.insert(row.commit.hash.clone());
        }
        self.search = Search::default();
        self.rebuild_entries();
    }

    fn select_entry(&mut self, entry: usize) {
        let Some(row) = self
            .entries
            .get(entry.min(self.entries.len().saturating_sub(1)))
            .map(Entry::row)
        else {
            return;
        };
        self.select(row);
    }

    fn moved(&mut self) {
        self.snap = true;
        self.moved_at = Instant::now();
        self.refresh_expanded();
    }

    fn step(&mut self, delta: isize) {
        self.select_entry(self.selected_entry().saturating_add_signed(delta));
    }

    /// The next (or previous) HEAD, branch, tag, merge or fork.
    fn step_structural(&mut self, forward: bool) {
        let structural = &self.semantics.structural;
        let at = self.selected;
        let target = if forward {
            structural.iter().copied().find(|&r| r > at)
        } else {
            structural.iter().rev().copied().find(|&r| r < at)
        };
        if let Some(row) = target {
            self.select(row);
        }
    }

    fn jump_head(&mut self) {
        if let Some(row) =
            (0..self.rows.len()).find(|&r| self.semantics.role(r).contains(Roles::HEAD))
        {
            self.select(row);
        }
    }

    fn cycle_mode(&mut self) {
        self.set_mode(self.mode.next());
    }

    /// Switch modes keeping the selected commit, and its place on screen.
    fn set_mode(&mut self, mode: ViewMode) {
        if mode == self.mode {
            return;
        }
        let offset = self.selected_entry().saturating_sub(self.scroll);
        self.mode = mode;
        self.pinned.clear();
        if mode == ViewMode::Overview
            && let Some(row) = self.rows.get(self.selected)
        {
            self.pinned.insert(row.commit.hash.clone());
        }
        self.rebuild_entries();
        self.scroll = self.selected_entry().saturating_sub(offset);
        self.snap = true;
    }

    /// `z`: open the fold under the cursor, or close the opened (or pinned)
    /// run the selected commit belongs to.
    fn toggle_fold(&mut self) {
        if self.mode != ViewMode::Overview || self.rows.is_empty() {
            return;
        }
        let Some(chain) = self
            .semantics
            .chain_of
            .get(self.selected)
            .copied()
            .flatten()
        else {
            return;
        };
        let Some(start) = self.semantics.chain_start(chain) else {
            return;
        };
        let start_hash = self.rows[start].commit.hash.clone();
        if self.on_fold {
            self.opened.insert(start_hash);
        } else {
            self.opened.remove(&start_hash);
            for &row in &self.semantics.chains[chain] {
                self.pinned.remove(&self.rows[row].commit.hash);
            }
        }
        let row = self.selected;
        self.rebuild_entries();
        self.select(row);
    }

    /// Lines that fit in the list.
    fn page(&self) -> usize {
        self.fit
            .unwrap_or(usize::from(self.list.height / ROW_HEIGHT))
            .max(1)
    }

    fn max_scroll(&self) -> usize {
        self.max_scroll_cache
            .unwrap_or_else(|| self.entries.len().saturating_sub(self.page()))
    }

    /// The entry the inspector describes: the one under the mouse, else
    /// the selected one.
    fn preview_entry(&self) -> Option<usize> {
        if self.entries.is_empty() {
            return None;
        }
        if self.expanded.is_some() {
            return Some(self.selected_entry());
        }
        self.hovered
            .filter(|&i| i < self.entries.len())
            .or(Some(self.selected_entry()))
    }

    fn selected_row(&self) -> Option<&GraphRow> {
        if self.on_fold {
            return None;
        }
        self.rows.get(self.selected)
    }

    fn toggle_expanded(&mut self) {
        if self.on_fold {
            self.toggle_fold();
            return;
        }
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

    /// While the full details show, they follow the selection (and close
    /// on a fold, which has no message to show).
    fn refresh_expanded(&mut self) {
        let Some(expanded) = &self.expanded else {
            return;
        };
        if self.on_fold {
            self.expanded = None;
            return;
        }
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
        self.rebuild_entries();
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
        } else if self.mode == ViewMode::Overview {
            " z fold · v view · / find"
        } else {
            " ⏎ detail · / find · v view"
        }
    }

    pub fn on_key(&mut self, key: KeyEvent) -> GraphAction {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let pending_g = std::mem::take(&mut self.pending_g);
        if self.search.editing {
            match key.code {
                KeyCode::Esc => self.clear_search(),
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
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        match key.code {
            KeyCode::Down if shift => self.step_structural(true),
            KeyCode::Up if shift => self.step_structural(false),
            KeyCode::Char('}') => self.step_structural(true),
            KeyCode::Char('{') => self.step_structural(false),
            KeyCode::Char('v') => self.cycle_mode(),
            KeyCode::Char('z') => self.toggle_fold(),
            KeyCode::Char('H') => self.jump_head(),
            KeyCode::Esc | KeyCode::Char('q') => {
                if self.search.query.is_empty() {
                    return GraphAction::Close;
                }
                self.clear_search();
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

    /// The entry drawn at screen row `y`, if any.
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
                    } else if x >= self.mode_zone.0 && x < self.mode_zone.1 {
                        self.cycle_mode();
                    } else {
                        self.search.editing = true;
                    }
                } else if let Some(index) = self.commit_at(y) {
                    if index == self.selected_entry() {
                        self.toggle_expanded();
                    } else {
                        self.select_entry(index);
                    }
                }
            }
            MouseEventKind::Down(MouseButton::Right) => {
                if let Some(index) = self.commit_at(y) {
                    self.select_entry(index);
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
        // The inspector keeps one height whatever the commit says, so
        // moving the cursor never resizes the graph above it.
        let strip_height = if self.expanded.is_some() {
            (body.height * 3 / 5)
                .max(6)
                .min(body.height.saturating_sub(4))
        } else if self.rows.is_empty() {
            0
        } else {
            1 + inspector_rows(body.height)
        };
        let strip_height = if strip_height == 1 { 0 } else { strip_height };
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
        let per = usize::from(ROW_HEIGHT);
        let fits = (height / per).max(1);
        let selected = self.selected_entry();
        if self.snap {
            if selected < self.scroll {
                self.scroll = selected;
            } else if selected >= self.scroll + fits {
                self.scroll = selected + 1 - fits;
            }
            self.snap = false;
        }
        let max_scroll = self.entries.len().saturating_sub(fits);
        self.max_scroll_cache = Some(max_scroll);
        self.scroll = self.scroll.min(max_scroll);

        let visible = self.scroll..self.entries.len().min(self.scroll + fits + 1);
        // The graph is as wide as the lanes on screen, so a wide stretch of
        // history far away does not push the labels right. Rows have one
        // height and the scroll moves only when the cursor leaves the page,
        // so moving the cursor within it never moves the label column.
        let needed = self.entries[visible.clone()]
            .iter()
            .map(|e| {
                let row = &self.rows[e.row()];
                row.cells.len().max(row.below.len())
            })
            .max()
            .unwrap_or(1);
        let (lanes, label_room) = fit_lanes(width, needed);
        // Commit lines around the cursor, by display order: distance 1 or 2.
        let commit_lines_shown: Vec<usize> = (visible.start.saturating_sub(2)
            ..self.entries.len().min(visible.end + 2))
            .filter(|&e| matches!(self.entries[e], Entry::Commit(_)))
            .collect();
        let cursor_at = commit_lines_shown.iter().position(|&e| e == selected);
        let near = |entry: usize| -> Option<u8> {
            let at = cursor_at?;
            let here = commit_lines_shown.iter().position(|&e| e == entry)?;
            match at.abs_diff(here) {
                d @ 1..=2 => Some(d as u8),
                _ => None,
            }
        };
        let mut lines = Vec::with_capacity(height);
        self.drawn.clear();
        let mut fit = 0;
        for index in visible {
            if lines.len() >= height {
                break;
            }
            let entry = &self.entries[index];
            let row_index = entry.row();
            let row = &self.rows[row_index];
            let is_selected = index == selected;
            let matched =
                matches!(entry, Entry::Commit(r) if self.search.matches.binary_search(r).is_ok());
            let (role, hidden) = match entry {
                Entry::Commit(r) => (self.semantics.role(*r), None),
                Entry::Fold { rows, .. } => (Roles::default(), Some(rows.len())),
            };
            let look = RowLook {
                lanes,
                width,
                boundary: hidden.is_none()
                    && self.boundary.get(row_index).copied().unwrap_or(false),
                selected: is_selected,
                hovered: self.hovered == Some(index),
                matched,
                role,
                fold: hidden,
            };
            let labels = if label_room < MIN_LABELS {
                Vec::new()
            } else if let Some(hidden) = hidden {
                graphlabels::layout(graphlabels::fold_candidates(hidden), label_room)
            } else {
                let state = RowState {
                    selected: is_selected,
                    matched,
                    near: if self.mode == ViewMode::Detailed {
                        None
                    } else {
                        near(index)
                    },
                    detailed: self.mode == ViewMode::Detailed,
                };
                graphlabels::layout(
                    graphlabels::candidates(row, role, state, &self.divergence),
                    label_room,
                )
            };
            let start = lines.len();
            lines.extend(commit_lines(row, &look, &labels));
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
        draw_scrollbar(frame, list, self.entries.len(), fit.max(1), self.scroll);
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
            self.mode_zone = (0, 0);
            return;
        }
        let count = if !self.loaded_once {
            "… ".to_string()
        } else if self.rows.len() >= self.limit {
            format!("{}+ ", self.rows.len())
        } else {
            format!("{} ", self.rows.len())
        };
        // The mode, spelled out when there is room, else its initial.
        let full = self.mode.name();
        let mode = if width >= 7 + 6 + full.width() + 1 + count.width() + 4 {
            full.to_string()
        } else {
            full.chars()
                .next()
                .map_or(String::new(), |c| c.to_uppercase().collect())
        };
        let right = format!("{mode} {count}");
        let label = truncate(
            &format!("{} ▾", self.filter.label()),
            width.saturating_sub(right.width() + 9),
        );
        let start = area.x + 7;
        self.filter_zone = (start, start + label.width() as u16);
        let pad = width.saturating_sub(7 + label.width() + right.width());
        let mode_start = area.x + (7 + label.width() + pad) as u16;
        self.mode_zone = (mode_start, mode_start + mode.width() as u16);
        let line = Line::from(vec![
            Span::styled(" Graph ", Style::default().bold()),
            Span::styled(label, Style::default().fg(colors.header_accent)),
            Span::raw(" ".repeat(pad)),
            Span::styled(mode, Style::default().fg(colors.accent)),
            Span::raw(" "),
            Span::raw(count).dim(),
        ]);
        frame.render_widget(Paragraph::new(line), area);
    }

    /// The inspector: a rule over the previewed commit's refs, subject,
    /// hash · author · age and size; expanded, its whole message and
    /// changed files.
    fn draw_strip(&mut self, frame: &mut Frame, area: Rect, width: usize) {
        if area.height == 0 {
            return;
        }
        let Some(entry) = self.preview_entry() else {
            return;
        };
        let colors = palette();
        let rule = Line::styled(
            "─".repeat(usize::from(area.width)),
            Style::default().fg(colors.accent).dim(),
        );
        let Some(expanded) = &mut self.expanded else {
            let rows = usize::from(area.height - 1);
            let room = usize::from(area.width).saturating_sub(2);
            let body = match &self.entries[entry] {
                Entry::Commit(r) => {
                    let row = &self.rows[*r];
                    let stat = if entry == self.selected_entry() {
                        StatLine::from(self.stats.get(&row.commit.hash), self.stat_job.is_some())
                    } else {
                        StatLine::Unknown
                    };
                    inspector_lines(row, rows, room, now(), stat)
                }
                Entry::Fold { rows: hidden, .. } => {
                    fold_inspector_lines(&self.rows, hidden, rows, room)
                }
            };
            let mut lines = vec![rule];
            lines.extend(body.into_iter().map(|line| {
                let mut spans = vec![Span::raw(" ")];
                spans.extend(line.spans);
                Line::from(spans).style(line.style)
            }));
            frame.render_widget(Paragraph::new(lines), area);
            return;
        };
        let row = self.rows.get(self.selected);
        let mut lines = vec![rule];
        let body: Vec<Line> = match &expanded.detail {
            None => vec![Line::raw(" loading…").dim()],
            Some(detail) => detail_lines(row, detail, width.saturating_sub(1))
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

/// Lanes to draw for `needed` visible lanes in `width` columns,
/// and the columns left for labels. The graph keeps [`MIN_LABEL_ROOM`]
/// label columns while it can (extra lanes are cut with `…`); in a dock
/// too narrow for even three lanes and labels, it draws alone.
fn fit_lanes(width: usize, needed: usize) -> (usize, usize) {
    let needed = needed.max(1);
    let room = |lanes: usize| width.saturating_sub(label_x(lanes));
    let with_labels = width.saturating_sub(GRAPH_LEFT + LABEL_GAP + MIN_LABEL_ROOM + 1) / 2;
    if needed <= with_labels || (with_labels >= 3 && room(with_labels) >= MIN_LABEL_ROOM) {
        let lanes = needed.min(with_labels.max(1));
        return (lanes, room(lanes));
    }
    // Graph only, the whole width.
    let lanes = needed.min((width.saturating_sub(GRAPH_LEFT)).div_ceil(2).clamp(1, 40));
    (lanes, room(lanes))
}

/// The first label column for a graph of `lanes` lanes.
fn label_x(lanes: usize) -> usize {
    GRAPH_LEFT + lanes * 2 - 1 + LABEL_GAP
}

/// git-graph-tui's lane colors (VS Code Git Graph's `git-graph.graph.colours`):
/// blue, magenta, green, orange, purple, red, cyan, pink, lime, rust, violet,
/// yellow.
const LANES_DARK: [Color; 12] = [
    Color::Rgb(0x00, 0x85, 0xd9),
    Color::Rgb(0xd9, 0x00, 0x8f),
    Color::Rgb(0x00, 0xd9, 0x0a),
    Color::Rgb(0xd9, 0x85, 0x00),
    Color::Rgb(0xa3, 0x00, 0xd9),
    Color::Rgb(0xff, 0x00, 0x00),
    Color::Rgb(0x00, 0xd9, 0xcc),
    Color::Rgb(0xe1, 0x38, 0xe8),
    Color::Rgb(0x85, 0xd9, 0x00),
    Color::Rgb(0xdc, 0x5b, 0x23),
    Color::Rgb(0x6f, 0x24, 0xd6),
    Color::Rgb(0xff, 0xcc, 0x00),
];

/// The same hues on a light background, the bright ones darkened.
const LANES_LIGHT: [Color; 12] = [
    Color::Rgb(0x00, 0x85, 0xd9),
    Color::Rgb(0xd9, 0x00, 0x8f),
    Color::Rgb(0x00, 0xa6, 0x08),
    Color::Rgb(0xc2, 0x77, 0x00),
    Color::Rgb(0xa3, 0x00, 0xd9),
    Color::Rgb(0xe0, 0x00, 0x00),
    Color::Rgb(0x00, 0xa8, 0x9e),
    Color::Rgb(0xc9, 0x2f, 0xd0),
    Color::Rgb(0x5f, 0x96, 0x00),
    Color::Rgb(0xdc, 0x5b, 0x23),
    Color::Rgb(0x6f, 0x24, 0xd6),
    Color::Rgb(0xa6, 0x84, 0x00),
];

fn lane_color(index: u8) -> Color {
    let lanes = if is_light() {
        &LANES_LIGHT
    } else {
        &LANES_DARK
    };
    lanes[usize::from(index) % lanes.len()]
}

/// git-graph-tui's text colors, for a dark or a light background.
struct Ink {
    tag: Color,
    hash: Color,
    author: Color,
    date: Color,
    added: Color,
    deleted: Color,
}

fn ink() -> Ink {
    if is_light() {
        let gold = Color::Rgb(0xa6, 0x84, 0x00);
        Ink {
            tag: gold,
            hash: Color::Indexed(244),
            author: Color::Indexed(241),
            date: Color::Indexed(241),
            added: Color::Green,
            deleted: Color::Red,
        }
    } else {
        Ink {
            tag: Color::Yellow,
            hash: Color::DarkGray,
            author: Color::Gray,
            date: Color::Gray,
            added: Color::LightGreen,
            deleted: Color::LightRed,
        }
    }
}

/// Readable text on a badge filled with `bg`: white on dark, black on light.
fn badge_text(bg: Color) -> Color {
    match bg {
        Color::Rgb(r, g, b) => {
            let luma = 299 * u32::from(r) + 587 * u32::from(g) + 114 * u32::from(b);
            if luma < 128_000 {
                Color::White
            } else {
                Color::Black
            }
        }
        _ => Color::Black,
    }
}

/// The lane color of `row`'s commit.
fn node_lane(row: &GraphRow) -> Color {
    row.cells
        .iter()
        .find(|c| is_node(c.ch))
        .map_or(LANES_DARK[0], |c| lane_color(c.color))
}

/// Columns a ref badge takes beyond its name: a cell of padding each side,
/// and `○ ` before the current branch.
fn badge_extra(kind: RefKind) -> usize {
    if kind == RefKind::Head { 4 } else { 2 }
}

/// A ref badge as git-graph-tui draws it: the name on its commit's lane
/// color (tags gold), the current branch marked `○` and bold, remotes
/// italic.
fn badge(kind: RefKind, name: String, lane: Color) -> Vec<Span<'static>> {
    let bg = if kind == RefKind::Tag {
        ink().tag
    } else {
        lane
    };
    let mut style = Style::default().fg(badge_text(bg)).bg(bg);
    style = match kind {
        RefKind::Head => style.add_modifier(Modifier::BOLD),
        RefKind::Remote => style.add_modifier(Modifier::ITALIC),
        _ => style,
    };
    let mut spans = Vec::with_capacity(2);
    if kind == RefKind::Head {
        spans.push(Span::styled("○ ", Style::default().fg(bg)));
    }
    spans.push(Span::styled(format!(" {name} "), style));
    spans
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

/// Refs in the order they deserve the room: HEAD's branch, local branches,
/// remote branches, tags, the rest.
fn ordered_refs(refs: &[String]) -> Vec<(RefKind, &str)> {
    let mut refs: Vec<(RefKind, &str)> = refs.iter().map(|r| classify_ref(r)).collect();
    refs.sort_by_key(|(kind, _)| match kind {
        RefKind::Head => 0,
        RefKind::Local => 1,
        RefKind::Remote => 2,
        RefKind::Tag => 3,
        RefKind::Other => 4,
    });
    refs
}

/// How one line of the graph is drawn.
struct RowLook {
    lanes: usize,
    /// Columns for the row (the scrollbar column excluded).
    width: usize,
    boundary: bool,
    /// The cursor's line: its node filled, its row lit, its subject bold.
    selected: bool,
    hovered: bool,
    matched: bool,
    role: Roles,
    /// A fold: how many commits it hides.
    fold: Option<usize>,
}

/// The node glyph for a commit's roles: shape says what it is, so the
/// hierarchy survives a terminal without color.
fn node_glyph(role: Roles, fold: bool) -> char {
    if fold {
        FOLD_NODE
    } else if role.contains(Roles::HEAD) {
        HEAD_NODE
    } else if role.contains(Roles::MERGE) {
        MERGE_NODE
    } else if role.is_structural()
        || role.contains(Roles::BOUNDARY)
        || role.contains(Roles::OTHER_REF)
    {
        NODE
    } else {
        PLAIN_NODE
    }
}

/// The subject wrapped to `room` columns: at most `max` rows, the last cut
/// with `…` when it still does not fit.
fn subject_lines(subject: &str, room: usize, max: usize) -> Vec<String> {
    let mut lines = wrap(subject, room.max(1));
    if lines.len() > max {
        let rest = lines[max - 1..].join(" ");
        lines.truncate(max - 1);
        lines.push(truncate(&format!("{rest}…"), room));
    }
    lines
}

/// The line's two rows: the node with its labels, then the lanes running
/// on below. Both are exactly `look.width` columns; the graph starts at
/// [`GRAPH_LEFT`] and the labels at [`label_x`], so a label can never sit
/// on an edge.
fn commit_lines(row: &GraphRow, look: &RowLook, labels: &[Placed]) -> Vec<Line<'static>> {
    let node_cells = row.clipped_cells(look.lanes);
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
    let node_color = node_cells
        .iter()
        .find(|c| is_node(c.ch))
        .map_or(LANES_DARK[0], |c| lane_color(c.color));
    let glyph = node_glyph(look.role, look.fold.is_some());
    let node_style = if look.selected {
        // Filled with its lane's color: shape and brightness change.
        Style::default()
            .fg(node_color)
            .add_modifier(Modifier::REVERSED | Modifier::BOLD)
    } else if look.matched {
        Style::default()
            .fg(ink().tag)
            .add_modifier(Modifier::BOLD | Modifier::UNDERLINED)
    } else if look.hovered {
        Style::default()
            .fg(node_color)
            .add_modifier(Modifier::BOLD | Modifier::UNDERLINED)
    } else if glyph == PLAIN_NODE || glyph == FOLD_NODE {
        Style::default().fg(node_color).add_modifier(Modifier::DIM)
    } else {
        Style::default().fg(node_color).add_modifier(Modifier::BOLD)
    };
    let graph_width = look.lanes * 2 - 1;
    let graph = |cells: &[GraphCell], node: bool| {
        let mut spans = vec![Span::raw(" ".repeat(GRAPH_LEFT))];
        spans.extend(
            graph_spans(&widen(cells, look.lanes))
                .into_iter()
                .map(|span| {
                    if node && span.content.chars().any(is_node) {
                        Span::styled(glyph.to_string(), node_style)
                    } else {
                        span
                    }
                }),
        );
        spans
    };
    let mut top = graph(&node_cells, true);
    let used = GRAPH_LEFT + graph_width;
    let x = label_x(look.lanes);
    if labels.is_empty() || look.width < x {
        top.push(Span::raw(" ".repeat(look.width.saturating_sub(used))));
    } else {
        top.push(Span::raw(" ".repeat(x - used)));
        let mut room = look.width - x;
        for (i, label) in labels.iter().enumerate() {
            let gap = usize::from(i > 0);
            let text = graphlabels::truncate(&label.text, room.saturating_sub(gap));
            if text.is_empty() {
                break;
            }
            if gap > 0 {
                top.push(Span::raw(" "));
            }
            room -= gap + text.width();
            top.push(Span::styled(
                text,
                label_style(label.kind, node_color, look),
            ));
        }
        top.push(Span::raw(" ".repeat(room)));
    }
    let mut top = Line::from(top);
    if look.selected {
        // The selected line's row is lit across the whole width, the way
        // every other list in the sidebar marks its selection.
        top = top.style(selection_style(true));
    }
    let mut bottom = graph(&below, false);
    bottom.push(Span::raw(" ".repeat(look.width.saturating_sub(used))));
    vec![top, Line::from(bottom)]
}

/// A label's style: refs in their lane (HEAD in the accent, tags gold), the
/// selected subject strongest, the cursor's neighbors fading with distance.
fn label_style(kind: LabelKind, lane: Color, look: &RowLook) -> Style {
    let colors = palette();
    let style = Style::default();
    let style = match kind {
        LabelKind::Selected => style.add_modifier(Modifier::BOLD),
        LabelKind::Head => style
            .fg(colors.header_accent)
            .add_modifier(Modifier::BOLD | Modifier::REVERSED),
        LabelKind::Local => style.fg(lane).add_modifier(Modifier::BOLD),
        LabelKind::Remote => style.fg(lane).add_modifier(Modifier::ITALIC),
        LabelKind::Tag => style.fg(ink().tag),
        LabelKind::Search => style.fg(ink().tag),
        LabelKind::Merge => style.add_modifier(Modifier::DIM | Modifier::ITALIC),
        LabelKind::BranchPoint | LabelKind::More | LabelKind::Fold => {
            style.add_modifier(Modifier::DIM)
        }
        LabelKind::Neighbor { near: 1 } | LabelKind::Detailed => style,
        LabelKind::Neighbor { .. } => style.add_modifier(Modifier::DIM),
    };
    if look.selected && kind == LabelKind::Merge {
        // On the selected line the merge's subject is the subject.
        return Style::default().add_modifier(Modifier::BOLD);
    }
    style
}

/// Inspector rows below its rule for a list body of `height` rows: refs,
/// two subject rows, meta and size when tall; subject and meta when short;
/// nothing when tiny.
fn inspector_rows(height: u16) -> u16 {
    if height >= 18 {
        5
    } else if height >= 10 {
        2
    } else {
        0
    }
}

/// What the inspector knows of a commit's size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StatLine {
    Known(ShortStat),
    Loading,
    Unknown,
}

impl StatLine {
    fn from(stat: Option<&Result<ShortStat, String>>, loading: bool) -> StatLine {
        match stat {
            Some(Ok(stat)) => StatLine::Known(*stat),
            Some(Err(_)) => StatLine::Unknown,
            None if loading => StatLine::Loading,
            None => StatLine::Unknown,
        }
    }
}

/// The inspector for a commit, exactly `rows` lines of at most `width`
/// columns: refs, subject, hash · author · age, size.
fn inspector_lines(
    row: &GraphRow,
    rows: usize,
    width: usize,
    now: i64,
    stat: StatLine,
) -> Vec<Line<'static>> {
    let mut lines = Vec::with_capacity(rows);
    if rows >= 5 {
        if row.commit.refs.is_empty() {
            lines.push(Line::raw(""));
        } else {
            let (spans, _) = ref_pills(&row.commit.refs, width, false, node_lane(row));
            lines.push(Line::from(spans));
        }
    }
    let subject_rows = if rows >= 5 { 2 } else { 1 };
    let mut subject = subject_lines(&row.commit.subject, width, subject_rows);
    subject.resize(subject_rows, String::new());
    lines.extend(subject.into_iter().map(|t| Line::raw(t).bold()));
    lines.push(meta_line(row, now, width));
    if rows >= 5 {
        let ink = ink();
        lines.push(match stat {
            StatLine::Known(stat) => {
                let files = format!(
                    " · {} file{} changed",
                    stat.files,
                    if stat.files == 1 { "" } else { "s" }
                );
                let added = format!("+{}", stat.insertions);
                let deleted = format!(" −{}", stat.deletions);
                let files = truncate(
                    &files,
                    width.saturating_sub(added.width() + deleted.width()),
                );
                Line::from(vec![
                    Span::styled(added, Style::default().fg(ink.added)),
                    Span::styled(deleted, Style::default().fg(ink.deleted)),
                    Span::raw(files).dim(),
                ])
            }
            StatLine::Loading => Line::raw("…").dim(),
            StatLine::Unknown => Line::raw(""),
        });
    }
    lines.truncate(rows);
    lines
}

/// The inspector for a fold: how many commits, which range, how to open.
fn fold_inspector_lines(
    all: &[GraphRow],
    hidden: &[usize],
    rows: usize,
    width: usize,
) -> Vec<Line<'static>> {
    let newest = hidden
        .first()
        .map(|&r| all[r].short_hash())
        .unwrap_or_default();
    let oldest = hidden
        .last()
        .map(|&r| all[r].short_hash())
        .unwrap_or_default();
    let mut lines = Vec::with_capacity(rows);
    if rows >= 5 {
        lines.push(Line::raw(""));
    }
    lines.push(Line::raw(truncate(&format!("{} commits folded", hidden.len()), width)).bold());
    if rows >= 5 {
        lines.push(Line::raw(""));
    }
    lines.push(Line::styled(
        truncate(&format!("{newest} … {oldest}"), width),
        Style::default().fg(ink().hash),
    ));
    if rows >= 5 {
        lines.push(Line::raw(truncate("z or ⏎ expand", width)).dim());
    }
    lines.truncate(rows);
    lines
}

/// Ref names that fit in `room`, most important first; the rest are
/// counted as `+N`. `one` shows only the first, as narrow docks need.
fn ref_pills(refs: &[String], room: usize, one: bool, lane: Color) -> (Vec<Span<'static>>, usize) {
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
        let extra = badge_extra(*kind);
        let fits_all = gap + extra + name.width() + more.width() <= room.saturating_sub(used);
        let last_allowed = one || !fits_all;
        if last_allowed {
            // The last one shown: truncated if it must be, then the count.
            let name_room = room.saturating_sub(used + gap + extra + more.width());
            if name_room >= 3 || (shown == 0 && name_room >= 2) {
                let name = truncate(name, name_room);
                used += gap + extra + name.width();
                if gap > 0 {
                    spans.push(Span::raw(" "));
                }
                spans.extend(badge(*kind, name, lane));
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
        used += gap + extra + name.width();
        spans.extend(badge(*kind, name.to_string(), lane));
    }
    (spans, used)
}

/// `a1b2c3d · Sam Rivera · 3h` for the bottom strip.
fn meta_line(row: &GraphRow, now: i64, width: usize) -> Line<'static> {
    let ink = ink();
    let hash = row.short_hash().to_string();
    let age = gitgraph::relative_age(row.commit.timestamp, now);
    let author_room = width.saturating_sub(hash.width() + age.width() + 7);
    let author = truncate(&row.commit.author, author_room);
    Line::from(vec![
        Span::styled(hash, Style::default().fg(ink.hash)),
        Span::raw(" · ").dim(),
        Span::styled(author, Style::default().fg(ink.author)),
        Span::raw(" · ").dim(),
        Span::styled(age, Style::default().fg(ink.date)),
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
    let ink = ink();
    let mut lines = vec![Line::from(vec![Span::styled(
        truncate(&detail.hash, width),
        Style::default().fg(ink.hash).bold(),
    )])];
    if let Some(row) = row {
        let lane = node_lane(row);
        let mut spans: Vec<Span> = Vec::new();
        let mut used = 0;
        for (kind, name) in ordered_refs(&row.commit.refs) {
            let extra = badge_extra(kind);
            if used > 0 && used + 1 + extra + name.width() > width {
                lines.push(Line::from(std::mem::take(&mut spans)));
                used = 0;
            }
            if used > 0 {
                spans.push(Span::raw(" "));
                used += 1;
            }
            let text = truncate(name, width.saturating_sub(extra).max(1));
            used += extra + text.width();
            spans.extend(badge(kind, text, lane));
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
    let ink = ink();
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
            let color = if ch == '+' { ink.added } else { ink.deleted };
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

    fn with_refs(mut n: CommitNode, refs: &[&str]) -> CommitNode {
        n.refs = refs.iter().map(|s| s.to_string()).collect();
        n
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
            role: Roles::LOCAL_TIP,
            fold: None,
        }
    }

    /// The graph columns only, node glyphs normalized to `●`.
    fn graph_of(commits: Vec<CommitNode>, lanes: usize) -> Vec<String> {
        layout_graph(commits)
            .iter()
            .flat_map(|row| {
                commit_lines(row, &look(lanes, 30), &[])
                    .iter()
                    .map(text)
                    .collect::<Vec<_>>()
            })
            .map(|line| {
                line.chars()
                    .skip(GRAPH_LEFT)
                    .take(lanes * 2 - 1)
                    .collect::<String>()
            })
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
    fn node_shapes_follow_roles() {
        assert_eq!(node_glyph(Roles::HEAD | Roles::LOCAL_TIP, false), HEAD_NODE);
        assert_eq!(node_glyph(Roles::MERGE, false), MERGE_NODE);
        assert_eq!(node_glyph(Roles::TAG, false), NODE);
        assert_eq!(node_glyph(Roles::default(), false), PLAIN_NODE);
        assert_eq!(node_glyph(Roles::default(), true), FOLD_NODE);
        for glyph in [NODE, HEAD_NODE, MERGE_NODE, PLAIN_NODE, FOLD_NODE] {
            assert_eq!(glyph.width(), Some(1), "{glyph}");
        }
        let rows = layout_graph(vec![with_refs(
            node("h", &[]),
            &["HEAD -> refs/heads/main"],
        )]);
        let mut l = look(1, 30);
        l.role = Roles::HEAD;
        let first = commit_lines(&rows[0], &l, &[]).remove(0);
        assert!(text(&first).contains(HEAD_NODE), "{:?}", text(&first));
    }

    #[test]
    fn a_missing_parent_marks_the_boundary() {
        let rows = layout_graph(vec![node("b", &["outside"])]);
        let mut l = look(1, 30);
        l.boundary = true;
        let second = commit_lines(&rows[0], &l, &[]).remove(1);
        assert!(text(&second).contains(BOUNDARY));
    }

    /// The lanes of a merge, a fork and an octopus, with long CJK refs and
    /// subjects: at every dock width each row is exactly the width and no
    /// label cell falls inside the graph's columns.
    #[test]
    fn rows_fill_the_width_and_labels_never_touch_the_graph() {
        let mut head = with_refs(
            node("o", &["a", "b", "c"]),
            &[
                "HEAD -> refs/heads/功能/非常長的分支名稱-very-long",
                "refs/remotes/origin/main",
                "tag: refs/tags/v1.0🚀",
            ],
        );
        head.subject = "修正 sidebar 的寬度計算問題 🚀 e\u{301} and more words".into();
        let rows = layout_graph(vec![
            head,
            node("c", &["r"]),
            node("b", &["r"]),
            node("a", &["r"]),
            node("r", &[]),
        ]);
        let semantics = Semantics::analyze(&rows);
        for width in 7..=80 {
            let (lanes, room) = fit_lanes(width, semantics.lanes);
            for (i, row) in rows.iter().enumerate() {
                let state = RowState {
                    selected: i == 0,
                    near: (i == 1).then_some(1),
                    ..RowState::default()
                };
                let labels = if room < MIN_LABELS {
                    Vec::new()
                } else {
                    graphlabels::layout(
                        graphlabels::candidates(row, semantics.roles[i], state, &HashMap::new()),
                        room,
                    )
                };
                let mut l = look(lanes, width);
                l.role = semantics.roles[i];
                l.selected = i == 0;
                for line in commit_lines(row, &l, &labels) {
                    let t = text(&line);
                    assert_eq!(t.width(), width, "{width}: {t:?}");
                    // Between the graph and the label column: blank.
                    let gap: String = t
                        .chars()
                        .skip(GRAPH_LEFT + lanes * 2 - 1)
                        .take(LABEL_GAP)
                        .collect();
                    assert!(gap.trim().is_empty() || labels.is_empty(), "{width}: {t:?}");
                }
            }
        }
    }

    #[test]
    fn the_graph_sits_left_and_labels_follow_it() {
        let rows = layout_graph(vec![with_refs(node("a", &[]), &["refs/heads/main"])]);
        let labels = graphlabels::layout(
            graphlabels::candidates(
                &rows[0],
                Roles::LOCAL_TIP,
                RowState::default(),
                &HashMap::new(),
            ),
            20,
        );
        let first = text(&commit_lines(&rows[0], &look(1, 31), &labels).remove(0));
        assert_eq!(first.find('●'), Some(GRAPH_LEFT), "{first:?}");
        assert_eq!(first.trim_end(), " ●  main");
    }

    #[test]
    fn lanes_leave_label_room_and_narrow_docks_draw_the_graph_alone() {
        // Wide: every lane, labels after.
        assert_eq!(fit_lanes(40, 3), (3, 40 - label_x(3)));
        // Too many lanes: cut so the labels keep their room.
        let (lanes, room) = fit_lanes(30, 20);
        assert!(room >= MIN_LABEL_ROOM, "{lanes} {room}");
        assert!(lanes >= 3);
        // Very narrow: the graph alone.
        let (lanes, room) = fit_lanes(9, 4);
        assert!(lanes == 4 && room < MIN_LABELS, "{lanes} {room}");
        assert_eq!(fit_lanes(9, 1).0, 1);
    }

    #[test]
    fn the_inspector_keeps_its_height_whatever_the_commit() {
        let mut short = node("s", &[]);
        short.subject = "x".into();
        let mut long = with_refs(
            node("l", &[]),
            &["HEAD -> refs/heads/main", "refs/remotes/origin/main"],
        );
        long.subject = "Fix slow timeout handling on flaky networks and much more ".repeat(4);
        let rows = layout_graph(vec![short, long]);
        for rows_wanted in [2, 5] {
            for row in &rows {
                for stat in [StatLine::Unknown, StatLine::Loading] {
                    let lines = inspector_lines(row, rows_wanted, 18, 0, stat);
                    assert_eq!(lines.len(), rows_wanted);
                    assert!(lines.iter().all(|l| text(l).width() <= 18), "{lines:?}");
                }
            }
        }
        let stat = StatLine::Known(ShortStat {
            files: 3,
            insertions: 42,
            deletions: 18,
        });
        let lines = inspector_lines(&rows[1], 5, 40, 0, stat);
        assert_eq!(text(&lines[4]), "+42 −18 · 3 files changed");
        assert!(text(&lines[3]).starts_with("l000000"));
    }

    #[test]
    fn narrow_rows_show_one_ref_and_count_the_rest() {
        let refs: Vec<String> = vec![
            "origin/main".into(),
            "tag: v1".into(),
            "HEAD -> main".into(),
        ];
        let lane = LANES_DARK[0];
        let (spans, used) = ref_pills(&refs, 20, true, lane);
        let shown: String = spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(shown, "○  main +2");
        assert_eq!(used, shown.width());
        let (spans, used) = ref_pills(&refs, 40, false, lane);
        let shown: String = spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(shown, "○  main   origin/main   v1 ");
        assert_eq!(used, shown.width());
    }

    #[test]
    fn badges_use_the_lane_color_and_tags_are_gold() {
        let lane = LANES_DARK[2];
        let local = badge(RefKind::Local, "dev".into(), lane);
        assert_eq!(local[0].style.bg, Some(lane));
        assert_eq!(local[0].style.fg, Some(Color::Black));
        let remote = badge(RefKind::Remote, "origin/dev".into(), LANES_DARK[0]);
        assert_eq!(remote[0].style.fg, Some(Color::White));
        let tag = badge(RefKind::Tag, "v1".into(), lane);
        assert_eq!(tag[0].style.bg, Some(Color::Yellow));
        let head = badge(RefKind::Head, "main".into(), lane);
        assert_eq!(head[0].content, "○ ");
        assert_eq!(lane_color(12), lane_color(0));
    }

    fn loaded_view(commits: usize) -> GraphView {
        let mut nodes: Vec<CommitNode> = (0..commits)
            .map(|i| node(&format!("c{i:03}"), &[&format!("c{:03}", i + 1)]))
            .collect();
        if let Some(last) = nodes.last_mut() {
            last.parents.clear();
        }
        nodes[3].subject = "needle one".into();
        nodes[9].subject = "needle two".into();
        view_of(nodes)
    }

    fn view_of(nodes: Vec<CommitNode>) -> GraphView {
        let mut view = GraphView::empty(PathBuf::from("/nonexistent"));
        view.loaded_once = true;
        view.root = Some(PathBuf::from("/nonexistent"));
        view.set_rows(layout_graph(nodes));
        view
    }

    /// A history with a feature branch merged into main, a fork, a tag
    /// and plain runs in between:
    ///
    /// ```text
    /// h   HEAD main origin/main   merge of m3 and s4
    /// s4  feature/session
    /// s3 s2 s1                    plain
    /// m3 m2 m1                    plain
    /// f                           fork
    /// t3 t2                       plain
    /// t1  tag v0.8.2
    /// x3 x2 x1                    plain
    /// x0                          root
    /// ```
    fn branchy() -> Vec<CommitNode> {
        let mut h = with_refs(
            node("h", &["m3", "s4"]),
            &["HEAD -> refs/heads/main", "refs/remotes/origin/main"],
        );
        h.subject = "Merge branch 'feature/session'".into();
        let mut s4 = with_refs(node("s4", &["s3"]), &["refs/heads/feature/session"]);
        s4.subject = "fix: restore connection".into();
        let mut t1 = with_refs(node("t1", &["x3"]), &["tag: refs/tags/v0.8.2"]);
        t1.subject = "release 0.8.2".into();
        let mut nodes = vec![
            h,
            s4,
            node("s3", &["s2"]),
            node("s2", &["s1"]),
            node("s1", &["f"]),
            node("m3", &["m2"]),
            node("m2", &["m1"]),
            node("m1", &["f"]),
            node("f", &["t3"]),
            node("t3", &["t2"]),
            node("t2", &["t1"]),
            t1,
            node("x3", &["x2"]),
            node("x2", &["x1"]),
            node("x1", &["x0"]),
            node("x0", &[]),
        ];
        nodes[2].subject = "feat: add file watcher".into();
        nodes[3].subject = "refactor: session manager".into();
        nodes[5].subject = "修正 重新連線 🚀".into();
        nodes
    }

    fn render_at(view: &mut GraphView, w: u16, h: u16) -> Vec<String> {
        let backend = ratatui::backend::TestBackend::new(w, h);
        let mut terminal = ratatui::Terminal::new(backend).expect("terminal");
        terminal
            .draw(|frame| view.draw(frame, frame.area()))
            .expect("draw");
        let buffer = terminal.backend().buffer().clone();
        (0..h)
            .map(|y| {
                let mut line = String::new();
                let mut skip = 0;
                for x in 0..w {
                    if skip > 0 {
                        skip -= 1;
                        continue;
                    }
                    let symbol = buffer[(x, y)].symbol();
                    skip = symbol.width().saturating_sub(1);
                    line.push_str(symbol);
                }
                line.trim_end().to_string()
            })
            .collect()
    }

    fn render(view: &mut GraphView) {
        render_at(view, 32, 24);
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

    fn hash(view: &GraphView) -> String {
        view.rows[view.selected].commit.hash[..2].to_string()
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

    #[test]
    fn the_default_view_labels_structure_not_every_subject() {
        let mut view = view_of(branchy());
        view.select(8); // f, the fork
        let screen = render_at(&mut view, 40, 40).join("\n");
        assert!(screen.contains("HEAD main"), "{screen}");
        assert!(screen.contains("feature/session"), "{screen}");
        assert!(screen.contains("◇ v0.8.2"), "{screen}");
        // The cursor's subject and its neighbors; far plain commits are bare.
        assert!(screen.contains("subject f"), "{screen}");
        assert!(screen.contains("⎇"), "{screen}");
        assert!(screen.contains("subject m1"), "{screen}");
        assert!(!screen.contains("subject x2"), "{screen}");
        assert!(!screen.contains("feat: add file watcher"), "{screen}");
    }

    #[test]
    fn moving_the_cursor_never_shifts_the_graph() {
        let mut view = view_of(branchy());
        let graph_columns = |screen: &[String]| -> Vec<String> {
            screen
                .iter()
                .map(|l| {
                    l.chars()
                        .take(GRAPH_LEFT + 2 * view_lanes() - 1)
                        .map(|c| {
                            if is_node(c) || "◆•◉⋮".contains(c) {
                                '●'
                            } else {
                                c
                            }
                        })
                        .collect()
                })
                .collect()
        };
        fn view_lanes() -> usize {
            2
        }
        let before = render_at(&mut view, 40, 40);
        let list = usize::from(view.list.y)..usize::from(view.list.bottom());
        for _ in 0..6 {
            view.on_key(key(KeyCode::Down));
            let after = render_at(&mut view, 40, 40);
            assert_eq!(
                graph_columns(&before[list.clone()]),
                graph_columns(&after[list.clone()])
            );
            assert_eq!(
                usize::from(view.list.bottom()),
                list.end,
                "the inspector kept its height"
            );
        }
    }

    #[test]
    fn view_modes_keep_the_selection_and_overview_folds_plain_runs() {
        let mut view = view_of(branchy());
        view.select(6); // m2, plain
        let held = hash(&view);
        view.on_key(key(KeyCode::Char('v')));
        assert_eq!(view.mode, ViewMode::Detailed);
        assert_eq!(hash(&view), held);
        let detailed = render_at(&mut view, 40, 40).join("\n");
        assert!(detailed.contains("feat: add file watcher"), "{detailed}");
        view.on_key(key(KeyCode::Char('v')));
        assert_eq!(view.mode, ViewMode::Overview);
        // The selected plain commit stays visible, splitting its run.
        assert_eq!(hash(&view), held);
        assert!(!view.on_fold);
        let overview = render_at(&mut view, 40, 40).join("\n");
        assert!(overview.contains("3 commits"), "{overview}");
        assert!(overview.contains("2 commits"), "{overview}");
        view.on_key(key(KeyCode::Char('v')));
        assert_eq!(view.mode, ViewMode::Semantic);
        assert_eq!(hash(&view), held);
        assert_eq!(view.entries.len(), view.rows.len());
    }

    #[test]
    fn z_opens_and_closes_a_fold_and_unfolding_restores_the_order() {
        let mut view = view_of(branchy());
        view.set_mode(ViewMode::Overview);
        let folded = view.entries.len();
        assert!(folded < view.rows.len());
        // s3 s2 s1 fold right below the branch tip.
        view.select(0);
        view.on_key(key(KeyCode::Down));
        view.on_key(key(KeyCode::Down));
        assert!(view.on_fold, "{:?}", view.entries);
        view.on_key(key(KeyCode::Char('z')));
        assert!(!view.on_fold);
        assert_eq!(hash(&view), "s3");
        assert_eq!(view.entries.len(), folded + 2);
        view.on_key(key(KeyCode::Char('z')));
        assert!(view.on_fold);
        assert_eq!(view.entries.len(), folded);
        // Every fold opened: the full history, in order.
        for chain in 0..view.semantics.chains.len() {
            let start = view.semantics.chains[chain][0];
            view.opened.insert(view.rows[start].commit.hash.clone());
        }
        view.rebuild_entries();
        let order: Vec<usize> = view.entries.iter().map(Entry::row).collect();
        assert_eq!(order, (0..view.rows.len()).collect::<Vec<_>>());
    }

    #[test]
    fn a_search_match_inside_a_fold_shows_through_it() {
        let mut view = view_of(branchy());
        view.set_mode(ViewMode::Overview);
        view.on_key(key(KeyCode::Char('/')));
        for c in "watcher".chars() {
            view.on_key(key(KeyCode::Char(c)));
        }
        view.on_key(key(KeyCode::Enter));
        assert_eq!(hash(&view), "s3");
        assert!(!view.on_fold);
        let screen = render_at(&mut view, 40, 40).join("\n");
        assert!(screen.contains("feat: add file watcher"), "{screen}");
        assert!(screen.contains("2 commits"), "{screen}");
    }

    #[test]
    fn structural_keys_and_h_jump_between_nodes_that_matter() {
        let mut view = view_of(branchy());
        view.on_key(key(KeyCode::Char('G')));
        assert_eq!(hash(&view), "x0");
        view.on_key(KeyEvent::new(KeyCode::Up, KeyModifiers::SHIFT));
        assert_eq!(hash(&view), "t1");
        view.on_key(key(KeyCode::Char('{')));
        assert_eq!(hash(&view), "f0");
        view.on_key(key(KeyCode::Char('}')));
        assert_eq!(hash(&view), "t1");
        view.on_key(key(KeyCode::Char('H')));
        assert_eq!(hash(&view), "h0");
    }

    #[test]
    fn a_refresh_keeps_the_selection_by_hash_or_stays_in_place() {
        let mut view = view_of(branchy());
        view.select(8);
        let mut nodes = branchy();
        nodes.insert(0, node("n", &["h"]));
        view.set_rows(layout_graph(nodes));
        assert_eq!(hash(&view), "f0");
        assert_eq!(view.selected, 9);
        // f disappears: the cursor stays at its place.
        let nodes: Vec<CommitNode> = branchy()
            .into_iter()
            .filter(|n| !n.hash.starts_with('f'))
            .collect();
        view.set_rows(layout_graph(nodes));
        assert_eq!(view.selected, 9);
        // An empty repository.
        view.set_rows(Vec::new());
        let screen = render_at(&mut view, 40, 20).join("\n");
        assert!(screen.contains("no commits yet"), "{screen}");
    }

    #[test]
    fn a_very_narrow_dock_draws_the_graph_with_a_visible_selection() {
        let mut view = view_of(branchy());
        view.select(1);
        for width in [8u16, 10, 12, 16] {
            let screen = render_at(&mut view, width, 24);
            assert!(
                screen.iter().all(|l| l.width() <= usize::from(width)),
                "{screen:?}"
            );
        }
        let backend = ratatui::backend::TestBackend::new(10, 24);
        let mut terminal = ratatui::Terminal::new(backend).expect("terminal");
        terminal.draw(|f| view.draw(f, f.area())).expect("draw");
        let buffer = terminal.backend().buffer();
        let list = view.list;
        let bg = |y: u16| buffer[(4u16, y)].bg;
        let selected_y = view
            .drawn
            .iter()
            .find(|d| d.2 == view.selected_entry())
            .expect("drawn")
            .0;
        let other_y = view
            .drawn
            .iter()
            .find(|d| d.2 != view.selected_entry())
            .expect("drawn")
            .0;
        assert!(selected_y >= list.y);
        assert_ne!(
            bg(selected_y),
            bg(other_y),
            "the selected row is lit even without labels"
        );
    }

    #[test]
    fn the_label_column_holds_while_the_cursor_moves_within_a_page() {
        let mut view = view_of(branchy());
        let label_column = |screen: &[String]| screen[1].find("HEAD");
        let first = render_at(&mut view, 40, 40);
        for _ in 0..5 {
            view.on_key(key(KeyCode::Down));
            assert_eq!(
                label_column(&render_at(&mut view, 40, 40)),
                label_column(&first)
            );
        }
    }

    #[test]
    fn overview_loads_more_history_only_when_the_cursor_reaches_its_end() {
        let mut view = view_of(branchy());
        view.limit = view.rows.len();
        view.set_mode(ViewMode::Overview);
        render_at(&mut view, 40, 40);
        assert!(view.entries.len() * 2 < 38, "everything fits on one page");
        assert!(
            !view.wants_more(),
            "a short overview does not page by itself"
        );
        view.on_key(key(KeyCode::Char('G')));
        assert!(view.wants_more());
    }

    #[test]
    fn clearing_a_search_folds_its_matches_but_keeps_the_cursor() {
        let mut view = view_of(branchy());
        view.set_mode(ViewMode::Overview);
        let folded = view.entries.len();
        view.on_key(key(KeyCode::Char('/')));
        for c in "subject".chars() {
            view.on_key(key(KeyCode::Char(c)));
        }
        assert!(view.entries.len() > folded);
        let held = hash(&view);
        view.on_key(key(KeyCode::Esc));
        assert_eq!(hash(&view), held);
        assert!(!view.on_fold);
        assert!(
            view.entries.len() < view.rows.len(),
            "the other matches fold again"
        );
    }

    #[test]
    fn landing_on_a_fold_closes_the_commit_details() {
        let mut view = view_of(branchy());
        view.set_mode(ViewMode::Overview);
        view.select(1);
        view.on_key(key(KeyCode::Enter));
        assert!(view.expanded.is_some());
        view.on_key(key(KeyCode::Down));
        assert!(view.on_fold);
        assert!(view.expanded.is_none());
    }

    /// Terminal snapshots of the three modes (run with `--nocapture`).
    #[test]
    fn snapshots_of_the_three_modes() {
        let mut view = view_of(branchy());
        view.divergence.insert(
            "main".into(),
            Divergence {
                ahead: 2,
                behind: 0,
            },
        );
        view.select(3);
        for mode in [ViewMode::Overview, ViewMode::Semantic, ViewMode::Detailed] {
            view.set_mode(mode);
            let screen = render_at(&mut view, 36, 40);
            println!("── {} ──\n{}\n", mode.name(), screen.join("\n"));
            assert!(screen.iter().all(|l| l.width() <= 36));
            assert!(screen[0].contains(mode.name()), "{}", screen[0]);
        }
    }

    /// The three modes over a real repository: `GRAPH_REPO=<path> cargo test
    /// real_repository -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn real_repository_snapshots() {
        let Some(dir) = std::env::var_os("GRAPH_REPO") else {
            return;
        };
        let root = gitgraph::repo_root(Path::new(&dir)).expect("repo");
        let mut view = GraphView::empty(root.clone());
        view.loaded_once = true;
        view.root = Some(root.clone());
        view.divergence = gitgraph::divergence(&root);
        view.set_rows(gitgraph::load(&root, &BranchFilter::All, PAGE_COMMITS).expect("log"));
        view.select(4);
        for mode in [ViewMode::Overview, ViewMode::Semantic, ViewMode::Detailed] {
            view.set_mode(mode);
            println!(
                "── {} ──\n{}\n",
                mode.name(),
                render_at(&mut view, 40, 34).join("\n")
            );
        }
    }

    /// Draw-plus-step cost over a large branching history (`--ignored
    /// --nocapture`); the same harness runs on the old graph for comparison.
    #[test]
    #[ignore]
    fn perf_draw_and_step() {
        for n in [500usize, 2000] {
            let nodes: Vec<CommitNode> = (0..n)
                .map(|i| {
                    let mut parents = vec![format!("p{:05}", i + 1)];
                    if i % 12 == 0 && i + 3 < n {
                        parents.push(format!("p{:05}", i + 3));
                    }
                    if i + 1 >= n {
                        parents.clear();
                    }
                    let refs = match i {
                        0 => vec!["HEAD -> refs/heads/main".to_string()],
                        i if i % 50 == 0 => vec![format!("tag: refs/tags/v{i}")],
                        i if i % 40 == 0 => vec![format!("refs/heads/b{i}")],
                        _ => Vec::new(),
                    };
                    CommitNode {
                        hash: format!("p{i:05}"),
                        parents,
                        refs,
                        subject: format!("commit number {i} with some words"),
                        author: "A".into(),
                        timestamp: 0,
                    }
                })
                .collect();
            let loaded = Instant::now();
            let mut view = view_of(nodes);
            println!("rows={n} load+analyze={:?}", loaded.elapsed());
            for mode in [ViewMode::Semantic, ViewMode::Overview, ViewMode::Detailed] {
                let switched = Instant::now();
                view.set_mode(mode);
                let switch = switched.elapsed();
                view.select(0);
                let backend = ratatui::backend::TestBackend::new(40, 50);
                let mut terminal = ratatui::Terminal::new(backend).expect("terminal");
                let steps = 400;
                let start = Instant::now();
                for _ in 0..steps {
                    view.on_key(key(KeyCode::Down));
                    terminal.draw(|f| view.draw(f, f.area())).expect("draw");
                }
                let per = start.elapsed() / steps;
                println!(
                    "rows={n} {} switch={switch:?} step+draw={per:?}",
                    mode.name()
                );
            }
        }
    }
}

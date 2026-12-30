//! TUI state and rendering: a VS Code Explorer-style tree with disclosure arrows,
//! nested indentation, per-file-type icons, and a VS Code-like hide/show command
//! (`b`) when the user wants the columns back.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use globset::{Glob, GlobSet, GlobSetBuilder};
use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, List, ListItem, Paragraph};
use regex::{Regex, RegexBuilder};
use unicode_width::UnicodeWidthChar;

use herdr_sidebar::actions::{self, MenuAction, MenuEntry};
use herdr_sidebar::branch_ui::{BranchPicker, FooterZones, PickerAction, draw_git_footer};
use herdr_sidebar::git::{Git, Status, SyncTarget};
use herdr_sidebar::gitconfirm;
use herdr_sidebar::gitdeco::{Decorations, RepoStatus};
use herdr_sidebar::icons::{IconTheme, icon};
use herdr_sidebar::state::{self as sidebar, View};
use herdr_sidebar::tree::{Row, Tree};
use herdr_sidebar::ui::{
    LETTER_HOTKEYS_NOTICE, SETTINGS_KEY, TitleAction, activity_button_style, activity_icons,
    chrome_button_style, draw_activity_caps, draw_scrollbar, fit_menu_hint, gear_icon, hits,
    hits_activity_button, hits_collapse_button, hover_style, icon_style as ui_icon_style,
    ignore_letter_hotkey, input_tail, keep_visible_scroll, palette, selection_style,
    set_color_theme, status_color, title_action_icon, title_action_spans, title_actions_visible,
    title_actions_width, truncate_to, wrap_footer_message, wrap_hints,
};

use herdr_sidebar::state::Exit;

mod menu;
mod pane_ctl;
mod render;
mod search;
mod settings;
mod tools;
mod usage;

use pane_ctl::PaneCtl;

const MY_VIEW: View = View::Explorer;

/// How often the git status decorations are re-read while the view is idle
/// (issue #19's "live update"). Two cheap `git status` calls per repo; the
/// explorer's own poll is 500ms, so this throttles them down to a quarter of
/// that.
const DECO_REFRESH: std::time::Duration = std::time::Duration::from_secs(2);
const TREE_SYNC_EVERY: std::time::Duration = std::time::Duration::from_millis(250);

struct RepoDecorationRefresh {
    root: PathBuf,
    status: Status,
    ignored: Option<Vec<String>>,
    ignored_attempted: bool,
    ignored_degraded: bool,
}

struct DecorationRefresh {
    repos: Vec<RepoDecorationRefresh>,
}

fn ignored_scan_due(backoff_until: Option<std::time::Instant>, now: std::time::Instant) -> bool {
    backoff_until.is_none_or(|until| now >= until)
}

/// Where the tree body was drawn last frame, for mouse hit-testing.
#[derive(Clone, Copy, Default)]
struct BodyGeom {
    top: u16,
    height: u16,
    /// Scroll offset of the list at draw time.
    offset: usize,
}

/// What a prompt's input will be used for on Enter.
enum PromptKind {
    NewFile(PathBuf),
    NewFolder(PathBuf),
    Rename(PathBuf),
    /// Re-root the whole sidebar at a typed path (absolute, relative to the
    /// current root, or ~-prefixed).
    ChangeFolder,
    CustomEditor,
    /// `/`: find files / folders by name across the whole project.
    Find,
    /// `a`: a file, or a folder when the name ends in `/`.
    NewEntry(PathBuf),
}

/// The last `/` find: its matches stay highlighted in the tree (and `n` / `N`
/// step through them) until Esc clears it.
struct FindState {
    query: String,
    matches: std::collections::HashSet<PathBuf>,
}

/// Cap on `/` results: each match's folders get expanded so it shows in the
/// tree, and thousands of expansions would bury the tree.
const FIND_LIMIT: usize = 200;

/// A modal layered over the tree: the context menu, a name prompt, or a
/// delete confirmation. While one is open it owns keyboard and mouse input.
enum Overlay {
    /// The Source Control activity: the commit graph.
    GitGraph(Box<super::graph_view::GraphView>),
    BranchPicker(BranchPicker),
    Menu {
        /// Click position the popup anchors to.
        x: u16,
        y: u16,
        /// Target path + is_dir; `None` targets the workspace root.
        target: Option<(PathBuf, bool)>,
        entries: Vec<MenuEntry>,
        selected: usize,
        /// Rendered rect from the last draw, for click hit-testing.
        rect: Rect,
    },
    Prompt {
        title: String,
        input: String,
        kind: PromptKind,
    },
    ConfirmDelete {
        path: PathBuf,
        is_dir: bool,
    },
    /// The opt-in y/N before the Git footer's Sync (`confirm_git_ops`).
    ConfirmSync {
        target: SyncTarget,
        prompt: String,
    },
    /// The ⚙ settings modal: mouse-toggleable panel settings.
    Settings {
        selected: usize,
        rect: Rect,
        scroll: usize,
    },
    /// The Usage view (`1`): subscription limits of the coding agents. Like
    /// Search it replaces the tree rather than floating over it.
    Usage,
    /// The Tools view (`5`): the shared mise tools on every machine. It
    /// replaces the tree like Usage does.
    Tools,
    QuickOpen {
        query: String,
        files: std::sync::Arc<Vec<QuickFile>>,
        matches: Vec<usize>,
        selected: usize,
        truncated: bool,
        loading: bool,
    },
    ContentSearch {
        query: String,
        replace: String,
        include: String,
        exclude: String,
        hits: std::sync::Arc<Vec<ContentHit>>,
        selected: usize,
        truncated: bool,
        loading: bool,
        searched: bool,
        details_expanded: bool,
        focus: SearchFocus,
        options: SearchOptions,
        error: Option<String>,
        dirty_since: Option<std::time::Instant>,
    },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct SearchOptions {
    match_case: bool,
    whole_word: bool,
    regex: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum SearchFocus {
    #[default]
    Query,
    Replace,
    Include,
    Exclude,
    Results,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct QuickFile {
    path: PathBuf,
    label: String,
    label_lower: String,
}

struct QuickIndex {
    root: PathBuf,
    show_hidden: bool,
    files: std::sync::Arc<Vec<QuickFile>>,
    truncated: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ContentHit {
    path: PathBuf,
    label: String,
    line: usize,
    context: String,
    matches: Vec<(usize, usize)>,
}

struct ContentSearchResult {
    root: PathBuf,
    show_hidden: bool,
    query: String,
    include: String,
    exclude: String,
    options: SearchOptions,
    hits: std::sync::Arc<Vec<ContentHit>>,
    truncated: bool,
    error: Option<String>,
}

/// One row of the Settings modal.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Setting {
    Version,
    Update,
    UnifiedSidebar,
    DockRight,
    SidebarWidth,
    AutoHideBelow,
    IconTheme,
    ColorTheme,
    SyntaxTheme,
    PreviewPlacement,
    CustomEditorCommand,
    CustomEditorClick,
    AutoOpen,
    CloseLonelyTab,
    StrictToggle,
    SyncView,
    FocusOnOpen,
    FollowCwd,
    HiddenFiles,
    Hotkeys,
    LetterHotkeys,
    GitDecorations,
    GitFooter,
    ConfirmGitOps,
    Folder,
}

/// (setting, label, current value, enabled) — disabled rows render dimmed and
/// don't toggle.
type SettingRow = (Setting, &'static str, String, bool);

pub struct App {
    tree: Tree,
    rows: Vec<Row>,
    /// The user's explicit selection — `None` until they pick something
    /// (no row is highlighted by default; hover stays subtle).
    selected: Option<usize>,
    /// View scroll offset in rows, independent of the selection: the wheel
    /// moves this alone.
    scroll: usize,
    /// Bring the selection into view on the next draw (keyboard nav only).
    snap: bool,
    theme: IconTheme,
    pane_ctl: Option<PaneCtl>,
    /// Pane size from the last draw; sizing decisions and PageUp/PageDown
    /// strides are based on what was actually rendered.
    last_width: u16,
    /// Whole tab area width from the last layout snapshot. A divider drag
    /// changes only this pane; surrounding terminal chrome changes this too.
    last_layout_width: Option<i64>,
    /// Auto-hide in narrow tabs (⚙ Settings); disarmed while the user keeps
    /// a sidebar they opened in an already-narrow tab.
    auto_hide: herdr_sidebar::autohide::Latch,
    last_height: u16,
    page: usize,
    /// Row index under the mouse cursor, for the hover highlight.
    hovered: Option<usize>,
    body: BodyGeom,
    overlay: Option<Overlay>,
    /// A search overlay parked under a modal (Settings / branch picker) opened
    /// from the Search view, restored with its query when the modal closes so
    /// the panel doesn't silently drop back to the tree.
    suspended_search: Option<Overlay>,
    /// Transient status/error line shown in the footer until the next action.
    notice: Option<String>,
    /// Active `/` find, highlighted until Esc.
    find: Option<FindState>,
    /// The view this sidebar showed at the last check, to tell a switch the
    /// user made here (published to every sidebar) from one to follow.
    last_activity: sidebar::Activity,
    /// The Usage view's last answer and when it arrived, the fetch in flight,
    /// and the view's scroll offset.
    usage: Option<(Vec<herdr_sidebar::usage::Provider>, std::time::Instant)>,
    usage_rx: Option<std::sync::mpsc::Receiver<Vec<herdr_sidebar::usage::Provider>>>,
    usage_scroll: usize,
    system_monitor: herdr_sidebar::system_metrics::Monitor,
    /// Folded Usage cards (by service name), the card the keyboard is on,
    /// and from the last draw: each card's header line and the view's area,
    /// for clicks. Folding is remembered on disk for every sidebar.
    usage_folded: std::collections::HashSet<String>,
    usage_cursor: usize,
    usage_headers: Vec<(usize, String)>,
    usage_area: Rect,
    /// Bring the keyboard's card into view on the next draw.
    usage_snap: bool,
    /// The Tools view's reading, cursor and background work.
    tools_view: tools::ToolsView,
    /// The header's path: `<repo>/<path inside it>` in a git project, else
    /// the `~`-abbreviated path. Set per root, so a followed `cd` (which
    /// re-roots through `App::new`) updates it.
    header_path: String,
    /// Running "Open in Browser" servers by the folder they serve, as their
    /// `http://host:port/<token>` base, so further documents there reuse one.
    site_servers: HashMap<PathBuf, String>,
    /// The selected / hovered row and when it became so: a name too long for
    /// its row scrolls (marquee) from that moment. `marquee_live` is set while
    /// one is scrolling, so the event loop redraws often enough to animate.
    marquee_selected: Option<(PathBuf, std::time::Instant)>,
    marquee_hovered: Option<(PathBuf, std::time::Instant)>,
    marquee_live: bool,
    /// mtime of the upload server's stamp when last seen; a newer one means
    /// a file just arrived, so the tree is re-read.
    upload_seen: Option<std::time::SystemTime>,
    /// First key of a vim pair (`dd`, `yy`) waiting for its second.
    pending_key: Option<char>,
    /// `yy`'s register: what `p` pastes a copy of.
    yanked: Option<PathBuf>,
    // Merged-sidebar state.
    sidebar_state: sidebar::State,
    other_exe: Option<std::path::PathBuf>,
    activity: ActivityZones,
    /// The ⚙ button's rect from the last draw (activity bar in unified mode,
    /// header row otherwise).
    gear: Rect,
    /// The hover title-bar buttons' click zones from the last draw (empty
    /// while they are hidden).
    title_zones: Vec<(Rect, TitleAction)>,
    /// When the mouse last moved/clicked/scrolled over this pane — the hover
    /// approximation that shows the title-bar buttons (see
    /// [`herdr_sidebar::ui::TITLE_ACTIONS_LINGER`]).
    last_mouse: Option<std::time::Instant>,
    /// Last known mouse position, for the button hover highlight.
    mouse_pos: Option<(u16, u16)>,
    /// Last left-click (row index, when) for double-click detection.
    last_click: Option<(usize, std::time::Instant)>,
    /// Where the most recent preview landed, with its document key — so a
    /// double click pins that exact tab instead of re-opening it.
    last_preview: Option<(String, herdr_sidebar::viewer::PreviewTarget)>,
    /// Last heartbeat stamp, throttling the token refresh.
    last_beat: std::time::Instant,
    /// Result of the background native folder picker (None = cancelled).
    picking: Option<std::sync::mpsc::Receiver<Option<PathBuf>>>,
    sidebar_activity: std::rc::Rc<std::cell::RefCell<herdr_sidebar::focus::SidebarActivity>>,
    /// Every repository the tree can see — the containing one plus child
    /// repos, exactly the set the Source Control view shows.
    repos: Vec<Git>,
    /// Git status decorations for the visible rows (issue #19).
    deco: Decorations,
    /// Last decoration refresh, throttling the git polling.
    last_deco: std::time::Instant,
    /// Last shared tree-state read. Input bursts may call `tick` rapidly;
    /// synchronization should not turn every keypress into disk I/O.
    last_tree_sync: std::time::Instant,
    /// One background decoration refresh. Keeping at most one receiver avoids
    /// multiplying git processes when a slow repository overlaps the timer.
    deco_rx: Option<std::sync::mpsc::Receiver<DecorationRefresh>>,
    /// Status for the containing repository, populated by the same bounded
    /// background refresh that drives decorations.
    git_footer_status: Option<Status>,
    git_footer_zones: FooterZones,
    git_syncing: Option<std::sync::mpsc::Receiver<Result<String, String>>>,
    ignored_cache: HashMap<PathBuf, Vec<String>>,
    /// A failed/busy ignored-file scan is optional decoration data, not a
    /// reason to hammer an enormous repository again every two seconds.
    deco_backoff_until: HashMap<PathBuf, std::time::Instant>,
    quick_index: Option<QuickIndex>,
    quick_index_rx: Option<std::sync::mpsc::Receiver<QuickIndex>>,
    content_search_rx: Option<std::sync::mpsc::Receiver<ContentSearchResult>>,
    search_zones: SearchZones,
    search_result_rows: Vec<(Rect, usize)>,
    search_scroll: usize,
    search_snap: bool,
    pending_unified_width: Option<herdr_sidebar::ensure::PendingUnifiedClose>,
}

/// How long two clicks on the same row still count as a double click.
const DOUBLE_CLICK: std::time::Duration = std::time::Duration::from_millis(450);

/// Activity-bar click zones from the last draw: the bar's row and the column
/// ranges of the explorer / source-control icons.
#[derive(Clone, Copy)]
struct ActivityZones {
    row: u16,
    explorer: (u16, u16),
    search: (u16, u16),
    source_control: (u16, u16),
    usage: (u16, u16),
    tools: (u16, u16),
}

impl Default for ActivityZones {
    fn default() -> Self {
        // row = MAX: nothing hit-tests true before the first draw.
        Self {
            row: u16::MAX,
            explorer: (0, 0),
            search: (0, 0),
            source_control: (0, 0),
            usage: (0, 0),
            tools: (0, 0),
        }
    }
}

#[derive(Clone, Copy, Default)]
struct SearchZones {
    query: Rect,
    replace: Rect,
    include: Rect,
    exclude: Rect,
    match_case: Rect,
    whole_word: Rect,
    regex: Rect,
    refresh: Rect,
    clear: Rect,
    details: Rect,
}

impl App {
    pub fn new(
        root: PathBuf,
        sidebar_activity: std::rc::Rc<std::cell::RefCell<herdr_sidebar::focus::SidebarActivity>>,
    ) -> Self {
        let header = header_path(&root);
        let mut tree = Tree::new(root);
        // Mirror the tree the user was already looking at. Idle ticks keep
        // same-root sidebars synchronized after startup too.
        let saved = sidebar::load_tree_state(&tree.root_path());
        tree.set_expanded(saved.expanded);
        let rows = tree.rows();
        let restored_selection = saved
            .selected
            .and_then(|want| rows.iter().position(|r| r.path == want));
        let theme = IconTheme::resolve(
            std::env::var("HERDR_SIDEBAR_ICONS")
                .or_else(|_| std::env::var("HERDR_AA_FILETREE_ICONS"))
                .ok()
                .as_deref(),
            sidebar::load_state().icons,
        );
        let pane_ctl = PaneCtl::from_env();
        let last_layout_width = pane_ctl.as_ref().and_then(PaneCtl::layout_width);
        // The other view ships in this same binary — always available.
        let other_exe = std::env::current_exe().ok();
        let sidebar_state = sidebar::load_state();
        set_color_theme(sidebar_state.color_theme);
        let repos = if sidebar_state.git_deco || sidebar_state.show_git_footer {
            Git::discover_all(&tree.root_path())
        } else {
            Vec::new()
        };
        let mut app = Self {
            tree,
            rows,
            selected: restored_selection,
            scroll: 0,
            snap: restored_selection.is_some(),
            theme,
            pane_ctl,
            last_width: sidebar_state.sidebar_width,
            last_layout_width,
            auto_hide: herdr_sidebar::autohide::Latch::new(
                sidebar_state.auto_hide_below,
                last_layout_width,
            ),
            last_height: 24,
            page: 20,
            hovered: None,
            body: BodyGeom::default(),
            overlay: None,
            suspended_search: None,
            notice: None,
            find: None,
            last_activity: sidebar::Activity::Explorer,
            usage: None,
            usage_rx: None,
            usage_scroll: 0,
            system_monitor: herdr_sidebar::system_metrics::Monitor::default(),
            usage_folded: load_usage_folded(),
            usage_cursor: 0,
            usage_headers: Vec::new(),
            usage_area: Rect::default(),
            usage_snap: false,
            tools_view: tools::ToolsView::default(),
            header_path: header,
            site_servers: HashMap::new(),
            marquee_selected: None,
            marquee_hovered: None,
            marquee_live: false,
            upload_seen: std::fs::metadata(herdr_sidebar::upload::stamp_path())
                .and_then(|m| m.modified())
                .ok(),
            pending_key: None,
            yanked: None,
            sidebar_state,
            other_exe,
            activity: ActivityZones::default(),
            gear: Rect::default(),
            title_zones: Vec::new(),
            last_mouse: None,
            mouse_pos: None,
            last_click: None,
            last_preview: None,
            last_beat: std::time::Instant::now(),
            picking: None,
            sidebar_activity,
            repos,
            deco: Decorations::empty(),
            // Overwritten when the first background refresh is queued below.
            last_deco: std::time::Instant::now(),
            last_tree_sync: std::time::Instant::now(),
            deco_rx: None,
            git_footer_status: None,
            git_footer_zones: FooterZones::default(),
            git_syncing: None,
            ignored_cache: HashMap::new(),
            deco_backoff_until: HashMap::new(),
            quick_index: None,
            quick_index_rx: None,
            content_search_rx: None,
            search_zones: SearchZones::default(),
            search_result_rows: Vec::new(),
            search_scroll: 0,
            search_snap: false,
            pending_unified_width: None,
        };
        app.apply_identity();
        app.request_decorations(true);
        app
    }

    pub fn root_path(&self) -> PathBuf {
        self.tree.root_path()
    }

    /// Idle work: keep the git decorations current so changes made outside
    /// the sidebar (an agent editing files, a commit in another pane) show up
    /// on their own. Self-throttling, so the event loop may call it freely.
    pub fn tick(&mut self) {
        self.sync_shared_tree();
        self.collect_quick_index();
        self.collect_usage();
        self.collect_tools();
        let root = self.tree.root_path();
        if let Some(Overlay::GitGraph(graph)) = &mut self.overlay {
            graph.set_dir(&root);
            graph.tick();
        }
        self.system_monitor.tick(
            matches!(self.overlay, Some(Overlay::Usage)),
            std::time::Instant::now(),
        );
        self.collect_uploads();
        self.collect_content_search();
        self.collect_git_sync();
        self.start_content_search_if_due();
        self.collect_decorations();
        if self.last_deco.elapsed() < DECO_REFRESH {
            return;
        }
        self.request_decorations(false);
    }

    /// A too-long selected / hovered name is scrolling: redraw at animation
    /// pace until it stops.
    pub fn marquee_live(&self) -> bool {
        self.marquee_live
    }

    pub fn is_syncing(&self) -> bool {
        self.git_syncing.is_some()
    }

    /// A separated Source Control pane can change this shared setting while
    /// the Explorer keeps running. Re-read just this field so the tree reacts
    /// without adopting unrelated process-local mode changes.
    fn current_activity(&self) -> sidebar::Activity {
        match self.overlay {
            None => sidebar::Activity::Explorer,
            Some(Overlay::ContentSearch { .. }) => sidebar::Activity::Search,
            Some(Overlay::Usage) => sidebar::Activity::Usage,
            Some(Overlay::Tools) => sidebar::Activity::Tools,
            Some(Overlay::GitGraph(_)) => sidebar::Activity::SourceControl,
            // A modal (menu, prompt, settings…) sits over whatever view was
            // showing; it is not a view switch of its own.
            Some(_) => self.last_activity,
        }
    }

    /// ⚙ "Same view everywhere": publish a view the user picked here, or
    /// follow one picked in another sidebar. Waits while a prompt, menu or
    /// confirmation is open here, so nothing is yanked mid-edit.
    pub fn sync_activity(&mut self) -> Option<Exit> {
        if !self.merged() {
            return None;
        }
        let mine = self.current_activity();
        if mine != self.last_activity {
            self.last_activity = mine;
            self.sidebar_state = sidebar::update_state(|state| state.set_activity(mine));
            return None;
        }
        let shared = sidebar::load_state();
        let shared_activity = shared.activity();
        if !shared.sync_view || shared_activity == mine {
            return None;
        }
        if herdr_sidebar::host::is_dock() && shared_activity == sidebar::Activity::Search {
            return None;
        }
        if !matches!(
            self.overlay,
            None | Some(
                Overlay::ContentSearch { .. }
                    | Overlay::Usage
                    | Overlay::Tools
                    | Overlay::GitGraph(_)
            )
        ) {
            return None;
        }
        match shared_activity {
            sidebar::Activity::Explorer => self.overlay = None,
            sidebar::Activity::Usage => self.open_usage(),
            sidebar::Activity::Tools => self.open_tools(),
            sidebar::Activity::Search => self.open_content_search(false),
            sidebar::Activity::SourceControl => self.open_git_graph(),
        }
        self.last_activity = self.current_activity();
        None
    }

    pub fn sync_shared_settings(&mut self) {
        let shared = sidebar::load_state();
        self.sync_follow_setting(shared.follow_cwd);
        self.sidebar_state.dock_right = shared.dock_right;
        self.sidebar_state.strict_toggle = shared.strict_toggle;
        self.sidebar_state.sync_view = shared.sync_view;
        self.sidebar_state.focus_on_open = shared.focus_on_open;
        self.sidebar_state.custom_editor_on_click = shared.custom_editor_on_click;
        self.sidebar_state.auto_hide_below = shared.auto_hide_below;
        self.sidebar_state.confirm_git_ops = shared.confirm_git_ops;
        self.sidebar_state.close_lonely_tab = shared.close_lonely_tab;
        self.sidebar_state.letter_hotkeys = shared.letter_hotkeys;
        let old_git_footer = self.sidebar_state.show_git_footer;
        self.sidebar_state.show_git_footer = shared.show_git_footer;
        self.sidebar_state.syntax_dark = shared.syntax_dark;
        self.sidebar_state.syntax_light = shared.syntax_light;
        if shared.color_theme != self.sidebar_state.color_theme {
            self.sidebar_state.color_theme = shared.color_theme;
            set_color_theme(shared.color_theme);
        }
        if shared.sidebar_width != self.sidebar_state.sidebar_width {
            self.sidebar_state.sidebar_width = shared.sidebar_width;
            if let Some(ctl) = &self.pane_ctl {
                ctl.resize_preferred(self.last_width, shared.sidebar_width, shared.dock_right);
            }
        }
        let enabled = shared.git_deco;
        if enabled == self.sidebar_state.git_deco && old_git_footer == shared.show_git_footer {
            return;
        }
        self.sidebar_state.git_deco = enabled;
        self.rediscover_repos();
        if !enabled {
            self.deco = Decorations::empty();
        }
        self.request_decorations(true);
    }

    fn sync_shared_tree(&mut self) {
        if self.last_tree_sync.elapsed() < TREE_SYNC_EVERY {
            return;
        }
        self.last_tree_sync = std::time::Instant::now();
        let shared = sidebar::load_tree_state(&self.tree.root_path());
        if apply_shared_tree_state(
            &mut self.tree,
            &mut self.rows,
            &mut self.selected,
            &mut self.scroll,
            shared,
        ) {
            self.hovered = None;
            self.snap = self.selected.is_some();
        }
    }

    pub fn on_resize(&mut self, width: u16) {
        self.last_width = width;
        let unified_close_completed = self.poll_unified_close();
        if let Some(ctl) = &self.pane_ctl {
            let layout_width = ctl.layout_width();
            let surrounding_changed = self
                .last_layout_width
                .zip(layout_width)
                .is_some_and(|(before, now)| before != now);
            self.last_layout_width = layout_width.or(self.last_layout_width);
            // The files dock is shown and hidden by herdr, never by itself.
            let auto_hide = !herdr_sidebar::host::is_dock()
                && layout_width.is_some_and(|width| {
                    self.auto_hide
                        .observe(self.sidebar_state.auto_hide_below, width)
                });
            if !unified_close_completed && auto_hide {
                self.auto_hide_now();
            } else if !unified_close_completed && surrounding_changed {
                ctl.resize_preferred(
                    width,
                    self.sidebar_state.sidebar_width,
                    self.sidebar_state.dock_right,
                );
            }
        }
    }

    /// Queue a status read off the event-loop thread. Preview tabs each carry
    /// a sidebar, so periodic refreshes back off while this pane is not
    /// focused; explicit refresh/stage actions pass `force = true`.
    fn request_decorations(&mut self, force: bool) {
        if !self.sidebar_state.git_deco && !self.sidebar_state.show_git_footer {
            self.last_deco = std::time::Instant::now();
            self.deco = Decorations::empty();
            self.deco_rx = None;
            self.git_footer_status = None;
            self.ignored_cache.clear();
            self.deco_backoff_until.clear();
            return;
        }
        if self.deco_rx.is_some() || (!force && !self.sidebar_activity.borrow().pane_is_focused()) {
            return;
        }
        self.last_deco = std::time::Instant::now();
        let ignored_backoffs = self.deco_backoff_until.clone();
        let scan_now = std::time::Instant::now();
        let include_ignored = self.sidebar_state.git_deco;
        let repos = self.repos.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let repos = repos
                .iter()
                .filter_map(|repo| {
                    let status = repo.status().ok()?;
                    let root = repo.root().to_path_buf();
                    let ignored_attempted = include_ignored
                        && ignored_scan_due(ignored_backoffs.get(&root).copied(), scan_now);
                    let (ignored, ignored_degraded) = if ignored_attempted {
                        match repo.ignored() {
                            Ok(ignored) => (Some(ignored), false),
                            Err(_) => (None, true),
                        }
                    } else {
                        (None, false)
                    };
                    Some(RepoDecorationRefresh {
                        root,
                        ignored,
                        ignored_attempted,
                        ignored_degraded,
                        status,
                    })
                })
                .collect();
            let _ = tx.send(DecorationRefresh { repos });
        });
        self.deco_rx = Some(rx);
    }

    fn collect_decorations(&mut self) {
        let Some(rx) = &self.deco_rx else { return };
        match rx.try_recv() {
            Ok(refresh) => {
                self.git_footer_status = refresh.repos.first().map(|repo| repo.status.clone());
                let mut statuses = Vec::with_capacity(refresh.repos.len());
                for repo in refresh.repos {
                    if let Some(ignored) = &repo.ignored {
                        self.ignored_cache
                            .insert(repo.root.clone(), ignored.clone());
                    }
                    if repo.ignored_attempted {
                        if repo.ignored_degraded {
                            self.deco_backoff_until.insert(
                                repo.root.clone(),
                                std::time::Instant::now() + std::time::Duration::from_secs(60),
                            );
                        } else {
                            self.deco_backoff_until.remove(&repo.root);
                        }
                    }
                    statuses.push(RepoStatus {
                        ignored: repo.ignored.unwrap_or_else(|| {
                            self.ignored_cache
                                .get(&repo.root)
                                .cloned()
                                .unwrap_or_default()
                        }),
                        root: repo.root,
                        status: repo.status,
                    });
                }
                self.deco = if self.sidebar_state.git_deco {
                    Decorations::build(&statuses)
                } else {
                    Decorations::empty()
                };
                self.deco_rx = None;
            }
            Err(std::sync::mpsc::TryRecvError::Disconnected) => self.deco_rx = None,
            Err(std::sync::mpsc::TryRecvError::Empty) => {}
        }
    }

    /// Rediscover the repositories under the current root — after a re-root,
    /// or an explicit refresh that may have added or removed one.
    fn rediscover_repos(&mut self) {
        self.deco_rx = None;
        self.repos = if self.sidebar_state.git_deco || self.sidebar_state.show_git_footer {
            Git::discover_all(&self.tree.root_path())
        } else {
            Vec::new()
        };
    }

    /// The decoration letter for a row, if any (see [`Decorations::letter`]).
    fn row_deco(&self, row: &Row) -> Option<char> {
        self.deco.letter(&row.path, row.is_dir && !row.is_symlink)
    }

    /// Re-stamp the identity tokens so launchers know this pane is alive.
    /// Cheap (two socket round-trips); the event loop calls this every few
    /// seconds.
    pub fn heartbeat(&mut self) {
        if self.dock_step() {
            return;
        }
        self.poll_unified_close();
        self.follow_sibling_cwd();
        if self.last_beat.elapsed() < std::time::Duration::from_secs(5) {
            return;
        }
        self.last_beat = std::time::Instant::now();
        if let Some(ctl) = &self.pane_ctl {
            ctl.report_tokens(MY_VIEW, self.merged());
        }
    }

    /// Dock mode: show the viewed workspace and follow its pane's folder,
    /// and act beside the viewed pane. Whether in dock mode.
    fn dock_step(&mut self) -> bool {
        if !herdr_sidebar::host::is_dock() {
            return false;
        }
        // Not under a prompt or a menu: they act on the root shown.
        if !matches!(self.overlay, None | Some(Overlay::GitGraph(_))) || self.picking.is_some() {
            return true;
        }
        let root = self.tree.root_path();
        let follow_cwd = self.sidebar_state.follow_cwd;
        let (step, settings_changed) = {
            let mut activity = self.sidebar_activity.borrow_mut();
            let dock = activity
                .dock_follow()
                .get_or_insert_with(herdr_sidebar::dock::DockFollow::default);
            match dock.poll(&root, follow_cwd) {
                Some(step) => (Some(step), dock.settings_changed()),
                None => (None, false),
            }
        };
        // Changed in herdr's settings page: start afresh with them.
        if settings_changed {
            self.rebuild_at_root(root);
        }
        let Some(step) = step else { return true };
        if let (Some(pane), Some(ctl)) = (step.anchor_pane, self.pane_ctl.as_mut()) {
            ctl.pane_id = pane;
        }
        if let Some(root) = step.root.filter(|root| root.is_dir()) {
            self.change_folder_impl(&root.display().to_string(), false);
        }
        true
    }

    fn poll_unified_close(&mut self) -> bool {
        use herdr_sidebar::ensure::UnifiedClose;

        let Some(pending) = &mut self.pending_unified_width else {
            return false;
        };
        match pending.poll() {
            UnifiedClose::Waiting => false,
            UnifiedClose::Closed(width) => {
                self.pending_unified_width = None;
                if let Some(ctl) = &self.pane_ctl {
                    ctl.resize_to(self.last_width, width, self.sidebar_state.dock_right);
                }
                true
            }
            UnifiedClose::TimedOut => {
                self.pending_unified_width = None;
                self.sidebar_state = sidebar::update_state(|state| {
                    state.merged = false;
                    state.active = MY_VIEW;
                });
                self.apply_identity();
                self.notice = Some("Source Control stayed open; unified mode cancelled".into());
                false
            }
        }
    }

    fn sync_follow_setting(&mut self, enabled: bool) {
        if self.sidebar_state.follow_cwd != enabled {
            self.sidebar_state.follow_cwd = enabled;
            self.sidebar_activity.borrow_mut().reset_follower();
        }
    }

    fn follow_sibling_cwd(&mut self) {
        let follow =
            self.sidebar_state.follow_cwd && self.overlay.is_none() && self.picking.is_none();
        let needs_focus = self.sidebar_state.git_deco || self.sidebar_state.show_git_footer;
        let target = self.sidebar_activity.borrow_mut().poll(follow, needs_focus);
        if let Some(target) = target
            && Path::new(&target) != self.tree.root_path()
        {
            self.change_folder_impl(&target, false);
        }
    }

    /// The merged sidebar is on and actually usable (other plugin present).
    fn merged(&self) -> bool {
        self.sidebar_state.merged && self.other_exe.is_some()
    }

    /// The label this pane should carry while expanded.
    fn pane_label(&self) -> &'static str {
        if self.merged() {
            sidebar::SIDEBAR_LABEL
        } else {
            herdr_sidebar::launch::PANE_LABEL
        }
    }

    /// Push our label + metadata tokens to herdr for the current mode.
    fn apply_identity(&self) {
        let Some(ctl) = &self.pane_ctl else { return };
        ctl.set_label(Some(self.pane_label()));
        ctl.report_tokens(MY_VIEW, self.merged());
    }

    pub fn clear_identity(&self) {
        if let Some(ctl) = &self.pane_ctl {
            herdr_sidebar::ipc::clear_identity(&ctl.pane_id);
        }
    }

    /// Open a file in the preview pane BESIDE the sidebar (the tree stays
    /// visible): the shared viewer client reuses the tab's viewer pane or
    /// spawns one next to us.
    /// Opening a file. Over ssh / ET a document (page, PDF, image, media)
    /// goes to the connecting machine's browser instead — its preview link
    /// is copied — since a browser shows those far better than the terminal.
    fn open_preview(&mut self, path: &Path) {
        if herdr_sidebar::site::is_browser_document(path)
            && let Some(ip) = actions::ssh_origin().and_then(|c| actions::ssh_server_ip(&c))
        {
            self.copy_browser_link(path, &ip);
            return;
        }
        self.open_preview_at(path, None);
    }

    /// Put `path`'s preview link on the connecting machine's clipboard,
    /// reusing a still-running server for its folder rather than starting one
    /// per click.
    fn copy_browser_link(&mut self, path: &Path, ip: &str) {
        let folder = path.parent().map(Path::to_path_buf).unwrap_or_default();
        // A server this sidebar started, else one any sidebar started for the
        // folder before (its port and token are saved, so the link is stable).
        let reused = self
            .site_servers
            .get(&folder)
            .cloned()
            .or_else(|| herdr_sidebar::site::saved_base(&folder, ip))
            .and_then(|base| herdr_sidebar::site::reuse_link(&base, path));
        let url = match reused {
            Some(url) => url,
            None => match herdr_sidebar::site::start(path, ip) {
                Ok(url) => {
                    if let Some((base, _)) = url.rsplit_once('/') {
                        self.site_servers.insert(folder, base.to_string());
                    }
                    url
                }
                Err(err) => {
                    self.notice = Some(format!("preview server failed: {err}"));
                    return;
                }
            },
        };
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        self.notice = Some(match actions::write_osc52_stdout(&url) {
            Ok(_) => format!("link to {name} copied: paste it into your browser"),
            Err(err) => format!("copy failed: {err} — link: {url}"),
        });
    }

    fn open_preview_at(&mut self, path: &Path, line: Option<usize>) {
        let Some(pane_id) = self.pane_ctl.as_ref().map(|c| c.pane_id.clone()) else {
            self.notice = Some("preview needs a herdr pane".into());
            return;
        };
        let payload = line
            .map(|line| herdr_sidebar::viewer::file_request_at(path, line))
            .unwrap_or_else(|| herdr_sidebar::viewer::file_request(path));
        let doc_key = herdr_sidebar::viewer::doc_key_for_file(path);
        match herdr_sidebar::viewer::open_in_pane(
            &pane_id,
            &self.tree.root_path(),
            &doc_key,
            &payload,
        ) {
            // Remember where it landed: a double click pins THIS tab rather
            // than re-opening, which would race the viewer's first stamp.
            Ok(target) => self.last_preview = Some((doc_key, target)),
            Err(e) => self.notice = Some(e),
        }
    }

    /// Hide the sidebar: snooze this tab (so the quiet ensure hook doesn't
    /// immediately re-dock a fresh one) and close our own pane. The herdr
    /// prefix+b keybinding (→ the toggle action) brings it back.
    fn hide(&mut self) {
        self.close(true);
    }

    /// The tab became too narrow (⚙ Auto-hide): close our pane without a
    /// snooze marker, so the quiet ensure hook docks it again once the tab
    /// is wide. Never the tab's last pane: that would close the whole tab.
    fn auto_hide_now(&mut self) {
        let Some(ctl) = &self.pane_ctl else { return };
        let company = herdr_sidebar::ipc::call_text("pane.list", serde_json::json!({}))
            .is_ok_and(|json| herdr_sidebar::autohide::has_company(&json, &ctl.pane_id));
        if company {
            self.close(false);
        }
    }

    fn close(&mut self, snooze: bool) {
        // The files dock stays: herdr shows or hides it.
        if herdr_sidebar::host::is_dock() {
            return;
        }
        // Closing our own pane kills this process: save a pending remembered
        // root first (the outer loop's flush never runs on this path).
        super::flush_pending_root();
        let Some(ctl) = &self.pane_ctl else { return };
        if snooze {
            let tab = match herdr_sidebar::ipc::call_text("pane.list", serde_json::json!({})) {
                Ok(json) => herdr_sidebar::launch::tab_of(&json, &ctl.pane_id),
                Err(e) => {
                    self.notice = Some(format!("hide failed: {e}"));
                    return;
                }
            };
            if tab.is_empty() {
                self.notice = Some("hide failed: could not resolve this tab".into());
                return;
            }
            // Set the marker BEFORE closing: if it fails, closing anyway
            // would let the very next focus event re-dock a sidebar the
            // user just asked to hide.
            if let Err(e) = herdr_sidebar::snooze::set(&herdr_sidebar::snooze::dir(), &tab) {
                self.notice = Some(format!("hide failed: {e}"));
                return;
            }
        }
        let _ = herdr_sidebar::ipc::call_text(
            "pane.close",
            serde_json::json!({ "pane_id": ctl.pane_id }),
        );
    }

    // ---- Unified-sidebar operations ----

    /// Toggle the unified sidebar. On: adopt this pane as the Sidebar and
    /// close the other panel's standalone pane in this tab. Off: split the
    /// other view back out into its own pane. Deliberately silent — the
    /// layout change is its own feedback.
    fn set_unified(&mut self, on: bool) {
        if on == self.merged() || self.other_exe.is_none() {
            return;
        }
        self.sidebar_state = sidebar::update_state(|state| {
            state.merged = on;
            state.active = MY_VIEW;
        });
        self.apply_identity();
        if on {
            let Some(ctl) = &self.pane_ctl else { return };
            match herdr_sidebar::ensure::PendingUnifiedClose::request(
                &ctl.pane_id,
                MY_VIEW.other(),
                self.last_width,
            ) {
                Ok(pending) => self.pending_unified_width = pending,
                Err(error) => {
                    self.sidebar_state = sidebar::update_state(|state| {
                        state.merged = false;
                        state.active = MY_VIEW;
                    });
                    self.apply_identity();
                    self.notice = Some(format!("unified mode cancelled: {error}"));
                }
            }
        } else {
            self.spawn_other_pane();
        }
    }

    /// Hand the pane to the other view (the supervisor swaps processes).
    fn switch_to(&mut self, view: View) -> Option<Exit> {
        if !self.merged() || view == MY_VIEW || herdr_sidebar::host::is_dock() {
            return None;
        }
        self.sidebar_state = sidebar::update_state(|state| {
            state.active = view;
            state.search_active = false;
        });
        Some(Exit::Switch)
    }

    /// Open the other view in a fresh pane beside this one (detach).
    fn spawn_other_pane(&self) {
        let (Some(ctl), Some(_)) = (&self.pane_ctl, &self.other_exe) else {
            return;
        };
        let Some(_lock) = herdr_sidebar::ensure::LaunchLock::acquire(true) else {
            return;
        };
        // Grow to double width FIRST, then split 50/50 — each separated panel
        // keeps the width the unified sidebar had, instead of halving.
        ctl.resize_to(
            self.last_width,
            self.last_width.saturating_mul(2).saturating_add(1),
            self.sidebar_state.dock_right,
        );
        let other = MY_VIEW.other();
        #[cfg(unix)]
        let _ = herdr_sidebar::ipc::open_plugin_pane(
            &ctl.pane_id,
            other,
            &self.tree.root_path(),
            false,
            None,
        );
        #[cfg(windows)]
        {
            let response = herdr_sidebar::ipc::call_text(
                "pane.split",
                serde_json::json!({
                    "target_pane_id": ctl.pane_id,
                    "direction": "right",
                    "ratio": 0.5,
                    "focus": false,
                    "cwd": self.tree.root_path().display().to_string(),
                    "env": sidebar::spawn_env(),
                }),
            );
            let Some(new_pane) = response
                .ok()
                .and_then(|r| herdr_sidebar::launch::split_pane_id(&r))
            else {
                return;
            };
            if herdr_sidebar::ipc::report_starting_identity(&new_pane, other, false).is_err() {
                let _ = herdr_sidebar::ipc::call_text(
                    "pane.close",
                    serde_json::json!({ "pane_id": new_pane }),
                );
                return;
            }
            let flag = other.view_flag();
            let command = format!("{} --view {flag}", sidebar::EXECUTABLE_NAME);
            let _ = herdr_sidebar::ipc::call_text(
                "pane.send_input",
                serde_json::json!({ "pane_id": new_pane, "text": command, "keys": ["Enter"] }),
            );
            let _ = herdr_sidebar::ipc::call_text(
                "pane.rename",
                serde_json::json!({ "pane_id": new_pane, "label": other.label() }),
            );
        }
    }

    /// Handle one key press; `Some(exit)` ends the event loop.
    pub fn on_key(&mut self, key: KeyEvent, shortcut_notice_shown: &mut bool) -> Option<Exit> {
        if key.kind != KeyEventKind::Press {
            return None;
        }
        if (self.overlay.is_none() || self.search_text_unfocused())
            && ignore_letter_hotkey(key, self.sidebar_state.letter_hotkeys)
        {
            if !std::mem::replace(shortcut_notice_shown, true) {
                self.notice = Some(LETTER_HOTKEYS_NOTICE.into());
            }
            return None;
        }
        if key.code == SETTINGS_KEY
            && key.modifiers.is_empty()
            && (self.overlay.is_none()
                || matches!(self.overlay, Some(Overlay::ContentSearch { .. })))
        {
            self.notice = None;
            self.open_settings();
            return None;
        }
        if key.code == KeyCode::Char('q')
            && key.modifiers.contains(KeyModifiers::CONTROL)
            && !key.modifiers.contains(KeyModifiers::ALT)
        {
            self.close(false);
            return None;
        }
        if (key.code == KeyCode::Char('p')
            && key.modifiers.contains(KeyModifiers::CONTROL)
            && !key.modifiers.contains(KeyModifiers::ALT))
            || key.code == KeyCode::F(12)
        {
            self.suspended_search = None;
            self.open_quick_open();
            return None;
        }
        if matches!(key.code, KeyCode::Char('f' | 'F'))
            && key.modifiers.contains(KeyModifiers::CONTROL)
            && !key.modifiers.contains(KeyModifiers::ALT)
        {
            if let Some(Overlay::ContentSearch { focus, .. }) = self.overlay.as_mut() {
                *focus = SearchFocus::Query;
            } else if self.overlay.is_none() {
                // Ctrl+F is the "find" gesture — open ready to type.
                self.open_content_search(true);
            }
            return None;
        }
        // View switching from the keyboard, VS Code's activity-bar order:
        // 1 Usage, 2 Explorer, 3 Source Control, 4 Search, 5 Tools. Ctrl+1/2/3 always switch (an
        // editor's group-focus chord), so they work even mid-word in a focused
        // search field. Bare 1/2/3 ALSO switch while the Search box is NOT
        // focused (its Results list) — the state you land in when switching to
        // Search — so the keys stay a switcher until you deliberately focus the
        // box (Ctrl+F / Tab / click); a focused box captures digits as text so
        // "3" is searchable. The tree's own bare 1/2/3 are handled further down.
        let injected_view = match key.code {
            // Internal host actions: F9 = Explorer, F10 = Search, F11 = Git.
            KeyCode::F(9) => Some('2'),
            KeyCode::F(10) => Some('4'),
            KeyCode::F(11) => Some('3'),
            _ => None,
        };
        if let Some(c) = injected_view.or(match key.code {
            KeyCode::Char(c @ '1'..='5') => Some(c),
            _ => None,
        }) {
            let ctrl = injected_view.is_some()
                || (key.modifiers.contains(KeyModifiers::CONTROL)
                    && !key.modifiers.contains(KeyModifiers::ALT));
            let graph_idle =
                matches!(&self.overlay, Some(Overlay::GitGraph(g)) if !g.captures_text());
            let bare_switch = key.modifiers.is_empty()
                && (self.search_text_unfocused()
                    || graph_idle
                    || matches!(self.overlay, Some(Overlay::Usage | Overlay::Tools)));
            if ctrl || bare_switch {
                if herdr_sidebar::host::is_dock() && c == '4' {
                    return None;
                }
                if ctrl {
                    self.overlay = None;
                    self.suspended_search = None;
                }
                return match c {
                    '2' => {
                        // Explorer is this app's own tree: dropping the search
                        // overlay lands on it in-process.
                        if matches!(
                            self.overlay,
                            Some(
                                Overlay::ContentSearch { .. }
                                    | Overlay::Usage
                                    | Overlay::Tools
                                    | Overlay::GitGraph(_)
                            )
                        ) || ctrl
                        {
                            self.overlay = None;
                            if self.merged() {
                                self.sidebar_state = sidebar::update_state(|state| {
                                    state.search_active = false;
                                });
                            }
                        }
                        self.switch_to(View::Explorer)
                    }
                    '1' => {
                        self.open_usage();
                        None
                    }
                    '5' => {
                        self.open_tools();
                        None
                    }
                    '4' => {
                        self.open_content_search(false);
                        None
                    }
                    _ => {
                        self.open_git_graph();
                        None
                    }
                };
            }
        }
        self.notice = None;
        if let Some(Overlay::GitGraph(graph)) = &mut self.overlay {
            let action = graph.on_key(key);
            self.graph_action(action);
            return None;
        }
        if self.overlay.is_some() {
            if matches!(self.overlay, Some(Overlay::ContentSearch { .. }))
                && matches!(
                    key.code,
                    KeyCode::Up | KeyCode::Down | KeyCode::PageUp | KeyCode::PageDown
                )
            {
                self.search_snap = true;
            }
            self.overlay_key(key);
            return None;
        }
        // A half-typed `dd` / `yy` is forgotten on any other key.
        if !matches!(key.code, KeyCode::Char('d' | 'y')) || !key.modifiers.is_empty() {
            self.pending_key = None;
        }
        match key.code {
            // The files dock stays: herdr shows or hides it.
            KeyCode::Char('q') if !herdr_sidebar::host::is_dock() => return Some(Exit::Quit),
            // Esc never quits the sidebar: it clears a `/` find highlight
            // first, and otherwise closes the preview.
            KeyCode::Esc if self.find.is_some() => self.find = None,
            KeyCode::Esc => self.close_preview(),
            KeyCode::Char('/') => {
                self.overlay = Some(Overlay::Prompt {
                    title: "find".into(),
                    input: self
                        .find
                        .as_ref()
                        .map(|f| f.query.clone())
                        .unwrap_or_default(),
                    kind: PromptKind::Find,
                });
            }
            KeyCode::Char('e') => self.edit_selection(),
            KeyCode::Char('a') => {
                let dir = self.target_dir();
                self.overlay = Some(Overlay::Prompt {
                    title: "new (end with / for a folder)".into(),
                    input: String::new(),
                    kind: PromptKind::NewEntry(dir),
                });
            }
            // Ctrl-d / Ctrl-u: half a page, like vim.
            KeyCode::Char('d') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.move_by((self.page / 2).max(1) as isize);
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.move_by(-((self.page / 2).max(1) as isize));
            }
            KeyCode::Char('R') => self.act_on_selection(MenuAction::Rename),
            KeyCode::Char('p') => self.paste_yanked(),
            KeyCode::Char(c @ ('d' | 'y')) => {
                if self.pending_key.take() == Some(c) {
                    if c == 'd' {
                        self.act_on_selection(MenuAction::Delete);
                    } else if let Some(row) = self.selected_row() {
                        let name = row.name.clone();
                        self.yanked = Some(row.path.clone());
                        self.notice = Some(format!("yanked {name} · p pastes a copy"));
                    }
                } else {
                    self.pending_key = Some(c);
                }
                return None;
            }

            KeyCode::Char('n') if self.find.is_some() => self.jump_to_match(true),
            KeyCode::Char('N') if self.find.is_some() => self.jump_to_match(false),
            KeyCode::Up | KeyCode::Char('k') => self.move_by(-1),
            KeyCode::Down | KeyCode::Char('j') => self.move_by(1),
            KeyCode::PageUp => self.move_by(-(self.page as isize)),
            KeyCode::PageDown => self.move_by(self.page as isize),
            KeyCode::Home | KeyCode::Char('g') => self.select(0),
            KeyCode::End | KeyCode::Char('G') => self.select(self.rows.len().saturating_sub(1)),
            KeyCode::Right | KeyCode::Char('l') => self.expand_or_enter(),
            KeyCode::Left | KeyCode::Char('h') => self.collapse_or_parent(),
            KeyCode::Enter | KeyCode::Char(' ') => self.toggle(),
            KeyCode::Char('r') => {
                self.refresh_tree();
            }
            KeyCode::Char('.') => {
                self.tree.show_hidden = !self.tree.show_hidden;
                self.invalidate_quick_index();
                self.rebuild();
            }
            KeyCode::Char('i') => self.set_theme(self.theme.toggled()),
            KeyCode::Char('b') => self.hide(),
            KeyCode::Char('c') => self.change_folder_dialog(),
            KeyCode::Char('m') => self.open_menu_for_selection(),
            KeyCode::Char('t') => {
                let dir = match self.selected_row() {
                    Some(row) if row.is_dir => row.path.clone(),
                    Some(row) => row
                        .path
                        .parent()
                        .map(Path::to_path_buf)
                        .unwrap_or_else(|| self.tree.root_path()),
                    None => self.tree.root_path(),
                };
                self.open_in_new_tab(&dir);
            }
            KeyCode::Char('s') => self.open_settings(),
            KeyCode::Char('1') => self.open_usage(),
            KeyCode::Char('2') => return self.switch_to(View::Explorer),
            KeyCode::Char('3') => self.open_git_graph(),
            KeyCode::Char('4') => self.open_content_search(false),
            KeyCode::Char('5') => self.open_tools(),
            _ => {}
        }
        None
    }

    /// `Some(exit)` ends the event loop, mirroring on_key.
    pub fn on_mouse(&mut self, mouse: MouseEvent) -> Option<Exit> {
        // Any mouse activity = "the mouse is over this pane": it shows the
        // hover title-bar buttons until the linger expires.
        self.last_mouse = Some(std::time::Instant::now());
        self.mouse_pos = Some((mouse.column, mouse.row));
        if self.overlay.is_some()
            && !matches!(
                self.overlay,
                Some(
                    Overlay::ContentSearch { .. }
                        | Overlay::Usage
                        | Overlay::Tools
                        | Overlay::GitGraph(_)
                )
            )
        {
            self.overlay_mouse(mouse);
            return None;
        }
        if mouse.kind == MouseEventKind::Down(MouseButton::Left) {
            let zones = self.activity;
            if self.merged() {
                if hits_activity_button(zones.explorer, zones.row, mouse.column, mouse.row) {
                    self.overlay = None;
                    self.sidebar_state = sidebar::update_state(|state| state.search_active = false);
                    return None;
                }
                if hits_activity_button(zones.search, zones.row, mouse.column, mouse.row) {
                    self.open_content_search(false);
                    return None;
                }
                if hits_activity_button(zones.source_control, zones.row, mouse.column, mouse.row) {
                    self.open_git_graph();
                    return None;
                }
                if hits_activity_button(zones.usage, zones.row, mouse.column, mouse.row) {
                    self.open_usage();
                    return None;
                }
                if hits_activity_button(zones.tools, zones.row, mouse.column, mouse.row) {
                    self.open_tools();
                    return None;
                }
            }
            let gear = self.gear;
            if hits(gear, mouse.column, mouse.row) {
                self.open_settings();
                return None;
            }
            if (self.overlay.is_none()
                || matches!(self.overlay, Some(Overlay::ContentSearch { .. })))
                && hits(self.git_footer_zones.branch, mouse.column, mouse.row)
            {
                self.open_branch_picker();
                return None;
            }
            if (self.overlay.is_none()
                || matches!(self.overlay, Some(Overlay::ContentSearch { .. })))
                && hits(self.git_footer_zones.sync, mouse.column, mouse.row)
            {
                self.sync_git_footer();
                return None;
            }
        }
        if let Some(Overlay::GitGraph(graph)) = &mut self.overlay {
            if mouse.kind == MouseEventKind::Down(MouseButton::Left)
                && hits_collapse_button(mouse.column, mouse.row, self.last_width, self.last_height)
            {
                self.hide();
                return None;
            }
            let action = graph.on_mouse(mouse);
            self.graph_action(action);
            return None;
        }
        if matches!(self.overlay, Some(Overlay::ContentSearch { .. })) {
            if mouse.kind == MouseEventKind::Down(MouseButton::Left)
                && hits_collapse_button(mouse.column, mouse.row, self.last_width, self.last_height)
            {
                self.hide();
                return None;
            }
            self.search_mouse(mouse);
            return None;
        }
        if matches!(self.overlay, Some(Overlay::Tools)) {
            if mouse.kind == MouseEventKind::Down(MouseButton::Left)
                && hits_collapse_button(mouse.column, mouse.row, self.last_width, self.last_height)
            {
                self.hide();
            } else {
                self.tools_mouse(mouse);
            }
            return None;
        }
        if matches!(self.overlay, Some(Overlay::Usage)) {
            match mouse.kind {
                MouseEventKind::ScrollDown if hits(self.usage_area, mouse.column, mouse.row) => {
                    self.usage_scroll = self.usage_scroll.saturating_add(3);
                }
                MouseEventKind::ScrollUp if hits(self.usage_area, mouse.column, mouse.row) => {
                    self.usage_scroll = self.usage_scroll.saturating_sub(3);
                }
                MouseEventKind::Down(MouseButton::Left)
                    if hits(self.usage_area, mouse.column, mouse.row) =>
                {
                    let line = usize::from(mouse.row - self.usage_area.y) + self.usage_scroll;
                    if let Some(index) = self.usage_headers.iter().position(|(at, _)| *at == line) {
                        self.usage_cursor = index;
                        let name = self.usage_headers[index].1.clone();
                        self.set_usage_fold(&name, None);
                    }
                }
                MouseEventKind::Down(MouseButton::Left)
                    if hits_collapse_button(
                        mouse.column,
                        mouse.row,
                        self.last_width,
                        self.last_height,
                    ) =>
                {
                    self.hide();
                }
                _ => {}
            }
            return None;
        }
        match mouse.kind {
            MouseEventKind::Moved => {
                self.hovered = self.row_at(mouse.row);
            }
            MouseEventKind::ScrollUp => self.scroll_view(-3),
            MouseEventKind::ScrollDown => self.scroll_view(3),
            MouseEventKind::Down(MouseButton::Left) => {
                if let Some(&(_, action)) = self
                    .title_zones
                    .iter()
                    .find(|(rect, _)| hits(*rect, mouse.column, mouse.row))
                {
                    self.title_action(action);
                    return None;
                }
                if hits_collapse_button(mouse.column, mouse.row, self.last_width, self.last_height)
                {
                    self.hide();
                    return None;
                }
                let Some(index) = self.row_at(mouse.row) else {
                    self.clear_selection();
                    return None;
                };
                self.select(index);
                let row = &self.rows[index];
                let (is_dir, path) = (row.is_dir, row.path.clone());
                let on_chevron = is_dir && hits_chevron(mouse.column, row.depth);
                // Double click = second click on the same row inside the window.
                let now = std::time::Instant::now();
                let double = self
                    .last_click
                    .take()
                    .is_some_and(|(i, at)| i == index && now.duration_since(at) < DOUBLE_CLICK);
                self.last_click = Some((index, now));
                if is_dir {
                    // A single click anywhere on the row toggles. Suppress a
                    // name's second click so a double-click cannot immediately
                    // undo the first; explicit chevron clicks always toggle.
                    if folder_click_toggles(on_chevron, double) {
                        self.toggle();
                    }
                } else if self.sidebar_state.custom_editor_on_click
                    && actions::configured_editor().is_some()
                {
                    if !double {
                        self.open_custom_editor(&path);
                    }
                } else if double {
                    // Pin the tab the first click just opened. Re-opening
                    // here would race the viewer's first token stamp and
                    // spawn a second tab for the same file.
                    let doc_key = herdr_sidebar::viewer::doc_key_for_file(&path);
                    match self.last_preview.as_ref() {
                        Some((key, target)) if *key == doc_key => {
                            if !herdr_sidebar::viewer::pin_target(target, &doc_key) {
                                self.notice = Some(
                                    "preview switch blocked; resolve unsaved changes in its tab"
                                        .into(),
                                );
                            }
                        }
                        _ => self.open_preview(&path),
                    }
                } else {
                    // A click on a file previews it in the ephemeral tab.
                    self.open_preview(&path);
                }
            }
            MouseEventKind::Down(MouseButton::Right) => {
                self.notice = None;
                self.open_context_menu(mouse.column, mouse.row);
            }
            _ => {}
        }
        None
    }

    /// One of the hover title-bar buttons was clicked.
    fn title_action(&mut self, action: TitleAction) {
        match action {
            TitleAction::NewFile => self.open_create_prompt(false),
            TitleAction::NewFolder => self.open_create_prompt(true),
            TitleAction::Refresh => self.refresh_tree(),
            TitleAction::CollapseAll => {
                self.tree.collapse_all();
                self.scroll = 0;
                self.rebuild();
            }
            TitleAction::ViewAsTree | TitleAction::ViewAsList => {}
        }
    }

    /// The title-bar New File / New Folder buttons: prompt for a name,
    /// creating in the VS Code target (see [`create_target_dir`]).
    fn open_create_prompt(&mut self, folder: bool) {
        let dir = create_target_dir(self.selected_row(), self.tree.root_path());
        self.overlay = Some(Overlay::Prompt {
            title: if folder { "New folder" } else { "New file" }.into(),
            input: String::new(),
            kind: if folder {
                PromptKind::NewFolder(dir)
            } else {
                PromptKind::NewFile(dir)
            },
        });
    }

    fn overlay_key(&mut self, key: KeyEvent) {
        enum Cmd {
            Nothing,
            Close,
            Activate,
            ConfirmPrompt,
            OpenQuick(PathBuf),
            StartContentSearch,
            OpenContent(PathBuf, usize),
            ToggleSetting(usize),
            AdjustWidth(bool),
            AdjustAutoHide(bool),
            DeleteConfirmed(PathBuf, bool),
            UsageRefresh,
            UsageScroll(isize),
            UsageCard(isize),
            UsageFold(Option<bool>),
            ToolsMove(isize, isize),
            ToolsToggle,
            ToolsApply,
            ToolsReload,
            SyncConfirmed(SyncTarget),
            Picker(PickerAction),
        }
        let settings = self.settings_rows();
        let row_count = settings.len();
        let cmd = match self.overlay.as_mut() {
            Some(Overlay::Settings { selected, .. }) => match key.code {
                KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('s') => Cmd::Close,
                KeyCode::Up | KeyCode::Char('k') => {
                    *selected = selected.saturating_sub(1);
                    Cmd::Nothing
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    *selected = (*selected + 1).min(row_count.saturating_sub(1));
                    Cmd::Nothing
                }
                KeyCode::Left | KeyCode::Char('h')
                    if settings.get(*selected).map(|row| row.0) == Some(Setting::SidebarWidth) =>
                {
                    Cmd::AdjustWidth(false)
                }
                KeyCode::Right | KeyCode::Char('l')
                    if settings.get(*selected).map(|row| row.0) == Some(Setting::SidebarWidth) =>
                {
                    Cmd::AdjustWidth(true)
                }
                KeyCode::Left | KeyCode::Char('h')
                    if settings.get(*selected).map(|row| row.0) == Some(Setting::AutoHideBelow) =>
                {
                    Cmd::AdjustAutoHide(false)
                }
                KeyCode::Right | KeyCode::Char('l')
                    if settings.get(*selected).map(|row| row.0) == Some(Setting::AutoHideBelow) =>
                {
                    Cmd::AdjustAutoHide(true)
                }
                KeyCode::Enter | KeyCode::Char(' ') => Cmd::ToggleSetting(*selected),
                _ => Cmd::Nothing,
            },
            Some(Overlay::BranchPicker(picker)) => Cmd::Picker(picker.key(key)),
            Some(Overlay::Menu {
                entries, selected, ..
            }) => match key.code {
                KeyCode::Esc => Cmd::Close,
                KeyCode::Up | KeyCode::Char('k') => {
                    *selected = step_menu(entries, *selected, -1);
                    Cmd::Nothing
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    *selected = step_menu(entries, *selected, 1);
                    Cmd::Nothing
                }
                KeyCode::Enter => Cmd::Activate,
                _ => Cmd::Nothing,
            },
            Some(Overlay::Prompt { input, .. }) => match key.code {
                KeyCode::Esc => Cmd::Close,
                KeyCode::Backspace => {
                    input.pop();
                    Cmd::Nothing
                }
                KeyCode::Char(c) => {
                    input.push(c);
                    Cmd::Nothing
                }
                KeyCode::Enter => Cmd::ConfirmPrompt,
                _ => Cmd::Nothing,
            },
            Some(Overlay::QuickOpen {
                query,
                files,
                matches,
                selected,
                ..
            }) => match key.code {
                KeyCode::Esc => Cmd::Close,
                KeyCode::Up => {
                    *selected = selected.saturating_sub(1);
                    Cmd::Nothing
                }
                KeyCode::Down => {
                    *selected = (*selected + 1).min(matches.len().saturating_sub(1));
                    Cmd::Nothing
                }
                KeyCode::Backspace => {
                    query.pop();
                    *matches = quick_matches(files, query);
                    *selected = 0;
                    Cmd::Nothing
                }
                KeyCode::Enter => matches
                    .get(*selected)
                    .and_then(|index| files.get(*index))
                    .map(|file| Cmd::OpenQuick(file.path.clone()))
                    .unwrap_or(Cmd::Nothing),
                KeyCode::Char(c)
                    if !key.modifiers.contains(KeyModifiers::CONTROL)
                        || key.modifiers.contains(KeyModifiers::ALT) =>
                {
                    query.push(c);
                    *matches = quick_matches(files, query);
                    *selected = 0;
                    Cmd::Nothing
                }
                _ => Cmd::Nothing,
            },
            Some(Overlay::ContentSearch {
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
                dirty_since,
            }) => {
                let mark_dirty =
                    |query: &str,
                     hits: &mut std::sync::Arc<Vec<ContentHit>>,
                     selected: &mut usize,
                     truncated: &mut bool,
                     loading: &mut bool,
                     searched: &mut bool,
                     error: &mut Option<String>,
                     dirty_since: &mut Option<std::time::Instant>| {
                        *hits = std::sync::Arc::new(Vec::new());
                        *selected = 0;
                        *truncated = false;
                        *loading = false;
                        *searched = false;
                        *error = None;
                        *dirty_since = (!query.trim().is_empty()).then(std::time::Instant::now);
                    };
                if key.modifiers.contains(KeyModifiers::ALT)
                    && !key.modifiers.contains(KeyModifiers::CONTROL)
                {
                    let toggled = match key.code {
                        KeyCode::Char('c' | 'C') => {
                            options.match_case = !options.match_case;
                            true
                        }
                        KeyCode::Char('w' | 'W') => {
                            options.whole_word = !options.whole_word;
                            true
                        }
                        KeyCode::Char('r' | 'R') => {
                            options.regex = !options.regex;
                            true
                        }
                        _ => false,
                    };
                    if toggled {
                        mark_dirty(
                            query,
                            hits,
                            selected,
                            truncated,
                            loading,
                            searched,
                            error,
                            dirty_since,
                        );
                    }
                    Cmd::Nothing
                } else if matches!(key.code, KeyCode::Char('j' | 'J'))
                    && key.modifiers.contains(KeyModifiers::CONTROL)
                    && key.modifiers.contains(KeyModifiers::SHIFT)
                {
                    *details_expanded = !*details_expanded;
                    if !*details_expanded
                        && matches!(*focus, SearchFocus::Include | SearchFocus::Exclude)
                    {
                        *focus = SearchFocus::Query;
                    }
                    Cmd::Nothing
                } else {
                    match key.code {
                        KeyCode::Esc => Cmd::Close,
                        KeyCode::Tab => {
                            *focus = match *focus {
                                SearchFocus::Query => SearchFocus::Replace,
                                SearchFocus::Replace if *details_expanded => SearchFocus::Include,
                                SearchFocus::Replace => SearchFocus::Results,
                                SearchFocus::Include => SearchFocus::Exclude,
                                SearchFocus::Exclude => SearchFocus::Results,
                                SearchFocus::Results => SearchFocus::Query,
                            };
                            Cmd::Nothing
                        }
                        KeyCode::BackTab => {
                            *focus = match *focus {
                                SearchFocus::Query => SearchFocus::Results,
                                SearchFocus::Replace => SearchFocus::Query,
                                SearchFocus::Include => SearchFocus::Replace,
                                SearchFocus::Exclude => SearchFocus::Include,
                                SearchFocus::Results if *details_expanded => SearchFocus::Exclude,
                                SearchFocus::Results => SearchFocus::Replace,
                            };
                            Cmd::Nothing
                        }
                        KeyCode::Up if *focus == SearchFocus::Results => {
                            *selected = selected.saturating_sub(1);
                            Cmd::Nothing
                        }
                        KeyCode::Down if *focus == SearchFocus::Results => {
                            *selected = (*selected + 1).min(hits.len().saturating_sub(1));
                            Cmd::Nothing
                        }
                        KeyCode::Down if *focus != SearchFocus::Replace && !hits.is_empty() => {
                            *focus = SearchFocus::Results;
                            Cmd::Nothing
                        }
                        KeyCode::Enter if *focus == SearchFocus::Results => hits
                            .get(*selected)
                            .map(|hit| Cmd::OpenContent(hit.path.clone(), hit.line))
                            .unwrap_or(Cmd::Nothing),
                        KeyCode::Enter
                            if matches!(
                                *focus,
                                SearchFocus::Query | SearchFocus::Include | SearchFocus::Exclude
                            ) && !*loading
                                && !query.trim().is_empty() =>
                        {
                            Cmd::StartContentSearch
                        }
                        KeyCode::Backspace if *focus == SearchFocus::Query => {
                            query.pop();
                            mark_dirty(
                                query,
                                hits,
                                selected,
                                truncated,
                                loading,
                                searched,
                                error,
                                dirty_since,
                            );
                            Cmd::Nothing
                        }
                        KeyCode::Backspace if *focus == SearchFocus::Replace => {
                            replace.pop();
                            Cmd::Nothing
                        }
                        KeyCode::Backspace
                            if matches!(*focus, SearchFocus::Include | SearchFocus::Exclude) =>
                        {
                            if *focus == SearchFocus::Include {
                                include.pop();
                            } else {
                                exclude.pop();
                            }
                            mark_dirty(
                                query,
                                hits,
                                selected,
                                truncated,
                                loading,
                                searched,
                                error,
                                dirty_since,
                            );
                            Cmd::Nothing
                        }
                        KeyCode::Char(c)
                            if (!key.modifiers.contains(KeyModifiers::CONTROL)
                                || key.modifiers.contains(KeyModifiers::ALT))
                                && *focus == SearchFocus::Query =>
                        {
                            query.push(c);
                            mark_dirty(
                                query,
                                hits,
                                selected,
                                truncated,
                                loading,
                                searched,
                                error,
                                dirty_since,
                            );
                            Cmd::Nothing
                        }
                        KeyCode::Char(c)
                            if (!key.modifiers.contains(KeyModifiers::CONTROL)
                                || key.modifiers.contains(KeyModifiers::ALT))
                                && *focus == SearchFocus::Replace =>
                        {
                            replace.push(c);
                            Cmd::Nothing
                        }
                        KeyCode::Char(c)
                            if (!key.modifiers.contains(KeyModifiers::CONTROL)
                                || key.modifiers.contains(KeyModifiers::ALT))
                                && matches!(
                                    *focus,
                                    SearchFocus::Include | SearchFocus::Exclude
                                ) =>
                        {
                            if *focus == SearchFocus::Include {
                                include.push(c);
                            } else {
                                exclude.push(c);
                            }
                            mark_dirty(
                                query,
                                hits,
                                selected,
                                truncated,
                                loading,
                                searched,
                                error,
                                dirty_since,
                            );
                            Cmd::Nothing
                        }
                        _ => Cmd::Nothing,
                    }
                }
            }
            // Handled by on_key before it gets here.
            Some(Overlay::GitGraph(_)) => Cmd::Nothing,
            Some(Overlay::Usage) => match key.code {
                KeyCode::Esc | KeyCode::Char('q') => Cmd::Close,
                KeyCode::Char('r') => Cmd::UsageRefresh,
                KeyCode::Down | KeyCode::Char('j') => Cmd::UsageCard(1),
                KeyCode::Up | KeyCode::Char('k') => Cmd::UsageCard(-1),
                KeyCode::Enter | KeyCode::Char(' ') => Cmd::UsageFold(None),
                KeyCode::Left | KeyCode::Char('h') => Cmd::UsageFold(Some(true)),
                KeyCode::Right | KeyCode::Char('l') => Cmd::UsageFold(Some(false)),
                KeyCode::PageDown => Cmd::UsageScroll(10),
                KeyCode::PageUp => Cmd::UsageScroll(-10),
                KeyCode::Home | KeyCode::Char('g') => Cmd::UsageScroll(-10_000),
                _ => Cmd::Nothing,
            },
            Some(Overlay::Tools) => match key.code {
                KeyCode::Esc | KeyCode::Char('q') => Cmd::Close,
                KeyCode::Down | KeyCode::Char('j') => Cmd::ToolsMove(1, 0),
                KeyCode::Up | KeyCode::Char('k') => Cmd::ToolsMove(-1, 0),
                KeyCode::Left | KeyCode::Char('h') => Cmd::ToolsMove(0, -1),
                KeyCode::Right | KeyCode::Char('l') => Cmd::ToolsMove(0, 1),
                KeyCode::PageDown => Cmd::ToolsMove(10, 0),
                KeyCode::PageUp => Cmd::ToolsMove(-10, 0),
                KeyCode::Home | KeyCode::Char('g') => Cmd::ToolsMove(-10_000, 0),
                KeyCode::End | KeyCode::Char('G') => Cmd::ToolsMove(10_000, 0),
                KeyCode::Enter | KeyCode::Char(' ') => Cmd::ToolsToggle,
                KeyCode::Char('a') => Cmd::ToolsApply,
                KeyCode::Char('r') => Cmd::ToolsReload,
                _ => Cmd::Nothing,
            },
            Some(Overlay::ConfirmDelete { path, is_dir }) => match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') => {
                    Cmd::DeleteConfirmed(path.clone(), *is_dir)
                }
                _ => Cmd::Close,
            },
            Some(Overlay::ConfirmSync { target, .. }) => match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') => Cmd::SyncConfirmed(target.clone()),
                _ => Cmd::Close,
            },
            None => Cmd::Nothing,
        };
        match cmd {
            Cmd::Nothing => {}
            Cmd::Close => {
                let closing_search = matches!(self.overlay, Some(Overlay::ContentSearch { .. }));
                // A modal opened from Search resumes it; a plain search close
                // (Esc in the search box) has nothing parked and drops to tree.
                self.overlay = self.suspended_search.take();
                if closing_search && self.merged() {
                    self.sidebar_state = sidebar::update_state(|state| state.search_active = false);
                }
            }
            Cmd::Activate => self.activate_menu_entry(),
            Cmd::ConfirmPrompt => self.confirm_prompt(),
            Cmd::OpenQuick(path) => {
                self.overlay = None;
                self.open_preview(&path);
            }
            Cmd::StartContentSearch => self.start_content_search(),
            Cmd::OpenContent(path, line) => {
                self.open_preview_at(&path, Some(line));
            }
            Cmd::ToggleSetting(index) => self.toggle_setting(index),
            Cmd::AdjustWidth(wider) => self.adjust_sidebar_width(wider),
            Cmd::UsageRefresh => self.fetch_usage(),
            Cmd::UsageCard(delta) => {
                let last = self.usage_headers.len().saturating_sub(1);
                self.usage_cursor = self.usage_cursor.saturating_add_signed(delta).min(last);
                self.usage_snap = true;
            }
            Cmd::UsageFold(fold) => {
                if let Some((_, name)) = self.usage_headers.get(self.usage_cursor).cloned() {
                    self.set_usage_fold(&name, fold);
                }
            }
            Cmd::UsageScroll(delta) => {
                self.usage_scroll = self.usage_scroll.saturating_add_signed(delta);
            }
            Cmd::ToolsMove(rows, cols) => self.tools_move(rows, cols),
            Cmd::ToolsToggle => self.tools_toggle(),
            Cmd::ToolsApply => self.tools_apply(),
            Cmd::ToolsReload => self.fetch_tools(),
            Cmd::AdjustAutoHide(wider) => self.adjust_auto_hide_below(wider),
            Cmd::DeleteConfirmed(path, is_dir) => {
                self.overlay = None;
                match actions::delete(&path, is_dir) {
                    Ok(()) => self.refresh_tree(),
                    Err(err) => self.notice = Some(format!("delete failed: {err}")),
                }
            }
            Cmd::SyncConfirmed(target) => {
                // Resume a Search overlay parked under the prompt (else → tree).
                self.overlay = self.suspended_search.take();
                self.start_git_footer_sync(Some(target));
            }
            Cmd::Picker(action) => self.handle_picker_action(action),
        }
    }

    fn overlay_mouse(&mut self, mouse: MouseEvent) {
        enum Cmd {
            Nothing,
            Close,
            Activate,
            ToggleSetting(usize),
            Reopen(u16, u16),
            Picker(PickerAction),
        }
        let row_count = self.settings_rows().len();
        let cmd = match self.overlay.as_mut() {
            Some(Overlay::Settings {
                selected,
                rect,
                scroll,
            }) => {
                // Rows start just inside the top border (the title renders ON
                // the border, not on its own line).
                let row_at = |row: u16, col: u16| -> Option<usize> {
                    let index = usize::from(row.saturating_sub(rect.y + 1)) + *scroll;
                    (col > rect.x
                        && col < rect.x + rect.width.saturating_sub(1)
                        && row > rect.y
                        && row < rect.y + rect.height.saturating_sub(1)
                        && index < row_count)
                        .then_some(index)
                };
                match mouse.kind {
                    MouseEventKind::Moved => {
                        if let Some(i) = row_at(mouse.row, mouse.column) {
                            *selected = i;
                        }
                        Cmd::Nothing
                    }
                    MouseEventKind::Down(MouseButton::Left) => {
                        match row_at(mouse.row, mouse.column) {
                            Some(i) => {
                                *selected = i;
                                Cmd::ToggleSetting(i)
                            }
                            None if mouse.column >= rect.x
                                && mouse.column < rect.x + rect.width
                                && mouse.row >= rect.y
                                && mouse.row < rect.y + rect.height =>
                            {
                                Cmd::Nothing
                            }
                            None => Cmd::Close,
                        }
                    }
                    _ => Cmd::Nothing,
                }
            }
            Some(Overlay::Menu {
                entries,
                selected,
                rect,
                ..
            }) => {
                let inner = rect.inner(ratatui::layout::Margin::new(1, 1));
                let item_at = |row: u16, col: u16| -> Option<usize> {
                    (col >= inner.x
                        && col < inner.x + inner.width
                        && row >= inner.y
                        && row < inner.y + inner.height)
                        .then(|| usize::from(row - inner.y))
                        .filter(|i| {
                            *i < entries.len() && matches!(entries[*i], MenuEntry::Action(..))
                        })
                };
                match mouse.kind {
                    MouseEventKind::Moved => {
                        if let Some(i) = item_at(mouse.row, mouse.column) {
                            *selected = i;
                        }
                        Cmd::Nothing
                    }
                    MouseEventKind::Down(MouseButton::Left) => {
                        if let Some(i) = item_at(mouse.row, mouse.column) {
                            *selected = i;
                            Cmd::Activate
                        } else {
                            Cmd::Close
                        }
                    }
                    MouseEventKind::Down(MouseButton::Right) => {
                        Cmd::Reopen(mouse.column, mouse.row)
                    }
                    _ => Cmd::Nothing,
                }
            }
            Some(Overlay::BranchPicker(picker)) => Cmd::Picker(picker.mouse(mouse)),
            // Prompts/confirms are keyboard-driven; clicks do nothing.
            _ => Cmd::Nothing,
        };
        match cmd {
            Cmd::Nothing => {}
            Cmd::Close => self.overlay = None,
            Cmd::Activate => self.activate_menu_entry(),
            Cmd::ToggleSetting(index) => self.toggle_setting(index),
            Cmd::Reopen(x, y) => {
                self.overlay = None;
                self.open_context_menu(x, y);
            }
            Cmd::Picker(action) => self.handle_picker_action(action),
        }
    }

    /// Park a live Search overlay so a modal can open over it and be restored
    /// on close, rather than clobbering it (which dropped the user back to the
    /// tree). No-op when the current overlay isn't Search.
    fn suspend_search_for_modal(&mut self) {
        if matches!(self.overlay, Some(Overlay::ContentSearch { .. })) {
            self.suspended_search = self.overlay.take();
        }
    }

    fn open_branch_picker(&mut self) {
        let Some(git) = self.repos.first().cloned() else {
            return;
        };
        match BranchPicker::open(git) {
            Ok(picker) => {
                self.suspend_search_for_modal();
                self.overlay = Some(Overlay::BranchPicker(picker));
            }
            Err(error) => self.notice = Some(error),
        }
    }

    fn handle_picker_action(&mut self, action: PickerAction) {
        match action {
            PickerAction::None => {}
            // Resume a Search overlay parked under the picker (else → tree).
            PickerAction::Close => self.overlay = self.suspended_search.take(),
            PickerAction::Checkout(branch) => {
                let Some(Overlay::BranchPicker(picker)) = self.overlay.take() else {
                    return;
                };
                match picker.git.checkout_branch(&branch) {
                    Ok(()) => {
                        self.notice = Some(format!("switched to {}", branch.name));
                        self.refresh_tree();
                    }
                    Err(error) => self.notice = Some(error),
                }
                self.overlay = self.suspended_search.take();
            }
            PickerAction::Create(name) => {
                let Some(Overlay::BranchPicker(picker)) = self.overlay.take() else {
                    return;
                };
                match picker.git.create_branch(&name) {
                    Ok(()) => {
                        self.notice = Some(format!("created {name}"));
                        self.refresh_tree();
                    }
                    Err(error) => self.notice = Some(error),
                }
                self.overlay = self.suspended_search.take();
            }
        }
    }

    fn sync_git_footer(&mut self) {
        if self.git_syncing.is_some() {
            return;
        }
        let Some(status) = &self.git_footer_status else {
            return;
        };
        if self.sidebar_state.confirm_git_ops {
            let Some(git) = self.repos.first() else {
                return;
            };
            let target = match git.sync_target() {
                Ok(target) => target,
                Err(error) => {
                    self.notice = Some(error);
                    return;
                }
            };
            let prompt = target.prompt(status);
            // A notice would mask the prompt (footer_message shows it first).
            self.notice = None;
            self.suspend_search_for_modal();
            self.overlay = Some(Overlay::ConfirmSync { target, prompt });
        } else if status.has_upstream {
            self.start_git_footer_sync(None);
        } else {
            self.notice = Some("no upstream to sync with".into());
        }
    }

    fn start_git_footer_sync(&mut self, target: Option<SyncTarget>) {
        if self.git_syncing.is_some() {
            return;
        }
        let Some(git) = self.repos.first().cloned() else {
            return;
        };
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let result = match target {
                Some(target) => git.sync_confirmed(&target),
                None => git.sync(),
            };
            let _ = tx.send(result);
        });
        self.git_syncing = Some(rx);
    }

    fn collect_git_sync(&mut self) {
        let Some(rx) = &self.git_syncing else { return };
        match rx.try_recv() {
            Ok(Ok(summary)) => {
                self.git_syncing = None;
                self.notice = Some(summary);
                self.request_decorations(true);
            }
            Ok(Err(error)) => {
                self.git_syncing = None;
                self.notice = Some(error);
            }
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                self.git_syncing = None;
                self.notice = Some("sync failed".into());
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {}
        }
    }

    // ---- Settings modal ----

    /// `e`: open the selected FILE in the editor — the ⚙ custom editor
    /// command, else $HERDR_SIDEBAR_EDITOR / $VISUAL / $EDITOR — in its own
    /// tab, the same path "Use editor on click" takes.
    fn edit_selection(&mut self) {
        let Some(row) = self.selected_row() else {
            self.notice = Some("select a file to edit".into());
            return;
        };
        if row.is_dir {
            self.notice = Some("e opens files; this is a folder".into());
            return;
        }
        if actions::configured_editor().is_none() {
            self.notice = Some("no editor: set EDITOR, or a custom editor in ⚙ settings".into());
            return;
        }
        let path = row.path.clone();
        self.open_custom_editor(&path);
    }

    fn open_custom_editor(&mut self, path: &Path) {
        let Some(pane_id) = self
            .pane_ctl
            .as_ref()
            .map(|control| control.pane_id.clone())
        else {
            self.notice = Some("custom editor needs a herdr pane".into());
            return;
        };
        let name = path
            .file_name()
            .unwrap_or(path.as_os_str())
            .to_string_lossy();
        self.notice = Some(
            match actions::open_in_editor_tab(&pane_id, &self.tree.root_path(), path) {
                Ok(()) => format!("opened in custom editor: {name}"),
                Err(error) => format!("custom editor failed: {error}"),
            },
        );
    }

    /// `t` / the context menu: a new herdr tab with a shell in `dir`.
    fn open_in_new_tab(&mut self, dir: &Path) {
        let Some(pane_id) = self
            .pane_ctl
            .as_ref()
            .map(|control| control.pane_id.clone())
        else {
            self.notice = Some("new tab needs a herdr pane".into());
            return;
        };
        self.notice = Some(match actions::open_in_new_tab(&pane_id, dir) {
            Ok(label) => format!("opened tab: {label}"),
            Err(error) => format!("new tab failed: {error}"),
        });
    }

    fn adjust_auto_hide_below(&mut self, wider: bool) {
        self.sidebar_state = sidebar::update_state(|state| {
            state.auto_hide_below = sidebar::step_auto_hide_below(state.auto_hide_below, wider);
        });
    }

    /// `c` / the context menu: the NATIVE folder picker, on a background
    /// thread so the pane's liveness heartbeat keeps beating while the
    /// dialog is open (a frozen TUI would read as a corpse after 20s).
    #[cfg(any(windows, target_os = "macos"))]
    fn change_folder_dialog(&mut self) {
        if self.picking.is_some() {
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let start = self.tree.root_path();
        std::thread::spawn(move || {
            let _ = tx.send(actions::pick_folder(&start));
        });
        self.picking = Some(rx);
        self.notice = Some("folder picker open… (check your other windows)".into());
    }

    /// No native dialogs here — fall back to the typed prompt.
    #[cfg(not(any(windows, target_os = "macos")))]
    fn change_folder_dialog(&mut self) {
        self.change_folder_prompt();
    }

    /// Collect a finished folder pick, if any (called from the poll loop).
    pub fn poll_picker(&mut self) {
        let Some(rx) = &self.picking else { return };
        match rx.try_recv() {
            Ok(Some(path)) => {
                self.picking = None;
                self.change_folder(&path.display().to_string());
            }
            Ok(None) => {
                self.picking = None;
                self.notice = None;
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {}
            Err(_) => self.picking = None,
        }
    }

    /// `c` / the context menu: prompt for a new root folder, prefilled with
    /// the current one so relative tweaks are quick.
    fn change_folder_prompt(&mut self) {
        self.overlay = Some(Overlay::Prompt {
            title: "Folder".into(),
            input: self.tree.root_path().display().to_string(),
            kind: PromptKind::ChangeFolder,
        });
    }

    /// Re-root everything at `target` (also the PROCESS cwd, so the Source
    /// Control view follows on the next view switch).
    fn change_folder(&mut self, raw: &str) {
        self.change_folder_impl(raw, true);
    }

    fn change_folder_impl(&mut self, raw: &str, manual: bool) {
        let raw = raw.trim();
        if raw.is_empty() {
            self.notice = Some("empty path".into());
            return;
        }
        let expanded = match raw.strip_prefix('~') {
            Some(rest) => {
                let home = std::env::var("USERPROFILE")
                    .or_else(|_| std::env::var("HOME"))
                    .unwrap_or_default();
                format!("{home}{rest}")
            }
            None => raw.to_string(),
        };
        let target = PathBuf::from(&expanded);
        let target = if target.is_relative() {
            self.tree.root_path().join(target)
        } else {
            target
        };
        if !target.is_dir() || std::env::set_current_dir(&target).is_err() {
            self.notice = Some(format!("not a folder: {raw}"));
            return;
        }
        let root = std::env::current_dir().unwrap_or(target);
        if manual && self.sidebar_state.follow_cwd {
            self.sidebar_activity.borrow_mut().mark_manual_folder();
        }
        self.rebuild_at_root(root);
        // Only confirm an explicit folder change; an automatic cwd-follow
        // re-root must not pop an unprompted "folder: …" notice.
        if manual {
            self.notice = Some(format!("folder: {}", self.tree.root_name()));
        }
    }

    fn rebuild_at_root(&mut self, root: PathBuf) {
        let graph_open = matches!(self.overlay, Some(Overlay::GitGraph(_)));
        let activity = std::rc::Rc::clone(&self.sidebar_activity);
        *self = App::new(root, activity);
        if graph_open {
            self.open_git_graph();
        }
    }

    fn confirm_prompt(&mut self) {
        let Some(Overlay::Prompt { input, kind, .. }) = self.overlay.take() else {
            return;
        };
        // Folder changes take a full PATH — they skip the name validation.
        if matches!(kind, PromptKind::ChangeFolder) {
            self.change_folder(&input);
            return;
        }
        if let PromptKind::NewEntry(dir) = &kind {
            let folder = input.trim().ends_with('/');
            let Some(name) = actions::validate_name(input.trim().trim_end_matches('/')) else {
                self.notice = Some("invalid name".into());
                return;
            };
            let result = if folder {
                actions::create_folder(dir, name)
            } else {
                actions::create_file(dir, name)
            };
            match result {
                Ok(created) => {
                    self.tree.expand(dir);
                    self.refresh_tree();
                    if let Some(index) = self.rows.iter().position(|r| r.path == created) {
                        self.select(index);
                    }
                }
                Err(err) => self.notice = Some(format!("failed: {err}")),
            }
            return;
        }
        if matches!(kind, PromptKind::Find) {
            self.apply_find(&input);
            return;
        }
        if matches!(kind, PromptKind::CustomEditor) {
            if sidebar::save_editor_command(&input) {
                self.notice = Some("custom editor saved; Enter still previews files".into());
            } else {
                self.notice = Some("custom editor command must be one non-empty line".into());
            }
            return;
        }
        let Some(name) = actions::validate_name(&input) else {
            self.notice = Some("invalid name".into());
            return;
        };
        let result = match &kind {
            PromptKind::NewFile(dir) => actions::create_file(dir, name),
            PromptKind::NewFolder(dir) => actions::create_folder(dir, name),
            PromptKind::Rename(path) => actions::rename(path, name),
            PromptKind::ChangeFolder => unreachable!("handled above"),
            PromptKind::CustomEditor => unreachable!("handled above"),
            PromptKind::Find | PromptKind::NewEntry(_) => unreachable!("handled above"),
        };
        match result {
            Ok(created) => {
                if let PromptKind::NewFile(dir) | PromptKind::NewFolder(dir) = &kind {
                    self.tree.expand(dir);
                }
                self.refresh_tree();
                if let Some(index) = self.rows.iter().position(|r| r.path == created) {
                    self.select(index);
                }
            }
            Err(err) => self.notice = Some(format!("failed: {err}")),
        }
    }

    /// "Stage Changes" (issue #20): `git add` everything under `path` that
    /// belongs to the repository that OWNS it. The owner is the nearest
    /// enclosing repo, so staging inside a nested checkout stages there — and
    /// staging a parent directory never reaches across the boundary into it
    /// (see [`Git::stage_under`]). Decorations refresh either way, so a failed
    /// stage cannot leave the tree showing something stale; the Source Control
    /// view picks the new index up on its own poll.
    fn stage(&mut self, path: &Path) {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string());
        let result = Git::owner_of(path)
            .and_then(|repo| repo.stage_under(path).map(|done| (done, repo.name())));
        self.notice = Some(match result {
            // A stage that skipped everything needs saying WHY, or the
            // boundary rule reads as a silent no-op.
            Ok((done, _)) if done.count == 0 && done.skipped_nested > 0 => format!(
                "{name}: nothing staged — {} path(s) belong to a nested repo",
                done.skipped_nested
            ),
            Ok((done, _)) if done.count == 0 => format!("nothing to stage in {name}"),
            Ok((done, repo)) if done.count == 1 => format!("staged {name} in {repo}"),
            Ok((done, repo)) => {
                format!("staged {} paths under {name} in {repo}", done.count)
            }
            Err(err) => format!("stage failed: {err}"),
        });
        self.request_decorations(true);
    }

    fn refresh_tree(&mut self) {
        self.tree.refresh();
        self.invalidate_quick_index();
        self.rediscover_repos();
        self.request_decorations(true);
        self.rebuild();
    }

    /// The visible row index at a pane-local mouse row, if it lands on one.
    fn row_at(&self, mouse_row: u16) -> Option<usize> {
        row_index_at(self.body, self.rows.len(), mouse_row)
    }

    /// Run a `/` find: reveal every match (expand the folders above it),
    /// highlight them, and put the cursor on the first one in tree order.
    fn apply_find(&mut self, query: &str) {
        let root = self.tree.root_path();
        let (found, truncated) =
            herdr_sidebar::find::find_paths(&root, query, self.tree.show_hidden, FIND_LIMIT);
        if found.is_empty() {
            self.find = None;
            self.notice = Some(format!("find: no match for \"{}\"", query.trim()));
            return;
        }
        for path in &found {
            let mut dir = path.parent();
            while let Some(d) = dir {
                if !d.starts_with(&root) || d == root {
                    break;
                }
                self.tree.expand(d);
                dir = d.parent();
            }
        }
        self.find = Some(FindState {
            query: query.trim().to_string(),
            matches: found.iter().cloned().collect(),
        });
        self.rebuild();
        self.selected = None;
        self.jump_to_match(true);
        self.notice = Some(format!(
            "find \"{}\": {}{} match{} · n/N next/prev · esc clear",
            query.trim(),
            found.len(),
            if truncated { "+" } else { "" },
            if found.len() == 1 { "" } else { "es" },
        ));
    }

    /// `n` / `N`: the next / previous highlighted row, wrapping around.
    fn jump_to_match(&mut self, forward: bool) {
        let Some(find) = &self.find else { return };
        let hits: Vec<usize> = (0..self.rows.len())
            .filter(|&i| find.matches.contains(&self.rows[i].path))
            .collect();
        let (Some(&first), Some(&last)) = (hits.first(), hits.last()) else {
            return;
        };
        let next = match (self.selected, forward) {
            (None, true) => first,
            (None, false) => last,
            (Some(cur), true) => hits.iter().copied().find(|&i| i > cur).unwrap_or(first),
            (Some(cur), false) => hits
                .iter()
                .rev()
                .copied()
                .find(|&i| i < cur)
                .unwrap_or(last),
        };
        self.select(next);
    }

    /// Tick: an upload just landed (the upload server touched its stamp), so
    /// re-read the tree to show it.
    fn collect_uploads(&mut self) {
        let stamp = std::fs::metadata(herdr_sidebar::upload::stamp_path())
            .and_then(|m| m.modified())
            .ok();
        if stamp.is_some() && stamp != self.upload_seen {
            self.upload_seen = stamp;
            self.refresh_tree();
        }
    }

    /// Where `a` and `p` act: the selected folder, a selected file's
    /// folder, or the root.
    fn target_dir(&self) -> PathBuf {
        match self.selected_row() {
            Some(row) if row.is_dir => row.path.clone(),
            Some(row) => row
                .path
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| self.tree.root_path()),
            None => self.tree.root_path(),
        }
    }

    /// `p`: paste a copy of what `yy` yanked into [`Self::target_dir`].
    fn paste_yanked(&mut self) {
        let Some(source) = self.yanked.clone() else {
            self.notice = Some("nothing yanked (yy first)".into());
            return;
        };
        let dir = self.target_dir();
        let name = source
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let dest = actions::free_copy_name(&dir, &name);
        match actions::copy_recursive(&source, &dest) {
            Ok(()) => {
                self.tree.expand(&dir);
                self.refresh_tree();
                if let Some(index) = self.rows.iter().position(|r| r.path == dest) {
                    self.select(index);
                }
                self.notice = Some(format!(
                    "pasted {}",
                    dest.file_name().unwrap_or_default().to_string_lossy()
                ));
            }
            Err(err) => self.notice = Some(format!("paste failed: {err}")),
        }
    }

    /// `3` / the activity bar: the commit graph of the folder's repository.
    pub fn open_git_graph(&mut self) {
        if matches!(self.overlay, Some(Overlay::GitGraph(_))) {
            return;
        }
        self.suspended_search = None;
        self.overlay = Some(Overlay::GitGraph(Box::new(
            super::graph_view::GraphView::new(self.tree.root_path()),
        )));
    }

    fn graph_action(&mut self, action: super::graph_view::GraphAction) {
        use super::graph_view::GraphAction;
        match action {
            GraphAction::None => {}
            GraphAction::Close => {
                self.overlay = None;
                if self.merged() {
                    self.sidebar_state = sidebar::update_state(|state| {
                        state.set_activity(sidebar::Activity::Explorer);
                    });
                }
            }
            GraphAction::Copy(hash) => {
                let short: String = hash.chars().take(7).collect();
                self.notice = Some(match actions::copy_to_clipboard(&hash) {
                    Ok(_) => format!(" copied {short}"),
                    Err(err) => format!(" copy failed: {err}"),
                });
            }
            GraphAction::OpenShow { root, hash } => {
                let Some(pane_id) = self.pane_ctl.as_ref().map(|c| c.pane_id.clone()) else {
                    self.notice = Some(" diff needs the preview pane".into());
                    return;
                };
                let payload = herdr_sidebar::viewer::show_request(&root, &hash, None);
                let doc_key = herdr_sidebar::viewer::doc_key_for_show(&root, &hash, None);
                match herdr_sidebar::viewer::open_in_pane(&pane_id, &root, &doc_key, &payload) {
                    Ok(target) => self.last_preview = Some((doc_key, target)),
                    Err(e) => self.notice = Some(format!(" {e}")),
                }
            }
        }
    }

    fn selected_row(&self) -> Option<&Row> {
        self.rows.get(self.selected?)
    }

    fn select(&mut self, index: usize) {
        if !self.rows.is_empty() {
            self.selected = Some(index.min(self.rows.len() - 1));
            self.snap = true;
            self.persist_tree();
        }
    }

    fn clear_selection(&mut self) {
        if self.selected.take().is_some() {
            self.hovered = None;
            self.last_click = None;
            self.persist_tree();
        }
    }

    /// Publish this root's tree shape and selection. Other same-root sidebars
    /// adopt it during their next idle tick.
    fn persist_tree(&self) {
        sidebar::save_tree_state(
            &self.tree.root_path(),
            &sidebar::TreeState {
                expanded: self.tree.expanded_paths(),
                selected: self.selected_row().map(|r| r.path.clone()),
            },
        );
    }

    fn move_by(&mut self, delta: isize) {
        if self.rows.is_empty() {
            return;
        }
        // First keyboard step on a selection-less list picks the first row.
        let Some(current) = self.selected else {
            self.select(0);
            return;
        };
        let next = (current as isize + delta).clamp(0, self.rows.len().saturating_sub(1) as isize);
        self.select(next as usize);
    }

    /// Wheel: move the VIEW only — the selection stays where it is.
    fn scroll_view(&mut self, delta: isize) {
        let max = self.rows.len().saturating_sub(1) as isize;
        self.scroll = (self.scroll as isize + delta).clamp(0, max) as usize;
    }

    /// Right/l: expand a collapsed directory, step into an expanded one.
    fn expand_or_enter(&mut self) {
        let Some(row) = self.selected_row() else {
            return;
        };
        if !row.is_dir {
            return;
        }
        if row.expanded {
            // First child, if any, sits directly below at depth + 1.
            let index = self.selected.unwrap_or(0);
            if self
                .rows
                .get(index + 1)
                .is_some_and(|next| next.depth == row.depth + 1)
            {
                self.select(index + 1);
            }
        } else {
            let path = row.path.clone();
            self.tree.expand(&path);
            self.rebuild();
        }
    }

    /// Left/h: collapse an expanded directory, otherwise jump to the parent row.
    fn collapse_or_parent(&mut self) {
        let Some(row) = self.selected_row() else {
            return;
        };
        if row.is_dir && row.expanded {
            let path = row.path.clone();
            self.tree.collapse(&path);
            self.rebuild();
            return;
        }
        let index = self.selected.unwrap_or(0);
        let depth = row.depth;
        if depth == 0 {
            return;
        }
        if let Some(parent) = self.rows[..index]
            .iter()
            .rposition(|r| r.depth == depth - 1)
        {
            self.select(parent);
        }
    }

    fn toggle(&mut self) {
        let Some(row) = self.selected_row() else {
            return;
        };
        let path = row.path.clone();
        if !row.is_dir {
            // Enter on a file opens the zoomed preview, like clicking it.
            self.open_preview(&path);
            return;
        }
        self.tree.toggle(&path);
        self.rebuild();
    }

    /// Recompute visible rows, keeping the selection on the same path when it
    /// still exists (else the nearest valid index).
    fn rebuild(&mut self) {
        self.hovered = None;
        rebuild_tree_rows(
            &mut self.tree,
            &mut self.rows,
            &mut self.selected,
            &mut self.scroll,
        );
        self.persist_tree();
    }

    /// Switch icon themes and REMEMBER it — an auto-detected theme that
    /// guessed wrong (font installed but not selected, or vice versa) must
    /// stay corrected across restarts.
    fn set_theme(&mut self, theme: IconTheme) {
        self.theme = theme;
        self.sidebar_state = sidebar::update_state(|state| state.icons = Some(theme));
    }

    /// The persisted "show hotkeys in the footer" setting.
    fn show_hotkeys(&self) -> bool {
        self.sidebar_state.show_hotkeys
    }

    /// Esc: close the preview pane in this tab, if one is open.
    fn close_preview(&mut self) {
        if let Some(pane_id) = self.pane_ctl.as_ref().map(|c| c.pane_id.clone())
            && let Some(notice) = herdr_sidebar::viewer::close_in_tab(&pane_id)
        {
            self.notice = Some(notice);
        }
    }
}

fn content_line_match_ranges(
    line: &str,
    query: &str,
    options: SearchOptions,
    pattern: Option<&Regex>,
) -> Vec<(usize, usize)> {
    if let Some(pattern) = pattern {
        return pattern
            .find_iter(line)
            .filter(|found| !found.is_empty())
            .map(|found| (found.start(), found.end()))
            .collect();
    }
    literal_match_ranges(line, query, options)
}

fn literal_match_ranges(line: &str, query: &str, options: SearchOptions) -> Vec<(usize, usize)> {
    if query.is_empty() {
        return Vec::new();
    }
    if options.match_case {
        return line
            .match_indices(query)
            .filter_map(|(start, matched)| {
                let end = start + matched.len();
                word_boundary_matches(line, start, end, options.whole_word).then_some((start, end))
            })
            .collect();
    }

    let lowered = line.to_lowercase();
    let mut source_by_lowered_character = Vec::new();
    for (source_start, character) in line.char_indices() {
        let source_range = (source_start, source_start + character.len_utf8());
        source_by_lowered_character.extend(std::iter::repeat_n(
            source_range,
            character.to_lowercase().count(),
        ));
    }
    let mut lowered_boundaries = lowered
        .char_indices()
        .map(|(index, _)| index)
        .collect::<Vec<_>>();
    lowered_boundaries.push(lowered.len());
    if source_by_lowered_character.len() + 1 != lowered_boundaries.len() {
        return Vec::new();
    }
    let needle = query.to_lowercase();
    let mut ranges = Vec::new();
    for (lowered_start, matched) in lowered.match_indices(&needle) {
        let lowered_end = lowered_start + matched.len();
        if !word_boundary_matches(&lowered, lowered_start, lowered_end, options.whole_word) {
            continue;
        }
        let Ok(first) = lowered_boundaries.binary_search(&lowered_start) else {
            continue;
        };
        let Ok(after_last) = lowered_boundaries.binary_search(&lowered_end) else {
            continue;
        };
        if first >= after_last {
            continue;
        }
        let range = (
            source_by_lowered_character[first].0,
            source_by_lowered_character[after_last - 1].1,
        );
        if ranges.last() != Some(&range) {
            ranges.push(range);
        }
    }
    ranges
}

fn word_boundary_matches(haystack: &str, start: usize, end: usize, whole_word: bool) -> bool {
    if !whole_word {
        return true;
    }
    let before = haystack[..start].chars().next_back();
    let after = haystack[end..].chars().next();
    !before.is_some_and(search_word_char) && !after.is_some_and(search_word_char)
}

fn content_hit_context(line: &str, ranges: &[(usize, usize)]) -> (String, Vec<(usize, usize)>) {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return (String::new(), Vec::new());
    }
    let start = line.len() - line.trim_start().len();
    let end = start + trimmed.len();
    let ranges = ranges
        .iter()
        .filter_map(|&(match_start, match_end)| {
            if match_start >= end || match_end <= start {
                return None;
            }
            let match_start = match_start.max(start);
            let match_end = match_end.min(end);
            Some((match_start - start, match_end - start))
        })
        .collect();
    (trimmed.replace('\t', " "), ranges)
}

fn search_word_char(character: char) -> bool {
    character.is_alphanumeric() || character == '_'
}

fn quick_matches(files: &[QuickFile], query: &str) -> Vec<usize> {
    if query.is_empty() {
        return (0..files.len()).collect();
    }
    let query_lower = query.to_lowercase();
    let mut ranked = files
        .iter()
        .enumerate()
        .filter_map(|(index, file)| {
            fuzzy_score_lowercased(&query_lower, &file.label_lower).map(|score| (index, score))
        })
        .collect::<Vec<_>>();
    ranked.sort_by(|(left_index, left_score), (right_index, right_score)| {
        right_score
            .cmp(left_score)
            .then_with(|| {
                files[*left_index]
                    .label
                    .len()
                    .cmp(&files[*right_index].label.len())
            })
            .then_with(|| files[*left_index].label.cmp(&files[*right_index].label))
    });
    ranked.into_iter().map(|(index, _)| index).collect()
}

fn fuzzy_score_lowercased(query: &str, candidate: &str) -> Option<i64> {
    if query.is_empty() {
        return Some(0);
    }
    let mut wanted = query.chars();
    let mut current = wanted.next()?;
    let mut score = 0i64;
    let mut previous_match = None;
    let mut previous_char = None;
    for (index, ch) in candidate.chars().enumerate() {
        if ch == current {
            score += 10;
            if previous_match == Some(index.saturating_sub(1)) {
                score += 8;
            }
            if index == 0
                || previous_char
                    .is_some_and(|before| matches!(before, '/' | '\\' | '-' | '_' | '.'))
            {
                score += 6;
            }
            previous_match = Some(index);
            match wanted.next() {
                Some(next) => current = next,
                None => return Some(score - candidate.chars().count() as i64),
            }
        }
        previous_char = Some(ch);
    }
    None
}

fn truncate_path_tail(label: &str, max: usize) -> String {
    let width = Span::raw(label).width();
    if width <= max {
        return label.to_string();
    }
    if max == 0 {
        return String::new();
    }
    let mut used = 1;
    let mut reversed = Vec::new();
    for ch in label.chars().rev() {
        let char_width = ch.width().unwrap_or(0);
        if used + char_width > max {
            break;
        }
        used += char_width;
        reversed.push(ch);
    }
    let tail = reversed.into_iter().rev().collect::<String>();
    format!("…{tail}")
}

/// The right-aligned decoration for a status letter (issue #19): the letter
/// itself for a file, a filled dot for a directory whose DESCENDANTS changed
/// (VS Code's dirty-folder badge), and nothing at all for ignored paths —
/// those are conveyed by the dimmed name instead.
fn deco_marker(letter: char, is_dir: bool) -> Option<String> {
    match letter {
        'I' => None,
        _ if is_dir => Some("●".to_string()),
        c => Some(c.to_string()),
    }
}

/// The name's style for a decoration. Decorations are FOREGROUND-only on
/// purpose: selection and hover own the background, so a decorated row stays
/// readable when it is also the selected one.
fn deco_name_style(letter: Option<char>) -> Style {
    match letter {
        Some('I') => Style::default().dim(),
        Some(c) => Style::default().fg(status_color(c)),
        None => Style::default(),
    }
}

#[allow(clippy::too_many_arguments)]
fn row_item(
    row: &Row,
    theme: IconTheme,
    hovered: bool,
    selected: bool,
    matched: bool,
    deco: Option<char>,
    width: u16,
    marquee: Option<std::time::Duration>,
) -> ListItem<'static> {
    let mut line = row_line(row, theme, deco, width, marquee);
    if matched {
        // A `/` find match: bold + underlined name in the "modified" colour.
        // Foreground-only like decorations, so the selection bg still shows.
        for span in &mut line.spans {
            if span.content.trim() == row.name {
                span.style = span
                    .style
                    .fg(palette().modified)
                    .add_modifier(Modifier::BOLD | Modifier::UNDERLINED);
            }
        }
    }
    let item = ListItem::new(line);
    match row_bg(hovered, selected) {
        Some(style) => item.style(style),
        None => item,
    }
}

/// The selection / hover BACKGROUND for a row, if any. Kept apart from the
/// content so a git decoration (foreground-only) can never collide with it.
fn row_bg(hovered: bool, selected: bool) -> Option<Style> {
    if selected {
        Some(selection_style(true))
    } else if hovered {
        // Subtler than the selection bg — hover is a hint, not a choice.
        Some(hover_style())
    } else {
        None
    }
}

/// One tree row's content: indent, chevron, icon, name, and the right-aligned
/// git decoration.
/// Cells left for the name once the indent, chevron, icon and any git marker
/// have theirs — the same arithmetic [`row_line`] lays the row out with.
fn name_avail(row: &Row, theme: IconTheme, deco: Option<char>, width: u16) -> usize {
    let icon = icon(theme, &row.name, row.is_dir, row.expanded);
    let prefix = row.depth * 2 + 2 + Span::raw(format!("{} ", icon.glyph)).width();
    let marker = deco.and_then(|letter| deco_marker(letter, row.is_dir && !row.is_symlink));
    let tail = if marker.is_some() { 4 } else { 0 };
    usize::from(width).saturating_sub(prefix + tail)
}

/// Whether `row`'s name is cut off at `width` (and so worth a marquee).
fn name_overflows(row: &Row, theme: IconTheme, deco: Option<char>, width: u16) -> bool {
    Span::raw(row.name.as_str()).width() > name_avail(row, theme, deco, width)
}

const MARQUEE_START_PAUSE: u128 = 800;
const MARQUEE_STEP: u128 = 150;
/// What separates the end of the name from its next lap in the ticker.
const MARQUEE_GAP: &str = "   ·   ";

/// Cells into the endless ticker (`name·name·…`, one lap = `lap` cells) to
/// start the window at, `elapsed` into the marquee: a short hold so the start
/// of the name can be read, then one cell per step, round and round.
fn marquee_offset(elapsed: std::time::Duration, lap: usize) -> usize {
    let t = elapsed.as_millis();
    if lap == 0 || t < MARQUEE_START_PAUSE {
        return 0;
    }
    (((t - MARQUEE_START_PAUSE) / MARQUEE_STEP) as usize) % lap
}

/// The `avail`-cell window of `name` starting `offset` cells in (a wide
/// character straddling the start is skipped whole, never split).
fn marquee_window(name: &str, offset: usize, avail: usize) -> String {
    let (mut skipped, mut used, mut out) = (0, 0, String::new());
    for c in name.chars() {
        let w = c.width().unwrap_or(0);
        if skipped < offset {
            skipped += w;
            continue;
        }
        if used + w > avail {
            break;
        }
        out.push(c);
        used += w;
    }
    out
}

/// One tree row; `marquee` (time since the row became active) scrolls a
/// name too long for the row instead of ellipsizing it.
fn row_line(
    row: &Row,
    theme: IconTheme,
    deco: Option<char>,
    width: u16,
    marquee: Option<std::time::Duration>,
) -> Line<'static> {
    let indent = "  ".repeat(row.depth);
    let arrow = if row.is_dir {
        if row.expanded { "▾ " } else { "▸ " }
    } else {
        "  "
    };
    let icon = icon(theme, &row.name, row.is_dir, row.expanded);
    let icon_style = ui_icon_style(icon.rgb);
    // Folder and file names share the default foreground, like VS Code — the
    // chevron and icon carry the distinction. Accent-on-gray (the old blue
    // names) was hard to read against the selection/hover backgrounds. A git
    // status recolors the name on top of that.
    let mut spans = vec![
        Span::styled(format!("{indent}{arrow}"), Style::default().dim()),
        Span::styled(format!("{} ", icon.glyph), icon_style),
    ];
    let marker = deco.and_then(|letter| deco_marker(letter, row.is_dir && !row.is_symlink));
    // Row anatomy with a marker: [prefix][name][pad][marker][2 trailing]. The
    // two trailing cells keep the marker clear of the overflow scrollbar,
    // which overdraws the very last column; the name yields the 4 cells that
    // leaves (gap + marker + 2), so a narrow pane ellipsizes the NAME instead
    // of losing the status.
    let tail = if marker.is_some() { 4 } else { 0 };
    let used: usize = spans.iter().map(Span::width).sum();
    let avail = usize::from(width).saturating_sub(used + tail);
    let name_cells = Span::raw(row.name.as_str()).width();
    let name = match marquee {
        Some(elapsed) if name_cells > avail => {
            // Two laps back to back, so every window of one lap is in it.
            let ticker = format!("{}{MARQUEE_GAP}{}", row.name, row.name);
            let lap = name_cells + Span::raw(MARQUEE_GAP).width();
            marquee_window(&ticker, marquee_offset(elapsed, lap), avail)
        }
        _ => truncate_to(row.name.clone(), avail),
    };
    let name_width = Span::raw(name.as_str()).width();
    spans.push(Span::styled(name, deco_name_style(deco)));
    if let Some(marker) = marker {
        let pad = usize::from(width).saturating_sub(used + name_width + 3);
        spans.push(Span::raw(" ".repeat(pad)));
        spans.push(Span::styled(
            marker,
            Style::default()
                .fg(status_color(deco.unwrap_or(' ')))
                .add_modifier(Modifier::BOLD),
        ));
        spans.push(Span::raw("  "));
    }
    Line::from(spans)
}

/// The header path for `root`: inside a git project `<repo>/<rel>` (just
/// `<repo>` at its top), found by walking up to the nearest `.git` (a folder,
/// or a worktree's / submodule's `.git` file); elsewhere the path with the
/// home folder shown as `~`.
fn header_path(root: &Path) -> String {
    let repo = root.ancestors().find(|dir| dir.join(".git").exists());
    if let Some(repo) = repo {
        let name = repo
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| repo.display().to_string());
        let rel = root.strip_prefix(repo).unwrap_or(Path::new(""));
        return if rel.as_os_str().is_empty() {
            name
        } else {
            format!("{name}/{}", rel.display())
        };
    }
    let home = std::env::var_os("HOME").map(PathBuf::from);
    match home.as_deref().and_then(|h| root.strip_prefix(h).ok()) {
        Some(rel) if rel.as_os_str().is_empty() => "~".into(),
        Some(rel) => format!("~/{}", rel.display()),
        None => root.display().to_string(),
    }
}

/// `s` cut to `max` cells from the LEFT (`…` + its tail), so a long path
/// keeps the folder you are in visible.
fn truncate_left(s: &str, max: usize) -> String {
    if Span::raw(s).width() <= max {
        return s.to_string();
    }
    if max < 2 {
        return String::new();
    }
    let mut tail: Vec<char> = Vec::new();
    let mut used = 1; // the ellipsis
    for c in s.chars().rev() {
        let w = c.width().unwrap_or(0);
        if used + w > max {
            break;
        }
        tail.push(c);
        used += w;
    }
    std::iter::once('…').chain(tail.into_iter().rev()).collect()
}

/// Folded Usage cards, one service name per line, shared by every sidebar.
fn usage_folded_path() -> PathBuf {
    herdr_sidebar::rundir::dir("usage").join("folded")
}

fn load_usage_folded() -> std::collections::HashSet<String> {
    std::fs::read_to_string(usage_folded_path())
        .unwrap_or_default()
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect()
}

fn save_usage_folded(folded: &std::collections::HashSet<String>) {
    let path = usage_folded_path();
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let mut names: Vec<&str> = folded.iter().map(String::as_str).collect();
    names.sort_unstable();
    let _ = std::fs::write(path, names.join("\n"));
}

/// How long the Usage view trusts an answer before fetching again.
const USAGE_REFRESH: std::time::Duration = std::time::Duration::from_secs(60);

/// `90s` → `1m`, `7500s` → `2h 5m`, `360000s` → `4d 4h`.
fn short_duration(secs: i64) -> String {
    let secs = secs.max(0);
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else if secs < 86_400 {
        format!("{}h {}m", secs / 3600, secs % 3600 / 60)
    } else {
        format!("{}d {}h", secs / 86_400, secs % 86_400 / 3600)
    }
}

/// Severity colour for a used percentage (or an exhausted window).
fn usage_color(used: f64, limited: bool) -> Color {
    if limited || used >= 95.0 {
        palette().deleted
    } else if used >= 80.0 {
        Color::Indexed(208)
    } else if used >= 50.0 {
        palette().modified
    } else {
        palette().added
    }
}

/// A `cells`-wide gauge (`▰` used, `▱` left). Filled cells count the used
/// fraction, rounded down so the gauge never claims more than the plan used.
fn usage_bar(used: f64, cells: usize, color: Color) -> Vec<Span<'static>> {
    let exact = used.clamp(0.0, 100.0) / 100.0 * cells as f64;
    let full = (exact.floor() as usize).min(cells);
    (0..cells)
        .map(|cell| {
            if cell < full {
                Span::styled("▰", Style::default().fg(color))
            } else {
                Span::styled("▱", Style::default().dim())
            }
        })
        .collect()
}

/// Display aliases without leaking the raw identity into every card. The original
/// account string remains untouched in Provider (and in --usage evidence).
fn usage_account_name(account: Option<&str>) -> String {
    let Some(account) = account.filter(|s| !s.trim().is_empty()) else {
        return "Account".into();
    };
    let parts: Vec<_> = account.split(" · ").map(str::trim).collect();
    if let Some(email) = parts.iter().position(|part| part.contains('@')) {
        if email > 0 {
            return parts[..email].join(" · ");
        }
        return parts[0].into();
    }
    account.trim().into()
}

fn usage_plan_name(plan: &str, service: &str) -> String {
    let plan = plan.trim();
    let plan = plan.strip_prefix(service).unwrap_or(plan).trim();
    let plan = plan.strip_prefix("ChatGPT ").unwrap_or(plan).trim();
    match plan.to_ascii_lowercase().as_str() {
        "plus" => "Plus".into(),
        "team" => "Team".into(),
        "pro" => "Pro".into(),
        "free" => "Free".into(),
        _ => plan.into(),
    }
}

/// Shorten source metadata only in the TUI. Keep the source's wall-clock time,
/// not a guessed timezone conversion; malformed timestamps remain explicit.
fn usage_note(note: &str, numeric: bool) -> String {
    // Fresh Magpie data needs no timestamp on every card; show it only when it
    // explains a warning (stale data or a cache problem).
    let flagged = note
        .split(" · ")
        .any(|p| matches!(p.trim(), "stale" | "cache unavailable"));
    note.split(" · ")
        .filter_map(|part| {
            let part = part.trim();
            if part == "updating" || (!flagged && part.starts_with("Magpie readAt:")) {
                return None;
            }
            if numeric
                && !part.starts_with("Magpie readAt:")
                && part.to_ascii_lowercase().ends_with(": unknown")
            {
                return None;
            }
            if let Some(raw) = part.strip_prefix("Magpie readAt: ") {
                let time = raw.split_once('T').map(|(_, time)| time);
                let hhmm = time.and_then(|time| time.get(..5)).filter(|time| {
                    let bytes = time.as_bytes();
                    bytes[2] == b':'
                        && bytes
                            .iter()
                            .enumerate()
                            .all(|(i, c)| i == 2 || c.is_ascii_digit())
                        && time[..2].parse::<u8>().is_ok_and(|h| h < 24)
                        && time[3..].parse::<u8>().is_ok_and(|m| m < 60)
                });
                return Some(match hhmm {
                    Some(time) => format!("Magpie · updated {time}"),
                    None => "Magpie · update time unknown".into(),
                });
            }
            (!part.is_empty()).then(|| part.to_string())
        })
        .collect::<Vec<_>>()
        .join(" · ")
}

fn usage_window_label(label: &str) -> String {
    let short = |l: &str| -> Option<&'static str> {
        Some(match l.to_ascii_lowercase().as_str() {
            "5 hours" | "5 hour" | "5h" => "5h",
            "7 days" | "7 day" | "7d" | "weekly" => "7d",
            "daily" | "24 hours" => "24h",
            _ => return None,
        })
    };
    // Put the period first so a narrow pane doesn't clip the difference
    // between windows for the same pool. Magpie can put it on either side.
    if let Some((left, right)) = label.split_once(" · ") {
        if let Some(period) = short(left.trim()) {
            return format!("{period} {}", right.trim());
        }
        if let Some(period) = short(right.trim()) {
            return format!("{period} {}", left.trim());
        }
    }
    short(label).map_or_else(|| label.to_string(), str::to_string)
}

// 36 gauge cells: the width the Usage view was designed around.
const USAGE_BAR_CELLS: usize = 36;

/// A service band, then compact account sections. Percentages always mean USED;
/// each numeric window is a summary row (label, percentage, reset) over a row
/// of gauge cells.
fn usage_card(
    group: &[&herdr_sidebar::usage::Provider],
    width: usize,
    now: i64,
    folded: bool,
    selected: bool,
) -> Vec<Line<'static>> {
    let Some(first) = group.first() else {
        return Vec::new();
    };
    let width = width.max(1);
    let band = Style::default().bg(palette().selection_bg);
    let chevron = if folded { "▸" } else { "▾" };
    let title = truncate_to(format!(" {chevron} {}", first.name), width);
    let count = if group.len() == 1 {
        "1 account".into()
    } else {
        format!("{} accounts", group.len())
    };
    let mut head = vec![Span::styled(
        title,
        if selected {
            band.fg(palette().header_accent).bold()
        } else {
            band.bold()
        },
    )];
    let remaining = width.saturating_sub(head.iter().map(Span::width).sum::<usize>());
    if remaining > count.len() {
        head.push(Span::styled(" ".repeat(remaining - count.len()), band));
        head.push(Span::styled(count, band.dim()));
    }
    let mut lines = vec![Line::from(head)];
    if folded {
        return lines;
    }
    let content_width = width.saturating_sub(2).max(1);
    for (index, provider) in group.iter().enumerate() {
        if index > 0 {
            lines.push(Line::styled(
                format!(" {}", "─".repeat(width.saturating_sub(2))),
                Style::default().dim(),
            ));
        }
        let name = usage_account_name(provider.account.as_deref());
        let plan = provider
            .plan
            .as_deref()
            .map(|p| usage_plan_name(p, provider.name))
            .unwrap_or_default();
        let badge_width = if plan.is_empty() {
            0
        } else {
            plan.chars()
                .count()
                .min(content_width / 2)
                .saturating_add(2)
        };
        // ` ◀`: the account requests are being served from now.
        let marker = if provider.active { " ◀" } else { "" };
        let name_width = content_width
            .saturating_sub(badge_width + usize::from(badge_width > 0) + marker.chars().count())
            .max(1);
        let mut account = vec![
            Span::raw(" "),
            Span::styled(
                truncate_to(name, name_width),
                Style::default().fg(palette().header_accent).bold(),
            ),
        ];
        if provider.active {
            account.push(Span::styled(
                marker,
                Style::default().fg(palette().usage_active).bold(),
            ));
        }
        if badge_width > 0 && width > 6 {
            account.push(Span::raw(" "));
            account.push(Span::styled(
                format!(" {} ", truncate_to(plan, badge_width.saturating_sub(2))),
                Style::default()
                    .bg(palette().muted_button_bg)
                    .fg(palette().muted_button_fg),
            ));
        }
        lines.extend(herdr_sidebar::wrap::wrap_line(&Line::from(account), width));
        if let Some(err) = &provider.error {
            lines.extend(herdr_sidebar::wrap::wrap_line(
                &Line::styled(format!(" ! {err}"), Style::default().fg(palette().deleted)),
                width,
            ));
        }
        let numeric = provider
            .windows
            .iter()
            .any(|w| w.used.is_finite() && (0.0..=100.0).contains(&w.used));
        if !numeric {
            lines.push(Line::styled(
                truncate_to("  Usage unknown".into(), width),
                Style::default().fg(palette().modified),
            ));
        }
        if let Some(note) = &provider.note {
            let note = usage_note(note, numeric);
            if !note.is_empty() {
                let style = if note.to_ascii_lowercase().contains("stale") {
                    Style::default().fg(palette().modified)
                } else {
                    Style::default().dim()
                };
                lines.extend(herdr_sidebar::wrap::wrap_line(
                    &Line::styled(format!(" {note}"), style),
                    width,
                ));
            }
        }
        // One column for the labels so the percentages line up, with room on
        // both sides instead of gluing the text to the gauge.
        let label_width = provider
            .windows
            .iter()
            .filter(|w| w.used.is_finite() && (0.0..=100.0).contains(&w.used))
            .map(|w| usage_window_label(&w.label).chars().count())
            .max()
            .unwrap_or(0)
            .min(width.saturating_sub(6 + 2 + 6));
        let window_count = provider.windows.len();
        for (index, w) in provider.windows.iter().enumerate() {
            if !w.used.is_finite() || !(0.0..=100.0).contains(&w.used) {
                lines.extend(herdr_sidebar::wrap::wrap_line(
                    &Line::styled(
                        format!(" ! {}: invalid usage", w.label),
                        Style::default().fg(palette().modified),
                    ),
                    width,
                ));
                continue;
            }
            let color = usage_color(w.used, w.limited);
            let pct = format!("{:.0}%", w.used);
            let status = if w.limited { " !" } else { "" };
            let last = index + 1 == window_count;
            let tree = if last { "   └─ " } else { "   ├─ " };
            let label = truncate_to(usage_window_label(&w.label), label_width.max(1));
            let label_pad = label_width.saturating_sub(label.chars().count());
            let reset = w
                .resets_at
                .map(|reset| format!("reset {}", short_duration(reset - now).replace(' ', "")))
                .unwrap_or_default();
            // Summary: tree, label column, two spaces, the used percentage,
            // then the reset time at the right edge when it fits.
            let left = format!("{tree}{label}{}  {pct}{status}", " ".repeat(label_pad));
            let left_width = Span::raw(left.as_str()).width();
            let mut row = vec![Span::styled(left, Style::default().fg(color).bold())];
            if !reset.is_empty() && left_width + reset.len() + 1 < width {
                row.push(Span::raw(" ".repeat(width - left_width - reset.len())));
                row.push(Span::styled(reset, Style::default().dim()));
            }
            lines.extend(herdr_sidebar::wrap::wrap_line(&Line::from(row), width));
            // The gauge keeps the whole next row, indented under the labels.
            let indent = if last { "       " } else { "   │   " };
            let indent_width = Span::raw(indent).width();
            let cells = width.saturating_sub(indent_width).min(USAGE_BAR_CELLS);
            let mut gauge = vec![Span::styled(indent, Style::default().dim())];
            gauge.extend(usage_bar(w.used, cells, color));
            lines.push(Line::from(gauge));
        }
    }
    lines
}

/// Keep a marquee's start time while the same row stays active; restart it
/// when another row becomes active; drop it when none is.
fn track_marquee(slot: &mut Option<(PathBuf, std::time::Instant)>, path: Option<PathBuf>) {
    match (slot.as_ref(), path) {
        (Some((current, _)), Some(path)) if *current == path => {}
        (_, Some(path)) => *slot = Some((path, std::time::Instant::now())),
        (_, None) => *slot = None,
    }
}

/// Next selectable (non-separator) menu index in `direction`, staying put at
/// the ends.
fn step_menu(entries: &[MenuEntry], from: usize, direction: isize) -> usize {
    let mut index = from as isize;
    loop {
        index += direction;
        if index < 0 || index >= entries.len() as isize {
            return from;
        }
        if matches!(entries[index as usize], MenuEntry::Action(..)) {
            return index as usize;
        }
    }
}

/// VS Code's creation target for the title-bar New File / New Folder buttons:
/// a selected folder itself, a selected file's parent, or the workspace root
/// when nothing is selected.
fn create_target_dir(selected: Option<&Row>, root: PathBuf) -> PathBuf {
    match selected {
        Some(row) if row.is_dir => row.path.clone(),
        Some(row) => row.path.parent().map(Path::to_path_buf).unwrap_or(root),
        None => root,
    }
}

/// True when a click at pane-local `column` lands on a row's disclosure
/// chevron (the two cells right after the depth indent).
fn hits_chevron(column: u16, depth: usize) -> bool {
    let start = (depth * 2) as u16;
    (start..start + 2).contains(&column)
}

fn folder_click_toggles(on_chevron: bool, double: bool) -> bool {
    on_chevron || !double
}

/// The row index at a pane-local mouse row given the last-drawn body
/// geometry, if it lands on an actual row.
fn row_index_at(body: BodyGeom, row_count: usize, mouse_row: u16) -> Option<usize> {
    if mouse_row < body.top || mouse_row >= body.top + body.height {
        return None;
    }
    let index = body.offset + usize::from(mouse_row - body.top);
    (index < row_count).then_some(index)
}

fn apply_shared_tree_state(
    tree: &mut Tree,
    rows: &mut Vec<Row>,
    selected: &mut Option<usize>,
    scroll: &mut usize,
    mut shared: sidebar::TreeState,
) -> bool {
    let root = tree.root_path();
    shared.expanded.retain(|path| path.starts_with(&root));
    shared.expanded.sort();
    shared.expanded.dedup();

    let current_selection = selected.and_then(|index| rows.get(index).map(|row| row.path.clone()));
    let expansion_changed = tree.expanded_paths() != shared.expanded;
    if expansion_changed {
        tree.set_expanded(shared.expanded);
        *rows = tree.rows();
    }

    let desired_selection = match shared.selected {
        Some(path) => rows.iter().position(|row| row.path == path).or_else(|| {
            current_selection
                .as_ref()
                .and_then(|path| rows.iter().position(|row| &row.path == path))
        }),
        None => None,
    };
    let desired_path = desired_selection.and_then(|index| rows.get(index).map(|row| &row.path));
    let selection_changed = current_selection.as_ref() != desired_path;
    if selection_changed {
        *selected = desired_selection;
    }
    if !expansion_changed && !selection_changed {
        return false;
    }
    *scroll = if rows.is_empty() {
        0
    } else {
        (*scroll).min(rows.len() - 1)
    };
    true
}

fn rebuild_tree_rows(
    tree: &mut Tree,
    rows: &mut Vec<Row>,
    selected: &mut Option<usize>,
    scroll: &mut usize,
) {
    let selected_path = selected.and_then(|index| rows.get(index).map(|row| row.path.clone()));
    *rows = tree.rows();
    if rows.is_empty() {
        *selected = None;
        *scroll = 0;
        return;
    }
    if let Some(path) = selected_path {
        let index = rows
            .iter()
            .position(|row| row.path == path)
            .unwrap_or_else(|| selected.unwrap_or(0).min(rows.len() - 1));
        *selected = Some(index);
    } else if let Some(index) = *selected {
        *selected = Some(index.min(rows.len() - 1));
    }
    *scroll = (*scroll).min(rows.len() - 1);
}

#[cfg(test)]
mod tests {
    use super::search::*;
    use super::usage::usage_sections;
    use super::*;

    #[test]
    fn magpie_account_contexts_and_unknown_notes_survive_narrow_cards() {
        use herdr_sidebar::usage::Provider;
        let personal = Provider {
            active: false,
            name: "Codex",
            plan: Some("plus".into()),
            account: Some("king 個人 · king0980692@gmail.com".into()),
            windows: vec![],
            error: None,
            note: Some("Magpie · Image generation: Unknown · source data stale".into()),
        };
        let team = Provider {
            active: false,
            name: "Codex",
            plan: Some("team".into()),
            account: Some("king 組織 · king0980692@gmail.com · Team".into()),
            windows: vec![],
            error: Some("Magpie unavailable; showing stale data".into()),
            note: None,
        };
        for width in [24, 36, 80] {
            let lines = usage_card(&[&personal, &team], width, 0, false, false);
            // Remove wrap boundaries only: neither the distinguishing Team
            // suffix nor aliases may be silently truncated at 36 columns.
            let text: String = lines
                .iter()
                .flat_map(|line| line.spans.iter())
                .map(|span| span.content.as_ref())
                .collect();
            assert!(text.contains("king 個人"), "{text}");
            assert!(text.contains("king 組織"), "{text}");
            assert!(text.contains("Team"), "{text}");
            assert!(text.contains("Plus"), "{text}");
            assert!(
                !text.contains("gmail.com"),
                "alias replaces raw identity: {text}"
            );
            assert!(text.contains("Image generation: Unknown"), "{text}");
            assert!(text.contains("source data stale"), "{text}");
            assert!(text.contains("Magpie unavailable"), "{text}");
            assert!(!text.contains("0%"), "unknown is not zero used: {text}");
            assert!(lines.iter().all(|line| line.width() <= width));
        }
    }

    #[test]
    fn magpie_codex_fold_counts_accounts_without_implying_all_are_drained() {
        use herdr_sidebar::usage::{Provider, Window};
        let personal = Provider {
            active: false,
            name: "Codex",
            plan: Some("plus".into()),
            account: Some("Personal alias".into()),
            error: None,
            note: None,
            windows: vec![Window {
                label: "Personal weekly".into(),
                used: 20.0,
                resets_at: None,
                length_secs: None,
                limited: false,
            }],
        };
        let team = Provider {
            plan: Some("team".into()),
            account: Some("Organization alias".into()),
            windows: vec![Window {
                label: "Team weekly".into(),
                used: 80.0,
                resets_at: None,
                length_secs: None,
                limited: false,
            }],
            ..personal.clone()
        };
        let text = |lines: &[Line]| -> String {
            lines
                .iter()
                .flat_map(|line| line.spans.iter())
                .map(|span| span.content.as_ref())
                .collect()
        };
        let open = usage_card(&[&personal, &team], 36, 0, false, false);
        assert!(text(&open).contains("Personal weekly"));
        assert!(text(&open).contains("Team weekly"));
        let folded = usage_card(&[&personal, &team], 36, 0, true, false);
        assert_eq!(folded.len(), 1);
        assert!(text(&folded).contains("2 accounts"));
        assert!(!text(&folded).contains("80%"));
        assert!(!text(&folded).contains("alias"));
        let same_alias = Provider {
            account: personal.account.clone(),
            ..team.clone()
        };
        let distinct = usage_card(&[&personal, &same_alias], 24, 0, false, false);
        let distinct = text(&distinct);
        for expected in ["2 accounts", "Plus", "Team", "20%", "80%"] {
            assert!(distinct.contains(expected), "{expected}: {distinct}");
        }
    }

    #[test]
    fn long_magpie_plan_cannot_push_usage_percentage_offscreen() {
        use herdr_sidebar::usage::{Provider, Window};
        let provider = Provider {
            active: false,
            name: "Codex",
            plan: Some("ChatGPT Team Enterprise Workspace".into()),
            account: Some("Team".into()),
            error: None,
            note: None,
            windows: vec![Window {
                label: "Weekly".into(),
                used: 80.0,
                resets_at: None,
                length_secs: None,
                limited: false,
            }],
        };
        for width in [24, 36, 80] {
            let lines = usage_card(&[&provider], width, 0, false, false);
            assert!(lines.iter().all(|line| line.width() <= width));
            let header: String = lines[0].spans.iter().map(|s| s.content.as_ref()).collect();
            assert!(header.contains("1 account"), "{header}");
            assert!(lines.iter().any(|line| line.to_string().contains("80%")));
        }
    }

    #[test]
    fn compact_magpie_cards_hide_raw_metadata_and_gauge_each_window() {
        use herdr_sidebar::usage::{Provider, Window};
        let provider = Provider {
            active: false,
            name: "Codex",
            plan: Some("Codex Plus".into()),
            account: Some("leon 個人 · enormous.email.address@example.test".into()),
            windows: vec![
                Window {
                    label: "5 hours".into(),
                    used: 12.0,
                    resets_at: Some(16_080),
                    length_secs: Some(18_000),
                    limited: false,
                },
                Window {
                    label: "7 days".into(),
                    used: 44.0,
                    resets_at: Some(86_400),
                    length_secs: Some(604_800),
                    limited: false,
                },
            ],
            note: Some(
                "Image generation: Unknown · Magpie readAt: 2026-11-16T16:00:03+08:00".into(),
            ),
            error: None,
        };
        for width in [24, 36, 56] {
            let lines = usage_card(&[&provider], width, 0, false, false);
            let text = lines
                .iter()
                .map(Line::to_string)
                .collect::<Vec<_>>()
                .join("\n");
            assert!(text.contains("leon 個人"), "{text}");
            assert!(text.contains("Plus"), "{text}");
            // Fresh data carries no per-card timestamp.
            assert!(!text.contains("updated"), "{text}");
            assert!(text.contains("5h"), "{text}");
            assert!(text.contains("12%"), "{text}");
            assert!(text.contains('▰'), "{text}");
            assert!(text.contains('▱'), "{text}");
            assert!(text.contains("7d"), "{text}");
            assert!(text.contains("44%"), "{text}");
            if width >= 36 {
                assert!(text.contains("reset 4h28m"), "{text}");
            }
            for hidden in ["enormous", "readAt", "2026-", "Unknown", "Codex Plus"] {
                assert!(!text.contains(hidden), "{hidden}: {text}");
            }
            assert_eq!(lines.len(), 6, "{text}");
            assert!(lines.iter().all(|line| line.width() <= width), "{text}");
        }
        let mut stale = provider.clone();
        stale.note = Some("Magpie readAt: 2026-11-16T16:00:03+08:00 · stale".into());
        let text = usage_card(&[&stale], 36, 0, false, false)
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("Magpie · updated 16:00 · stale"), "{text}");
        assert_eq!(usage_window_label("7 days · Fable"), "7d Fable");
        assert_eq!(usage_window_label("Gemini · 5h"), "5h Gemini");
        assert_eq!(usage_window_label("Claude & GPT · 7d"), "7d Claude & GPT");
        assert_eq!(
            usage_window_label("Premium requests 0/200"),
            "Premium requests 0/200"
        );
        assert_eq!(
            usage_note("Magpie readAt: 2026-11-16T16:00:03+08:00 · updating", true),
            ""
        );
        // Rendering never changes the backend identity used to distinguish contexts.
        assert_eq!(
            provider.account.as_deref(),
            Some("leon 個人 · enormous.email.address@example.test")
        );
    }

    #[test]
    fn usage_identity_fallback_and_notes_are_honest() {
        assert_eq!(
            usage_account_name(Some("same@example.test · Team")),
            "same@example.test"
        );
        assert_eq!(
            usage_account_name(Some("First · same@example.test")),
            "First"
        );
        assert_eq!(
            usage_account_name(Some("Second · same@example.test")),
            "Second"
        );
        assert_eq!(
            usage_account_name(Some("alias · context · same@example.test")),
            "alias · context"
        );
        assert_eq!(usage_account_name(None), "Account");
        assert_eq!(
            usage_note("Magpie readAt: invalid · stale", false),
            "Magpie · update time unknown · stale"
        );
        assert!(
            usage_note("Image generation: Unknown · stale · invalid quota", true)
                .contains("stale · invalid quota")
        );
        assert!(usage_note("Image generation: Unknown", false).contains("Unknown"));
    }

    #[test]
    fn invalid_usage_stays_unknown_and_tiny_folded_cards_do_not_panic() {
        use herdr_sidebar::usage::{Provider, Window};
        let provider = Provider {
            active: false,
            name: "Codex",
            plan: Some("Team".into()),
            account: Some("work@example.test".into()),
            windows: vec![Window {
                label: "5 hours".into(),
                used: f64::NAN,
                resets_at: None,
                length_secs: None,
                limited: false,
            }],
            note: Some("Magpie readAt: Unknown · stale".into()),
            error: Some("gateway unavailable".into()),
        };
        for width in [24, 36] {
            let lines = usage_card(&[&provider], width, 0, false, false);
            let text = lines
                .iter()
                .map(Line::to_string)
                .collect::<Vec<_>>()
                .join("");
            for expected in [
                "Usage unknown",
                "invalid usage",
                "stale",
                "gateway unavailable",
                "work@",
            ] {
                assert!(text.contains(expected), "{expected}: {text}");
            }
            assert!(!text.contains("0%"));
            assert!(!text.contains("readAt"));
            assert!(lines.iter().all(|line| line.width() <= width));
        }
        for width in 0..24 {
            assert_eq!(usage_card(&[&provider], width, 0, true, true).len(), 1);
        }
        assert!(usage_card(&[], 24, 0, false, false).is_empty());
        assert!(usage_bar(10.0, 0, Color::Reset).is_empty());
    }

    #[test]
    fn usage_split_keeps_system_fixed_and_never_overlaps() {
        for height in 0..60 {
            let area = Rect::new(2, 3, 36, height);
            let (agents, system) = usage_sections(area);
            assert_eq!(agents.height + system.height, height);
            assert_eq!(agents.bottom(), system.y);
            assert_eq!(system.bottom(), area.bottom());
            assert!(system.height <= 7);
            if height > 0 {
                assert!(agents.height > 0);
            }
        }
    }

    #[test]
    fn machine_panel_renders_in_narrow_and_short_terminals() {
        use herdr_sidebar::system_metrics::Snapshot;
        use ratatui::{Terminal, backend::TestBackend};
        let snapshot = Some(Snapshot {
            cpu_percent: Some(42.0),
            memory: Some((4 * 1024_u64.pow(3), 16 * 1024_u64.pow(3))),
            disk: Some((100 * 1024_u64.pow(3), 200 * 1024_u64.pow(3))),
        });
        for width in [1, 12, 36, 80] {
            for height in [1, 2, 4, 6, 24, 48] {
                let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
                terminal
                    .draw(|frame| {
                        let (agents, system) = usage_sections(frame.area());
                        frame.render_widget(Paragraph::new("AGENT"), agents);
                        App::draw_system_metrics(frame, system, snapshot);
                    })
                    .unwrap();
                let buffer = terminal.backend().buffer();
                assert_eq!(buffer[(0, 0)].symbol(), "A");
                if width >= 12 && height >= 4 {
                    let bottom: String = (0..width)
                        .map(|x| buffer[(x, height - 1)].symbol())
                        .collect();
                    if height >= 6 {
                        assert!(
                            bottom.contains("GiB"),
                            "disk capacity stays visible: {bottom}"
                        );
                    } else {
                        assert!(bottom.contains("50%"), "disk stays on the bottom: {bottom}");
                    }
                }
            }
        }
    }

    #[test]
    fn collapse_button_hit_region_is_header_right_edge() {
        assert!(hits_collapse_button(30, 49, 32, 50), "footer right edge");
        assert!(hits_collapse_button(28, 49, 32, 50));
        assert!(!hits_collapse_button(27, 49, 32, 50), "left of the button");
        assert!(!hits_collapse_button(30, 0, 32, 50), "header row");
        assert!(!hits_collapse_button(30, 48, 32, 50), "tree row");
    }

    #[test]
    fn menu_navigation_skips_separators_and_clamps() {
        let entries = actions::menu_entries(Some(false), true, false);
        // First entry is an action; stepping up from it stays put.
        assert_eq!(step_menu(&entries, 0, -1), 0);
        // Stepping down over a separator lands on the next action.
        let sep = entries
            .iter()
            .position(|e| matches!(e, MenuEntry::Separator))
            .unwrap();
        assert_eq!(step_menu(&entries, sep - 1, 1), sep + 1);
        let last = entries.len() - 1;
        assert_eq!(step_menu(&entries, last, 1), last);
    }

    #[test]
    fn chevron_hit_region_follows_indent_depth() {
        assert!(hits_chevron(0, 0));
        assert!(hits_chevron(1, 0));
        assert!(!hits_chevron(2, 0), "icon cell");
        assert!(hits_chevron(2, 1));
        assert!(hits_chevron(3, 1));
        assert!(!hits_chevron(0, 1), "indent cell");
    }

    #[test]
    fn folder_rows_toggle_on_single_click_without_double_clicking_back() {
        assert!(folder_click_toggles(false, false));
        assert!(!folder_click_toggles(false, true));
        assert!(folder_click_toggles(true, true));
    }

    #[test]
    fn shared_tree_state_updates_expansion_and_selection() {
        let root = std::env::temp_dir().join(format!(
            "herdr-sidebar-tree-sync-{}-{}",
            std::process::id(),
            sidebar::unix_now()
        ));
        let src = root.join("src");
        let nested = src.join("bin");
        let file = nested.join("main.rs");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(&file, "fn main() {}\n").unwrap();

        let mut tree = Tree::new(root.clone());
        let mut rows = tree.rows();
        let mut selected = None;
        let mut scroll = 4;
        assert!(apply_shared_tree_state(
            &mut tree,
            &mut rows,
            &mut selected,
            &mut scroll,
            sidebar::TreeState {
                expanded: vec![nested, src],
                selected: Some(file.clone()),
            },
        ));
        assert_eq!(
            selected.and_then(|index| rows.get(index)),
            rows.iter().find(|row| row.path == file)
        );
        let mut expanded = tree.expanded_paths();
        expanded.reverse();
        assert!(!apply_shared_tree_state(
            &mut tree,
            &mut rows,
            &mut selected,
            &mut scroll,
            sidebar::TreeState {
                expanded,
                selected: Some(file),
            },
        ));

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn collapsing_all_publishes_the_repointed_visible_selection() {
        let root = std::env::temp_dir().join(format!(
            "herdr-sidebar-tree-collapse-{}-{}",
            std::process::id(),
            sidebar::unix_now()
        ));
        let src = root.join("src");
        let file = src.join("main.rs");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(&file, "fn main() {}\n").unwrap();

        let mut tree = Tree::new(root.clone());
        tree.expand(&src);
        let mut rows = tree.rows();
        let mut selected = rows.iter().position(|row| row.path == file);
        let mut scroll = 0;
        tree.collapse_all();
        rebuild_tree_rows(&mut tree, &mut rows, &mut selected, &mut scroll);

        let selected_path = selected.and_then(|index| rows.get(index).map(|row| row.path.clone()));
        assert!(selected_path.is_some());
        let expanded = tree.expanded_paths();
        assert!(!apply_shared_tree_state(
            &mut tree,
            &mut rows,
            &mut selected,
            &mut scroll,
            sidebar::TreeState {
                expanded,
                selected: selected_path,
            },
        ));

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn create_target_matches_vscode_semantics() {
        let root = PathBuf::from("C:\\ws");
        let dir = Row {
            path: root.join("src"),
            name: "src".into(),
            is_dir: true,
            is_symlink: false,
            depth: 0,
            expanded: false,
        };
        let file = Row {
            path: root.join("src").join("main.rs"),
            name: "main.rs".into(),
            is_dir: false,
            is_symlink: false,
            depth: 1,
            expanded: false,
        };
        assert_eq!(
            create_target_dir(Some(&dir), root.clone()),
            root.join("src")
        );
        assert_eq!(
            create_target_dir(Some(&file), root.clone()),
            root.join("src")
        );
        assert_eq!(create_target_dir(None, root.clone()), root);
    }

    /// The rendered text of a row, decorations included.
    fn rendered(row: &Row, deco: Option<char>, width: u16) -> String {
        row_line(row, IconTheme::Emoji, deco, width, None)
            .spans
            .iter()
            .map(|s| s.content.as_ref())
            .collect()
    }

    fn file_row(name: &str) -> Row {
        Row {
            path: PathBuf::from("C:\\ws").join(name),
            name: name.into(),
            is_dir: false,
            is_symlink: false,
            depth: 0,
            expanded: false,
        }
    }

    fn dir_row(name: &str) -> Row {
        Row {
            path: PathBuf::from("C:\\ws").join(name),
            name: name.into(),
            is_dir: true,
            is_symlink: false,
            depth: 0,
            expanded: false,
        }
    }

    fn symlink_dir_row(name: &str) -> Row {
        Row {
            path: PathBuf::from("C:\\ws").join(name),
            name: name.into(),
            is_dir: true,
            is_symlink: true,
            depth: 0,
            expanded: false,
        }
    }

    #[test]
    fn the_header_shows_the_path_inside_the_git_project() {
        let base = std::env::temp_dir().join(format!("hs-header-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("proj/.git")).unwrap();
        std::fs::create_dir_all(base.join("proj/src/deep")).unwrap();
        std::fs::create_dir_all(base.join("loose")).unwrap();
        assert_eq!(header_path(&base.join("proj")), "proj");
        assert_eq!(header_path(&base.join("proj/src/deep")), "proj/src/deep");
        // A worktree / submodule has a .git FILE: still a project root.
        std::fs::create_dir_all(base.join("proj/vendor/lib")).unwrap();
        std::fs::write(
            base.join("proj/vendor/.git"),
            "gitdir: ../.git/modules/vendor",
        )
        .unwrap();
        assert_eq!(header_path(&base.join("proj/vendor/lib")), "vendor/lib");
        assert!(header_path(&base.join("loose")).ends_with("loose"));
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn a_long_header_path_keeps_its_tail() {
        assert_eq!(truncate_left("repo/a/b", 20), "repo/a/b");
        assert_eq!(
            truncate_left("repo/plugins/herdr-sidebar/src", 12),
            "…sidebar/src"
        );
        assert_eq!(truncate_left("報告/資料夾", 6), "…料夾");
    }

    #[test]
    fn a_usage_gauge_fills_whole_cells_and_never_overstates() {
        let text = |used| {
            usage_bar(used, 10, Color::Green)
                .iter()
                .map(|s| s.content.to_string())
                .collect::<String>()
        };
        assert_eq!(text(50.0), "▰▰▰▰▰▱▱▱▱▱");
        assert_eq!(text(0.0), "▱▱▱▱▱▱▱▱▱▱");
        assert_eq!(text(100.0), "▰▰▰▰▰▰▰▰▰▰");
        assert_eq!(text(120.0), "▰▰▰▰▰▰▰▰▰▰", "clamped");
        assert_eq!(text(9.0), "▱▱▱▱▱▱▱▱▱▱", "rounds down");
        assert_eq!(text(10.0), "▰▱▱▱▱▱▱▱▱▱");
        assert_eq!(usage_bar(50.0, 0, Color::Green).len(), 0);
    }

    #[test]
    fn a_marquee_holds_briefly_then_loops_forever() {
        let ms = std::time::Duration::from_millis;
        assert_eq!(marquee_offset(ms(0), 10), 0);
        assert_eq!(marquee_offset(ms(799), 10), 0, "short start hold");
        assert_eq!(marquee_offset(ms(800 + 150), 10), 1);
        assert_eq!(marquee_offset(ms(800 + 150 * 9), 10), 9);
        assert_eq!(
            marquee_offset(ms(800 + 150 * 10), 10),
            0,
            "next lap, no stop"
        );
        assert_eq!(
            marquee_offset(ms(800 + 150 * 23), 10),
            3,
            "and the one after"
        );
    }

    #[test]
    fn a_marquee_window_slides_by_cells_and_never_splits_wide_chars() {
        assert_eq!(marquee_window("abcdefgh", 0, 4), "abcd");
        assert_eq!(marquee_window("abcdefgh", 4, 4), "efgh");
        assert_eq!(
            marquee_window("報告abc", 1, 4),
            "告ab",
            "half of 報 is skipped whole"
        );
        assert_eq!(marquee_window("報告abc", 2, 4), "告ab");
    }

    #[test]
    fn a_long_active_name_scrolls_instead_of_ellipsizing() {
        let row = file_row("a-very-long-file-name-that-will-not-fit.rs");
        let text = |marquee| {
            row_line(&row, IconTheme::Emoji, None, 20, marquee)
                .spans
                .iter()
                .map(|s| s.content.to_string())
                .collect::<String>()
        };
        assert!(text(None).ends_with('…'));
        let start = text(Some(std::time::Duration::ZERO));
        let later = text(Some(std::time::Duration::from_millis(800 + 150 * 3)));
        assert!(!start.contains('…') && start.contains("a-very"), "{start}");
        assert!(
            later.contains("ery-long") && !later.contains("a-very"),
            "{later}"
        );
        // Near the end of a lap the name's tail, the gap and its head share
        // the window: it wraps round instead of stopping.
        let wrap = text(Some(std::time::Duration::from_millis(800 + 150 * 41)));
        assert!(wrap.contains('·') && wrap.contains("a-ve"), "{wrap}");
    }

    #[test]
    fn files_render_their_status_letter_and_dirs_a_dirty_dot() {
        assert!(rendered(&file_row("app.rs"), Some('M'), 30).ends_with("M  "));
        assert!(rendered(&file_row("new.rs"), Some('A'), 30).ends_with("A  "));
        assert!(
            rendered(&symlink_dir_row("linked"), Some('U'), 30).ends_with("U  "),
            "a directory symlink is a Git file even though it expands like a folder"
        );
        assert!(rendered(&file_row("gone.rs"), Some('D'), 30).ends_with("D  "));
        assert!(rendered(&file_row("notes.md"), Some('U'), 30).ends_with("U  "));
        assert!(rendered(&file_row("merge.rs"), Some('!'), 30).ends_with("!  "));
        // A directory shows the aggregate as a dot, never a letter.
        let dir = rendered(&dir_row("src"), Some('M'), 30);
        assert!(dir.ends_with("●  "), "{dir}");
        assert!(!dir.contains('M'));
    }

    #[test]
    fn undecorated_and_ignored_rows_carry_no_marker() {
        let plain = rendered(&file_row("app.rs"), None, 30);
        assert!(plain.trim_end().ends_with("app.rs"), "{plain}");
        // Ignored is conveyed by the dimmed name alone — no trailing marker.
        let ignored = rendered(&file_row("build.log"), Some('I'), 30);
        assert!(ignored.trim_end().ends_with("build.log"), "{ignored}");
    }

    #[test]
    fn decorations_are_foreground_only_so_selection_stays_visible() {
        // Selection owns the BACKGROUND; a decoration must only recolor the
        // name, or a selected changed row would be unreadable.
        assert_eq!(
            row_bg(false, true).and_then(|s| s.bg),
            Some(palette().selection_bg)
        );
        assert_eq!(
            row_bg(true, false).and_then(|s| s.bg),
            Some(palette().hover_bg)
        );
        assert_eq!(row_bg(false, false), None);
        // The decoration itself only ever sets a foreground.
        let name_spans = row_line(&file_row("app.rs"), IconTheme::Emoji, Some('M'), 30, None);
        assert!(name_spans.spans.iter().all(|s| s.style.bg.is_none()));
        assert_eq!(deco_name_style(Some('M')).fg, Some(status_color('M')));
        assert_eq!(deco_name_style(Some('M')).bg, None);
        assert_eq!(deco_name_style(None).fg, None);
        assert!(
            deco_name_style(Some('I'))
                .add_modifier
                .contains(Modifier::DIM)
        );
    }

    #[test]
    fn a_decorated_name_is_truncated_to_keep_the_marker_visible() {
        let long = file_row("a-very-long-file-name-that-will-not-fit.rs");
        let text = rendered(&long, Some('M'), 20);
        assert!(
            text.ends_with("M  "),
            "marker survives a narrow pane: {text}"
        );
        assert_eq!(
            Span::raw(text.as_str()).width(),
            20,
            "and the row still fills exactly the pane width"
        );
    }

    #[test]
    fn deco_markers_follow_the_row_kind() {
        assert_eq!(deco_marker('M', false).as_deref(), Some("M"));
        assert_eq!(deco_marker('M', true).as_deref(), Some("●"));
        assert_eq!(deco_marker('!', true).as_deref(), Some("●"));
        assert_eq!(deco_marker('I', false), None);
        assert_eq!(deco_marker('I', true), None);
    }

    #[test]
    fn row_index_accounts_for_header_and_scroll() {
        let body = BodyGeom {
            top: 1,
            height: 10,
            offset: 5,
        };
        assert_eq!(row_index_at(body, 100, 0), None, "header row");
        assert_eq!(row_index_at(body, 100, 1), Some(5));
        assert_eq!(row_index_at(body, 100, 10), Some(14));
        assert_eq!(row_index_at(body, 100, 11), None, "footer row");
        assert_eq!(row_index_at(body, 6, 2), None, "past the last row");
    }

    #[test]
    fn quick_open_matches_case_insensitive_subsequences() {
        let files = vec![
            QuickFile {
                path: PathBuf::from("src/main.rs"),
                label: "src/main.rs".into(),
                label_lower: "src/main.rs".into(),
            },
            QuickFile {
                path: PathBuf::from("README.md"),
                label: "README.md".into(),
                label_lower: "readme.md".into(),
            },
        ];
        assert!(fuzzy_score_lowercased("smr", "src/main.rs").is_some());
        assert!(fuzzy_score_lowercased("smr", "readme.md").is_none());
        assert_eq!(quick_matches(&files, "read"), vec![1]);
    }

    #[test]
    fn quick_open_truncation_keeps_the_filename_visible() {
        assert_eq!(
            truncate_path_tail("src/very/deep/nested/thing.rs", 12),
            "…ed/thing.rs"
        );
        assert_eq!(truncate_path_tail("main.rs", 12), "main.rs");
        assert_eq!(truncate_path_tail("main.rs", 0), "");
        assert_eq!(truncate_path_tail("src/界面.rs", 8), "…界面.rs");
    }

    #[test]
    fn quick_open_index_skips_git_and_respects_hidden_files() {
        let root =
            std::env::temp_dir().join(format!("herdr-sidebar-quick-open-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::create_dir_all(root.join("target")).unwrap();
        std::fs::write(root.join("src/main.rs"), "").unwrap();
        std::fs::write(root.join(".secret"), "").unwrap();
        std::fs::write(root.join(".git/config"), "").unwrap();
        std::fs::write(root.join("target/generated.rs"), "").unwrap();
        std::fs::write(root.join(".gitignore"), "target/\n").unwrap();

        let (hidden_off, truncated) = collect_quick_files(&root, false, 20);
        assert!(!truncated);
        assert_eq!(
            hidden_off
                .iter()
                .map(|file| file.label.as_str())
                .collect::<Vec<_>>(),
            vec!["src/main.rs"]
        );
        let (hidden_on, _) = collect_quick_files(&root, true, 20);
        assert_eq!(
            hidden_on
                .iter()
                .map(|file| file.label.as_str())
                .collect::<Vec<_>>(),
            vec![".gitignore", ".secret", "src/main.rs"]
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn content_search_groups_ignored_and_hidden_rules_with_source_lines() {
        let root = std::env::temp_dir().join(format!(
            "herdr-sidebar-content-search-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(root.join("target")).unwrap();
        std::fs::write(
            root.join("src/main.rs"),
            "first\nNeedle here\nneedle again\n",
        )
        .unwrap();
        std::fs::write(root.join(".secret"), "needle\n").unwrap();
        std::fs::write(root.join("target/generated.rs"), "needle\n").unwrap();
        std::fs::write(root.join(".gitignore"), "target/\n").unwrap();

        let (visible, truncated) =
            collect_content_hits(&root, false, "NEEDLE", "", "", SearchOptions::default(), 20)
                .unwrap();
        assert!(!truncated);
        assert_eq!(
            visible
                .iter()
                .map(|hit| (hit.label.as_str(), hit.line))
                .collect::<Vec<_>>(),
            vec![("src/main.rs", 2), ("src/main.rs", 3)]
        );
        let (with_hidden, _) =
            collect_content_hits(&root, true, "needle", "", "", SearchOptions::default(), 20)
                .unwrap();
        assert_eq!(with_hidden.len(), 3);
        assert!(with_hidden.iter().any(|hit| hit.label == ".secret"));

        let (included, _) = collect_content_hits(
            &root,
            true,
            "needle",
            "src/**",
            "",
            SearchOptions::default(),
            20,
        )
        .unwrap();
        assert_eq!(included.len(), 2);
        let (excluded, _) = collect_content_hits(
            &root,
            true,
            "needle",
            "",
            "src/**",
            SearchOptions::default(),
            20,
        )
        .unwrap();
        assert_eq!(excluded.len(), 1);
        assert_eq!(excluded[0].label, ".secret");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn content_search_options_match_vscode_semantics() {
        assert!(content_line_matches(
            "Needle needlebox",
            "needle",
            SearchOptions::default(),
            None,
        ));
        assert!(!content_line_matches(
            "Needle",
            "needle",
            SearchOptions {
                match_case: true,
                ..SearchOptions::default()
            },
            None,
        ));
        assert!(content_line_matches(
            "a needle here",
            "needle",
            SearchOptions {
                whole_word: true,
                ..SearchOptions::default()
            },
            None,
        ));
        assert!(!content_line_matches(
            "needlebox",
            "needle",
            SearchOptions {
                whole_word: true,
                ..SearchOptions::default()
            },
            None,
        ));

        let regex = RegexBuilder::new(r"need(le|ful)")
            .case_insensitive(true)
            .build()
            .unwrap();
        assert!(content_line_matches(
            "NEEDFUL",
            "ignored",
            SearchOptions {
                regex: true,
                ..SearchOptions::default()
            },
            Some(&regex),
        ));
        assert!(build_search_globs("[", "include").is_err());
        let directories = build_search_globs("node_modules", "exclude")
            .unwrap()
            .unwrap();
        assert!(directories.is_match("web/node_modules/pkg/index.js"));
        assert!(directories.is_match("node_modules/pkg/index.js"));
    }

    #[test]
    fn ignored_backoff_applies_independently_of_status_refreshes() {
        let now = std::time::Instant::now();
        assert!(!ignored_scan_due(
            Some(now + std::time::Duration::from_secs(60)),
            now
        ));
        assert!(ignored_scan_due(Some(now), now));
        assert!(ignored_scan_due(None, now));
    }

    #[test]
    fn focused_empty_search_hides_its_placeholder() {
        let focused = search_input_line("", "Search", true, 20);
        assert_eq!(
            focused
                .spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect::<String>(),
            "█"
        );
        let idle = search_input_line("", "Search", false, 20);
        assert_eq!(idle.spans[0].content.as_ref(), "Search");
        assert!(idle.spans[0].style.add_modifier.contains(Modifier::DIM));
    }

    #[test]
    fn search_result_context_bolds_every_visible_match() {
        let line = "Needle plus needlebox";
        let ranges = content_line_match_ranges(line, "needle", SearchOptions::default(), None);
        let spans = highlighted_search_context(line, &ranges, 80, Style::default().bold());
        assert_eq!(
            spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect::<String>(),
            "Needle plus needlebox"
        );
        assert_eq!(
            spans
                .iter()
                .filter(|span| span.style.add_modifier.contains(Modifier::BOLD))
                .count(),
            2
        );

        let line = "needle plus needlebox";
        let ranges = content_line_match_ranges(
            line,
            "needle",
            SearchOptions {
                whole_word: true,
                ..SearchOptions::default()
            },
            None,
        );
        let spans = highlighted_search_context(line, &ranges, 80, Style::default().bold());
        assert_eq!(
            spans
                .iter()
                .filter(|span| span.style.add_modifier.contains(Modifier::BOLD))
                .count(),
            1
        );
    }

    #[test]
    fn search_highlights_follow_literal_boundaries_unicode_and_clipping() {
        let whole_word = SearchOptions {
            whole_word: true,
            ..SearchOptions::default()
        };
        let punctuation = "use C++ here";
        let ranges = content_line_match_ranges(punctuation, "C++", whole_word, None);
        assert_eq!(ranges, [(4, 7)]);

        let unicode = "İ and s ſ";
        assert_eq!(
            content_line_match_ranges(unicode, "i", SearchOptions::default(), None),
            [(0, 2)]
        );
        assert_eq!(
            content_line_match_ranges(unicode, "s", SearchOptions::default(), None),
            [(7, 8)]
        );
        assert_eq!(
            content_line_match_ranges("ΟΣ", "ΟΣ", SearchOptions::default(), None),
            [(0, 4)]
        );

        let (_, trimmed_ranges) = content_hit_context(" needle", &[(0, 1)]);
        assert!(trimmed_ranges.is_empty());

        let clipped = "needlebox needle";
        let ranges = content_line_match_ranges(clipped, "needle", whole_word, None);
        let spans = highlighted_search_context(clipped, &ranges, 8, Style::default().bold());
        assert!(
            spans
                .iter()
                .all(|span| !span.style.add_modifier.contains(Modifier::BOLD))
        );

        let ranges = content_line_match_ranges("needle", "needle", whole_word, None);
        let spans = highlighted_search_context("needle", &ranges, 5, Style::default().bold());
        assert_eq!(
            spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect::<String>(),
            "need…"
        );
        assert!(spans[0].style.add_modifier.contains(Modifier::BOLD));
    }

    #[test]
    fn search_toolbar_uses_full_size_codicons_in_material_mode() {
        assert_eq!(
            search_toolbar_icons(IconTheme::Material),
            ("\u{eb37}", "\u{eabf}", "\u{ea7c}")
        );
    }
}

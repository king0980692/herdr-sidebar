//! The Tools view: the shared mise tools against every machine, and whether
//! each machine installs or skips each one.

use super::*;

use herdr_sidebar::mise::{self, Cell};

/// How long a reading stays fresh while the view is open. The files only
/// change when a sync lands, so this is cheap and need not be quick.
const TOOLS_REFRESH: std::time::Duration = std::time::Duration::from_secs(30);
/// One machine column: a glyph and two cells of air.
const COLUMN: u16 = 3;
/// Rows the detail panel takes below the grid, separator included.
const DETAIL_ROWS: u16 = 4;

type Job = std::sync::mpsc::Receiver<Result<(), String>>;

#[derive(Default)]
pub(super) struct ToolsView {
    snapshot: Option<(mise::Snapshot, std::time::Instant)>,
    loading: Option<std::sync::mpsc::Receiver<mise::Snapshot>>,
    /// A share or an apply running in the background, and what to call it.
    job: Option<(&'static str, Job)>,
    /// A toggle landed while a share was running: share once more after it.
    share_again: bool,
    /// The last background outcome worth a line in the footer.
    note: Option<String>,
    row: usize,
    col: usize,
    scroll: usize,
    /// From the last draw, for clicks: where the tool rows are, the x of the
    /// first machine column, and which machine that column shows.
    rows_area: Rect,
    first_col_x: u16,
    first_col: usize,
    visible_cols: usize,
}

fn cell_glyph(cell: Cell) -> (&'static str, Style) {
    let dim = Style::default().dim();
    match cell {
        Cell::Installed => ("✓", Style::default().fg(palette().added)),
        Cell::Missing => ("✗", Style::default().fg(palette().deleted)),
        Cell::Disabled => ("–", dim),
        Cell::NotApplicable => ("·", dim),
        Cell::Pending => ("…", Style::default().fg(palette().modified)),
        Cell::Unknown => ("?", dim),
    }
}

fn cell_words(cell: Cell, report: Option<&mise::Report>, tool: &str) -> String {
    match cell {
        Cell::Installed => {
            let reported = report.and_then(|r| r.tools.get(tool));
            let version = reported.and_then(|t| t.version.as_deref()).unwrap_or("?");
            match reported.and_then(|t| t.requested.as_deref()) {
                Some(requested) if requested != version => {
                    format!("installed {version} ({requested})")
                }
                _ => format!("installed {version}"),
            }
        }
        Cell::Missing => "not installed".into(),
        Cell::Disabled => "skipped here".into(),
        Cell::NotApplicable => "not for this system".into(),
        Cell::Pending => "waiting for its next sync".into(),
        Cell::Unknown => "no report yet".into(),
    }
}

fn pad_to(text: String, width: usize) -> String {
    let text = truncate_to(text, width);
    let used = Span::raw(text.as_str()).width();
    format!("{text}{}", " ".repeat(width.saturating_sub(used)))
}

fn epoch_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

impl App {
    /// `5` / the activity bar: show the Tools view, reading again when what
    /// we have is missing or stale.
    pub fn open_tools(&mut self) {
        self.overlay = Some(Overlay::Tools);
        if self
            .tools_view
            .snapshot
            .as_ref()
            .is_none_or(|(_, at)| at.elapsed() >= TOOLS_REFRESH)
        {
            self.fetch_tools();
        }
    }

    /// Read the files on a background thread unless a read is running.
    pub(super) fn fetch_tools(&mut self) {
        if self.tools_view.loading.is_some() {
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let snapshot = match mise::config_dir() {
                Some(dir) => mise::load(
                    &dir,
                    &mise::this_machine(),
                    mise::sync_status_path().as_deref(),
                ),
                None => mise::Snapshot::default(),
            };
            let _ = tx.send(snapshot);
        });
        self.tools_view.loading = Some(rx);
    }

    fn start_tools_job(&mut self, name: &'static str, work: fn() -> Result<(), String>) {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(work());
        });
        self.tools_view.job = Some((name, rx));
        self.tools_view.note = None;
    }

    /// Tick: take a finished read or background job, and keep an open view
    /// fresh.
    pub(super) fn collect_tools(&mut self) {
        use std::sync::mpsc::TryRecvError;

        let view = &mut self.tools_view;
        if let Some(rx) = &view.loading {
            match rx.try_recv() {
                Ok(snapshot) => {
                    view.snapshot = Some((snapshot, std::time::Instant::now()));
                    view.loading = None;
                }
                Err(TryRecvError::Disconnected) => view.loading = None,
                Err(TryRecvError::Empty) => {}
            }
        }
        let finished = match &view.job {
            Some((name, rx)) => match rx.try_recv() {
                Ok(outcome) => Some((*name, outcome)),
                Err(TryRecvError::Disconnected) => Some((*name, Err("stopped early".into()))),
                Err(TryRecvError::Empty) => None,
            },
            None => None,
        };
        if let Some((name, outcome)) = finished {
            view.job = None;
            view.note = match outcome {
                Ok(()) => None,
                Err(reason) => Some(format!("{name} failed: {reason}")),
            };
            let again = std::mem::take(&mut view.share_again);
            // An apply rewrites this machine's report; a share may bring
            // other machines' reports. Either way, read again.
            view.snapshot = view.snapshot.take().map(|(snapshot, at)| {
                (
                    snapshot,
                    at.checked_sub(TOOLS_REFRESH)
                        .unwrap_or_else(std::time::Instant::now),
                )
            });
            self.fetch_tools();
            if again {
                self.start_tools_job("sharing", mise::share);
            }
        }
        if matches!(self.overlay, Some(Overlay::Tools))
            && self
                .tools_view
                .snapshot
                .as_ref()
                .is_some_and(|(_, at)| at.elapsed() >= TOOLS_REFRESH)
        {
            self.fetch_tools();
        }
    }

    pub(super) fn tools_move(&mut self, rows: isize, cols: isize) {
        let view = &mut self.tools_view;
        let Some((snapshot, _)) = &view.snapshot else {
            return;
        };
        view.row = view
            .row
            .saturating_add_signed(rows)
            .min(snapshot.tools.len().saturating_sub(1));
        view.col = view
            .col
            .saturating_add_signed(cols)
            .min(snapshot.machines.len().saturating_sub(1));
    }

    /// Flip whether the machine under the cursor skips the tool under the
    /// cursor, then carry the change to the other machines.
    pub(super) fn tools_toggle(&mut self) {
        let view = &mut self.tools_view;
        let Some((snapshot, _)) = &mut view.snapshot else {
            return;
        };
        let (Some(tool), Some(machine)) = (
            snapshot.tools.get(view.row).cloned(),
            snapshot.machines.get_mut(view.col),
        ) else {
            return;
        };
        let Some(dir) = mise::config_dir() else {
            view.note = Some("no mise config directory".into());
            return;
        };
        match mise::toggle(&dir, &machine.id, &tool) {
            Ok(true) => {
                machine.disabled.insert(tool);
            }
            Ok(false) => {
                machine.disabled.remove(&tool);
            }
            Err(error) => {
                view.note = Some(format!("could not save: {error}"));
                return;
            }
        }
        if view.job.is_some() {
            view.share_again = true;
        } else {
            self.start_tools_job("sharing", mise::share);
        }
    }

    /// Apply this machine's column now instead of waiting for its next
    /// scheduled sync.
    pub(super) fn tools_apply(&mut self) {
        if self.tools_view.job.is_some() {
            return;
        }
        self.start_tools_job("applying", mise::apply_here);
    }

    /// Wheel and clicks inside the view. A click on a cell moves the cursor
    /// there and flips it; a click on a tool's name only moves the cursor.
    pub(super) fn tools_mouse(&mut self, mouse: MouseEvent) {
        let area = self.tools_view.rows_area;
        if !hits(area, mouse.column, mouse.row) {
            return;
        }
        match mouse.kind {
            MouseEventKind::ScrollDown => self.tools_move(3, 0),
            MouseEventKind::ScrollUp => self.tools_move(-3, 0),
            MouseEventKind::Down(MouseButton::Left) => {
                let view = &mut self.tools_view;
                let Some((snapshot, _)) = &view.snapshot else {
                    return;
                };
                let row = view.scroll + usize::from(mouse.row - area.y);
                if row >= snapshot.tools.len() {
                    return;
                }
                view.row = row;
                if mouse.column < view.first_col_x {
                    return;
                }
                let col = view.first_col + usize::from((mouse.column - view.first_col_x) / COLUMN);
                if col < view.first_col + view.visible_cols && col < snapshot.machines.len() {
                    view.col = col;
                    self.tools_toggle();
                }
            }
            _ => {}
        }
    }

    /// The footer line under the view: a background outcome if there is one
    /// to report, else the keys.
    pub(super) fn tools_hint(&self) -> String {
        let view = &self.tools_view;
        if let Some(note) = &view.note {
            return format!(" {note}");
        }
        if let Some(problem) = view
            .snapshot
            .as_ref()
            .and_then(|(snapshot, _)| snapshot.sync_problem.as_deref())
        {
            return format!(" machines.toml sync: {problem}");
        }
        " ␣ toggle · a apply · r reload".into()
    }

    pub(super) fn draw_tools(&mut self, frame: &mut Frame, area: Rect) {
        let view = &mut self.tools_view;
        let width = usize::from(area.width);
        let status = match (&view.job, view.loading.is_some()) {
            (Some((name, _)), _) => format!("{name}…"),
            (None, true) => "reading…".to_string(),
            (None, false) => String::new(),
        };
        let title = " TOOLS";
        let pad = width.saturating_sub(title.len() + status.chars().count() + 1);
        let mut lines = vec![Line::from(vec![
            Span::styled(title, Style::default().bold().fg(palette().header_accent)),
            Span::raw(" ".repeat(pad)),
            Span::styled(status, Style::default().dim()),
        ])];
        view.rows_area = Rect::default();
        let message = |text: &'static str| {
            vec![
                Line::raw(""),
                Line::styled(text, Style::default().dim().italic()),
            ]
        };
        let Some((snapshot, _)) = &view.snapshot else {
            lines.extend(message("  reading the tool list…"));
            frame.render_widget(Paragraph::new(lines), area);
            return;
        };
        if snapshot.tools.is_empty() {
            lines.extend(message("  no shared mise tool list here"));
            frame.render_widget(Paragraph::new(lines), area);
            return;
        }
        view.row = view.row.min(snapshot.tools.len() - 1);
        view.col = view.col.min(snapshot.machines.len().saturating_sub(1));

        // Names keep at least ten cells; machines that do not fit scroll
        // sideways with the cursor.
        let fit = (width.saturating_sub(12) / usize::from(COLUMN)).max(1);
        let visible_cols = snapshot.machines.len().min(fit);
        if view.col < view.first_col {
            view.first_col = view.col;
        } else if view.col >= view.first_col + visible_cols {
            view.first_col = view.col + 1 - visible_cols;
        }
        view.first_col = view
            .first_col
            .min(snapshot.machines.len().saturating_sub(visible_cols));
        view.visible_cols = visible_cols;
        let grid_width = visible_cols * usize::from(COLUMN);
        let name_width = width.saturating_sub(grid_width + 2);
        view.first_col_x = area.x + (name_width + 2) as u16;
        let columns = view.first_col..view.first_col + visible_cols;

        let mut heading = vec![Span::raw(" ".repeat(name_width + 2))];
        for index in columns.clone() {
            let machine = &snapshot.machines[index];
            let label = pad_to(machine.label.clone(), usize::from(COLUMN) - 1);
            let mut style = Style::default().dim();
            if machine.id == snapshot.this {
                style = Style::default().bold();
            }
            if index == view.col {
                style = style.underlined();
            }
            heading.push(Span::styled(label, style));
            heading.push(Span::raw(" "));
        }
        lines.push(Line::from(heading));

        let detail_rows = if area.height >= 6 + DETAIL_ROWS {
            DETAIL_ROWS
        } else {
            0
        };
        let head = lines.len() as u16;
        let rows = usize::from(area.height.saturating_sub(head + detail_rows));
        if view.row < view.scroll {
            view.scroll = view.row;
        } else if rows > 0 && view.row >= view.scroll + rows {
            view.scroll = view.row + 1 - rows;
        }
        view.scroll = view.scroll.min(snapshot.tools.len().saturating_sub(rows));
        view.rows_area = Rect::new(area.x, area.y + head, area.width, rows as u16);
        for (index, tool) in snapshot
            .tools
            .iter()
            .enumerate()
            .skip(view.scroll)
            .take(rows)
        {
            let selected = index == view.row;
            let row_style = if selected {
                Style::default()
                    .bg(palette().selection_bg)
                    .fg(palette().selection_fg)
            } else {
                Style::default()
            };
            let mut spans = vec![Span::styled(
                format!(
                    " {} ",
                    pad_to(mise::short_name(tool).to_owned(), name_width)
                ),
                row_style,
            )];
            for column in columns.clone() {
                let (glyph, style) = cell_glyph(snapshot.cell(tool, column));
                let style = if selected && column == view.col {
                    style.patch(row_style).reversed()
                } else if selected {
                    style.bg(palette().selection_bg)
                } else {
                    style
                };
                spans.push(Span::styled(glyph, style));
                spans.push(Span::styled(
                    " ".repeat(usize::from(COLUMN) - 1),
                    if selected {
                        row_style
                    } else {
                        Style::default()
                    },
                ));
            }
            lines.push(Line::from(spans));
        }

        if detail_rows > 0 {
            while lines.len() < usize::from(area.height - detail_rows) {
                lines.push(Line::raw(""));
            }
            let tool = &snapshot.tools[view.row];
            let machine = &snapshot.machines[view.col];
            let report = snapshot.reports.get(&machine.id);
            let here = if machine.id == snapshot.this {
                " (here)"
            } else {
                ""
            };
            let age = match report {
                Some(report) => format!(
                    "reported {} ago",
                    short_duration((epoch_now() - report.reported_at).max(0))
                ),
                None => "never reported".to_string(),
            };
            lines.push(Line::styled("─".repeat(width), Style::default().dim()));
            lines.push(Line::styled(
                truncate_to(format!(" {tool}"), width),
                Style::default().bold(),
            ));
            lines.push(Line::raw(truncate_to(
                format!(
                    " {}",
                    cell_words(snapshot.cell(tool, view.col), report, tool)
                ),
                width,
            )));
            lines.push(Line::styled(
                truncate_to(format!(" {}{here} · {age}", machine.id), width),
                Style::default().dim(),
            ));
        }
        frame.render_widget(Paragraph::new(lines), area);
    }
}

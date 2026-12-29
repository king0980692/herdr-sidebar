//! The Usage view: agent quota cards and the machine metrics below them.

use super::*;

/// Reserve seven bottom rows, but always leave an agent row. Very short
/// views omit the separator/title before omitting metrics.
pub(super) fn usage_sections(area: Rect) -> (Rect, Rect) {
    let system_height = area.height.saturating_sub(1).min(7);
    let agent_height = area.height.saturating_sub(system_height);
    (
        Rect::new(area.x, area.y, area.width, agent_height),
        Rect::new(area.x, area.y + agent_height, area.width, system_height),
    )
}

impl App {
    /// `1` / the activity bar: show the Usage view, fetching if what we have
    /// is missing or older than [`USAGE_REFRESH`].
    pub fn open_usage(&mut self) {
        if !matches!(self.overlay, Some(Overlay::Usage)) {
            self.overlay = Some(Overlay::Usage);
            self.usage_scroll = 0;
            self.usage_folded = load_usage_folded();
        }
        if self
            .usage
            .as_ref()
            .is_none_or(|(_, at)| at.elapsed() >= USAGE_REFRESH)
        {
            self.fetch_usage();
        }
    }

    /// Start a background fetch unless one is already running.
    pub(super) fn fetch_usage(&mut self) {
        if self.usage_rx.is_some() {
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(herdr_sidebar::usage::fetch_all());
        });
        self.usage_rx = Some(rx);
    }

    /// Tick: take a finished fetch, and keep an open Usage view fresh.
    pub(super) fn collect_usage(&mut self) {
        if let Some(rx) = &self.usage_rx {
            match rx.try_recv() {
                Ok(providers) => {
                    self.usage = Some((providers, std::time::Instant::now()));
                    self.usage_rx = None;
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => self.usage_rx = None,
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
        if matches!(self.overlay, Some(Overlay::Usage))
            && self
                .usage
                .as_ref()
                .is_some_and(|(_, at)| at.elapsed() >= USAGE_REFRESH)
        {
            self.fetch_usage();
        }
    }

    pub(super) fn draw_usage(&mut self, frame: &mut Frame, area: Rect) {
        let (area, system_area) = usage_sections(area);
        Self::draw_system_metrics(frame, system_area, self.system_monitor.snapshot);
        let width = area.width as usize;
        let mut lines: Vec<Line> = Vec::new();
        let mut headers = std::mem::take(&mut self.usage_headers);
        let status = match (&self.usage, self.usage_rx.is_some()) {
            (_, true) => "updating…".to_string(),
            (Some((_, at)), false) => {
                format!("{} ago", short_duration(at.elapsed().as_secs() as i64))
            }
            (None, false) => String::new(),
        };
        let title = " USAGE";
        let pad = width.saturating_sub(title.len() + status.chars().count() + 1);
        lines.push(Line::from(vec![
            Span::styled(title, Style::default().bold().fg(palette().header_accent)),
            Span::raw(" ".repeat(pad)),
            Span::styled(status, Style::default().dim()),
        ]));
        match &self.usage {
            None => {
                lines.push(Line::raw(""));
                lines.push(Line::styled(
                    "  fetching usage…",
                    Style::default().dim().italic(),
                ));
            }
            Some((providers, _)) if providers.is_empty() => {
                lines.push(Line::raw(""));
                lines.push(Line::styled(
                    "  no signed-in agents found",
                    Style::default().dim().italic(),
                ));
            }
            Some((providers, _)) => {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs() as i64)
                    .unwrap_or(0);
                // Accounts of the same service (adjacent) share one card.
                let mut rest = providers.as_slice();
                headers.clear();
                while let Some(first) = rest.first() {
                    let group: Vec<_> = rest.iter().take_while(|p| p.name == first.name).collect();
                    rest = &rest[group.len()..];
                    lines.push(Line::raw(""));
                    let name = first.name.to_string();
                    let folded = self.usage_folded.contains(&name);
                    let selected = headers.len() == self.usage_cursor;
                    headers.push((lines.len(), name));
                    lines.extend(usage_card(&group, width, now, folded, selected));
                }
            }
        }
        self.usage_cursor = self.usage_cursor.min(headers.len().saturating_sub(1));
        let height = area.height as usize;
        // Keep the keyboard's card in view: its header, and as much of the
        // card as fits.
        if self.usage_snap
            && let Some((at, _)) = headers.get(self.usage_cursor)
        {
            let end = headers
                .get(self.usage_cursor + 1)
                .map_or(lines.len(), |(next, _)| next.saturating_sub(1));
            if *at < self.usage_scroll + 1 {
                self.usage_scroll = at.saturating_sub(1);
            } else if end > self.usage_scroll + height {
                self.usage_scroll = (end.saturating_sub(height)).min(at.saturating_sub(1));
            }
            self.usage_snap = false;
        }
        let max_scroll = lines.len().saturating_sub(height);
        self.usage_scroll = self.usage_scroll.min(max_scroll);
        self.usage_headers = headers;
        self.usage_area = area;
        let visible: Vec<Line> = lines
            .into_iter()
            .skip(self.usage_scroll)
            .take(height)
            .collect();
        frame.render_widget(Paragraph::new(visible), area);
    }

    pub(super) fn draw_system_metrics(
        frame: &mut Frame,
        area: Rect,
        snapshot: Option<herdr_sidebar::system_metrics::Snapshot>,
    ) {
        if area.is_empty() {
            return;
        }
        let mut lines = Vec::new();
        if area.height >= 7 {
            lines.push(Line::styled(
                "─".repeat(usize::from(area.width)),
                Style::default().dim(),
            ));
        }
        if area.height == 4 || area.height >= 6 {
            lines.push(Line::styled(
                " SYSTEM",
                Style::default().bold().fg(palette().header_accent),
            ));
        }
        let details = area.height >= 5;
        for (index, text) in herdr_sidebar::system_metrics::rows_with_bars(
            snapshot,
            usize::from(area.width),
            details,
        )
        .into_iter()
        .enumerate()
        {
            let summary = index == 0 || index == 1 || index == if details { 3 } else { 2 };
            if summary && area.width >= 17 {
                let chars: Vec<char> = text.chars().collect();
                let current = snapshot.and_then(|sample| match index {
                    0 => sample.cpu_percent,
                    1 => sample
                        .memory
                        .and_then(|(used, total)| {
                            herdr_sidebar::system_metrics::percent(used, total)
                        })
                        .map(|v| v as f32),
                    _ => sample
                        .disk
                        .and_then(|(used, total)| {
                            herdr_sidebar::system_metrics::percent(used, total)
                        })
                        .map(|v| v as f32),
                });
                let color = match current {
                    Some(v) if v >= 90.0 => palette().conflict,
                    Some(v) if v >= 70.0 => palette().warning,
                    _ => palette().accent,
                };
                lines.push(Line::from(vec![
                    Span::raw(chars[..8].iter().collect::<String>()),
                    Span::styled(
                        chars[8..chars.len() - 6].iter().collect::<String>(),
                        Style::default().fg(color),
                    ),
                    Span::styled(
                        chars[chars.len() - 6..].iter().collect::<String>(),
                        Style::default().fg(color).bold(),
                    ),
                ]));
            } else {
                lines.push(Line::styled(
                    text,
                    if summary {
                        Style::default()
                    } else {
                        Style::default().dim()
                    },
                ));
            }
        }
        frame.render_widget(Paragraph::new(lines), area);
    }

    /// Fold (`Some(true)`), unfold (`Some(false)`) or toggle (`None`) a
    /// Usage card, and remember it for every sidebar.
    pub(super) fn set_usage_fold(&mut self, name: &str, fold: Option<bool>) {
        let fold = fold.unwrap_or(!self.usage_folded.contains(name));
        if fold {
            self.usage_folded.insert(name.to_string());
        } else {
            self.usage_folded.remove(name);
        }
        save_usage_folded(&self.usage_folded);
        self.usage_snap = true;
    }
}

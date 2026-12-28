//! The Source Control activity's commit graph: a read-only, lane-colored
//! history sized for a narrow sidebar.
//!
//! The record parser and lane layout are ported from herdr-git-graph
//! (<https://github.com/jorge-huxley/herdr-git-graph>, MIT, © Jorge Huxley),
//! changed to emit one cell per lane so the graph spends as few columns as
//! possible and leaves the rest of a 24–80 column dock to the subjects.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Commits loaded into the graph.
pub const COMMIT_LIMIT: usize = 500;

/// Distinct lane colors the layout cycles through.
pub const LANE_PALETTE_SIZE: u8 = 12;

const EMPTY: char = ' ';
const PIPE: char = '│';
const COMMIT: char = '●';
pub const OVERFLOW: char = '…';

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitNode {
    pub hash: String,
    pub parents: Vec<String>,
    pub refs: Vec<String>,
    pub subject: String,
    pub author: String,
    pub timestamp: i64,
}

/// One lane glyph and its palette index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GraphCell {
    pub ch: char,
    pub color: u8,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GraphRow {
    pub cells: Vec<GraphCell>,
    /// The lanes that carry on below this commit, toward the next row.
    pub below: Vec<GraphCell>,
    pub commit: CommitNode,
}

impl GraphRow {
    pub fn graph_string(&self) -> String {
        self.cells.iter().map(|c| c.ch).collect()
    }

    pub fn short_hash(&self) -> &str {
        let end = self
            .commit
            .hash
            .char_indices()
            .nth(7)
            .map_or(self.commit.hash.len(), |(i, _)| i);
        &self.commit.hash[..end]
    }

    /// The lane glyphs cut to `max` columns, the last one marking the cut.
    pub fn clipped_cells(&self, max: usize) -> Vec<GraphCell> {
        if self.cells.len() <= max {
            return self.cells.clone();
        }
        if max == 0 {
            return Vec::new();
        }
        let mut cells = self.cells[..max].to_vec();
        let commit_hidden = !cells.iter().any(|c| c.ch == COMMIT);
        let last = &mut cells[max - 1];
        // The commit itself is past the cut: still show a dot for it.
        *last = if commit_hidden {
            let color = self
                .cells
                .iter()
                .find(|c| c.ch == COMMIT)
                .map_or(0, |c| c.color);
            GraphCell { ch: COMMIT, color }
        } else {
            GraphCell {
                ch: OVERFLOW,
                color: last.color,
            }
        };
        cells
    }
}

/// Which history the graph shows.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum BranchFilter {
    #[default]
    All,
    Local,
    Branch(String),
}

impl BranchFilter {
    pub fn label(&self) -> String {
        match self {
            BranchFilter::All => "all branches".into(),
            BranchFilter::Local => "local branches".into(),
            BranchFilter::Branch(name) => name.clone(),
        }
    }
}

/// How a ref decoration reads in a pill.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefKind {
    /// The checked-out branch (`HEAD -> main`), or a detached `HEAD`.
    Head,
    Local,
    Remote,
    Tag,
    /// Anything else under `refs/`: the stash, notes, …
    Other,
}

/// Classify a `git log --decorate=full` decoration and give its display
/// name: `HEAD -> refs/heads/main` → (Head, "main"), `refs/heads/feat/x` →
/// (Local, "feat/x"), `tag: refs/tags/v1` → (Tag, "v1"), a bare `HEAD`
/// (detached) → (Head, "HEAD"). The full names decide, so a local branch
/// with a slash is still local. Short names (`--decorate=short`) are read
/// as well as they can be.
pub fn classify_ref(raw: &str) -> (RefKind, &str) {
    if let Some(branch) = raw.strip_prefix("HEAD -> ") {
        let branch = branch.strip_prefix("refs/heads/").unwrap_or(branch);
        (RefKind::Head, branch)
    } else if raw == "HEAD" {
        (RefKind::Head, raw)
    } else if let Some(tag) = raw.strip_prefix("tag: ") {
        (RefKind::Tag, tag.strip_prefix("refs/tags/").unwrap_or(tag))
    } else if let Some(local) = raw.strip_prefix("refs/heads/") {
        (RefKind::Local, local)
    } else if let Some(remote) = raw.strip_prefix("refs/remotes/") {
        (RefKind::Remote, remote)
    } else if let Some(tag) = raw.strip_prefix("refs/tags/") {
        (RefKind::Tag, tag)
    } else if let Some(other) = raw.strip_prefix("refs/") {
        (RefKind::Other, other)
    } else if raw.contains('/') {
        (RefKind::Remote, raw)
    } else {
        (RefKind::Local, raw)
    }
}

/// A local branch's distance from its upstream, as `git` reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Divergence {
    pub ahead: u32,
    pub behind: u32,
}

/// `[ahead 2, behind 1]` (or `ahead 2, behind 1`) → Divergence; `gone` and
/// an empty track (in sync, or no upstream) → None.
fn parse_track(track: &str) -> Option<Divergence> {
    let mut out = Divergence::default();
    let mut seen = false;
    for part in track.trim().trim_matches(['[', ']']).split(',') {
        let mut words = part.split_whitespace();
        match (words.next(), words.next().and_then(|n| n.parse().ok())) {
            (Some("ahead"), Some(n)) => {
                out.ahead = n;
                seen = true;
            }
            (Some("behind"), Some(n)) => {
                out.behind = n;
                seen = true;
            }
            _ => {}
        }
    }
    seen.then_some(out)
}

/// Each local branch that has diverged from its upstream, by short name.
/// One `for-each-ref`, run with the history load, never per keypress.
pub fn divergence(root: &Path) -> HashMap<String, Divergence> {
    run(
        root,
        &[
            "for-each-ref",
            "--format=%(refname:short)%00%(upstream:track)",
            "refs/heads",
        ],
    )
    .map(|out| {
        out.lines()
            .filter_map(|line| {
                let (name, track) = line.split_once('\0')?;
                Some((sanitize(name), parse_track(track)?))
            })
            .collect()
    })
    .unwrap_or_default()
}

/// Parse `git log` records: six NUL-terminated fields each.
pub fn parse_log(raw: &str) -> Vec<CommitNode> {
    // Root commits have an empty parents field: keep empty fields, only
    // dropping the empties after the final terminator.
    let mut fields: Vec<&str> = raw.split('\0').collect();
    while fields.last().is_some_and(|s| s.trim().is_empty()) {
        fields.pop();
    }
    let mut commits = Vec::new();
    for chunk in fields.chunks(6) {
        let [hash, parents, refs, subject, author, timestamp] = chunk else {
            continue;
        };
        // Every record after the first starts on a new line.
        let hash = hash.trim();
        if hash.is_empty() {
            continue;
        }
        commits.push(CommitNode {
            hash: hash.to_string(),
            parents: parents.split_whitespace().map(str::to_string).collect(),
            refs: parse_refs(refs),
            subject: sanitize(subject.trim()),
            author: sanitize(author.trim()),
            timestamp: timestamp.trim().parse().unwrap_or(0),
        });
    }
    commits
}

/// Commit text with terminal control characters (escape sequences, BEL, …)
/// removed, so a hostile subject cannot restyle or move the cursor.
pub fn sanitize(text: &str) -> String {
    text.chars().filter(|c| !c.is_control()).collect()
}

fn parse_refs(raw: &str) -> Vec<String> {
    raw.trim()
        .trim_start_matches('(')
        .trim_end_matches(')')
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(sanitize)
        .collect()
}

/// Assign lanes and glyphs, one column per lane.
pub fn layout_graph(commits: Vec<CommitNode>) -> Vec<GraphRow> {
    let index: std::collections::HashMap<&str, usize> = commits
        .iter()
        .enumerate()
        .map(|(i, c)| (c.hash.as_str(), i))
        .collect();
    // Each live lane: the commit it is heading for, and its color.
    let mut lanes: Vec<Option<(usize, u8)>> = Vec::new();
    let mut next_color: u8 = 0;
    let mut layouts = Vec::with_capacity(commits.len());
    let mut belows = Vec::with_capacity(commits.len());

    for (idx, commit) in commits.iter().enumerate() {
        let incoming: Vec<usize> = lanes
            .iter()
            .enumerate()
            .filter_map(|(i, slot)| matches!(slot, Some((t, _)) if *t == idx).then_some(i))
            .collect();
        let lane = incoming.first().copied().unwrap_or_else(|| {
            lanes
                .iter()
                .position(Option::is_none)
                .unwrap_or(lanes.len())
        });
        if lanes.len() <= lane {
            lanes.resize(lane + 1, None);
        }
        let commit_color = lanes[lane]
            .map(|(_, c)| c)
            .unwrap_or_else(|| alloc_color(&mut next_color));
        let before = lanes.clone();

        // The lanes this commit's parents continue in.
        let mut parent_lanes: Vec<(usize, usize, u8)> = Vec::new();
        for (pi, parent) in commit.parents.iter().enumerate() {
            let Some(&target) = index.get(parent.as_str()) else {
                continue;
            };
            if pi == 0 {
                parent_lanes.push((lane, target, commit_color));
                continue;
            }
            let taken = |i: usize, pl: &[(usize, usize, u8)]| {
                i == lane || pl.iter().any(|(l, _, _)| *l == i)
            };
            // A lane already heading for this parent, passing by.
            let existing = before.iter().enumerate().position(|(i, slot)| {
                matches!(slot, Some((t, _)) if *t == target)
                    && !incoming.contains(&i)
                    && !taken(i, &parent_lanes)
            });
            let (pl, color) = match existing {
                Some(i) => (i, before[i].map_or(commit_color, |(_, c)| c)),
                None => {
                    // A side lane ending here, else a free lane, else a new one.
                    let free = incoming
                        .iter()
                        .copied()
                        .find(|&i| !taken(i, &parent_lanes))
                        .or_else(|| {
                            (0..lanes.len()).find(|&i| {
                                lanes[i].is_none()
                                    && !incoming.contains(&i)
                                    && !taken(i, &parent_lanes)
                            })
                        })
                        .unwrap_or_else(|| lanes.len().max(lane + 1));
                    (free, alloc_color(&mut next_color))
                }
            };
            if lanes.len() <= pl {
                lanes.resize(pl + 1, None);
            }
            parent_lanes.push((pl, target, color));
        }

        // The lanes after this row.
        for &i in &incoming {
            lanes[i] = None;
        }
        for &(pl, target, color) in &parent_lanes {
            lanes[pl] = Some((target, color));
        }

        // Lanes joined to the commit by a horizontal line this row.
        let joined: Vec<usize> = incoming
            .iter()
            .copied()
            .chain(parent_lanes.iter().map(|(l, _, _)| *l))
            .filter(|&i| i != lane)
            .collect();
        let lo = joined.iter().copied().min().unwrap_or(lane).min(lane);
        let hi = joined.iter().copied().max().unwrap_or(lane).max(lane);
        let width = before.len().max(lanes.len());
        let mut glyphs = Vec::with_capacity(width);
        for i in 0..width {
            if i == lane {
                glyphs.push(GraphCell {
                    ch: COMMIT,
                    color: commit_color,
                });
                continue;
            }
            let was = before.get(i).copied().flatten();
            let now = lanes.get(i).copied().flatten();
            // A lane passing straight through, not joined, keeps its line.
            let passing = was.is_some() && now.is_some() && !joined.contains(&i);
            let up = was.is_some();
            let down = now.is_some();
            let between = i >= lo && i <= hi;
            let toward = between;
            let away = if i < lane {
                joined.iter().any(|&j| j < i)
            } else {
                joined.iter().any(|&j| j > i)
            };
            let (left, right) = match (toward, i < lane) {
                (false, _) => (false, false),
                (true, true) => (away, true),
                (true, false) => (true, away),
            };
            let ch = if passing && !between {
                PIPE
            } else {
                box_glyph(up, down, left, right)
            };
            let color = if joined.contains(&i) {
                now.or(was).map_or(commit_color, |(_, c)| c)
            } else if up || down {
                was.or(now).map_or(commit_color, |(_, c)| c)
            } else {
                commit_color
            };
            glyphs.push(GraphCell { ch, color });
        }
        while glyphs.last().is_some_and(|g| g.ch == EMPTY) {
            glyphs.pop();
        }
        layouts.push(glyphs);

        while lanes.last().is_some_and(Option::is_none) {
            lanes.pop();
        }
        belows.push(
            lanes
                .iter()
                .map(|slot| match slot {
                    Some((_, color)) => GraphCell {
                        ch: PIPE,
                        color: *color,
                    },
                    None => GraphCell {
                        ch: EMPTY,
                        color: 0,
                    },
                })
                .collect(),
        );
    }

    commits
        .into_iter()
        .zip(layouts.into_iter().zip(belows))
        .map(|(commit, (cells, below))| GraphRow {
            cells,
            below,
            commit,
        })
        .collect()
}

/// The box-drawing character joining the given sides of a cell.
fn box_glyph(up: bool, down: bool, left: bool, right: bool) -> char {
    match (up, down, left, right) {
        (false, false, false, false) => EMPTY,
        (_, _, false, false) => PIPE,
        (false, false, _, _) => '─',
        (true, false, true, false) => '╯',
        (true, false, false, true) => '╰',
        (false, true, true, false) => '╮',
        (false, true, false, true) => '╭',
        (true, true, true, false) => '┤',
        (true, true, false, true) => '├',
        (true, false, true, true) => '┴',
        (false, true, true, true) => '┬',
        (true, true, true, true) => '┼',
    }
}

fn alloc_color(next: &mut u8) -> u8 {
    let color = *next % LANE_PALETTE_SIZE;
    *next = next.wrapping_add(1);
    color
}

/// A read-only `git` rooted at `dir`: no hooks, fsmonitor or external diff,
/// and no optional locks that could block the user's own git commands.
fn git(dir: &Path, args: &[&str]) -> Command {
    let mut command = Command::new("git");
    command
        .current_dir(dir)
        .args(["-c", "core.fsmonitor=false", "-c", "color.ui=false"])
        .args(["-c", "diff.external="])
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env("GIT_OPTIONAL_LOCKS", "0")
        // The upstream track and --shortstat are parsed by their English
        // words: a localized git would silently lose them.
        .env("LC_ALL", "C")
        .env("LANGUAGE", "C");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NO_WINDOW: no console flash per poll.
        command.creation_flags(0x0800_0000);
    }
    command
}

fn run(dir: &Path, args: &[&str]) -> Result<String, String> {
    let out = git(dir, args).output().map_err(|e| format!("git: {e}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        let err = String::from_utf8_lossy(&out.stderr);
        Err(err
            .lines()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("git failed")
            .trim()
            .to_string())
    }
}

/// The repository containing `dir`.
pub fn repo_root(dir: &Path) -> Result<PathBuf, String> {
    run(dir, &["rev-parse", "--show-toplevel"]).map(|s| PathBuf::from(s.trim()))
}

/// Changes whenever HEAD or any ref moves: cheap enough to poll.
pub fn signature(root: &Path) -> Result<String, String> {
    let head = run(root, &["rev-parse", "-q", "--verify", "HEAD"]).unwrap_or_default();
    let refs = run(root, &["for-each-ref", "--format=%(objectname) %(refname)"])?;
    Ok(format!("{head}\n{refs}"))
}

/// The newest `limit` commits under `filter`, laid out.
pub fn load(root: &Path, filter: &BranchFilter, limit: usize) -> Result<Vec<GraphRow>, String> {
    let limit = limit.to_string();
    let mut args = vec![
        "log",
        "--topo-order",
        "--date-order",
        "-n",
        &limit,
        "--decorate=full",
        "--pretty=format:%H%x00%P%x00%d%x00%s%x00%an%x00%at%x00",
    ];
    match filter {
        BranchFilter::All => args.push("--all"),
        BranchFilter::Local => args.push("--branches"),
        BranchFilter::Branch(name) => {
            args.push(name);
            args.push("--");
        }
    }
    let raw = match run(root, &args) {
        Ok(raw) => raw,
        // A repository with no commits yet has an empty graph, not an error.
        Err(e) if e.contains("does not have any commits") => String::new(),
        Err(e) => return Err(e),
    };
    Ok(layout_graph(parse_log(&raw)))
}

/// Local then remote branch names, for the filter picker.
pub fn branches(root: &Path) -> Vec<String> {
    run(
        root,
        &[
            "for-each-ref",
            "--format=%(refname:short)",
            "refs/heads",
            "refs/remotes",
        ],
    )
    .map(|out| {
        out.lines()
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.ends_with("/HEAD"))
            .map(str::to_string)
            .collect()
    })
    .unwrap_or_default()
}

/// What the details popup shows for one commit.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CommitDetail {
    pub hash: String,
    pub author: String,
    pub email: String,
    pub date: String,
    pub message: String,
    /// `git show --stat` lines.
    pub stat: Vec<String>,
}

pub fn detail(root: &Path, hash: &str) -> Result<CommitDetail, String> {
    let raw = run(
        root,
        &[
            "show",
            "-s",
            "--date=format:%Y-%m-%d %H:%M",
            "--format=%H%x00%an%x00%ae%x00%ad%x00%B",
            hash,
            "--",
        ],
    )?;
    let mut fields = raw.splitn(5, '\0');
    let mut next = || fields.next().unwrap_or_default().to_string();
    let mut detail = CommitDetail {
        hash: next(),
        author: next(),
        email: next(),
        date: next(),
        message: next().trim_end().to_string(),
        stat: Vec::new(),
    };
    detail.stat = run(
        root,
        &[
            "show",
            "--format=",
            "--stat=60,40",
            "--stat-graph-width=10",
            "--no-ext-diff",
            hash,
            "--",
        ],
    )
    .map(|s| {
        s.lines()
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty())
            .collect()
    })
    .unwrap_or_default();
    Ok(detail)
}

/// A commit's size: `git show --shortstat`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ShortStat {
    pub files: u32,
    pub insertions: u32,
    pub deletions: u32,
}

/// ` 3 files changed, 42 insertions(+), 18 deletions(-)` → ShortStat.
pub fn parse_shortstat(raw: &str) -> ShortStat {
    let mut stat = ShortStat::default();
    for part in raw.trim().split(',') {
        let mut words = part.split_whitespace();
        let (Some(n), Some(word)) = (words.next().and_then(|n| n.parse().ok()), words.next())
        else {
            continue;
        };
        if word.starts_with("file") {
            stat.files = n;
        } else if word.starts_with("insertion") {
            stat.insertions = n;
        } else if word.starts_with("deletion") {
            stat.deletions = n;
        }
    }
    stat
}

/// The size of one commit, for the inspector. Loaded lazily, off the UI
/// thread, once the cursor rests; merges count against their first parent.
pub fn shortstat(root: &Path, hash: &str) -> Result<ShortStat, String> {
    run(
        root,
        &[
            "show",
            "--format=",
            "--shortstat",
            "--no-ext-diff",
            "--first-parent",
            "-m",
            hash,
            "--",
        ],
    )
    .map(|raw| parse_shortstat(&raw))
}

/// "3h", "2d", "5w", … since `timestamp`.
pub fn relative_age(timestamp: i64, now: i64) -> String {
    let secs = (now - timestamp).max(0);
    let (n, unit) = match secs {
        s if s < 60 => return "now".into(),
        s if s < 3_600 => (s / 60, "m"),
        s if s < 86_400 => (s / 3_600, "h"),
        s if s < 7 * 86_400 => (s / 86_400, "d"),
        s if s < 30 * 86_400 => (s / (7 * 86_400), "w"),
        s if s < 365 * 86_400 => (s / (30 * 86_400), "mo"),
        s => (s / (365 * 86_400), "y"),
    };
    format!("{n}{unit}")
}

/// Whether `row` matches every word of `query` (subject, author, hash, and
/// ref names as shown, not `refs/heads/…`, so `heads` matches nothing).
pub fn matches_query(row: &GraphRow, query: &str) -> bool {
    let refs: Vec<&str> = row.commit.refs.iter().map(|r| classify_ref(r).1).collect();
    let hay = format!(
        "{} {} {} {}",
        row.commit.subject,
        row.commit.author,
        row.commit.hash,
        refs.join(" ")
    )
    .to_lowercase();
    query
        .split_whitespace()
        .all(|word| hay.contains(&word.to_lowercase()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(hash: &str, parents: &[&str]) -> CommitNode {
        CommitNode {
            hash: hash.into(),
            parents: parents.iter().map(|s| s.to_string()).collect(),
            refs: Vec::new(),
            subject: hash.into(),
            author: "T".into(),
            timestamp: 0,
        }
    }

    fn graph(commits: Vec<CommitNode>) -> Vec<String> {
        layout_graph(commits)
            .iter()
            .map(GraphRow::graph_string)
            .collect()
    }

    #[test]
    fn parses_records_including_a_root_commit() {
        let raw = concat!(
            "abc\0def\0 (HEAD -> main, origin/main, tag: v1)\0Fix bug\0Alice\0",
            "1700000000\0\n",
            "def\0\0\0Root\0Bob\0",
            "1600000000\0"
        );
        let commits = parse_log(raw);
        assert_eq!(commits.len(), 2);
        assert_eq!(commits[0].parents, vec!["def"]);
        assert_eq!(
            commits[0].refs,
            vec!["HEAD -> main", "origin/main", "tag: v1"]
        );
        assert_eq!(commits[1].hash, "def");
        assert!(commits[1].parents.is_empty());
        assert_eq!(commits[1].timestamp, 1_600_000_000);
    }

    #[test]
    fn linear_history_is_one_lane() {
        let rows = graph(vec![node("c", &["b"]), node("b", &["a"]), node("a", &[])]);
        assert_eq!(rows, vec!["●", "●", "●"]);
    }

    #[test]
    fn a_merge_opens_a_second_lane_that_joins_back() {
        let rows = graph(vec![
            node("m", &["a", "b"]),
            node("b", &["r"]),
            node("a", &["r"]),
            node("r", &[]),
        ]);
        assert_eq!(rows, vec!["●╮", "│●", "●│", "●╯"]);
    }

    #[test]
    fn a_merge_into_a_lane_on_the_left_bends_toward_it() {
        // `side` is on lane 0 (its tip came first); main's merge of it sits
        // on lane 1 and its arm must open toward the left.
        let rows = graph(vec![
            node("tip", &["side"]),
            node("main", &["m"]),
            node("m", &["base", "side"]),
            node("side", &["root"]),
            node("base", &["root"]),
            node("root", &[]),
        ]);
        assert_eq!(rows[2], "├●", "{rows:?}");
        assert!(rows.iter().all(|r| !r.contains('┤')), "{rows:?}");
    }

    #[test]
    fn an_octopus_merge_gives_every_parent_its_own_lane() {
        let rows = graph(vec![
            node("o", &["m", "a", "b", "c"]),
            node("c", &["m"]),
            node("b", &["m"]),
            node("a", &["m"]),
            node("m", &[]),
        ]);
        assert_eq!(rows[0], "●┬┬╮", "{rows:?}");
        assert_eq!(rows[4], "●┴┴╯", "{rows:?}");
        assert!(
            rows[1..4].iter().all(|r| r.chars().count() == 4),
            "{rows:?}"
        );
    }

    #[test]
    fn a_lane_ending_and_starting_at_one_commit_runs_through() {
        // `x` ends side lane 1 (from `t`) and opens a new parent there.
        let rows = graph(vec![
            node("t", &["x"]),
            node("y", &["x"]),
            node("x", &["p", "q"]),
            node("q", &["p"]),
            node("p", &[]),
        ]);
        assert_eq!(rows[2], "●┤", "{rows:?}");
    }

    #[test]
    fn lanes_of_a_merge_get_distinct_colors() {
        let rows = layout_graph(vec![
            node("m", &["a", "b"]),
            node("b", &["r"]),
            node("a", &["r"]),
            node("r", &[]),
        ]);
        assert_ne!(rows[0].cells[0].color, rows[0].cells[1].color);
        // The side branch keeps its lane's color down to the join.
        assert_eq!(rows[0].cells[1].color, rows[1].cells[1].color);
    }

    #[test]
    fn a_merge_into_a_lane_already_heading_for_the_parent_reuses_it() {
        // Two merges of the same side commit: no third lane appears.
        let rows = graph(vec![
            node("m2", &["m1", "s"]),
            node("m1", &["a", "s"]),
            node("s", &["r"]),
            node("a", &["r"]),
            node("r", &[]),
        ]);
        assert!(rows.iter().all(|r| r.chars().count() <= 2), "{rows:?}");
    }

    #[test]
    fn parents_outside_the_loaded_window_end_the_lane() {
        let rows = graph(vec![node("b", &["a"]), node("a", &["outside"])]);
        assert_eq!(rows, vec!["●", "●"]);
    }

    #[test]
    fn clipping_keeps_a_visible_commit_dot() {
        let row = GraphRow {
            cells: "││││●"
                .chars()
                .map(|ch| GraphCell { ch, color: 3 })
                .collect(),
            below: Vec::new(),
            commit: node("x", &[]),
        };
        let clipped: String = row.clipped_cells(3).iter().map(|c| c.ch).collect();
        assert_eq!(clipped, "││●");
        let wide: String = row.clipped_cells(9).iter().map(|c| c.ch).collect();
        assert_eq!(wide, "││││●");
        let row = GraphRow {
            cells: "●│││"
                .chars()
                .map(|ch| GraphCell { ch, color: 1 })
                .collect(),
            below: Vec::new(),
            commit: node("x", &[]),
        };
        let clipped: String = row.clipped_cells(3).iter().map(|c| c.ch).collect();
        assert_eq!(clipped, "●│…");
    }

    #[test]
    fn full_ref_names_decide_the_kind() {
        assert_eq!(
            classify_ref("HEAD -> refs/heads/feature/session"),
            (RefKind::Head, "feature/session")
        );
        assert_eq!(
            classify_ref("refs/heads/feature/session"),
            (RefKind::Local, "feature/session")
        );
        assert_eq!(
            classify_ref("refs/remotes/origin/main"),
            (RefKind::Remote, "origin/main")
        );
        assert_eq!(classify_ref("tag: refs/tags/v1.2"), (RefKind::Tag, "v1.2"));
        assert_eq!(classify_ref("HEAD"), (RefKind::Head, "HEAD"));
        assert_eq!(classify_ref("refs/stash"), (RefKind::Other, "stash"));
    }

    #[test]
    fn upstream_tracks_and_shortstats_parse() {
        assert_eq!(
            parse_track("[ahead 2, behind 1]"),
            Some(Divergence {
                ahead: 2,
                behind: 1
            })
        );
        assert_eq!(
            parse_track("[behind 3]"),
            Some(Divergence {
                ahead: 0,
                behind: 3
            })
        );
        assert_eq!(parse_track(""), None);
        assert_eq!(parse_track("[gone]"), None);
        assert_eq!(
            parse_shortstat(" 3 files changed, 42 insertions(+), 18 deletions(-)\n"),
            ShortStat {
                files: 3,
                insertions: 42,
                deletions: 18
            }
        );
        assert_eq!(
            parse_shortstat(" 1 file changed, 1 deletion(-)"),
            ShortStat {
                files: 1,
                insertions: 0,
                deletions: 1
            }
        );
    }

    #[test]
    fn refs_are_classified_for_their_pills() {
        assert_eq!(classify_ref("HEAD -> main"), (RefKind::Head, "main"));
        assert_eq!(classify_ref("tag: v1.2"), (RefKind::Tag, "v1.2"));
        assert_eq!(
            classify_ref("origin/main"),
            (RefKind::Remote, "origin/main")
        );
        assert_eq!(classify_ref("feature"), (RefKind::Local, "feature"));
    }

    #[test]
    fn queries_match_every_word_anywhere() {
        let mut commit = node("abc1234", &[]);
        commit.subject = "Fix lane corners".into();
        commit.author = "Jorge".into();
        commit.refs = vec!["origin/main".into()];
        let row = GraphRow {
            cells: Vec::new(),
            below: Vec::new(),
            commit,
        };
        assert!(matches_query(&row, "lane jorge"));
        assert!(matches_query(&row, "ABC12 origin"));
        assert!(!matches_query(&row, "lane nobody"));
        let mut full = node("def5678", &[]);
        full.refs = vec!["HEAD -> refs/heads/main".into(), "tag: refs/tags/v2".into()];
        let row = GraphRow {
            cells: Vec::new(),
            below: Vec::new(),
            commit: full,
        };
        assert!(matches_query(&row, "main v2"));
        assert!(!matches_query(&row, "heads"));
        assert!(!matches_query(&row, "refs"));
    }

    #[test]
    fn the_row_below_carries_every_open_lane() {
        let rows = layout_graph(vec![
            node("m", &["a", "b"]),
            node("b", &["r"]),
            node("a", &["r"]),
            node("r", &[]),
        ]);
        let below: Vec<String> = rows
            .iter()
            .map(|r| r.below.iter().map(|c| c.ch).collect())
            .collect();
        assert_eq!(below, vec!["││", "││", "││", ""]);
    }

    #[test]
    fn control_characters_never_reach_the_screen() {
        let raw = concat!(
            "abc\0\0(HEAD -> ma\x1b[2Jin)\0Fix \x1b[31mred\x07\0Al\x1bice\0",
            "1\0"
        );
        let commit = &parse_log(raw)[0];
        assert_eq!(commit.subject, "Fix [31mred");
        assert_eq!(commit.author, "Alice");
        assert_eq!(commit.refs, vec!["HEAD -> ma[2Jin"]);
    }

    #[test]
    fn ages_are_short() {
        assert_eq!(relative_age(0, 30), "now");
        assert_eq!(relative_age(0, 7_200), "2h");
        assert_eq!(relative_age(0, 3 * 86_400), "3d");
        assert_eq!(relative_age(0, 400 * 86_400), "1y");
    }

    /// Divergence, sizes, a detached HEAD and a shallow clone, through the
    /// real `git`, with the user's locale ignored.
    #[test]
    fn reads_upstreams_sizes_detached_and_shallow_history() {
        let base = std::env::temp_dir().join(format!("gitgraph-up-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).expect("temp dir");
        let git_in = |dir: &Path, args: &[&str]| {
            let out = Command::new("git")
                .args(["-c", "user.name=T", "-c", "user.email=t@e"])
                .args([
                    "-c",
                    "commit.gpgsign=false",
                    "-c",
                    "init.defaultBranch=main",
                ])
                .args(args)
                .current_dir(dir)
                .env("LANG", "zh_TW.UTF-8")
                .output()
                .expect("git");
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        let remote = base.join("remote.git");
        let work = base.join("work");
        std::fs::create_dir_all(&work).expect("work");
        git_in(&base, &["init", "-q", "--bare", "remote.git"]);
        git_in(&work, &["init", "-q"]);
        std::fs::write(work.join("a.txt"), "one\ntwo\n").expect("write");
        git_in(&work, &["add", "a.txt"]);
        git_in(&work, &["commit", "-q", "-m", "add a"]);
        git_in(
            &work,
            &["remote", "add", "origin", remote.to_str().expect("utf8")],
        );
        git_in(&work, &["push", "-q", "-u", "origin", "main"]);
        // Someone else pushes one commit; we make two of our own.
        let other = base.join("other");
        git_in(
            &base,
            &["clone", "-q", remote.to_str().expect("utf8"), "other"],
        );
        git_in(&other, &["commit", "-q", "--allow-empty", "-m", "theirs"]);
        git_in(&other, &["push", "-q"]);
        git_in(&work, &["fetch", "-q"]);
        std::fs::write(work.join("a.txt"), "one\n2\nthree\n").expect("write");
        std::fs::write(work.join("b.txt"), "b\n").expect("write");
        git_in(&work, &["add", "-A"]);
        git_in(&work, &["commit", "-q", "-m", "change a, add b"]);
        git_in(&work, &["commit", "-q", "--allow-empty", "-m", "ours"]);
        let root = repo_root(&work).expect("root");
        assert_eq!(
            divergence(&root).get("main"),
            Some(&Divergence {
                ahead: 2,
                behind: 1
            })
        );
        let rows = load(&root, &BranchFilter::All, 10).expect("log");
        let changed = rows
            .iter()
            .find(|r| r.commit.subject == "change a, add b")
            .expect("row");
        assert_eq!(
            shortstat(&root, &changed.commit.hash).expect("stat"),
            ShortStat {
                files: 2,
                insertions: 3,
                deletions: 1
            }
        );
        assert!(rows.iter().any(|r| {
            r.commit
                .refs
                .iter()
                .any(|x| x == "refs/remotes/origin/main")
        }));
        // Detached HEAD: a bare `HEAD` decoration.
        git_in(&work, &["checkout", "-q", "--detach", "HEAD~1"]);
        let rows = load(&root, &BranchFilter::All, 10).expect("log");
        let detached = rows
            .iter()
            .find(|r| r.commit.subject == "change a, add b")
            .expect("row");
        assert!(
            detached
                .commit
                .refs
                .iter()
                .any(|r| classify_ref(r) == (RefKind::Head, "HEAD"))
        );
        // A shallow clone: the oldest loaded commit has a parent git does not have.
        let shallow = base.join("shallow");
        let url = format!("file://{}", work.display());
        git_in(
            &base,
            &[
                "clone",
                "-q",
                "--depth",
                "1",
                "--no-single-branch",
                &url,
                "shallow",
            ],
        );
        let rows = load(&repo_root(&shallow).expect("root"), &BranchFilter::All, 10).expect("log");
        assert!(!rows.is_empty());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn loads_a_real_repository() {
        let dir = std::env::temp_dir().join(format!("gitgraph-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        let sh = |args: &[&str]| {
            let ok = Command::new("git")
                .args([
                    "-c",
                    "user.name=T",
                    "-c",
                    "user.email=t@e",
                    "-c",
                    "commit.gpgsign=false",
                ])
                .args(args)
                .current_dir(&dir)
                .output()
                .is_ok_and(|o| o.status.success());
            assert!(ok, "git {args:?}");
        };
        sh(&["init", "-q", "-b", "main"]);
        let root = repo_root(&dir).expect("root");
        assert!(
            load(&root, &BranchFilter::All, 10)
                .expect("empty")
                .is_empty()
        );
        sh(&["commit", "-q", "--allow-empty", "-m", "first"]);
        sh(&["checkout", "-q", "-b", "side"]);
        sh(&["commit", "-q", "--allow-empty", "-m", "side work"]);
        sh(&["checkout", "-q", "main"]);
        sh(&["commit", "-q", "--allow-empty", "-m", "main work"]);
        sh(&["merge", "-q", "--no-ff", "--no-edit", "side"]);
        let rows = load(&root, &BranchFilter::All, 10).expect("log");
        assert_eq!(rows.len(), 4);
        assert!(
            rows[0]
                .commit
                .refs
                .iter()
                .any(|r| r == "HEAD -> refs/heads/main")
        );
        assert!(rows[0].graph_string().contains('╮'));
        let side = load(&root, &BranchFilter::Branch("side".into()), 10).expect("side");
        assert_eq!(side.len(), 2);
        assert_eq!(branches(&root), vec!["main", "side"]);
        // No upstream: nothing has diverged.
        assert!(divergence(&root).is_empty());
        let size = shortstat(&root, &rows[0].commit.hash).expect("shortstat");
        assert_eq!(size, ShortStat::default());
        let d = detail(&root, &rows[0].commit.hash).expect("detail");
        assert!(d.message.starts_with("Merge branch"));
        assert_eq!(d.author, "T");
        let before = signature(&root).expect("sig");
        sh(&["commit", "-q", "--allow-empty", "-m", "more"]);
        assert_ne!(before, signature(&root).expect("sig"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}

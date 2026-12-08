//! The Source Control activity's commit graph: a read-only, lane-colored
//! history sized for a narrow sidebar.
//!
//! The record parser and lane layout are ported from herdr-git-graph
//! (<https://github.com/jorge-huxley/herdr-git-graph>, MIT, © Jorge Huxley),
//! changed to emit one cell per lane so the graph spends as few columns as
//! possible and leaves the rest of a 24–80 column dock to the subjects.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Commits loaded into the graph.
pub const COMMIT_LIMIT: usize = 500;

/// Distinct lane colors the layout cycles through.
pub const LANE_PALETTE_SIZE: u8 = 8;

const EMPTY: char = ' ';
const PIPE: char = '│';
const COMMIT: char = '●';
const HORIZ: char = '─';
/// A merge arm turning down into a new lane, right or left of the commit.
const ARM_RIGHT: char = '╮';
const ARM_LEFT: char = '╭';
/// A merge arm joining a lane that continues, right or left of the commit.
const JOIN_RIGHT: char = '┤';
const JOIN_LEFT: char = '├';
/// A side lane ending in this row's commit, from the right or the left.
const END_RIGHT: char = '╯';
const END_LEFT: char = '╰';
/// A side lane ending under the arm of another.
const END_UNDER: char = '┴';
/// An arm crossing a lane that passes straight down.
const CROSS: char = '┼';
/// The graph is cut here: more lanes than fit.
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
    Head,
    Local,
    Remote,
    Tag,
}

/// `HEAD -> main` → (Head, "main"), `tag: v1` → (Tag, "v1"), …
pub fn classify_ref(raw: &str) -> (RefKind, &str) {
    if let Some(branch) = raw.strip_prefix("HEAD -> ") {
        (RefKind::Head, branch)
    } else if raw == "HEAD" {
        (RefKind::Head, raw)
    } else if let Some(tag) = raw.strip_prefix("tag: ") {
        (RefKind::Tag, tag)
    } else if raw.contains('/') && !raw.starts_with("refs/heads/") {
        (RefKind::Remote, raw)
    } else {
        (RefKind::Local, raw)
    }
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
            subject: subject.trim().to_string(),
            author: author.trim().to_string(),
            timestamp: timestamp.trim().parse().unwrap_or(0),
        });
    }
    commits
}

fn parse_refs(raw: &str) -> Vec<String> {
    raw.trim()
        .trim_start_matches('(')
        .trim_end_matches(')')
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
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
    let mut layouts: Vec<Vec<GraphCell>> = Vec::with_capacity(commits.len());

    for (idx, commit) in commits.iter().enumerate() {
        let mut incoming: Vec<usize> = lanes
            .iter()
            .enumerate()
            .filter_map(|(i, slot)| matches!(slot, Some((t, _)) if *t == idx).then_some(i))
            .collect();
        let lane = match incoming.first() {
            Some(&first) => first,
            None => {
                let free = lanes.iter().position(Option::is_none).unwrap_or_else(|| {
                    lanes.push(None);
                    lanes.len() - 1
                });
                incoming.push(free);
                free
            }
        };
        let commit_color = lanes[lane]
            .map(|(_, c)| c)
            .unwrap_or_else(|| alloc_color(&mut next_color));

        let mut glyphs = vec![
            GraphCell {
                ch: EMPTY,
                color: 0
            };
            lanes.len()
        ];
        for (i, slot) in lanes.iter().enumerate() {
            if let Some((_, color)) = slot
                && i != lane
                && !incoming.contains(&i)
            {
                glyphs[i] = GraphCell {
                    ch: PIPE,
                    color: *color,
                };
            }
        }

        // Side lanes that also end here join into the commit.
        if incoming.len() > 1 {
            let lo = incoming.iter().copied().min().unwrap_or(lane);
            let hi = incoming.iter().copied().max().unwrap_or(lane);
            for (i, glyph) in glyphs.iter_mut().enumerate().take(hi + 1).skip(lo) {
                if i == lane {
                    continue;
                }
                if incoming.contains(&i) {
                    let color = lanes[i].map_or(commit_color, |(_, c)| c);
                    let ch = if i == hi && i > lane {
                        END_RIGHT
                    } else if i == lo && i < lane {
                        END_LEFT
                    } else {
                        END_UNDER
                    };
                    *glyph = GraphCell { ch, color };
                } else if glyph.ch == EMPTY {
                    *glyph = GraphCell {
                        ch: HORIZ,
                        color: commit_color,
                    };
                } else if glyph.ch == PIPE {
                    glyph.ch = CROSS;
                }
            }
        }

        // Lanes the parents continue in after this row.
        let mut parent_lanes: Vec<(usize, u8)> = Vec::new();
        for (pi, parent) in commit.parents.iter().enumerate() {
            if !index.contains_key(parent.as_str()) {
                continue;
            }
            if pi == 0 {
                parent_lanes.push((lane, commit_color));
                continue;
            }
            // A parent another lane already heads for keeps that lane.
            let existing = lanes.iter().enumerate().find_map(|(i, slot)| {
                matches!(slot, Some((t, _)) if Some(t) == index.get(parent.as_str()))
                    .then_some(i)
                    .filter(|i| !incoming.contains(i))
            });
            let pl = existing
                .or_else(|| incoming.iter().copied().find(|&i| i != lane))
                .or_else(|| {
                    lanes.iter().enumerate().position(|(i, l)| {
                        l.is_none() && i != lane && !parent_lanes.iter().any(|(p, _)| *p == i)
                    })
                })
                .unwrap_or_else(|| {
                    lanes.push(None);
                    lanes.len() - 1
                });
            while glyphs.len() <= pl {
                glyphs.push(GraphCell {
                    ch: EMPTY,
                    color: 0,
                });
            }
            let color = match existing {
                Some(i) => lanes[i].map_or(commit_color, |(_, c)| c),
                None => alloc_color(&mut next_color),
            };
            parent_lanes.push((pl, color));
        }

        // Merge arms out to the other parents' lanes.
        if parent_lanes.len() > 1 {
            let lo = parent_lanes.iter().map(|(l, _)| *l).min().unwrap_or(lane);
            let hi = parent_lanes.iter().map(|(l, _)| *l).max().unwrap_or(lane);
            for (i, glyph) in glyphs.iter_mut().enumerate().take(hi + 1).skip(lo) {
                if i == lane {
                    continue;
                }
                if let Some(&(_, color)) = parent_lanes.iter().find(|(l, _)| *l == i) {
                    let continuing = glyph.ch == PIPE;
                    let ch = match (i > lane, continuing) {
                        (true, true) => JOIN_RIGHT,
                        (true, false) => ARM_RIGHT,
                        (false, true) => JOIN_LEFT,
                        (false, false) => ARM_LEFT,
                    };
                    *glyph = GraphCell { ch, color };
                } else if glyph.ch == EMPTY {
                    *glyph = GraphCell {
                        ch: HORIZ,
                        color: commit_color,
                    };
                } else if glyph.ch == PIPE {
                    glyph.ch = CROSS;
                }
            }
        }
        glyphs[lane] = GraphCell {
            ch: COMMIT,
            color: commit_color,
        };
        while glyphs.last().is_some_and(|g| g.ch == EMPTY) {
            glyphs.pop();
        }
        layouts.push(glyphs);

        for &i in &incoming {
            if let Some(slot) = lanes.get_mut(i) {
                *slot = None;
            }
        }
        let mut targets = commit
            .parents
            .iter()
            .filter_map(|p| index.get(p.as_str()).copied());
        for &(pl, color) in &parent_lanes {
            if let Some(target) = targets.next() {
                while lanes.len() <= pl {
                    lanes.push(None);
                }
                lanes[pl] = Some((target, color));
            }
        }
        while lanes.last().is_some_and(Option::is_none) {
            lanes.pop();
        }
    }

    commits
        .into_iter()
        .zip(layouts)
        .map(|(commit, cells)| GraphRow { cells, commit })
        .collect()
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
        .env("GIT_OPTIONAL_LOCKS", "0");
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
        "--decorate=short",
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

/// Whether `row` matches every word of `query` (subject, author, hash, refs).
pub fn matches_query(row: &GraphRow, query: &str) -> bool {
    let hay = format!(
        "{} {} {} {}",
        row.commit.subject,
        row.commit.author,
        row.commit.hash,
        row.commit.refs.join(" ")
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
            commit: node("x", &[]),
        };
        let clipped: String = row.clipped_cells(3).iter().map(|c| c.ch).collect();
        assert_eq!(clipped, "●│…");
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
            commit,
        };
        assert!(matches_query(&row, "lane jorge"));
        assert!(matches_query(&row, "ABC12 origin"));
        assert!(!matches_query(&row, "lane nobody"));
    }

    #[test]
    fn ages_are_short() {
        assert_eq!(relative_age(0, 30), "now");
        assert_eq!(relative_age(0, 7_200), "2h");
        assert_eq!(relative_age(0, 3 * 86_400), "3d");
        assert_eq!(relative_age(0, 400 * 86_400), "1y");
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
        assert!(rows[0].commit.refs.iter().any(|r| r == "HEAD -> main"));
        assert!(rows[0].graph_string().contains('╮'));
        let side = load(&root, &BranchFilter::Branch("side".into()), 10).expect("side");
        assert_eq!(side.len(), 2);
        assert_eq!(branches(&root), vec!["main", "side"]);
        let d = detail(&root, &rows[0].commit.hash).expect("detail");
        assert!(d.message.starts_with("Merge branch"));
        assert_eq!(d.author, "T");
        let before = signature(&root).expect("sig");
        sh(&["commit", "-q", "--allow-empty", "-m", "more"]);
        assert_ne!(before, signature(&root).expect("sig"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}

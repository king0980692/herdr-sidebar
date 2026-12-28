//! Inline labels for the commit graph: which labels a row could carry
//! ([`candidates`]) and which of them fit, how long, in the columns left of
//! the graph ([`layout`]). Pure text and widths in terminal cells; the view
//! styles the result.

use std::collections::HashMap;

use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::gitgraph::{Divergence, GraphRow, RefKind, classify_ref};
use crate::graphsemantic::Roles;

/// What a label says, which also picks its style.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LabelKind {
    /// The selected commit's subject.
    Selected,
    /// `HEAD` (the current branch follows as [`LabelKind::Local`]).
    Head,
    Local,
    /// A search match's subject.
    Search,
    Tag,
    Remote,
    /// A merge's subject, shortened.
    Merge,
    /// The fork mark on a commit two or more branches grow from.
    BranchPoint,
    /// A subject near the cursor: `near` is 1 or 2 rows away.
    Neighbor {
        near: u8,
    },
    /// Every subject, in Detailed mode.
    Detailed,
    /// `+N` refs that did not fit.
    More,
    /// A folded chain: `⋮ 12 commits`.
    Fold,
}

impl LabelKind {
    /// Who keeps their room when the row is too narrow for everything.
    pub fn priority(self) -> u8 {
        match self {
            LabelKind::Selected => 100,
            LabelKind::Head => 95,
            LabelKind::Local => 90,
            LabelKind::Search => 85,
            LabelKind::Tag => 80,
            LabelKind::Remote => 70,
            LabelKind::Merge => 60,
            LabelKind::BranchPoint => 50,
            LabelKind::Neighbor { .. } => 40,
            LabelKind::Detailed => 30,
            LabelKind::Fold => 100,
            LabelKind::More => 0,
        }
    }

    fn is_ref(self) -> bool {
        matches!(
            self,
            LabelKind::Head | LabelKind::Local | LabelKind::Tag | LabelKind::Remote
        )
    }
}

/// One label a row could show: whole `forms` from longest to shortest,
/// and the text to `cut` with `…` when no form fits but [`Candidate::cut_min`]
/// columns do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub kind: LabelKind,
    /// Usually the kind's; lower for a remote that mirrors a local branch.
    pub priority: u8,
    pub forms: Vec<String>,
    pub cut: Option<String>,
}

/// A cut ref keeps this many columns at least, `…` included: fewer would
/// not say which branch (`fix/…`), so it gives way to `+N` instead. A
/// remote also keeps its remote's name (`origin/` + 5).
const REF_MIN_CUT: usize = 8;
/// A cut subject keeps this many columns at least (`fea…` says nothing).
const TEXT_MIN_CUT: usize = 8;
/// The selected subject may be cut shorter: its row is lit anyway.
const SELECTED_MIN_CUT: usize = 4;

impl Candidate {
    fn whole(kind: LabelKind, forms: Vec<String>) -> Self {
        Candidate {
            kind,
            priority: kind.priority(),
            forms,
            cut: None,
        }
    }

    fn cuttable(kind: LabelKind, forms: Vec<String>, cut: String) -> Self {
        Candidate {
            kind,
            priority: kind.priority(),
            forms,
            cut: Some(cut),
        }
    }

    fn cut_min(&self) -> Option<usize> {
        let cut = self.cut.as_ref()?;
        let floor = match self.kind {
            LabelKind::Remote => cut.split_once('/').map_or(REF_MIN_CUT, |(remote, _)| {
                remote.width() + 1 + REF_MIN_CUT - 3
            }),
            LabelKind::Selected => SELECTED_MIN_CUT,
            kind if kind.is_ref() => REF_MIN_CUT,
            _ => TEXT_MIN_CUT,
        };
        Some(cut.width().min(floor))
    }

    fn min_width(&self) -> usize {
        let last = self.forms.last().map_or(usize::MAX, |f| f.width());
        self.cut_min().map_or(last, |m| m.min(last))
    }

    fn full_width(&self) -> usize {
        self.forms.first().map_or(0, |f| f.width())
    }

    /// The text for `width` columns: the longest whole form that fits,
    /// else the cut text, else the shortest form that fits, else nothing.
    fn text_for(&self, width: usize) -> String {
        let fits = |f: &&String| f.width() <= width;
        let whole = self.forms.iter().find(fits);
        let best_whole = whole.map_or(0, |f| f.width());
        if let (Some(cut), Some(min)) = (&self.cut, self.cut_min())
            && width >= min
        {
            let cut = truncate(cut, width);
            // A whole form beats a cut one of the same or a little more room.
            if whole.is_none() || cut.width() > best_whole + 2 {
                return cut;
            }
        }
        whole.cloned().unwrap_or_default()
    }
}

/// A label placed on the row, in reading order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Placed {
    pub kind: LabelKind,
    pub text: String,
}

/// The tag mark before a tag name.
pub const TAG_MARK: &str = "◇";
/// The fork mark on a branch point: the branch symbol the sidebar already
/// uses for its branch filter, which common terminal fonts carry.
pub const FORK_MARK: &str = "⎇";

/// What the row is to the user right now.
#[derive(Debug, Clone, Copy, Default)]
pub struct RowState {
    pub selected: bool,
    pub matched: bool,
    /// 1 or 2 when the row is that many commit rows from the cursor.
    pub near: Option<u8>,
    /// Detailed mode: every subject shows.
    pub detailed: bool,
}

/// `Merge branch 'feature/x' into main` → `Merge feature/x`; `Merge pull
/// request #12 from org/branch` → `Merge #12 org/branch`. Only shortens
/// git's own merge wording; anything else is returned as it is.
pub fn short_merge_subject(subject: &str) -> String {
    let quoted = |s: &str| {
        let s = s.trim_start();
        let rest = s.strip_prefix(['\'', '"'])?;
        let end = rest.find(['\'', '"'])?;
        Some(rest[..end].to_string())
    };
    if let Some(rest) = subject
        .strip_prefix("Merge branch ")
        .or_else(|| subject.strip_prefix("Merge remote-tracking branch "))
        && let Some(name) = quoted(rest)
    {
        return format!("Merge {name}");
    }
    if let Some(rest) = subject.strip_prefix("Merge pull request ") {
        let mut words = rest.split_whitespace();
        if let (Some(number), Some("from"), Some(branch)) =
            (words.next(), words.next(), words.next())
        {
            return format!("Merge {number} {branch}");
        }
    }
    subject.to_string()
}

/// Priority of a remote branch whose local branch of the same name sits on
/// the same commit: it says nothing new, so it is the first ref to go.
const MIRROR_PRIORITY: u8 = 20;

/// The labels `row` could show, in no particular order.
pub fn candidates(
    row: &GraphRow,
    roles: Roles,
    state: RowState,
    divergence: &HashMap<String, Divergence>,
) -> Vec<Candidate> {
    let refs: Vec<(RefKind, &str)> = row.commit.refs.iter().map(|r| classify_ref(r)).collect();
    let locals: Vec<&str> = refs
        .iter()
        .filter(|(k, n)| *k == RefKind::Local || (*k == RefKind::Head && *n != "HEAD"))
        .map(|(_, n)| *n)
        .collect();
    let mut out = Vec::new();
    for &(kind, name) in &refs {
        match kind {
            RefKind::Head => {
                out.push(Candidate::whole(LabelKind::Head, vec!["HEAD".into()]));
                if name != "HEAD" {
                    out.push(local(name, divergence));
                }
            }
            RefKind::Local => out.push(local(name, divergence)),
            RefKind::Remote if name.ends_with("/HEAD") => {}
            RefKind::Remote => {
                let branch = name.split_once('/').map_or(name, |(_, b)| b);
                out.push(if locals.contains(&branch) {
                    // Whole or counted: a cut mirror says even less.
                    let mut c = Candidate::whole(LabelKind::Remote, vec![name.to_string()]);
                    c.priority = MIRROR_PRIORITY;
                    c
                } else {
                    Candidate::cuttable(LabelKind::Remote, vec![name.to_string()], name.to_string())
                });
            }
            RefKind::Tag => {
                let full = format!("{TAG_MARK} {name}");
                out.push(Candidate::cuttable(
                    LabelKind::Tag,
                    vec![full.clone(), TAG_MARK.into()],
                    full,
                ));
            }
            RefKind::Other => {}
        }
    }
    let subject = &row.commit.subject;
    let text = if state.selected {
        Some(LabelKind::Selected)
    } else if state.matched {
        Some(LabelKind::Search)
    } else if roles.contains(Roles::MERGE) {
        Some(LabelKind::Merge)
    } else if let Some(near) = state.near {
        Some(LabelKind::Neighbor { near })
    } else if state.detailed {
        Some(LabelKind::Detailed)
    } else {
        None
    };
    if roles.contains(Roles::BRANCH_POINT) {
        let forms = if text.is_some() {
            vec![FORK_MARK.into()]
        } else {
            vec![format!("{FORK_MARK} branch point"), FORK_MARK.into()]
        };
        out.push(Candidate::whole(LabelKind::BranchPoint, forms));
    }
    match text {
        Some(LabelKind::Merge) => {
            let short = short_merge_subject(subject);
            out.push(Candidate::cuttable(
                LabelKind::Merge,
                vec![short.clone()],
                short,
            ));
        }
        Some(kind) if !subject.is_empty() => {
            out.push(Candidate::cuttable(
                kind,
                vec![subject.clone()],
                subject.clone(),
            ));
        }
        _ => {}
    }
    out
}

/// A local branch, with `↑ahead↓behind` only when git reported a distance.
fn local(name: &str, divergence: &HashMap<String, Divergence>) -> Candidate {
    let mut forms = Vec::with_capacity(2);
    if let Some(d) = divergence.get(name) {
        let mut marks = String::new();
        if d.ahead > 0 {
            marks.push_str(&format!("↑{}", d.ahead));
        }
        if d.behind > 0 {
            marks.push_str(&format!("↓{}", d.behind));
        }
        if !marks.is_empty() {
            forms.push(format!("{name} {marks}"));
        }
    }
    forms.push(name.to_string());
    Candidate::cuttable(LabelKind::Local, forms, name.to_string())
}

/// A folded chain's label.
pub fn fold_candidates(hidden: usize) -> Vec<Candidate> {
    vec![Candidate::whole(
        LabelKind::Fold,
        vec![format!("{hidden} commits"), format!("{hidden}")],
    )]
}

/// Reading order: refs (HEAD, branches, tags, remotes), the `+N` count,
/// the fork mark, then the one text label.
fn reading_order(kind: LabelKind) -> u8 {
    match kind {
        LabelKind::Head => 0,
        LabelKind::Local => 1,
        LabelKind::Tag => 2,
        LabelKind::Remote => 3,
        LabelKind::More => 4,
        LabelKind::BranchPoint => 5,
        _ => 6,
    }
}

/// Text labels at least this important keep a minimal slot while refs are
/// placed: the selected subject, a search match, a fold's count.
const RESERVED_PRIORITY: u8 = 85;

/// Fit `candidates` into `room` columns, one space between labels. Refs and
/// marks go first, most important first, each as whole as the room allows
/// (a slot is held back for an important text); then the text gets what is
/// left. Refs that do not fit are counted as `+N`, shortening the least
/// important cut ref to make room for the count. Every text measures in
/// terminal cells, and the total never passes `room`.
pub fn layout(mut candidates: Vec<Candidate>, room: usize) -> Vec<Placed> {
    if room == 0 || candidates.is_empty() {
        return Vec::new();
    }
    // Stable: equal priorities keep reading order (main before feature).
    candidates.sort_by_key(|c| (std::cmp::Reverse(c.priority), reading_order(c.kind)));
    let is_text = |c: &Candidate| reading_order(c.kind) >= 6;
    let used = |kept: &[(usize, String)]| -> usize {
        kept.iter().map(|(_, t)| t.width()).sum::<usize>() + kept.len().saturating_sub(1)
    };
    let gap = |kept: &[(usize, String)]| usize::from(!kept.is_empty());
    let reserve: usize = candidates
        .iter()
        .filter(|c| is_text(c) && c.priority >= RESERVED_PRIORITY)
        .map(|c| c.min_width().min(room) + 1)
        .sum();
    let mut kept: Vec<(usize, String)> = Vec::new();
    let mut dropped_refs = 0;
    for (i, c) in candidates.iter().enumerate() {
        if is_text(c) {
            continue;
        }
        let avail = room.saturating_sub(used(&kept) + gap(&kept) + reserve);
        let text = c.text_for(avail.min(c.full_width()));
        if text.is_empty() {
            if c.kind.is_ref() {
                dropped_refs += 1;
            }
        } else {
            kept.push((i, text));
        }
    }
    // `+N`: shorten the least important cut ref, else give up a ref that
    // shows only partly, else leave the count out.
    let more = |n: usize| format!("+{n}");
    while dropped_refs > 0 {
        let need = used(&kept) + gap(&kept) + more(dropped_refs).width() + reserve;
        if need <= room {
            break;
        }
        let deficit = need - room;
        let shrunk = kept.iter().enumerate().rev().find_map(|(k, (i, t))| {
            let c = &candidates[*i];
            let min = c.cut_min()?;
            if !c.kind.is_ref() || t.width() < min + deficit {
                return None;
            }
            let text = c.text_for(t.width() - deficit);
            (!text.is_empty() && text.width() + deficit <= t.width()).then_some((k, text))
        });
        if let Some((k, text)) = shrunk {
            kept[k].1 = text;
            continue;
        }
        let partial = kept.iter().rposition(|(i, t)| {
            candidates[*i].kind.is_ref() && t.width() < candidates[*i].full_width()
        });
        match partial {
            Some(k) => {
                kept.remove(k);
                dropped_refs += 1;
            }
            None => dropped_refs = 0,
        }
    }
    let marker = (dropped_refs > 0).then(|| more(dropped_refs));
    let marker_width = marker.as_ref().map_or(0, |m| m.width() + 1);
    for (i, c) in candidates.iter().enumerate() {
        if !is_text(c) {
            continue;
        }
        let avail = room.saturating_sub(used(&kept) + gap(&kept) + marker_width);
        let text = c.text_for(avail.min(c.full_width()));
        if !text.is_empty() {
            kept.push((i, text));
        }
    }
    let mut placed: Vec<(u8, usize, Placed)> = kept
        .into_iter()
        .map(|(i, text)| {
            let c = &candidates[i];
            (reading_order(c.kind), i, Placed { kind: c.kind, text })
        })
        .collect();
    if let Some(text) = marker {
        placed.push((
            reading_order(LabelKind::More),
            usize::MAX,
            Placed {
                kind: LabelKind::More,
                text,
            },
        ));
    }
    placed.sort_by_key(|(order, i, _)| (*order, *i));
    placed.into_iter().map(|(_, _, p)| p).collect()
}

/// `s` cut to `max` terminal cells, ending in `…` when cut. Zero-width
/// characters (combining marks) stay with the character before them.
pub fn truncate(s: &str, max: usize) -> String {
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

/// Columns `placed` take, gaps included.
pub fn width_of(placed: &[Placed]) -> usize {
    placed.iter().map(|p| p.text.width()).sum::<usize>() + placed.len().saturating_sub(1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gitgraph::{CommitNode, layout_graph};

    fn row(refs: &[&str], subject: &str, parents: usize) -> GraphRow {
        let commit = CommitNode {
            hash: "a".repeat(40),
            parents: (0..parents).map(|i| format!("p{i}")).collect(),
            refs: refs.iter().map(|s| s.to_string()).collect(),
            subject: subject.into(),
            author: "T".into(),
            timestamp: 0,
        };
        layout_graph(vec![commit]).remove(0)
    }

    fn shown(placed: &[Placed]) -> String {
        placed
            .iter()
            .map(|p| p.text.as_str())
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn none() -> HashMap<String, Divergence> {
        HashMap::new()
    }

    const ALL: &[&str] = &[
        "HEAD -> refs/heads/main",
        "refs/remotes/origin/main",
        "tag: refs/tags/v1.2.0",
        "refs/heads/release",
    ];

    #[test]
    fn refs_read_head_branches_tags_then_remotes() {
        let r = row(ALL, "fix: things", 1);
        let roles = Roles::HEAD | Roles::LOCAL_TIP | Roles::TAG | Roles::REMOTE_TIP;
        let placed = layout(candidates(&r, roles, RowState::default(), &none()), 60);
        assert_eq!(shown(&placed), "HEAD main release ◇ v1.2.0 origin/main");
    }

    #[test]
    fn narrow_rows_keep_the_most_important_and_count_the_rest() {
        let r = row(ALL, "fix: things", 1);
        let roles = Roles::HEAD | Roles::LOCAL_TIP | Roles::TAG | Roles::REMOTE_TIP;
        let c = || candidates(&r, roles, RowState::default(), &none());
        assert_eq!(shown(&layout(c(), 24)), "HEAD main release ◇ +1");
        assert_eq!(shown(&layout(c(), 14)), "HEAD main ◇ +2");
        // `+N` never costs a branch that fits whole.
        assert_eq!(shown(&layout(c(), 9)), "HEAD main");
        assert_eq!(shown(&layout(c(), 7)), "HEAD +4");
        assert_eq!(shown(&layout(c(), 4)), "HEAD");
        assert!(layout(c(), 3).is_empty() || width_of(&layout(c(), 3)) <= 3);
    }

    #[test]
    fn the_selected_subject_outranks_refs_and_is_cut_to_fit() {
        let r = row(
            &["refs/heads/feature/session"],
            "fix: restore connection after reconnect",
            1,
        );
        let state = RowState {
            selected: true,
            ..RowState::default()
        };
        let placed = layout(candidates(&r, Roles::LOCAL_TIP, state, &none()), 30);
        assert_eq!(placed[0].kind, LabelKind::Local);
        assert_eq!(placed.last().unwrap().kind, LabelKind::Selected);
        assert_eq!(
            placed[0].text, "feature/session",
            "the branch is named whole first"
        );
        assert!(width_of(&placed) <= 30, "{placed:?}");
        let tight = layout(candidates(&r, Roles::LOCAL_TIP, state, &none()), 12);
        assert_eq!(tight.last().unwrap().kind, LabelKind::Selected);
    }

    #[test]
    fn neighbors_yield_to_structure_and_plain_rows_say_nothing() {
        let r = row(&["refs/heads/dev"], "chore: deps", 1);
        let near = RowState {
            near: Some(1),
            ..RowState::default()
        };
        let placed = layout(candidates(&r, Roles::LOCAL_TIP, near, &none()), 5);
        assert_eq!(shown(&placed), "dev", "the branch keeps the room");
        let plain = candidates(&r, Roles::default(), RowState::default(), &none());
        let plain_row = row(&[], "chore: deps", 1);
        assert!(candidates(&plain_row, Roles::default(), RowState::default(), &none()).is_empty());
        assert!(!plain.is_empty());
        let detailed = RowState {
            detailed: true,
            ..RowState::default()
        };
        assert_eq!(
            shown(&layout(
                candidates(&plain_row, Roles::default(), detailed, &none()),
                40
            )),
            "chore: deps"
        );
    }

    #[test]
    fn merges_and_forks_are_marked_and_shortened() {
        assert_eq!(
            short_merge_subject("Merge branch 'feature/session' into main"),
            "Merge feature/session"
        );
        assert_eq!(
            short_merge_subject("Merge pull request #12 from org/fix-it"),
            "Merge #12 org/fix-it"
        );
        assert_eq!(short_merge_subject("feat: merge sort"), "feat: merge sort");
        let m = row(&[], "Merge branch 'side'", 2);
        assert_eq!(
            shown(&layout(
                candidates(&m, Roles::MERGE, RowState::default(), &none()),
                30
            )),
            "Merge side"
        );
        let f = row(&[], "base", 1);
        let c = || candidates(&f, Roles::BRANCH_POINT, RowState::default(), &none());
        assert_eq!(shown(&layout(c(), 30)), "⎇ branch point");
        assert_eq!(shown(&layout(c(), 5)), "⎇");
    }

    #[test]
    fn divergence_shows_only_when_git_reported_it() {
        let r = row(&["refs/heads/main"], "x", 1);
        let mut d = HashMap::new();
        d.insert(
            "main".to_string(),
            Divergence {
                ahead: 2,
                behind: 1,
            },
        );
        let placed = layout(
            candidates(&r, Roles::LOCAL_TIP, RowState::default(), &d),
            20,
        );
        assert_eq!(shown(&placed), "main ↑2↓1");
        let placed = layout(candidates(&r, Roles::LOCAL_TIP, RowState::default(), &d), 5);
        assert_eq!(shown(&placed), "main");
        let placed = layout(
            candidates(&r, Roles::LOCAL_TIP, RowState::default(), &none()),
            20,
        );
        assert_eq!(shown(&placed), "main");
    }

    #[test]
    fn every_width_is_measured_in_cells() {
        let r = row(
            &["refs/heads/功能/非常長的分支名稱", "tag: refs/tags/版本🚀"],
            "修正 sidebar 的寬度計算問題 🚀 e\u{301}e\u{301} and more",
            1,
        );
        let state = RowState {
            selected: true,
            ..RowState::default()
        };
        for room in 0..48 {
            let placed = layout(
                candidates(&r, Roles::LOCAL_TIP | Roles::TAG, state, &none()),
                room,
            );
            assert!(width_of(&placed) <= room, "{room}: {placed:?}");
        }
    }

    #[test]
    fn a_cut_ref_still_names_its_branch_or_gives_way() {
        let r = row(
            &[
                "refs/heads/fix/magpie-purple-indicator",
                "refs/remotes/origin/fix/magpie-purple-indicator",
                "refs/heads/feat/sidebar-usage",
            ],
            "x",
            1,
        );
        let c = || {
            candidates(
                &r,
                Roles::LOCAL_TIP | Roles::REMOTE_TIP,
                RowState::default(),
                &none(),
            )
        };
        let placed = layout(c(), 15);
        assert_eq!(shown(&placed), "fix/magpie-… +2");
        assert!(
            placed
                .iter()
                .all(|p| p.kind == LabelKind::More || p.text.width() >= 8)
        );
        let placed = layout(c(), 81);
        assert_eq!(
            shown(&placed),
            "fix/magpie-purple-indicator feat/sidebar-usage origin/fix/magpie-purple-indicator"
        );
        // The mirrored remote goes first, and never squeezes a branch.
        let placed = layout(c(), 60);
        assert_eq!(
            shown(&placed),
            "fix/magpie-purple-indicator feat/sidebar-usage +1"
        );
        let placed = layout(c(), 46);
        assert_eq!(
            shown(&placed),
            "fix/magpie-purple-indicator feat/sidebar-u… +1"
        );
    }

    #[test]
    fn long_tags_are_cut_not_dropped_to_a_bare_mark() {
        let r = row(&["tag: refs/tags/archive/source-control-tab"], "x", 1);
        let c = || candidates(&r, Roles::TAG, RowState::default(), &none());
        assert_eq!(shown(&layout(c(), 14)), "◇ archive/sou…");
        assert_eq!(shown(&layout(c(), 5)), "◇");
    }

    #[test]
    fn folds_say_how_many_commits_they_hide() {
        assert_eq!(shown(&layout(fold_candidates(12), 20)), "12 commits");
        assert_eq!(shown(&layout(fold_candidates(12), 4)), "12");
    }
}

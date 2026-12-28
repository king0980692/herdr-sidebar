//! What each commit in the graph means, decided from git metadata and the
//! DAG alone (never from commit message wording), and the Overview mode's
//! folding of plain linear history.
//!
//! Everything here is computed once per history load ([`Semantics::analyze`])
//! or once per change of search / fold state ([`entries`]); moving the
//! cursor touches none of it.

use std::collections::HashMap;

use crate::gitgraph::{GraphRow, RefKind, classify_ref};

/// A commit's structural roles, as bits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Roles(u16);

impl Roles {
    /// HEAD points here (on a branch, or detached).
    pub const HEAD: Roles = Roles(1);
    pub const LOCAL_TIP: Roles = Roles(1 << 1);
    pub const REMOTE_TIP: Roles = Roles(1 << 2);
    pub const TAG: Roles = Roles(1 << 3);
    /// Two or more parents.
    pub const MERGE: Roles = Roles(1 << 4);
    /// Two or more loaded children: history forks here.
    pub const BRANCH_POINT: Roles = Roles(1 << 5);
    /// The loaded history ends here: a root commit, a parent past the
    /// loaded window, or a commit nothing loaded descends from.
    pub const BOUNDARY: Roles = Roles(1 << 6);
    /// Some other ref (the stash, notes, …).
    pub const OTHER_REF: Roles = Roles(1 << 7);

    pub fn contains(self, other: Roles) -> bool {
        self.0 & other.0 == other.0
    }

    pub fn intersects(self, other: Roles) -> bool {
        self.0 & other.0 != 0
    }

    pub fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// A node worth stopping at with Shift+Up/Down and keeping in Overview.
    pub fn is_structural(self) -> bool {
        self.intersects(
            Roles::HEAD
                | Roles::LOCAL_TIP
                | Roles::REMOTE_TIP
                | Roles::TAG
                | Roles::MERGE
                | Roles::BRANCH_POINT,
        )
    }
}

impl std::ops::BitOr for Roles {
    type Output = Roles;
    fn bitor(self, rhs: Roles) -> Roles {
        Roles(self.0 | rhs.0)
    }
}

impl std::ops::BitOrAssign for Roles {
    fn bitor_assign(&mut self, rhs: Roles) {
        self.0 |= rhs.0;
    }
}

/// The per-load facts about a history: roles, the structural rows, the
/// widest lane count, and the plain linear chains Overview may fold.
#[derive(Debug, Clone, Default)]
pub struct Semantics {
    pub roles: Vec<Roles>,
    /// Rows with a structural role, in display order.
    pub structural: Vec<usize>,
    /// Lanes the widest row of the loaded history needs.
    pub lanes: usize,
    /// For each row, the plain chain it belongs to.
    pub chain_of: Vec<Option<usize>>,
    /// Plain chains: maximal child→parent paths of plain commits, each in
    /// display order (child first). A chain of one commit is still a chain;
    /// [`entries`] only folds runs of two or more.
    pub chains: Vec<Vec<usize>>,
}

impl Semantics {
    pub fn analyze(rows: &[GraphRow]) -> Semantics {
        let index: HashMap<&str, usize> = rows
            .iter()
            .enumerate()
            .map(|(i, r)| (r.commit.hash.as_str(), i))
            .collect();
        let mut children = vec![0u32; rows.len()];
        // The only loaded parent of each row with exactly one.
        let mut sole_parent = vec![None; rows.len()];
        let mut missing_parent = vec![false; rows.len()];
        for (i, row) in rows.iter().enumerate() {
            let loaded: Vec<usize> = row
                .commit
                .parents
                .iter()
                .filter_map(|p| index.get(p.as_str()).copied())
                .collect();
            missing_parent[i] = loaded.len() < row.commit.parents.len();
            for &p in &loaded {
                children[p] += 1;
            }
            if let [p] = loaded[..] {
                sole_parent[i] = Some(p);
            }
        }

        let mut roles = vec![Roles::default(); rows.len()];
        for (i, row) in rows.iter().enumerate() {
            let r = &mut roles[i];
            for raw in &row.commit.refs {
                let (kind, name) = classify_ref(raw);
                *r |= match kind {
                    // `HEAD -> main`: HEAD, and main's tip.
                    RefKind::Head if name != "HEAD" => Roles::HEAD | Roles::LOCAL_TIP,
                    RefKind::Head => Roles::HEAD,
                    RefKind::Local => Roles::LOCAL_TIP,
                    RefKind::Remote => Roles::REMOTE_TIP,
                    RefKind::Tag => Roles::TAG,
                    RefKind::Other => Roles::OTHER_REF,
                };
            }
            if row.commit.parents.len() >= 2 {
                *r |= Roles::MERGE;
            }
            if children[i] >= 2 {
                *r |= Roles::BRANCH_POINT;
            }
            if row.commit.parents.is_empty() || missing_parent[i] || children[i] == 0 {
                *r |= Roles::BOUNDARY;
            }
        }

        // Plain: no role at all, one loaded parent, one loaded child. Such
        // a commit's row holds only its node and lanes passing straight by
        // (every join is drawn on the merge or fork commit's own row), so
        // hiding it cannot bend or break an edge.
        let plain: Vec<bool> = (0..rows.len())
            .map(|i| roles[i].is_empty() && sole_parent[i].is_some() && children[i] == 1)
            .collect();
        let mut chain_of = vec![None; rows.len()];
        let mut chains = Vec::new();
        // The plain child of each plain commit, to find where chains start.
        let mut has_plain_child = vec![false; rows.len()];
        for i in 0..rows.len() {
            if plain[i]
                && let Some(p) = sole_parent[i]
                && plain[p]
            {
                has_plain_child[p] = true;
            }
        }
        for start in 0..rows.len() {
            if !plain[start] || has_plain_child[start] {
                continue;
            }
            let id = chains.len();
            let mut chain = vec![start];
            chain_of[start] = Some(id);
            let mut at = start;
            while let Some(p) = sole_parent[at]
                && plain[p]
                && chain_of[p].is_none()
            {
                chain.push(p);
                chain_of[p] = Some(id);
                at = p;
            }
            chains.push(chain);
        }

        Semantics {
            structural: (0..rows.len())
                .filter(|&i| roles[i].is_structural())
                .collect(),
            lanes: rows
                .iter()
                .map(|r| r.cells.len().max(r.below.len()))
                .max()
                .unwrap_or(1)
                .max(1),
            roles,
            chain_of,
            chains,
        }
    }

    pub fn role(&self, row: usize) -> Roles {
        self.roles.get(row).copied().unwrap_or_default()
    }

    /// The first commit of `chain`, which names it across reloads.
    pub fn chain_start(&self, chain: usize) -> Option<usize> {
        self.chains.get(chain).and_then(|c| c.first().copied())
    }
}

/// One line of the displayed graph.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Entry {
    Commit(usize),
    /// Two or more plain commits of one chain, hidden. `rows` are their
    /// display rows, child first; the fold is drawn at the first one, in its
    /// lane, and the rest of the rows are left out.
    Fold {
        chain: usize,
        rows: Vec<usize>,
    },
}

impl Entry {
    /// The row the entry is drawn from.
    pub fn row(&self) -> usize {
        match self {
            Entry::Commit(row) => *row,
            Entry::Fold { rows, .. } => rows[0],
        }
    }
}

/// The graph's lines. Without `fold`, every commit. With it (Overview),
/// each plain chain not `expanded` is cut at the rows `keep` must show
/// (the selection, search matches, …) and every remaining run of two or
/// more commits becomes one [`Entry::Fold`].
pub fn entries(
    rows: usize,
    semantics: &Semantics,
    fold: bool,
    keep: impl Fn(usize) -> bool,
    expanded: impl Fn(usize) -> bool,
) -> Vec<Entry> {
    if !fold {
        return (0..rows).map(Entry::Commit).collect();
    }
    // Where each folded run starts, and the rows it hides.
    let mut fold_at: HashMap<usize, (usize, Vec<usize>)> = HashMap::new();
    let mut hidden = vec![false; rows];
    for (id, chain) in semantics.chains.iter().enumerate() {
        if expanded(id) {
            continue;
        }
        for run in chain.split(|&row| keep(row)) {
            if run.len() < 2 {
                continue;
            }
            let mut run = run.to_vec();
            run.sort_unstable();
            for &row in &run[1..] {
                hidden[row] = true;
            }
            hidden[run[0]] = true;
            fold_at.insert(run[0], (id, run));
        }
    }
    let mut out = Vec::with_capacity(rows);
    for (row, &is_hidden) in hidden.iter().enumerate() {
        if let Some((chain, run)) = fold_at.remove(&row) {
            out.push(Entry::Fold { chain, rows: run });
        } else if !is_hidden {
            out.push(Entry::Commit(row));
        }
    }
    out
}

/// For each row, the entry showing it (its fold, when hidden).
pub fn entry_of_row(rows: usize, entries: &[Entry]) -> Vec<usize> {
    let mut map = vec![0; rows];
    for (e, entry) in entries.iter().enumerate() {
        match entry {
            Entry::Commit(row) => {
                if let Some(slot) = map.get_mut(*row) {
                    *slot = e;
                }
            }
            Entry::Fold { rows: hidden, .. } => {
                for &row in hidden {
                    if let Some(slot) = map.get_mut(row) {
                        *slot = e;
                    }
                }
            }
        }
    }
    map
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gitgraph::{CommitNode, layout_graph};

    fn node(hash: &str, parents: &[&str], refs: &[&str]) -> CommitNode {
        CommitNode {
            hash: hash.into(),
            parents: parents.iter().map(|s| s.to_string()).collect(),
            refs: refs.iter().map(|s| s.to_string()).collect(),
            subject: hash.into(),
            author: "T".into(),
            timestamp: 0,
        }
    }

    /// `main` (HEAD) merges `side`; a tag sits below the fork.
    ///
    /// ```text
    /// h  HEAD main     (merge of m3 and s3)
    /// s3 side
    /// s2
    /// s1
    /// m3
    /// m2
    /// m1
    /// f  fork          (branch point)
    /// t2
    /// t1  tag v1
    /// x1
    /// x0  root
    /// ```
    fn history() -> Vec<GraphRow> {
        layout_graph(vec![
            node("h", &["m3", "s3"], &["HEAD -> refs/heads/main"]),
            node("s3", &["s2"], &["refs/heads/side"]),
            node("s2", &["s1"], &[]),
            node("s1", &["f"], &[]),
            node("m3", &["m2"], &[]),
            node("m2", &["m1"], &[]),
            node("m1", &["f"], &[]),
            node("f", &["t2"], &[]),
            node("t2", &["t1"], &[]),
            node("t1", &["x1"], &["tag: refs/tags/v1"]),
            node("x1", &["x0"], &[]),
            node("x0", &[], &[]),
        ])
    }

    fn hashes(rows: &[GraphRow], entries: &[Entry]) -> Vec<String> {
        entries
            .iter()
            .map(|e| match e {
                Entry::Commit(r) => rows[*r].commit.hash.clone(),
                Entry::Fold { rows: hidden, .. } => format!("⋮{}", hidden.len()),
            })
            .collect()
    }

    #[test]
    fn roles_come_from_refs_and_topology() {
        let rows = history();
        let s = Semantics::analyze(&rows);
        let role = |h: &str| s.roles[rows.iter().position(|r| r.commit.hash == h).unwrap()];
        assert!(role("h").contains(Roles::HEAD | Roles::LOCAL_TIP));
        assert!(role("h").contains(Roles::MERGE));
        assert!(role("s3").contains(Roles::LOCAL_TIP));
        assert!(role("f").contains(Roles::BRANCH_POINT));
        assert!(role("t1").contains(Roles::TAG));
        assert!(role("x0").contains(Roles::BOUNDARY));
        assert!(role("m2").is_empty());
        // A feat:/fix: subject means nothing: only refs and edges count.
        assert_eq!(s.structural.len(), 4, "{:?}", s.structural);
    }

    #[test]
    fn chains_follow_parent_links_not_screen_order() {
        let rows = history();
        let s = Semantics::analyze(&rows);
        let names: Vec<Vec<&str>> = s
            .chains
            .iter()
            .map(|c| c.iter().map(|&r| rows[r].commit.hash.as_str()).collect())
            .collect();
        assert!(names.contains(&vec!["s2", "s1"]), "{names:?}");
        assert!(names.contains(&vec!["m3", "m2", "m1"]), "{names:?}");
        assert!(names.contains(&vec!["t2"]), "{names:?}");
        // x1 has one child and one parent, but its parent is the root: x1
        // is plain, x0 (boundary) is not.
        assert!(names.contains(&vec!["x1"]), "{names:?}");
    }

    #[test]
    fn overview_folds_plain_runs_and_unfolding_restores_every_row() {
        let rows = history();
        let s = Semantics::analyze(&rows);
        let folded = entries(rows.len(), &s, true, |_| false, |_| false);
        assert_eq!(
            hashes(&rows, &folded),
            vec!["h", "s3", "⋮2", "⋮3", "f", "t2", "t1", "x1", "x0"]
        );
        // Every hidden SHA is kept, and the fold counts them.
        let Entry::Fold { rows: hidden, .. } = &folded[3] else {
            panic!("fold")
        };
        let hidden: Vec<&str> = hidden
            .iter()
            .map(|&r| rows[r].commit.hash.as_str())
            .collect();
        assert_eq!(hidden, vec!["m3", "m2", "m1"]);
        let open = entries(rows.len(), &s, true, |_| false, |_| true);
        assert_eq!(open, entries(rows.len(), &s, false, |_| false, |_| false));
        assert_eq!(open.len(), rows.len());
    }

    #[test]
    fn a_kept_row_splits_a_fold_and_stays_visible() {
        let rows = history();
        let s = Semantics::analyze(&rows);
        let m2 = rows.iter().position(|r| r.commit.hash == "m2").unwrap();
        let split = entries(rows.len(), &s, true, |r| r == m2, |_| false);
        // m3 and m1 are single commits on either side: not worth a fold.
        assert_eq!(
            hashes(&rows, &split),
            vec![
                "h", "s3", "⋮2", "m3", "m2", "m1", "f", "t2", "t1", "x1", "x0"
            ]
        );
    }

    #[test]
    fn an_octopus_merge_and_its_parents_are_never_folded_into_each_other() {
        let rows = layout_graph(vec![
            node("o", &["a2", "b2", "c2"], &["refs/heads/main"]),
            node("c2", &["c1"], &[]),
            node("c1", &["r"], &[]),
            node("b2", &["b1"], &[]),
            node("b1", &["r"], &[]),
            node("a2", &["a1"], &[]),
            node("a1", &["r"], &[]),
            node("r", &[], &[]),
        ]);
        let s = Semantics::analyze(&rows);
        let folded = entries(rows.len(), &s, true, |_| false, |_| false);
        assert_eq!(
            hashes(&rows, &folded),
            vec!["o", "⋮2", "⋮2", "⋮2", "r"],
            "each parent lane folds on its own"
        );
        let r = rows.len() - 1;
        assert!(s.roles[r].contains(Roles::BRANCH_POINT | Roles::BOUNDARY));
        let map = entry_of_row(rows.len(), &folded);
        assert_eq!(map[2], 1, "c1 lives in c2's fold");
    }

    #[test]
    fn interleaved_lanes_fold_by_ancestry() {
        // Date order interleaves two branches: a2 b2 a1 b1. Each branch's
        // plain pair still folds as one, drawn at its first row.
        let rows = layout_graph(vec![
            node("ta", &["a2"], &["refs/heads/a"]),
            node("tb", &["b2"], &["refs/heads/b"]),
            node("a2", &["a1"], &[]),
            node("b2", &["b1"], &[]),
            node("a1", &["r"], &[]),
            node("b1", &["r"], &[]),
            node("r", &[], &[]),
        ]);
        let s = Semantics::analyze(&rows);
        let folded = entries(rows.len(), &s, true, |_| false, |_| false);
        assert_eq!(hashes(&rows, &folded), vec!["ta", "tb", "⋮2", "⋮2", "r"]);
        let Entry::Fold { rows: a, .. } = &folded[2] else {
            panic!()
        };
        assert_eq!(a, &vec![2, 4]);
    }

    #[test]
    fn a_detached_head_and_an_empty_history_are_handled() {
        let rows = layout_graph(vec![node("d", &["p"], &["HEAD"]), node("p", &[], &[])]);
        let s = Semantics::analyze(&rows);
        assert!(s.roles[0].contains(Roles::HEAD));
        let none = Semantics::analyze(&[]);
        assert!(entries(0, &none, true, |_| false, |_| false).is_empty());
        assert_eq!(none.lanes, 1);
    }
}

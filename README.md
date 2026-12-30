<div align="center">

# Herdr Sidebar

### The sidebar your terminal was missing — inspired by VS Code.

A file explorer and a full source-control panel in one dockable
[herdr](https://github.com/ogulcancelik/herdr) pane — activity-bar switching,
mouse-driven controls, AI-drafted commit messages, and file previews that open as editor
tabs — ephemeral until you double-click to pin one.

<img alt="Rust" src="https://img.shields.io/badge/Rust-self--contained_crate-orange?logo=rust&logoColor=white">
<img alt="herdr" src="https://img.shields.io/badge/herdr-%E2%89%A5%200.8-5865a3">
<img alt="Platforms" src="https://img.shields.io/badge/Windows%20%C2%B7%20macOS%20%C2%B7%20Linux-supported-2ea44f">
<img alt="CI" src="https://github.com/alexarthurs/herdr-sidebar/actions/workflows/ci.yml/badge.svg">
<img alt="License" src="https://img.shields.io/badge/license-MIT-blue">

<br><br>

<img src="plugins/herdr-sidebar/docs/media/hero.png" alt="The sidebar docked beside a 2x2 fleet of Claude Code and Codex agents" width="920">

</div>

If you've ever alt-tabbed out of your terminal just to *look* at the tree, the diff, or
what's staged, this closes that loop.

```sh
herdr plugin install alexarthurs/herdr-sidebar/plugins/herdr-sidebar
```

Tagged releases use SHA-256-verified binaries on supported platforms and fall back to a
source build when needed.

## Three Views

The activity bar switches Usage, Explorer, Source Control, and Search instantly in one process.
Use the mouse or press `1`, `2`, `3`, and `4`, respectively.

Usage keeps agent subscription cards in an independently scrollable upper area.
A fixed SYSTEM section below shows this machine's CPU usage, physical RAM
used/total, and `/` filesystem usage (Linux/macOS). It samples in the background
every 10 seconds only while Usage is open; CPU is unknown until the second
sample. Disk usage is total minus space available to unprivileged users (so
reserved blocks count as used). This is the machine running the sidebar, not
the local laptop when using SSH. Missing metrics show `—`. Percentages align
on the right, with RAM and disk capacities on separate indented rows. Short
panes omit headings and then capacity rows before dropping metrics. Each metric
includes a same-row 0–100% progress bar showing current utilization where
space permits; no historical samples are retained. Usage below 70% uses the
theme accent, 70–89% uses warning, and 90%+ uses alert colors. Unknown values
use dotted bars rather than appearing as zero usage.

### Same mise release on Mac and Linux

With mise already installed, from this checkout run:

```sh
sh plugins/herdr-sidebar/scripts/install-mise.sh 0.16.5
```

The installer pins only `github:king0980692/herdr-sidebar` globally and selects
the matching release archive for Apple Silicon/Intel Mac or ARM64/x86_64 Linux.
It does not install unrelated tools, enable project trust/hooks, change login
accounts, or restart panes. `--dry-run` previews the mise operation. The matching
release must be published first; this installer deliberately allows the requested
new release without a minimum-age delay. Existing pinned versions remain installed
for rollback. Configure existing plugin `run.sh` launchers to resolve this tool
with `mise where`, not to install tools during every focus event.

Mise installs the **program**, not account credentials or live quota connectivity.
For a shared Mac Magpie, an independently authorized quota-only loopback relay
and SSH channel can provide `GET /v1/magpie/quotas` on remote loopback port 3426;
set remote `magpie_url` to `http://127.0.0.1:3426`. Never expose the entire model
API merely to draw a quota card. The sidebar itself creates no tunnel.

### Magpie account quotas

Usage now reads the **already running Magpie gateway**, not Claude/Codex login files.
Configure the portable sidebar preferences at
`~/.config/herdr-sidebar/settings.json` (`$XDG_CONFIG_HOME` is respected):

```json
{
  "usage_source": "magpie",
  "magpie_url": "http://127.0.0.1:3425"
}
```

Merge these keys into your existing settings; do not replace your other preferences.
Magpie is the default source. `magpie_url` must be an HTTP loopback address; this
integration does not enable LAN sharing or store a gateway key. If Magpie uses a
custom port, set that port here. On a remote machine, loopback means **that remote
machine**: it needs its own running Magpie gateway or a separately arranged local
forward. The sidebar does not start Magpie, create a daemon, or open a tunnel.

Each account remains a separate section, including same-email Personal/Team
workspaces. The compact view shows its short alias, plan badge, and two-line
quota windows (usage + reset countdown, then a thin bar). Service headers show
account counts, not a misleading single worst-account percentage. Repeated email
addresses and long ISO timestamps are kept out of the TUI; `--usage` retains the
full identity and source timestamp for diagnostics. Freshness is shown as
`Magpie · updated HH:MM`, with explicit stale/error warnings. Unknown image quotas
are omitted when numeric subscription windows are available; an entirely unknown
account remains explicitly unknown, never a fake 0%-used gauge. Percentages are
**used**, not remaining.

Multiple panes share a private per-user snapshot and crash-released refresh lock;
requests have bounded time/size and a cache interval. This is a shared data fetch,
not a replacement for Herdr's pane lifecycle or a new always-on sidebar service.
Only `GET /v1/magpie/quotas` is requested: no model calls, account switching, token
refresh command, reset spending, paid-credit policy change or credential export.
The gateway itself owns its normal account/quota refresh behavior.

If Magpie is unavailable, Usage reports that; it does **not** silently fall back
to reading other tools' credentials. For the previous direct-provider behavior,
explicitly set `"usage_source": "native"`. Native mode reads existing Claude,
Codex/pi/PiG and OpenCode login sources as before. File-only backend settings
survive settings changes made in the new sidebar UI.

For build-only verification without overwriting an installed binary:

```sh
cd plugins/herdr-sidebar
cargo test --locked --target-dir target/magpie-review
cargo clippy --locked --target-dir target/magpie-review --all-targets -- -D warnings
cargo build --release --locked --target-dir target/magpie-review
# Fake local gateway: HTTP contract, cross-process cache, error/redirect behavior.
python3 scripts/test-magpie-gateway.py target/magpie-review/release/herdr-sidebar
# Read-only live gateway smoke test (not an offline test):
./target/magpie-review/release/herdr-sidebar --usage
```

Building this checkout does not update a mise-installed release or the launchers
under `~/.config/herdr/plugins/` / `~/.config/herdr-native/plugins/`. Deployment
must explicitly point those launchers at the new build or install a release
containing it. Do not overwrite a mise-managed `0.16.2` binary in place, and do not
restart live panes just to compile. Old running panes keep their old code.

### Explorer & Preview

<div align="center">
<img src="plugins/herdr-sidebar/docs/media/preview.png" alt="Explorer and file preview" width="920">
</div>

- Navigate a real expandable tree with file icons, hover actions, Git decorations, and
  `m` / Ctrl+right-click context menus.
- Click a file to reuse an ephemeral preview tab; double-click to pin it. Preview in the
  same tab with **Preview opens in: pane**, or opt into experimental `replace` mode:
  working panes move to a temporary tab while you preview; Esc / `q` brings them back.
- Preview text, Markdown, HTML (laid out as text; scripts never run), images, and—when
  `ffmpeg` is available—video poster frames.
  Read-only previews support mouse selection and clipboard copy, including OSC 52 over SSH,
  and reload on their own when the file changes on disk — immediately when you return to
  them, or on demand with `r`.
- Find files with `Ctrl+P`; search project contents with `Ctrl+F` or `Ctrl+Shift+F`.
  Search supports case, whole-word, regex, and include/exclude filters.
- Stage files or folders from the tree without crossing nested-repository boundaries.
- Opt into a terminal editor for mouse clicks, while Enter keeps the built-in preview.
- Press `e` in a text preview for the experimental editor with selection, find,
  clipboard actions, explicit save, and external-change protection.

**Takeover caveat:** after a herdr restart or an incomplete restore, move any remaining
working panes back manually. Third-party TUIs are not yet verified with takeover;
`tab` remains the default.

### Source Control: Git Graph

A read-only commit graph, laid out for a narrow sidebar (it also fills the files dock).
The colored lanes sit at the left edge and the nodes that matter are labelled beside
them: HEAD, branches (with `↑ahead↓behind` when git reports them) and tags always;
remotes, merges and forks (`⎇`) when they fit. Plain commits stay quiet: the selected
commit shows its subject on a lit row, the commits next to it show theirs, fainter.
Which commit is what comes from refs and the history itself, never commit wording.

- `v` cycles **semantic** (the default), **detailed** (every subject) and **overview**,
  which folds plain linear stretches into `⋮ N commits`; `z` or Enter opens one again.
- `Shift+↑↓` (or `{` `}`) jumps between labelled nodes; `H` jumps to HEAD.
- The panel below the graph keeps one height: refs, subject, hash · author · age, and
  the commit's size once the cursor rests on it.

- Click a commit (or `Enter`) to float its details over the graph: refs, author, date,
  the full message, and the changed files. Click it again or press Esc to close.
- `d` (or right-click) opens the commit's patch in the preview pane; `y` copies its hash.
- Click the `⎇` label (or `b`) to show all branches, local branches, or one branch.
- `/` searches subjects, authors, hashes, and ref names.
- In the preview pane, `v` shows a diff unified or side by side (old left, new right);
  the choice sticks for later diffs.
- The graph follows the sidebar's folder and reloads on its own when HEAD or a ref moves.

The previous staging/commit panel is retired; tag `archive/source-control-tab`
holds its last version. Branch switching and sync stay in the Git footer.

### Tools: mise across machines

`5` (or the wrench in the activity bar) lists the shared mise tool list against every
machine: `✓` installed, `✗` missing, `–` skipped on that machine, `·` not for that
system, `…` waiting for the machine's next sync, `?` no report yet.

- `↑↓` / `jk` pick a tool, `←→` / `hl` pick a machine; the panel below shows the
  version and how old that machine's report is.
- `Space`, `Enter` or a click on a cell toggles whether that machine skips the tool.
  The choice is written to `~/.config/mise/machines.toml` and shared at once; each
  machine applies its own entry on its next scheduled sync.
- `a` applies this machine's column now. `r` reads the files again.

The view only reads and writes files in `~/.config/mise/`: the shared `config.toml`,
`machines.toml`, and one `status/<machine>.json` report per machine. Carrying them
between machines, installing, and reporting are done by `herdr-config-sync` and
`herdr-stack-sync`; without those the view still shows this machine's files.

## Settings

<div align="center">
<img src="plugins/herdr-sidebar/docs/media/settings.png" alt="Sidebar settings" width="920">
</div>

The current version appears at the top. Official GitHub installations offer **Update & refresh**
when a newer stable release is available; linked development checkouts stay untouched.

Settings persist across tabs and restarts. Configure:

- Unified or separate Explorer and Source Control (graph) panes
- Left/right docking and preferred width
- Auto-hide in narrow tabs (off by default; see below)
- Material/emoji icons and VS Code/light/terminal colors
- Preview syntax theme from syntect's bundled set, kept separately for dark and light
  color themes (dark: ocean, eighties, mocha, solarized; light: github, ocean, solarized)
- Tab (default), split-pane, or temporary takeover previews and optional custom editor
- Hidden files, Git decorations, Git footer, and footer hotkeys
- Letter shortcuts (on by default)
- Auto-open, strict open/close toggle, focus-on-open, and live folder following
- Confirm risky Git ops (off by default; see below)
- Close emptied tabs (on by default; see below)

Turn **Letter shortcuts** off to ignore unmodified or Shift-modified letters, numbers, and punctuation
in the Explorer tree, Search results, and Source Control list. Text fields and open menus and
prompts still accept typing. Navigation keys and existing modifier shortcuts still work.
Press `F8` or click the gear in any sidebar view to open Settings and turn the shortcuts back on.

**Confirm risky Git ops** asks y/N before Git actions that rewrite history or touch the
remote: Sync (from `S`, the sync buttons, a repository row, the Git footer in any view, or
the commit button when it reads Sync), and the history menus' Checkout, Merge, Cherry-Pick,
Revert, and Pop Stash. Fetch, Apply Stash, Stash, and the branch picker never ask. Discard,
reset, and deleting a branch, tag, stash, or worktree always ask, whatever the setting.

**Close emptied tabs** closes a tab once only the sidebar is left in it: exit the last shell
with `Ctrl+D`, or close the last other pane, and the tab goes away as it would without the
plugin. The sidebar saves any unfinished commit message first; if it cannot, it stays open
and shows why. Tabs that still hold a preview or editor are kept. Turn it off to keep a
sidebar-only tab.

**Auto-hide below** hides the sidebar while the tab is at most that many columns wide
(64–200, or off), like herdr's own `ui.mobile_width_threshold`. The width is the tab area,
which excludes herdr's own sidebar. Once the tab is wider than the setting again, the
sidebar comes back at the next pane, tab or workspace focus. A sidebar you hid with `b`
stays hidden, and one you open yourself in a narrow tab stays open until the tab has been
wide again. With separate panes, only Explorer auto-hides.

When multiple Herdr clients display different tabs, sidebar folder following and
automatic refresh use the session's focused tab. A second client's tab catches
up on its next focus event.

The sidebar follows a neighbouring pane's working directory by default. A manually chosen
folder stays put until that pane changes directory again.

## Keys

| Explorer / Search | Action | Git Graph | Action |
|---|---|---|---|
| `↑↓` / `jk` | move | `↑↓` / `jk`, PgUp/PgDn | move |
| | | `Shift+↑↓` / `{` `}` | labelled node |
| | | `H` | HEAD |
| | | `v` | semantic / detailed / overview |
| | | `z` | open / close a fold |
| `←→` / `hl` | fold / unfold | `Enter` / click | commit details |
| `Enter` | toggle / preview | `d` / right-click | patch in preview |
| `Ctrl+P` | quick open | `y` | copy hash |
| `Ctrl+F` | content search | `b` | branch filter |
| `.` | hidden files | `/` | search commits |
| `r` | refresh | `r` | reload |
| `m` | context menu | Esc | close details / back |
| `t` | open folder in new tab | | |
| `F8` / `s` | settings | `J`/`K`, `Ctrl+D`/`Ctrl+U` | scroll details |
| `b` | hide | | |
| `1` / `2` / `3` / `4` / `5` | Usage / Explorer / Git / Search / Tools | `1` … `5` | change view |

Preview: drag to select (releasing copies, following herdr's `copy_on_select`),
`Ctrl/Cmd+C` to copy, arrows/PageUp/PageDown or
Space/`b` to scroll, `w` to toggle wrapping, `r` to reload, `v` to switch a diff
between unified and side-by-side, and `q` or Esc to close. Releasing a drag in edit
mode (`e`) copies the same way.

Host keybindings can invoke the direct `show-explorer`, `show-search`, `show-git`, and
`quick-open` actions. For example, bind `cmd+p` to:

```toml
[[keys.command]]
key = "cmd+p"
type = "shell"
command = "herdr plugin action invoke quick-open --plugin herdr-sidebar"
```

## Fork releases and CI

This fork's active branch is `leon`. CI runs on pushes to `leon` and `main`,
PRs, and manual runs. It builds, tests, formats and lints on Linux x64/ARM64,
macOS Intel/Apple Silicon, and Windows x64. Fork Actions must be enabled.

Version tags (`v*`) run the same CI before building release assets. Each asset
is `herdr-sidebar-<Rust target triple>.tar.gz`, containing `bin/herdr-sidebar`
and `bin/herdr-sidebar-ensure` (with `.exe` on Windows), plus the license.
`SHA256SUMS` covers every archive. Release publishing waits for every platform.

For the dotfiles-managed setup, use the pinned `github:king0980692/herdr-sidebar`
entry in mise and the local registration manifest from the dotfiles repository.
This downloads prebuilt archives without Cargo. It does not install or update
through Herdr's upstream plugin installer. To release a new version, update
Cargo.toml, Cargo.lock and herdr-plugin.toml consistently, pass CI, then push
the matching version tag. Only update the dotfiles version after assets publish.

## Install & Develop

**Requirements:** herdr 0.8+. Source builds require Rust 1.89+.
A Nerd Font is recommended for material icons; the emoji theme works everywhere.

```sh
herdr plugin install alexarthurs/herdr-sidebar/plugins/herdr-sidebar
```

Local checkout:

```sh
cd plugins/herdr-sidebar
cargo build --release
herdr plugin link .
```

Open or toggle it:

```sh
herdr plugin action invoke herdr-sidebar.open-sidebar-windows   # Windows
herdr plugin action invoke herdr-sidebar.open-sidebar           # Linux / macOS
```

Useful development actions:

| Action | Purpose |
|---|---|
| `open-sidebar` / `open-sidebar-windows` | open, focus, or hide the sidebar |
| `open-git` / `open-git-windows` | toggle separate Source Control |
| `show-explorer`, `show-search`, `show-git` | open/focus one activity without toggling |
| `quick-open` | open/focus the sidebar and show the file picker |
| `redeploy` / `redeploy-windows` | refresh running sidebars after a rebuild |

Use the `-windows` suffix for each direct action on Windows.

All docking, metadata, pane creation, and preview control use herdr's socket API directly.
The plugin is one Rust crate; optional external tools only enhance Markdown (`glow`), video
posters (`ffmpeg`), and AI commit drafts (`claude`).

<div align="center">
<sub>Screenshots: herdr on Windows Terminal with a Nerd Font.</sub>
</div>

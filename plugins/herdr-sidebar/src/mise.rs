//! The Tools view's data: the shared mise tool list, which machines skip
//! which tools, and what each machine last reported about its installs.
//!
//! Everything lives in the mise config directory, which the shared-config
//! sync carries between machines:
//! - `config.toml`: the shared tool list (never written here).
//! - `machines.toml`: per machine, the tools it skips. The Tools view edits it.
//! - `status/<machine>.json`: written only by that machine's stack sync.
//!
//! Functions take the directory as an argument so tests never touch the
//! user's real configuration.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::Deserialize;

const MACHINES_FILE: &str = "machines.toml";
const MACHINES_HEADER: &str = "# Which shared mise tools each machine skips.\n\
# Edited by the sidebar's Tools view; each machine applies its own entry.\n";

/// `$XDG_CONFIG_HOME/mise`, else `~/.config/mise`.
pub fn config_dir() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))?;
    Some(base.join("mise"))
}

/// Where the shared-config sync records each file's last outcome.
pub fn sync_status_path() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_STATE_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/state"))
        })?;
    Some(base.join("herdr-config-sync").join("status.json"))
}

/// A machine's id from its hostname: the part before the first dot,
/// lowercased, with anything outside `[a-z0-9]` folded to `-`. The stack
/// sync derives the same id, so both name the same status file.
pub fn machine_id(hostname: &str) -> String {
    let short = hostname.split('.').next().unwrap_or_default();
    let mut id = String::new();
    for c in short.chars() {
        if c.is_ascii_alphanumeric() {
            id.push(c.to_ascii_lowercase());
        } else if !id.ends_with('-') {
            id.push('-');
        }
    }
    id.trim_matches('-').to_owned()
}

/// This machine's id, or "" when the hostname is unknown.
pub fn this_machine() -> String {
    sysinfo::System::host_name()
        .map(|name| machine_id(&name))
        .unwrap_or_default()
}

fn is_machine_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// A tool's short name for a narrow column: `github:owner/repo` → `repo`,
/// `npm:pyright` → `pyright`.
pub fn short_name(tool: &str) -> &str {
    let name = tool.rsplit(':').next().unwrap_or(tool);
    name.rsplit('/').next().unwrap_or(name)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Machine {
    pub id: String,
    /// A short column heading; the first two characters are shown.
    pub label: String,
    /// Tools from the shared list this machine skips.
    pub disabled: BTreeSet<String>,
}

impl Machine {
    fn new(id: &str) -> Self {
        Self {
            id: id.to_owned(),
            label: id.chars().take(2).collect(),
            disabled: BTreeSet::new(),
        }
    }
}

#[derive(Deserialize, Default)]
struct MachinesFile {
    #[serde(default)]
    machines: BTreeMap<String, MachineEntry>,
}

#[derive(Deserialize, Default)]
struct MachineEntry {
    label: Option<String>,
    #[serde(default)]
    disable: Vec<String>,
}

/// The machines in `machines.toml`, by id. An unreadable file is no machines.
pub fn parse_machines(text: &str) -> Vec<Machine> {
    let file: MachinesFile = toml::from_str(text).unwrap_or_default();
    file.machines
        .into_iter()
        .filter(|(id, _)| is_machine_id(id))
        .map(|(id, entry)| Machine {
            label: entry
                .label
                .filter(|label| !label.trim().is_empty())
                .unwrap_or_else(|| id.chars().take(2).collect()),
            disabled: entry.disable.into_iter().collect(),
            id,
        })
        .collect()
}

fn toml_string(value: &str) -> String {
    let mut out = String::from("\"");
    for c in value.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if c.is_control() => out.push_str(&format!("\\u{:04X}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// `machines.toml` for `machines`. Ids are bare-key safe (see
/// [`parse_machines`]); everything else is quoted.
pub fn render_machines(machines: &[Machine]) -> String {
    let mut out = String::from(MACHINES_HEADER);
    for machine in machines.iter().filter(|m| is_machine_id(&m.id)) {
        let disabled: Vec<String> = machine.disabled.iter().map(|t| toml_string(t)).collect();
        out.push_str(&format!(
            "\n[machines.{}]\nlabel = {}\ndisable = [{}]\n",
            machine.id,
            toml_string(&machine.label),
            disabled.join(", ")
        ));
    }
    out
}

/// What one tool looked like on a machine at its last report.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct ReportedTool {
    #[serde(default)]
    pub requested: Option<String>,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub installed: bool,
}

/// A machine's own account of its installs (`status/<machine>.json`).
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
pub struct Report {
    /// Seconds since the epoch.
    #[serde(default)]
    pub reported_at: i64,
    /// Every tool the shared list named when the machine reported: a tool
    /// missing from here is one the machine has not seen yet.
    #[serde(default)]
    pub known: BTreeSet<String>,
    #[serde(default)]
    pub disabled: BTreeSet<String>,
    #[serde(default)]
    pub tools: BTreeMap<String, ReportedTool>,
}

/// One tool on one machine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cell {
    Installed,
    /// Wanted, and the machine reports it is not installed.
    Missing,
    /// Skipped on this machine, and the machine has applied that.
    Disabled,
    /// The shared list names it, but mise has nothing for it on this machine
    /// (a tool limited to another operating system).
    NotApplicable,
    /// What is wanted and what the machine reported differ; its next sync
    /// settles it.
    Pending,
    /// The machine has never reported.
    Unknown,
}

#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    /// The shared list's tools, sorted by short name.
    pub tools: Vec<String>,
    /// This machine first, then the others by id.
    pub machines: Vec<Machine>,
    pub reports: BTreeMap<String, Report>,
    pub this: String,
    /// The shared-config sync's last outcome for `machines.toml`, when it
    /// is anything but fine (a conflict, say).
    pub sync_problem: Option<String>,
}

impl Snapshot {
    pub fn cell(&self, tool: &str, machine: usize) -> Cell {
        let Some(machine) = self.machines.get(machine) else {
            return Cell::Unknown;
        };
        let skip = machine.disabled.contains(tool);
        let Some(report) = self.reports.get(&machine.id) else {
            return if skip { Cell::Pending } else { Cell::Unknown };
        };
        let applied = report.disabled.contains(tool);
        match (skip, applied) {
            (true, true) => Cell::Disabled,
            (true, false) | (false, true) => Cell::Pending,
            (false, false) => match report.tools.get(tool) {
                Some(tool) if tool.installed => Cell::Installed,
                Some(_) => Cell::Missing,
                None if report.known.contains(tool) => Cell::NotApplicable,
                None => Cell::Pending,
            },
        }
    }
}

fn shared_tools(config: &str) -> Vec<String> {
    let mut tools: Vec<String> = toml::from_str::<toml::Table>(config)
        .ok()
        .and_then(|table| table.get("tools").and_then(|t| t.as_table()).cloned())
        .map(|tools| tools.keys().cloned().collect())
        .unwrap_or_default();
    tools.sort_by(|a, b| short_name(a).cmp(short_name(b)).then_with(|| a.cmp(b)));
    tools
}

fn read_capped(path: &Path) -> Option<String> {
    // These are small hand- or script-written files; anything larger is not
    // one of ours.
    const MAX: u64 = 1024 * 1024;
    let meta = std::fs::metadata(path).ok()?;
    (meta.is_file() && meta.len() <= MAX)
        .then(|| std::fs::read_to_string(path).ok())
        .flatten()
}

/// Everything the Tools view shows, read from `dir`. `sync_status` is the
/// shared-config sync's status file, when there is one.
pub fn load(dir: &Path, this: &str, sync_status: Option<&Path>) -> Snapshot {
    let tools = shared_tools(&read_capped(&dir.join("config.toml")).unwrap_or_default());
    let mut machines = parse_machines(&read_capped(&dir.join(MACHINES_FILE)).unwrap_or_default());
    let mut reports = BTreeMap::new();
    if let Ok(entries) = std::fs::read_dir(dir.join("status")) {
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(id) = path
                .file_name()
                .and_then(|name| name.to_str())
                .and_then(|name| name.strip_suffix(".json"))
                .filter(|id| is_machine_id(id))
            else {
                continue;
            };
            let Some(report) = read_capped(&path)
                .and_then(|text| serde_json::from_str::<Report>(&text).ok())
                // A placeholder written before the machine's first report.
                .filter(|report| report.reported_at > 0)
            else {
                continue;
            };
            reports.insert(id.to_owned(), report);
        }
    }
    for id in reports.keys().map(String::as_str).chain([this]) {
        if is_machine_id(id) && !machines.iter().any(|m| m.id == id) {
            machines.push(Machine::new(id));
        }
    }
    machines.sort_by(|a, b| (a.id != this, &a.id).cmp(&(b.id != this, &b.id)));
    let sync_problem = sync_status
        .and_then(read_capped)
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .and_then(|status| status["mise/machines.toml"].as_str().map(str::to_owned))
        .filter(|state| !matches!(state.as_str(), "ok" | "uploaded" | "downloaded"));
    Snapshot {
        tools,
        machines,
        reports,
        this: this.to_owned(),
        sync_problem,
    }
}

/// Flip whether `machine` skips `tool`, in `dir`'s `machines.toml`. Returns
/// whether the machine skips it now.
pub fn toggle(dir: &Path, machine: &str, tool: &str) -> std::io::Result<bool> {
    if !is_machine_id(machine) {
        return Err(std::io::Error::other("not a machine id"));
    }
    let path = dir.join(MACHINES_FILE);
    let mut machines = parse_machines(&read_capped(&path).unwrap_or_default());
    let index = match machines.iter().position(|m| m.id == machine) {
        Some(index) => index,
        None => {
            machines.push(Machine::new(machine));
            machines.len() - 1
        }
    };
    let entry = &mut machines[index];
    let skips = if entry.disabled.remove(tool) {
        false
    } else {
        entry.disabled.insert(tool.to_owned());
        true
    };
    machines.sort_by(|a, b| a.id.cmp(&b.id));
    // Written beside the target and renamed over it, so a reader (mise, the
    // sync) never sees half a file.
    let tmp = dir.join(format!(".{MACHINES_FILE}.{}", std::process::id()));
    std::fs::write(&tmp, render_machines(&machines))?;
    if let Err(error) = std::fs::rename(&tmp, &path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(error);
    }
    Ok(skips)
}

fn local_script(name: &str) -> Option<PathBuf> {
    let path = PathBuf::from(std::env::var_os("HOME")?)
        .join(".local/bin")
        .join(name);
    path.is_file().then_some(path)
}

fn run_script(name: &str, args: &[&str]) -> Result<(), String> {
    let script = local_script(name).ok_or_else(|| format!("{name} is not installed"))?;
    let output = std::process::Command::new("python3")
        .arg("-I")
        .arg(script)
        .args(args)
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|error| format!("{name}: {error}"))?;
    if output.status.success() {
        Ok(())
    } else {
        // The scripts print one short reason; never echo more than a line.
        let reason = String::from_utf8_lossy(&output.stderr)
            .lines()
            .rev()
            .find(|line| !line.trim().is_empty())
            .unwrap_or("failed")
            .trim()
            .chars()
            .take(80)
            .collect::<String>();
        Err(format!("{name}: {reason}"))
    }
}

/// Carry `machines.toml` to the other machines (and bring theirs here).
/// Blocks on the network: call it off the UI thread.
pub fn share() -> Result<(), String> {
    run_script("herdr-config-sync", &["sync"])
}

/// Apply this machine's entry now: its skip list, any install it is
/// missing, and a fresh report. Blocks: call it off the UI thread.
pub fn apply_here() -> Result<(), String> {
    run_script("herdr-stack-sync", &["--mise-now"])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("hs-mise-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("status")).unwrap();
        dir
    }

    #[test]
    fn machine_ids_come_from_the_short_hostname() {
        assert_eq!(machine_id("Leonmbairm4.local"), "leonmbairm4");
        assert_eq!(machine_id("Leon_mb_air"), "leon-mb-air");
        assert_eq!(machine_id("gx10-ab62"), "gx10-ab62");
        assert_eq!(machine_id("--odd__name--.lan"), "odd-name");
        assert_eq!(machine_id(""), "");
    }

    #[test]
    fn short_names_drop_the_backend_and_owner() {
        assert_eq!(short_name("github:king0980692/herdr-goto"), "herdr-goto");
        assert_eq!(short_name("npm:pyright"), "pyright");
        assert_eq!(short_name("aqua:openai/codex"), "codex");
        assert_eq!(short_name("bat"), "bat");
    }

    #[test]
    fn machines_round_trip_and_odd_ids_are_dropped() {
        let machines = vec![
            Machine {
                id: "gx10-ab62".into(),
                label: "gx".into(),
                disabled: BTreeSet::new(),
            },
            Machine {
                id: "lychang".into(),
                label: "w\"s".into(),
                disabled: ["github:qu8n/mddog".to_owned(), "ffmpeg".to_owned()].into(),
            },
        ];
        assert_eq!(parse_machines(&render_machines(&machines)), machines);
        let odd = "[machines.\"Bad Id\"]\ndisable = [\"a\"]\n[machines.ok]\n";
        let parsed = parse_machines(odd);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].label, "ok");
        assert!(parse_machines("not toml [").is_empty());
    }

    #[test]
    fn toggling_flips_one_machine_and_keeps_the_others() {
        let dir = scratch("toggle");
        std::fs::write(
            dir.join(MACHINES_FILE),
            "[machines.gx10]\nlabel = \"gx\"\ndisable = [\"ffmpeg\"]\n",
        )
        .unwrap();
        assert!(toggle(&dir, "lychang", "npm:pyright").unwrap());
        assert!(!toggle(&dir, "gx10", "ffmpeg").unwrap());
        let machines = parse_machines(&std::fs::read_to_string(dir.join(MACHINES_FILE)).unwrap());
        assert_eq!(machines.len(), 2);
        assert_eq!(machines[0].label, "gx");
        assert!(machines[0].disabled.is_empty());
        assert!(machines[1].disabled.contains("npm:pyright"));
        assert!(!toggle(&dir, "lychang", "npm:pyright").unwrap());
        assert!(toggle(&dir, "Bad Id", "x").is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn cells_compare_what_is_wanted_with_what_was_reported() {
        let dir = scratch("cells");
        std::fs::write(
            dir.join("config.toml"),
            "[tools]\nzig = \"latest\"\nbat = \"latest\"\nbtop = { version = \"latest\", os = [\"linux\"] }\n\"npm:pyright\" = \"1\"\nffmpeg = \"latest\"\nhelix = \"latest\"\n",
        )
        .unwrap();
        std::fs::write(
            dir.join(MACHINES_FILE),
            "[machines.aa]\ndisable = [\"ffmpeg\", \"zig\"]\n[machines.bb]\ndisable = [\"bat\"]\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("status/aa.json"),
            r#"{"reported_at": 100, "known": ["bat","btop","npm:pyright","ffmpeg","zig"],
                "disabled": ["ffmpeg"],
                "tools": {"bat": {"requested":"latest","version":"0.25","installed":true},
                          "npm:pyright": {"requested":"1","installed":false},
                          "zig": {"installed":true}}}"#,
        )
        .unwrap();
        // A placeholder, and a file that is not a machine's.
        std::fs::write(dir.join("status/bb.json"), "{}\n").unwrap();
        std::fs::write(dir.join("status/Nope.json"), r#"{"reported_at": 5}"#).unwrap();
        let snapshot = load(&dir, "cc", None);
        assert_eq!(
            snapshot.tools,
            ["bat", "btop", "ffmpeg", "helix", "npm:pyright", "zig"]
        );
        let ids: Vec<&str> = snapshot.machines.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, ["cc", "aa", "bb"], "this machine leads");
        let aa = |tool| snapshot.cell(tool, 1);
        assert_eq!(aa("bat"), Cell::Installed);
        assert_eq!(aa("npm:pyright"), Cell::Missing);
        assert_eq!(aa("ffmpeg"), Cell::Disabled);
        assert_eq!(aa("zig"), Cell::Pending, "skip not applied yet");
        assert_eq!(aa("btop"), Cell::NotApplicable);
        assert_eq!(aa("helix"), Cell::Pending, "added after the report");
        assert_eq!(snapshot.cell("bat", 2), Cell::Pending, "never reported");
        assert_eq!(snapshot.cell("zig", 2), Cell::Unknown);
        assert_eq!(snapshot.cell("zig", 9), Cell::Unknown);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_sync_conflict_on_the_machines_file_is_surfaced() {
        let dir = scratch("sync");
        let status = dir.join("sync-status.json");
        std::fs::write(&status, r#"{"mise/machines.toml": "conflict"}"#).unwrap();
        assert_eq!(
            load(&dir, "aa", Some(&status)).sync_problem.as_deref(),
            Some("conflict")
        );
        std::fs::write(&status, r#"{"mise/machines.toml": "uploaded"}"#).unwrap();
        assert_eq!(load(&dir, "aa", Some(&status)).sync_problem, None);
        assert_eq!(load(&dir, "aa", None).sync_problem, None);
        std::fs::remove_dir_all(dir).unwrap();
    }
}

//! The Source Control activity: Git Graph, i.e. git-graph-tui (`ggt`,
//! <https://github.com/king0980692/git-graph-tui>, a fork of
//! allient/git-graph-tui). The sidebar steps aside and runs it in its own
//! terminal, docked or not, and takes the terminal back when it quits.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;

use crossterm::event::{DisableMouseCapture, EnableMouseCapture};

/// Overrides where `ggt` is found.
pub const PROGRAM_ENV: &str = "HERDR_SIDEBAR_GGT";

const PROGRAM: &str = if cfg!(windows) { "ggt.exe" } else { "ggt" };

/// `ggt`: from [`PROGRAM_ENV`], else beside this program (herdr-tui
/// installs it there), else on `PATH`.
pub fn program(
    env: impl Fn(&str) -> Option<OsString>,
    current_exe: Option<PathBuf>,
) -> Option<PathBuf> {
    if let Some(path) = env(PROGRAM_ENV).filter(|p| !p.is_empty()) {
        return Some(PathBuf::from(path));
    }
    let beside = current_exe
        .and_then(|exe| exe.parent().map(|dir| dir.join(PROGRAM)))
        .filter(|path| path.is_file());
    beside.or_else(|| {
        std::env::split_paths(&env("PATH")?)
            .map(|dir| dir.join(PROGRAM))
            .find(|path| path.is_file())
    })
}

/// Run Git Graph on `root` in this terminal until it quits. An error is a
/// notice for the footer.
pub fn run(terminal: &mut ratatui::DefaultTerminal, root: &Path) -> Result<(), String> {
    let Some(program) = program(|name| std::env::var_os(name), std::env::current_exe().ok()) else {
        return Err(" Git Graph needs ggt: run herdr-update, or install git-graph-tui".into());
    };
    let mut command = Command::new(&program);
    command
        .current_dir(root)
        // herdr-tui's updater keeps it current; its own notice would only
        // point at the upstream release.
        .env("GIT_GRAPH_TUI_NO_UPDATE_CHECK", "1");
    if herdr_sidebar::host::is_dock() {
        // The dock is not a herdr pane: there is no pane right-click to route.
        command.env("GIT_GRAPH_TUI_HERDR_RIGHT_CLICK", "off");
    }
    let _ = crossterm::execute!(std::io::stdout(), DisableMouseCapture);
    ratatui::restore();
    let status = command.status();
    *terminal = ratatui::init();
    let _ = crossterm::execute!(std::io::stdout(), EnableMouseCapture);
    let _ = terminal.clear();
    match status {
        Ok(status) if status.success() => Ok(()),
        Ok(status) => Err(format!(" Git Graph exited with {status}")),
        Err(error) => Err(format!(" Git Graph could not start: {error}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ggt_is_found_by_override_then_beside_this_program_then_on_path() {
        let dir = std::env::temp_dir().join(format!("ggt-find-{}", std::process::id()));
        let (bin, path_dir) = (dir.join("bin"), dir.join("path"));
        std::fs::create_dir_all(&bin).expect("bin");
        std::fs::create_dir_all(&path_dir).expect("path");
        let exe = bin.join("herdr-tui");
        let path = std::env::join_paths([&path_dir]).expect("join");
        let env = |over: Option<&str>| {
            let path = path.clone();
            let over = over.map(OsString::from);
            move |name: &str| match name {
                PROGRAM_ENV => over.clone(),
                "PATH" => Some(path.clone()),
                _ => None,
            }
        };
        assert_eq!(program(env(None), Some(exe.clone())), None);
        std::fs::write(path_dir.join(PROGRAM), "").expect("write");
        assert_eq!(
            program(env(None), Some(exe.clone())),
            Some(path_dir.join(PROGRAM))
        );
        std::fs::write(bin.join(PROGRAM), "").expect("write");
        assert_eq!(
            program(env(None), Some(exe.clone())),
            Some(bin.join(PROGRAM))
        );
        assert_eq!(
            program(env(Some("/opt/ggt")), Some(exe)),
            Some(PathBuf::from("/opt/ggt"))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

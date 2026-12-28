//! Subprocess wrappers around herdr / wt / zoxide / fd / git, plus the
//! opinionated deck builder.

use crate::editor;
use crate::sessions::{Agent as SessionAgent, Session};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

fn checked_output(command: &mut Command, label: &str) -> Result<String, String> {
    let output = command
        .output()
        .map_err(|error| format!("could not start {label}: {error}"))?;
    if output.status.success() {
        return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
    }
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    Err(if stderr.is_empty() {
        format!("{label} exited with {}", output.status)
    } else {
        format!("{label} exited with {}: {stderr}", output.status)
    })
}

fn command_output(program: &OsStr, args: &[&str]) -> Result<String, String> {
    checked_output(Command::new(program).args(args), &program.to_string_lossy())
}

pub fn out(argv: &[&str]) -> Option<String> {
    command_output(OsStr::new(argv[0]), &argv[1..]).ok()
}

pub fn json(argv: &[&str]) -> Option<Value> {
    serde_json::from_str(&out(argv)?).ok()
}

pub(crate) fn herdr_bin() -> OsString {
    std::env::var_os("HERDR_BIN_PATH")
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "herdr".into())
}

fn herdr_output_with(bin: &OsStr, args: &[&str]) -> Result<String, String> {
    let action = args.iter().take(2).copied().collect::<Vec<_>>().join(" ");
    command_output(bin, args).map_err(|error| format!("herdr {action}: {error}"))
}

pub(crate) fn herdr_output(args: &[&str]) -> Result<String, String> {
    herdr_output_with(&herdr_bin(), args)
}

pub(crate) fn herdr_json(args: &[&str]) -> Result<Value, String> {
    let output = herdr_output(args)?;
    serde_json::from_str(&output).map_err(|error| {
        let action = args.iter().take(2).copied().collect::<Vec<_>>().join(" ");
        format!("herdr {action} returned invalid JSON: {error}")
    })
}

pub fn command_exists(bin: &str) -> bool {
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path).any(|dir| dir.join(bin).is_file())
}

pub fn home() -> String {
    std::env::var("HOME").unwrap_or_default()
}

pub fn expand_tilde(p: &str) -> String {
    match p.strip_prefix("~") {
        Some(rest) => format!("{}{}", home(), rest),
        None => p.to_string(),
    }
}

pub fn collapse_tilde(p: &str) -> String {
    match p.strip_prefix(&home()) {
        Some(rest) => format!("~{rest}"),
        None => p.to_string(),
    }
}

// ---------------------------------------------------------------------------
// herdr workspaces

#[derive(Clone, Debug, Eq, PartialEq)]
struct LiveSession {
    tab: String,
    agent: String,
    value: String,
}

pub struct Tab {
    pub id: String,
    pub label: String,
    pub number: u64,
    pub status: String,
    pub cwd: Option<PathBuf>,
}

#[derive(Default)]
pub struct Ws {
    pub id: String,
    pub label: String,
    pub status: String,
    pub cwd: Option<PathBuf>,
    pub active_tab: Option<String>,
    pub tabs: Vec<Tab>,
    sessions: Vec<LiveSession>,
}

fn pane_cwds(value: &Value, key: &str) -> HashMap<String, PathBuf> {
    let mut result = HashMap::new();
    for pane in value["result"]["panes"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
    {
        let Some(id) = pane[key].as_str() else {
            continue;
        };
        let Some(cwd) = pane["cwd"].as_str().filter(|cwd| !cwd.is_empty()) else {
            continue;
        };
        result
            .entry(id.to_string())
            .or_insert_with(|| PathBuf::from(cwd));
    }
    result
}

fn workspace_sessions(value: &Value) -> HashMap<String, Vec<LiveSession>> {
    let mut result: HashMap<String, Vec<LiveSession>> = HashMap::new();
    for pane in value["result"]["panes"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
    {
        let Some(workspace) = pane["workspace_id"].as_str() else {
            continue;
        };
        let Some(tab) = pane["tab_id"].as_str().filter(|id| !id.is_empty()) else {
            continue;
        };
        let session = &pane["agent_session"];
        let Some(agent) = session["agent"].as_str().filter(|value| !value.is_empty()) else {
            continue;
        };
        let Some(value) = session["value"]
            .as_str()
            .or_else(|| session["session_id"].as_str())
            .or_else(|| session["id"].as_str())
            .filter(|value| !value.is_empty())
        else {
            continue;
        };
        result
            .entry(workspace.to_string())
            .or_default()
            .push(LiveSession {
                tab: tab.into(),
                agent: agent.to_string(),
                value: value.to_string(),
            });
    }
    result
}

fn workspaces_result(include_sessions: bool) -> Result<Vec<Ws>, String> {
    let value = herdr_json(&["workspace", "list"])?;
    let mut sessions = if include_sessions {
        workspace_sessions(&herdr_json(&["pane", "list"])?)
    } else {
        HashMap::new()
    };
    let mut workspaces: Vec<Ws> = value["result"]["workspaces"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .map(|workspace| {
            let id = workspace["workspace_id"].as_str().unwrap_or("");
            Ws {
                id: id.into(),
                label: workspace["label"].as_str().unwrap_or("").into(),
                status: workspace["agent_status"].as_str().unwrap_or("").into(),
                active_tab: workspace["active_tab_id"].as_str().map(String::from),
                sessions: sessions.remove(id).unwrap_or_default(),
                ..Ws::default()
            }
        })
        .collect();
    sort_workspaces(&mut workspaces);
    Ok(workspaces)
}

fn sort_workspaces(workspaces: &mut [Ws]) {
    let mut first: HashMap<String, usize> = HashMap::new();
    for (index, workspace) in workspaces.iter().enumerate() {
        let group = workspace.label.split('/').next().unwrap_or("").to_string();
        first.entry(group).or_insert(index);
    }
    workspaces.sort_by_key(|workspace| {
        let rank = match workspace.status.as_str() {
            "blocked" => 0,
            "done" => 1,
            "working" => 2,
            _ => 3,
        };
        let group = workspace.label.split('/').next().unwrap_or("");
        (rank, first.get(group).copied().unwrap_or(usize::MAX))
    });
}

/// Live workspaces grouped by agent status, then by project basename in first-appearance order.
pub fn workspaces() -> Result<Vec<Ws>, String> {
    let mut workspaces = workspaces_result(false)?;
    let panes = herdr_json(&["pane", "list"])?;
    let tabs = herdr_json(&["tab", "list"])?;
    attach_tabs(&mut workspaces, &panes, &tabs);
    Ok(workspaces)
}

fn attach_tabs(workspaces: &mut [Ws], panes: &Value, tabs: &Value) {
    let mut cwd = pane_cwds(panes, "workspace_id");
    let mut tab_cwd = pane_cwds(panes, "tab_id");
    let mut by_workspace: HashMap<&str, Vec<Tab>> = HashMap::new();
    for tab in tabs["result"]["tabs"].as_array().into_iter().flatten() {
        let (Some(workspace), Some(id)) = (tab["workspace_id"].as_str(), tab["tab_id"].as_str())
        else {
            continue;
        };
        let number = tab["number"].as_u64().unwrap_or_default();
        by_workspace.entry(workspace).or_default().push(Tab {
            id: id.into(),
            label: tab["label"]
                .as_str()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("tab")
                .into(),
            number,
            status: tab["agent_status"].as_str().unwrap_or_default().into(),
            cwd: tab_cwd.remove(id),
        });
    }
    for workspace in workspaces {
        workspace.cwd = cwd.remove(&workspace.id);
        workspace.tabs = by_workspace
            .remove(workspace.id.as_str())
            .unwrap_or_default();
    }
}

pub fn focus_tab(id: &str) -> Result<(), String> {
    herdr_output(&["tab", "focus", id]).map(|_| ())
}

pub fn rename_tab(id: &str, name: &str) -> Result<(), String> {
    herdr_output(&["tab", "rename", id, name]).map(|_| ())
}

pub fn focus_workspace(id: &str) -> Result<(), String> {
    herdr_output(&["workspace", "focus", id]).map(|_| ())
}

pub fn close_workspace(id: &str) -> Result<(), String> {
    herdr_output(&["workspace", "close", id])?;
    editor::stop_workspace(id);
    Ok(())
}

fn close_pane(id: &str) -> Result<(), String> {
    herdr_output(&["pane", "close", id])?;
    editor::stop_panes(&[id]);
    Ok(())
}

pub fn close_cockpit(workspace: &str, id: &str) -> Result<(), String> {
    let panes = herdr_json(&["pane", "list", "--workspace", workspace])?;
    let ids: Vec<_> = panes["result"]["panes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|p| p["tab_id"] == id)
        .filter_map(|p| p["pane_id"].as_str())
        .collect();
    if ids.is_empty() {
        return Err("tab no longer exists".into());
    }
    close_tab(id, &ids)
}

fn close_tab(id: &str, panes: &[&str]) -> Result<(), String> {
    herdr_output(&["tab", "close", id])?;
    editor::stop_panes(panes);
    Ok(())
}

fn herdr_worktree_list_result(path: &Path) -> Result<Value, String> {
    let cwd = path
        .to_str()
        .ok_or_else(|| "worktree path is not valid UTF-8".to_string())?;
    herdr_json(&["worktree", "list", "--cwd", cwd, "--json"])
}

fn project_name_from_common_dir(path: &Path) -> Option<String> {
    let name = path.file_name()?.to_string_lossy();
    if matches!(name.as_ref(), ".git" | ".bare" | "bare") {
        return path
            .parent()?
            .file_name()
            .map(|name| name.to_string_lossy().into_owned());
    }
    if let Some(name) = name.strip_suffix(".git")
        && !name.is_empty()
    {
        return Some(name.to_string());
    }
    Some(name.into_owned())
}

// ---------------------------------------------------------------------------
// remote herdr servers

/// Remote herdr hosts: ssh aliases from $HERDR_DECK_REMOTES (comma/space
/// separated). Running `herdr --remote` inside a pane would nest herdr in
/// herdr, so open_remote gives each remote its own terminal window instead.
pub fn remotes() -> Vec<String> {
    std::env::var("HERDR_DECK_REMOTES")
        .unwrap_or_default()
        .split([',', ' '])
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect()
}

// ponytail: macOS + Ghostty hardcoded; make the spawn command a config knob
// when someone on another terminal or Linux wants this
pub fn open_remote(host: &str) -> Result<(), String> {
    // `open` forwards the caller's env into the new app, and herdr-deck runs
    // inside a herdr pane; the inherited HERDR_* vars make the thin client
    // refuse to start ("nested herdr"), so scrub them.
    let mut command = Command::new("open");
    command
        .args(["-na", "Ghostty", "--args", "-e"])
        .arg(herdr_bin())
        .args(["--remote", host]);
    for (key, _) in std::env::vars().filter(|(key, _)| key.starts_with("HERDR_")) {
        command.env_remove(key);
    }
    checked_output(&mut command, "open Ghostty remote").map(|_| ())
}

// ---------------------------------------------------------------------------
// directory suggestions

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DirKind {
    Root,     // project root checkout (or bare-layout front dir)
    Worktree, // linked worktree (`.git` file pointing at …/worktrees/<name>)
    Plain,    // not a git checkout
}

#[derive(Debug, Eq, PartialEq)]
pub struct ProjectDir {
    pub path: PathBuf,
    pub kind: DirKind,
}

/// Lexically drop `.` and resolve `..` (no fs access), so gitdir-derived
/// group keys compare equal regardless of how the gitdir was written.
fn normalize_path(p: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            c => out.push(c.as_os_str()),
        }
    }
    out
}

/// Resolve a `.git` *file* ("gitdir: …") to the repository's common git dir.
/// Linked worktrees point at `<common>/worktrees/<name>`; a bare-layout root
/// points straight at the store. Returns (common dir, is linked worktree).
fn git_file_common(dir: &Path, dotgit: &Path) -> Option<(PathBuf, bool)> {
    let text = std::fs::read_to_string(dotgit).ok()?;
    let target = text.lines().next()?.strip_prefix("gitdir:")?.trim();
    let target = if Path::new(target).is_absolute() {
        PathBuf::from(target)
    } else {
        dir.join(target)
    };
    let target = normalize_path(&target);
    let comps: Vec<_> = target.components().collect();
    if comps.len() >= 2 && comps[comps.len() - 2].as_os_str() == "worktrees" {
        return Some((comps[..comps.len() - 2].iter().collect(), true));
    }
    Some((target, false))
}

/// The checkout dir fronting a common git dir: `<root>/.git`, or a bare
/// `<root>/.bare` / `<root>/bare` store. A detached `<name>.git` bare repo
/// has no root checkout.
fn root_dir_from_common(common: &Path) -> Option<PathBuf> {
    let name = common.file_name()?.to_string_lossy();
    if matches!(name.as_ref(), ".git" | ".bare" | "bare") {
        common.parent().map(PathBuf::from)
    } else {
        None
    }
}

/// A strict ancestor that is itself a git checkout makes `p` an in-project
/// path (dev/project/server). $HOME and above are excluded so a git-managed
/// home directory doesn't swallow every suggestion.
fn inside_checkout(p: &Path) -> bool {
    let home = PathBuf::from(home());
    p.ancestors()
        .skip(1)
        .take_while(|a| **a != *home && a.parent().is_some())
        .any(|a| a.join(".git").exists())
}

/// Group candidate dirs: git projects first, each project's root checkout
/// leading its linked worktrees, projects in first-appearance order and never
/// interleaved. Plain dirs follow in their original order; paths inside a
/// checkout are dropped. A project reached only through a worktree still
/// leads with its root when that root exists on disk.
fn organize_dirs(candidates: Vec<PathBuf>) -> Vec<ProjectDir> {
    struct Group {
        root: Option<PathBuf>,
        worktrees: Vec<PathBuf>,
    }
    let mut order: Vec<PathBuf> = vec![];
    let mut groups: HashMap<PathBuf, Group> = HashMap::new();
    let mut plain = vec![];
    for p in candidates {
        let dotgit = p.join(".git");
        let (key, is_worktree) = if dotgit.is_dir() {
            (normalize_path(&dotgit), false)
        } else if dotgit.is_file() {
            match git_file_common(&p, &dotgit) {
                Some(t) => t,
                None => {
                    plain.push(p);
                    continue;
                }
            }
        } else if inside_checkout(&p) {
            continue;
        } else {
            plain.push(p);
            continue;
        };
        let group = groups.entry(key.clone()).or_insert_with(|| {
            order.push(key);
            Group {
                root: None,
                worktrees: vec![],
            }
        });
        if is_worktree {
            group.worktrees.push(p);
        } else if group.root.is_none() {
            group.root = Some(p);
        }
    }

    let mut out = vec![];
    for key in order {
        let Some(group) = groups.remove(&key) else {
            continue;
        };
        let root = group
            .root
            .or_else(|| root_dir_from_common(&key).filter(|r| r.is_dir()));
        if let Some(path) = root {
            out.push(ProjectDir {
                path,
                kind: DirKind::Root,
            });
        }
        out.extend(group.worktrees.into_iter().map(|path| ProjectDir {
            path,
            kind: DirKind::Worktree,
        }));
    }
    out.extend(plain.into_iter().map(|path| ProjectDir {
        path,
        kind: DirKind::Plain,
    }));
    out
}

/// Zoxide frecency then fd fallback, existing dirs only, deduped, then
/// organized by project (see [`organize_dirs`]).
pub fn dirs() -> Vec<ProjectDir> {
    let z = out(&["zoxide", "query", "-l"]).unwrap_or_default();
    let f = out(&[
        "fd",
        "-H",
        "-d",
        "2",
        "-t",
        "d",
        "-E",
        ".Trash",
        ".",
        &home(),
    ])
    .unwrap_or_default();
    let mut seen = HashSet::new();
    let mut candidates = vec![];
    for line in z.lines().chain(f.lines()) {
        let p = line.trim_end_matches('/');
        if p.is_empty() || !seen.insert(p.to_string()) || !Path::new(p).is_dir() {
            continue;
        }
        candidates.push(PathBuf::from(p));
    }
    organize_dirs(candidates)
}

// ---------------------------------------------------------------------------
// worktrunk

pub struct WtInfo {
    pub branch: String,
    pub main_state: String,
    pub changes: Vec<&'static str>,
    pub ahead: i64,
    pub behind: i64,
}

impl WtInfo {
    pub fn integrated(&self) -> bool {
        matches!(self.main_state.as_str(), "integrated" | "empty")
    }

    pub fn clean(&self) -> bool {
        self.changes.is_empty()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CleanupWorktree {
    pub path: PathBuf,
    pub project: String,
    pub branch: String,
    pub state: String,
    pub clean: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorktreeCandidate {
    pub branch: String,
    pub path: PathBuf,
    pub current: bool,
}

fn worktree_rows(value: &Value) -> Option<&[Value]> {
    value
        .as_array()
        .or_else(|| value["items"].as_array())
        .map(Vec::as_slice)
}

fn worktree_path(row: &Value) -> Option<&str> {
    row["path"]
        .as_str()
        .or_else(|| row["worktree"]["path"].as_str())
}

fn worktree_current(row: &Value) -> bool {
    row["is_current"].as_bool() == Some(true) || row["worktree"]["current"].as_bool() == Some(true)
}

fn worktree_main(row: &Value) -> bool {
    row["is_main"].as_bool() == Some(true) || row["worktree"]["main"].as_bool() == Some(true)
}

fn worktree_state(row: &Value) -> Option<&str> {
    row["main_state"]
        .as_str()
        .or_else(|| row["display"]["state"].as_str())
}

fn worktree_changes(row: &Value) -> Option<Vec<&'static str>> {
    let tree = if row["working_tree"].is_object() {
        &row["working_tree"]
    } else {
        &row["worktree"]["changes"]
    };
    let mut changes = Vec::new();
    for flag in [
        "staged",
        "modified",
        "untracked",
        "renamed",
        "deleted",
        "conflicted",
    ] {
        if tree[flag].as_bool()? {
            changes.push(flag);
        }
    }
    Some(changes)
}

fn worktree_candidate_rows(value: &Value) -> Vec<WorktreeCandidate> {
    worktree_rows(value)
        .unwrap_or_default()
        .iter()
        .filter_map(|row| {
            Some(WorktreeCandidate {
                branch: row["branch"]
                    .as_str()
                    .filter(|branch| !branch.is_empty())?
                    .into(),
                path: PathBuf::from(worktree_path(row)?),
                current: worktree_current(row),
            })
        })
        .collect()
}

/// Existing worktrees in the repository containing `path`, in Worktrunk's
/// own display order. An empty result also covers ordinary non-repository
/// directories, where checkout remains a free-form field.
pub fn worktree_candidates(path: &Path) -> Vec<WorktreeCandidate> {
    let Some(path) = path.to_str() else {
        return Vec::new();
    };
    json(&["wt", "-C", path, "list", "--format=json"])
        .map(|rows| worktree_candidate_rows(&rows))
        .unwrap_or_default()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorktreeRemoval {
    pub path: PathBuf,
    pub branch: String,
}

#[derive(Debug, PartialEq, Eq)]
pub enum RemoveError {
    Changed(String),
    Failed(String),
    RemovedWithCleanupError(String),
}

impl fmt::Display for RemoveError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Changed(message)
            | Self::Failed(message)
            | Self::RemovedWithCleanupError(message) => formatter.write_str(message),
        }
    }
}

#[derive(Default, Debug, PartialEq, Eq)]
pub struct BatchRemoval {
    pub removed: usize,
    pub skipped: usize,
    pub failed: usize,
    pub cleanup_failed: usize,
}

fn cleanup_rows(rows: &[Value], project: &str) -> Vec<CleanupWorktree> {
    rows.iter()
        .filter(|row| !worktree_main(row))
        .filter_map(|row| {
            let path = PathBuf::from(worktree_path(row)?);
            let branch = row["branch"]
                .as_str()
                .filter(|branch| !branch.is_empty())
                .map(String::from)
                .or_else(|| {
                    path.file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                })?;
            let clean = worktree_changes(row).is_some_and(|changes| changes.is_empty());
            Some(CleanupWorktree {
                path,
                project: project.to_string(),
                branch,
                state: worktree_state(row).unwrap_or("unknown").to_string(),
                clean,
            })
        })
        .collect()
}

struct RepositorySeed {
    path: PathBuf,
    project: String,
}

/// Repositories represented in the normal directory source. Each common git
/// dir appears once, so any checkout can discover all of its sibling
/// worktrees without querying the same repository again.
fn repository_seeds() -> Vec<RepositorySeed> {
    let mut repositories = HashSet::new();
    let mut result = Vec::new();
    for seed in dirs() {
        if seed.kind == DirKind::Plain {
            continue;
        }
        let seed = seed.path;
        let Some(seed_str) = seed.to_str() else {
            continue;
        };
        let common = out(&["git", "-C", seed_str, "rev-parse", "--git-common-dir"])
            .map(|path| PathBuf::from(path.trim()))
            .unwrap_or_else(|| seed.clone());
        let common = if common.is_absolute() {
            common
        } else {
            seed.join(common)
        };
        if !repositories.insert(common.clone()) {
            continue;
        }
        let project = project_name_from_common_dir(&common)
            .unwrap_or_else(|| common.to_string_lossy().into_owned());
        result.push(RepositorySeed {
            path: seed,
            project,
        });
    }
    result
}

const CLEANUP_WORKERS: usize = 4;

/// Stream non-main linked worktrees from every known repository. Worktrunk
/// queries run on a small bounded set of workers because each query performs
/// several Git operations of its own. Returning false from `on_batch` stops
/// workers from starting more queries, which lets a dropped UI receiver cancel
/// an obsolete scan cheaply.
pub fn scan_cleanup_worktrees<F>(on_batch: F) -> usize
where
    F: Fn(Vec<CleanupWorktree>) -> bool + Sync,
{
    let failures = AtomicUsize::new(0);
    let repositories = repository_seeds();
    let next = AtomicUsize::new(0);
    let workers = CLEANUP_WORKERS.min(repositories.len());
    std::thread::scope(|scope| {
        for _ in 0..workers {
            let failures = &failures;
            let on_batch = &on_batch;
            let repositories = &repositories;
            let next = &next;
            scope.spawn(move || {
                loop {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    let Some(repository) = repositories.get(index) else {
                        break;
                    };
                    let response = repository
                        .path
                        .to_str()
                        .and_then(|seed| json(&["wt", "-C", seed, "list", "--format=json"]));
                    let Some(rows) = response.as_ref().and_then(worktree_rows) else {
                        failures.fetch_add(1, Ordering::Relaxed);
                        continue;
                    };
                    if rows.iter().any(|row| worktree_path(row).is_none()) {
                        failures.fetch_add(1, Ordering::Relaxed);
                    }
                    let worktrees = cleanup_rows(rows, &repository.project)
                        .into_iter()
                        .filter(|worktree| worktree.path.is_dir())
                        .collect::<Vec<_>>();
                    if !on_batch(worktrees) {
                        break;
                    }
                }
            });
        }
    });
    failures.into_inner()
}

#[derive(Debug, PartialEq, Eq)]
struct SwitchResult {
    path: PathBuf,
    branch: String,
}

pub fn worktrunk_is_shortcut(name: &str) -> bool {
    matches!(name, "^" | "-" | "@") || name.contains(':')
}

fn parse_switch_result(value: &Value) -> Option<SwitchResult> {
    let path = value["path"].as_str().filter(|path| !path.is_empty())?;
    Some(SwitchResult {
        path: PathBuf::from(path),
        branch: value["branch"].as_str().unwrap_or_default().to_string(),
    })
}

fn branch_exists(dir: &Path, branch: &str) -> bool {
    let Some(d) = dir.to_str() else { return false };
    let local = format!("refs/heads/{branch}");
    if out(&["git", "-C", d, "show-ref", "--verify", "--quiet", &local]).is_some() {
        return true;
    }
    let remote = format!("refs/remotes/{branch}");
    if out(&["git", "-C", d, "show-ref", "--verify", "--quiet", &remote]).is_some() {
        return true;
    }
    out(&[
        "git",
        "-C",
        d,
        "for-each-ref",
        "--format=%(refname:strip=3)",
        "refs/remotes",
    ])
    .is_some_and(|branches| branches.lines().any(|candidate| candidate == branch))
}

fn wt_switch(dir: &Path, selection: &str) -> Result<SwitchResult, String> {
    let d = dir
        .to_str()
        .ok_or_else(|| "repository path is not valid UTF-8".to_string())?;
    let create = !worktrunk_is_shortcut(selection) && !branch_exists(dir, selection);
    let mut argv = vec!["wt", "-C", d, "switch"];
    if create {
        argv.push("--create");
    }
    argv.extend([selection, "--no-cd", "--format=json"]);
    let value = json(&argv).ok_or_else(|| format!("wt switch failed for '{selection}'"))?;
    parse_switch_result(&value)
        .ok_or_else(|| format!("wt switch returned no worktree path for '{selection}'"))
}

#[derive(Default, Debug, PartialEq, Eq)]
struct RemovalCleanup {
    workspaces: Vec<String>,
    panes: Vec<String>,
    deferred_pane: Option<String>,
}

#[derive(Default, Debug, PartialEq, Eq)]
struct PaneCleanup {
    cleanup: RemovalCleanup,
    listed_workspaces: HashSet<String>,
}

fn path_is_within(candidate: &str, root: &Path) -> bool {
    Path::new(candidate).starts_with(root)
}

fn pane_cleanup_targets(value: &Value, root: &Path, own_pane: &str) -> PaneCleanup {
    let mut by_workspace: HashMap<String, Vec<(String, bool)>> = HashMap::new();
    for pane in value["result"]["panes"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
    {
        let Some(workspace) = pane["workspace_id"].as_str() else {
            continue;
        };
        let id = pane["pane_id"].as_str().unwrap_or_default().to_string();
        let matches = [pane["cwd"].as_str(), pane["foreground_cwd"].as_str()]
            .into_iter()
            .flatten()
            .any(|cwd| path_is_within(cwd, root));
        by_workspace
            .entry(workspace.to_string())
            .or_default()
            .push((id, matches));
    }

    let mut targets = PaneCleanup::default();
    for (workspace, panes) in by_workspace {
        targets.listed_workspaces.insert(workspace.clone());
        let any_match = panes.iter().any(|(_, matches)| *matches);
        if any_match && panes.iter().all(|(_, matches)| *matches) {
            targets.cleanup.workspaces.push(workspace);
        } else if any_match {
            for (id, matches) in panes {
                if !matches || id.is_empty() {
                    continue;
                }
                if id == own_pane {
                    targets.cleanup.deferred_pane = Some(id);
                } else {
                    targets.cleanup.panes.push(id);
                }
            }
        }
    }
    targets.cleanup.workspaces.sort();
    targets.cleanup.panes.sort();
    targets
}

fn add_open_workspace_fallback(targets: &mut PaneCleanup, workspace: Option<&str>) {
    let Some(workspace) = workspace else {
        return;
    };
    if !targets.listed_workspaces.contains(workspace)
        && !targets
            .cleanup
            .workspaces
            .iter()
            .any(|existing| existing == workspace)
    {
        targets.cleanup.workspaces.push(workspace.to_string());
        targets.cleanup.workspaces.sort();
    }
}

fn removal_cleanup(path: &Path) -> Result<RemovalCleanup, String> {
    let own_pane = std::env::var("HERDR_PANE_ID").unwrap_or_default();
    let panes = herdr_json(&["pane", "list"])?;
    let mut targets = pane_cleanup_targets(&panes, path, &own_pane);
    let value = herdr_worktree_list_result(path)?;
    let open_workspace = value["result"]["worktrees"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|worktree| {
            worktree["path"]
                .as_str()
                .is_some_and(|candidate| Path::new(candidate) == path)
        })
        .and_then(|worktree| worktree["open_workspace_id"].as_str());
    add_open_workspace_fallback(&mut targets, open_workspace);
    Ok(targets.cleanup)
}

fn current_worktree_info(rows: &Value) -> Option<WtInfo> {
    let row = worktree_rows(rows)?
        .iter()
        .find(|row| worktree_current(row))?;
    Some(WtInfo {
        branch: row["branch"].as_str()?.into(),
        main_state: worktree_state(row).unwrap_or_default().into(),
        changes: worktree_changes(row)?,
        ahead: row["main"]["ahead"]
            .as_i64()
            .or_else(|| row["default_branch"]["ahead"].as_i64())
            .unwrap_or(0),
        behind: row["main"]["behind"]
            .as_i64()
            .or_else(|| row["default_branch"]["behind"].as_i64())
            .unwrap_or(0),
    })
}

/// Current row of `wt -C <path> list --format json`.
pub fn wt_info(path: &Path) -> Option<WtInfo> {
    let path = path.to_str()?;
    let rows = json(&["wt", "-C", path, "list", "--format", "json"])?;
    current_worktree_info(&rows)
}

fn validate_removal(info: &WtInfo, expected_branch: &str, force: bool) -> Result<(), RemoveError> {
    if info.branch != expected_branch {
        return Err(RemoveError::Changed(format!(
            "worktree branch changed from {expected_branch} to {}; not removed",
            info.branch
        )));
    }
    if !force && !info.integrated() {
        return Err(RemoveError::Changed(format!(
            "{expected_branch} is no longer integrated (state: {}); not removed",
            info.main_state
        )));
    }
    if !force && !info.clean() {
        return Err(RemoveError::Changed(format!(
            "{expected_branch} has uncommitted changes; not removed"
        )));
    }
    Ok(())
}

pub fn wt_remove(target: &WorktreeRemoval, force: bool) -> Result<(), RemoveError> {
    let cleanup = removal_cleanup(&target.path).map_err(RemoveError::Failed)?;
    let info = wt_info(&target.path).ok_or_else(|| {
        RemoveError::Changed(format!(
            "{} is no longer a worktrunk worktree; not removed",
            target.path.display()
        ))
    })?;
    validate_removal(&info, &target.branch, force)?;

    let path = target.path.to_string_lossy().into_owned();
    let mut args = vec!["-C", path.as_str(), "remove", "--foreground", "--yes"];
    if force {
        args.extend(["-f", "-D"]);
    }
    command_output(OsStr::new("wt"), &args)
        .map_err(|error| RemoveError::Failed(format!("wt remove failed: {error}")))?;

    let mut errors = Vec::new();
    for workspace in cleanup.workspaces {
        if let Err(error) = close_workspace(&workspace) {
            errors.push(error);
        }
    }
    for pane in cleanup.panes {
        if let Err(error) = close_pane(&pane) {
            errors.push(error);
        }
    }
    zoxide_purge(&target.path);
    if let Some(pane) = cleanup.deferred_pane
        && let Err(error) = close_pane(&pane)
    {
        errors.push(error);
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(RemoveError::RemovedWithCleanupError(format!(
            "worktree removed, but Herdr cleanup failed: {}",
            errors.join("; ")
        )))
    }
}

/// Revalidate every candidate immediately before removal. A worktree that
/// changed branch, became dirty, or became unintegrated is skipped, and
/// command failures are reported separately.
pub fn wt_remove_clean(targets: &[WorktreeRemoval]) -> BatchRemoval {
    let mut result = BatchRemoval::default();
    for target in targets {
        match wt_remove(target, false) {
            Ok(()) => result.removed += 1,
            Err(RemoveError::Changed(_)) => result.skipped += 1,
            Err(RemoveError::Failed(_)) => result.failed += 1,
            Err(RemoveError::RemovedWithCleanupError(_)) => {
                result.removed += 1;
                result.cleanup_failed += 1;
            }
        }
    }
    result
}

/// Drop a removed worktree's path and every zoxide entry beneath it. The `/`
/// boundary stops `foo` from purging `foo-2`.
pub fn zoxide_purge(root: &Path) {
    let Some(list) = out(&["zoxide", "query", "-l"]) else {
        return;
    };
    let root = root.to_string_lossy();
    let prefix = format!("{root}/");
    for p in list.lines() {
        if p == root || p.starts_with(&prefix) {
            out(&["zoxide", "remove", p]);
        }
    }
}

// ---------------------------------------------------------------------------
// deck builder

/// How an agent enters yolo/dangerous mode when the launch toggle is on.
/// `Flag` is appended to the command; `Env` prefixes the pane command; `None`
/// means no toggle (the agent has no known dangerous-mode mechanism).
enum Dangerous {
    Flag(&'static str),
    Env(&'static str),
    None,
}

/// Agent launch settings and fallback list when `herdr integration status` can't be read.
struct Spec {
    id: &'static str,
    bin: &'static str,
    danger: Dangerous,
}

const AGENTS: &[Spec] = &[
    Spec {
        id: "claude",
        bin: "claude",
        danger: Dangerous::Flag("--dangerously-skip-permissions"),
    },
    Spec {
        id: "codex",
        bin: "codex",
        danger: Dangerous::Flag("--dangerously-bypass-approvals-and-sandbox"),
    },
    Spec {
        id: "copilot",
        bin: "copilot",
        danger: Dangerous::Flag("--yolo"),
    },
    Spec {
        id: "agy",
        bin: "agy",
        danger: Dangerous::Flag("--dangerously-skip-permissions"),
    },
    Spec {
        id: "devin",
        bin: "devin",
        danger: Dangerous::Flag("--permission-mode dangerous"),
    },
    Spec {
        id: "droid",
        bin: "droid",
        danger: Dangerous::Flag("--skip-permissions-unsafe"),
    },
    Spec {
        id: "kimi",
        bin: "kimi",
        danger: Dangerous::Flag("--yolo"),
    },
    Spec {
        id: "opencode",
        bin: "opencode",
        danger: Dangerous::Env("OPENCODE_PERMISSION='{\"*\":\"allow\"}'"),
    },
    Spec {
        id: "kilo",
        bin: "kilo",
        danger: Dangerous::Flag("--auto"),
    },
    Spec {
        id: "hermes",
        bin: "hermes",
        danger: Dangerous::Flag("--yolo"),
    },
    Spec {
        id: "qodercli",
        bin: "qodercli",
        danger: Dangerous::Flag("--yolo"),
    },
    Spec {
        id: "pi",
        bin: "pi",
        danger: Dangerous::None,
    },
    Spec {
        id: "omp",
        bin: "omp",
        danger: Dangerous::Flag("--yolo"),
    },
    Spec {
        id: "mastracode",
        bin: "mastracode",
        danger: Dangerous::None,
    },
];

fn spec(id: &str) -> Option<&'static Spec> {
    AGENTS.iter().find(|s| s.id == id)
}

fn agent_binary(id: &str) -> &str {
    spec(id).map(|s| s.bin).unwrap_or(id)
}

/// Whether the launch form's dangerous toggle does anything for this agent.
/// False for agents without a known dangerous mode and unknown ids.
pub fn dangerous_toggleable(id: &str) -> bool {
    matches!(
        spec(id).map(|s| &s.danger),
        Some(Dangerous::Flag(_) | Dangerous::Env(_))
    )
}

/// Pane command for a non-editor agent, applying its dangerous mechanism when
/// `on`: append a flag, or prefix an env.
fn agent_command(id: &str, on: bool) -> String {
    let bin = agent_binary(id);
    match (on, spec(id).map(|s| &s.danger)) {
        (true, Some(Dangerous::Flag(f))) => format!("{bin} {f}"),
        (true, Some(Dangerous::Env(e))) => format!("{e} {bin}"),
        _ => bin.to_string(),
    }
}

#[cfg(test)]
fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\"'\"'"))
}

fn claude_launch_args(resume: Option<&Session>, dangerous: bool) -> Vec<String> {
    let mut args = Vec::new();
    if let Some(session) = resume.filter(|s| s.agent == SessionAgent::Claude) {
        args.extend(["--resume".into(), session.id.clone()]);
    }
    if dangerous {
        args.push("--dangerously-skip-permissions".into());
    }
    args
}

fn codex_launch_args(resume: Option<&Session>, dangerous: bool) -> Vec<String> {
    let mut args = Vec::new();
    if let Some(session) = resume.filter(|s| s.agent == SessionAgent::Codex) {
        args.extend(["resume".into(), session.id.clone()]);
    }
    if dangerous {
        args.push("--dangerously-bypass-approvals-and-sandbox".into());
    }
    args
}

fn pi_launch_args(dir: &Path, resume: Option<&Session>) -> Vec<String> {
    let mut args = resume
        .filter(|session| session.agent == SessionAgent::Pi)
        .map(|session| {
            vec![
                "--session".into(),
                session.file.as_ref().map_or_else(
                    || session.id.clone(),
                    |path| path.to_string_lossy().into_owned(),
                ),
            ]
        })
        .unwrap_or_default();
    let mut configs = std::fs::read_dir(dir.join(".pi/fusion-harness"))
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name();
            let name = name.to_str()?;
            (entry.path().is_file() && name.starts_with("model-stack-") && name.ends_with(".yaml"))
                .then(|| format!(".pi/fusion-harness/{name}"))
        });
    if let Some(config) = configs.next()
        && configs.next().is_none()
    {
        args.extend(["--fh-config".into(), config]);
    }
    args
}

fn agy_launch_args(dangerous: bool) -> Vec<String> {
    if dangerous {
        vec!["--dangerously-skip-permissions".into()]
    } else {
        Vec::new()
    }
}

fn integration_agent_ids(text: &str) -> Vec<String> {
    let mut ids = Vec::new();
    for id in text
        .lines()
        .filter_map(|line| line.split_once(':').map(|(id, _)| id.trim()))
    {
        let id = match id {
            "" | "cursor" | "cursor-agent" => continue,
            "antigravity" | "antigravity-cli" => "agy",
            id => id,
        };
        if !ids.iter().any(|existing| existing == id) {
            ids.push(id.to_string());
        }
    }
    if !ids.iter().any(|id| id == "agy") {
        ids.push("agy".into());
    }
    ids
}

/// Supported agent ids from `herdr integration status` (line format
/// "claude: current (v7) (/path)"), falling back to the AGENTS table.
fn supported_agent_ids() -> Vec<String> {
    let Ok(text) = herdr_output(&["integration", "status"]) else {
        return AGENTS.iter().map(|s| s.id.to_string()).collect();
    };
    integration_agent_ids(&text)
}

pub fn detected_agents() -> Vec<String> {
    let path = std::env::var("PATH").unwrap_or_default();
    let dirs: Vec<&str> = path.split(':').filter(|d| !d.is_empty()).collect();
    supported_agent_ids()
        .into_iter()
        .filter(|id| {
            let bin = agent_binary(id);
            dirs.iter().any(|d| Path::new(d).join(bin).is_file())
        })
        .collect()
}

fn git_common_dir(dir: &Path) -> Option<PathBuf> {
    let output = out(&["git", "-C", dir.to_str()?, "rev-parse", "--git-common-dir"])?;
    let common = dir.join(output.strip_suffix('\n').unwrap_or(&output));
    Some(common.canonicalize().unwrap_or(common))
}

fn available_workspace_label(base: &str, workspaces: &[Ws]) -> String {
    let labels: HashSet<&str> = workspaces
        .iter()
        .map(|workspace| workspace.label.as_str())
        .collect();
    if !labels.contains(base) {
        return base.to_string();
    }
    (2usize..)
        .map(|number| format!("{base} #{number}"))
        .find(|label| !labels.contains(label.as_str()))
        .unwrap()
}

fn native_session_reference(session: &Session) -> Option<String> {
    Some(match (&session.agent, &session.file) {
        (SessionAgent::Pi, Some(path)) => path.to_string_lossy().into_owned(),
        _ => session.id.clone(),
    })
    .filter(|value| !value.is_empty())
}

fn resumed_tab<'a>(workspaces: &'a [Ws], session: &Session) -> Option<&'a str> {
    let reference = native_session_reference(session)?;
    workspaces
        .iter()
        .flat_map(|workspace| &workspace.sessions)
        .find(|live| live.agent == session.agent.id() && live.value == reference)
        .map(|live| live.tab.as_str())
}

fn rollback_launch(
    error: String,
    new_workspace: bool,
    workspace: &str,
    tab: &str,
    editor_pane: &str,
) -> Result<(), String> {
    let cleanup = if new_workspace {
        close_workspace(workspace)
    } else {
        close_tab(tab, &[editor_pane])
    };
    Err(match cleanup {
        Ok(()) => error,
        Err(cleanup_error) => format!("{error}; rollback failed: {cleanup_error}"),
    })
}

/// Build a cockpit tab: nvim + agent + full-width terminal.
/// `agent` is a detected agent name, or None for a plain deck. When supplied,
/// `workspace` receives a neighboring tab for a same-checkout launch.
/// Returns Ok(()) once the new tab is focused (caller should quit).
pub fn launch_deck(
    dir: &Path,
    workspace: Option<&str>,
    agent: Option<&str>,
    branch: &str,
    dangerous: bool,
) -> Result<(), String> {
    launch_deck_inner(dir, workspace, agent, branch, dangerous, None)
}

/// Recreate the normal deck at a saved session's original cwd, with
/// the agent pane (or Claude-in-nvim provider) resuming that conversation.
pub fn launch_session_deck(session: &Session) -> Result<(), String> {
    if !session.cwd.is_dir() {
        return Err(format!(
            "session directory no longer exists: {}",
            collapse_tilde(&session.cwd.to_string_lossy())
        ));
    }
    launch_deck_inner(
        &session.cwd,
        None,
        Some(session.agent.id()),
        "",
        false,
        Some(session),
    )
}

fn launch_deck_inner(
    dir: &Path,
    workspace: Option<&str>,
    agent: Option<&str>,
    branch: &str,
    dangerous: bool,
    resume: Option<&Session>,
) -> Result<(), String> {
    if !dir.is_dir() {
        return Err(format!(
            "directory no longer exists: {}",
            collapse_tilde(&dir.to_string_lossy())
        ));
    }
    let mut target = dir.to_path_buf();
    let mut resolved_branch = String::new();

    // Worktrunk owns worktree creation, hook execution, shortcut/PR resolution,
    // and the resulting path. Its JSON result avoids guessing the configured
    // worktree path from the requested branch name.
    if !branch.is_empty() {
        if git_common_dir(dir).is_none() {
            return Err("not a git repository (branch given)".into());
        }
        let switched = wt_switch(dir, branch)?;
        target = switched.path;
        resolved_branch = switched.branch;
    }
    let target_str = target.to_string_lossy().into_owned();

    // Use the same project name for all linked worktrees without listing them.
    let project = git_common_dir(&target)
        .as_deref()
        .and_then(project_name_from_common_dir);
    let tab_name = project.clone().unwrap_or_else(|| {
        target
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| target_str.clone())
    });
    let workspace = workspace.filter(|_| resume.is_none() && branch.is_empty());
    let mut label = tab_name.clone();
    if workspace.is_none() {
        if project.is_some() {
            let branch = out(&["git", "-C", &target_str, "symbolic-ref", "--short", "HEAD"])
                .map(|s| s.trim().to_string())
                .filter(|name| !name.is_empty())
                .unwrap_or(resolved_branch);
            if !branch.is_empty() {
                label = format!("{label}/{branch}");
            }
        }
        let live = workspaces_result(resume.is_some())?;
        if let Some(session) = resume {
            let tag: String = session.id.chars().take(8).collect();
            label = format!("{label}/{}-{tag}", session.agent.id());
            // The short session tag is display-only; native session metadata is the identity.
            if let Some(tab) = resumed_tab(&live, session) {
                return focus_tab(tab);
            }
        }
        label = available_workspace_label(&label, &live);
    }

    // Env belongs to the new tab's root process (a `pane run` prefix would be
    // echoed onto the pane). Editor-integrated agents launch through Neovim.
    let editor_agent = agent.filter(|agent| matches!(*agent, "claude" | "codex" | "pi" | "agy"));
    let launch_args = match editor_agent {
        Some("claude") => claude_launch_args(resume, dangerous),
        Some("codex") => codex_launch_args(resume, dangerous),
        Some("pi") => pi_launch_args(&target, resume),
        Some("agy") => agy_launch_args(dangerous),
        _ => Vec::new(),
    };
    let args_json = serde_json::to_string(&launch_args)
        .map_err(|error| format!("could not encode editor-agent arguments: {error}"))?;
    let args_env = format!("HERDR_NVIM_AGENT_ARGS_JSON={args_json}");
    let new_workspace = workspace.is_none();
    let mut create: Vec<&str> = if let Some(workspace) = workspace {
        vec![
            "tab",
            "create",
            "--workspace",
            workspace,
            "--cwd",
            &target_str,
            "--label",
            &tab_name,
            "--no-focus",
            "--env",
            "HERDR_NVIM_AGENT_RECOVER=1",
        ]
    } else {
        vec![
            "workspace",
            "create",
            "--cwd",
            &target_str,
            "--label",
            &label,
            "--no-focus",
            "--env",
            "HERDR_NVIM_AGENT_RECOVER=1",
        ]
    };
    let agent_env;
    if let Some(agent) = editor_agent {
        agent_env = format!("HERDR_NVIM_AGENT={agent}");
        create.extend(["--env", &agent_env, "--env", &args_env]);
    }
    let created = herdr_json(&create)?;
    let root_pane = &created["result"]["root_pane"];
    let workspace_id = root_pane["workspace_id"]
        .as_str()
        .ok_or("no workspace_id in create result")?
        .to_string();
    let root = root_pane["pane_id"]
        .as_str()
        .ok_or("no pane_id in create result")?
        .to_string();
    let root_tab = root_pane["tab_id"]
        .as_str()
        .ok_or("no tab_id in create result")?
        .to_string();
    let fail = |error| rollback_launch(error, new_workspace, &workspace_id, &root_tab, &root);

    if new_workspace && let Err(error) = rename_tab(&root_tab, &tab_name) {
        return fail(error);
    }

    // Full-width terminal on the bottom row.
    if let Err(error) = herdr_output(&[
        "pane",
        "split",
        &root,
        "--direction",
        "down",
        "--ratio",
        "0.8",
        "--cwd",
        &target_str,
        "--no-focus",
    ]) {
        return fail(error);
    }

    let agent_pane = match agent.filter(|_| editor_agent.is_none()) {
        None => None,
        Some(agent) => {
            let command = agent_command(agent, dangerous);
            let split = match herdr_json(&[
                "pane",
                "split",
                &root,
                "--direction",
                "right",
                "--ratio",
                "0.4",
                "--cwd",
                &target_str,
                "--no-focus",
            ]) {
                Ok(split) => split,
                Err(error) => return fail(error),
            };
            let Some(agent_pane) = split["result"]["pane"]["pane_id"].as_str() else {
                return fail("no pane_id in split result".into());
            };
            if let Err(error) = herdr_output(&[
                "pane",
                "swap",
                "--source-pane",
                &root,
                "--target-pane",
                agent_pane,
            ]) {
                return fail(error);
            }
            Some((agent_pane.to_string(), command))
        }
    };

    // Finish the root-tab layout before Neovim starts and creates its agent split.
    let editor_command =
        match editor::prepare_editor(&workspace_id, &root, &target, editor_agent, &launch_args) {
            Ok(command) => command,
            Err(error) => return fail(error),
        };
    if let Err(error) = herdr_output(&["pane", "run", &root, &editor_command]) {
        return fail(error);
    }
    if let Some((agent_pane, command)) = agent_pane
        && let Err(error) = herdr_output(&["pane", "run", &agent_pane, &command])
    {
        return fail(error);
    }
    if let Err(error) = focus_tab(&root_tab) {
        return fail(error);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn one_cockpit_per_tab_regardless_of_pane_count() {
        let mut workspaces = [Ws {
            id: "w".into(),
            ..Ws::default()
        }];
        let panes = serde_json::json!({"result": {"panes": [
            {"workspace_id": "w", "tab_id": "a", "cwd": "/repo", "terminal_title": "nvim"},
            {"workspace_id": "w", "tab_id": "a", "cwd": "/repo", "terminal_title": "shell"},
            {"workspace_id": "w", "tab_id": "b", "cwd": "/other"}
        ]}});
        let tabs = serde_json::json!({"result": {"tabs": [
            {"workspace_id": "w", "tab_id": "a", "number": 1, "label": "design"},
            {"workspace_id": "x", "tab_id": "other", "number": 1},
            {"workspace_id": "w", "tab_id": "b", "number": 3, "label": "review", "agent_status": "done"}
        ]}});
        attach_tabs(&mut workspaces, &panes, &tabs);
        let tabs = &workspaces[0].tabs;
        assert_eq!(tabs.len(), 2);
        assert_eq!(tabs[0].label, "design");
        assert_eq!(tabs[1].number, 3);
        assert_eq!(tabs[1].status, "done");
        assert_eq!(tabs[1].cwd.as_deref(), Some(Path::new("/other")));
    }

    #[test]
    fn maps_workspace_directories_and_allocates_distinct_cockpit_labels() {
        let panes = serde_json::json!({
            "result": { "panes": [
                { "workspace_id": "w1", "cwd": "/repo", "foreground_cwd": "/repo/src" },
                { "workspace_id": "w1", "cwd": "/repo" },
                { "workspace_id": "w2", "cwd": "/other" },
                { "workspace_id": "missing-cwd" }
            ] }
        });
        let cwd = pane_cwds(&panes, "workspace_id");
        assert_eq!(cwd.get("w1"), Some(&PathBuf::from("/repo")));
        assert_eq!(cwd.get("w2"), Some(&PathBuf::from("/other")));
        assert!(!cwd.contains_key("missing-cwd"));
        let sessions = workspace_sessions(&serde_json::json!({
            "result": { "panes": [
                {
                    "workspace_id": "w1",
                    "tab_id": "third", "agent_session": { "agent": "claude", "kind": "id", "value": "full-id" }
                }
            ] }
        }));
        assert_eq!(
            sessions.get("w1"),
            Some(&vec![LiveSession {
                agent: "claude".into(),
                tab: "third".into(),
                value: "full-id".into(),
            }])
        );

        let live = ["project/main", "project/main #2"]
            .into_iter()
            .enumerate()
            .map(|(index, label)| Ws {
                id: format!("w{index}"),
                label: label.into(),
                ..Ws::default()
            })
            .collect::<Vec<_>>();
        assert_eq!(available_workspace_label("other/main", &live), "other/main");
        assert_eq!(
            available_workspace_label("project/main", &live),
            "project/main #3"
        );
        let gap = ["project/main", "project/main #3"]
            .into_iter()
            .enumerate()
            .map(|(index, label)| Ws {
                id: format!("g{index}"),
                label: label.into(),
                ..Ws::default()
            })
            .collect::<Vec<_>>();
        assert_eq!(
            available_workspace_label("project/main", &gap),
            "project/main #2"
        );
    }

    #[test]
    fn workspaces_group_by_status_before_project() {
        let mut workspaces = [
            ("repo/main", "idle"),
            ("other/feature", "working"),
            ("repo/fix", "done"),
            ("repo/feature", "working"),
            ("other/main", "unknown"),
            ("repo/review", "blocked"),
        ]
        .map(|(label, status)| Ws {
            id: label.into(),
            label: label.into(),
            status: status.into(),
            ..Ws::default()
        });
        sort_workspaces(&mut workspaces);
        assert_eq!(
            workspaces.map(|w| w.label),
            [
                "repo/review",
                "repo/fix",
                "repo/feature",
                "other/feature",
                "repo/main",
                "other/main"
            ]
        );
    }

    #[test]
    fn resumed_sessions_match_the_complete_native_reference() {
        let session = Session {
            agent: SessionAgent::Claude,
            id: "abcdefgh-second-session".into(),
            cwd: PathBuf::from("/repo"),
            title: "test".into(),
            updated: 0,
            file: None,
        };
        let workspaces = vec![
            Ws {
                id: "first".into(),
                label: "repo/main/claude-abcdefgh".into(),
                sessions: vec![LiveSession {
                    agent: "claude".into(),
                    tab: "one".into(),
                    value: "abcdefgh-first-session".into(),
                }],
                ..Ws::default()
            },
            Ws {
                id: "second".into(),
                label: "repo/main/claude-abcdefgh #2".into(),
                sessions: vec![LiveSession {
                    agent: "claude".into(),
                    tab: "three".into(),
                    value: session.id.clone(),
                }],
                ..Ws::default()
            },
        ];
        assert_eq!(resumed_tab(&workspaces, &session), Some("three"));
    }

    #[test]
    fn reads_worktrunk_switch_results() {
        let switched = serde_json::json!({
            "action": "created",
            "branch": "fix-preview",
            "path": "/src/herdr-deck.wt/fix-preview"
        });
        assert_eq!(
            parse_switch_result(&switched),
            Some(SwitchResult {
                path: PathBuf::from("/src/herdr-deck.wt/fix-preview"),
                branch: "fix-preview".into(),
            })
        );
        for shortcut in ["^", "-", "@", "pr:123", "mr:45", "https://host/pr/7"] {
            assert!(worktrunk_is_shortcut(shortcut), "{shortcut}");
        }
        assert!(!worktrunk_is_shortcut("feature/native-metadata"));
    }

    #[test]
    fn cleanup_closes_dedicated_workspaces_but_only_matching_mixed_panes() {
        let panes = serde_json::json!({
            "result": { "panes": [
                { "workspace_id": "dedicated", "pane_id": "d1", "cwd": "/repo.wt/feature" },
                { "workspace_id": "dedicated", "pane_id": "d2", "cwd": "/repo.wt/feature/src" },
                { "workspace_id": "mixed", "pane_id": "m1", "cwd": "/repo" },
                { "workspace_id": "mixed", "pane_id": "m2", "cwd": "/repo.wt/feature" },
                { "workspace_id": "mixed", "pane_id": "own", "cwd": "/repo.wt/feature" },
                { "workspace_id": "other", "pane_id": "o1", "cwd": "/repo.wt/feature-two" }
            ] }
        });
        let mut targets = pane_cleanup_targets(&panes, Path::new("/repo.wt/feature"), "own");
        assert_eq!(
            targets.cleanup,
            RemovalCleanup {
                workspaces: vec!["dedicated".into()],
                panes: vec!["m2".into()],
                deferred_pane: Some("own".into()),
            }
        );
        add_open_workspace_fallback(&mut targets, Some("mixed"));
        assert_eq!(targets.cleanup.workspaces, ["dedicated"]);
        add_open_workspace_fallback(&mut targets, Some("missing"));
        assert_eq!(targets.cleanup.workspaces, ["dedicated", "missing"]);
    }

    #[test]
    fn removal_revalidation_rejects_branch_or_safe_state_changes() {
        let mut info = WtInfo {
            branch: "topic".into(),
            main_state: "integrated".into(),
            changes: Vec::new(),
            ahead: 0,
            behind: 0,
        };
        assert_eq!(validate_removal(&info, "topic", false), Ok(()));
        assert!(matches!(
            validate_removal(&info, "other", true),
            Err(RemoveError::Changed(message)) if message.contains("branch changed")
        ));
        info.changes.push("modified");
        assert!(matches!(
            validate_removal(&info, "topic", false),
            Err(RemoveError::Changed(message)) if message.contains("uncommitted changes")
        ));
        assert_eq!(validate_removal(&info, "topic", true), Ok(()));
        info.changes.clear();
        info.main_state = "ahead".into();
        assert!(matches!(
            validate_removal(&info, "topic", false),
            Err(RemoveError::Changed(message)) if message.contains("no longer integrated")
        ));
    }

    #[test]
    fn conflicts_block_both_cleanup_and_final_validation() {
        let rows = serde_json::json!([{
            "path":"/repo/topic", "branch":"topic", "is_current":true, "main_state":"empty",
            "working_tree": {"staged":false,"modified":false,"untracked":false,"renamed":false,"deleted":false,"conflicted":true}
        }]);
        assert!(!cleanup_rows(worktree_rows(&rows).unwrap(), "repo")[0].clean);
        let info = current_worktree_info(&rows).unwrap();
        assert_eq!(info.changes, ["conflicted"]);
        assert!(matches!(
            validate_removal(&info, "topic", false),
            Err(RemoveError::Changed(_))
        ));
    }

    #[test]
    fn cleanup_rows_include_all_non_main_worktrees_and_cleanliness() {
        let rows = serde_json::json!([
            {
                "branch": "main", "path": "/repo", "is_main": true,
                "main_state": "is_main", "working_tree": {}
            },
            {
                "branch": "landed", "path": "/repo.wt/landed", "is_main": false,
                "main_state": "integrated",
                "working_tree": {
                    "staged": false, "modified": false, "untracked": false,
                    "renamed": false, "deleted": false, "conflicted": false
                }
            },
            {
                "branch": "dirty-but-landed", "path": "/repo.wt/dirty", "is_main": false,
                "main_state": "empty",
                "working_tree": { "modified": true }
            },
            {
                "branch": "in-progress", "path": "/repo.wt/wip", "is_main": false,
                "main_state": "ahead", "working_tree": {}
            }
        ]);
        assert_eq!(
            cleanup_rows(worktree_rows(&rows).unwrap(), "repo"),
            vec![
                CleanupWorktree {
                    path: PathBuf::from("/repo.wt/landed"),
                    project: "repo".into(),
                    branch: "landed".into(),
                    state: "integrated".into(),
                    clean: true,
                },
                CleanupWorktree {
                    path: PathBuf::from("/repo.wt/dirty"),
                    project: "repo".into(),
                    branch: "dirty-but-landed".into(),
                    state: "empty".into(),
                    clean: false,
                },
                CleanupWorktree {
                    path: PathBuf::from("/repo.wt/wip"),
                    project: "repo".into(),
                    branch: "in-progress".into(),
                    state: "ahead".into(),
                    clean: false,
                },
            ]
        );

        let schema_two = serde_json::json!({
            "schema": 2,
            "items": [{
                "branch": "landed-v2",
                "worktree": {
                    "path": "/repo.wt/landed-v2",
                    "main": false,
                    "current": true,
                    "changes": {
                        "staged": false, "modified": false, "untracked": false,
                        "renamed": false, "deleted": false, "conflicted": false
                    }
                },
                "default_branch": { "ahead": 0, "behind": 0 },
                "display": { "state": "integrated" }
            }]
        });
        assert_eq!(
            cleanup_rows(worktree_rows(&schema_two).unwrap(), "repo"),
            vec![CleanupWorktree {
                path: PathBuf::from("/repo.wt/landed-v2"),
                project: "repo".into(),
                branch: "landed-v2".into(),
                state: "integrated".into(),
                clean: true,
            }]
        );
        assert_eq!(
            current_worktree_info(&schema_two).map(|info| (info.branch, info.main_state)),
            Some(("landed-v2".into(), "integrated".into()))
        );
    }

    #[test]
    fn parses_worktree_candidates_in_worktrunk_order() {
        let rows = serde_json::json!([
            { "branch": "main", "path": "/repo", "is_current": true },
            { "branch": "feature/picker", "path": "/repo.wt/picker", "is_current": false },
            { "branch": "", "path": "/repo.wt/detached", "is_current": false }
        ]);
        assert_eq!(
            worktree_candidate_rows(&rows),
            vec![
                WorktreeCandidate {
                    branch: "main".into(),
                    path: PathBuf::from("/repo"),
                    current: true,
                },
                WorktreeCandidate {
                    branch: "feature/picker".into(),
                    path: PathBuf::from("/repo.wt/picker"),
                    current: false,
                },
            ]
        );
        let schema_two = serde_json::json!({
            "schema": 2,
            "items": [{
                "branch": "feature/v2",
                "worktree": {
                    "path": "/repo.wt/v2",
                    "current": true
                }
            }]
        });
        assert_eq!(
            worktree_candidate_rows(&schema_two),
            vec![WorktreeCandidate {
                branch: "feature/v2".into(),
                path: PathBuf::from("/repo.wt/v2"),
                current: true,
            }]
        );
    }

    #[test]
    fn names_projects_from_normal_and_bare_common_directories() {
        for common in [
            "/src/herdr-deck/.git",
            "/src/herdr-deck/.bare",
            "/src/herdr-deck/bare",
            "/src/herdr-deck.git",
        ] {
            assert_eq!(
                project_name_from_common_dir(Path::new(common)).as_deref(),
                Some("herdr-deck")
            );
        }
    }

    fn fixture_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("herdr-deck-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn herdr_failures_keep_stderr() {
        use std::os::unix::fs::PermissionsExt;

        let dir = fixture_dir("failing-herdr");
        let fake = dir.join("herdr-fail");
        std::fs::write(&fake, "#!/bin/sh\necho 'split rejected' >&2\nexit 23\n").unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o700)).unwrap();
        let error = herdr_output_with(fake.as_os_str(), &["pane", "split"]).unwrap_err();
        assert!(error.contains("split rejected"));
        assert!(error.contains("herdr pane split"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    // A private PATH keeps destructive commands and editor state inside the child test.
    fn isolated_tools(tools: &[(&str, &str)], check: impl FnOnce(&Path)) {
        use std::fs;
        use std::os::unix::fs::PermissionsExt;
        if let Some(root) = std::env::var_os("DECK_TEST_TOOLS_ROOT") {
            let root = Path::new(&root);
            assert_eq!(std::env::var_os("PATH").unwrap(), root);
            assert_eq!(herdr_bin(), root.join("herdr"));
            check(root);
            return;
        }
        let thread = std::thread::current();
        let test = thread.name().unwrap();
        let root = fixture_dir(test.rsplit("::").next().unwrap());
        for (name, script) in tools {
            let path = root.join(name);
            fs::write(&path, format!("#!/bin/sh\nset -eu\n{script}\n")).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let status = Command::new(std::env::current_exe().unwrap())
            .arg("--exact")
            .arg(test)
            .current_dir(&root)
            .env("DECK_TEST_TOOLS_ROOT", &root)
            .env("PATH", &root)
            .env("HERDR_BIN_PATH", root.join("herdr"))
            .env("HERDR_SOCKET_PATH", root.join("test.sock"))
            .env("HERDR_PLUGIN_STATE_DIR", &root)
            .env("HERDR_DECK_RUNTIME_DIR", &root)
            .env("HERDR_DECK_NVIM_BIN", "/usr/bin/false")
            .env_remove("HERDR_PANE_ID")
            .status()
            .unwrap();
        assert!(status.success());
        fs::remove_dir_all(root).unwrap();
    }

    fn recovery_files() -> HashMap<PathBuf, Vec<u8>> {
        std::fs::read_dir("editors")
            .unwrap()
            .map(|file| {
                let path = file.unwrap().path();
                let bytes = std::fs::read(&path).unwrap();
                (path, bytes)
            })
            .collect()
    }

    #[test]
    fn restore_preserves_records_on_failed_or_mismatched_lookup() {
        use std::fs;
        let herdr = r#"
case "$1 $2" in
  'pane list')
    [ -f response ] || { echo offline >&2; exit 1; }
    IFS= read -r line < response; printf '%s\n' "$line" ;;
  'pane run') : > ran ;;
  *) exit 2 ;;
esac"#;
        isolated_tools(&[("herdr", herdr)], |root| {
            editor::prepare_editor("ws", "editor", root, Some("codex"), &[]).unwrap();
            let before = recovery_files();
            assert_eq!(before.len(), 2);
            assert!(editor::restore_editors().unwrap_err().contains("offline"));
            assert_eq!(recovery_files(), before);
            for response in [
                "not json",
                "{}",
                r#"{"result":{"panes":[{}]}}"#,
                r#"{"result":{"panes":[{"pane_id":"editor","workspace_id":"ws","cwd":"/another"}]}}"#,
            ] {
                fs::write("response", format!("{response}\n")).unwrap();
                assert!(editor::restore_editors().is_err());
                assert_eq!(recovery_files(), before);
                assert!(!root.join("ran").exists());
            }
            let response = serde_json::json!({"result":{"panes":[{"pane_id":"editor","workspace_id":"ws","cwd":root}]}});
            fs::write("response", format!("{response}\n")).unwrap();
            editor::restore_editors().unwrap();
            assert!(root.join("ran").exists());
            fs::write("response", "{\"result\":{\"panes\":[]}}\n").unwrap();
            editor::restore_editors().unwrap();
            assert!(recovery_files().is_empty());
        });
    }

    #[test]
    fn removal_orders_validation_close_and_purge() {
        use std::fs;
        let herdr = r#"
case "$1 $2" in
  'pane list') echo '{"result":{"panes":[{"workspace_id":"ws","pane_id":"editor","cwd":"/checkout"},
    {"workspace_id":"ws","pane_id":"sibling","cwd":"/other"}]}}' ;;
  'worktree list') echo '{"result":{"worktrees":[]}}' ;;
  'pane close') echo "close $3" >> calls; [ -f allow-close ] ;;
  *) exit 2 ;;
esac"#;
        let wt = r#"
[ "$1 $2" = '-C /checkout' ]
echo "$3" >> calls
case "$3" in
  list) echo '[{"branch":"topic","main_state":"empty","is_current":true,"working_tree":{
    "staged":false,"modified":false,"untracked":false,"renamed":false,"deleted":false,"conflicted":false}}]' ;;
  remove) [ "$*" = '-C /checkout remove --foreground --yes' ] && [ -f allow-remove ] ;;
  *) exit 2 ;;
esac"#;
        let zoxide = r#"
case "$1" in
  query) printf '%s\n' /checkout /checkout/sub /checkout-2 ;;
  remove) echo "purge $2" >> calls ;;
  *) exit 2 ;;
esac"#;
        isolated_tools(
            &[("herdr", herdr), ("wt", wt), ("zoxide", zoxide)],
            |root| {
                editor::prepare_editor("ws", "sibling", root, None, &[]).unwrap();
                let sibling = recovery_files();
                editor::prepare_editor("ws", "editor", Path::new("/checkout"), None, &[]).unwrap();
                let both = recovery_files();
                let mut targets = [WorktreeRemoval {
                    path: "/checkout".into(),
                    branch: "changed".into(),
                }];
                assert_eq!(wt_remove_clean(&targets).skipped, 1);
                assert_eq!(fs::read_to_string("calls").unwrap(), "list\n");
                targets[0].branch = "topic".into();
                assert_eq!(wt_remove_clean(&targets).failed, 1);
                assert_eq!(fs::read_to_string("calls").unwrap(), "list\nlist\nremove\n");
                assert_eq!(recovery_files(), both);
                fs::write("allow-remove", "").unwrap();
                for cleanup_failed in [1, 0] {
                    fs::write("calls", "").unwrap();
                    if cleanup_failed == 0 {
                        fs::write("allow-close", "").unwrap();
                    }
                    assert_eq!(
                        wt_remove_clean(&targets),
                        BatchRemoval {
                            removed: 1,
                            cleanup_failed,
                            ..Default::default()
                        }
                    );
                    assert_eq!(
                        fs::read_to_string("calls").unwrap(),
                        "list\nremove\nclose editor\npurge /checkout\npurge /checkout/sub\n"
                    );
                    assert_eq!(
                        &recovery_files(),
                        if cleanup_failed == 0 { &sibling } else { &both }
                    );
                }
            },
        );
    }

    #[test]
    fn close_cockpit_cleans_only_the_closed_tabs_editors() {
        use std::fs;
        let script = r#"
echo "$*" >> calls
case "$*" in
  'pane list --workspace ws')
    echo '{"result":{"panes":[
      {"tab_id":"first","pane_id":"sibling"},
      {"tab_id":"second","pane_id":"shell"},
      {"tab_id":"second","pane_id":"selected"}
    ]}}' ;;
  'tab close second') [ -f allow-close ] || { echo 'close rejected' >&2; exit 23; } ;;
  *) exit 24 ;;
esac
"#;
        isolated_tools(&[("herdr", script)], |root| {
            editor::prepare_editor("ws", "sibling", root, None, &[]).unwrap();
            let sibling = recovery_files();
            editor::prepare_editor("ws", "selected", root, None, &[]).unwrap();
            let both = recovery_files();
            assert_eq!((sibling.len(), both.len()), (2, 4));
            let error = close_cockpit("ws", "second").unwrap_err();
            assert!(error.contains("close rejected"));
            assert_eq!(recovery_files(), both);
            fs::write("allow-close", "").unwrap();
            close_cockpit("ws", "second").unwrap();
            assert_eq!(recovery_files(), sibling);
            assert_eq!(
                fs::read_to_string("calls").unwrap(),
                "pane list --workspace ws\ntab close second\n".repeat(2)
            );
        });
    }

    #[test]
    fn failed_herdr_launch_rolls_back_without_listing_unneeded_panes() {
        use std::os::unix::fs::PermissionsExt;

        let _guard = ENV_LOCK.lock().unwrap();
        let dir = fixture_dir("failing-launch");
        let repo = dir.join("sample repo");
        checked_output(
            Command::new("git")
                .args(["-c", "init.defaultBranch=main", "init", "--quiet"])
                .arg(&repo),
            "git init",
        )
        .unwrap();
        let checkout = repo.join("subdir");
        std::fs::create_dir(&checkout).unwrap();
        let fake = dir.join("herdr-fail");
        let rolled_back = dir.join("rolled-back");
        let script = format!(
            r#"#!/bin/sh
case "$1 $2" in
  "workspace list") printf '%s\n' '{{"result":{{"workspaces":[]}}}}' ;;
  "workspace create")
    [ "$6" = 'sample repo/main' ] || {{ echo "unexpected label: $6" >&2; exit 25; }}
    case "$*" in
      *'--env HERDR_NVIM_AGENT=agy --env HERDR_NVIM_AGENT_ARGS_JSON=[]') ;;
      *) echo "missing AGY launch environment: $*" >&2; exit 26 ;;
    esac
    printf '%s\n' '{{"result":{{"root_pane":{{"workspace_id":"w-test","pane_id":"p-test","tab_id":"t-test"}}}}}}' ;;
  "tab rename") exit 0 ;;
  "pane split") echo 'split rejected' >&2; exit 23 ;;
  "workspace close") : > {} ;;
  *) echo "unexpected command: $*" >&2; exit 24 ;;
esac
"#,
            shell_quote(&rolled_back.to_string_lossy())
        );
        std::fs::write(&fake, script).unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o700)).unwrap();

        let previous = std::env::var_os("HERDR_BIN_PATH");
        unsafe { std::env::set_var("HERDR_BIN_PATH", &fake) };
        let result = launch_deck_inner(&checkout, None, Some("agy"), "", false, None);
        unsafe {
            match previous {
                Some(value) => std::env::set_var("HERDR_BIN_PATH", value),
                None => std::env::remove_var("HERDR_BIN_PATH"),
            }
        }

        assert!(result.is_err_and(|error| error.contains("split rejected")));
        assert!(rolled_back.exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn organizes_dirs_by_project_root_first_and_drops_in_checkout_paths() {
        let tmp = fixture_dir("dirs");
        let a = tmp.join("projA");
        std::fs::create_dir_all(a.join(".git/worktrees/feat")).unwrap();
        std::fs::create_dir_all(a.join("server")).unwrap();
        let a_wt = tmp.join("projA.wt/feat");
        std::fs::create_dir_all(&a_wt).unwrap();
        std::fs::write(
            a_wt.join(".git"),
            format!("gitdir: {}/.git/worktrees/feat\n", a.display()),
        )
        .unwrap();
        let b = tmp.join("projB");
        std::fs::create_dir_all(b.join(".git")).unwrap();
        let plain = tmp.join("notes");
        std::fs::create_dir_all(&plain).unwrap();

        let organized = organize_dirs(vec![
            plain.clone(),    // frecency-first, but plain sorts after git
            a_wt.clone(),     // project A appears first via a worktree
            b.clone(),        // project B must not interleave into A
            a.join("server"), // inside a checkout: dropped
            a.clone(),        // root still leads its group
        ]);
        assert_eq!(
            organized,
            vec![
                ProjectDir {
                    path: a,
                    kind: DirKind::Root
                },
                ProjectDir {
                    path: a_wt,
                    kind: DirKind::Worktree
                },
                ProjectDir {
                    path: b,
                    kind: DirKind::Root
                },
                ProjectDir {
                    path: plain,
                    kind: DirKind::Plain
                },
            ]
        );
        std::fs::remove_dir_all(&tmp).unwrap();
    }

    #[test]
    fn derives_missing_roots_and_groups_bare_layouts() {
        let tmp = fixture_dir("dirs-bare");
        // Root exists on disk but is not among the candidates.
        let c = tmp.join("projC");
        std::fs::create_dir_all(c.join(".git/worktrees/x")).unwrap();
        let c_wt = tmp.join("projC.wt/x");
        std::fs::create_dir_all(&c_wt).unwrap();
        std::fs::write(
            c_wt.join(".git"),
            format!("gitdir: {}/.git/worktrees/x\n", c.display()),
        )
        .unwrap();
        let organized = organize_dirs(vec![c_wt.clone()]);
        assert_eq!(
            organized,
            vec![
                ProjectDir {
                    path: c.clone(),
                    kind: DirKind::Root
                },
                ProjectDir {
                    path: c_wt,
                    kind: DirKind::Worktree
                },
            ]
        );

        // Bare layout: `.bare` store, root fronted by a relative gitdir file.
        let d = tmp.join("projD");
        std::fs::create_dir_all(d.join(".bare/worktrees/y")).unwrap();
        std::fs::write(d.join(".git"), "gitdir: ./.bare\n").unwrap();
        let d_wt = tmp.join("projD.wt/y");
        std::fs::create_dir_all(&d_wt).unwrap();
        std::fs::write(
            d_wt.join(".git"),
            format!("gitdir: {}/.bare/worktrees/y\n", d.display()),
        )
        .unwrap();
        let organized = organize_dirs(vec![d_wt.clone(), d.clone()]);
        assert_eq!(
            organized,
            vec![
                ProjectDir {
                    path: d,
                    kind: DirKind::Root
                },
                ProjectDir {
                    path: d_wt,
                    kind: DirKind::Worktree
                },
            ]
        );
        std::fs::remove_dir_all(&tmp).unwrap();
    }

    #[test]
    fn recognizes_agy_and_filters_cursor_from_herdr_integrations() {
        assert_eq!(
            integration_agent_ids(
                "pi: current\ncursor: current\nantigravity-cli: current\nagy: current\ncodex: current"
            ),
            ["pi", "agy", "codex"]
        );
        assert_eq!(integration_agent_ids("pi: current"), ["pi", "agy"]);
    }

    #[test]
    fn dangerous_command_and_toggle() {
        // Flag agents append.
        assert_eq!(
            agent_command("codex", true),
            "codex --dangerously-bypass-approvals-and-sandbox"
        );
        assert_eq!(agent_command("codex", false), "codex");
        assert_eq!(
            agy_launch_args(true),
            vec!["--dangerously-skip-permissions"]
        );
        assert!(agy_launch_args(false).is_empty());
        assert!(dangerous_toggleable("agy"));
        // opencode has no flag: prefix the env instead.
        assert_eq!(
            agent_command("opencode", true),
            "OPENCODE_PERMISSION='{\"*\":\"allow\"}' opencode"
        );
        // Agents with no known mechanism and unknown agents: no-op, and the
        // toggle is greyed.
        assert_eq!(agent_command("pi", true), "pi");
        assert!(!dangerous_toggleable("pi"));
        assert!(dangerous_toggleable("claude"));
        assert!(dangerous_toggleable("codex"));
        assert!(dangerous_toggleable("opencode"));
    }

    #[test]
    fn builds_safe_agent_launch_arguments() {
        let project = fixture_dir("pi-launch-args");
        let mut session = Session {
            agent: SessionAgent::Codex,
            id: "abc-123".into(),
            cwd: PathBuf::from("/tmp/project"),
            title: "test".into(),
            updated: 0,
            file: None,
        };
        assert_eq!(
            codex_launch_args(Some(&session), false),
            vec!["resume", "abc-123"]
        );
        assert_eq!(
            codex_launch_args(Some(&session), true),
            vec![
                "resume",
                "abc-123",
                "--dangerously-bypass-approvals-and-sandbox"
            ]
        );
        assert_eq!(
            codex_launch_args(None, true),
            vec!["--dangerously-bypass-approvals-and-sandbox"]
        );
        assert!(codex_launch_args(None, false).is_empty());

        session.agent = SessionAgent::Claude;
        assert_eq!(
            claude_launch_args(Some(&session), true),
            vec!["--resume", "abc-123", "--dangerously-skip-permissions"]
        );
        assert_eq!(
            claude_launch_args(Some(&session), false),
            vec!["--resume", "abc-123"]
        );
        assert_eq!(
            claude_launch_args(None, true),
            vec!["--dangerously-skip-permissions"]
        );
        assert!(claude_launch_args(None, false).is_empty());

        session.agent = SessionAgent::Pi;
        session.file = Some(PathBuf::from("/tmp/project's session.jsonl"));
        assert_eq!(
            pi_launch_args(&project, Some(&session)),
            vec!["--session", "/tmp/project's session.jsonl"]
        );
        assert!(pi_launch_args(&project, None).is_empty());

        let configs = project.join(".pi/fusion-harness");
        std::fs::create_dir_all(&configs).unwrap();
        std::fs::write(configs.join("model-stack-civic.yaml"), "- name: main\n").unwrap();
        assert_eq!(
            pi_launch_args(&project, None),
            vec!["--fh-config", ".pi/fusion-harness/model-stack-civic.yaml"]
        );
        std::fs::write(configs.join("model-stack-other.yaml"), "- name: other\n").unwrap();
        assert!(pi_launch_args(&project, None).is_empty());
        std::fs::remove_file(configs.join("model-stack-other.yaml")).unwrap();
        session.file = None;
        assert_eq!(
            pi_launch_args(&project, Some(&session)),
            vec![
                "--session",
                "abc-123",
                "--fh-config",
                ".pi/fusion-harness/model-stack-civic.yaml"
            ]
        );
        session.agent = SessionAgent::Codex;
        assert_eq!(
            pi_launch_args(&project, Some(&session)),
            vec!["--fh-config", ".pi/fusion-harness/model-stack-civic.yaml"]
        );
        std::fs::remove_dir_all(project).unwrap();
    }
}

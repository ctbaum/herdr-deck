//! App state + key handling. One Mode enum drives which screen/modal is
//! active; all actions shell out through ext.rs.

use crate::ext;
use crate::sessions::{Agent as SessionAgent, Session, SessionCache};
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::Rect;
use ratatui::text::Text;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

#[derive(Clone)]
pub enum EntryKind {
    Workspace {
        id: String,
        status: String,
        cwd: Option<PathBuf>,
        tab_count: usize,
        preferred_tab: Option<String>,
        active_tab: Option<String>,
    },
    Tab {
        workspace: String,
        id: String,
        status: String,
        cwd: Option<PathBuf>,
        number: u64,
        last: bool,
    },
    Remote(String), // ssh alias from $HERDR_DECK_REMOTES; opens herdr --remote
    Worktree(PathBuf),
    Cleanup {
        path: PathBuf,
        branch: String,
        state: String,
        clean: bool,
    },
    Dir(PathBuf),
    Session(Session),
}

#[derive(Clone)]
pub struct Entry {
    pub label: String, // workspace label or ~-collapsed path
    pub kind: EntryKind,
}

impl Entry {
    pub fn launch_dir(&self) -> Option<&PathBuf> {
        match &self.kind {
            EntryKind::Workspace { cwd, .. } | EntryKind::Tab { cwd, .. } => cwd.as_ref(),
            EntryKind::Worktree(path) | EntryKind::Cleanup { path, .. } | EntryKind::Dir(path) => {
                Some(path)
            }
            EntryKind::Remote(_) | EntryKind::Session(_) => None,
        }
    }

    fn workspace_id(&self) -> Option<&str> {
        match &self.kind {
            EntryKind::Workspace { id, .. } => Some(id),
            EntryKind::Tab { workspace, .. } => Some(workspace),
            _ => None,
        }
    }

    fn target_tab(&self) -> Option<&str> {
        match &self.kind {
            EntryKind::Workspace { preferred_tab, .. } => preferred_tab.as_deref(),
            EntryKind::Tab { id, .. } => Some(id),
            _ => None,
        }
    }

    pub fn preview_tab(&self) -> Option<&str> {
        match &self.kind {
            EntryKind::Workspace {
                preferred_tab: None,
                active_tab,
                ..
            } => active_tab.as_deref(),
            _ => self.target_tab(),
        }
    }

    pub fn preview_key(&self) -> String {
        self.preview_tab()
            .map_or_else(|| self.cache_key(), |id| format!("t:{id}"))
    }

    fn cache_key(&self) -> String {
        match &self.kind {
            EntryKind::Workspace { id, .. } => format!("w:{id}"),
            EntryKind::Tab { id, .. } => format!("t:{id}"),
            EntryKind::Session(s) => format!("s:{}:{}", s.agent.id(), s.id),
            EntryKind::Cleanup { path, .. } => format!("c:{}", path.to_string_lossy()),
            _ => format!("d:{}", self.label),
        }
    }

    fn match_score(&self, filter: &str) -> Option<(bool, usize)> {
        if filter.is_empty() {
            return Some((false, 0));
        }
        let label = subsequence_score(&self.label, filter);
        match &self.kind {
            EntryKind::Session(s) => [
                label,
                subsequence_score(s.agent.id(), filter),
                subsequence_score(&s.cwd.to_string_lossy(), filter),
            ]
            .into_iter()
            .flatten()
            .min(),
            EntryKind::Cleanup { path, .. } => {
                [label, subsequence_score(&path.to_string_lossy(), filter)]
                    .into_iter()
                    .flatten()
                    .min()
            }
            _ => label,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Source {
    Projects,
    Sessions,
    Cleanup,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LaunchTarget {
    SameCheckout,
    Worktree,
}

/// A rendered control that can receive mouse input. Rendering owns the exact
/// rectangles so hit testing can never drift from the visible UI.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum HitTarget {
    Search,
    Results,
    Result(usize),
    Source(Source),
    CycleAgent,
    NewCockpit,
    RenameTab,
    NewPath,
    Delete,
    RemoveAll,
    Reload,
    Help,
    Quit,
    ModalSurface,
    LaunchSameCheckout,
    LaunchWorktree,
    LaunchAgent(usize),
    LaunchCheckout,
    LaunchCandidates,
    LaunchCandidate(usize),
    ToggleDangerous,
    Submit,
    Confirm,
    Cancel,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HitRegion {
    pub rect: Rect,
    pub target: HitTarget,
}

impl HitRegion {
    pub fn new(rect: Rect, target: HitTarget) -> Self {
        Self { rect, target }
    }

    pub(crate) fn contains(&self, column: u16, row: u16) -> bool {
        column >= self.rect.x
            && column < self.rect.x.saturating_add(self.rect.width)
            && row >= self.rect.y
            && row < self.rect.y.saturating_add(self.rect.height)
    }
}

pub struct LaunchForm {
    pub dir: PathBuf,
    pub workspace: Option<String>,
    pub target: LaunchTarget,
    pub agent: usize, // index into App.agents; == agents.len() means "none"
    pub branch: String,
    pub candidates: Vec<ext::WorktreeCandidate>,
    /// Candidates load on a worker thread (`wt list` can take minutes on a
    /// pathological repo); the form opens immediately and fills in later.
    pub candidates_loading: bool,
    /// Index into the filtered candidate list, not `candidates` itself.
    pub candidate_selected: Option<usize>,
    pub dangerous: bool,
    pub field: usize, // 0 location, 1 agent, 2 worktree, 3 dangerous, 4 open
}

impl LaunchForm {
    fn new(dir: PathBuf, workspace: Option<String>, agent: usize) -> Self {
        Self {
            dir,
            workspace,
            target: LaunchTarget::SameCheckout,
            agent,
            branch: String::new(),
            candidates: vec![],
            candidates_loading: true,
            candidate_selected: None,
            dangerous: true,
            field: 0,
        }
    }

    fn set_target(&mut self, target: LaunchTarget) {
        self.target = target;
        self.field = 0;
        self.candidate_selected = None;
    }

    fn move_field(&mut self, delta: isize) {
        let fields: &[usize] = if self.target == LaunchTarget::Worktree {
            &[0, 1, 2, 3, 4]
        } else {
            &[0, 1, 3, 4]
        };
        let current = fields
            .iter()
            .position(|field| *field == self.field)
            .unwrap_or(0);
        self.field = fields[(current as isize + delta).rem_euclid(fields.len() as isize) as usize];
        self.candidate_selected = None;
    }

    pub fn matching_candidates(&self) -> Vec<usize> {
        self.candidates
            .iter()
            .enumerate()
            .filter(|(_, candidate)| match_indices(&candidate.branch, self.branch.trim()).is_some())
            .map(|(index, _)| index)
            .collect()
    }

    fn move_candidate(&mut self, delta: isize) {
        let len = self.matching_candidates().len();
        if len == 0 {
            self.candidate_selected = None;
            return;
        }
        self.candidate_selected = Some(match (self.candidate_selected, delta.is_negative()) {
            (Some(0), true) | (None, true) => len - 1,
            (Some(index), true) => index - 1,
            (Some(index), false) => (index + 1) % len,
            (None, false) => 0,
        });
    }

    /// The checkout name Enter would hand to worktrunk as a new worktree:
    /// non-empty free-form input with no exact worktree match, no highlighted
    /// candidate, and not a worktrunk shortcut. Shown in the form so a typo
    /// is visible before it silently becomes a branch.
    pub fn pending_create(&self) -> Option<&str> {
        let typed = self.branch.trim();
        if self.target != LaunchTarget::Worktree
            || typed.is_empty()
            || self.candidates_loading // an exact match may still be on its way
            || self.candidate_selected.is_some()
            || ext::worktrunk_is_shortcut(typed)
            || self.candidates.iter().any(|c| c.branch == typed)
        {
            return None;
        }
        Some(typed)
    }

    fn accept_candidate(&mut self) -> bool {
        let Some(selected) = self.candidate_selected else {
            return false;
        };
        let Some(candidate) = self
            .matching_candidates()
            .get(selected)
            .and_then(|index| self.candidates.get(*index))
        else {
            self.candidate_selected = None;
            return false;
        };
        self.branch.clone_from(&candidate.branch);
        self.candidate_selected = None;
        true
    }
}

pub enum DelAction {
    CloseWs(String),
    CloseTab { workspace: String, id: String },
    RemoveMerged(ext::WorktreeRemoval),
    OfferForce(ext::WorktreeRemoval, String),
    ForceArmed(ext::WorktreeRemoval),
    RemoveAll(Vec<ext::WorktreeRemoval>),
}

pub enum Mode {
    List,
    Launch(LaunchForm),
    NewPath { input: String },
    RenameTab { id: String, input: String },
    ConfirmDelete { msg: String, action: DelAction },
    Help,
}

/// Footer status line. Errors render red, everything else yellow.
pub struct Status {
    pub msg: String,
    pub error: bool,
}

impl Status {
    pub fn info(msg: impl Into<String>) -> Self {
        Self {
            msg: msg.into(),
            error: false,
        }
    }

    pub fn err(msg: impl Into<String>) -> Self {
        Self {
            msg: msg.into(),
            error: true,
        }
    }
}

/// A blocking operation queued by a key handler and executed by the event
/// loop right after the next draw, so the status message set alongside it is
/// on screen while subprocesses (worktrunk hooks, session scans) run.
pub enum Pending {
    Reload,
    Launch {
        dir: PathBuf,
        workspace: Option<String>,
        agent: Option<String>,
        branch: String,
        dangerous: bool,
    },
    Resume(Session),
    Delete(DelAction),
}

pub struct App {
    pub entries: Vec<Entry>,
    pub filter: String,
    pub searching: bool,
    pub filtered: Vec<usize>,
    pub expanded: HashSet<String>,
    pub selected: usize, // index into filtered
    pub mode: Mode,
    pub preview: HashMap<String, Text<'static>>,
    pub agents: Vec<String>, // detected agent binaries; launch form adds "none"
    pub source: Source,
    pub session_agent: Option<SessionAgent>,
    pub status: Option<Status>,
    pub pending: Option<Pending>,
    pub quit: bool,
    pub palette: crate::theme::Palette,
    pub hit_regions: Vec<HitRegion>,
    pub hovered: Option<HitTarget>,
    workspace_status_rx: Option<mpsc::Receiver<Vec<ext::Ws>>>,
    last_workspace_poll: Instant,
    // Previews run subprocesses (herdr/wt/eza) on a worker thread so a slow
    // or hung command can never freeze the UI; results drain each tick.
    preview_generation: u64,
    preview_tx: mpsc::Sender<(u64, String, Entry, u16, u16)>,
    preview_rx: mpsc::Receiver<(u64, String, Text<'static>)>,
    requested: HashSet<String>,
    // Launch-form checkout candidates load the same way (wt list can be slow).
    candidates_rx: Option<mpsc::Receiver<(PathBuf, Vec<ext::WorktreeCandidate>)>>,
    // Session histories and cleanup worktrees stream from worker scans so
    // large local stores never block input.
    session_cache: Arc<SessionCache>,
    sessions_rx: Option<mpsc::Receiver<SessionUpdate>>,
    pub sessions_loading: bool,
    cleanup_rx: Option<mpsc::Receiver<CleanupUpdate>>,
    pub cleanup_loading: bool,
}

enum SessionUpdate {
    Session(Session),
    Done,
}

enum CleanupUpdate {
    Batch(Vec<ext::CleanupWorktree>),
    Done(usize),
}

/// Case-insensitive subsequence match. Returns the tightest matching character
/// indices so compact matches can be ranked first and highlighted accurately.
pub fn match_indices(hay: &str, needle: &str) -> Option<Vec<usize>> {
    if needle.is_empty() {
        return Some(vec![]);
    }
    let hay: Vec<_> = hay.chars().map(|c| c.to_ascii_lowercase()).collect();
    let needle: Vec<_> = needle.chars().map(|c| c.to_ascii_lowercase()).collect();

    hay.iter()
        .enumerate()
        .filter(|(_, c)| **c == needle[0])
        .filter_map(|(start, _)| {
            let mut indices = vec![start];
            let mut from = start + 1;
            for want in &needle[1..] {
                let next = hay[from..].iter().position(|c| c == want)? + from;
                indices.push(next);
                from = next + 1;
            }
            Some(indices)
        })
        .min_by_key(|indices| (indices.last().unwrap() - indices[0], indices[0]))
}

fn subsequence_score(hay: &str, needle: &str) -> Option<(bool, usize)> {
    let indices = match_indices(hay, needle)?;
    let gaps = indices.windows(2).map(|pair| pair[1] - pair[0] - 1).sum();
    let is_prefix = gaps == 0 && indices.first().is_none_or(|&start| start == 0);
    Some((!is_prefix, gaps))
}

impl App {
    pub fn new() -> Self {
        // Native popups intentionally have no HERDR_PANE_ID. Using `pane
        // current` there would identify the tiled pane underneath the popup
        // and incorrectly remove it from workspace previews.
        let own_pane = std::env::var("HERDR_PANE_ID")
            .ok()
            .filter(|pane_id| !pane_id.is_empty())
            .unwrap_or_default();
        let (preview_tx, req_rx) = mpsc::channel::<(u64, String, Entry, u16, u16)>();
        let (res_tx, preview_rx) = mpsc::channel();
        std::thread::spawn(move || {
            while let Ok((generation, key, entry, w, h)) = req_rx.recv() {
                let text = crate::preview::compute(&entry, w, h, &own_pane);
                if res_tx.send((generation, key, text)).is_err() {
                    break;
                }
            }
        });
        let mut app = App {
            entries: vec![],
            expanded: HashSet::new(),
            filter: String::new(),
            searching: false,
            filtered: vec![],
            selected: 0,
            mode: Mode::List,
            preview: HashMap::new(),
            agents: ext::detected_agents(),
            source: Source::Projects,
            session_agent: None,
            status: None,
            pending: None,
            quit: false,
            palette: crate::theme::Palette::load(),
            hit_regions: vec![],
            hovered: None,
            workspace_status_rx: None,
            last_workspace_poll: Instant::now(),
            preview_tx,
            preview_rx,
            requested: HashSet::new(),
            candidates_rx: None,
            sessions_rx: None,
            sessions_loading: false,
            cleanup_rx: None,
            cleanup_loading: false,
            preview_generation: 0,
            session_cache: Arc::default(),
        };
        app.reload();
        // Every ext call swallows subprocess errors, so a missing tool would
        // otherwise just look like an inexplicably empty list.
        let missing: Vec<&str> = ["wt", "zoxide", "fd"]
            .into_iter()
            .filter(|bin| !ext::command_exists(bin))
            .collect();
        if !missing.is_empty() {
            app.status = Some(Status::err(format!(
                "not found: {} · related features disabled",
                missing.join(", ")
            )));
        }
        app
    }

    pub fn reload(&mut self) {
        self.workspace_status_rx = None;
        self.last_workspace_poll = Instant::now();
        self.entries.clear();
        self.sessions_rx = None;
        self.sessions_loading = false;
        self.cleanup_rx = None;
        self.cleanup_loading = false;
        match self.source {
            Source::Projects => {
                self.entries = Self::workspace_rows(ext::workspaces().unwrap_or_default());
                for host in ext::remotes() {
                    self.entries.push(Entry {
                        label: host.clone(),
                        kind: EntryKind::Remote(host),
                    });
                }
                for d in ext::dirs() {
                    let label = ext::collapse_tilde(&d.path.to_string_lossy());
                    let kind = if d.kind == ext::DirKind::Worktree {
                        EntryKind::Worktree(d.path)
                    } else {
                        EntryKind::Dir(d.path)
                    };
                    self.entries.push(Entry { label, kind });
                }
            }
            Source::Sessions => {
                let (tx, rx) = mpsc::channel();
                self.sessions_rx = Some(rx);
                self.sessions_loading = true;
                let cache = self.session_cache.clone();
                std::thread::spawn(move || {
                    crate::sessions::scan(&cache, |session| {
                        tx.send(SessionUpdate::Session(session)).is_ok()
                    });
                    let _ = tx.send(SessionUpdate::Done);
                });
            }
            Source::Cleanup => {
                let (tx, rx) = mpsc::channel();
                self.cleanup_rx = Some(rx);
                self.cleanup_loading = true;
                std::thread::spawn(move || {
                    let failures = ext::scan_cleanup_worktrees(|batch| {
                        tx.send(CleanupUpdate::Batch(batch)).is_ok()
                    });
                    let _ = tx.send(CleanupUpdate::Done(failures));
                });
            }
        }
        self.invalidate_previews();
        self.apply_filter();
    }

    pub fn refresh_workspace_statuses(&mut self) {
        if self.source != Source::Projects || self.pending.is_some() {
            return;
        }
        if let Some(rx) = &self.workspace_status_rx {
            match rx.try_recv() {
                Ok(workspaces) => self.apply_workspace_statuses(workspaces),
                Err(mpsc::TryRecvError::Disconnected) => {}
                Err(mpsc::TryRecvError::Empty) => return,
            }
            self.workspace_status_rx = None;
        }
        if self.last_workspace_poll.elapsed() >= Duration::from_secs(1) {
            self.last_workspace_poll = Instant::now();
            let (tx, rx) = mpsc::channel();
            self.workspace_status_rx = Some(rx);
            std::thread::spawn(move || {
                if let Ok(workspaces) = ext::workspaces() {
                    let _ = tx.send(workspaces);
                }
            });
        }
    }

    // A workspace and its tabs stay contiguous; filtering ranks only the parents.
    fn workspace_rows(workspaces: Vec<ext::Ws>) -> Vec<Entry> {
        let mut rows = Vec::new();
        for w in workspaces {
            let tab_count = w.tabs.len();
            let preferred_tab = w
                .tabs
                .iter()
                .find(|tab| tab.status == "done")
                .or_else(|| w.tabs.iter().find(|tab| tab.status == "working"))
                .map(|tab| tab.id.clone());
            rows.push(Entry {
                label: w.label,
                kind: EntryKind::Workspace {
                    id: w.id.clone(),
                    status: w.status,
                    cwd: w.cwd,
                    tab_count,
                    preferred_tab,
                    active_tab: w.active_tab,
                },
            });
            for (index, tab) in w.tabs.into_iter().enumerate() {
                rows.push(Entry {
                    label: tab.label,
                    kind: EntryKind::Tab {
                        workspace: w.id.clone(),
                        id: tab.id,
                        status: tab.status,
                        cwd: tab.cwd,
                        number: tab.number,
                        last: index + 1 == tab_count,
                    },
                });
            }
        }
        rows
    }

    fn apply_workspace_statuses(&mut self, snapshot: Vec<ext::Ws>) {
        let rows = Self::workspace_rows(snapshot);
        let count = self
            .entries
            .partition_point(|entry| entry.workspace_id().is_some());
        // Status-only updates don't need to re-rank the entire directory list.
        let rerank = count != rows.len()
            || self
                .entries
                .iter()
                .zip(&rows)
                .any(|(old, new)| old.label != new.label || old.cache_key() != new.cache_key());
        let selected = self.selected_entry().map(Entry::cache_key);
        self.entries.splice(..count, rows);
        if !rerank {
            return;
        }
        self.apply_filter();
        if let Some(selected) = selected
            && let Some(position) = self
                .filtered
                .iter()
                .position(|index| self.entries[*index].cache_key() == selected)
        {
            self.selected = position;
        }
    }

    pub fn invalidate_previews(&mut self) {
        self.preview_generation += 1;
        self.preview.clear();
        self.requested.clear();
    }

    pub fn apply_filter(&mut self) {
        let mut ranked: Vec<_> = (0..self.entries.len())
            .filter_map(|i| {
                let entry = &self.entries[i];
                match (&entry.kind, self.session_agent) {
                    (EntryKind::Tab { .. }, _) => None,
                    (EntryKind::Session(s), Some(agent)) if s.agent != agent => None,
                    _ => entry.match_score(&self.filter).map(|score| (score, i)),
                }
            })
            .collect();
        ranked.sort_by_key(|(score, _)| *score);
        self.filtered.clear();
        for (_, i) in ranked {
            self.filtered.push(i);
            if let EntryKind::Workspace { id, tab_count, .. } = &self.entries[i].kind
                && self.expanded.contains(id)
            {
                self.filtered.extend(i + 1..i + 1 + tab_count);
            }
        }
        self.selected = self.selected.min(self.filtered.len().saturating_sub(1));
    }

    pub fn selected_entry(&self) -> Option<&Entry> {
        self.filtered.get(self.selected).map(|&i| &self.entries[i])
    }

    /// Default launch-form agent: claude when installed, else the first
    /// detected agent (or "none" when nothing is detected).
    fn default_agent(&self) -> usize {
        self.agents.iter().position(|a| a == "claude").unwrap_or(0)
    }

    /// Queue the selected entry's preview for the worker thread. Called from
    /// the event loop only when input is idle (debounce for free).
    pub fn request_preview(&mut self, w: u16, h: u16) {
        let Some(entry) = self.selected_entry() else {
            return;
        };
        let key = entry.preview_key();
        if self.preview.contains_key(&key) || self.requested.contains(&key) {
            return;
        }
        let entry = entry.clone();
        self.requested.insert(key.clone());
        let _ = self
            .preview_tx
            .send((self.preview_generation, key, entry, w, h));
    }

    /// Pull any finished previews into the cache (non-blocking).
    pub fn drain_previews(&mut self) {
        while let Ok((generation, key, text)) = self.preview_rx.try_recv() {
            if generation == self.preview_generation {
                self.preview.insert(key, text);
            }
        }
    }

    fn open_new_cockpit(&mut self) {
        let Some(entry) = self.selected_entry() else {
            self.status = Some(Status::info("no local project selected"));
            return;
        };
        let workspace = entry.workspace_id().map(String::from);
        let Some(dir) = entry.launch_dir().cloned() else {
            self.status = Some(Status::info("no local project selected"));
            return;
        };
        self.open_launch_form(dir, workspace);
    }

    /// Open the launch form immediately and fetch its checkout candidates on
    /// a one-off worker thread; `drain_candidates` fills them in.
    fn open_launch_form(&mut self, dir: PathBuf, workspace: Option<String>) {
        self.searching = false;
        let (tx, rx) = mpsc::channel();
        self.candidates_rx = Some(rx);
        let d = dir.clone();
        std::thread::spawn(move || {
            let _ = tx.send((d.clone(), ext::worktree_candidates(&d)));
        });
        self.mode = Mode::Launch(LaunchForm::new(dir, workspace, self.default_agent()));
    }

    /// Deliver finished candidate loads to the launch form (non-blocking).
    /// Results for a form that was closed or reopened on another dir are
    /// dropped.
    pub fn drain_candidates(&mut self) {
        let Some(rx) = &self.candidates_rx else {
            return;
        };
        while let Ok((dir, candidates)) = rx.try_recv() {
            if let Mode::Launch(form) = &mut self.mode
                && form.dir == dir
                && form.candidates_loading
            {
                form.candidates = candidates;
                form.candidates_loading = false;
            }
        }
    }

    /// Add discovered sessions without blocking input. Newest sessions stay
    /// first even though agent stores are scanned independently.
    pub fn drain_sessions(&mut self) {
        let Some(rx) = &self.sessions_rx else {
            return;
        };
        let selected = self.selected_entry().map(Entry::cache_key);
        let mut sessions = Vec::new();
        for update in rx.try_iter() {
            match update {
                SessionUpdate::Session(session) => sessions.push(session),
                SessionUpdate::Done => self.sessions_loading = false,
            }
        }
        if sessions.is_empty() {
            return;
        }
        self.entries
            .extend(sessions.into_iter().map(|session| Entry {
                label: session.title.clone(),
                kind: EntryKind::Session(session),
            }));
        self.entries.sort_by_key(|entry| match &entry.kind {
            EntryKind::Session(session) => std::cmp::Reverse(session.updated),
            _ => std::cmp::Reverse(0),
        });
        self.apply_filter();
        if let Some(selected) = selected
            && let Some(position) = self
                .filtered
                .iter()
                .position(|index| self.entries[*index].cache_key() == selected)
        {
            self.selected = position;
        }
    }

    /// Sort once per frame, regardless of how many repositories finished.
    pub fn drain_cleanup(&mut self) {
        let Some(rx) = &self.cleanup_rx else {
            return;
        };
        let mut worktrees = Vec::new();
        for update in rx.try_iter() {
            match update {
                CleanupUpdate::Batch(batch) => worktrees.extend(batch),
                CleanupUpdate::Done(failures) => {
                    self.cleanup_loading = false;
                    if failures > 0 {
                        let warning = format!("repository scans failed: {failures}");
                        self.status = Some(Status::err(match self.status.take() {
                            Some(status) => format!("{} · {warning}", status.msg),
                            None => warning,
                        }));
                    }
                }
            }
        }
        if worktrees.is_empty() {
            return;
        }
        let selected = self.selected_entry().map(Entry::cache_key);
        self.entries
            .extend(worktrees.into_iter().map(|worktree| Entry {
                label: format!("{}/{}", worktree.project, worktree.branch),
                kind: EntryKind::Cleanup {
                    path: worktree.path,
                    branch: worktree.branch,
                    state: worktree.state,
                    clean: worktree.clean,
                },
            }));
        self.entries.sort_by(|a, b| a.label.cmp(&b.label));
        self.apply_filter();
        if let Some(selected) = selected
            && let Some(position) = self
                .filtered
                .iter()
                .position(|index| self.entries[*index].cache_key() == selected)
        {
            self.selected = position;
        }
    }

    /// Execute the queued blocking operation (see [`Pending`]).
    pub fn run_pending(&mut self) {
        let Some(pending) = self.pending.take() else {
            return;
        };
        match pending {
            Pending::Reload => {
                self.reload();
                self.status = None;
            }
            Pending::Launch {
                dir,
                workspace,
                agent,
                branch,
                dangerous,
            } => match ext::launch_deck(
                &dir,
                workspace.as_deref(),
                agent.as_deref(),
                branch.trim(),
                dangerous,
            ) {
                Ok(()) => self.quit = true,
                Err(e) => self.status = Some(Status::err(e)),
            },
            Pending::Resume(session) => match ext::launch_session_deck(&session) {
                Ok(()) => self.quit = true,
                Err(e) => self.status = Some(Status::err(e)),
            },
            Pending::Delete(action) => {
                let status = match action {
                    DelAction::CloseWs(id) => match ext::close_workspace(&id) {
                        Ok(()) => Status::info("workspace closed"),
                        Err(error) => Status::err(error),
                    },
                    DelAction::CloseTab { workspace, id } => {
                        match ext::close_cockpit(&workspace, &id) {
                            Ok(()) => Status::info("tab closed"),
                            Err(error) => Status::err(error),
                        }
                    }
                    DelAction::RemoveMerged(target) => match ext::wt_remove(&target, false) {
                        Ok(()) => Status::info("removed merged worktree"),
                        Err(error) => Status::err(error.to_string()),
                    },
                    DelAction::ForceArmed(target) => match ext::wt_remove(&target, true) {
                        Ok(()) => Status::info(format!("force-removed worktree {}", target.branch)),
                        Err(error) => Status::err(error.to_string()),
                    },
                    DelAction::RemoveAll(targets) => {
                        let r = ext::wt_remove_clean(&targets);
                        let msg = format!(
                            "removed {} · skipped {} · failed {} · cleanup errors {}",
                            r.removed, r.skipped, r.failed, r.cleanup_failed
                        );
                        if r.failed > 0 || r.cleanup_failed > 0 {
                            Status::err(msg)
                        } else {
                            Status::info(msg)
                        }
                    }
                    // Never queued: 'f' re-arms the modal instead.
                    DelAction::OfferForce(..) => return,
                };
                self.reload();
                self.status = Some(status);
            }
        }
    }

    fn hit_target_at(&self, column: u16, row: u16) -> Option<HitTarget> {
        self.hit_regions
            .iter()
            .rev()
            .find(|region| region.contains(column, row))
            .map(|region| region.target.clone())
    }

    pub fn clear_hit_regions(&mut self) {
        self.hit_regions.clear();
        self.hovered = None;
    }

    /// Mouse behavior follows Herdr's navigator: pointer movement highlights
    /// rows, a single left-button press activates, and wheel events move by
    /// three rows.
    pub fn handle_mouse(&mut self, mouse: MouseEvent) {
        let target = self.hit_target_at(mouse.column, mouse.row);
        match mouse.kind {
            MouseEventKind::Moved => {
                self.hovered.clone_from(&target);
                match target {
                    Some(HitTarget::Result(index)) if index < self.filtered.len() => {
                        self.selected = index;
                    }
                    Some(HitTarget::LaunchCandidate(index)) => {
                        if let Mode::Launch(form) = &mut self.mode {
                            form.field = 2;
                            form.candidate_selected = Some(index);
                        }
                    }
                    _ => {}
                }
            }
            MouseEventKind::ScrollUp => self.mouse_scroll(target.as_ref(), -3),
            MouseEventKind::ScrollDown => self.mouse_scroll(target.as_ref(), 3),
            MouseEventKind::Down(MouseButton::Left) => {
                self.status = None;
                self.activate_hit_target(target);
            }
            _ => {}
        }
    }

    fn mouse_scroll(&mut self, target: Option<&HitTarget>, delta: isize) {
        match target {
            Some(HitTarget::Results | HitTarget::Result(_)) if matches!(self.mode, Mode::List) => {
                let last = self.filtered.len().saturating_sub(1);
                self.selected = self.selected.saturating_add_signed(delta).min(last);
            }
            Some(HitTarget::LaunchCandidates | HitTarget::LaunchCandidate(_)) => {
                if let Mode::Launch(form) = &mut self.mode {
                    for _ in 0..delta.unsigned_abs() {
                        form.move_candidate(delta.signum());
                    }
                }
            }
            _ => {}
        }
    }

    fn activate_hit_target(&mut self, target: Option<HitTarget>) {
        match target {
            Some(HitTarget::Search) if matches!(self.mode, Mode::List) => {
                self.searching = true;
                self.selected = 0;
            }
            Some(HitTarget::Results) if matches!(self.mode, Mode::List) => self.searching = false,
            Some(HitTarget::LaunchCandidates) => {}
            Some(HitTarget::Result(index)) if matches!(self.mode, Mode::List) => {
                if index < self.filtered.len() {
                    self.searching = false;
                    self.selected = index;
                    self.open_selected();
                }
            }
            Some(HitTarget::Source(source)) => self.switch_source(source),
            Some(HitTarget::CycleAgent) if self.source == Source::Sessions => {
                self.cycle_session_agent(1)
            }
            Some(HitTarget::NewCockpit) => self.open_new_cockpit(),
            Some(HitTarget::RenameTab) => self.rename_tab(),
            Some(HitTarget::NewPath) => {
                self.searching = false;
                self.mode = Mode::NewPath { input: "~/".into() };
            }
            Some(HitTarget::Delete) => self.delete_selected(),
            Some(HitTarget::RemoveAll) => self.confirm_remove_all(),
            Some(HitTarget::Reload) => self.queue_reload(),
            Some(HitTarget::Help) => {
                self.searching = false;
                self.mode = Mode::Help;
            }
            Some(HitTarget::Quit) => self.quit = true,
            Some(HitTarget::LaunchSameCheckout) => {
                if let Mode::Launch(form) = &mut self.mode {
                    form.set_target(LaunchTarget::SameCheckout);
                }
            }
            Some(HitTarget::LaunchWorktree) => {
                if let Mode::Launch(form) = &mut self.mode {
                    form.set_target(LaunchTarget::Worktree);
                }
            }
            Some(HitTarget::LaunchAgent(index)) => {
                if let Mode::Launch(form) = &mut self.mode
                    && index <= self.agents.len()
                {
                    form.agent = index;
                    form.field = 1;
                }
            }
            Some(HitTarget::LaunchCheckout) => {
                if let Mode::Launch(form) = &mut self.mode {
                    form.field = 2;
                    form.candidate_selected = None;
                }
            }
            Some(HitTarget::LaunchCandidate(index)) => {
                if let Mode::Launch(form) = &mut self.mode {
                    form.field = 2;
                    form.candidate_selected = Some(index);
                    form.accept_candidate();
                }
            }
            Some(HitTarget::ToggleDangerous) => {
                if let Mode::Launch(form) = &mut self.mode
                    && self
                        .agents
                        .get(form.agent)
                        .is_some_and(|agent| ext::dangerous_toggleable(agent))
                {
                    form.field = 3;
                    form.dangerous = !form.dangerous;
                }
            }
            Some(HitTarget::Submit) => self.submit_form(),
            Some(HitTarget::Confirm) => self.activate_confirmation(),
            Some(HitTarget::Cancel) => self.mode = Mode::List,
            Some(HitTarget::ModalSurface) => {}
            None if !matches!(self.mode, Mode::List) => self.mode = Mode::List,
            _ => {}
        }
    }

    fn switch_source(&mut self, source: Source) {
        if self.source == source {
            return;
        }
        self.source = source;
        self.session_agent = None;
        self.filter.clear();
        self.searching = false;
        self.selected = 0;
        self.status = Some(Status::info(match source {
            Source::Projects => "loading projects…",
            Source::Sessions => "loading sessions…",
            Source::Cleanup => "scanning repositories for cleanup…",
        }));
        self.pending = Some(Pending::Reload);
    }

    fn cycle_source(&mut self, delta: isize) {
        let sources = [Source::Projects, Source::Sessions, Source::Cleanup];
        let current = sources
            .iter()
            .position(|source| *source == self.source)
            .unwrap_or(0);
        self.switch_source(
            sources[(current as isize + delta).rem_euclid(sources.len() as isize) as usize],
        );
    }

    fn move_selection(&mut self, delta: isize) {
        let last = self.filtered.len().saturating_sub(1);
        self.selected = self.selected.saturating_add_signed(delta).min(last);
    }

    fn queue_reload(&mut self) {
        self.status = Some(Status::info("reloading…"));
        self.pending = Some(Pending::Reload);
    }

    pub fn handle_key(&mut self, key: KeyEvent) {
        self.status = None;
        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            self.quit = true;
            return;
        }
        match self.mode {
            Mode::List => self.key_list(key),
            Mode::Launch(_) => self.key_launch(key),
            Mode::NewPath { .. } | Mode::RenameTab { .. } => self.key_input(key),
            Mode::ConfirmDelete { .. } => self.key_confirm_delete(key),
            Mode::Help => self.mode = Mode::List,
        }
    }

    fn key_list(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if key.code == KeyCode::Char('x') && ctrl {
            match self.source {
                Source::Projects => self.delete_selected(),
                Source::Cleanup => self.confirm_remove_all(),
                Source::Sessions => return,
            }
            return;
        }
        if self.searching {
            self.key_search(key);
            return;
        }
        match key.code {
            KeyCode::Esc => {
                if self.filter.is_empty() {
                    self.quit = true;
                } else {
                    self.filter.clear();
                    self.apply_filter();
                }
            }
            KeyCode::Char('q') if !ctrl => self.quit = true,
            KeyCode::Up | KeyCode::Char('k') if !ctrl => self.move_selection(-1),
            KeyCode::Down | KeyCode::Char('j') if !ctrl => self.move_selection(1),
            KeyCode::Char('k') if ctrl => self.fold_workspace(false),
            KeyCode::Char('j') if ctrl => self.fold_workspace(true),
            KeyCode::PageUp => self.move_selection(-10),
            KeyCode::PageDown => self.move_selection(10),
            KeyCode::Home | KeyCode::Char('g') if !ctrl => self.selected = 0,
            KeyCode::End | KeyCode::Char('G') if !ctrl => {
                self.selected = self.filtered.len().saturating_sub(1)
            }
            KeyCode::Char('h') if !ctrl => self.cycle_source(-1),
            KeyCode::Char('l') if !ctrl => self.cycle_source(1),
            KeyCode::Char('1') if !ctrl => self.switch_source(Source::Projects),
            KeyCode::Char('2') if !ctrl => self.switch_source(Source::Sessions),
            KeyCode::Char('3') if !ctrl => self.switch_source(Source::Cleanup),
            KeyCode::Char('/') if !ctrl => {
                self.searching = true;
                self.selected = 0;
            }
            KeyCode::Enter => self.open_selected(),
            KeyCode::Char('s') if ctrl => {
                let source = match self.source {
                    Source::Sessions => Source::Projects,
                    Source::Projects | Source::Cleanup => Source::Sessions,
                };
                self.switch_source(source);
            }
            KeyCode::Char('g') if ctrl => {
                let source = if self.source == Source::Cleanup {
                    Source::Projects
                } else {
                    Source::Cleanup
                };
                self.switch_source(source);
            }
            KeyCode::Tab if self.source == Source::Sessions => self.cycle_session_agent(1),
            KeyCode::BackTab if self.source == Source::Sessions => self.cycle_session_agent(-1),
            KeyCode::Char('o') if ctrl => self.open_new_cockpit(),
            KeyCode::Char('n') if ctrl => self.mode = Mode::NewPath { input: "~/".into() },
            KeyCode::Char('d') if ctrl && self.source == Source::Cleanup => self.delete_selected(),
            KeyCode::Char('r') if ctrl => self.queue_reload(),
            KeyCode::Char('r') => self.rename_tab(),
            KeyCode::Char('?') if !ctrl => self.mode = Mode::Help,
            _ => {}
        }
    }

    fn fold_workspace(&mut self, expand: bool) {
        let Some(id) = self
            .selected_entry()
            .and_then(Entry::workspace_id)
            .map(String::from)
        else {
            self.move_selection(if expand { 1 } else { -1 });
            return;
        };
        if expand {
            self.expanded.insert(id);
        } else {
            self.expanded.remove(&id);
            while matches!(
                self.selected_entry().map(|e| &e.kind),
                Some(EntryKind::Tab { .. })
            ) {
                self.selected -= 1;
            }
        }
        self.apply_filter();
    }

    fn key_search(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => self.searching = false,
            KeyCode::Up => self.move_selection(-1),
            KeyCode::Down => self.move_selection(1),
            KeyCode::Char('k') if ctrl => self.move_selection(-1),
            KeyCode::Char('j') if ctrl => self.move_selection(1),
            KeyCode::Home => self.selected = 0,
            KeyCode::End => self.selected = self.filtered.len().saturating_sub(1),
            KeyCode::Enter => {
                self.searching = false;
                self.open_selected();
            }
            KeyCode::Backspace => {
                self.filter.pop();
                self.selected = 0;
                self.apply_filter();
            }
            KeyCode::Char('u') if ctrl => {
                self.filter.clear();
                self.selected = 0;
                self.apply_filter();
            }
            KeyCode::Char(c) if !ctrl => {
                self.filter.push(c);
                self.selected = 0;
                self.apply_filter();
            }
            _ => {}
        }
    }

    fn open_selected(&mut self) {
        let Some(entry) = self.selected_entry() else {
            return;
        };
        match &entry.kind {
            EntryKind::Workspace { id, .. } | EntryKind::Tab { workspace: id, .. } => match entry
                .target_tab()
                .map_or_else(|| ext::focus_workspace(id), ext::focus_tab)
            {
                Ok(()) => self.quit = true,
                Err(error) => self.status = Some(Status::err(error)),
            },
            EntryKind::Remote(host) => match ext::open_remote(host) {
                Ok(()) => self.quit = true,
                Err(error) => self.status = Some(Status::err(error)),
            },
            EntryKind::Worktree(p) | EntryKind::Cleanup { path: p, .. } | EntryKind::Dir(p) => {
                self.open_launch_form(p.clone(), None);
            }
            EntryKind::Session(session) => {
                let session = session.clone();
                self.pending = Some(Pending::Resume(session));
                self.status = Some(Status::info("resuming session…"));
            }
        }
    }

    fn cycle_session_agent(&mut self, delta: isize) {
        let order = [SessionAgent::Claude, SessionAgent::Codex, SessionAgent::Pi];
        let available: Vec<Option<SessionAgent>> = std::iter::once(None)
            .chain(
                order
                    .into_iter()
                    .filter(|agent| {
                        self.entries
                            .iter()
                            .any(|e| matches!(&e.kind, EntryKind::Session(s) if s.agent == *agent))
                    })
                    .map(Some),
            )
            .collect();
        let current = available
            .iter()
            .position(|agent| *agent == self.session_agent)
            .unwrap_or(0) as isize;
        let next = (current + delta).rem_euclid(available.len() as isize) as usize;
        self.session_agent = available[next];
        self.selected = 0;
        self.apply_filter();
    }

    fn delete_selected(&mut self) {
        let Some(entry) = self.selected_entry() else {
            return;
        };
        match &entry.kind {
            EntryKind::Workspace { id, .. } => {
                self.mode = Mode::ConfirmDelete {
                    msg: format!("close workspace {} and all its tabs?", entry.label),
                    action: DelAction::CloseWs(id.clone()),
                };
            }
            EntryKind::Tab {
                workspace,
                id,
                number,
                ..
            } => {
                self.mode = Mode::ConfirmDelete {
                    msg: format!("close tab {number} · {}?", entry.label),
                    action: DelAction::CloseTab {
                        workspace: workspace.clone(),
                        id: id.clone(),
                    },
                };
            }
            EntryKind::Cleanup {
                path,
                branch,
                state,
                clean,
            } => {
                let integrated = matches!(state.as_str(), "integrated" | "empty");
                let target = ext::WorktreeRemoval {
                    path: path.clone(),
                    branch: branch.clone(),
                };
                self.mode = if integrated && *clean {
                    Mode::ConfirmDelete {
                        msg: format!("remove clean integrated worktree {}?", entry.label),
                        action: DelAction::RemoveMerged(target),
                    }
                } else {
                    let label = &entry.label;
                    let reason = match (integrated, *clean) {
                        (true, false) => format!("{label} has uncommitted changes."),
                        (false, true) => format!("{label} is not merged (state: {state})."),
                        (false, false) => format!(
                            "{label} is not merged (state: {state}) and has uncommitted changes."
                        ),
                        (true, true) => unreachable!(),
                    };
                    Mode::ConfirmDelete {
                        msg: reason,
                        action: DelAction::OfferForce(target, label.clone()),
                    }
                };
            }
            EntryKind::Worktree(_)
            | EntryKind::Dir(_)
            | EntryKind::Remote(_)
            | EntryKind::Session(_) => {
                self.status = Some(Status::info("not a cockpit; nothing to close"));
            }
        }
    }

    fn confirm_remove_all(&mut self) {
        let mut targets = Vec::new();
        let mut projects = HashSet::new();
        let mut ineligible = 0;
        for &index in &self.filtered {
            let entry = &self.entries[index];
            if let EntryKind::Cleanup {
                path,
                branch,
                state,
                clean,
            } = &entry.kind
            {
                if *clean && matches!(state.as_str(), "integrated" | "empty") {
                    targets.push(ext::WorktreeRemoval {
                        path: path.clone(),
                        branch: branch.clone(),
                    });
                    projects.insert(entry.label.split('/').next().unwrap_or(""));
                } else {
                    ineligible += 1;
                }
            }
        }
        if targets.is_empty() {
            self.status = Some(Status::info(if ineligible == 0 {
                "no worktrees in this view".into()
            } else {
                format!(
                    "no safely removable worktrees; {ineligible} need individual force confirmation"
                )
            }));
            return;
        }
        let skipped = if ineligible == 0 {
            String::new()
        } else {
            format!("; {ineligible} not eligible will be skipped")
        };
        self.mode = Mode::ConfirmDelete {
            msg: format!(
                "remove {} clean integrated worktrees across {} projects{skipped}?",
                targets.len(),
                projects.len()
            ),
            action: DelAction::RemoveAll(targets),
        };
    }

    fn key_confirm_delete(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Esc => self.mode = Mode::List,
            KeyCode::Char('f')
                if matches!(
                    self.mode,
                    Mode::ConfirmDelete {
                        action: DelAction::OfferForce(..),
                        ..
                    }
                ) =>
            {
                self.activate_confirmation()
            }
            KeyCode::Char('y')
                if !matches!(
                    self.mode,
                    Mode::ConfirmDelete {
                        action: DelAction::OfferForce(..),
                        ..
                    }
                ) =>
            {
                self.activate_confirmation()
            }
            _ => {}
        }
    }

    fn activate_confirmation(&mut self) {
        let Mode::ConfirmDelete { action, .. } = std::mem::replace(&mut self.mode, Mode::List)
        else {
            return;
        };
        match action {
            DelAction::OfferForce(target, label) => {
                self.mode = Mode::ConfirmDelete {
                    msg: format!("force-remove {label}? deletes uncommitted work AND the branch"),
                    action: DelAction::ForceArmed(target),
                };
            }
            action @ (DelAction::CloseWs(_)
            | DelAction::CloseTab { .. }
            | DelAction::RemoveMerged(_)
            | DelAction::RemoveAll(_)
            | DelAction::ForceArmed(..)) => {
                self.status = Some(Status::info(match &action {
                    DelAction::CloseWs(_) => "closing workspace…",
                    DelAction::CloseTab { .. } => "closing tab…",
                    DelAction::RemoveAll(_) => "removing clean worktrees…",
                    _ => "removing worktree…",
                }));
                self.pending = Some(Pending::Delete(action));
            }
        }
    }

    fn key_launch(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let n_agents = self.agents.len() + 1; // + "none"
        let agents = &self.agents;
        let Mode::Launch(form) = &mut self.mode else {
            return;
        };
        let dangerous_toggleable = agents
            .get(form.agent)
            .is_some_and(|agent| ext::dangerous_toggleable(agent));
        match key.code {
            KeyCode::Esc => self.mode = Mode::List,
            KeyCode::Tab => form.move_field(1),
            KeyCode::BackTab => form.move_field(-1),
            KeyCode::Down if form.field == 2 => form.move_candidate(1),
            KeyCode::Up if form.field == 2 => form.move_candidate(-1),
            KeyCode::Char('j') if ctrl && form.field == 2 => form.move_candidate(1),
            KeyCode::Char('k') if ctrl && form.field == 2 => form.move_candidate(-1),
            KeyCode::Down | KeyCode::Char('j') if form.field != 2 => form.move_field(1),
            KeyCode::Up | KeyCode::Char('k') if form.field != 2 => form.move_field(-1),
            KeyCode::Enter => {
                if form.field == 2 && form.accept_candidate() {
                    return;
                }
                self.submit_launch();
            }
            KeyCode::Left | KeyCode::Char('h') if form.field == 0 => {
                form.set_target(LaunchTarget::SameCheckout)
            }
            KeyCode::Right | KeyCode::Char('l') if form.field == 0 => {
                form.set_target(LaunchTarget::Worktree)
            }
            KeyCode::Char(' ') if form.field == 0 => form.set_target(match form.target {
                LaunchTarget::SameCheckout => LaunchTarget::Worktree,
                LaunchTarget::Worktree => LaunchTarget::SameCheckout,
            }),
            KeyCode::Left | KeyCode::Char('h') if form.field == 1 => {
                form.agent = (form.agent + n_agents - 1) % n_agents
            }
            KeyCode::Right | KeyCode::Char('l') | KeyCode::Char(' ') if form.field == 1 => {
                form.agent = (form.agent + 1) % n_agents
            }
            KeyCode::Left | KeyCode::Char('h') if form.field == 3 && dangerous_toggleable => {
                form.dangerous = false
            }
            KeyCode::Right | KeyCode::Char('l') if form.field == 3 && dangerous_toggleable => {
                form.dangerous = true
            }
            KeyCode::Char(' ') if form.field == 3 && dangerous_toggleable => {
                form.dangerous = !form.dangerous
            }
            KeyCode::Backspace if form.field == 2 => {
                form.branch.pop();
                form.candidate_selected = None;
            }
            KeyCode::Char(c) if form.field == 2 && !ctrl => {
                form.branch.push(c);
                form.candidate_selected = None;
            }
            _ => {}
        }
    }

    fn submit_form(&mut self) {
        match self.mode {
            Mode::Launch(_) => self.submit_launch(),
            Mode::NewPath { .. } => self.submit_new_path(),
            Mode::RenameTab { .. } => self.submit_rename(),
            _ => {}
        }
    }

    fn submit_launch(&mut self) {
        let Mode::Launch(form) = &self.mode else {
            return;
        };
        let (branch, workspace) = match form.target {
            LaunchTarget::SameCheckout => (String::new(), form.workspace.clone()),
            LaunchTarget::Worktree if form.branch.trim().is_empty() => {
                self.status = Some(Status::info("choose or enter a worktree"));
                return;
            }
            LaunchTarget::Worktree => (form.branch.clone(), None),
        };
        let msg = if branch.is_empty() {
            "building new cockpit…"
        } else {
            "resolving worktree, running hooks…"
        };
        self.pending = Some(Pending::Launch {
            dir: form.dir.clone(),
            workspace,
            agent: self.agents.get(form.agent).cloned(),
            branch,
            dangerous: form.dangerous,
        });
        self.status = Some(Status::info(msg));
    }

    fn rename_tab(&mut self) {
        if let Some(Entry {
            label,
            kind: EntryKind::Tab { id, .. },
        }) = self.selected_entry()
        {
            self.mode = Mode::RenameTab {
                id: id.clone(),
                input: label.clone(),
            };
            self.searching = false;
        }
    }

    fn submit_rename(&mut self) {
        let Mode::RenameTab { id, input } = &self.mode else {
            return;
        };
        let name = input.trim();
        if name.is_empty() {
            self.status = Some(Status::err("enter a tab name"));
            return;
        }
        if let Err(error) = ext::rename_tab(id, name) {
            self.status = Some(Status::err(error));
            return;
        }
        // Discard any snapshot taken before the rename.
        self.workspace_status_rx = None;
        if let Some(tab) = self
            .entries
            .iter_mut()
            .find(|e| matches!(&e.kind, EntryKind::Tab { id: tab, .. } if tab == id))
        {
            tab.label = name.into();
        }
        self.mode = Mode::List;
    }

    fn key_input(&mut self, key: KeyEvent) {
        let (Mode::NewPath { input } | Mode::RenameTab { input, .. }) = &mut self.mode else {
            return;
        };
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => self.mode = Mode::List,
            KeyCode::Backspace => {
                input.pop();
            }
            KeyCode::Char('u') if ctrl => input.clear(),
            KeyCode::Char(c) if !ctrl => input.push(c),
            KeyCode::Enter => self.submit_form(),
            _ => {}
        }
    }

    fn submit_new_path(&mut self) {
        let Mode::NewPath { input } = &self.mode else {
            return;
        };
        let raw = input.trim().to_string();
        if raw.is_empty() {
            self.mode = Mode::List;
            return;
        }
        let mut path = ext::expand_tilde(&raw);
        if !path.starts_with('/') {
            path = format!("{}/{path}", ext::home());
        }
        match std::fs::create_dir_all(&path) {
            Ok(()) => self.open_launch_form(PathBuf::from(path), None),
            Err(error) => {
                self.status = Some(Status::err(format!("mkdir failed: {error}")));
                self.mode = Mode::List;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_app() -> App {
        let (preview_tx, _preview_requests) = mpsc::channel();
        let (_preview_results_tx, preview_rx) = mpsc::channel();
        App {
            entries: vec![],
            expanded: HashSet::new(),
            filter: String::new(),
            searching: false,
            filtered: vec![],
            selected: 0,
            mode: Mode::List,
            preview: HashMap::new(),
            agents: vec!["claude".into(), "codex".into()],
            source: Source::Projects,
            session_agent: None,
            status: None,
            pending: None,
            quit: false,
            palette: crate::theme::Palette::terminal(),
            hit_regions: vec![],
            hovered: None,
            workspace_status_rx: None,
            last_workspace_poll: Instant::now(),
            preview_tx,
            preview_rx,
            requested: HashSet::new(),
            candidates_rx: None,
            sessions_rx: None,
            sessions_loading: false,
            cleanup_rx: None,
            cleanup_loading: false,
            preview_generation: 0,
            session_cache: Arc::default(),
        }
    }

    fn mouse(kind: MouseEventKind, column: u16, row: u16) -> MouseEvent {
        MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        }
    }

    fn launch_form(branches: &[&str]) -> LaunchForm {
        LaunchForm {
            dir: PathBuf::from("/repo"),
            workspace: None,
            target: LaunchTarget::Worktree,
            agent: 0,
            branch: String::new(),
            candidates: branches
                .iter()
                .map(|branch| ext::WorktreeCandidate {
                    branch: (*branch).into(),
                    path: PathBuf::from(format!("/repo.wt/{branch}")),
                    current: false,
                })
                .collect(),
            candidates_loading: false,
            candidate_selected: None,
            dangerous: true,
            field: 2,
        }
    }

    #[test]
    fn checkout_candidates_filter_and_accept_without_blocking_free_form_input() {
        let mut form = launch_form(&["main", "feature/picker", "fix-preview"]);
        form.branch = "pick".into();
        assert_eq!(form.matching_candidates(), vec![1]);
        assert!(!form.accept_candidate());

        form.move_candidate(1);
        assert!(form.accept_candidate());
        assert_eq!(form.branch, "feature/picker");
        assert_eq!(form.candidate_selected, None);
    }

    #[test]
    fn create_hint_only_for_free_form_input_without_exact_match() {
        let mut form = launch_form(&["main", "feature/picker"]);
        assert_eq!(form.pending_create(), None); // empty input

        form.branch = "pick".into(); // fuzzy match exists, but Enter creates
        assert_eq!(form.pending_create(), Some("pick"));

        form.move_candidate(1); // highlighted candidate: Enter accepts it
        assert_eq!(form.pending_create(), None);
        form.candidate_selected = None;

        form.branch = "feature/picker".into(); // exact worktree: opens it
        assert_eq!(form.pending_create(), None);

        for shortcut in ["^", "-", "@", "pr:12"] {
            form.branch = shortcut.into(); // worktrunk resolves these
            assert_eq!(form.pending_create(), None, "{shortcut}");
        }

        form.branch = "  spaced  ".into();
        assert_eq!(form.pending_create(), Some("spaced"));

        // While candidates are still loading, an exact match may be on its
        // way, so no create hint.
        form.candidates_loading = true;
        assert_eq!(form.pending_create(), None);
    }

    #[test]
    fn checkout_candidate_navigation_wraps() {
        let mut form = launch_form(&["main", "feature/picker"]);
        form.move_candidate(-1);
        assert_eq!(form.candidate_selected, Some(1));
        form.move_candidate(1);
        assert_eq!(form.candidate_selected, Some(0));
    }

    #[test]
    fn launch_fields_skip_the_hidden_worktree_input() {
        let mut form = launch_form(&["main"]);
        form.set_target(LaunchTarget::SameCheckout);
        form.move_field(1);
        assert_eq!(form.field, 1);
        form.move_field(1);
        assert_eq!(form.field, 3);
        form.move_field(1);
        assert_eq!(form.field, 4);
        form.move_field(1);
        assert_eq!(form.field, 0);
        form.move_field(-1);
        assert_eq!(form.field, 4);

        form.set_target(LaunchTarget::Worktree);
        form.move_field(1);
        form.move_field(1);
        assert_eq!(form.field, 2);
    }

    #[test]
    fn launch_target_controls_checkout_handoff() {
        let mut app = test_app();
        let mut form = launch_form(&["main", "feature/picker"]);
        form.target = LaunchTarget::SameCheckout;
        form.branch = "stale-branch".into();
        app.mode = Mode::Launch(form);
        app.submit_launch();
        assert!(matches!(
            app.pending,
            Some(Pending::Launch { ref branch, .. }) if branch.is_empty()
        ));

        app.pending = None;
        let mut form = launch_form(&["main"]);
        form.branch.clear();
        app.mode = Mode::Launch(form);
        app.submit_launch();
        assert!(app.pending.is_none());
        assert_eq!(
            app.status.as_ref().map(|status| status.msg.as_str()),
            Some("choose or enter a worktree")
        );
        assert!(matches!(app.mode, Mode::Launch(_)));

        let mut form = launch_form(&["main"]);
        form.branch = "feature/new-cockpit".into();
        app.mode = Mode::Launch(form);
        app.submit_launch();
        assert!(matches!(
            app.pending,
            Some(Pending::Launch { ref branch, .. }) if branch == "feature/new-cockpit"
        ));
    }

    #[test]
    fn failed_launch_stays_open_for_correction() {
        let mut app = test_app();
        let dir = std::env::temp_dir().join(format!(
            "herdr-deck-non-git-{}-{}",
            std::process::id(),
            std::thread::current().name().unwrap_or("test")
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let mut form = launch_form(&[]);
        form.dir.clone_from(&dir);
        form.branch = "topic".into();
        app.mode = Mode::Launch(form);
        app.pending = Some(Pending::Launch {
            dir: dir.clone(),
            workspace: None,
            agent: None,
            branch: "topic".into(),
            dangerous: false,
        });

        app.run_pending();

        assert!(matches!(app.mode, Mode::Launch(_)));
        assert_eq!(
            app.status.as_ref().map(|status| status.msg.as_str()),
            Some("not a git repository (branch given)")
        );
        std::fs::remove_dir(dir).unwrap();
    }

    fn workspace(id: &str, label: &str, status: &str) -> ext::Ws {
        let mut w = ext::Ws::default();
        w.id = id.into();
        w.label = label.into();
        w.status = status.into();
        w.cwd = Some(label.into());
        w
    }

    #[test]
    fn workspace_status_changes_without_losing_selection_or_preview() {
        let mut app = test_app();
        let main = || workspace("a", "proj/main", "idle");
        let feature = |status| workspace("b", "proj/feature", status);
        app.filter = "proj".into();
        app.apply_workspace_statuses(vec![main(), feature("idle")]);
        app.preview.insert("w:a".into(), Text::raw("preview"));

        app.apply_workspace_statuses(vec![feature("working"), main()]);
        assert_eq!(app.entries[app.filtered[0]].label, "proj/feature");
        assert_eq!(app.selected_entry().unwrap().label, "proj/main");
        assert!(
            matches!(&app.entries[0].kind, EntryKind::Workspace { status, .. } if status == "working")
        );

        app.apply_workspace_statuses(vec![feature("done"), main()]);
        assert_eq!(app.entries[app.filtered[0]].label, "proj/feature");
        assert!(
            matches!(&app.entries[0].kind, EntryKind::Workspace { status, .. } if status == "done")
        );
        let selected = app.selected_entry().unwrap();
        assert_eq!(selected.label, "proj/main");
        assert_eq!(
            selected.launch_dir().unwrap().as_path(),
            std::path::Path::new("proj/main")
        );
        assert!(app.preview.contains_key("w:a"));
    }

    fn project() -> ext::Ws {
        let mut w = workspace("workspace-1", "project/main", "working");
        w.cwd = Some("/repo".into());
        w.tabs = vec![
            ext::Tab {
                id: "first".into(),
                label: "design".into(),
                number: 1,
                status: "idle".into(),
                cwd: Some("/repo/design".into()),
            },
            ext::Tab {
                id: "second".into(),
                label: "review".into(),
                number: 3,
                status: "working".into(),
                cwd: None,
            },
        ];
        w
    }

    #[test]
    fn tabs_fold_under_their_parent_and_follow_it_through_refresh() {
        let mut app = test_app();
        app.filter = "proj".into();
        app.apply_workspace_statuses(vec![project()]);
        assert_eq!(app.filtered.len(), 1);
        assert_eq!(app.selected_entry().unwrap().target_tab(), Some("second"));
        app.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::CONTROL));
        assert_eq!(app.filtered.len(), 3);
        app.handle_key(KeyCode::Char('j').into());
        assert_eq!(app.selected_entry().unwrap().label, "design");
        assert_eq!(app.selected_entry().unwrap().target_tab(), Some("first"));
        app.handle_key(KeyCode::Char('j').into());
        let mut updated = project();
        updated.tabs[0].status = "done".into();
        updated.tabs[1].label = "renamed".into();
        app.apply_workspace_statuses(vec![workspace("b", "proj/other", "blocked"), updated]);
        assert_eq!(app.selected_entry().unwrap().label, "renamed");
        app.handle_key(KeyCode::Char('k').into());
        assert_eq!(app.selected_entry().unwrap().label, "design");
        app.handle_key(KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL));
        assert_eq!(app.filtered.len(), 2);
        assert_eq!(app.selected_entry().unwrap().label, "project/main");
        assert_eq!(app.selected_entry().unwrap().target_tab(), Some("first"));
    }

    #[test]
    fn workspace_preserves_focus_without_done_or_working_tabs() {
        for status in ["idle", "blocked", "unknown"] {
            let mut w = project();
            w.tabs[1].status = status.into();
            w.active_tab = Some(w.tabs[1].id.clone());
            let rows = App::workspace_rows(vec![w]);
            assert_eq!(rows[0].target_tab(), None);
            assert_eq!(rows[0].preview_key(), rows[2].preview_key());
        }
    }

    #[test]
    fn child_without_cwd_does_not_launch_in_a_sibling_checkout() {
        let mut app = test_app();
        app.apply_workspace_statuses(vec![project()]);
        app.fold_workspace(true);
        app.move_selection(2);
        assert_eq!(app.selected_entry().unwrap().label, "review");
        app.handle_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL));
        assert!(matches!(app.mode, Mode::List));
        assert!(app.pending.is_none());
        assert_eq!(app.status.unwrap().msg, "no local project selected");
    }

    #[test]
    fn child_actions_target_the_tab_and_launch_in_its_workspace() {
        let mut app = test_app();
        app.apply_workspace_statuses(vec![project()]);
        app.fold_workspace(true);
        app.move_selection(1);
        app.handle_key(KeyCode::Char('r').into());
        assert!(
            matches!(&app.mode, Mode::RenameTab { id, input } if id == "first" && input == "design")
        );
        app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        app.handle_key(KeyCode::Char('j').into());
        assert!(matches!(&app.mode, Mode::RenameTab { input, .. } if input == "j"));
        app.handle_key(KeyCode::Esc.into());
        app.handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL));
        assert!(
            matches!(&app.mode, Mode::ConfirmDelete { action: DelAction::CloseTab { id, .. }, .. } if id == "first")
        );
        app.handle_key(KeyCode::Esc.into());
        app.handle_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL));
        app.submit_launch();
        assert!(
            matches!(app.pending, Some(Pending::Launch { workspace: Some(id), dir, .. })
            if id == "workspace-1" && dir == std::path::Path::new("/repo/design"))
        );
    }

    #[test]
    fn new_cockpit_uses_the_selected_workspace_directory() {
        let mut app = test_app();
        app.apply_workspace_statuses(vec![project()]);

        app.open_new_cockpit();
        let Mode::Launch(form) = &app.mode else {
            panic!("new cockpit should open the launch form");
        };
        assert_eq!(form.dir, PathBuf::from("/repo"));
        assert_eq!(form.workspace.as_deref(), Some("workspace-1"));
        assert_eq!(form.target, LaunchTarget::SameCheckout);

        app.submit_launch();
        assert!(matches!(
            app.pending,
            Some(Pending::Launch {
                workspace: Some(ref id),
                ref branch,
                ..
            }) if id == "workspace-1" && branch.is_empty()
        ));
    }

    #[test]
    fn mouse_hover_and_wheel_follow_visible_result_rows() {
        let mut app = test_app();
        app.filtered = (0..6).collect();
        app.hit_regions = vec![
            HitRegion::new(Rect::new(0, 0, 20, 6), HitTarget::Results),
            HitRegion::new(Rect::new(0, 2, 20, 1), HitTarget::Result(2)),
        ];

        app.handle_mouse(mouse(MouseEventKind::Moved, 4, 2));
        assert_eq!(app.selected, 2);
        assert_eq!(app.hovered, Some(HitTarget::Result(2)));

        app.handle_mouse(mouse(MouseEventKind::ScrollDown, 4, 2));
        assert_eq!(app.selected, 5);
        app.handle_mouse(mouse(MouseEventKind::ScrollUp, 4, 2));
        assert_eq!(app.selected, 2);
    }

    #[test]
    fn clicking_launch_location_and_candidate_updates_the_form() {
        let mut app = test_app();
        let mut form = launch_form(&["main", "feature/picker"]);
        form.set_target(LaunchTarget::SameCheckout);
        app.mode = Mode::Launch(form);
        app.hit_regions = vec![HitRegion::new(
            Rect::new(3, 2, 20, 1),
            HitTarget::LaunchWorktree,
        )];
        app.handle_mouse(mouse(MouseEventKind::Down(MouseButton::Left), 4, 2));
        let Mode::Launch(form) = &app.mode else {
            panic!("launch form should remain open");
        };
        assert_eq!(form.target, LaunchTarget::Worktree);

        app.mode = Mode::Launch(launch_form(&["main", "feature/picker"]));
        app.hit_regions = vec![HitRegion::new(
            Rect::new(3, 3, 20, 1),
            HitTarget::LaunchCandidate(1),
        )];

        app.handle_mouse(mouse(MouseEventKind::Down(MouseButton::Left), 4, 3));
        let Mode::Launch(form) = &app.mode else {
            panic!("launch form should remain open");
        };
        assert_eq!(form.branch, "feature/picker");

        app.handle_mouse(mouse(MouseEventKind::Down(MouseButton::Left), 40, 20));
        assert!(matches!(app.mode, Mode::List));
    }

    #[test]
    fn confirmation_click_queues_the_existing_delete_action() {
        let mut app = test_app();
        app.mode = Mode::ConfirmDelete {
            msg: "close workspace?".into(),
            action: DelAction::CloseWs("workspace-1".into()),
        };
        app.hit_regions = vec![HitRegion::new(Rect::new(3, 3, 12, 1), HitTarget::Confirm)];

        app.handle_mouse(mouse(MouseEventKind::Down(MouseButton::Left), 4, 3));
        assert!(matches!(
            app.pending,
            Some(Pending::Delete(DelAction::CloseWs(_)))
        ));
        assert!(matches!(app.mode, Mode::List));
    }

    #[test]
    fn search_ranks_prefixes_before_other_tight_matches() {
        let mut app = test_app();
        app.entries = [
            "standalone-explanations",
            "dotfiles/main",
            "feature/linear-algebra",
            "Linear-algebra/main",
            "linear-algebra/ct",
        ]
        .into_iter()
        .map(|label| Entry {
            label: label.into(),
            kind: EntryKind::Dir(PathBuf::from(format!("/{label}"))),
        })
        .collect();
        app.filter = "lin".into();

        app.apply_filter();

        assert_eq!(app.filtered, vec![3, 4, 2, 0, 1]);
        assert_eq!(match_indices("a---ab", "ab"), Some(vec![4, 5]));
    }

    #[test]
    fn vim_navigation_and_search_input_do_not_conflict() {
        let mut app = test_app();
        app.entries = ["alpha", "juno", "zulu"]
            .into_iter()
            .map(|label| Entry {
                label: label.into(),
                kind: EntryKind::Dir(PathBuf::from(format!("/{label}"))),
            })
            .collect();
        app.apply_filter();

        app.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
        assert_eq!(app.selected, 1);
        app.handle_key(KeyEvent::new(KeyCode::Char('k'), KeyModifiers::NONE));
        assert_eq!(app.selected, 0);

        app.handle_key(KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
        assert!(app.searching);
        assert_eq!(app.filter, "j");
        assert_eq!(app.filtered, vec![1]);

        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(!app.searching);
        assert_eq!(app.filter, "j");
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(app.filter.is_empty());
        assert!(!app.quit);

        app.handle_key(KeyEvent::new(KeyCode::Char('l'), KeyModifiers::NONE));
        assert_eq!(app.source, Source::Sessions);
        assert!(matches!(app.pending, Some(Pending::Reload)));
    }

    #[test]
    fn invalidation_discards_in_flight_previews() {
        let mut app = test_app();
        let (tx, rx) = mpsc::channel();
        app.preview_rx = rx;
        let old = app.preview_generation;
        app.invalidate_previews();
        tx.send((app.preview_generation, "key".into(), Text::raw("fresh")))
            .unwrap();
        tx.send((old, "key".into(), Text::raw("stale"))).unwrap();
        app.drain_previews();
        assert_eq!(app.preview["key"], Text::raw("fresh"));
    }

    #[test]
    fn cleanup_keeps_results_when_other_scans_fail() {
        let mut app = test_app();
        app.source = Source::Cleanup;
        let (tx, rx) = mpsc::channel();
        app.cleanup_rx = Some(rx);
        app.cleanup_loading = true;
        for branch in ["z", "a"] {
            tx.send(CleanupUpdate::Batch(vec![ext::CleanupWorktree {
                path: branch.into(),
                project: "repo".into(),
                branch: branch.into(),
                state: "empty".into(),
                clean: true,
            }]))
            .unwrap();
        }
        tx.send(CleanupUpdate::Done(2)).unwrap();
        app.drain_cleanup();
        assert!(!app.cleanup_loading);
        assert_eq!(app.entries.len(), 2);
        assert_eq!(app.entries[0].label, "repo/a");
        assert!(
            app.status
                .unwrap()
                .msg
                .contains("repository scans failed: 2")
        );
    }

    #[test]
    fn session_updates_stream_in_newest_first() {
        let mut app = test_app();
        app.source = Source::Sessions;
        app.sessions_loading = true;
        let (tx, rx) = mpsc::channel();
        app.sessions_rx = Some(rx);
        for (id, updated) in [("older", 1), ("newer", 2)] {
            tx.send(SessionUpdate::Session(Session {
                agent: SessionAgent::Claude,
                id: id.into(),
                cwd: PathBuf::from("/tmp"),
                title: id.into(),
                updated,
                file: None,
            }))
            .unwrap();
        }
        tx.send(SessionUpdate::Done).unwrap();

        app.drain_sessions();

        assert_eq!(
            app.entries
                .iter()
                .map(|entry| entry.label.as_str())
                .collect::<Vec<_>>(),
            ["newer", "older"]
        );
        assert!(!app.sessions_loading);
    }

    #[test]
    fn ctrl_x_closes_but_ctrl_d_does_not_close_the_selected_cockpit() {
        let mut app = test_app();
        app.apply_workspace_statuses(vec![project()]);

        app.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL));
        assert!(matches!(app.mode, Mode::List));
        assert!(app.pending.is_none());

        app.searching = true;
        app.handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL));
        assert!(matches!(
            app.mode,
            Mode::ConfirmDelete {
                action: DelAction::CloseWs(_),
                ..
            }
        ));
    }

    #[test]
    fn ctrl_x_does_not_remove_a_project_worktree() {
        let mut app = test_app();
        app.entries.push(Entry {
            label: "project/topic".into(),
            kind: EntryKind::Worktree(PathBuf::from("/repo.wt/topic")),
        });
        app.apply_filter();

        app.handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL));

        assert!(matches!(app.mode, Mode::List));
        assert!(app.pending.is_none());
        assert_eq!(
            app.status.as_ref().map(|status| status.msg.as_str()),
            Some("not a cockpit; nothing to close")
        );
    }

    #[test]
    fn ctrl_d_removes_the_selected_safe_cleanup_worktree() {
        let mut app = test_app();
        app.source = Source::Cleanup;
        app.entries.push(Entry {
            label: "repo/landed".into(),
            kind: EntryKind::Cleanup {
                path: PathBuf::from("/repo.wt/landed"),
                branch: "landed".into(),
                state: "integrated".into(),
                clean: true,
            },
        });
        app.apply_filter();

        app.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL));

        assert!(matches!(
            app.mode,
            Mode::ConfirmDelete {
                action: DelAction::RemoveMerged(_),
                ..
            }
        ));
    }

    #[test]
    fn ctrl_d_force_removal_requires_f_then_y_for_an_unsafe_cleanup_worktree() {
        let mut app = test_app();
        app.source = Source::Cleanup;
        app.entries.push(Entry {
            label: "repo/topic".into(),
            kind: EntryKind::Cleanup {
                path: PathBuf::from("/repo.wt/topic"),
                branch: "topic".into(),
                state: "ahead".into(),
                clean: true,
            },
        });
        app.apply_filter();

        app.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL));
        assert!(matches!(
            app.mode,
            Mode::ConfirmDelete {
                action: DelAction::OfferForce(..),
                ..
            }
        ));

        app.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE));
        assert!(matches!(
            app.mode,
            Mode::ConfirmDelete {
                action: DelAction::OfferForce(..),
                ..
            }
        ));

        app.handle_key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::NONE));
        assert!(matches!(
            app.mode,
            Mode::ConfirmDelete {
                action: DelAction::ForceArmed(..),
                ref msg
            } if msg.contains("repo/topic")
        ));

        app.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE));
        assert!(matches!(
            app.pending,
            Some(Pending::Delete(DelAction::ForceArmed(_)))
        ));
    }

    #[test]
    fn ctrl_x_removes_filtered_clean_entries_while_cleanup_is_still_loading() {
        let mut app = test_app();
        app.source = Source::Cleanup;
        app.searching = true;
        app.cleanup_loading = true;
        app.entries = vec![
            Entry {
                label: "repo/landed".into(),
                kind: EntryKind::Cleanup {
                    path: PathBuf::from("/repo.wt/landed"),
                    branch: "landed".into(),
                    state: "integrated".into(),
                    clean: true,
                },
            },
            Entry {
                label: "other/landed".into(),
                kind: EntryKind::Cleanup {
                    path: PathBuf::from("/other.wt/landed"),
                    branch: "landed".into(),
                    state: "integrated".into(),
                    clean: true,
                },
            },
            Entry {
                label: "repo/dirty".into(),
                kind: EntryKind::Cleanup {
                    path: PathBuf::from("/repo.wt/dirty"),
                    branch: "dirty".into(),
                    state: "integrated".into(),
                    clean: false,
                },
            },
        ];
        app.filter = "repo".into();
        app.apply_filter();

        app.handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL));

        let Mode::ConfirmDelete {
            msg,
            action: DelAction::RemoveAll(paths),
        } = &app.mode
        else {
            panic!("ctrl-x should confirm removal");
        };
        assert_eq!(
            paths,
            &[ext::WorktreeRemoval {
                path: PathBuf::from("/repo.wt/landed"),
                branch: "landed".into(),
            }]
        );
        assert!(msg.contains("1 not eligible will be skipped"));

        app.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE));
        assert!(matches!(
            app.pending,
            Some(Pending::Delete(DelAction::RemoveAll(_)))
        ));
    }

    #[test]
    fn launch_form_uses_hjkl_until_the_text_field_is_focused() {
        let mut app = test_app();
        let mut form = launch_form(&["main"]);
        form.set_target(LaunchTarget::SameCheckout);
        app.mode = Mode::Launch(form);

        app.handle_key(KeyEvent::new(KeyCode::Char('l'), KeyModifiers::NONE));
        let Mode::Launch(form) = &app.mode else {
            panic!("launch form should remain open");
        };
        assert_eq!(form.target, LaunchTarget::Worktree);

        app.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Char('h'), KeyModifiers::NONE));
        let Mode::Launch(form) = &app.mode else {
            panic!("launch form should remain open");
        };
        assert_eq!(form.field, 2);
        assert_eq!(form.branch, "h");
    }
}

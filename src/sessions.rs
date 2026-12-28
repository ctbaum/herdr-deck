//! Local agent-session discovery and resume handoff. Session history is loaded
//! only while the Sessions source is active, so the normal deck search stays
//! small and fast.

use crate::ext::command_exists;
use serde_json::Value;
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Agent {
    Claude,
    Codex,
    Pi,
}

impl Agent {
    pub fn id(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Pi => "pi",
        }
    }
}

#[derive(Clone)]
pub struct Session {
    pub agent: Agent,
    pub id: String,
    pub cwd: PathBuf,
    pub title: String,
    pub updated: u64,
    pub file: Option<PathBuf>,
}

fn visit_jsonl<F>(dir: &Path, depth: usize, max_depth: usize, on_file: &mut F) -> bool
where
    F: FnMut(PathBuf) -> bool,
{
    let Ok(entries) = fs::read_dir(dir) else {
        return true;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() && depth < max_depth {
            if !visit_jsonl(&path, depth + 1, max_depth, on_file) {
                return false;
            }
        } else if path
            .extension()
            .is_some_and(|extension| extension == "jsonl")
            && !on_file(path)
        {
            return false;
        }
    }
    true
}

#[cfg(test)]
fn files(root: &Path, max_depth: usize) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    visit_jsonl(root, 0, max_depth, &mut |path| {
        paths.push(path);
        true
    });
    paths
}

fn modified(path: &Path) -> u64 {
    fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn text_content(v: &Value) -> Option<String> {
    if let Some(s) = v.as_str() {
        return Some(s.to_string());
    }
    let parts: Vec<&str> = v
        .as_array()?
        .iter()
        .filter(|part| part["type"].as_str() == Some("text"))
        .filter_map(|part| part["text"].as_str())
        .collect();
    (!parts.is_empty()).then(|| parts.join(" "))
}

fn title(s: &str) -> String {
    let one_line = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if one_line.chars().count() <= 180 {
        one_line
    } else {
        format!("{}…", one_line.chars().take(179).collect::<String>())
    }
}

fn identity(id: Option<&str>, cwd: &Value) -> Option<(String, PathBuf)> {
    let id = id.filter(|id| !id.is_empty())?;
    let cwd = PathBuf::from(cwd.as_str()?);
    cwd.is_absolute().then(|| (id.into(), cwd))
}

fn claude_session(path: PathBuf) -> Option<Session> {
    let reader = BufReader::new(File::open(&path).ok()?);
    for line in reader.lines().map_while(Result::ok) {
        let Ok(v) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if v["type"].as_str() != Some("user") {
            continue;
        }
        if v["isSidechain"].as_bool() == Some(true) {
            return None;
        }
        let Some(prompt) = text_content(&v["message"]["content"]) else {
            continue;
        };
        let (id, cwd) = identity(v["sessionId"].as_str(), &v["cwd"])?;
        return Some(Session {
            agent: Agent::Claude,
            id,
            cwd,
            title: title(&prompt),
            updated: modified(&path),
            file: Some(path),
        });
    }
    None
}

#[cfg(test)]
fn claude(root: &Path) -> Vec<Session> {
    // Main Claude sessions sit one directory below `projects`; nested JSONL is
    // subagent/task state and would duplicate the parent conversation.
    files(root, 1)
        .into_iter()
        .filter_map(claude_session)
        .collect()
}

fn codex_session(path: PathBuf) -> Option<Session> {
    let reader = BufReader::new(File::open(&path).ok()?);
    let mut metadata = None;
    let mut prompt = None;
    for line in reader.lines().map_while(Result::ok) {
        let Ok(v) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        match v["type"].as_str() {
            Some("session_meta") => {
                let payload = &v["payload"];
                metadata = identity(
                    payload["id"]
                        .as_str()
                        .or_else(|| payload["session_id"].as_str()),
                    &payload["cwd"],
                );
            }
            Some("event_msg") if v["payload"]["type"].as_str() == Some("user_message") => {
                prompt = v["payload"]["message"].as_str().map(String::from);
            }
            _ => {}
        }
        if metadata.is_some() && prompt.is_some() {
            break;
        }
    }
    let (id, cwd) = metadata?;
    Some(Session {
        agent: Agent::Codex,
        id,
        cwd,
        title: title(&prompt?),
        updated: modified(&path),
        file: Some(path),
    })
}

#[cfg(test)]
fn codex(root: &Path) -> Vec<Session> {
    files(root, 4)
        .into_iter()
        .filter_map(codex_session)
        .collect()
}

fn pi_session(path: PathBuf) -> Option<Session> {
    let reader = BufReader::new(File::open(&path).ok()?);
    let mut metadata = None;
    let mut name = None;
    let mut prompt = None;
    for line in reader.lines().map_while(Result::ok) {
        let Ok(v) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        match v["type"].as_str() {
            Some("session") => {
                metadata = identity(v["id"].as_str(), &v["cwd"]);
            }
            Some("session_info") => name = v["name"].as_str().map(String::from),
            Some("message")
                if v["message"]["role"].as_str() == Some("user") && prompt.is_none() =>
            {
                prompt = text_content(&v["message"]["content"]);
            }
            _ => {}
        }
    }
    let (id, cwd) = metadata?;
    Some(Session {
        agent: Agent::Pi,
        id,
        cwd,
        title: title(
            name.as_deref()
                .or(prompt.as_deref())
                .unwrap_or("untitled session"),
        ),
        updated: modified(&path),
        file: Some(path),
    })
}

#[cfg(test)]
fn pi(root: &Path) -> Vec<Session> {
    files(root, 2).into_iter().filter_map(pi_session).collect()
}

struct CachedSession {
    modified: SystemTime,
    size: u64,
    session: Option<Session>,
}

#[derive(Default)]
pub struct SessionCache(Mutex<HashMap<PathBuf, CachedSession>>);

impl SessionCache {
    fn get(&self, path: PathBuf, parse: fn(PathBuf) -> Option<Session>) -> Option<Session> {
        let metadata = fs::metadata(&path).ok()?;
        let modified = metadata.modified().ok()?;
        let size = metadata.len();
        if let Some(entry) = self.0.lock().unwrap().get(&path)
            && entry.modified == modified
            && entry.size == size
        {
            return entry.session.clone();
        }
        let session = parse(path.clone());
        self.0.lock().unwrap().insert(
            path,
            CachedSession {
                modified,
                size,
                session: session.clone(),
            },
        );
        session
    }
}

fn scan_files<F>(
    cache: &SessionCache,
    root: &Path,
    max_depth: usize,
    parse: fn(PathBuf) -> Option<Session>,
    on_session: &F,
) -> bool
where
    F: Fn(Session) -> bool,
{
    visit_jsonl(root, 0, max_depth, &mut |path| {
        cache.get(path, parse).is_none_or(on_session)
    })
}

pub fn scan<F>(cache: &SessionCache, on_session: F)
where
    F: Fn(Session) -> bool,
{
    let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
    if command_exists("claude")
        && !scan_files(
            cache,
            &home.join(".claude/projects"),
            1,
            claude_session,
            &on_session,
        )
    {
        return;
    }
    if command_exists("codex")
        && !scan_files(
            cache,
            &home.join(".codex/sessions"),
            4,
            codex_session,
            &on_session,
        )
    {
        return;
    }
    if command_exists("pi") {
        scan_files(
            cache,
            &home.join(".pi/agent/sessions"),
            2,
            pi_session,
            &on_session,
        );
    }
}

pub fn age(updated: u64) -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(updated);
    let seconds = now.saturating_sub(updated);
    match seconds {
        0..=59 => "now".into(),
        60..=3599 => format!("{}m ago", seconds / 60),
        3600..=86_399 => format!("{}h ago", seconds / 3600),
        _ => format!("{}d ago", seconds / 86_400),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("herdr-deck-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn flattens_and_truncates_titles() {
        assert_eq!(title("one\n  two"), "one two");
        assert_eq!(title(&"x".repeat(200)).chars().count(), 180);
    }

    #[test]
    fn reads_text_content_arrays() {
        let v = serde_json::json!([
            {"type": "text", "text": "hello"},
            {"type": "image", "url": "ignored"},
            {"type": "text", "text": "world"}
        ]);
        assert_eq!(text_content(&v).as_deref(), Some("hello world"));
    }

    #[test]
    fn discovers_agent_fixtures() {
        let root = fixture_dir("sessions");
        let claude_dir = root.join("claude/project");
        let codex_dir = root.join("codex/2026/07/15");
        let pi_dir = root.join("pi/project");
        fs::create_dir_all(&claude_dir).unwrap();
        fs::create_dir_all(&codex_dir).unwrap();
        fs::create_dir_all(&pi_dir).unwrap();
        fs::write(
            claude_dir.join("c1.jsonl"),
            r#"not json
{"type":"user","sessionId":"c1","cwd":"/tmp/project","isSidechain":false,"message":{"content":"hello claude"}}
"#,
        )
        .unwrap();
        fs::write(
            codex_dir.join("rollout.jsonl"),
            r#"{"type":"session_meta","payload":{"id":"x1","cwd":"/tmp/project"}}
{"type":"event_msg","payload":{"type":"user_message","message":"hello codex"}}
"#,
        )
        .unwrap();
        fs::write(
            pi_dir.join("session.jsonl"),
            r#"{"type":"session","id":"p1","cwd":"/tmp/project"}
{"type":"message","message":{"role":"user","content":"hello pi"}}
"#,
        )
        .unwrap();

        let c = claude(&root.join("claude"));
        let x = codex(&root.join("codex"));
        let p = pi(&root.join("pi"));
        assert_eq!((c.len(), c[0].title.as_str()), (1, "hello claude"));
        assert_eq!((x.len(), x[0].title.as_str()), (1, "hello codex"));
        assert_eq!((p.len(), p[0].title.as_str()), (1, "hello pi"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn cache_reuses_unchanged_files_and_refreshes_new_names() {
        let root = fixture_dir("cache");
        let path = root.join("pi.jsonl");
        let header = r#"{"type":"session","id":"p1","cwd":"/repo"}"#;
        fs::write(&path, header).unwrap();
        let cache = SessionCache::default();
        cache.get(path.clone(), pi_session).unwrap();
        cache.get(path.clone(), |_| panic!("cache miss")).unwrap();
        fs::write(
            &path,
            format!("{header}\n{}", r#"{"type":"session_info","name":"new"}"#),
        )
        .unwrap();
        assert_eq!(cache.get(path, pi_session).unwrap().title, "new");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rejects_invalid_pi_and_codex_metadata() {
        let root = fixture_dir("invalid-metadata");
        let path = root.join("session.jsonl");
        for (id, cwd) in [("", "/repo"), ("id", ".")] {
            let meta = serde_json::json!({"type":"session", "id":id, "cwd":cwd});
            fs::write(&path, meta.to_string()).unwrap();
            assert!(pi_session(path.clone()).is_none());
            let header = serde_json::json!({"type":"session_meta", "payload":meta});
            let prompt =
                r#"{"type":"event_msg","payload":{"type":"user_message","message":"hello"}}"#;
            fs::write(&path, format!("{header}\n{prompt}")).unwrap();
            assert!(codex_session(path.clone()).is_none());
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rejects_claude_sessions_without_safe_identity_and_cwd() {
        let root = fixture_dir("invalid-claude-sessions");
        let project = root.join("project");
        fs::create_dir_all(&project).unwrap();
        for (name, record) in [
            (
                "missing-id",
                r#"{"type":"user","cwd":"/tmp/project","message":{"content":"prompt"}}"#,
            ),
            (
                "empty-id",
                r#"{"type":"user","sessionId":"","cwd":"/tmp/project","message":{"content":"prompt"}}"#,
            ),
            (
                "relative-cwd",
                r#"{"type":"user","sessionId":"c1","cwd":".","message":{"content":"prompt"}}"#,
            ),
        ] {
            fs::write(project.join(format!("{name}.jsonl")), record).unwrap();
        }
        assert!(claude(&root).is_empty());
        fs::remove_dir_all(root).unwrap();
    }
}

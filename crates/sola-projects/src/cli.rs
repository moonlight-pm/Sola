//! Call-plane helpers: payloads, targeting, prompt, wait status.
//!
//! Kept off the iced `App` so the contract is unit-testable. Freeze:
//! `docs/specs/2026-08-18-workspaces-cli-design.md`.

use crate::calls::WAIT_DEFAULT_SECS;
use crate::status::AgentStatus;
use crate::catalog::{Kind, Project, Tab};

/// The last `lines` lines of `text` (all of it for `None` or 0).
pub fn last_lines(text: &str, lines: Option<u32>) -> String {
    match lines {
        Some(n) if n > 0 => {
            let keep = n as usize;
            let mut v: Vec<&str> = text.lines().collect();
            if v.len() > keep {
                v = v.split_off(v.len() - keep);
            }
            v.join("\n")
        }
        _ => text.to_string(),
    }
}

pub fn project_json(p: &Project) -> serde_json::Value {
    let mut v = serde_json::json!({
        "id": p.id,
        "name": p.name,
        "root": p.root,
    });
    if let Some(host) = &p.host {
        v["host"] = serde_json::json!(host);
    }
    v
}

pub fn tab_json(w: &Tab, selected: Option<&str>) -> serde_json::Value {
    let title = display_name(w);
    let mut v = serde_json::json!({
        "id": w.id,
        "name": title,
        "title": w.title,
        "label": rail_label(w),
        "path": w.path,
        "kind": kind_str(w.kind),
        "parent": w.parent,
        "status": status_str(w.status),
        "agent": w.agent,
        "project": w.project_id,
    });
    if let Some(host) = &w.host {
        v["host"] = serde_json::json!(host);
    }
    if let Some(sel) = selected {
        v["selected"] = serde_json::json!(w.id == sel);
    }
    v
}

pub fn pane_json(
    id: &str,
    status: AgentStatus,
    agent: Option<&str>,
    session_id: Option<&str>,
) -> serde_json::Value {
    serde_json::json!({
        "id": id,
        "status": status_str(status),
        "agent": agent,
        "agent_session": session_id,
    })
}

pub fn spawn_json(w: &Tab, selected: bool) -> serde_json::Value {
    serde_json::json!({
        "id": w.id,
        "name": w.name,
        "title": w.title,
        "label": rail_label(w),
        "path": w.path,
        "kind": kind_str(w.kind),
        "parent": w.parent,
        "project": w.project_id,
        "selected": selected,
    })
}

pub fn display_name(w: &Tab) -> &str {
    if w.kind == Kind::Main {
        "root"
    } else {
        w.name.as_str()
    }
}

/// Rail label: `root`, the worktree slug, or `--title` when set.
/// The folder slug is not prefixed onto a custom title.
pub fn rail_label(w: &Tab) -> String {
    if w.kind == Kind::Main {
        return "root".into();
    }
    match w.title.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(t) => t.to_string(),
        None => w.name.clone(),
    }
}

/// Set the rail display. Empty or equal to the worktree slug clears
/// `title` so the row tracks `--name`.
pub fn apply_rail_title(ws: &mut Tab, raw: &str) {
    if ws.kind == Kind::Main {
        return;
    }
    let t = raw.trim();
    if t.is_empty() || t.eq_ignore_ascii_case(&ws.name) {
        ws.title = None;
    } else {
        ws.title = Some(t.to_string());
    }
}

/// Desk-card copy. Title is where (`Sola · sola-workspaces`); body is
/// the event (`grok is done`). Waiting is `needs attention`.
pub struct StatusNotice {
    pub title: String,
    pub body: String,
}

pub fn status_notice(
    project: Option<&str>,
    tab: &str,
    agent: &str,
    status: AgentStatus,
) -> Option<StatusNotice> {
    let verb = match status {
        AgentStatus::Done => "is done",
        AgentStatus::Waiting => "needs attention",
        _ => return None,
    };
    let who = if agent.is_empty() { "agent" } else { agent };
    Some(StatusNotice {
        title: place_label(project, tab),
        body: format!("{who} {verb}"),
    })
}

/// The pane a status desk card is about, from its id
/// (`ws-<done|waiting>-<pane>-<millis>`, see `App::emit_notice`).
pub fn notice_pane(id: &str) -> Option<&str> {
    let rest = id.strip_prefix("ws-")?;
    let rest = rest
        .strip_prefix("done-")
        .or_else(|| rest.strip_prefix("waiting-"))?;
    let (pane, millis) = rest.rsplit_once('-')?;
    millis.parse::<u128>().ok()?;
    (!pane.is_empty()).then_some(pane)
}

/// `{project} · {tab}` — drop a missing/duplicate project.
pub fn place_label(project: Option<&str>, tab: &str) -> String {
    match project
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != tab)
    {
        Some(p) => format!("{p} · {tab}"),
        None => tab.to_string(),
    }
}

pub fn kind_str(kind: Kind) -> &'static str {
    match kind {
        Kind::Main => "main",
        Kind::Worktree => "worktree",
        Kind::Folder => "folder",
        Kind::Root => "root",
    }
}

pub fn status_str(status: AgentStatus) -> &'static str {
    match status {
        AgentStatus::Working => "working",
        AgentStatus::Waiting => "waiting",
        AgentStatus::Done => "done",
        AgentStatus::Idle => "idle",
    }
}

pub fn parse_status(raw: &str) -> Result<AgentStatus, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "working" => Ok(AgentStatus::Working),
        "waiting" => Ok(AgentStatus::Waiting),
        "done" => Ok(AgentStatus::Done),
        "idle" => Ok(AgentStatus::Idle),
        other => Err(format!("unknown status '{other}'")),
    }
}

pub fn wait_timeout_secs(raw: Option<u64>) -> u64 {
    match raw {
        Some(0) | None => WAIT_DEFAULT_SECS,
        Some(n) => n.min(3_600),
    }
}

/// Spawn / exec first-class CLIs. OpenCode stays presence-only. `agy` is
/// Antigravity's CLI.
pub const FIRST_CLASS: &[&str] = &["grok", "codex", "claude", "agy"];

/// The agent `name` means: its CLI's name, or `antigravity` for `agy`.
pub fn canonical_agent(name: &str) -> Option<&'static str> {
    if name.eq_ignore_ascii_case("antigravity") {
        return Some("agy");
    }
    FIRST_CLASS
        .iter()
        .copied()
        .find(|a| name.eq_ignore_ascii_case(a))
}

pub fn is_first_class(name: &str) -> bool {
    canonical_agent(name).is_some()
}

/// Explicit pane id wins. Else the requested agent, else `active`.
pub fn prefer_agent_pane(
    leaves: &[String],
    agents: &[(String, Option<String>)],
    active: &str,
    explicit: Option<&str>,
    prefer: Option<&str>,
) -> String {
    if let Some(id) = explicit {
        if leaves.iter().any(|p| p == id) {
            return id.to_string();
        }
    }
    if let Some(want) = prefer {
        if let Some((id, _)) = agents.iter().find(|(_, a)| {
            a.as_deref()
                .is_some_and(|name| name.eq_ignore_ascii_case(want))
        }) {
            if leaves.iter().any(|p| p == id) {
                return id.clone();
            }
        }
    }
    if leaves.iter().any(|p| p == active) {
        return active.to_string();
    }
    leaves
        .first()
        .cloned()
        .unwrap_or_else(|| active.to_string())
}

/// Tab name prefers the Grok leaf, else `active`.
#[cfg(test)]
pub fn prefer_grok_pane(
    leaves: &[String],
    agents: &[(String, Option<String>)],
    active: &str,
    explicit: Option<&str>,
) -> String {
    prefer_agent_pane(leaves, agents, active, explicit, Some("grok"))
}

pub fn read_prompt(
    prompt: Option<&str>,
    prompt_file: Option<&str>,
) -> Result<Option<String>, String> {
    match (prompt, prompt_file) {
        (Some(_), Some(_)) => Err("pass --prompt or --prompt-file, not both".into()),
        (Some(p), None) => {
            let t = p.trim();
            if t.is_empty() {
                Ok(None)
            } else {
                Ok(Some(t.to_string()))
            }
        }
        (None, Some(path)) => {
            let text =
                std::fs::read_to_string(path).map_err(|e| format!("prompt-file {path}: {e}"))?;
            let t = text.trim_end();
            if t.is_empty() {
                Ok(None)
            } else {
                Ok(Some(t.to_string()))
            }
        }
        (None, None) => Ok(None),
    }
}

/// `agy` takes its first prompt as `-i` (`-p` would run it headless and
/// exit); the others take it as an argument.
fn prompt_flag(agent: &str) -> Option<&'static str> {
    (agent == "agy").then_some("-i")
}

pub fn agent_argv(agent: &str, prompt: Option<&str>) -> Vec<String> {
    let mut args = vec![agent.to_string()];
    if let Some(p) = prompt {
        let p = p.trim();
        if !p.is_empty() {
            args.extend(prompt_flag(agent).map(str::to_string));
            args.push(p.to_string());
        }
    }
    args
}

/// Resume a known Grok session after tmux was lost (reboot).
pub fn grok_resume_argv(session_id: &str) -> Vec<String> {
    vec!["grok".into(), "-r".into(), session_id.to_string()]
}

/// Resume a known Claude Code session after tmux was lost (reboot).
pub fn claude_resume_argv(session_id: &str) -> Vec<String> {
    vec!["claude".into(), "--resume".into(), session_id.to_string()]
}

/// Resume a known Antigravity conversation after tmux was lost (reboot).
pub fn agy_resume_argv(conversation_id: &str) -> Vec<String> {
    vec!["agy".into(), "--conversation".into(), conversation_id.to_string()]
}

pub fn agent_shell_line(agent: &str, prompt: Option<&str>) -> String {
    match prompt {
        Some(p) if !p.trim().is_empty() => {
            let flag = prompt_flag(agent).map(|f| format!(" {f}")).unwrap_or_default();
            format!("{agent}{flag} {}", shell_single_quote(p))
        }
        _ => agent.to_string(),
    }
}

#[cfg(test)]
pub fn grok_argv(prompt: Option<&str>) -> Vec<String> {
    agent_argv("grok", prompt)
}

#[cfg(test)]
pub fn grok_shell_line(prompt: Option<&str>) -> String {
    agent_shell_line("grok", prompt)
}

pub fn shell_single_quote(s: &str) -> String {
    let mut out = String::from("'");
    for c in s.chars() {
        if c == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(c);
        }
    }
    out.push('\'');
    out
}

/// Which agent `session.exec` talks to in a pane where `running` runs (as
/// its hooks last said): the one asked for, else the one running, else
/// grok, started. Asking for another agent than the one running is an
/// error: its launch line would be typed into the running agent's input
/// (a Claude session got `grok '<prompt>'` as its message).
pub fn exec_agent(asked: Option<&'static str>, running: Option<&str>) -> Result<&'static str, String> {
    let running = running.map(|r| canonical_agent(r).ok_or_else(|| r.to_string()));
    match (asked, running) {
        (Some(a), Some(Ok(r))) if a != r => Err(format!(
            "that session runs {r}, not {a}: leave out --agent to send it there, or end it first"
        )),
        (_, Some(Err(r))) => Err(format!("that session runs {r}, which session.exec cannot drive")),
        (Some(a), _) => Ok(a),
        (None, Some(Ok(r))) => Ok(r),
        (None, None) => Ok("grok"),
    }
}

/// `None` if omitted (see [`exec_agent`] for what that means).
pub fn first_class_agent(agent: Option<&str>) -> Result<Option<&'static str>, String> {
    match agent {
        None => Ok(None),
        Some(name) => match canonical_agent(name) {
            Some(a) => Ok(Some(a)),
            None => Err(format!(
                "only grok, codex, claude, and agy (antigravity) are first-class; other agents are presence-only (got {name})"
            )),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn ws(id: &str, name: &str, kind: Kind) -> Tab {
        Tab {
            id: id.into(),
            project_id: "proj".into(),
            name: name.into(),
            title: None,
            path: PathBuf::from("/r"),
            host: None,
            kind,
            parent: None,
            layout: None,
            active_pane: None,
            status: AgentStatus::Idle,
            agent: None,
        }
    }

    #[test]
    fn rail_label_is_title_or_name() {
        let mut w = ws("ws-kid", "sc-1234", Kind::Worktree);
        assert_eq!(rail_label(&w), "sc-1234");
        w.title = Some("fix login".into());
        assert_eq!(rail_label(&w), "fix login");
        apply_rail_title(&mut w, "sc-1234");
        assert_eq!(w.title, None);
        assert_eq!(rail_label(&w), "sc-1234");
        apply_rail_title(&mut w, " GPU idle ");
        assert_eq!(w.title.as_deref(), Some("GPU idle"));
        apply_rail_title(&mut w, "");
        assert_eq!(w.title, None);
    }

    #[test]
    fn status_notice_names_project_and_tab() {
        let done =
            status_notice(Some("Sola"), "sola-workspaces", "grok", AgentStatus::Done).unwrap();
        assert_eq!(done.title, "Sola · sola-workspaces");
        assert_eq!(done.body, "grok is done");
        let wait =
            status_notice(Some("Illuno"), "fix login", "grok", AgentStatus::Waiting).unwrap();
        assert_eq!(wait.title, "Illuno · fix login");
        assert_eq!(wait.body, "grok needs attention");
        let root = status_notice(Some("Sola"), "root", "grok", AgentStatus::Done).unwrap();
        assert_eq!(root.title, "Sola · root");
        assert_eq!(
            status_notice(None, "root", "grok", AgentStatus::Done)
                .unwrap()
                .title,
            "root"
        );
        assert_eq!(place_label(Some("root"), "root"), "root");
        assert!(status_notice(Some("Sola"), "x", "grok", AgentStatus::Working).is_none());
        assert_eq!(place_label(Some("Sola"), "ticket"), "Sola · ticket");
    }

    #[test]
    fn main_display_name_is_root() {
        let w = ws("ws-main", "Sola", Kind::Main);
        assert_eq!(display_name(&w), "root");
        assert_eq!(tab_json(&w, Some("ws-main"))["name"], "root");
        assert_eq!(tab_json(&w, Some("ws-main"))["label"], "root");
        assert_eq!(tab_json(&w, Some("ws-main"))["selected"], true);
        assert_eq!(tab_json(&w, Some("ws-main"))["kind"], "main");
    }

    #[test]
    fn root_tab_keeps_its_name_and_kind() {
        let mut w = ws("ws-hotfix", "hotfix", Kind::Root);
        assert_eq!(display_name(&w), "hotfix");
        assert_eq!(rail_label(&w), "hotfix");
        apply_rail_title(&mut w, "quick fix");
        assert_eq!(rail_label(&w), "quick fix");
        assert_eq!(tab_json(&w, None)["kind"], "root");
        assert_eq!(spawn_json(&w, false)["kind"], "root");
    }

    #[test]
    fn prefer_explicit_pane_over_grok() {
        let leaves = vec!["a".into(), "b".into()];
        let agents = vec![
            ("a".into(), Some("shell".into())),
            ("b".into(), Some("grok".into())),
        ];
        assert_eq!(prefer_grok_pane(&leaves, &agents, "a", Some("a")), "a");
        assert_eq!(prefer_grok_pane(&leaves, &agents, "a", None), "b");
    }

    #[test]
    fn prefer_codex_leaf_when_requested() {
        let leaves = vec!["a".into(), "b".into()];
        let agents = vec![
            ("a".into(), Some("grok".into())),
            ("b".into(), Some("codex".into())),
        ];
        assert_eq!(
            prefer_agent_pane(&leaves, &agents, "a", None, Some("codex")),
            "b"
        );
        assert_eq!(prefer_grok_pane(&leaves, &agents, "b", None), "a");
    }

    #[test]
    fn prefer_active_when_no_grok() {
        let leaves = vec!["a".into(), "b".into()];
        let agents = vec![("a".into(), Some("shell".into())), ("b".into(), None)];
        assert_eq!(prefer_grok_pane(&leaves, &agents, "b", None), "b");
    }

    #[test]
    fn prompt_xor_file() {
        assert!(read_prompt(Some("hi"), Some("/tmp/x")).is_err());
        assert_eq!(
            read_prompt(Some("  hi  "), None).unwrap(),
            Some("hi".into())
        );
        assert_eq!(read_prompt(Some("   "), None).unwrap(), None);
    }

    #[test]
    fn prompt_file_contents() {
        let dir = std::env::temp_dir().join(format!("sola-ws-prompt-{}", std::process::id()));
        std::fs::write(&dir, "brief me\n").unwrap();
        let got = read_prompt(None, Some(dir.to_str().unwrap())).unwrap();
        assert_eq!(got.as_deref(), Some("brief me"));
        std::fs::remove_file(&dir).ok();
    }

    #[test]
    fn grok_quote_embeds_apostrophe() {
        assert_eq!(grok_shell_line(None), "grok");
        assert_eq!(
            grok_shell_line(Some("it's a ticket")),
            "grok 'it'\\''s a ticket'"
        );
        assert_eq!(grok_argv(Some("go")), vec!["grok", "go"]);
        assert_eq!(grok_resume_argv("sid-live"), vec!["grok", "-r", "sid-live"]);
        assert_eq!(
            claude_resume_argv("sid-live"),
            vec!["claude", "--resume", "sid-live"]
        );
        assert_eq!(agent_argv("codex", Some("go")), vec!["codex", "go"]);
        assert_eq!(agent_shell_line("codex", None), "codex");
        assert_eq!(
            agent_shell_line("codex", Some("it's a ticket")),
            "codex 'it'\\''s a ticket'"
        );
    }

    #[test]
    fn wait_status_and_timeout() {
        assert_eq!(parse_status("Done").unwrap(), AgentStatus::Done);
        assert!(parse_status("nope").is_err());
        assert_eq!(wait_timeout_secs(None), WAIT_DEFAULT_SECS);
        assert_eq!(wait_timeout_secs(Some(0)), WAIT_DEFAULT_SECS);
        assert_eq!(wait_timeout_secs(Some(12)), 12);
        assert_eq!(wait_timeout_secs(Some(9_999)), 3_600);
    }

    #[test]
    fn spawn_json_reports_selected() {
        let w = ws("ws-kid", "bg-test", Kind::Worktree);
        assert_eq!(spawn_json(&w, false)["selected"], false);
        assert_eq!(spawn_json(&w, true)["selected"], true);
        assert_eq!(spawn_json(&w, false)["name"], "bg-test");
    }

    #[test]
    fn first_class_accepts_claude() {
        assert_eq!(first_class_agent(Some("claude")).unwrap(), Some("claude"));
        assert_eq!(first_class_agent(Some("Claude")).unwrap(), Some("claude"));
        assert!(first_class_agent(Some("opencode")).is_err());
        assert_eq!(first_class_agent(Some("grok")).unwrap(), Some("grok"));
        assert_eq!(first_class_agent(Some("Codex")).unwrap(), Some("codex"));
        assert_eq!(first_class_agent(None).unwrap(), None);
    }

    #[test]
    fn antigravity_is_agy_and_takes_its_prompt_as_dash_i() {
        assert_eq!(first_class_agent(Some("agy")).unwrap(), Some("agy"));
        assert_eq!(first_class_agent(Some("Antigravity")).unwrap(), Some("agy"));
        assert!(is_first_class("agy"));
        assert_eq!(agent_argv("agy", None), vec!["agy"]);
        assert_eq!(agent_argv("agy", Some("go")), vec!["agy", "-i", "go"]);
        assert_eq!(agent_shell_line("agy", None), "agy");
        assert_eq!(agent_shell_line("agy", Some("it's")), "agy -i 'it'\\''s'");
        assert_eq!(agy_resume_argv("c-1"), vec!["agy", "--conversation", "c-1"]);
        assert_eq!(exec_agent(None, Some("agy")), Ok("agy"));
        assert!(exec_agent(Some("claude"), Some("agy")).is_err());
    }

    #[test]
    fn pane_json_includes_agent_session() {
        let v = pane_json("p", AgentStatus::Done, Some("grok"), Some("sid-a"));
        assert_eq!(v["id"], "p");
        assert_eq!(v["agent_session"], "sid-a");
        assert_eq!(v["agent"], "grok");
        let empty = pane_json("p", AgentStatus::Idle, None, None);
        assert!(empty["agent_session"].is_null());
    }

    #[test]
    fn a_status_card_id_names_its_pane() {
        assert_eq!(notice_pane("ws-done-ws-main-2-1761100000000"), Some("ws-main-2"));
        assert_eq!(notice_pane("ws-waiting-split-a-12"), Some("split-a"));
        assert_eq!(notice_pane("ws-git-rm-ws-x-12"), None);
        assert_eq!(notice_pane("ws-done-ws-main"), None);
    }

    #[test]
    fn exec_goes_to_the_agent_running_unless_told() {
        assert_eq!(exec_agent(None, Some("claude")), Ok("claude"), "no --agent: the one running");
        assert_eq!(exec_agent(None, None), Ok("grok"), "nothing running: grok starts");
        assert_eq!(exec_agent(Some("codex"), None), Ok("codex"));
        assert_eq!(exec_agent(Some("claude"), Some("Claude")), Ok("claude"));
        assert!(exec_agent(Some("grok"), Some("claude")).is_err(), "never typed into another agent");
    }
}

//! A hook event: what an agent's hook said, read off its computer's hook
//! log ([`super::log`]), and which session it lands on.

use std::path::Path;

use serde_json::Value;

use super::map::{self, MappedHook};

#[derive(Debug, Clone)]
pub struct Incoming {
    /// The computer it came from (whose hook log it was read off);
    /// `None`: this one.
    pub host: Option<String>,
    pub pane_id: String,
    pub agent: String,
    pub mapped: MappedHook,
    /// Session cwd from the hook payload, when the CLI sent one.
    /// Codex's app-server daemon inherits whichever pane started it, so
    /// its `SOLA_PANE_ID` can name the wrong session. Callers retarget
    /// when this path disagrees with that pane.
    pub cwd: Option<String>,
    /// What the hook says the session asks (its island's title).
    pub ask: Option<String>,
    /// A status line's gauges (a `gauge` line of the hook log): they go on
    /// the session's bar and change nothing else.
    pub gauges: Option<crate::gauges::Gauges>,
}

/// The event in hook payload `body`: `pane_header` is the hook's
/// `SOLA_PANE_ID` (else the payload's `paneId`), `path_agent` the script's
/// agent. `Ok(None)`: nothing to place or map.
pub fn from_json(
    pane_header: Option<String>,
    path_agent: Option<String>,
    body: &[u8],
) -> std::io::Result<Option<Incoming>> {
    if body.is_empty() {
        return Ok(None);
    }
    let value: Value = serde_json::from_slice(body)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    let pane_id = pane_header
        .or_else(|| {
            value
                .get("paneId")
                .or_else(|| value.get("pane_id"))
                .and_then(|v| v.as_str())
                .map(str::to_string)
        })
        .unwrap_or_default();
    let event = if value.get("hookEventName").is_some() || value.get("hook_event_name").is_some() {
        value
    } else {
        value.get("payload").cloned().unwrap_or(value)
    };
    let agent = path_agent
        .or_else(|| {
            event
                .get("agent")
                .or_else(|| event.get("agentType"))
                .or_else(|| event.get("agent_type"))
                .and_then(|v| v.as_str())
                .map(|s| s.to_ascii_lowercase())
        })
        .filter(|s| crate::cli::is_first_class(s))
        .unwrap_or_else(|| "grok".into());
    let event = if agent == "agy" { map::flatten_agy(&event) } else { event };
    let cwd = string_cwd(&event);
    if pane_id.is_empty() && cwd.is_none() {
        return Ok(None);
    }
    let Some(mapped) = map::map_agent(&agent, &event) else {
        return Ok(None);
    };
    Ok(Some(Incoming {
        host: None,
        pane_id,
        agent,
        mapped,
        cwd,
        ask: crate::islands::ask_from_hook(&event),
        gauges: None,
    }))
}

/// A status line's payload (a `gauge` line: Claude's; `gauge-agy`:
/// Antigravity's): its session's gauges, placed as a hook would be (its
/// pane, cwd and session id). Antigravity's also says when a tool waits on
/// your confirmation, which no hook of its says: that is `Waiting`.
pub fn gauge_from_json(agent: &str, pane_header: Option<String>, body: &[u8]) -> Option<Incoming> {
    let v: Value = serde_json::from_slice(body).ok()?;
    let session_id = v["session_id"].as_str().map(str::to_string);
    let cwd = v["workspace"]["current_dir"]
        .as_str()
        .or_else(|| v["cwd"].as_str())
        .map(str::to_string);
    let pane_id = pane_header.unwrap_or_default();
    if pane_id.is_empty() && cwd.is_none() {
        return None;
    }
    let agy = agent == "agy";
    let (gauges, status) = if agy {
        let pending = v["tool_confirmation_pending"].as_bool() == Some(true);
        let waiting = pending.then_some(crate::status::AgentStatus::Waiting);
        (crate::gauges::Gauges::from_agy_statusline(&v), waiting)
    } else {
        (crate::gauges::Gauges::from_statusline(&v), None)
    };
    Some(Incoming {
        host: None,
        pane_id,
        agent: agent.into(),
        mapped: MappedHook {
            status,
            clear_turn: false,
            claim: false,
            session_end: false,
            compacted: false,
            prompt: None,
            tool: None,
            session_id,
        },
        cwd,
        ask: None,
        gauges: Some(gauges),
    })
}

fn string_cwd(event: &Value) -> Option<String> {
    event
        .get("cwd")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Where a hook should land.
///
/// Only Codex's hooks can name the wrong pane, or none: its sessions share
/// an app-server, whose environment is that of the pane that started it.
/// So Codex's land by folder: the header pane when its tab path is the
/// event cwd, else the leaf on that path, preferring the one already bound
/// to the event session or already named `agent`.
///
/// Any other agent's pane id is its own pane's, and its folder says nothing:
/// a project's sessions share one, and an agent moves between worktrees.
/// Its hook goes to that pane, else the leaf bound to its session, else
/// nowhere. A hook given to another session rewrites that session's record,
/// and the next boot resumes the wrong conversation there.
pub fn resolve_hook_target(
    header_pane: Option<&str>,
    header_path: Option<&Path>,
    event_cwd: Option<&Path>,
    event_session: Option<&str>,
    agent: &str,
    leaves: &[HookLeaf<'_>],
) -> Option<String> {
    if agent != "codex" {
        return header_pane
            .filter(|id| !id.is_empty())
            .map(str::to_string)
            .or_else(|| {
                let sid = event_session.filter(|s| !s.is_empty())?;
                let leaf = leaves.iter().find(|leaf| leaf.session_id == Some(sid))?;
                Some(leaf.id.to_string())
            });
    }
    let event_cwd = event_cwd.filter(|p| !p.as_os_str().is_empty());
    let header_matches = header_pane.filter(|id| !id.is_empty()).and_then(|id| {
        let path = header_path?;
        let cwd = event_cwd?;
        paths_same(path, cwd).then(|| id.to_string())
    });
    if header_matches.is_some() {
        return header_matches;
    }
    let Some(cwd) = event_cwd else {
        return header_pane.filter(|id| !id.is_empty()).map(str::to_string);
    };
    let matches: Vec<&HookLeaf<'_>> = leaves
        .iter()
        .filter(|leaf| paths_same(leaf.path, cwd))
        .collect();
    if matches.is_empty() {
        return header_pane.filter(|id| !id.is_empty()).map(str::to_string);
    }
    if let Some(sid) = event_session.filter(|s| !s.is_empty()) {
        if let Some(leaf) = matches.iter().find(|leaf| leaf.session_id == Some(sid)) {
            return Some(leaf.id.to_string());
        }
    }
    if let Some(leaf) = matches.iter().find(|leaf| leaf.agent == Some(agent)) {
        return Some(leaf.id.to_string());
    }
    if matches.len() == 1 {
        return Some(matches[0].id.to_string());
    }
    header_pane
        .filter(|id| !id.is_empty())
        .map(str::to_string)
        .or_else(|| Some(matches[0].id.to_string()))
}

fn paths_same(a: &Path, b: &Path) -> bool {
    a.components().eq(b.components())
}

/// One tab leaf the hook resolver can see.
pub struct HookLeaf<'a> {
    pub id: &'a str,
    pub path: &'a Path,
    pub agent: Option<&'a str>,
    pub session_id: Option<&'a str>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_a_grok_event() {
        let body = br#"{"hookEventName":"UserPromptSubmit","prompt":"hi"}"#;
        let got = from_json(Some("pane-1".into()), Some("grok".into()), body)
            .unwrap()
            .unwrap();
        assert_eq!(got.pane_id, "pane-1");
        assert_eq!(got.agent, "grok");
        assert_eq!(got.mapped.status, Some(crate::status::AgentStatus::Working));
        assert_eq!(got.mapped.prompt.as_deref(), Some("hi"));
    }

    #[test]
    fn parses_a_claude_event() {
        let body = br#"{"hook_event_name":"Stop","session_id":"sid","cwd":"/src/app"}"#;
        let got = from_json(Some("pane-k".into()), Some("claude".into()), body)
            .unwrap()
            .unwrap();
        assert_eq!(got.pane_id, "pane-k");
        assert_eq!(got.agent, "claude");
        assert_eq!(got.mapped.status, Some(crate::status::AgentStatus::Done));
        assert_eq!(got.cwd.as_deref(), Some("/src/app"));
    }

    #[test]
    fn parses_an_agy_event() {
        let body = br#"{"hook_event_name":"Stop","payload":{"conversationId":"c1","workspacePaths":["/src"],"cwd":"/src/app","hookEventName":"Stop","terminationReason":"NO_TOOL_CALL","fullyIdle":true}}"#;
        let got = from_json(Some("pane-a".into()), Some("agy".into()), body)
            .unwrap()
            .unwrap();
        assert_eq!(got.agent, "agy");
        assert_eq!(got.mapped.status, Some(crate::status::AgentStatus::Done));
        assert_eq!(got.mapped.session_id.as_deref(), Some("c1"));
        assert_eq!(got.cwd.as_deref(), Some("/src/app"));
    }

    #[test]
    fn an_agy_status_line_waits_while_a_tool_does() {
        let line = |extra: &str| {
            format!(r#"{{"session_id":"c1","workspace":{{"current_dir":"/src"}},"context_window":{{"used_percentage":40}}{extra}}}"#)
        };
        let calm = gauge_from_json("agy", Some("p".into()), line("").as_bytes()).unwrap();
        assert_eq!(calm.agent, "agy");
        assert_eq!(calm.mapped.status, None);
        assert_eq!(calm.gauges.as_ref().unwrap().context_pct, Some(40));
        let asked = line(r#","tool_confirmation_pending":true"#);
        let waiting = gauge_from_json("agy", Some("p".into()), asked.as_bytes()).unwrap();
        assert_eq!(waiting.mapped.status, Some(crate::status::AgentStatus::Waiting));
        assert_eq!(waiting.mapped.session_id.as_deref(), Some("c1"));
        let claude = gauge_from_json("claude", Some("p".into()), asked.as_bytes()).unwrap();
        assert_eq!(claude.mapped.status, None, "only Antigravity's says so");
    }

    #[test]
    fn parses_a_codex_event() {
        let body = br#"{"hook_event_name":"PermissionRequest"}"#;
        let got = from_json(Some("pane-c".into()), Some("codex".into()), body)
            .unwrap()
            .unwrap();
        assert_eq!(got.pane_id, "pane-c");
        assert_eq!(got.agent, "codex");
        assert_eq!(got.mapped.status, Some(crate::status::AgentStatus::Waiting));
    }

    #[test]
    fn parses_codex_cwd_without_pane_header() {
        let body =
            br#"{"hookEventName":"UserPromptSubmit","cwd":"/src/rimworld","sessionId":"s1"}"#;
        let got = from_json(None, Some("codex".into()), body).unwrap().unwrap();
        assert!(got.pane_id.is_empty());
        assert_eq!(got.cwd.as_deref(), Some("/src/rimworld"));
        assert_eq!(got.agent, "codex");
    }

    #[test]
    fn retargets_codex_hook_when_header_cwd_disagrees() {
        let harness = std::path::Path::new("/src/harness");
        let rim = std::path::Path::new("/src/rimworld");
        let leaves = [
            HookLeaf {
                id: "ws-harness",
                path: harness,
                agent: Some("grok"),
                session_id: Some("g-sid"),
            },
            HookLeaf {
                id: "ws-main-11",
                path: rim,
                agent: Some("codex"),
                session_id: None,
            },
            HookLeaf {
                id: "ws-main-11-p",
                path: rim,
                agent: None,
                session_id: None,
            },
        ];
        let got = resolve_hook_target(
            Some("ws-harness"),
            Some(harness),
            Some(rim),
            Some("s1"),
            "codex",
            &leaves,
        );
        assert_eq!(got.as_deref(), Some("ws-main-11"));
    }

    #[test]
    fn keeps_header_when_cwd_matches() {
        let rim = std::path::Path::new("/src/rimworld");
        let leaves = [HookLeaf {
            id: "ws-main-11",
            path: rim,
            agent: Some("codex"),
            session_id: None,
        }];
        let got = resolve_hook_target(
            Some("ws-main-11"),
            Some(rim),
            Some(rim),
            None,
            "codex",
            &leaves,
        );
        assert_eq!(got.as_deref(), Some("ws-main-11"));
    }

    #[test]
    fn a_hook_stays_on_its_pane_when_its_agent_moved_folder() {
        let repo = std::path::Path::new("/src/repo");
        let tree = std::path::Path::new("/src/repo/.worktrees/x");
        let leaves = [HookLeaf {
            id: "ws-other",
            path: tree,
            agent: Some("claude"),
            session_id: Some("other-sid"),
        }];
        for agent in ["claude", "grok"] {
            let got = resolve_hook_target(
                Some("ws-own"),
                Some(repo),
                Some(tree),
                Some("own-sid"),
                agent,
                &leaves,
            );
            assert_eq!(got.as_deref(), Some("ws-own"), "{agent}");
        }
    }

    #[test]
    fn a_pane_not_listed_yet_takes_no_other_sessions_place() {
        let repo = std::path::Path::new("/src/repo");
        let leaves = [
            HookLeaf {
                id: "ws-first",
                path: repo,
                agent: Some("claude"),
                session_id: Some("first-sid"),
            },
            HookLeaf {
                id: "ws-second",
                path: repo,
                agent: None,
                session_id: None,
            },
        ];
        for agent in ["claude", "grok"] {
            let got =
                resolve_hook_target(None, None, Some(repo), Some("new-sid"), agent, &leaves);
            assert_eq!(got, None, "{agent}");
        }
    }

    #[test]
    fn a_session_id_finds_its_pane_without_a_header() {
        let repo = std::path::Path::new("/src/repo");
        let leaves = [
            HookLeaf {
                id: "ws-first",
                path: repo,
                agent: Some("claude"),
                session_id: Some("first-sid"),
            },
            HookLeaf {
                id: "ws-second",
                path: repo,
                agent: Some("claude"),
                session_id: Some("second-sid"),
            },
        ];
        let got =
            resolve_hook_target(None, None, Some(repo), Some("second-sid"), "claude", &leaves);
        assert_eq!(got.as_deref(), Some("ws-second"));
    }

    #[test]
    fn parses_bare_json_envelope() {
        let raw = br#"{"paneId":"p2","hookEventName":"Stop"}"#;
        let got = from_json(None, None, raw).unwrap().unwrap();
        assert_eq!(got.pane_id, "p2");
        assert_eq!(got.agent, "grok");
        assert_eq!(got.mapped.status, Some(crate::status::AgentStatus::Done));
    }
}

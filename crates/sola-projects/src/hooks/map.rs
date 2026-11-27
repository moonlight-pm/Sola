//! Grok / Codex / Claude / Antigravity hook events → status.

use serde_json::{Value, json};

use crate::status::AgentStatus;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MappedHook {
    pub status: Option<AgentStatus>,
    pub clear_turn: bool,
    /// Lead events that may take the pane from a previous session
    /// (`session_start`, `user_prompt_submit`). Grok does not fire
    /// those for a subagent's own session.
    pub claim: bool,
    pub session_end: bool,
    pub compacted: bool,
    pub prompt: Option<String>,
    pub tool: Option<String>,
    pub session_id: Option<String>,
}

/// Map a Grok stdin JSON envelope. Unknown / child-only events return `None`.
pub fn map_grok(payload: &Value) -> Option<MappedHook> {
    map_payload(payload, "grok")
}

/// Codex lifecycle events. Same vocab as Grok, plus permission / interrupt.
pub fn map_codex(payload: &Value) -> Option<MappedHook> {
    map_payload(payload, "codex")
}

/// Claude Code lifecycle events. Same vocab; `SessionStart` `source=compact`
/// is a compaction, and `agent_id` marks a subagent hook.
pub fn map_claude(payload: &Value) -> Option<MappedHook> {
    map_payload(payload, "claude")
}

/// Antigravity's (`agy`) events, once [`flatten_agy`] has put them in the
/// same vocabulary.
pub fn map_agy(payload: &Value) -> Option<MappedHook> {
    map_payload(payload, "agy")
}

/// An Antigravity hook line's payload (`{"hook_event_name", "payload"}`,
/// the event named by our hook's command) in the fields the others use:
/// `conversationId` is the session, `cwd` (else the first of
/// `workspacePaths`) the cwd, `toolCall` the tool, `lastUserInput` the
/// prompt. A turn's first model call (`PreInvocation`, `invocationNum` 0,
/// or 1 if it counts from 1: a second claim by the same conversation is
/// nothing) is its prompt's submission; a later one is work.
pub fn flatten_agy(wrapped: &Value) -> Value {
    let p = &wrapped["payload"];
    let event = wrapped["hook_event_name"].as_str().unwrap_or_default();
    let event = match (event, p["invocationNum"].as_u64()) {
        ("PreInvocation", Some(0 | 1)) => "UserPromptSubmit",
        (e, _) => e,
    };
    let cwd = if p["cwd"].is_string() { &p["cwd"] } else { &p["workspacePaths"][0] };
    json!({
        "hook_event_name": event,
        "session_id": p["conversationId"],
        "cwd": cwd,
        "prompt": p["lastUserInput"],
        "tool_name": p["toolCall"]["name"],
        "tool_input": p["toolCall"]["args"],
    })
}

pub fn map_agent(agent: &str, payload: &Value) -> Option<MappedHook> {
    if agent.eq_ignore_ascii_case("agy") {
        map_agy(payload)
    } else if agent.eq_ignore_ascii_case("codex") {
        map_codex(payload)
    } else if agent.eq_ignore_ascii_case("claude") {
        map_claude(payload)
    } else {
        map_grok(payload)
    }
}

fn map_payload(payload: &Value, kind: &str) -> Option<MappedHook> {
    let event = event_name(payload);
    if event.is_empty() {
        return None;
    }
    // Child CLIs inherit SOLA_PANE_ID; their stop must not mark the parent.
    if matches!(
        event.as_str(),
        "subagent_start" | "subagent_stop" | "subagent_end"
    ) {
        return None;
    }
    // SessionEnd / Stop / tool events from a child session carry this.
    if string_field(payload, &["subagentType", "subagent_type"]).is_some() {
        return None;
    }
    // Claude tool hooks inside a subagent set `agent_id`. A main session
    // started with `--agent` sets `agent_type` only and must still map.
    if string_field(payload, &["agent_id", "agentId"]).is_some() {
        return None;
    }

    let session_id = string_field(payload, &["sessionId", "session_id"]);
    let prompt = string_field(payload, &["prompt", "userPrompt", "user_prompt"]);
    let tool = string_field(payload, &["toolName", "tool_name", "name"]);

    if event == "session_start" {
        // Codex fires SessionStart with source=compact mid-turn after a
        // compact. That is not a new session — do not idle the ring.
        let source = string_field(payload, &["source"]).unwrap_or_default();
        if matches!(kind, "codex" | "claude") && normalize_event(&source) == "compact" {
            return Some(MappedHook {
                status: None,
                clear_turn: false,
                claim: false,
                session_end: false,
                compacted: true,
                prompt: None,
                tool: None,
                session_id,
            });
        }
        return Some(MappedHook {
            status: None,
            clear_turn: true,
            claim: true,
            session_end: false,
            compacted: false,
            prompt: None,
            tool: None,
            session_id,
        });
    }
    if event == "post_compact" {
        return Some(MappedHook {
            status: None,
            clear_turn: false,
            claim: false,
            session_end: false,
            compacted: true,
            prompt: None,
            tool: None,
            session_id,
        });
    }

    let status = if matches!(
        event.as_str(),
        "user_prompt_submit" | "post_tool_use" | "post_tool_use_failure" | "pre_invocation"
    ) {
        Some(AgentStatus::Working)
    } else if event == "pre_tool_use" {
        if is_ask_user(tool.as_deref()) {
            Some(AgentStatus::Waiting)
        } else {
            Some(AgentStatus::Working)
        }
    } else if event == "permission_request" {
        Some(AgentStatus::Waiting)
    } else if matches!(
        event.as_str(),
        "stop" | "session_end" | "stop_failure" | "stop_cancelled" | "interrupt"
    ) {
        Some(AgentStatus::Done)
    } else if event == "notification" {
        map_notification(payload)
    } else {
        None
    };

    status.map(|status| MappedHook {
        status: Some(status),
        clear_turn: false,
        claim: event == "user_prompt_submit",
        session_end: event == "session_end",
        compacted: false,
        prompt: if event == "notification" {
            None
        } else {
            prompt
        },
        tool,
        session_id,
    })
}

fn map_notification(payload: &Value) -> Option<AgentStatus> {
    let ntype = string_field(payload, &["notificationType", "notification_type", "type"])
        .unwrap_or_default();
    let message = string_field(payload, &["message"]).unwrap_or_default();
    let level = string_field(payload, &["level"]).unwrap_or_default();
    let ntype_n = normalize_event(&ntype);
    let msg = message.to_ascii_lowercase();

    if ntype_n == "permission_prompt"
        && msg.trim() == "tool permission requested"
        && (level.is_empty() || level.eq_ignore_ascii_case("info"))
    {
        return None;
    }
    if ntype_n == "agent_needs_input"
        || ntype_n == "elicitation_dialog"
        || ntype_n == "elicitation_url_dialog"
    {
        return Some(AgentStatus::Waiting);
    }
    if ntype_n == "idle_prompt" || msg.contains("type your message") || msg.contains("enter send") {
        return Some(AgentStatus::Done);
    }
    if ntype_n == "permission_prompt"
        || msg.contains("permission")
        || msg.contains("approval")
        || msg.contains("needs your")
        || msg.contains("question")
    {
        return Some(AgentStatus::Waiting);
    }
    None
}

pub fn event_name(payload: &Value) -> String {
    string_field(payload, &["hookEventName", "hook_event_name"])
        .map(|s| normalize_event(&s))
        .unwrap_or_default()
}

pub fn normalize_event(name: &str) -> String {
    let mut out = String::new();
    let chars: Vec<char> = name.trim().chars().collect();
    for (i, c) in chars.iter().enumerate() {
        if (*c == '-' || c.is_whitespace()) && !out.ends_with('_') {
            out.push('_');
            continue;
        }
        if c.is_uppercase() && i > 0 && chars[i - 1].is_lowercase() && !out.ends_with('_') {
            out.push('_');
        }
        out.push(c.to_ascii_lowercase());
    }
    out
}

fn is_ask_user(tool: Option<&str>) -> bool {
    let Some(name) = tool else {
        return false;
    };
    let norm: String = name
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect();
    // Antigravity's: `ask_question`, and `ask_permission` (it asks before
    // acting, not a tool's confirmation).
    matches!(norm.as_str(), "askuserquestion" | "requestuserinput" | "askquestion" | "askpermission")
}

fn string_field(payload: &Value, keys: &[&str]) -> Option<String> {
    for key in keys {
        if let Some(s) = payload.get(*key).and_then(|v| v.as_str()) {
            let t = s.trim();
            if !t.is_empty() {
                return Some(t.to_string());
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn map(v: Value) -> Option<MappedHook> {
        map_grok(&v)
    }

    #[test]
    fn grok_events_map_first() {
        assert!(
            map(json!({"hookEventName": "PostCompact"}))
                .unwrap()
                .compacted
        );
        assert_eq!(
            map(json!({"hookEventName": "UserPromptSubmit"}))
                .unwrap()
                .status,
            Some(AgentStatus::Working)
        );
        assert_eq!(
            map(json!({"hookEventName": "PreToolUse", "toolName": "read_file"}))
                .unwrap()
                .status,
            Some(AgentStatus::Working)
        );
        assert_eq!(
            map(json!({"hookEventName": "PreToolUse", "toolName": "ask_user_question"}))
                .unwrap()
                .status,
            Some(AgentStatus::Waiting)
        );
        assert_eq!(
            map(json!({"hookEventName": "Stop"})).unwrap().status,
            Some(AgentStatus::Done)
        );
        assert_eq!(
            map(json!({"hookEventName": "StopFailure"})).unwrap().status,
            Some(AgentStatus::Done)
        );
        assert!(
            map(json!({"hookEventName": "SessionStart"}))
                .unwrap()
                .clear_turn
        );
        assert!(map(json!({"hookEventName": "SessionStart"})).unwrap().claim);
        assert!(
            map(json!({"hookEventName": "SessionStart"}))
                .unwrap()
                .status
                .is_none()
        );
        assert!(
            map(json!({"hookEventName": "UserPromptSubmit"}))
                .unwrap()
                .claim
        );
        assert_eq!(
            map(json!({"hookEventName": "StopCancelled"}))
                .unwrap()
                .status,
            Some(AgentStatus::Done)
        );
    }

    #[test]
    fn child_subagent_does_not_map() {
        assert!(map(json!({"hookEventName": "SubagentStop"})).is_none());
        assert!(map(json!({"hookEventName": "subagent_start"})).is_none());
        assert!(
            map(json!({
                "hookEventName": "SessionEnd",
                "sessionId": "child",
                "subagentType": "explore"
            }))
            .is_none()
        );
        assert!(
            map(json!({
                "hookEventName": "Stop",
                "sessionId": "child",
                "subagentType": "explore"
            }))
            .is_none()
        );
    }

    #[test]
    fn routine_permission_prompt_ignored() {
        assert!(
            map(json!({
                "hookEventName": "Notification",
                "notificationType": "permission_prompt",
                "message": "Tool permission requested",
                "level": "info"
            }))
            .is_none()
        );
    }

    #[test]
    fn idle_notification_is_done() {
        assert_eq!(
            map(json!({
                "hookEventName": "Notification",
                "notificationType": "idle_prompt",
                "message": "Type your message"
            }))
            .unwrap()
            .status,
            Some(AgentStatus::Done)
        );
    }

    #[test]
    fn snake_and_camel_event_names() {
        assert_eq!(normalize_event("StopFailure"), "stop_failure");
        assert_eq!(normalize_event("pre_tool_use"), "pre_tool_use");
        assert_eq!(normalize_event("UserPromptSubmit"), "user_prompt_submit");
    }

    #[test]
    fn codex_permission_and_interrupt() {
        assert_eq!(
            map_codex(&json!({"hook_event_name": "PermissionRequest"}))
                .unwrap()
                .status,
            Some(AgentStatus::Waiting)
        );
        assert_eq!(
            map_codex(&json!({"hook_event_name": "Interrupt"}))
                .unwrap()
                .status,
            Some(AgentStatus::Done)
        );
        assert_eq!(
            map_codex(&json!({"hookEventName": "Stop"})).unwrap().status,
            Some(AgentStatus::Done)
        );
        let compact = map_codex(&json!({
            "hook_event_name": "SessionStart",
            "source": "compact"
        }))
        .unwrap();
        assert!(compact.compacted);
        assert!(!compact.clear_turn);
        let start = map_codex(&json!({
            "hook_event_name": "SessionStart",
            "source": "startup"
        }))
        .unwrap();
        assert!(start.clear_turn);
        assert!(start.claim);
    }

    fn agy(event: &str, payload: Value) -> Option<MappedHook> {
        map_agy(&flatten_agy(&json!({"hook_event_name": event, "payload": payload})))
    }

    #[test]
    fn agy_events_map() {
        let base = json!({
            "conversationId": "c1",
            "workspacePaths": ["/src"],
            "cwd": "/src/sub",
            "lastUserInput": "fix it",
        });
        let start = agy("SessionStart", base.clone()).unwrap();
        assert!(start.claim && start.clear_turn && start.status.is_none());
        assert_eq!(start.session_id.as_deref(), Some("c1"));
        for n in [0, 1] {
            let mut first = base.clone();
            first["invocationNum"] = json!(n);
            let turn = agy("PreInvocation", first).unwrap();
            assert!(turn.claim, "a turn's first model call claims, as a prompt does");
            assert_eq!(turn.status, Some(AgentStatus::Working));
            assert_eq!(turn.prompt.as_deref(), Some("fix it"));
        }
        let mut later = base.clone();
        later["invocationNum"] = json!(3);
        let work = agy("PreInvocation", later).unwrap();
        assert!(!work.claim);
        assert_eq!(work.status, Some(AgentStatus::Working));
        let mut tool = base.clone();
        tool["toolCall"] = json!({"id": "t1", "name": "run_command", "args": {"CommandLine": "ls"}});
        let post = agy("PostToolUse", tool).unwrap();
        assert_eq!(post.status, Some(AgentStatus::Working));
        assert_eq!(post.tool.as_deref(), Some("run_command"));
        let mut stop = base.clone();
        stop["terminationReason"] = json!("NO_TOOL_CALL");
        assert_eq!(agy("Stop", stop).unwrap().status, Some(AgentStatus::Done));
        assert!(agy("PostInvocation", base.clone()).is_none());
        assert!(agy("", base).is_none());
        let flat = flatten_agy(&json!({"hook_event_name": "Stop", "payload": {"workspacePaths": ["/w"]}}));
        assert_eq!(flat["cwd"], "/w", "without cwd, the workspace");
        let flat = flatten_agy(&json!({"hook_event_name": "Stop", "payload": {"cwd": "/c", "workspacePaths": ["/w"]}}));
        assert_eq!(flat["cwd"], "/c");
    }

    #[test]
    fn claude_compact_permission_and_subagent() {
        let compact = map_claude(&json!({
            "hook_event_name": "SessionStart",
            "source": "compact",
            "session_id": "sid"
        }))
        .unwrap();
        assert!(compact.compacted);
        assert!(!compact.clear_turn);
        assert_eq!(
            map_claude(&json!({
                "hook_event_name": "PermissionRequest",
                "session_id": "sid"
            }))
            .unwrap()
            .status,
            Some(AgentStatus::Waiting)
        );
        assert_eq!(
            map_claude(&json!({
                "hook_event_name": "PreToolUse",
                "tool_name": "AskUserQuestion",
                "session_id": "sid"
            }))
            .unwrap()
            .status,
            Some(AgentStatus::Waiting)
        );
        assert_eq!(
            map_claude(&json!({
                "hook_event_name": "StopFailure",
                "session_id": "sid"
            }))
            .unwrap()
            .status,
            Some(AgentStatus::Done)
        );
        assert!(
            map_claude(&json!({
                "hook_event_name": "PreToolUse",
                "tool_name": "Bash",
                "session_id": "child",
                "agent_id": "agent-1",
                "agent_type": "Explore"
            }))
            .is_none()
        );
        assert_eq!(
            map_claude(&json!({
                "hook_event_name": "Notification",
                "notification_type": "agent_needs_input",
                "session_id": "sid"
            }))
            .unwrap()
            .status,
            Some(AgentStatus::Waiting)
        );
        let start = map_claude(&json!({
            "hook_event_name": "SessionStart",
            "source": "startup",
            "session_id": "sid",
            "agent_type": "reviewer"
        }))
        .unwrap();
        assert!(start.claim);
        assert!(start.clear_turn);
    }
}

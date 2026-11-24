//! Grok: write `sola-status.json` next to Orca's file (never touch
//! `orca-status.json`). Codex: merge Sola status handlers into
//! `~/.codex/hooks.json` without dropping Impeccable (or other) groups.
//! Claude: merge the same handlers into `~/.claude/settings.json`
//! without dropping permissions, plugins, or other hooks. Antigravity
//! (`agy`): our own named hook in `~/.gemini/config/hooks.json` (each named
//! hook there is its own entry; the others stay), and its status line in
//! `~/.gemini/antigravity-cli/settings.json` unless you have one.

use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::machine::Machine;

const SCRIPT_NAME: &str = "grok-hook.sh";
const CODEX_SCRIPT_NAME: &str = "codex-hook.sh";
const CLAUDE_SCRIPT_NAME: &str = "claude-hook.sh";
/// Claude's status line command ([`crate::gauges`]).
const CLAUDE_STATUS_SCRIPT_NAME: &str = "claude-status.sh";
const AGY_SCRIPT_NAME: &str = "agy-hook.sh";
/// Antigravity's status line command: its gauges, and whether a tool waits
/// on your confirmation (no hook says so).
const AGY_STATUS_SCRIPT_NAME: &str = "agy-status.sh";
/// Our entry's name in Antigravity's `hooks.json`.
const AGY_HOOK_NAME: &str = "sola-projects";
/// Antigravity's events, each with the handler its command runs. Its
/// payloads name no event, so the command does. `PreInvocation` is before
/// each model call; `PreToolUse` and `PostToolUse` take a matcher.
const AGY_EVENTS: &[&str] = &["SessionStart", "PreInvocation", "PreToolUse", "PostToolUse", "Stop"];
const HOOK_FILE: &str = "sola-status.json";
const CODEX_HOOK_MARK: &str = "codex-hook.sh";
const CLAUDE_HOOK_MARK: &str = "claude-hook.sh";
const CODEX_EVENTS: &[&str] = &[
    "SessionStart",
    "SessionEnd",
    "UserPromptSubmit",
    "PreToolUse",
    "PostToolUse",
    "PermissionRequest",
    "Stop",
    "Interrupt",
    "PostCompact",
];
const CLAUDE_EVENTS: &[&str] = &[
    "SessionStart",
    "SessionEnd",
    "UserPromptSubmit",
    "PreToolUse",
    "PostToolUse",
    "PostToolUseFailure",
    "PermissionRequest",
    "Stop",
    "StopFailure",
    "PostCompact",
    "Notification",
];

pub struct HookPaths {
    pub grok_hooks_dir: PathBuf,
    pub script_path: PathBuf,
    pub codex_hooks_json: PathBuf,
    pub codex_script_path: PathBuf,
    pub claude_settings_json: PathBuf,
    pub claude_script_path: PathBuf,
    pub claude_status_script_path: PathBuf,
    pub agy_hooks_json: PathBuf,
    pub agy_settings_json: PathBuf,
    pub agy_script_path: PathBuf,
    pub agy_status_script_path: PathBuf,
}

impl HookPaths {
    pub fn live() -> Self {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        let grok_root = std::env::var_os("GROK_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".grok"));
        let codex_root = std::env::var_os("CODEX_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".codex"));
        let claude_root = std::env::var_os("CLAUDE_CONFIG_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".claude"));
        let cfg = crate::paths::config_dir();
        Self {
            grok_hooks_dir: grok_root.join("hooks"),
            script_path: cfg.join(SCRIPT_NAME),
            codex_hooks_json: codex_root.join("hooks.json"),
            codex_script_path: cfg.join(CODEX_SCRIPT_NAME),
            claude_settings_json: claude_root.join("settings.json"),
            claude_script_path: cfg.join(CLAUDE_SCRIPT_NAME),
            claude_status_script_path: cfg.join(CLAUDE_STATUS_SCRIPT_NAME),
            agy_hooks_json: home.join(".gemini/config/hooks.json"),
            agy_settings_json: home.join(crate::machine::AGY_HOME).join("settings.json"),
            agy_script_path: cfg.join(AGY_SCRIPT_NAME),
            agy_status_script_path: cfg.join(AGY_STATUS_SCRIPT_NAME),
        }
    }
}

impl HookPaths {
    /// Where hooks go on another computer: the agents' homes there, and
    /// our scripts in `~/.config/sola/remote/` (a Sola there keeps its own
    /// in `projects/`; both append to that computer's hook log).
    pub fn remote(r: &crate::machine::Remote) -> Self {
        let cfg = r.home.join(".config/sola/remote");
        Self {
            grok_hooks_dir: r.grok_home.join("hooks"),
            script_path: cfg.join(SCRIPT_NAME),
            codex_hooks_json: r.codex_home.join("hooks.json"),
            codex_script_path: cfg.join(CODEX_SCRIPT_NAME),
            claude_settings_json: r.claude_home.join("settings.json"),
            claude_script_path: cfg.join(CLAUDE_SCRIPT_NAME),
            claude_status_script_path: cfg.join(CLAUDE_STATUS_SCRIPT_NAME),
            agy_hooks_json: r.home.join(".gemini/config/hooks.json"),
            agy_settings_json: r.home.join(crate::machine::AGY_HOME).join("settings.json"),
            agy_script_path: cfg.join(AGY_SCRIPT_NAME),
            agy_status_script_path: cfg.join(AGY_STATUS_SCRIPT_NAME),
        }
    }
}

/// Idempotent: rewrite our scripts + hook files. Leave Orca, Impeccable,
/// and the rest of Claude settings alone.
pub fn install(paths: &HookPaths) -> Result<(), String> {
    install_on(&Machine::Local, paths)
}

/// [`install`] on `m` (this computer, or another a link reaches).
pub fn install_on(m: &Machine, paths: &HookPaths) -> Result<(), String> {
    install_grok(m, paths)?;
    install_codex(m, paths)?;
    install_claude(m, paths)?;
    install_agy(m, paths)?;
    Ok(())
}

fn install_grok(m: &Machine, paths: &HookPaths) -> Result<(), String> {
    if let Some(dir) = paths.script_path.parent() {
        m.mkdir_p(dir)?;
    }
    m.mkdir_p(&paths.grok_hooks_dir)?;
    write_executable(m, &paths.script_path, &hook_script("grok"))?;
    let hook_json = grok_hook_json(&paths.script_path);
    m.write(&paths.grok_hooks_dir.join(HOOK_FILE), hook_json.as_bytes(), None)?;
    Ok(())
}

fn install_codex(m: &Machine, paths: &HookPaths) -> Result<(), String> {
    if let Some(dir) = paths.codex_script_path.parent() {
        m.mkdir_p(dir)?;
    }
    if let Some(dir) = paths.codex_hooks_json.parent() {
        m.mkdir_p(dir)?;
    }
    write_executable(m, &paths.codex_script_path, &hook_script("codex"))?;
    let command = hook_command(&paths.codex_script_path);
    merge_json_file(m, &paths.codex_hooks_json, |doc| merge_codex_hooks(doc, &command))
}

fn install_claude(m: &Machine, paths: &HookPaths) -> Result<(), String> {
    if let Some(dir) = paths.claude_script_path.parent() {
        m.mkdir_p(dir)?;
    }
    if let Some(dir) = paths.claude_settings_json.parent() {
        m.mkdir_p(dir)?;
    }
    write_executable(m, &paths.claude_script_path, &hook_script("claude"))?;
    write_executable(m, &paths.claude_status_script_path, &status_script("gauge", CLAUDE_GAUGE_KEYS))?;
    let command = hook_command(&paths.claude_script_path);
    let status_command = hook_command(&paths.claude_status_script_path);
    merge_json_file(m, &paths.claude_settings_json, |doc| {
        merge_claude_status_line(merge_claude_hooks(doc, &command), &status_command)
    })
}

fn install_agy(m: &Machine, paths: &HookPaths) -> Result<(), String> {
    for file in [&paths.agy_script_path, &paths.agy_hooks_json, &paths.agy_settings_json] {
        if let Some(dir) = file.parent() {
            m.mkdir_p(dir)?;
        }
    }
    write_executable(m, &paths.agy_script_path, &agy_hook_script())?;
    write_executable(m, &paths.agy_status_script_path, &status_script("gauge-agy", AGY_GAUGE_KEYS))?;
    let hooks = |doc| merge_agy_hooks(doc, &paths.agy_script_path);
    merge_json_file(m, &paths.agy_hooks_json, hooks)?;
    let status_command = hook_command(&paths.agy_status_script_path);
    merge_json_file(m, &paths.agy_settings_json, |doc| merge_agy_status_line(doc, &status_command))
}

/// Read `path` (nothing there: `{}`), `merge` it, and write it back if that
/// changed it. A file that is not JSON is left alone.
fn merge_json_file(m: &Machine, path: &Path, merge: impl FnOnce(Value) -> Value) -> Result<(), String> {
    let existing = m.read_to_string(path).unwrap_or_default();
    let parsed = if existing.trim().is_empty() {
        json!({})
    } else {
        match serde_json::from_str::<Value>(&existing) {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!(path = %path.display(), "not JSON ({e}); leaving it alone");
                return Ok(());
            }
        }
    };
    write_json_if_changed(m, path, &merge(parsed), &existing)
}

/// Our named hook in Antigravity's `hooks.json`, rewritten whole; every
/// other named hook stays. `PreToolUse` answers `allow`, which leaves the
/// call to the next hook or Antigravity's own policy (it never approves
/// one); the other events answer `{}`.
pub fn merge_agy_hooks(mut doc: Value, script: &Path) -> Value {
    let Some(map) = doc.as_object_mut() else {
        return doc;
    };
    let mut events = serde_json::Map::new();
    for event in AGY_EVENTS {
        let handler = json!({
            "type": "command",
            "command": agy_hook_command(script, event),
            "timeout": 5,
        });
        let entry = if event.ends_with("ToolUse") {
            json!([{ "matcher": "*", "hooks": [handler] }])
        } else {
            json!([handler])
        };
        events.insert((*event).to_string(), entry);
    }
    map.insert(AGY_HOOK_NAME.into(), Value::Object(events));
    doc
}

/// What an Antigravity hook prints for `event`.
fn agy_reply(event: &str) -> &'static str {
    if event == "PreToolUse" { r#"{"decision":"allow"}"# } else { "{}" }
}

/// [`hook_command`] for Antigravity: the event as the script's argument,
/// and its reply even when the script is gone.
fn agy_hook_command(script: &Path, event: &str) -> String {
    format!(
        "if [ -f '{script}' ] && [ -r '{script}' ] && [ -x '{script}' ]; then /bin/sh '{script}' {event}; else {{ command -p cat 2>/dev/null || cat; }} >/dev/null 2>&1; printf '%s' '{reply}'; fi",
        script = script.display(),
        reply = agy_reply(event),
    )
}

/// Antigravity's `statusLine` runs our status script below its own (it
/// prints nothing) — unless you have one of your own, which stays.
pub fn merge_agy_status_line(mut doc: Value, command: &str) -> Value {
    let Some(map) = doc.as_object_mut() else {
        return doc;
    };
    let ours = map
        .get("statusLine")
        .and_then(|s| s.get("command"))
        .and_then(|c| c.as_str())
        .is_none_or(|c| is_marked(c, AGY_STATUS_SCRIPT_NAME));
    if ours {
        map.insert(
            "statusLine".into(),
            json!({ "type": "command", "command": command, "stack_with_default": true }),
        );
    }
    doc
}

/// The hook log line for an Antigravity event: its payload names no event,
/// so the script wraps it as `{"hook_event_name": <$1>, "payload": …}`
/// ([`super::map::flatten_agy`]). It always answers (see [`agy_reply`]).
fn agy_hook_script() -> String {
    format!(
        r#"#!/bin/sh
payload=$({{ command -p cat 2>/dev/null || cat; }})
event="${{1:-}}"
reply='{{}}'
[ "$event" = PreToolUse ] && reply='{allow}'
pane="${{SOLA_PANE_ID:-}}"
log="$HOME/{rel}"
if [ -n "$payload" ] && [ -n "$event" ] && mkdir -p "${{log%/*}}" 2>/dev/null; then
  if [ "$(wc -c < "$log" 2>/dev/null || echo 0)" -gt 8388608 ]; then
    mv -f "$log" "$log.1" 2>/dev/null
  fi
  {{
    command -v flock >/dev/null 2>&1 && flock 9
    printf 'agy\t%s\t' "$pane"
    {{ printf '{{"hook_event_name":"%s","payload":' "$event"; printf '%s' "$payload"; printf '}}'; }} | base64 | tr -d '\n'
    printf '\n'
  }} 9>>"$log" >&9 2>/dev/null
fi
printf '%s' "$reply"
exit 0
"#,
        rel = super::log::REL,
        allow = agy_reply("PreToolUse"),
    )
}

/// Claude's `statusLine` runs our status script ([`crate::gauges`]) —
/// unless you have one of your own, which stays.
pub fn merge_claude_status_line(mut doc: Value, command: &str) -> Value {
    let Some(map) = doc.as_object_mut() else {
        return doc;
    };
    let ours = map
        .get("statusLine")
        .and_then(|s| s.get("command"))
        .and_then(|c| c.as_str())
        .is_none_or(|c| is_marked(c, CLAUDE_STATUS_SCRIPT_NAME));
    if ours {
        map.insert("statusLine".into(), json!({ "type": "command", "command": command }));
    }
    doc
}

/// What Claude's status line says that the bar shows: the context's use,
/// the limits, effort, fast mode, the model.
const CLAUDE_GAUGE_KEYS: &str = "used_percentage|context_window_size|level|fast_mode|used_usd|limit_usd|id";
/// Antigravity's: the context's use, the model and its effort, and a tool
/// waiting on your confirmation (the field is there only while one is).
const AGY_GAUGE_KEYS: &str = "used_percentage|context_window_size|display_name|effort|tool_confirmation_pending";

/// A status line command: the payload to this computer's hook log as a
/// `tag` line when one of the fields named `keys` changed, else nothing.
/// Prints nothing (Claude's own status line stays empty; Antigravity's is
/// stacked under its own). The last figures per session sit beside the
/// log, in `gauges/`.
fn status_script(tag: &str, keys: &str) -> String {
    format!(
        r#"#!/bin/sh
payload=$({{ command -p cat 2>/dev/null || cat; }})
[ -z "$payload" ] && exit 0
pane="${{SOLA_PANE_ID:-}}"
log="$HOME/{rel}"
dir="${{log%/*}}"
mkdir -p "$dir/gauges" 2>/dev/null || exit 0
sid=$(printf '%s' "$payload" | grep -o '"session_id": *"[^"]*"' | head -n 1 | cut -d'"' -f4)
[ -z "$sid" ] && exit 0
sig=$(printf '%s' "$payload" | grep -o -E '"({keys})": *("[^"]*"|[0-9.]+|true|false)' | tr -d '\n')
last="$dir/gauges/$sid"
[ "$(cat "$last" 2>/dev/null)" = "$sig" ] && exit 0
printf '%s' "$sig" > "$last"
if [ -f "$log" ] && [ "$(wc -c < "$log")" -gt 8388608 ]; then
  mv -f "$log" "$log.1" 2>/dev/null
fi
{{
  command -v flock >/dev/null 2>&1 && flock 9
  printf '{tag}\t%s\t' "$pane"
  printf '%s' "$payload" | base64 | tr -d '\n'
  printf '\n'
}} 9>>"$log" >&9 2>/dev/null
exit 0
"#,
        rel = super::log::REL,
        tag = tag,
        keys = keys,
    )
}

fn write_json_if_changed(
    m: &Machine,
    path: &Path,
    merged: &Value,
    existing: &str,
) -> Result<(), String> {
    let Ok(parsed) = serde_json::from_str::<Value>(existing) else {
        let text = serde_json::to_string_pretty(merged).unwrap_or_else(|_| "{}".into());
        return m.write(path, format!("{text}\n").as_bytes(), None);
    };
    if &parsed == merged {
        return Ok(());
    }
    let text = serde_json::to_string_pretty(merged).unwrap_or_else(|_| existing.to_string());
    m.write(path, format!("{text}\n").as_bytes(), None)
}

fn write_executable(m: &Machine, path: &Path, contents: &str) -> Result<(), String> {
    m.write(path, contents.as_bytes(), Some(0o755))
}

fn is_marked(command: &str, mark: &str) -> bool {
    command.contains(mark)
}

fn our_handler(command: &str) -> Value {
    json!({
        "type": "command",
        "command": command,
        "timeout": 3,
        "async": true,
        "statusMessage": "Sola Projects status"
    })
}

pub fn merge_codex_hooks(doc: Value, command: &str) -> Value {
    merge_status_hooks(doc, CODEX_EVENTS, command, CODEX_HOOK_MARK)
}

pub fn merge_claude_hooks(doc: Value, command: &str) -> Value {
    merge_status_hooks(doc, CLAUDE_EVENTS, command, CLAUDE_HOOK_MARK)
}

fn merge_status_hooks(mut doc: Value, events: &[&str], command: &str, mark: &str) -> Value {
    if !doc.is_object() {
        doc = json!({});
    }
    {
        let hooks = doc
            .as_object_mut()
            .unwrap()
            .entry("hooks")
            .or_insert_with(|| json!({}));
        if !hooks.is_object() {
            *hooks = json!({});
        }
        let map = hooks.as_object_mut().unwrap();
        for event in events {
            let groups = map.entry((*event).to_string()).or_insert_with(|| json!([]));
            if !groups.is_array() {
                *groups = json!([]);
            }
            let arr = groups.as_array_mut().unwrap();
            let mut found = false;
            for group in arr.iter_mut() {
                let Some(hooks_arr) = group.get_mut("hooks").and_then(|v| v.as_array_mut()) else {
                    continue;
                };
                if let Some(h) = hooks_arr.iter_mut().find(|h| {
                    h.get("command")
                        .and_then(|c| c.as_str())
                        .is_some_and(|command| is_marked(command, mark))
                }) {
                    *h = our_handler(command);
                    found = true;
                    break;
                }
            }
            if !found {
                arr.push(json!({ "hooks": [our_handler(command)] }));
            }
        }
    }
    doc
}

#[cfg(test)]
fn orca_hook_path(hooks_dir: &Path) -> PathBuf {
    hooks_dir.join("orca-status.json")
}

fn hook_script(agent: &str) -> String {
    // Drain stdin first (the CLI closes the pipe). Fail-open: no output (a
    // Codex Stop hook wants JSON or nothing on stdout), exit 0. The event
    // goes to this computer's hook log, for every computer watching its
    // sessions ([`super::log`]): one line, the payload in base64, written
    // under a lock and never as an argument (a tool's input can be
    // megabytes). Past 8 MiB the log starts again.
    format!(
        r#"#!/bin/sh
payload=$({{ command -p cat 2>/dev/null || cat; }})
if [ -z "$payload" ]; then
  exit 0
fi
# Pane id may be missing: Codex runs the session in a shared app-server
# whose env is whichever pane started the daemon. The payload cwd is enough
# for Projects to retarget.
pane="${{SOLA_PANE_ID:-}}"
log="$HOME/{rel}"
mkdir -p "${{log%/*}}" 2>/dev/null || exit 0
if [ "$(wc -c < "$log" 2>/dev/null || echo 0)" -gt 8388608 ]; then
  mv -f "$log" "$log.1" 2>/dev/null
fi
{{
  command -v flock >/dev/null 2>&1 && flock 9
  printf '%s\t%s\t' "{agent}" "$pane"
  printf '%s' "$payload" | base64 | tr -d '\n'
  printf '\n'
}} 9>>"$log" >&9 2>/dev/null
exit 0
"#,
        rel = super::log::REL,
    )
}

fn hook_command(script: &Path) -> String {
    format!(
        "if [ -f '{script}' ] && [ -r '{script}' ] && [ -x '{script}' ]; then /bin/sh '{script}'; else {{ command -p cat 2>/dev/null || cat; }} >/dev/null 2>&1 || :; fi",
        script = script.display()
    )
}

fn grok_hook_json(script: &Path) -> String {
    let cmd = hook_command(script);
    let entry = serde_json::json!({
        "hooks": [{ "type": "command", "command": cmd, "timeout": 10 }]
    });
    let tool = serde_json::json!({
        "matcher": ".*",
        "hooks": [{ "type": "command", "command": cmd, "timeout": 10 }]
    });
    let doc = serde_json::json!({
        "hooks": {
            "SessionStart": [entry.clone()],
            "UserPromptSubmit": [entry.clone()],
            "Stop": [entry.clone()],
            "StopFailure": [entry.clone()],
            "StopCancelled": [entry.clone()],
            "SessionEnd": [entry.clone()],
            "PostCompact": [entry.clone()],
            "PreToolUse": [tool.clone()],
            "PostToolUse": [tool.clone()],
            "PostToolUseFailure": [tool],
            "Notification": [entry]
        }
    });
    serde_json::to_string_pretty(&doc).unwrap_or_else(|_| "{}".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn the_hook_script_appends_its_event_to_the_log() {
        let (paths, root) = tmp_paths();
        fs::create_dir_all(root.join("bin")).unwrap();
        let script = root.join("bin").join("hook.sh");
        fs::write(&script, hook_script("claude")).unwrap();
        // A payload far past an argument's limit, and one with newlines.
        let big = format!(r#"{{"hook_event_name":"PreToolUse","x":"{}"}}"#, "a".repeat(300_000));
        for (pane, payload) in [("ws-main", big.as_str()), ("", "{\"a\":\n1}")] {
            let mut child = std::process::Command::new("sh")
                .arg(&script)
                .env("HOME", &root)
                .env("SOLA_PANE_ID", pane)
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            use std::io::Write;
            child.stdin.take().unwrap().write_all(payload.as_bytes()).unwrap();
            let out = child.wait_with_output().unwrap();
            assert!(out.status.success());
            assert!(out.stdout.is_empty(), "a hook prints nothing");
        }
        let log = fs::read_to_string(root.join(super::super::log::REL)).unwrap();
        let lines: Vec<&str> = log.lines().collect();
        assert_eq!(lines.len(), 2);
        let decode = |l: &str| {
            use base64::Engine;
            let b64 = l.splitn(3, '\t').nth(2).unwrap();
            String::from_utf8(base64::engine::general_purpose::STANDARD.decode(b64).unwrap()).unwrap()
        };
        assert!(lines[0].starts_with("claude\tws-main\t"));
        assert_eq!(decode(lines[0]), big);
        assert!(lines[1].starts_with("claude\t\t"));
        assert_eq!(decode(lines[1]), "{\"a\":\n1}");
        let _ = paths;
        let _ = fs::remove_dir_all(&root);
    }

    fn tmp_paths() -> (HookPaths, PathBuf) {
        let n = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("sola-ws-hooks-{n}"));
        let paths = HookPaths {
            grok_hooks_dir: root.join("hooks"),
            script_path: root.join("bin").join(SCRIPT_NAME),
            codex_hooks_json: root.join("codex").join("hooks.json"),
            codex_script_path: root.join("bin").join(CODEX_SCRIPT_NAME),
            claude_settings_json: root.join("claude").join("settings.json"),
            claude_script_path: root.join("bin").join(CLAUDE_SCRIPT_NAME),
            claude_status_script_path: root.join("bin").join(CLAUDE_STATUS_SCRIPT_NAME),
            agy_hooks_json: root.join("gemini/config/hooks.json"),
            agy_settings_json: root.join("gemini/antigravity-cli/settings.json"),
            agy_script_path: root.join("bin").join(AGY_SCRIPT_NAME),
            agy_status_script_path: root.join("bin").join(AGY_STATUS_SCRIPT_NAME),
        };
        (paths, root)
    }

    /// Run `script` with `args`, `payload` on stdin, `HOME` at `root`:
    /// what it printed.
    fn run_script(script: &Path, args: &[&str], root: &Path, pane: &str, payload: &str) -> String {
        use std::io::Write;
        let mut child = std::process::Command::new("sh")
            .arg(script)
            .args(args)
            .env("HOME", root)
            .env("SOLA_PANE_ID", pane)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(payload.as_bytes()).unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success());
        String::from_utf8(out.stdout).unwrap()
    }

    #[test]
    fn the_agy_hook_names_its_event_and_answers() {
        let (paths, root) = tmp_paths();
        install(&paths).unwrap();
        let payload = r#"{"conversationId":"c1","workspacePaths":["/src"],"toolCall":{"name":"run_command"}}"#;
        let said = run_script(&paths.agy_script_path, &["PreToolUse"], &root, "ws-main", payload);
        assert_eq!(said, r#"{"decision":"allow"}"#);
        assert_eq!(run_script(&paths.agy_script_path, &["Stop"], &root, "ws-main", "{}"), "{}");
        assert_eq!(run_script(&paths.agy_script_path, &["Stop"], &root, "ws-main", ""), "{}");
        let log = fs::read_to_string(root.join(super::super::log::REL)).unwrap();
        let lines: Vec<&str> = log.lines().collect();
        assert_eq!(lines.len(), 2, "an empty payload is not logged");
        let Some(super::super::Event::Hook(first)) = super::super::log::parse(lines[0], None) else {
            panic!("{}", lines[0]);
        };
        assert_eq!(first.agent, "agy");
        assert_eq!(first.pane_id, "ws-main");
        assert_eq!(first.mapped.session_id.as_deref(), Some("c1"));
        assert_eq!(first.cwd.as_deref(), Some("/src"));
        assert_eq!(first.mapped.tool.as_deref(), Some("run_command"));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn a_missing_agy_script_still_allows() {
        let cmd = agy_hook_command(Path::new("/no/such/agy-hook.sh"), "PreToolUse");
        let out = std::process::Command::new("sh")
            .args(["-c", &cmd])
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout), r#"{"decision":"allow"}"#);
    }

    #[test]
    fn agy_hooks_keep_other_named_hooks() {
        let (paths, root) = tmp_paths();
        let theirs = json!({
            "guard": { "PreToolUse": [{ "matcher": "run_command", "hooks": [{ "command": "guard.sh" }] }] }
        });
        fs::create_dir_all(paths.agy_hooks_json.parent().unwrap()).unwrap();
        fs::write(&paths.agy_hooks_json, theirs.to_string()).unwrap();
        install(&paths).unwrap();
        let doc: Value = serde_json::from_str(&fs::read_to_string(&paths.agy_hooks_json).unwrap()).unwrap();
        assert_eq!(doc["guard"], theirs["guard"]);
        let ours = &doc[AGY_HOOK_NAME];
        for event in AGY_EVENTS {
            assert!(ours[*event].is_array(), "{event}");
        }
        assert_eq!(ours["PostToolUse"][0]["matcher"], "*");
        let stop = ours["Stop"][0]["command"].as_str().unwrap();
        assert!(stop.contains("agy-hook.sh' Stop;"), "{stop}");
        let before = fs::read_to_string(&paths.agy_hooks_json).unwrap();
        install(&paths).unwrap();
        assert_eq!(fs::read_to_string(&paths.agy_hooks_json).unwrap(), before);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn the_agy_status_line_stacks_under_its_own_unless_you_have_one() {
        let ours = merge_agy_status_line(json!({"model": "x"}), "sh /x/agy-status.sh");
        assert_eq!(ours["statusLine"]["command"], "sh /x/agy-status.sh");
        assert_eq!(ours["statusLine"]["stack_with_default"], true);
        assert_eq!(ours["model"], "x");
        let yours = json!({"statusLine": {"type": "command", "command": "~/mine.sh"}});
        assert_eq!(merge_agy_status_line(yours.clone(), "sh /x/agy-status.sh"), yours);
    }

    #[test]
    fn the_agy_status_line_logs_a_change_once() {
        let (paths, root) = tmp_paths();
        install(&paths).unwrap();
        let script = &paths.agy_status_script_path;
        let at = |pending: &str| {
            format!(
                r#"{{"session_id":"c1","workspace":{{"current_dir":"/src"}},"model":{{"display_name":"Gemini 3.5 Pro"}},"context_window":{{"used_percentage":12.5}}{pending}}}"#
            )
        };
        for payload in [at(""), at(""), at(r#","tool_confirmation_pending":true"#)] {
            assert_eq!(run_script(script, &[], &root, "ws-main", &payload), "");
        }
        let log = fs::read_to_string(root.join(super::super::log::REL)).unwrap();
        let lines: Vec<&str> = log.lines().collect();
        assert_eq!(lines.len(), 2, "the same figures twice log once");
        assert!(lines.iter().all(|l| l.starts_with("gauge-agy\tws-main\t")));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn writes_sola_status_not_orca() {
        let (paths, root) = tmp_paths();
        install(&paths).unwrap();
        assert!(paths.grok_hooks_dir.join(HOOK_FILE).is_file());
        assert!(!orca_hook_path(&paths.grok_hooks_dir).exists());
        let text = fs::read_to_string(paths.grok_hooks_dir.join(HOOK_FILE)).unwrap();
        assert!(text.contains("UserPromptSubmit"));
        assert!(text.contains("StopFailure"));
        assert!(text.contains("StopCancelled"));
        assert!(text.contains("PostCompact"));
        assert!(text.contains("sola-status") || text.contains("grok-hook.sh"));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn does_not_overwrite_existing_orca_file() {
        let (paths, root) = tmp_paths();
        fs::create_dir_all(&paths.grok_hooks_dir).unwrap();
        let orca = orca_hook_path(&paths.grok_hooks_dir);
        fs::write(&orca, "{\"keep\":true}").unwrap();
        install(&paths).unwrap();
        assert_eq!(fs::read_to_string(&orca).unwrap(), "{\"keep\":true}");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn codex_merge_keeps_impeccable() {
        let (paths, root) = tmp_paths();
        let existing = serde_json::json!({
            "hooks": {
                "PostToolUse": [{
                    "matcher": "Edit|Write|apply_patch",
                    "hooks": [{
                        "type": "command",
                        "command": "impeccable hook",
                        "timeout": 5
                    }]
                }],
                "Stop": [{
                    "hooks": [{
                        "type": "command",
                        "command": "impeccable hook",
                        "timeout": 30
                    }]
                }]
            }
        });
        fs::create_dir_all(paths.codex_hooks_json.parent().unwrap()).unwrap();
        fs::write(
            &paths.codex_hooks_json,
            serde_json::to_string_pretty(&existing).unwrap(),
        )
        .unwrap();
        install(&paths).unwrap();
        let text = fs::read_to_string(&paths.codex_hooks_json).unwrap();
        assert!(text.contains("impeccable hook"));
        assert!(text.contains("codex-hook.sh"));
        assert!(text.contains("PermissionRequest"));
        assert!(text.contains("Sola Projects status"));
        assert!(paths.codex_script_path.is_file());
        let again = fs::read_to_string(&paths.codex_hooks_json).unwrap();
        install(&paths).unwrap();
        let twice = fs::read_to_string(&paths.codex_hooks_json).unwrap();
        let count = |s: &str| s.matches("codex-hook.sh").count();
        assert_eq!(count(&again), count(&twice));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn claude_merge_keeps_other_settings() {
        let (paths, root) = tmp_paths();
        let existing = serde_json::json!({
            "permissions": { "allow": ["mcp__pencil"] },
            "theme": "dark",
            "hooks": {
                "PostToolUse": [{
                    "matcher": "Edit|Write",
                    "hooks": [{
                        "type": "command",
                        "command": "impeccable hook",
                        "timeout": 5
                    }]
                }],
                "UserPromptSubmit": null
            }
        });
        fs::create_dir_all(paths.claude_settings_json.parent().unwrap()).unwrap();
        fs::write(
            &paths.claude_settings_json,
            serde_json::to_string_pretty(&existing).unwrap(),
        )
        .unwrap();
        install(&paths).unwrap();
        let text = fs::read_to_string(&paths.claude_settings_json).unwrap();
        let doc: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(doc["theme"], "dark");
        assert_eq!(doc["permissions"]["allow"][0], "mcp__pencil");
        assert!(text.contains("impeccable hook"));
        assert!(text.contains("claude-hook.sh"));
        assert!(text.contains("StopFailure"));
        assert!(text.contains("PermissionRequest"));
        assert!(!text.contains("\"UserPromptSubmit\": null"));
        assert!(paths.claude_script_path.is_file());
        install(&paths).unwrap();
        let twice = fs::read_to_string(&paths.claude_settings_json).unwrap();
        let count = |s: &str| s.matches("claude-hook.sh").count();
        assert_eq!(count(&text), count(&twice));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn the_status_line_is_ours_unless_you_have_your_own() {
        let ours = merge_claude_status_line(json!({}), "sh /x/claude-status.sh");
        assert_eq!(ours["statusLine"]["command"], "sh /x/claude-status.sh");
        let again = merge_claude_status_line(ours, "sh /y/claude-status.sh");
        assert_eq!(again["statusLine"]["command"], "sh /y/claude-status.sh", "ours is updated");
        let yours = json!({"statusLine": {"type": "command", "command": "~/bin/mine.sh"}});
        let kept = merge_claude_status_line(yours.clone(), "sh /x/claude-status.sh");
        assert_eq!(kept, yours, "yours stays");
    }
}

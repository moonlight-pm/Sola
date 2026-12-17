//! Live owners that are not compiled into the clap tree.

use sola_call::{ArgType, MethodSpec, catalog};

use crate::call;

pub fn run(args: Vec<String>) -> i32 {
    if args.is_empty() {
        eprintln!("solactl: missing owner");
        return 3;
    }
    let owner = &args[0];
    let owners = match catalog() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("solactl: {e}");
            return 3;
        }
    };
    let Some(entry) = owners
        .iter()
        .find(|o| o.owner == *owner || o.app_id == *owner)
    else {
        eprintln!("solactl: {owner} is not running");
        return 3;
    };

    if args.len() == 1 || matches!(args.get(1).map(String::as_str), Some("-h" | "--help")) {
        crate::call::print_stdout(&format!("solactl {owner} — {}", entry.app_id));
        if entry.methods.is_empty() {
            crate::call::print_stdout("  (no methods advertised)");
            return 0;
        }
        for m in &entry.methods {
            crate::call::print_stdout(&format!("  {:<16} {}", m.name, m.summary));
        }
        return 0;
    }

    let method = &args[1];
    let Some(spec) = entry.methods.iter().find(|m| m.name == *method) else {
        eprintln!("solactl: {owner} has no method {method}");
        return 3;
    };
    let rest: Vec<&str> = args[2..].iter().map(String::as_str).collect();
    if rest.iter().any(|t| *t == "-h" || *t == "--help") || rest.is_empty() && method == "--help" {
        print_method_help(owner, spec);
        return 0;
    }
    match params_from_args(spec, &rest) {
        Ok(mut params) => {
            if entry.owner == "projects" {
                inject_ws_context(method, &mut params);
            }
            if entry.owner == "design" {
                inject_design_context(method, &mut params);
            }
            if entry.owner == "browser" {
                inject_browser_context(method, &mut params);
            }
            if method == sola_open::OPEN_METHOD {
                resolve_open_target(&mut params);
            }
            if let Err(e) = apply_bot_policy(&entry.owner, method, &params) {
                eprintln!("solactl: {e}");
                return 3;
            }
            let timeout = invoke_timeout_secs(spec, &params);
            call::run(&entry.owner, method, params, timeout)
        }
        Err(e) => {
            eprintln!("solactl: {e}");
            3
        }
    }
}

fn is_sola_bot() -> bool {
    matches!(
        std::env::var("SOLA_BOT").ok().as_deref(),
        Some("1") | Some("true") | Some("TRUE") | Some("yes")
    )
}

/// Named informational bots never steal the human seat or default to it.
pub(crate) fn apply_bot_policy(owner: &str, method: &str, params: &serde_json::Value) -> Result<(), String> {
    bot_browser_policy(is_sola_bot(), owner, method, params)
}

fn bot_browser_policy(
    bot: bool,
    owner: &str,
    method: &str,
    params: &serde_json::Value,
) -> Result<(), String> {
    if !bot || owner != "browser" {
        return Ok(());
    }
    if method == "tab.focus" {
        return Err("SOLA_BOT=1: tab.focus is refused (would steal the seat)".into());
    }
    if param_is_true(params, "select") {
        return Err("SOLA_BOT=1: --select is refused (would steal the seat)".into());
    }
    const NEED_TAB: &[&str] = &[
        "snapshot",
        "click",
        "hover",
        "type",
        "fill",
        "get",
        "links",
        "select",
        "wait",
        "screenshot",
        "goto",
        "back",
        "forward",
        "reload",
        "stop",
        "find.page",
        "find",
        "key",
        "scroll",
        "tab.close",
    ];
    if NEED_TAB.contains(&method) {
        let tab = params.get("tab").and_then(|v| {
            v.as_str()
                .map(|s| !s.is_empty())
                .or_else(|| v.as_i64().map(|_| true))
                .or_else(|| v.as_u64().map(|_| true))
        });
        if tab != Some(true) {
            return Err("SOLA_BOT=1: --tab is required (do not default to the focused tab)".into());
        }
    }
    Ok(())
}

fn param_is_true(params: &serde_json::Value, key: &str) -> bool {
    params
        .get(key)
        .and_then(|v| {
            v.as_bool()
                .or_else(|| v.as_str().map(|s| s == "true" || s == "1"))
        })
        .unwrap_or(false)
}

pub(crate) fn inject_ws_context(method: &str, params: &mut serde_json::Value) {
    let Some(map) = params.as_object_mut() else {
        return;
    };
    if method == "whoami" {
        if !map.contains_key("pane") {
            if let Ok(p) = std::env::var("SOLA_PANE_ID") {
                if !p.is_empty() {
                    map.insert("pane".into(), serde_json::Value::String(p));
                }
            }
        }
        if !map.contains_key("path") {
            if let Ok(p) = std::env::var("SOLA_WS_PATH") {
                if !p.is_empty() {
                    map.insert("path".into(), serde_json::Value::String(p));
                }
            }
        }
    }
    if method == "session.new" && !map.contains_key("parent") {
        if let Ok(p) = std::env::var("SOLA_PANE_ID") {
            if !p.is_empty() {
                map.insert("parent".into(), serde_json::Value::String(p));
            }
        }
    }
}

/// `design canvas.new` without `--path` makes the canvas in the caller's
/// project: this shell's (or the MCP server's) working directory.
pub(crate) fn inject_design_context(method: &str, params: &mut serde_json::Value) {
    let Some(map) = params.as_object_mut() else {
        return;
    };
    if method == "canvas.new" && !map.contains_key("path") {
        if let Ok(cwd) = std::env::current_dir() {
            map.insert("path".into(), serde_json::Value::String(cwd.display().to_string()));
        }
    }
}

/// The caller's desktop tab key (`<app_id>/<tab_id>`), from `$SOLA_TAB_KEY`
/// (Terminal / general apps) or `sola-projects/$SOLA_PANE_ID` (Projects).
fn caller_opener_key_from(tab_key: Option<&str>, pane_id: Option<&str>) -> Option<String> {
    if let Some(key) = tab_key.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(key.to_string());
    }
    if let Some(pane) = pane_id.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(format!("sola-projects/{pane}"));
    }
    None
}

/// `browser tab.open` and `browser open` without `--opener` pass the caller's
/// tab key so the Browser opens on the caller's desktop workspace and profile.
pub(crate) fn inject_browser_context(method: &str, params: &mut serde_json::Value) {
    let tab_key = std::env::var("SOLA_TAB_KEY").ok();
    let pane_id = std::env::var("SOLA_PANE_ID").ok();
    inject_browser_context_with(
        method,
        params,
        caller_opener_key_from(tab_key.as_deref(), pane_id.as_deref()),
    );
}

fn inject_browser_context_with(
    method: &str,
    params: &mut serde_json::Value,
    opener: Option<String>,
) {
    let (Some(map), Some(opener)) = (params.as_object_mut(), opener) else {
        return;
    };
    if (method == "tab.open" || method == sola_open::OPEN_METHOD) && !map.contains_key("opener") {
        map.insert("opener".into(), serde_json::Value::String(opener));
    }
}

/// `solactl <owner> open <target>`: resolve a local file path against the
/// caller's cwd (URLs and bare hostnames stay untouched).
pub(crate) fn resolve_open_target(params: &mut serde_json::Value) {
    let Some(map) = params.as_object_mut() else {
        return;
    };
    let Some(raw) = map.get("target").and_then(|v| v.as_str()).map(str::to_string) else {
        return;
    };
    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("/"));
    if let Some(resolved) = resolve_open_target_in(&raw, &cwd) {
        map.insert("target".into(), serde_json::Value::String(resolved));
    }
}

fn resolve_open_target_in(raw: &str, cwd: &std::path::Path) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed == "~" || trimmed.starts_with("~/") {
        return Some(absolute_path(trimmed));
    }
    if let Some(sola_open::Target::File { path, .. }) = sola_open::Target::parse(trimmed, cwd) {
        if trimmed.starts_with("./") || trimmed.starts_with("../") || path.exists() {
            return Some(path.display().to_string());
        }
    }
    None
}

pub(crate) fn invoke_timeout_secs(spec: &MethodSpec, params: &serde_json::Value) -> u64 {
    if let Some(secs) = params.get("timeout").and_then(json_u64) {
        return secs.saturating_add(2).max(8);
    }
    spec.timeout_ms
        .map(|ms| ms.div_ceil(1000).max(1))
        .unwrap_or(8)
}

fn json_u64(v: &serde_json::Value) -> Option<u64> {
    v.as_u64()
        .or_else(|| v.as_i64().and_then(|n| u64::try_from(n).ok()))
}

fn print_method_help(owner: &str, spec: &MethodSpec) {
    crate::call::print_stdout(&format!("solactl {owner} {} — {}", spec.name, spec.summary));
    if spec.args.is_empty() {
        crate::call::print_stdout("  (no flags)");
        return;
    }
    crate::call::print_stdout("");
    for a in &spec.args {
        let long = a.long.as_deref().unwrap_or(a.name.as_str());
        let mut flag = format!("--{long}");
        if let Some(ch) = a.short {
            flag = format!("-{ch}, {flag}");
        }
        if !matches!(a.ty, ArgType::Bool) {
            flag.push_str(" <value>");
        }
        let req = if a.required { "required" } else { "optional" };
        if a.help.is_empty() {
            crate::call::print_stdout(&format!("  {flag:<28} ({req})"));
        } else {
            crate::call::print_stdout(&format!("  {flag:<28} {} ({req})", a.help));
        }
    }
}

fn params_from_args(spec: &MethodSpec, rest: &[&str]) -> Result<serde_json::Value, String> {
    if rest.len() == 1 && rest[0].starts_with('{') {
        return serde_json::from_str(rest[0]).map_err(|e| e.to_string());
    }
    let mut map = serde_json::Map::new();
    let mut i = 0;
    while i < rest.len() {
        let tok = rest[i];
        if let Some(name) = tok.strip_prefix("--") {
            let (val, next) = flag_value(spec, name, rest, i)?;
            insert_flag(spec, &mut map, name, val);
            i = next;
            continue;
        }
        if let Some(s) = tok.strip_prefix('-')
            && s.len() == 1
        {
            let ch = s.chars().next().unwrap();
            let name = spec
                .args
                .iter()
                .find(|a| a.short == Some(ch))
                .map(|a| a.name.as_str())
                .ok_or_else(|| format!("unknown flag -{ch}"))?;
            let (val, next) = flag_value(spec, name, rest, i)?;
            insert_flag(spec, &mut map, name, val);
            i = next;
            continue;
        }
        // Positional: fill the next required arg that isn't set.
        if let Some(arg) = spec
            .args
            .iter()
            .find(|a| a.required && !map.contains_key(&a.name))
        {
            map.insert(arg.name.clone(), coerce(spec, &arg.name, tok));
            i += 1;
            continue;
        }
        return Err(format!("unexpected argument {tok}"));
    }
    Ok(serde_json::Value::Object(map))
}

/// A repeated path flag (`--attach a --attach b`) makes a list; any other
/// repeated flag keeps its last value.
fn insert_flag(
    spec: &MethodSpec,
    map: &mut serde_json::Map<String, serde_json::Value>,
    name: &str,
    val: serde_json::Value,
) {
    let is_path = spec.args.iter().any(|a| {
        (a.name == name || a.long.as_deref() == Some(name)) && matches!(a.ty, ArgType::Path)
    });
    match map.get_mut(name) {
        Some(serde_json::Value::Array(items)) if is_path => items.push(val),
        Some(prev) if is_path => *prev = serde_json::Value::Array(vec![prev.take(), val]),
        _ => {
            map.insert(name.to_string(), val);
        }
    }
}

fn flag_value(
    spec: &MethodSpec,
    name: &str,
    rest: &[&str],
    i: usize,
) -> Result<(serde_json::Value, usize), String> {
    let ty = spec
        .args
        .iter()
        .find(|a| a.name == name || a.long.as_deref() == Some(name))
        .map(|a| &a.ty)
        .unwrap_or(&ArgType::String);
    if matches!(ty, ArgType::Bool) {
        if let Some(next) = rest.get(i + 1).copied() {
            if matches!(next, "true" | "false" | "0" | "1") {
                return Ok((coerce(spec, name, next), i + 2));
            }
        }
        return Ok((serde_json::Value::Bool(true), i + 1));
    }
    let val = rest
        .get(i + 1)
        .copied()
        .ok_or_else(|| format!("--{name} needs a value"))?;
    if val.starts_with('-') && !looks_like_negative_number(val) {
        return Err(format!("--{name} needs a value"));
    }
    Ok((coerce(spec, name, val), i + 2))
}

fn looks_like_negative_number(s: &str) -> bool {
    s[1..].chars().next().is_some_and(|c| c.is_ascii_digit())
}

fn coerce(spec: &MethodSpec, name: &str, raw: &str) -> serde_json::Value {
    let ty = spec
        .args
        .iter()
        .find(|a| a.name == name || a.long.as_deref() == Some(name))
        .map(|a| &a.ty)
        .unwrap_or(&ArgType::String);
    match ty {
        ArgType::Int => raw
            .parse::<i64>()
            .map(serde_json::Value::from)
            .unwrap_or_else(|_| serde_json::Value::String(raw.into())),
        ArgType::Float => raw
            .parse::<f64>()
            .map(serde_json::Value::from)
            .unwrap_or_else(|_| serde_json::Value::String(raw.into())),
        ArgType::Bool => serde_json::Value::Bool(raw != "false" && raw != "0"),
        ArgType::Json => {
            serde_json::from_str(raw).unwrap_or_else(|_| serde_json::Value::String(raw.into()))
        }
        ArgType::String => serde_json::Value::String(raw.into()),
        ArgType::Path => serde_json::Value::String(absolute_path(raw)),
    }
}

/// `~` expands and a relative path resolves against this shell's cwd — the
/// owner reads the file in its own process, with its own cwd.
pub(crate) fn absolute_path(raw: &str) -> String {
    let home = || std::env::var_os("HOME").map(std::path::PathBuf::from);
    let path = match (raw, raw.strip_prefix("~/")) {
        ("~", _) => home(),
        (_, Some(rest)) => home().map(|h| h.join(rest)),
        _ => None,
    }
    .unwrap_or_else(|| std::path::PathBuf::from(raw));
    if path.is_absolute() {
        return path.display().to_string();
    }
    std::env::current_dir()
        .map(|cwd| cwd.join(&path).display().to_string())
        .unwrap_or_else(|_| raw.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use sola_call::{ArgSpec, ArgType, MethodSpec};

    #[test]
    fn design_canvas_new_defaults_to_the_cwd() {
        let mut p = serde_json::json!({"name": "onboarding"});
        inject_design_context("canvas.new", &mut p);
        let cwd = std::env::current_dir().unwrap();
        assert_eq!(p["path"], cwd.display().to_string());
        let mut q = serde_json::json!({"name": "x", "path": "/tmp/p"});
        inject_design_context("canvas.new", &mut q);
        assert_eq!(q["path"], "/tmp/p");
        let mut r = serde_json::json!({});
        inject_design_context("status", &mut r);
        assert!(r.get("path").is_none());
    }

    #[test]
    fn path_args_resolve_against_the_callers_cwd() {
        let cwd = std::env::current_dir().unwrap();
        assert_eq!(absolute_path("design/home"), cwd.join("design/home").display().to_string());
        assert_eq!(absolute_path("/etc/x"), "/etc/x");
        let home = std::env::var("HOME").unwrap();
        assert_eq!(absolute_path("~/a b"), format!("{home}/a b"));
        assert_eq!(absolute_path("~"), home);
    }

    #[test]
    fn open_target_resolves_local_files_but_keeps_urls() {
        let tmp = std::env::temp_dir().join("solactl-test-open-target");
        let _ = std::fs::create_dir_all(&tmp);
        let pdf = tmp.join("report.pdf");
        std::fs::write(&pdf, b"%PDF-1.4").unwrap();

        assert_eq!(
            resolve_open_target_in("report.pdf", &tmp),
            Some(pdf.display().to_string())
        );
        assert_eq!(
            resolve_open_target_in("./report.pdf", &tmp),
            Some(pdf.display().to_string())
        );
        assert_eq!(resolve_open_target_in("https://example.com/a.pdf", &tmp), None);
        assert_eq!(resolve_open_target_in("example.com", &tmp), None);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    fn spec() -> MethodSpec {
        MethodSpec {
            name: "pane.send".into(),
            summary: String::new(),
            args: vec![
                ArgSpec {
                    name: "pane".into(),
                    long: Some("pane".into()),
                    short: None,
                    ty: ArgType::String,
                    required: false,
                    help: String::new(),
                },
                ArgSpec {
                    name: "text".into(),
                    long: Some("text".into()),
                    short: Some('t'),
                    ty: ArgType::String,
                    required: true,
                    help: String::new(),
                },
                ArgSpec {
                    name: "enter".into(),
                    long: Some("enter".into()),
                    short: Some('e'),
                    ty: ArgType::Bool,
                    required: false,
                    help: String::new(),
                },
                ArgSpec {
                    name: "timeout".into(),
                    long: Some("timeout".into()),
                    short: None,
                    ty: ArgType::Int,
                    required: false,
                    help: String::new(),
                },
            ],
            timeout_ms: Some(8_000),
        }
    }

    #[test]
    fn enter_before_text_does_not_eat_flag() {
        let p = params_from_args(&spec(), &["--enter", "--text", "hi"]).unwrap();
        assert_eq!(p["enter"], true);
        assert_eq!(p["text"], "hi");
    }

    #[test]
    fn wait_load_is_a_bool_flag() {
        let spec = MethodSpec {
            name: "wait".into(),
            summary: String::new(),
            args: vec![
                ArgSpec {
                    name: "tab".into(),
                    long: Some("tab".into()),
                    short: Some('t'),
                    ty: ArgType::String,
                    required: false,
                    help: String::new(),
                },
                ArgSpec {
                    name: "load".into(),
                    long: Some("load".into()),
                    short: Some('l'),
                    ty: ArgType::Bool,
                    required: false,
                    help: String::new(),
                },
                ArgSpec {
                    name: "text".into(),
                    long: Some("text".into()),
                    short: Some('q'),
                    ty: ArgType::String,
                    required: false,
                    help: String::new(),
                },
            ],
            timeout_ms: Some(32_000),
        };
        let p = params_from_args(&spec, &["--load", "--tab", "44"]).unwrap();
        assert_eq!(p["load"], true);
        assert_eq!(p["tab"], "44");
    }

    fn spawn_spec() -> MethodSpec {
        MethodSpec {
            name: "session.new".into(),
            summary: String::new(),
            args: vec![
                ArgSpec {
                    name: "project".into(),
                    long: Some("project".into()),
                    short: Some('p'),
                    ty: ArgType::String,
                    required: true,
                    help: String::new(),
                },
                ArgSpec {
                    name: "name".into(),
                    long: Some("name".into()),
                    short: Some('n'),
                    ty: ArgType::String,
                    required: true,
                    help: String::new(),
                },
                ArgSpec {
                    name: "select".into(),
                    long: Some("select".into()),
                    short: Some('s'),
                    ty: ArgType::Bool,
                    required: false,
                    help: String::new(),
                },
            ],
            timeout_ms: Some(60_000),
        }
    }

    #[test]
    fn bot_policy_refuses_focus_select_and_missing_tab() {
        assert!(bot_browser_policy(false, "browser", "tab.focus", &serde_json::json!({})).is_ok());
        assert!(bot_browser_policy(true, "browser", "tab.focus", &serde_json::json!({})).is_err());
        assert!(
            bot_browser_policy(
                true,
                "browser",
                "tab.open",
                &serde_json::json!({"url": "https://example.com", "select": true})
            )
            .is_err()
        );
        assert!(bot_browser_policy(true, "browser", "snapshot", &serde_json::json!({})).is_err());
        assert!(
            bot_browser_policy(
                true,
                "browser",
                "click",
                &serde_json::json!({"tab": "9", "x": 1, "y": 2})
            )
            .is_ok()
        );
        assert!(bot_browser_policy(true, "browser", "tabs", &serde_json::json!({})).is_ok());
    }

    #[test]
    fn select_before_name_does_not_eat_flag() {
        let p = params_from_args(
            &spawn_spec(),
            &["--select", "--name", "bg-test", "--project", "Illuno"],
        )
        .unwrap();
        assert_eq!(p["select"], true);
        assert_eq!(p["name"], "bg-test");
        assert_eq!(p["project"], "Illuno");
    }

    #[test]
    fn a_repeated_path_flag_makes_a_list() {
        let spec = MethodSpec {
            name: "send".into(),
            summary: String::new(),
            args: vec![
                ArgSpec {
                    name: "attach".into(),
                    long: Some("attach".into()),
                    short: Some('a'),
                    ty: ArgType::Path,
                    required: false,
                    help: String::new(),
                },
                ArgSpec {
                    name: "to".into(),
                    long: Some("to".into()),
                    short: None,
                    ty: ArgType::String,
                    required: false,
                    help: String::new(),
                },
            ],
            timeout_ms: None,
        };
        let one = params_from_args(&spec, &["--attach", "/a"]).unwrap();
        assert_eq!(one["attach"], "/a");
        let three =
            params_from_args(&spec, &["--attach", "/a", "-a", "/b", "--attach", "/c"]).unwrap();
        assert_eq!(three["attach"], serde_json::json!(["/a", "/b", "/c"]));
        let last = params_from_args(&spec, &["--to", "x", "--to", "y"]).unwrap();
        assert_eq!(last["to"], "y");
    }

    #[test]
    fn invoke_timeout_follows_arg() {
        let spec = spec();
        let p = params_from_args(&spec, &["--text", "x", "--timeout", "120"]).unwrap();
        assert_eq!(invoke_timeout_secs(&spec, &p), 122);
        let empty = serde_json::json!({});
        assert_eq!(invoke_timeout_secs(&spec, &empty), 8);
    }

    #[test]
    fn browser_context_injects_opener_for_open_calls() {
        assert_eq!(
            caller_opener_key_from(Some("sola-terminal/t1"), Some("ws-1")).as_deref(),
            Some("sola-terminal/t1")
        );
        assert_eq!(
            caller_opener_key_from(None, Some("ws-agent")).as_deref(),
            Some("sola-projects/ws-agent")
        );
        assert_eq!(caller_opener_key_from(Some(""), Some("")), None);

        let mut p = serde_json::json!({"url": "https://example.com"});
        inject_browser_context_with("tab.open", &mut p, Some("sola-projects/ws-agent".into()));
        assert_eq!(p["opener"], "sola-projects/ws-agent");

        let mut p = serde_json::json!({"url": "https://example.com", "opener": "explicit"});
        inject_browser_context_with("tab.open", &mut p, Some("sola-projects/ws-agent".into()));
        assert_eq!(p["opener"], "explicit", "explicit opener wins");

        let mut p = serde_json::json!({"target": "https://example.com"});
        inject_browser_context_with("open", &mut p, Some("sola-terminal/t1".into()));
        assert_eq!(p["opener"], "sola-terminal/t1");

        let mut p = serde_json::json!({});
        inject_browser_context_with("tabs", &mut p, Some("sola-projects/ws-agent".into()));
        assert!(p.get("opener").is_none());
    }
}

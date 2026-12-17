//! Chrome-side `solactl browser` dispatch.
//!
//! Page verbs go to the helper over `engine.sock` (CEF wraps CDP). Chrome
//! keeps the ref map; YAML never includes backend ids.

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::app::{App, BLANK_URL};
use crate::ax::{self, RefEntry};
use crate::chord::{self, CdpKeyEvent};
use crate::engine::{Cmd, Engine, NavCmd, TabId, TabInfo};
use sola_call::Incoming;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentRequest {
    pub id: u64,
    pub tab: u64,
    pub op: AgentOp,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum AgentOp {
    Snapshot {
        interactive: bool,
        subtree_backend: Option<i32>,
        json: bool,
    },
    Click {
        backend_node_id: i32,
        role: String,
        name: String,
    },
    Hover {
        backend_node_id: i32,
        role: String,
        name: String,
    },
    /// CSS-pixel click in the tab viewport (`Input.dispatchMouseEvent`).
    ClickAt {
        x: i32,
        y: i32,
    },
    HoverAt {
        x: i32,
        y: i32,
    },
    Key {
        events: Vec<CdpKeyEvent>,
    },
    Scroll {
        dx: i32,
        dy: i32,
        x: i32,
        y: i32,
    },
    Type {
        backend_node_id: i32,
        role: String,
        name: String,
        text: String,
        submit: bool,
    },
    Fill {
        backend_node_id: i32,
        role: String,
        name: String,
        text: String,
    },
    Select {
        backend_node_id: i32,
        role: String,
        name: String,
        values: Vec<String>,
    },
    Nav(NavCmd),
    FindPage {
        text: String,
        forward: bool,
        next: bool,
    },
    Screenshot {
        path: String,
    },
    /// `document.readyState` + `location.href` (wait --load).
    ReadyState,
    Get {
        backend_node_id: i32,
        role: String,
        name: String,
    },
    /// DOM `a[href]` + audio/video duration (not the AX tree).
    Links,
    /// Find a contenteditable/input by accessible name in the DOM (AX miss).
    FillQuery {
        query: String,
        text: String,
    },
    GetQuery {
        query: String,
    },
    /// Evaluate a chrome-authored expression in the page (`returnByValue`)
    /// and return its value as `data`. sola-design selection / inspect only;
    /// not a `solactl browser` verb.
    Eval {
        expression: String,
    },
    /// One-page PDF of the viewport as it looks on screen (screen media,
    /// backgrounds, no margins), written to `path`. sola-design export.
    Pdf {
        path: String,
        width_in: f64,
        height_in: f64,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentReply {
    pub id: u64,
    #[serde(default)]
    pub tab: u64,
    pub ok: bool,
    pub error: Option<String>,
    #[serde(default)]
    pub yaml: Option<String>,
    #[serde(default)]
    pub refs: Vec<RefEntry>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub focused: Option<String>,
    #[serde(default)]
    pub dialog_open: bool,
    #[serde(default)]
    pub json: bool,
    #[serde(default)]
    pub path: Option<String>,
    /// `document.readyState` from a `ReadyState` probe (`complete` / `interactive` / `loading`).
    #[serde(default)]
    pub ready: Option<String>,
    /// Fill/get/links payload (`value`, `href`, `links`, `media`).
    #[serde(default, with = "json_text")]
    pub data: Option<serde_json::Value>,
}

pub type AgentHandle = std::sync::Arc<std::sync::Mutex<Vec<AgentReply>>>;

/// `Option<serde_json::Value>` carried as JSON text. Helper → chrome IPC is
/// bincode, which cannot deserialize a `Value` (`deserialize_any`): a raw
/// `Value` killed the router's reader and the helper was respawned.
mod json_text {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<S: Serializer>(
        v: &Option<serde_json::Value>,
        s: S,
    ) -> Result<S::Ok, S::Error> {
        v.as_ref().map(|v| v.to_string()).serialize(s)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        d: D,
    ) -> Result<Option<serde_json::Value>, D::Error> {
        Option::<String>::deserialize(d)?
            .map(|t| serde_json::from_str(&t).map_err(serde::de::Error::custom))
            .transpose()
    }
}

#[derive(Clone)]
struct LastSnap {
    yaml: String,
    refs: HashMap<String, RefEntry>,
}

struct PendingWait {
    inc: Incoming,
    tab: TabId,
    text: Option<String>,
    control: Option<String>,
    deadline: Instant,
    awaiting_snap: bool,
    probed: bool,
    saw_busy: bool,
    pending_nav: Option<PendingNav>,
}

#[derive(Clone)]
enum PendingNav {
    Url(String),
    AnyLoad,
}

struct ReadyInfo {
    state: String,
    url: String,
}

/// A call waiting on the engine's reply.
struct PendingCall {
    inc: Incoming,
    tab: u64,
    sent: Instant,
}

/// How long a call waits on the engine before it is answered with an
/// error: past every caller's own timeout (`calls::PAGE_TIMEOUT_MS`,
/// `calls::SNAPSHOT_TIMEOUT_MS`), so the caller has gone by then. A
/// renderer that never answers (a frozen or discarded page) must not keep
/// a call pending, and the chrome polling, for the rest of the run.
const ENGINE_REPLY_TTL: Duration = Duration::from_secs(20);

pub struct AgentState {
    next_id: u64,
    pending: HashMap<u64, PendingCall>,
    wait_snaps: HashMap<u64, TabId>,
    snaps: HashMap<TabId, LastSnap>,
    ready: HashMap<TabId, ReadyInfo>,
    pending_nav: HashMap<TabId, PendingNav>,
    last_tab: Option<TabId>,
    waits: Vec<PendingWait>,
}

impl Default for AgentState {
    fn default() -> Self {
        Self {
            next_id: 1,
            pending: HashMap::new(),
            wait_snaps: HashMap::new(),
            snaps: HashMap::new(),
            ready: HashMap::new(),
            pending_nav: HashMap::new(),
            last_tab: None,
            waits: Vec::new(),
        }
    }
}

impl AgentState {
    /// A call is waiting (on the engine, or a `wait` on its page): the
    /// chrome polls while so (`App::subscription`).
    pub fn has_pending(&self) -> bool {
        !self.pending.is_empty() || !self.waits.is_empty()
    }

    /// Take the calls that have waited on the engine `ENGINE_REPLY_TTL`.
    fn take_stale(&mut self, now: Instant) -> Vec<PendingCall> {
        stale(self.pending.iter().map(|(id, p)| (*id, p.sent)), now)
            .into_iter()
            .filter_map(|id| self.pending.remove(&id))
            .collect()
    }
}

/// The ids among `sent` (id, when sent) that have waited
/// `ENGINE_REPLY_TTL` by `now`.
fn stale(sent: impl Iterator<Item = (u64, Instant)>, now: Instant) -> Vec<u64> {
    sent.filter(|(_, at)| now.saturating_duration_since(*at) >= ENGINE_REPLY_TTL)
        .map(|(id, _)| id)
        .collect()
}

fn param_str(params: &serde_json::Value, key: &str) -> Option<String> {
    params
        .get(key)
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .filter(|s| !s.is_empty())
}

fn param_bool(params: &serde_json::Value, key: &str) -> bool {
    params.get(key).and_then(|v| v.as_bool()).unwrap_or(false)
}

fn param_i64(params: &serde_json::Value, key: &str) -> Option<i64> {
    params.get(key).and_then(|v| {
        v.as_i64()
            .or_else(|| v.as_u64().and_then(|n| i64::try_from(n).ok()))
            .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
    })
}

fn fill_text(params: &serde_json::Value) -> Result<String, String> {
    let text = param_str(params, "text");
    let file = param_str(params, "file");
    match (text, file) {
        (Some(_), Some(_)) => Err("--text and --file are exclusive".into()),
        (Some(t), None) => Ok(t),
        (None, Some(path)) => {
            let raw = std::fs::read_to_string(&path)
                .map_err(|e| format!("read --file {path}: {e}"))?;
            if raw.len() > 100_000 {
                return Err("fill --file is over 100000 bytes".into());
            }
            Ok(raw)
        }
        (None, None) => Err("missing --text or --file".into()),
    }
}

fn wait_timeout_err(w: &PendingWait, snap: Option<&LastSnap>) -> String {
    if let Some(control) = &w.control {
        let preview = snap
            .map(|s| {
                let refs: Vec<RefEntry> = s.refs.values().cloned().collect();
                ax::actions_preview(&refs)
            })
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "no named controls".into());
        format!("wait timed out: control \"{control}\" not present (last snapshot: {preview})")
    } else if let Some(text) = &w.text {
        format!("wait timed out: text \"{text}\" not in snapshot")
    } else {
        "wait timed out".into()
    }
}

impl<E: Engine> App<E> {
    pub fn on_call(&mut self, inc: Incoming) {
        match inc.method.as_str() {
            "wait" => self.cli_wait(inc),
            sola_kit::sola_open::OPEN_METHOD => {
                // A link or a page from Sola's opener: in front, as a
                // handed-off URL is, in the web app its site belongs to.
                match sola_kit::opener::open_target(&inc) {
                    Some(target) => {
                        let url = crate::util::normalize_url(&target);
                        let opener = param_str(&inc.params, "opener");
                        let workspace = param_str(&inc.params, "workspace");
                        tracing::info!(%url, ?opener, ?workspace, "open: a link from Sola's opener");
                        self.open_outside_link_from(url, true, opener, workspace);
                        inc.reply.ok(serde_json::json!({ "opened": true }));
                    }
                    None => inc.reply.err("open needs a target"),
                }
            }
            other => {
                match self.dispatch_call(other, &inc.params) {
                    CallOut::Reply(Ok(v)) => inc.reply.ok(v),
                    CallOut::Reply(Err(e)) => inc.reply.err(e),
                    CallOut::Engine(req) => {
                        self.agent.next_id = self.agent.next_id.saturating_add(1);
                        self.agent.pending.insert(
                            req.id,
                            PendingCall {
                                inc,
                                tab: req.tab,
                                sent: Instant::now(),
                            },
                        );
                        let _ = self.cmd_tx.send(Cmd::Agent(req));
                    }
                }
            }
        }
    }

    pub fn drain_agent(&mut self) {
        let replies: Vec<AgentReply> = self
            .engine
            .agent_handle()
            .lock()
            .unwrap()
            .drain(..)
            .collect();
        for r in replies {
            let tab = TabId(if r.tab == 0 {
                self.agent.last_tab.unwrap_or(self.cached_active).0
            } else {
                r.tab
            });
            if r.ok {
                if let Some(state) = r.ready.clone() {
                    let info = ReadyInfo {
                        state,
                        url: r.url.clone().unwrap_or_default(),
                    };
                    let busy = info.state != "complete" || is_blank_url(&info.url);
                    self.agent.ready.insert(tab, info);
                    for w in &mut self.agent.waits {
                        if w.tab == tab && busy {
                            w.saw_busy = true;
                        }
                    }
                }
                if r.yaml.is_some() {
                    self.store_snap(tab, &r);
                }
            }
            if self.agent.wait_snaps.remove(&r.id).is_some() {
                for w in &mut self.agent.waits {
                    if w.tab == tab {
                        w.awaiting_snap = false;
                    }
                }
            }
            if let Some(p) = self.agent.pending.remove(&r.id) {
                self.finish_engine_reply(p.inc, r);
            }
        }
        for p in self.agent.take_stale(Instant::now()) {
            tracing::warn!(
                method = %p.inc.method,
                tab = p.tab,
                "agent: the engine never answered; the call is dropped"
            );
            p.inc.reply.err("the page did not answer");
        }
        self.poll_waits();
    }

    fn store_snap(&mut self, tab: TabId, r: &AgentReply) {
        let Some(yaml) = r.yaml.clone() else {
            return;
        };
        let mut refs = HashMap::new();
        for e in &r.refs {
            refs.insert(e.r#ref.clone(), e.clone());
        }
        self.agent.snaps.insert(tab, LastSnap { yaml, refs });
        self.agent.last_tab = Some(tab);
        for w in &mut self.agent.waits {
            if w.tab == tab {
                w.awaiting_snap = false;
                w.probed = true;
            }
        }
    }

    fn finish_engine_reply(&mut self, inc: Incoming, r: AgentReply) {
        if !r.ok {
            inc.reply
                .err(r.error.unwrap_or_else(|| "engine error".into()));
            return;
        }
        if let Some(yaml) = r.yaml.clone() {
            let tab = TabId(if r.tab == 0 {
                self.agent.last_tab.unwrap_or(self.cached_active).0
            } else {
                r.tab
            });
            let info = self.cached_tabs.iter().find(|t| t.id == tab);
            let url = r
                .url
                .clone()
                .or_else(|| info.map(|t| t.url.clone()))
                .unwrap_or_default();
            let title = r
                .title
                .clone()
                .or_else(|| info.map(|t| t.title.clone()))
                .unwrap_or_default();
            if r.json {
                let snap = ax::Snapshot {
                    url,
                    title,
                    focused: r.focused.clone(),
                    dialog_open: r.dialog_open,
                    yaml: yaml.clone(),
                    refs: r.refs.clone(),
                };
                inc.reply.ok(snap.as_debug_json());
                return;
            }
            let mut body = String::new();
            if !url.is_empty() {
                body.push_str("url: ");
                body.push_str(&url);
                body.push('\n');
            }
            if !title.is_empty() {
                body.push_str("title: ");
                body.push_str(&title);
                body.push('\n');
            }
            if let Some(f) = &r.focused {
                body.push_str("focused: ");
                body.push_str(f);
                body.push('\n');
            }
            if r.dialog_open {
                body.push_str("dialog: open\n");
            }
            body.push_str(&yaml);
            inc.reply.ok(serde_json::json!({
                "tab": tab.0,
                "snapshot": body,
            }));
            return;
        }
        if let Some(path) = r.path {
            inc.reply
                .ok(serde_json::json!({ "ok": true, "path": path }));
            return;
        }
        if let Some(mut data) = r.data {
            if let Some(map) = data.as_object_mut() {
                map.entry("ok").or_insert(serde_json::json!(true));
                map.insert("tab".into(), serde_json::json!(r.tab));
            }
            inc.reply.ok(data);
            return;
        }
        inc.reply.ok(serde_json::json!({ "ok": true }));
    }

    fn dispatch_call(&mut self, method: &str, params: &serde_json::Value) -> CallOut {
        match method {
            "tabs" => CallOut::Reply(Ok(self.tabs_json())),
            "tab.open" => CallOut::Reply(self.cli_tab_open(params)),
            "tab.close" => CallOut::Reply(self.cli_tab_close(params)),
            "tab.focus" => CallOut::Reply(self.cli_tab_focus(params)),
            "goto" => self.cli_goto(params),
            "back" => self.cli_nav(params, NavCmd::Back),
            "forward" => self.cli_nav(params, NavCmd::Forward),
            "reload" => {
                let nav = if param_bool(params, "hard") {
                    NavCmd::ReloadIgnoreCache
                } else {
                    NavCmd::Reload
                };
                self.cli_nav(params, nav)
            }
            "stop" => self.cli_nav(params, NavCmd::Stop),
            "find.page" => self.cli_find_page(params),
            "snapshot" => self.cli_snapshot(params),
            "find" => CallOut::Reply(self.cli_find_snap(params)),
            "click" | "hover" | "type" | "fill" | "select" | "get" => {
                self.cli_act(method, params)
            }
            "links" => self.cli_links(params),
            "key" => self.cli_key(params),
            "scroll" => self.cli_scroll(params),
            "screenshot" => self.cli_screenshot(params),
            other => CallOut::Reply(Err(format!("unknown method {other}"))),
        }
    }

    fn tabs_json(&self) -> serde_json::Value {
        let tabs: Vec<serde_json::Value> = self
            .cached_tabs
            .iter()
            .map(|t| {
                serde_json::json!({
                    "id": t.id.0,
                    "url": t.url,
                    "title": t.title,
                    "active": t.id == self.cached_active,
                    "loading": t.is_loading,
                    "profile": t.profile,
                    "offscreen": self.offscreen_tabs.contains(&t.id),
                })
            })
            .collect();
        serde_json::json!({
            "tabs": tabs,
            "active": self.cached_active.0,
        })
    }

    fn cli_tab_open(&mut self, params: &serde_json::Value) -> Result<serde_json::Value, String> {
        let url = param_str(params, "url").ok_or_else(|| "missing url".to_string())?;
        let select = param_bool(params, "select");
        let offscreen = param_bool(params, "offscreen");
        if offscreen && select {
            return Err("--offscreen and --select are exclusive".into());
        }
        let workspace = param_str(params, "workspace");
        let opener = param_str(params, "opener");
        let (target_ws, shell_opener) =
            self.resolve_caller_target(workspace.as_deref(), opener.as_deref())?;
        let profile = target_ws
            .as_deref()
            .map(crate::profiles::profile_for_workspace)
            .unwrap_or_else(crate::profiles::showing_profile);
        let id = self.open_tab_with(url.clone(), select, &profile, shell_opener, offscreen);
        self.agent.pending_nav.insert(id, PendingNav::Url(url));
        tracing::info!(
            tab = id.0,
            select,
            offscreen,
            workspace = ?target_ws,
            %profile,
            "cli tab.open"
        );
        Ok(serde_json::json!({
            "id": id.0,
            "selected": select,
            "offscreen": offscreen,
            "profile": profile,
            "workspace": target_ws,
        }))
    }

    fn cli_tab_close(&mut self, params: &serde_json::Value) -> Result<serde_json::Value, String> {
        let id = self.resolve_tab(param_str(params, "tab").as_deref())?;
        let was_offscreen = self.offscreen_tabs.remove(&id);
        self.pending_openers.remove(&id);
        self.offscreen_openers.remove(&id);
        let visible_count = self
            .cached_tabs
            .iter()
            .filter(|t| t.id != id && !self.offscreen_tabs.contains(&t.id))
            .count();
        // Reuse CloseTab path via a synthetic update would recurse; inline.
        if !was_offscreen && visible_count == 0 {
            self.open_tab(BLANK_URL.to_string(), true);
        }
        if !was_offscreen {
            self.remember_closed(id);
        }
        let was_active = self.cached_active == id;
        if was_active {
            if let Some(new_active) = self.pick_new_active_after_close(id) {
                self.switch_active_tab(new_active);
            }
        }
        self.slot().forget_tab(id);
        self.slot().drop_paint_tabs.lock().unwrap().push(id.0);
        self.slot().need_park_prime.lock().unwrap().remove(&id.0);
        let _ = self.cmd_tx.send(Cmd::CloseTab(id));
        self.closed_tabs.insert(id);
        self.cached_tabs.retain(|t| t.id != id);
        self.agent.snaps.remove(&id);
        self.agent.ready.remove(&id);
        self.agent.pending_nav.remove(&id);
        if self.agent.last_tab == Some(id) {
            self.agent.last_tab = None;
        }
        if !was_offscreen {
            self.persist_session();
        }
        Ok(serde_json::json!({ "ok": true }))
    }

    fn cli_tab_focus(&mut self, params: &serde_json::Value) -> Result<serde_json::Value, String> {
        let id = self.resolve_tab(param_str(params, "tab").as_deref())?;
        self.promote_offscreen_tab(id);
        self.switch_active_tab(id);
        self.persist_session();
        Ok(serde_json::json!({ "id": id.0 }))
    }

    fn cli_goto(&mut self, params: &serde_json::Value) -> CallOut {
        let Some(url) = param_str(params, "url") else {
            return CallOut::Reply(Err("missing url".into()));
        };
        let url = crate::util::normalize_url(&url);
        match self.resolve_tab(param_str(params, "tab").as_deref()) {
            Ok(tab) => {
                if param_bool(params, "select") {
                    self.promote_offscreen_tab(tab);
                    self.switch_active_tab(tab);
                    self.persist_session();
                }
                self.engine_nav(tab, NavCmd::LoadUrl(url))
            }
            Err(e) => CallOut::Reply(Err(e)),
        }
    }

    fn cli_nav(&mut self, params: &serde_json::Value, nav: NavCmd) -> CallOut {
        match self.resolve_tab(param_str(params, "tab").as_deref()) {
            Ok(tab) => self.engine_nav(tab, nav),
            Err(e) => CallOut::Reply(Err(e)),
        }
    }

    fn engine_nav(&mut self, tab: TabId, nav: NavCmd) -> CallOut {
        let pending = match &nav {
            NavCmd::LoadUrl(url) => PendingNav::Url(url.clone()),
            _ => PendingNav::AnyLoad,
        };
        self.agent.pending_nav.insert(tab, pending);
        let id = self.agent.next_id;
        self.agent.next_id += 1;
        self.agent.last_tab = Some(tab);
        CallOut::Engine(AgentRequest {
            id,
            tab: tab.0,
            op: AgentOp::Nav(nav),
        })
    }

    fn cli_find_page(&mut self, params: &serde_json::Value) -> CallOut {
        let Some(text) = param_str(params, "text") else {
            return CallOut::Reply(Err("missing text".into()));
        };
        match self.resolve_tab(param_str(params, "tab").as_deref()) {
            Ok(tab) => {
                let id = self.agent.next_id;
                self.agent.next_id += 1;
                self.agent.last_tab = Some(tab);
                CallOut::Engine(AgentRequest {
                    id,
                    tab: tab.0,
                    op: AgentOp::FindPage {
                        text,
                        forward: !param_bool(params, "back"),
                        next: true,
                    },
                })
            }
            Err(e) => CallOut::Reply(Err(e)),
        }
    }

    fn cli_snapshot(&mut self, params: &serde_json::Value) -> CallOut {
        match self.resolve_tab(param_str(params, "tab").as_deref()) {
            Ok(tab) => {
                let subtree = param_str(params, "ref")
                    .and_then(|r| self.lookup_ref(tab, &r).map(|e| e.backend_node_id));
                if param_str(params, "ref").is_some() && subtree.is_none() {
                    return CallOut::Reply(Err(
                        "ref not in the last snapshot for this tab. Run snapshot again, then use --ref from the actions list."
                            .into(),
                    ));
                }
                let id = self.agent.next_id;
                self.agent.next_id += 1;
                self.agent.last_tab = Some(tab);
                CallOut::Engine(AgentRequest {
                    id,
                    tab: tab.0,
                    op: AgentOp::Snapshot {
                        interactive: param_bool(params, "interactive"),
                        subtree_backend: subtree,
                        json: param_bool(params, "json"),
                    },
                })
            }
            Err(e) => CallOut::Reply(Err(e)),
        }
    }

    fn cli_find_snap(&self, params: &serde_json::Value) -> Result<serde_json::Value, String> {
        let q = param_str(params, "text").ok_or_else(|| "missing text".to_string())?;
        let tab = self.resolve_tab(param_str(params, "tab").as_deref())?;
        let snap = self.agent.snaps.get(&tab).ok_or_else(|| {
            "no snapshot for this tab. Run: solactl browser snapshot --tab <id>".to_string()
        })?;
        let hits = ax::find_in_yaml(&snap.yaml, &q);
        Ok(serde_json::json!({ "tab": tab.0, "hits": hits }))
    }

    fn cli_act(&mut self, method: &str, params: &serde_json::Value) -> CallOut {
        let tab = match self.resolve_tab_or_last(param_str(params, "tab").as_deref()) {
            Ok(t) => t,
            Err(e) => return CallOut::Reply(Err(e)),
        };
        let mut r = param_str(params, "ref");
        let x = param_i64(params, "x").and_then(|n| i32::try_from(n).ok());
        let y = param_i64(params, "y").and_then(|n| i32::try_from(n).ok());
        let control_label = param_str(params, "control").or_else(|| {
            if matches!(method, "click" | "hover" | "get") {
                param_str(params, "text")
            } else {
                None
            }
        });
        if r.is_none() {
            if let Some(label) = control_label {
                if matches!(method, "click" | "hover") && (x.is_some() || y.is_some()) {
                    return CallOut::Reply(Err("pass --text or --x/--y, not both".into()));
                }
                if matches!(method, "click" | "hover") {
                    let snap = match self.agent.snaps.get(&tab) {
                        Some(s) => s,
                        None => {
                            return CallOut::Reply(Err(
                                "no snapshot for this tab. Run snapshot, then use --ref or --text."
                                    .into(),
                            ));
                        }
                    };
                    let refs: Vec<RefEntry> = snap.refs.values().cloned().collect();
                    match ax::match_control(&refs, &label) {
                        Ok(hit) => r = Some(hit.r#ref.clone()),
                        Err(e) => return CallOut::Reply(Err(e)),
                    }
                } else if matches!(method, "fill" | "get") {
                    if let Some(snap) = self.agent.snaps.get(&tab) {
                        let refs: Vec<RefEntry> = snap.refs.values().cloned().collect();
                        if let Ok(hit) = ax::match_control(&refs, &label) {
                            r = Some(hit.r#ref.clone());
                        }
                    }
                    if r.is_none() {
                        return self.cli_query_act(method, params, tab, label);
                    }
                }
            }
        }
        if r.is_none() && matches!(method, "click" | "hover") {
            let (Some(x), Some(y)) = (x, y) else {
                return CallOut::Reply(Err(
                    "click needs --ref eN (actions list), --text \"Label\", or both --x and --y"
                        .into(),
                ));
            };
            let id = self.agent.next_id;
            self.agent.next_id += 1;
            self.agent.last_tab = Some(tab);
            let op = if method == "hover" {
                AgentOp::HoverAt { x, y }
            } else {
                AgentOp::ClickAt { x, y }
            };
            return CallOut::Engine(AgentRequest { id, tab: tab.0, op });
        }
        let Some(r) = r else {
            return CallOut::Reply(Err(
                "missing --ref or --control (actions-list name or DOM aria-label)".into(),
            ));
        };
        let entry = match self.lookup_ref(tab, &r) {
            Some(e) => e.clone(),
            None => {
                return CallOut::Reply(Err(
                    "ref not in the last snapshot for this tab. Run snapshot again and use --ref from the actions list."
                        .into(),
                ));
            }
        };
        let id = self.agent.next_id;
        self.agent.next_id += 1;
        self.agent.last_tab = Some(tab);
        let op = match method {
            "click" => AgentOp::Click {
                backend_node_id: entry.backend_node_id,
                role: entry.role.clone(),
                name: entry.name.clone(),
            },
            "hover" => AgentOp::Hover {
                backend_node_id: entry.backend_node_id,
                role: entry.role.clone(),
                name: entry.name.clone(),
            },
            "type" => {
                let Some(text) = param_str(params, "text") else {
                    return CallOut::Reply(Err("missing text".into()));
                };
                AgentOp::Type {
                    backend_node_id: entry.backend_node_id,
                    role: entry.role.clone(),
                    name: entry.name.clone(),
                    text,
                    submit: param_bool(params, "submit"),
                }
            }
            "fill" => {
                let text = match fill_text(params) {
                    Ok(t) => t,
                    Err(e) => return CallOut::Reply(Err(e)),
                };
                AgentOp::Fill {
                    backend_node_id: entry.backend_node_id,
                    role: entry.role.clone(),
                    name: entry.name.clone(),
                    text,
                }
            }
            "get" => AgentOp::Get {
                backend_node_id: entry.backend_node_id,
                role: entry.role.clone(),
                name: entry.name.clone(),
            },
            "select" => {
                let Some(raw) = param_str(params, "values") else {
                    return CallOut::Reply(Err("missing values".into()));
                };
                let values: Vec<String> = raw
                    .split(',')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect();
                AgentOp::Select {
                    backend_node_id: entry.backend_node_id,
                    role: entry.role.clone(),
                    name: entry.name.clone(),
                    values,
                }
            }
            other => return CallOut::Reply(Err(format!("unknown act {other}"))),
        };
        CallOut::Engine(AgentRequest { id, tab: tab.0, op })
    }

    fn cli_key(&mut self, params: &serde_json::Value) -> CallOut {
        let Some(raw) = param_str(params, "chord") else {
            return CallOut::Reply(Err("missing chord".into()));
        };
        let events = match chord::parse_chord(&raw) {
            Ok(e) => e,
            Err(e) => return CallOut::Reply(Err(e)),
        };
        match self.resolve_tab(param_str(params, "tab").as_deref()) {
            Ok(tab) => {
                let id = self.agent.next_id;
                self.agent.next_id += 1;
                self.agent.last_tab = Some(tab);
                CallOut::Engine(AgentRequest {
                    id,
                    tab: tab.0,
                    op: AgentOp::Key { events },
                })
            }
            Err(e) => CallOut::Reply(Err(e)),
        }
    }

    fn cli_scroll(&mut self, params: &serde_json::Value) -> CallOut {
        let dx = param_i64(params, "dx")
            .and_then(|n| i32::try_from(n).ok())
            .unwrap_or(0);
        let dy = param_i64(params, "dy")
            .and_then(|n| i32::try_from(n).ok())
            .unwrap_or(0);
        if dx == 0 && dy == 0 {
            return CallOut::Reply(Err("missing --dx or --dy".into()));
        }
        let x = param_i64(params, "x")
            .and_then(|n| i32::try_from(n).ok())
            .unwrap_or(100);
        let y = param_i64(params, "y")
            .and_then(|n| i32::try_from(n).ok())
            .unwrap_or(100);
        match self.resolve_tab(param_str(params, "tab").as_deref()) {
            Ok(tab) => {
                let id = self.agent.next_id;
                self.agent.next_id += 1;
                self.agent.last_tab = Some(tab);
                CallOut::Engine(AgentRequest {
                    id,
                    tab: tab.0,
                    op: AgentOp::Scroll { dx, dy, x, y },
                })
            }
            Err(e) => CallOut::Reply(Err(e)),
        }
    }

    fn cli_screenshot(&mut self, params: &serde_json::Value) -> CallOut {
        match self.resolve_tab(param_str(params, "tab").as_deref()) {
            Ok(tab) => {
                let path = param_str(params, "path").unwrap_or_else(default_shot_path);
                let id = self.agent.next_id;
                self.agent.next_id += 1;
                self.agent.last_tab = Some(tab);
                CallOut::Engine(AgentRequest {
                    id,
                    tab: tab.0,
                    op: AgentOp::Screenshot { path },
                })
            }
            Err(e) => CallOut::Reply(Err(e)),
        }
    }

    fn cli_query_act(
        &mut self,
        method: &str,
        params: &serde_json::Value,
        tab: TabId,
        query: String,
    ) -> CallOut {
        let op = match method {
            "fill" => match fill_text(params) {
                Ok(text) => AgentOp::FillQuery { query, text },
                Err(e) => return CallOut::Reply(Err(e)),
            },
            "get" => AgentOp::GetQuery { query },
            other => return CallOut::Reply(Err(format!("unknown act {other}"))),
        };
        let id = self.agent.next_id;
        self.agent.next_id += 1;
        self.agent.last_tab = Some(tab);
        CallOut::Engine(AgentRequest {
            id,
            tab: tab.0,
            op,
        })
    }

    fn cli_links(&mut self, params: &serde_json::Value) -> CallOut {
        match self.resolve_tab(param_str(params, "tab").as_deref()) {
            Ok(tab) => {
                let id = self.agent.next_id;
                self.agent.next_id += 1;
                self.agent.last_tab = Some(tab);
                CallOut::Engine(AgentRequest {
                    id,
                    tab: tab.0,
                    op: AgentOp::Links,
                })
            }
            Err(e) => CallOut::Reply(Err(e)),
        }
    }

    fn cli_wait(&mut self, inc: Incoming) {
        let tab = match self.resolve_tab(param_str(&inc.params, "tab").as_deref()) {
            Ok(t) => t,
            Err(e) => {
                inc.reply.err(e);
                return;
            }
        };
        let secs = param_i64(&inc.params, "timeout")
            .and_then(|n| u64::try_from(n).ok())
            .unwrap_or(crate::calls::WAIT_DEFAULT_SECS);
        let text = param_str(&inc.params, "text");
        let control = param_str(&inc.params, "control");
        let pending_nav = self.agent.pending_nav.remove(&tab);
        self.agent.waits.push(PendingWait {
            inc,
            tab,
            text,
            control,
            deadline: Instant::now() + Duration::from_secs(secs.max(1)),
            awaiting_snap: false,
            probed: false,
            saw_busy: false,
            pending_nav,
        });
        self.poll_waits();
    }

    fn poll_waits(&mut self) {
        let now = Instant::now();
        let mut i = 0;
        while i < self.agent.waits.len() {
            if now >= self.agent.waits[i].deadline {
                let snap = self.agent.snaps.get(&self.agent.waits[i].tab);
                let err = wait_timeout_err(&self.agent.waits[i], snap);
                let w = self.agent.waits.remove(i);
                w.inc.reply.err(err);
                continue;
            }
            let tab = self.agent.waits[i].tab;
            let loading = self
                .cached_tabs
                .iter()
                .find(|t| t.id == tab)
                .map(|t| t.is_loading)
                .unwrap_or(true);
            if let Some(control) = self.agent.waits[i].control.clone() {
                if self.agent.waits[i].probed {
                    if let Some(snap) = self.agent.snaps.get(&tab) {
                        let refs: Vec<RefEntry> = snap.refs.values().cloned().collect();
                        if ax::control_present(&refs, &control) {
                            let w = self.agent.waits.remove(i);
                            w.inc.reply.ok(serde_json::json!({
                                "ok": true,
                                "tab": tab.0,
                                "control": control,
                            }));
                            continue;
                        }
                    }
                }
                if !self.agent.waits[i].awaiting_snap {
                    self.agent.waits[i].awaiting_snap = true;
                    let id = self.agent.next_id;
                    self.agent.next_id += 1;
                    self.agent.last_tab = Some(tab);
                    self.agent.wait_snaps.insert(id, tab);
                    let _ = self.cmd_tx.send(Cmd::Agent(AgentRequest {
                        id,
                        tab: tab.0,
                        op: AgentOp::Snapshot {
                            interactive: false,
                            subtree_backend: None,
                            json: false,
                        },
                    }));
                }
            } else if let Some(text) = self.agent.waits[i].text.clone() {
                if self.agent.waits[i].probed {
                    if let Some(snap) = self.agent.snaps.get(&tab) {
                        if !ax::find_in_yaml(&snap.yaml, &text).is_empty() {
                            let w = self.agent.waits.remove(i);
                            w.inc
                                .reply
                                .ok(serde_json::json!({ "ok": true, "tab": tab.0 }));
                            continue;
                        }
                    }
                }
                if !self.agent.waits[i].awaiting_snap {
                    self.agent.waits[i].awaiting_snap = true;
                    let id = self.agent.next_id;
                    self.agent.next_id += 1;
                    self.agent.last_tab = Some(tab);
                    self.agent.wait_snaps.insert(id, tab);
                    let _ = self.cmd_tx.send(Cmd::Agent(AgentRequest {
                        id,
                        tab: tab.0,
                        op: AgentOp::Snapshot {
                            interactive: false,
                            subtree_backend: None,
                            json: false,
                        },
                    }));
                }
            } else if load_wait_done(
                loading,
                self.agent.ready.get(&tab),
                self.agent.waits[i].pending_nav.as_ref(),
                self.agent.waits[i].saw_busy,
            ) {
                let w = self.agent.waits.remove(i);
                w.inc
                    .reply
                    .ok(serde_json::json!({ "ok": true, "tab": tab.0 }));
                continue;
            } else if !self.agent.waits[i].awaiting_snap {
                self.agent.waits[i].awaiting_snap = true;
                let id = self.agent.next_id;
                self.agent.next_id += 1;
                self.agent.last_tab = Some(tab);
                self.agent.wait_snaps.insert(id, tab);
                let _ = self.cmd_tx.send(Cmd::Agent(AgentRequest {
                    id,
                    tab: tab.0,
                    op: AgentOp::ReadyState,
                }));
            }
            i += 1;
        }
    }

    fn lookup_ref(&self, tab: TabId, r: &str) -> Option<&RefEntry> {
        let key = r.trim().trim_start_matches('@');
        self.agent.snaps.get(&tab).and_then(|s| s.refs.get(key))
    }

    fn resolve_tab_or_last(&self, q: Option<&str>) -> Result<TabId, String> {
        if q.is_some() {
            return self.resolve_tab(q);
        }
        if let Some(t) = self.agent.last_tab {
            if self.cached_tabs.iter().any(|x| x.id == t) {
                return Ok(t);
            }
        }
        self.resolve_tab(None)
    }

    fn resolve_tab(&self, q: Option<&str>) -> Result<TabId, String> {
        let Some(q) = q.filter(|s| !s.is_empty()) else {
            if self.cached_tabs.iter().any(|t| t.id == self.cached_active) {
                return Ok(self.cached_active);
            }
            return self
                .cached_tabs
                .first()
                .map(|t| t.id)
                .ok_or_else(|| "no tabs".to_string());
        };
        if let Ok(n) = q.parse::<u64>() {
            if let Some(t) = self.cached_tabs.iter().find(|t| t.id.0 == n) {
                return Ok(t.id);
            }
        }
        let ql = q.to_ascii_lowercase();
        let hits: Vec<&TabInfo> = self
            .cached_tabs
            .iter()
            .filter(|t| {
                t.url.to_ascii_lowercase().contains(&ql)
                    || t.title.to_ascii_lowercase().contains(&ql)
            })
            .collect();
        match hits.len() {
            1 => Ok(hits[0].id),
            0 => Err(format!("no tab matching {q}")),
            n => Err(format!("{n} tabs match {q}; pass an id")),
        }
    }

}

enum CallOut {
    Reply(Result<serde_json::Value, String>),
    Engine(AgentRequest),
}

fn default_shot_path() -> String {
    let mut p = PathBuf::from(std::env::var("XDG_CACHE_HOME").unwrap_or_else(|_| {
        let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".into());
        format!("{home}/.cache")
    }));
    p.push("sola");
    p.push("browser");
    let _ = std::fs::create_dir_all(&p);
    p.push(format!("shot-{}.png", crate::engine::monotonic_ms()));
    p.to_string_lossy().into_owned()
}

impl AgentReply {
    pub fn fail(id: u64, tab: u64, error: impl Into<String>) -> Self {
        Self {
            id,
            tab,
            ok: false,
            error: Some(error.into()),
            yaml: None,
            refs: Vec::new(),
            url: None,
            title: None,
            focused: None,
            dialog_open: false,
            json: false,
            path: None,
            ready: None,
            data: None,
        }
    }

    pub fn ok_data(id: u64, tab: u64, data: serde_json::Value) -> Self {
        Self {
            id,
            tab,
            ok: true,
            error: None,
            yaml: None,
            refs: Vec::new(),
            url: None,
            title: None,
            focused: None,
            dialog_open: false,
            json: false,
            path: None,
            ready: None,
            data: Some(data),
        }
    }
}

fn is_blank_url(url: &str) -> bool {
    let u = url.trim();
    u.is_empty() || u == crate::app::BLANK_URL || u == "about:blank/"
}

fn url_matches_pending(ready: &str, want: &str) -> bool {
    let a = normalize_wait_url(ready);
    let b = normalize_wait_url(want);
    !a.is_empty() && !b.is_empty() && (a == b || a.starts_with(&b) || b.starts_with(&a))
}

fn normalize_wait_url(url: &str) -> String {
    url.trim().trim_end_matches('/').to_ascii_lowercase()
}

/// Wait --load: trust `document.readyState` once the helper has sampled it.
/// CEF `is_loading` sticks `true` on background OSR tabs after the document
/// is done, so the spinner is only the fast path before the first sample.
/// After goto/tab.open, require the new URL — the previous document is also
/// `complete` until navigation starts.
fn load_wait_done(
    spinner: bool,
    ready: Option<&ReadyInfo>,
    pending: Option<&PendingNav>,
    saw_busy: bool,
) -> bool {
    match pending {
        Some(PendingNav::Url(want)) => ready
            .map(|r| r.state == "complete" && url_matches_pending(&r.url, want))
            .unwrap_or(false),
        Some(PendingNav::AnyLoad) => {
            saw_busy
                && ready
                    .map(|r| r.state == "complete" && !is_blank_url(&r.url))
                    .unwrap_or(false)
        }
        None => {
            if let Some(r) = ready {
                if is_blank_url(&r.url) {
                    return false;
                }
                return r.state == "complete";
            }
            !spinner
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reply_data_survives_bincode() {
        let data = serde_json::json!({"value": "hi", "links": [{"href": "/a"}], "n": 2});
        let reply = AgentReply::ok_data(7, 3, data.clone());
        let bytes = bincode::serialize(&reply).unwrap();
        let back: AgentReply = bincode::deserialize(&bytes).unwrap();
        assert_eq!(back.data, Some(data));
        let none = AgentReply::fail(8, 3, "x");
        let back: AgentReply = bincode::deserialize(&bincode::serialize(&none).unwrap()).unwrap();
        assert_eq!(back.data, None);
    }

    fn ready(state: &str, url: &str) -> ReadyInfo {
        ReadyInfo {
            state: state.into(),
            url: url.into(),
        }
    }

    #[test]
    fn load_wait_uses_spinner_before_sample() {
        assert!(!load_wait_done(true, None, None, false));
        assert!(load_wait_done(false, None, None, false));
    }

    #[test]
    fn load_wait_ignores_blank_document() {
        assert!(!load_wait_done(
            false,
            Some(&ready("complete", "about:blank")),
            None,
            false
        ));
        assert!(!load_wait_done(
            true,
            Some(&ready("complete", "")),
            None,
            false
        ));
    }

    #[test]
    fn load_wait_complete_committed_url_wins_over_spinner() {
        assert!(load_wait_done(
            true,
            Some(&ready("complete", "https://example.com/")),
            None,
            false
        ));
        assert!(!load_wait_done(
            true,
            Some(&ready("loading", "https://example.com/")),
            None,
            false
        ));
        assert!(!load_wait_done(
            true,
            Some(&ready("interactive", "https://example.com/")),
            None,
            false
        ));
    }

    #[test]
    fn load_wait_goto_ignores_previous_document() {
        let pending = PendingNav::Url("https://www.wikipedia.org/".into());
        assert!(!load_wait_done(
            true,
            Some(&ready("complete", "https://example.com/")),
            Some(&pending),
            false
        ));
        assert!(load_wait_done(
            true,
            Some(&ready("complete", "https://www.wikipedia.org")),
            Some(&pending),
            false
        ));
    }

    #[test]
    fn load_wait_reload_needs_a_busy_blip() {
        let pending = PendingNav::AnyLoad;
        assert!(!load_wait_done(
            true,
            Some(&ready("complete", "https://example.com/")),
            Some(&pending),
            false
        ));
        assert!(load_wait_done(
            true,
            Some(&ready("complete", "https://example.com/")),
            Some(&pending),
            true
        ));
    }

    #[test]
    fn a_call_the_engine_never_answers_goes_stale() {
        let now = Instant::now();
        let ago = |secs| now.checked_sub(Duration::from_secs(secs)).unwrap();
        let sent = [(1, ago(21)), (2, ago(5)), (3, ago(20))];
        let mut out = stale(sent.into_iter(), now);
        out.sort();
        assert_eq!(out, vec![1, 3]);
    }
}

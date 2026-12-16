use std::collections::{HashMap, HashSet};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use tracing::{info, warn};

use sola_bus::BusClient;
use sola_bus::topics::{
    LaunchAppPayload, LaunchResultPayload, SessionApp, Topic, TopicKind, UserAppExitedPayload,
    Window,
};

/// The open-app set, kept in the session's own file (it is read by no one else).
fn apps_file() -> StateFile {
    StateFile::new("session", "apps.json")
}

/// The saved open-app set; before the first save, what the bus kept.
fn load_persisted(file: &StateFile) -> Vec<Saved> {
    file.load()
        .or_else(|| {
            sola_bus::state::legacy_section::<Vec<SessionApp>>("SessionApps")
                .map(|apps| apps.into_iter().map(Saved::from).collect())
        })
        .unwrap_or_default()
}

use sola_core::state_file::StateFile;
use sola_core::{env, paths};

use crate::adopted::{self, Adopted};
use crate::display;
use crate::saved::{self, Saved};
use crate::tag;
use crate::watch::{Foreign, Owners};

mod foreign;
mod refresh;

/// How long a new compositor runs before the apps that went with the last
/// one are started on it (sola-river and the shell come back first).
const DISPLAY_SETTLE: Duration = Duration::from_secs(2);

/// Hard ceiling for the per-shutdown poll loop: 5s `TimeoutStopSec` set
/// on each scope plus 1s slack.
const SHUTDOWN_POLL_BUDGET: Duration = Duration::from_secs(6);

pub struct AppRecord {
    pub app_id: String,
    pub command: String,
    /// Transient scope unit owning this app's cgroup, e.g. `sola-app-steam-3.scope`.
    pub unit: String,
    /// `systemd-run --scope` client process — sticks around for the
    /// lifetime of the scope and proxies exit status. `try_wait()` on
    /// this is how we detect the user app exiting.
    pub child: Child,
    #[allow(dead_code)]
    pub launched_at: Instant,
    /// True once `systemctl stop` has been issued; suppresses re-stops.
    pub closing: bool,
    /// The compositor it was launched on (`display::live`).
    pub display: Option<String>,
}

/// An app that exited because its compositor went: still in the session,
/// started again on the next compositor.
struct Lost {
    app_id: String,
    command: String,
    display: Option<String>,
}

pub struct Session {
    bus: BusClient,
    children: HashMap<String, Vec<AppRecord>>,
    /// Monotonic, never reused, so concurrent launches of the same
    /// app_id get distinct scope unit names.
    launch_counter: u64,
    call_rx: Option<std::sync::mpsc::Receiver<sola_call::Incoming>>,
    /// Apps that went with their display, waiting for the next compositor.
    lost: Vec<Lost>,
    /// A new compositor, and since when it has answered.
    back_since: Option<(String, Instant)>,
    /// Last session's apps, until sola-river's first window list says which
    /// of them already run ([`Self::restore_session`]).
    restoring: Option<Vec<Saved>>,
    /// Where the open-app set is saved ([`apps_file`]).
    apps: StateFile,
    /// Saved apps found running at start (not started by this process).
    adopted: Vec<Adopted>,
    /// Apps that aren't Sola's, by app id: they live while they have a
    /// window (`crate::watch`).
    foreign: HashMap<String, Foreign>,
    owners: Owners,
    /// The last live window list.
    windows: Vec<Window>,
    /// Apps stopped for a new program, by app id: their command, to start
    /// again once they exit.
    relaunch: HashMap<String, String>,
    /// Apps found running at start, asked to exit for a new program.
    moving: Vec<refresh::Moving>,
}

impl Session {
    pub fn new() -> Self {
        let mut bus = BusClient::new();
        bus.set_app_id("sola-session");
        Self {
            bus,
            children: HashMap::new(),
            launch_counter: 0,
            call_rx: None,
            lost: Vec::new(),
            back_since: None,
            restoring: None,
            apps: apps_file(),
            adopted: Vec::new(),
            foreign: HashMap::new(),
            owners: Owners::default(),
            windows: Vec::new(),
            relaunch: HashMap::new(),
            moving: Vec::new(),
        }
    }

    fn emit_launch_result(&mut self, app_id: &str, command: &str, ok: bool, error: Option<String>) {
        let _ = self.bus.emit(Topic::LaunchResult(LaunchResultPayload {
            app_id: app_id.to_string(),
            command: command.to_string(),
            ok,
            error,
        }));
    }

    fn emit_exited(&mut self, app_id: &str, command: &str, status: std::process::ExitStatus) {
        use std::os::unix::process::ExitStatusExt;
        let payload = UserAppExitedPayload {
            app_id: app_id.to_string(),
            command: command.to_string(),
            code: status.code(),
            signal: status.signal(),
        };
        let _ = self.bus.emit(Topic::UserAppExited(payload));
    }

    /// Save the current open-app set to the session's state file so it can
    /// be restored on the next start. One entry per
    /// `app_id` (a multi-instance app collapses to one), skipping apps
    /// that are already closing. Called on every child-set change — never
    /// standalone at startup, so a stale-empty `children` (after a bare
    /// restart) can't clobber the persisted set.
    fn emit_session_apps(&mut self) {
        let entry = |app_id: &str, command: &str, display: &Option<String>| Saved {
            app_id: app_id.to_string(),
            command: command.to_string(),
            display: display.clone(),
        };
        let children = self.children.iter().filter_map(|(app_id, recs)| {
            recs.iter()
                .find(|r| !r.closing)
                .map(|r| entry(app_id, &r.command, &r.display))
        });
        let lost = self.lost.iter().map(|l| entry(&l.app_id, &l.command, &l.display));
        let adopted = self.adopted.iter().map(|a| entry(&a.app_id, &a.command, &a.display));
        // Last session's apps not yet restored are still in it.
        let waiting = self.restoring.iter().flatten().cloned();
        let apps = saved::one_per_app(children.chain(lost).chain(adopted).chain(waiting));
        self.apps.save(&apps);
    }

    /// One-shot session restore, on sola-river's first window list (`ws`):
    /// it says what is running, so no timer guesses when the list is in.
    ///
    /// Relaunches every app of last session's set (`persisted`) that isn't
    /// already running. The "minus what's running" filter makes this
    /// self-correcting: a cold boot relaunches everything; a bare
    /// `sola-session` restart relaunches nothing (apps still up).
    fn restore_session(&mut self, persisted: &[Saved], ws: &[Window]) {
        let running = saved::running_apps(ws);
        let children_keys: HashSet<String> = self.children.keys().cloned().collect();
        // Saved apps already running (this process restarted under them):
        // keep them in the session while they have windows. Each keeps the
        // compositor it was saved on: when the list is a gone compositor's
        // (`saved::running_apps`), the app went with it, and comes back.
        let on = display::live();
        self.adopted = persisted
            .iter()
            .filter(|a| running.contains(&a.app_id) && !children_keys.contains(&a.app_id))
            .map(|a| Adopted {
                app_id: a.app_id.clone(),
                command: a.command.clone(),
                display: a.display.clone().or_else(|| on.clone()),
                missing_since: None,
            })
            .collect();
        if !self.adopted.is_empty() {
            info!(count = self.adopted.len(), "session restore: keeping the saved apps already running");
        }
        let now = Instant::now();
        for a in self.adopted.iter().filter(|a| tag::is_foreign(&a.command)) {
            self.foreign
                .insert(a.app_id.clone(), Foreign::adopted(&a.command, now));
        }
        let plan = restore_plan(persisted, &running, &children_keys);
        if plan.is_empty() {
            info!(
                persisted = persisted.len(),
                running = running.len(),
                "session restore: nothing to relaunch"
            );
            return;
        }
        // At boot this can run before the compositor answers. An app started
        // with no display to run on (Steam) exits, and leaves the session;
        // the apps wait for one instead, as those that went with a display do.
        if display::live().is_none() {
            info!(count = plan.len(), "session restore: no compositor yet — starting the apps once one answers");
            self.lost.extend(plan.into_iter().map(|app| Lost {
                app_id: app.app_id,
                command: app.command,
                display: None,
            }));
            return;
        }
        info!(count = plan.len(), "session restore: relaunching apps");
        for app in plan {
            self.launch(LaunchAppPayload {
                app_id: app.app_id,
                command: app.command,
            });
        }
    }

    pub fn launch(&mut self, payload: LaunchAppPayload) {
        let _ = self.launch_result(payload);
    }

    fn launch_result(&mut self, payload: LaunchAppPayload) -> Result<serde_json::Value, String> {
        let Some(payload) = self.defer_while_quitting(payload) else {
            return Ok(serde_json::json!({ "deferred": true }));
        };
        let LaunchAppPayload { app_id, command } = payload;
        info!(%app_id, %command, "launch");

        let trimmed = command.trim();
        if trimmed.is_empty() {
            warn!(%app_id, "empty command");
            self.emit_launch_result(&app_id, &command, false, Some("empty command".into()));
            return Err("empty command".into());
        }
        let mut parts = trimmed.split_whitespace();
        let Some(program) = parts.next() else {
            warn!(%app_id, %command, "no program");
            self.emit_launch_result(&app_id, &command, false, Some("no program".into()));
            return Err("no program".into());
        };
        let args: Vec<&str> = parts.collect();

        self.launch_counter += 1;
        let unit = format!(
            "sola-app-{}-{}.scope",
            sanitize_unit_segment(&app_id),
            self.launch_counter
        );

        // Prefer systemd-run --user scopes when a user manager is up (normal
        // TTY dogfood). Loginless install seats often have no systemd --user
        // (runuser without PAM/logind) — scopes fail immediately and apps
        // look like they "launch then quit". Fall back to a direct spawn.
        let use_scope = env::user_systemd_available();
        let mut cmd = if use_scope {
            let mut c = Command::new("systemd-run");
            c.args([
                "--user",
                "--scope",
                "--quiet",
                "--collect",
                &format!("--unit={unit}"),
                &format!("--description=Sola app: {app_id}"),
                "--property=TimeoutStopSec=5s",
                "--property=KillSignal=SIGTERM",
                "--",
                program,
            ]);
            c.args(&args);
            c
        } else {
            info!(%app_id, "user systemd unavailable — direct spawn (no scope)");
            let mut c = Command::new(program);
            c.args(&args);
            c
        };

        let foreign = tag::is_foreign(&command);
        prepare(&mut cmd, &app_id, foreign);

        let unit = if use_scope {
            unit
        } else {
            // Marker so close/shutdown kill the process instead of systemctl.
            format!("direct-{}", sanitize_unit_segment(&app_id))
        };

        match cmd.spawn() {
            Ok(child) => {
                let pid = child.id();
                let on = display::live();
                // Started by this process now: its record supersedes adoption.
                self.adopted.retain(|a| a.app_id != app_id);
                info!(%app_id, %unit, pid, display = ?on, "user app launched");
                self.children
                    .entry(app_id.clone())
                    .or_default()
                    .push(AppRecord {
                        app_id: app_id.clone(),
                        command: command.clone(),
                        unit,
                        child,
                        launched_at: Instant::now(),
                        closing: false,
                        display: on,
                    });
                if foreign {
                    self.watch_foreign(&app_id, &command);
                }
                self.emit_launch_result(&app_id, &command, true, None);
                self.emit_session_apps();
                Ok(serde_json::json!({
                    "app_id": app_id,
                    "command": command,
                    "pid": pid,
                }))
            }
            Err(e) => {
                warn!(%app_id, %e, "spawn failed");
                self.emit_launch_result(&app_id, &command, false, Some(e.to_string()));
                Err(e.to_string())
            }
        }
    }

    pub fn handle(&mut self, topic: Topic) {
        match topic {
            Topic::LaunchApp(p) => self.launch(p),
            Topic::CloseApp(app_id) => self.close(&app_id),
            Topic::CloseWindow(window_id) => self.close_foreign_window(window_id),
            Topic::PackagesMoved(packages) => {
                info!(?packages, "packages moved: checking the apps' programs");
                self.refresh_moved();
            }
            Topic::Shutdown => {
                self.shutdown_all_apps();
                std::process::exit(0);
            }
            _ => {}
        }
    }

    pub fn close(&mut self, app_id: &str) {
        let _ = self.close_result(app_id);
    }

    fn close_result(&mut self, app_id: &str) -> Result<serde_json::Value, String> {
        if self.quit_foreign(app_id, "asked to quit") {
            self.emit_session_apps();
            return Ok(serde_json::json!({ "app_id": app_id, "quitting": true }));
        }
        let Some(records) = self.children.get_mut(app_id) else {
            info!(%app_id, "CloseApp: no live children");
            return Err(format!("no live children for {app_id}"));
        };
        let mut n = 0u32;
        for r in records.iter_mut() {
            if r.closing {
                continue;
            }
            r.closing = true;
            n += 1;
            info!(%app_id, unit = %r.unit, "CloseApp: stopping");
            stop_app_record(r);
        }
        // Drop the now-closing app from the persisted set so a restart
        // doesn't relaunch something the user just closed.
        self.emit_session_apps();
        if n == 0 {
            return Err(format!("no live children for {app_id}"));
        }
        Ok(serde_json::json!({ "app_id": app_id, "stopped": n }))
    }

    /// Stop every scope, then poll for exit up to [`SHUTDOWN_POLL_BUDGET`].
    /// Anything still alive after that gets a hard kill on the systemd-run
    /// client and a second `systemctl stop` on the unit. Belt-and-braces:
    /// systemd's own SIGTERM→SIGKILL escalation will already have cleared
    /// the cgroup in practice, but we don't want to wait forever. Apps that
    /// aren't Sola's quit their own way first (Steam: `-shutdown`), and what
    /// is left of them by then gets SIGKILL too.
    fn shutdown_all_apps(&mut self) {
        let foreign: Vec<String> = self.foreign.keys().cloned().collect();
        for app_id in &foreign {
            self.quit_foreign(app_id, "the desk is ending");
        }
        for f in self.foreign.values_mut() {
            if let Some(q) = f.quit.as_mut() {
                q.then_launch = None;
            }
        }
        for records in self.children.values_mut() {
            for r in records.iter_mut() {
                if r.closing {
                    continue;
                }
                r.closing = true;
                info!(app_id = %r.app_id, unit = %r.unit, "shutdown: stopping");
                stop_app_record(r);
            }
        }

        let deadline = Instant::now() + SHUTDOWN_POLL_BUDGET;
        loop {
            let mut alive = 0usize;
            for records in self.children.values_mut() {
                for r in records.iter_mut() {
                    match r.child.try_wait() {
                        Ok(Some(_)) => {}
                        Ok(None) => alive += 1,
                        Err(e) => {
                            warn!(app_id = %r.app_id, %e, "shutdown: try_wait failed");
                        }
                    }
                }
            }
            self.step_quits(Instant::now());
            if (alive == 0 && !self.foreign_quitting()) || Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        self.kill_foreign();

        for records in self.children.values_mut() {
            for r in records.iter_mut() {
                if let Ok(None) = r.child.try_wait() {
                    warn!(app_id = %r.app_id, unit = %r.unit, pid = r.child.id(), "shutdown: forcing down");
                    // SAFETY: kill(2) is unconditionally safe to call.
                    unsafe { libc::kill(r.child.id() as i32, libc::SIGKILL) };
                    if !r.unit.starts_with("direct-") {
                        stop_scope(&r.unit);
                    }
                }
            }
        }
    }

    pub fn tick(&mut self) {
        self.reap_exited();
        self.settle_adopted();
        self.bring_back_lost();
        self.step_foreign();
        self.step_moving();
    }

    /// One bus message: a live window list goes to the adopted apps (a
    /// retraction, sola-river down, says nothing about them). The first
    /// restores last session, and starts again the apps found running on
    /// an old program (told by their windows' pids).
    pub fn on_message(&mut self, msg: &sola_bus::Message) {
        match Topic::parse(msg) {
            Some(Topic::Windows(ws)) if msg.sticky => {
                let restoring = self.restoring.take();
                if let Some(persisted) = &restoring {
                    self.restore_session(persisted, &ws);
                }
                let open: HashSet<String> = ws.iter().map(|w| w.app_id.clone()).collect();
                adopted::note_windows(&mut self.adopted, &open, Instant::now());
                self.note_foreign_windows(ws);
                if restoring.is_some() {
                    self.refresh_moved();
                }
            }
            Some(topic) => self.handle(topic),
            None => {}
        }
    }

    /// Adopted apps whose windows stayed gone: closed, or (their
    /// compositor changed) gone with the display, to come back.
    fn settle_adopted(&mut self) {
        let gone = adopted::gone(&mut self.adopted, Instant::now());
        if gone.is_empty() {
            return;
        }
        let live = display::live();
        for a in gone {
            if display::went_with_display(a.display.as_deref(), live.as_deref()) {
                info!(app_id = %a.app_id, "adopted app went with its display; it comes back on the next one");
                if !self.lost.iter().any(|l| l.app_id == a.app_id) {
                    self.lost.push(Lost {
                        app_id: a.app_id,
                        command: a.command,
                        display: a.display,
                    });
                }
            } else {
                info!(app_id = %a.app_id, "adopted app closed (its windows are gone)");
            }
        }
        self.emit_session_apps();
    }

    fn reap_exited(&mut self) {
        let mut to_emit: Vec<(String, String, std::process::ExitStatus)> = Vec::new();
        // Asked once, and only when something exited: it connects.
        let mut now: Option<Option<String>> = None;
        let mut lost: Vec<Lost> = Vec::new();
        for (_app_id, records) in self.children.iter_mut() {
            records.retain_mut(|r| match r.child.try_wait() {
                Ok(Some(status)) => {
                    let live = now.get_or_insert_with(display::live);
                    tracing::debug!(app_id = %r.app_id, launched_on = ?r.display, now = ?live, "display at exit");
                    if !r.closing && display::went_with_display(r.display.as_deref(), live.as_deref()) {
                        info!(app_id = %r.app_id, ?status, "app went with its display; it comes back on the next one");
                        lost.push(Lost {
                            app_id: r.app_id.clone(),
                            command: r.command.clone(),
                            display: r.display.clone(),
                        });
                    }
                    to_emit.push((r.app_id.clone(), r.command.clone(), status));
                    false
                }
                Ok(None) => true,
                Err(e) => {
                    warn!(app_id = %r.app_id, pid = r.child.id(), %e, "try_wait failed");
                    true
                }
            });
        }
        self.children.retain(|_, v| !v.is_empty());
        for l in lost {
            if !self.lost.iter().any(|k| k.app_id == l.app_id) {
                self.lost.push(l);
            }
        }
        let reaped_any = !to_emit.is_empty();
        for (app_id, command, status) in to_emit {
            info!(%app_id, ?status, "user app exited");
            self.emit_exited(&app_id, &command, status);
            self.relaunch_moved(&app_id);
        }
        if reaped_any {
            self.emit_session_apps();
        }
    }
}

impl Session {
    /// Start the apps that went with the last compositor once a new one has
    /// answered for [`DISPLAY_SETTLE`].
    fn bring_back_lost(&mut self) {
        if self.lost.is_empty() {
            return;
        }
        let Some(now) = display::live() else {
            self.back_since = None;
            return;
        };
        let before = self.lost.len();
        self.lost.retain(|l| l.display.as_deref() != Some(now.as_str()));
        if self.lost.len() != before {
            // Their compositor still answers: they exited on their own.
            self.emit_session_apps();
            if self.lost.is_empty() {
                return;
            }
        }
        match &self.back_since {
            Some((id, at)) if *id == now => {
                if at.elapsed() < DISPLAY_SETTLE {
                    return;
                }
            }
            _ => {
                self.back_since = Some((now, Instant::now()));
                return;
            }
        }
        self.back_since = None;
        for l in std::mem::take(&mut self.lost) {
            if self.children.contains_key(&l.app_id) {
                continue;
            }
            info!(app_id = %l.app_id, "the display is back: starting it again");
            self.launch(LaunchAppPayload {
                app_id: l.app_id,
                command: l.command,
            });
        }
    }
}

/// The environment and output of an app (and of its quit command): the
/// compositor and X display it runs on, and its log. One that isn't Sola's
/// carries its tag ([`tag::VAR`]).
fn prepare(cmd: &mut Command, app_id: &str, foreign: bool) {
    if let Some(name) = env::child_wayland_display() {
        cmd.env("WAYLAND_DISPLAY", name);
        // TTY launch leaves XDG_SESSION_TYPE=tty on the tree.
        // Chromium/Electron camera + xdg-desktop-portal treat that
        // as not-Wayland. Nested gamescope sets x11 itself.
        cmd.env("XDG_SESSION_TYPE", "wayland");
    } else {
        warn!("no WAYLAND_DISPLAY available");
    }
    if let Some(display) = env::x_display() {
        cmd.env("DISPLAY", display);
    }
    // Ensure seat apps inherit a runtime dir for wayland sockets, etc.
    if let Ok(runtime) = std::env::var("XDG_RUNTIME_DIR") {
        cmd.env("XDG_RUNTIME_DIR", runtime);
    }

    // sola launches us (a MANAGED process) with SOLA_NO_SELF_WATCH=1
    // so we don't double-restart — sola already respawns its managed
    // set on binary change. But `systemd-run --scope` execs the user
    // app as our child, so it would inherit that flag and skip its
    // own self-watch. User apps are NOT in sola's managed set, so
    // nothing else restarts them on redeploy — they must self-watch.
    // Strip the flag so the kit's startup() arms watch_own_binary and
    // `cargo make install <app>` reloads the running app.
    cmd.env_remove("SOLA_NO_SELF_WATCH");

    // Capture the app's own stdout+stderr to a durable per-app log at
    // `/opt/sola/log/app-<id>.log`. Without this the scope's output is
    // lost, so an app that dies during restore before it can log anything
    // itself (a cold-boot GPU/wayland race, a panic before its own tracing
    // hook is armed, an `iced::Result` error) leaves nothing to diagnose.
    // Always on — no flag to remember. Falls back to inheriting
    // sola-session's stdio if the log file can't be opened.
    cmd.stdin(Stdio::null());
    if let Some(out) = app_log_file(app_id) {
        match out.try_clone() {
            Ok(err) => {
                cmd.stdout(Stdio::from(out));
                cmd.stderr(Stdio::from(err));
            }
            Err(e) => warn!(%app_id, %e, "app capture: fd clone failed, inheriting stdio"),
        }
    }
    if foreign {
        cmd.env(tag::VAR, app_id);
    }
    // Each app leads a session of its own, as sshd's logins do: PID 1
    // stops `svc:sola-session` by signalling its process group, so an app
    // left in that group went down with every restart of the session
    // manager (a `pkg:sola` apply), `keep_children` or not.
    // SAFETY: setsid(2) is async-signal-safe; a fresh child is never a
    // group leader, so it cannot fail here.
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
}

/// Stop a launched app: systemd scope or direct child process.
fn stop_app_record(r: &AppRecord) {
    if r.unit.starts_with("direct-") {
        // Direct spawn — SIGTERM the process (and process group if possible).
        // SAFETY: kill(2) is safe for a pid we own.
        unsafe {
            libc::kill(r.child.id() as i32, libc::SIGTERM);
        }
        return;
    }
    stop_scope(&r.unit);
}

/// `systemctl --user stop --no-block <unit>`. Returns immediately — we
/// poll the systemd-run client for the scope's actual exit elsewhere.
fn stop_scope(unit: &str) {
    match Command::new("systemctl")
        .args(["--user", "stop", "--no-block", unit])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(mut child) => {
            // Reap immediately so we don't leave a zombie. systemctl
            // with --no-block returns within a few ms.
            let _ = child.wait();
        }
        Err(e) => warn!(%unit, %e, "failed to spawn systemctl stop"),
    }
}

/// Replace anything outside `[A-Za-z0-9_-]` with `_` so the result is a
/// safe systemd unit-name segment. App IDs are usually plain ASCII
/// already; this is just defense.
fn sanitize_unit_segment(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Cap for a per-app capture log before it's truncated on the next launch, so
/// a chatty long-lived app (steam, an editor) can't grow it without bound.
/// Crash-on-launch output is tiny and is written *after* this truncation, so
/// bounding here never races away an imminent failure's log.
const APP_LOG_MAX_BYTES: u64 = 8 * 1024 * 1024;

/// Open the durable per-app capture log at `<log dir>/app-<id>.log`
/// ([`paths::log_dir`]; create + append), truncating first if it has grown past
/// [`APP_LOG_MAX_BYTES`]. Returns `None` — leaving the caller on inherited
/// stdio — if the directory or file can't be opened.
fn app_log_file(app_id: &str) -> Option<std::fs::File> {
    let dir = paths::log_dir();
    if let Err(e) = std::fs::create_dir_all(dir) {
        warn!(%app_id, %e, dir = %dir.display(), "app capture: could not create log dir");
        return None;
    }
    let path = dir.join(format!("app-{}.log", sanitize_unit_segment(app_id)));
    let oversized = std::fs::metadata(&path)
        .map(|m| m.len() > APP_LOG_MAX_BYTES)
        .unwrap_or(false);

    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).write(true);
    if oversized {
        opts.truncate(true);
    } else {
        opts.append(true);
    }
    match opts.open(&path) {
        Ok(f) => Some(f),
        Err(e) => {
            warn!(%app_id, %e, "app capture: could not open {}", path.display());
            None
        }
    }
}

/// Apps renamed since a session was saved: `(old app id, new app id)`. A
/// saved command that names the old binary runs the new one.
const RENAMED: &[(&str, &str)] = &[("sola-workspaces", "sola-projects")];

fn renamed(app: &Saved) -> Saved {
    match RENAMED.iter().find(|(old, _)| *old == app.app_id) {
        Some((old, new)) => Saved {
            app_id: new.to_string(),
            command: app.command.replace(old, new),
            display: app.display.clone(),
        },
        None => app.clone(),
    }
}

/// The subset of `persisted` to relaunch on restore (renamed apps under
/// their new names): apps that aren't already running (per the sticky
/// `Windows` list) and aren't already a tracked child. Keeps restore from
/// duplicating live apps.
fn restore_plan(
    persisted: &[Saved],
    running: &HashSet<String>,
    children_keys: &HashSet<String>,
) -> Vec<Saved> {
    let mut seen = HashSet::new();
    persisted
        .iter()
        .map(renamed)
        .filter(|a| !running.contains(&a.app_id) && !children_keys.contains(&a.app_id))
        .filter(|a| seen.insert(a.app_id.clone()))
        .collect()
}

/// Topics sola-session needs. Re-applied after every bus reconnect so a
/// mid-session `sola-bus` restart does not leave LaunchApp undelivered
/// (a launcher toast with no process).
const SESSION_TOPICS: &[TopicKind] = &[
    TopicKind::LaunchApp,
    TopicKind::CloseApp,
    // A non-Sola app's last window closed from Sola quits it.
    TopicKind::CloseWindow,
    TopicKind::Shutdown,
    // For session restore: the sticky current-window list (to skip apps
    // already running).
    TopicKind::Windows,
    // An apply moved packages: apps on an old program start again.
    TopicKind::PackagesMoved,
];

fn connect_and_subscribe(bus: &mut BusClient) {
    bus.connect_blocking(Duration::from_secs(1));
    if let Err(e) = bus.subscribe(SESSION_TOPICS) {
        warn!(%e, "sola-session subscribe failed");
    }
    info!("sola-session connected to bus");
}

pub fn run() {
    let mut session = Session::new();

    connect_and_subscribe(&mut session.bus);
    session.call_rx = Some(sola_call::start_provider(
        sola_call::methods::OWNER_DESK,
        "sola-session",
        sola_call::methods::desk_methods(),
    ));

    // Last session's apps wait for sola-river's window list
    // ([`Session::on_message`]).
    session.restoring = Some(load_persisted(&session.apps));

    let poll = Duration::from_millis(500);
    loop {
        // sola-bus restarts drop the reader; kit apps reconnect via their
        // poller. Session is the LaunchApp owner — must reconnect itself or
        // launcher spawns vanish (toast only).
        if !session.bus.is_connected() {
            warn!("sola-session bus disconnected; reconnecting");
            connect_and_subscribe(&mut session.bus);
        }

        while let Some(msg) = session.bus.try_recv() {
            session.on_message(&msg);
        }
        if let Some(msg) = session.bus.recv_timeout(poll) {
            session.on_message(&msg);
        }
        session.drain_calls();
        session.tick();
    }
}

impl Session {
    fn drain_calls(&mut self) {
        let mut batch = Vec::new();
        let mut dead = false;
        if let Some(rx) = self.call_rx.as_ref() {
            loop {
                match rx.try_recv() {
                    Ok(inc) => batch.push(inc),
                    Err(std::sync::mpsc::TryRecvError::Empty) => break,
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        dead = true;
                        break;
                    }
                }
            }
        }
        if dead {
            self.call_rx = None;
        }
        for inc in batch {
            self.handle_call(inc);
        }
    }

    fn handle_call(&mut self, inc: sola_call::Incoming) {
        match inc.method.as_str() {
            "launch" => {
                let app_id = inc
                    .params
                    .get("app_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                if app_id.is_empty() {
                    inc.reply.err("missing app_id");
                    return;
                }
                let command = inc
                    .params
                    .get("command")
                    .and_then(|v| v.as_str())
                    .map(str::to_string)
                    .unwrap_or_else(|| default_command(&app_id));
                match self.launch_result(LaunchAppPayload { app_id, command }) {
                    Ok(data) => inc.reply.ok(data),
                    Err(e) => inc.reply.err(e),
                }
            }
            "close" => {
                let Some(app_id) = inc.params.get("app_id").and_then(|v| v.as_str()) else {
                    inc.reply.err("missing app_id");
                    return;
                };
                match self.close_result(app_id) {
                    Ok(data) => inc.reply.ok(data),
                    Err(e) => inc.reply.err(e),
                }
            }
            other => inc.reply.err(format!("unknown method {other}")),
        }
    }
}

fn default_command(app_id: &str) -> String {
    let path = paths::bin_path(app_id);
    if path.exists() {
        path.display().to_string()
    } else {
        app_id.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app(id: &str, cmd: &str) -> Saved {
        Saved { app_id: id.into(), command: cmd.into(), display: None }
    }

    /// A session that saves into `dir`, not the real state file.
    fn session_in(dir: &tempfile::TempDir) -> Session {
        let mut session = Session::new();
        session.apps = StateFile::at(dir.path().join("apps.json"));
        session
    }

    fn set(ids: &[&str]) -> HashSet<String> {
        ids.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn the_saved_set_reads_back() {
        let dir = tempfile::tempdir().unwrap();
        let file = StateFile::at(dir.path().join("apps.json"));
        let apps = vec![app("sola-mail", "sola-mail")];
        file.save(&apps);
        assert_eq!(load_persisted(&file), apps);
    }

    fn windows(sticky: bool, apps: &[&str]) -> sola_bus::Message {
        let ws = apps
            .iter()
            .enumerate()
            .map(|(i, a)| Window {
                window_id: i as u32 + 1,
                app_id: a.to_string(),
                title: String::new(),
                pid: None,
            })
            .collect();
        let mut msg = Topic::Windows(ws).to_message();
        msg.sticky = sticky;
        msg
    }

    #[test]
    fn last_session_waits_for_the_window_list() {
        let dir = tempfile::tempdir().unwrap();
        let mut session = session_in(&dir);
        session.restoring = Some(vec![app("sola-mail", "/no/such/sola-mail")]);
        // A retraction (sola-river gone) says nothing about what runs.
        session.on_message(&windows(false, &["sola-mail"]));
        assert!(session.restoring.is_some());
        assert!(session.adopted.is_empty());
        // The list: the saved app runs, so it is kept, not started again.
        session.on_message(&windows(true, &["sola-mail"]));
        assert!(session.restoring.is_none());
        let adopted: Vec<&str> = session.adopted.iter().map(|a| a.app_id.as_str()).collect();
        assert_eq!(adopted, ["sola-mail"]);
        assert!(session.children.is_empty());
    }

    /// Its windows have been gone for the whole grace.
    fn windows_gone_long_enough(session: &mut Session) {
        session.on_message(&windows(true, &[]));
        for a in &mut session.adopted {
            a.missing_since = Some(Instant::now() - adopted::GRACE);
        }
        session.settle_adopted();
    }

    #[test]
    fn an_app_adopted_from_a_gone_compositors_list_comes_back() {
        // canto, 2026-12-16: `oath desk stop` + `oath desk`. The new session
        // read the ended sola-river's list, which the bus kept: the apps
        // seemed to run, then their windows were gone, and they were dropped
        // as closed.
        let dir = tempfile::tempdir().unwrap();
        let mut session = session_in(&dir);
        let mail = Saved { display: Some("1-1".into()), ..app("sola-mail", "/no/such/sola-mail") };
        session.restoring = Some(vec![mail]);
        session.on_message(&windows(true, &["sola-mail"]));
        assert_eq!(session.adopted[0].display.as_deref(), Some("1-1"), "the compositor it was saved on");
        windows_gone_long_enough(&mut session);
        let lost: Vec<&str> = session.lost.iter().map(|l| l.app_id.as_str()).collect();
        assert_eq!(lost, ["sola-mail"], "it went with its compositor");
        let saved = load_persisted(&session.apps);
        assert_eq!(saved.iter().map(|a| a.app_id.as_str()).collect::<Vec<_>>(), ["sola-mail"]);
    }

    #[test]
    fn an_adopted_app_on_the_live_compositor_closes_when_its_windows_go() {
        // No compositor saved (a file from before): the live one, as before.
        let dir = tempfile::tempdir().unwrap();
        let mut session = session_in(&dir);
        session.restoring = Some(vec![app("sola-mail", "/no/such/sola-mail")]);
        session.on_message(&windows(true, &["sola-mail"]));
        assert_eq!(session.adopted.len(), 1);
        windows_gone_long_enough(&mut session);
        assert!(session.lost.is_empty(), "closed");
        assert!(load_persisted(&session.apps).is_empty());
    }

    #[test]
    fn the_saved_set_is_one_per_app_sorted() {
        let apps = saved::one_per_app([
            app("sola-terminal", "/opt/sola/bin/sola-terminal"),
            app("helium", "helium"),
            // Duplicate app_id (a second instance) collapses to one entry.
            app("sola-terminal", "/opt/sola/bin/sola-terminal"),
        ]);
        assert_eq!(apps, vec![
            app("helium", "helium"),
            app("sola-terminal", "/opt/sola/bin/sola-terminal"),
        ]);
    }

    #[test]
    fn restore_plan_excludes_running_and_children() {
        let persisted = vec![app("a", "a"), app("b", "b"), app("c", "c")];
        let running = set(&["b"]);
        let children = set(&["c"]);
        let plan = restore_plan(&persisted, &running, &children);
        assert_eq!(plan, vec![app("a", "a")]);
    }

    #[test]
    fn restore_plan_empty_when_all_running() {
        // The bare-restart case: every persisted app is already up, so the
        // restore relaunches nothing (no duplicates).
        let persisted = vec![app("a", "a"), app("b", "b")];
        let running = set(&["a", "b"]);
        let plan = restore_plan(&persisted, &running, &HashSet::new());
        assert!(plan.is_empty());
    }

    #[test]
    fn restore_plan_relaunches_all_on_cold_boot() {
        let persisted = vec![app("a", "a"), app("b", "b")];
        let plan = restore_plan(&persisted, &HashSet::new(), &HashSet::new());
        assert_eq!(plan, persisted);
    }

    #[test]
    fn restore_plan_runs_a_renamed_app_under_its_new_name() {
        let persisted = vec![
            app("sola-workspaces", "/bin/sola-workspaces"),
            app("sola-projects", "/bin/sola-projects"),
        ];
        let plan = restore_plan(&persisted, &HashSet::new(), &HashSet::new());
        assert_eq!(plan, vec![app("sola-projects", "/bin/sola-projects")]);
    }
}

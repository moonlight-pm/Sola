use std::collections::HashMap;
use std::io::Write;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::OnceLock;
use std::time::Duration;

/// Which tmux server this process talks to.
///
/// `sola-terminal` keeps the historical defaults (`sola` / `sola-tmux.service`
/// / `sola-` sessions). Other apps that reuse this crate as a library must
/// call [`configure`] **before** any tmux helper so they do not share that
/// server or collide on session names.
pub struct TmuxIdentity {
    pub socket: &'static str,
    pub unit: &'static str,
    pub session_prefix: &'static str,
}

const DEFAULT_IDENTITY: TmuxIdentity = TmuxIdentity {
    socket: "sola",
    unit: "sola-tmux.service",
    session_prefix: "sola-",
};

static IDENTITY: OnceLock<TmuxIdentity> = OnceLock::new();

/// Pin the tmux socket / unit / session prefix for this process.
/// First call wins; later calls are ignored so a library consumer cannot
/// clobber the binary that already configured itself.
pub fn configure(socket: &'static str, unit: &'static str, session_prefix: &'static str) {
    let _ = IDENTITY.set(TmuxIdentity {
        socket,
        unit,
        session_prefix,
    });
}

fn identity() -> &'static TmuxIdentity {
    IDENTITY.get().unwrap_or(&DEFAULT_IDENTITY)
}

/// This process's tmux socket name (`-L`).
pub(crate) fn socket() -> &'static str {
    identity().socket
}

fn config_path() -> PathBuf {
    let config_dir = std::env::var("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".to_string());
            PathBuf::from(home).join(".config")
        });
    config_dir.join("sola").join("tmux.conf")
}

pub fn ensure_config() -> Result<PathBuf, std::io::Error> {
    let path = config_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&path, TMUX_CONF)?;
    Ok(path)
}

/// Reload the config on an already-running tmux server.
/// The -f flag on tmux_cmd only applies at server startup, so if the server
/// was started with an older config, new options won't take effect without this.
pub fn reload_config() {
    if let Ok(conf) = ensure_config() {
        let _ = tmux_cmd_raw()
            .args(["source-file", &conf.to_string_lossy()])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
}

// TERM_PROGRAM=alacritty: Sola's grid is alacritty_terminal with
// kitty_keyboard=true. Apps like Grok only *request* the kitty keyboard
// protocol when they recognise a KKP-capable host. COLORTERM unlocks truecolor.
//
// extended-keys always (not "on"): Grok/Claude request extended keys via the
// kitty push sequence, which tmux does not implement — under "on" the request
// is ignored and CSI-u from the outer terminal is never accepted, so
// Shift+Enter collapses to plain Enter. "always" keeps CSI-u acceptance on
// permanently; our encoder always emits CSI-u for Shift/Ctrl+Enter to match.
//
// update-environment pulls the client-side values into the session on
// create/attach; set-environment -g seeds the global env for new panes even
// when a session already exists. WAYLAND_DISPLAY and XDG_SESSION_TYPE come
// from the client too: a server started outside the desktop session (a
// service, at boot) has neither, and the river socket's name is only known
// once the session is up.
//
// smcup/rmcup are forwarded. tmux sends smcup when a client attaches, so
// the outer grid is on the alternate screen for the whole session. That
// grid keeps a real scrollback (see `arm_alternate_scrollback`). Codex
// writes the transcript with a scroll region and scroll-up; the wheel
// moves that buffer. Cursor keys stay with the app (command history).
// Stripping smcup left the outer grid on the primary screen while tmux
// drew the pane with cursor addressing, so the wheel had nothing to show.
//
// `set -gu terminal-overrides` drops a sticky `*:smcup@:rmcup@` left on a
// server that was started from an older config. `source-file` does not
// delete an option this file no longer mentions.
//
// `hyperlinks` passes OSC 8 links to the grid, where every cell of a link
// wrapped over several rows names the whole URL. `set-clipboard on` passes a
// program's OSC 52 copy; tmux drops it under the default, `external`. Both
// reach the emulator, which is what acts on them.
//
// `session-closed` ends a session's drop-down terminal with it: Projects
// runs one as `drop-<session>` beside the session. However the session
// closes (ended from any computer, its shell exiting, killed by hand), the
// server that held it kills the drop-down. Any other name finds nothing.
pub(crate) const TMUX_CONF: &str = "\
set -gu terminal-overrides
set -g status off
set -g prefix None
unbind -a
set -g mouse off
set -g history-limit 10000
set -g window-size latest
set -g default-terminal xterm-256color
set -g escape-time 0
set -g extended-keys always
set -g extended-keys-format csi-u
set -as terminal-features 'xterm*:extkeys:hyperlinks'
set -g set-clipboard on
set -g set-titles off
set -g allow-passthrough on
set -ga update-environment ' TERM_PROGRAM TERM_PROGRAM_VERSION COLORTERM WAYLAND_DISPLAY XDG_SESSION_TYPE'
set-environment -g TERM_PROGRAM alacritty
set-environment -g COLORTERM truecolor
set-hook -g session-closed \"run-shell 'tmux -S #{socket_path} kill-session -t =drop-#{hook_session_name} 2>/dev/null || true'\"
";

/// Remove a stale tmux socket left behind by a crashed or killed server.
/// Without this, all tmux commands fail with "server exited unexpectedly"
/// until someone manually deletes the socket file.
///
/// Only removes the socket when tmux explicitly reports "no server running"
/// on stderr. Any other failure (tmux not spawnable, unknown error) is left
/// alone so we don't destroy a healthy server's socket on a transient error.
pub fn cleanup_stale_socket() {
    let output = match tmux_cmd_raw().args(["ls"]).output() {
        Ok(out) => out,
        Err(e) => {
            tracing::warn!("tmux ls failed to spawn, leaving socket alone: {e}");
            return;
        }
    };

    if output.status.success() {
        return;
    }

    let stderr = String::from_utf8_lossy(&output.stderr);
    if !stderr.contains("no server running") {
        tracing::warn!(
            "tmux ls failed unexpectedly, leaving socket alone: {}",
            stderr.trim()
        );
        return;
    }

    let uid = unsafe { libc::getuid() };
    let socket_path = PathBuf::from(format!("/tmp/tmux-{uid}/{}", identity().socket));
    if socket_path.exists() {
        tracing::info!("Removing stale tmux socket: {}", socket_path.display());
        let _ = std::fs::remove_file(&socket_path);
    }
}

/// Kill any orphaned tmux client processes from previous Sola runs.
///
/// Scans /proc for processes whose kernel-set name is `tmux: client` and whose
/// cmdline mentions our socket (`-L <socket>`). `tmux list-clients` misses "ghost"
/// clients whose server-side connection has already been closed — those are
/// stuck in poll() forever, invisible to the server, but still alive. Reading
/// /proc/*/status finds them by name regardless of connection state.
///
/// We distinguish clients from the server via the kernel name (`tmux: server`
/// vs `tmux: client`), so this can never kill the live server.
pub fn kill_orphaned_clients() {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return;
    };
    let self_pid = std::process::id() as i32;

    for entry in entries.flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<i32>() else {
            continue;
        };
        if pid == self_pid {
            continue;
        }

        let status_path = entry.path().join("status");
        let Ok(status) = std::fs::read_to_string(&status_path) else {
            continue;
        };
        let is_client = status.lines().any(|l| l == "Name:\ttmux: client");
        if !is_client {
            continue;
        }

        // A live sola-terminal / sola-projects still owns this client.
        // LaunchApp always spawns a new process; sweeping those clients
        // hangs up the other window's PTY (which then kills the tmux
        // session on PtyExit). Ghosts from a dead app are reparented to
        // PID 1 (or a subreaper); only those are safe to reap.
        let ppid = status.lines().find_map(|l| {
            l.strip_prefix("PPid:\t")
                .and_then(|s| s.parse::<i32>().ok())
        });
        if let Some(ppid) = ppid {
            if ppid > 1 && std::path::Path::new(&format!("/proc/{ppid}")).is_dir() {
                continue;
            }
        }

        let cmdline_path = entry.path().join("cmdline");
        let Ok(cmdline) = std::fs::read(&cmdline_path) else {
            continue;
        };
        // cmdline args are NUL-separated; scan for the socket flag pair.
        let parts: Vec<&[u8]> = cmdline.split(|&b| b == 0).collect();
        let matches_socket = parts
            .windows(2)
            .any(|w| w[0] == b"-L" && w[1] == identity().socket.as_bytes());
        if !matches_socket {
            continue;
        }

        tracing::info!("Killing orphaned tmux client pid={pid}");
        // KILL: a ghost stuck writing to a terminal nobody reads catches TERM
        // and never gets to act on it. Its session is the server's, unharmed.
        unsafe {
            libc::kill(pid, libc::SIGKILL);
        }
    }
}

/// Raw tmux command without config file (used for health checks where
/// config doesn't matter and ensure_config side effects aren't wanted).
fn tmux_cmd_raw() -> std::process::Command {
    let mut cmd = std::process::Command::new("tmux");
    cmd.args(["-L", identity().socket]);
    cmd
}

pub fn tmux_cmd() -> std::process::Command {
    let mut cmd = std::process::Command::new("tmux");
    cmd.args(["-L", identity().socket]);
    if let Ok(conf) = ensure_config() {
        cmd.args(["-f", &*conf.to_string_lossy()]);
    }
    cmd
}

pub fn session_name(id: &str) -> String {
    format!("{}{id}", identity().session_prefix)
}

fn exact_session_name(session: &str) -> &str {
    session
        .strip_prefix('=')
        .unwrap_or(session)
        .trim_end_matches(':')
}

/// tmux `-t` for **session** commands (`has-session`, `kill-session`,
/// `attach-session`, env). `=` is an exact session name so `sws-ws-foo`
/// does not match a split leaf `sws-ws-foo-p` (prefix match is tmux's
/// default).
///
/// Do **not** pass this to pane/window commands — see [`pane_target`].
pub fn session_target(session: &str) -> String {
    format!("={}", exact_session_name(session))
}

/// tmux `-t` for **pane/window** commands (`capture-pane`, `paste-buffer`,
/// `send-keys`, `display-message`, `resize-window`).
///
/// A bare `=session` is parsed as an exact *pane* name, so
/// `capture-pane -t =sws-ws-foo` fails with `can't find pane`. The
/// trailing `:` is "that exact session's current window/pane".
pub fn pane_target(session: &str) -> String {
    format!("{}:", session_target(session))
}

fn tmux_fail(verb: &str, output: &std::process::Output) -> String {
    format!(
        "tmux {verb} exited {}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    )
}

/// Inverse of [`session_name`] when `session` uses this process's prefix.
pub fn pane_id_from_session(session: &str) -> Option<String> {
    session
        .strip_prefix(identity().session_prefix)
        .filter(|id| !id.is_empty())
        .map(String::from)
}

/// Sessions on our socket with last-activity time (unix seconds).
pub fn list_sessions_activity() -> Option<Vec<(String, u64)>> {
    let output = tmux_cmd()
        .args(["ls", "-F", "#{session_name} #{session_activity}"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .output()
        .ok()?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        if stderr.contains("no server running") || stderr.contains("error connecting to") {
            return Some(Vec::new());
        }
        tracing::warn!("tmux ls (activity) failed: {}", stderr.trim());
        return None;
    }
    Some(
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|line| {
                let (name, activity) = line.rsplit_once(' ')?;
                if !name.starts_with(identity().session_prefix) {
                    return None;
                }
                Some((name.to_string(), activity.parse().ok()?))
            })
            .collect(),
    )
}

/// True when this socket already has `session`.
pub fn has_session(session: &str) -> bool {
    tmux_cmd()
        .args(["has-session", "-t", &session_target(session)])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Session-local env (`show-environment -t`). `None` if unset or gone.
pub fn get_environment(session: &str, key: &str) -> Option<String> {
    let output = tmux_cmd()
        .args(["show-environment", "-t", &session_target(session), key])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let line = String::from_utf8_lossy(&output.stdout);
    let line = line.trim();
    if line.starts_with('-') {
        return None;
    }
    let prefix = format!("{key}=");
    line.strip_prefix(&prefix).map(str::to_string)
}

pub fn rename_session(from: &str, to: &str) -> bool {
    if from == to {
        return true;
    }
    tmux_cmd()
        .args(["rename-session", "-t", &session_target(from), to])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// tmux's history of `session`'s pane, above its screen: `capture-pane -e`
/// lines, colors kept ([`crate::history`]).
pub fn capture_history(session: &str) -> Result<String, String> {
    let output = tmux_cmd()
        .args(history_args(&pane_target(session)))
        .output()
        .map_err(|e| format!("tmux capture-pane failed: {e}"))?;
    if !output.status.success() {
        return Err(tmux_fail("capture-pane", &output));
    }
    Ok(history_text(&String::from_utf8_lossy(&output.stdout)))
}

/// One tmux command line, so the two agree: the history's size, then its
/// lines. `-E -1` is the line above the screen; with no history, tmux
/// prints a screen line for it, so the size says whether there is any.
pub fn history_args(target: &str) -> Vec<String> {
    let mut args = vec!["display-message", "-p", "-t", target, "#{history_size}", ";"];
    args.extend(["capture-pane", "-p", "-e", "-S", "-", "-E", "-1", "-t", target]);
    args.into_iter().map(String::from).collect()
}

/// The lines of [`history_args`]' output: none when tmux has no history.
pub fn history_text(out: &str) -> String {
    match out.split_once('\n') {
        Some((size, lines)) if size.trim().parse::<usize>().is_ok_and(|n| n > 0) => lines.to_string(),
        _ => String::new(),
    }
}

pub fn capture_scrollback(session: &str) -> Result<String, String> {
    let output = tmux_cmd()
        .args(["capture-pane", "-t", &pane_target(session), "-p", "-S", "-"])
        .output()
        .map_err(|e| format!("tmux capture-pane failed: {e}"))?;
    if !output.status.success() {
        return Err(tmux_fail("capture-pane", &output));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Paste `text` into the session with tmux bracketed-paste (`paste-buffer
/// -p`). Newlines stay in the TUI composer instead of submitting; length
/// is not capped by `send-keys` argv.
pub fn paste_bracketed(session: &str, text: &str) -> Result<(), String> {
    if text.is_empty() {
        return Ok(());
    }
    let buf = format!("sws-paste-{session}");
    let mut child = tmux_cmd()
        .args(["load-buffer", "-b", &buf, "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("tmux load-buffer failed: {e}"))?;
    {
        let Some(mut stdin) = child.stdin.take() else {
            return Err("tmux load-buffer: no stdin".into());
        };
        stdin
            .write_all(text.as_bytes())
            .map_err(|e| format!("tmux load-buffer write failed: {e}"))?;
    }
    let loaded = child
        .wait_with_output()
        .map_err(|e| format!("tmux load-buffer wait failed: {e}"))?;
    if !loaded.status.success() {
        return Err(tmux_fail("load-buffer", &loaded));
    }
    let pasted = tmux_cmd()
        .args([
            "paste-buffer",
            "-dp",
            "-b",
            &buf,
            "-t",
            &pane_target(session),
        ])
        .output()
        .map_err(|e| format!("tmux paste-buffer failed: {e}"))?;
    if pasted.status.success() {
        Ok(())
    } else {
        Err(tmux_fail("paste-buffer", &pasted))
    }
}

pub fn send_enter(session: &str) -> Result<(), String> {
    let output = tmux_cmd()
        .args(["send-keys", "-t", &pane_target(session), "Enter"])
        .output()
        .map_err(|e| format!("tmux send-keys failed: {e}"))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(tmux_fail("send-keys", &output))
    }
}

/// Brief Grok (or any TUI composer): bracketed paste, settle, optional Enter.
///
/// Dumping raw bytes + CR into the tmux *client* PTY lets the writer thread
/// coalesce paste and Enter, skips bracketed-paste, and truncates on
/// `send-keys -l`. The inner app then shows a clipped composer and never
/// submits until a later input (wheel / focus) flushes it.
pub const PASTE_SETTLE: Duration = Duration::from_millis(80);

pub fn send_prompt(session: &str, text: &str, enter: bool) -> Result<(), String> {
    if !text.is_empty() {
        paste_bracketed(session, text)?;
    }
    if enter {
        if !text.is_empty() {
            std::thread::sleep(PASTE_SETTLE);
        }
        send_enter(session)?;
    }
    Ok(())
}

pub fn kill_session(session: &str) {
    let _ = tmux_cmd()
        .args(["kill-session", "-t", &session_target(session)])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}

/// Return the set of live sola-* tmux session names.
///
/// `None` means the query failed in a way we can't distinguish from a dead
/// server (command couldn't spawn, or tmux exited with an unexpected error).
/// Callers should treat `None` as "unknown" and NOT drop persisted state on it.
/// `Some(vec![])` means tmux explicitly reported no sessions running.
/// Start the tmux server in its own systemd user service so it
/// survives the sola-terminal scope being torn down on Meta+Q. The
/// `_keepalive` session running `sleep infinity` keeps the server
/// alive between `tmux new-session` invocations and is filtered out
/// of `list_sessions()` by the `sola-` prefix check.
///
/// Uses `Type=oneshot` + `RemainAfterExit=yes` + `KillMode=none`.
/// The first two keep the unit "active" after ExecStart exits;
/// `KillMode=none` is the only way to stop systemd from SIGTERMing
/// the forked daemon (the default `control-group` kills it on
/// ExecStart completion, and `process` for some reason still loses
/// it). We never explicitly stop this unit, so KillMode=none is
/// safe — logout/reboot tears down the user manager and the daemon
/// with it.
///
/// Idempotent: skips if the unit is already active. Without this,
/// tmux daemonizes inside the sola-app scope's cgroup, and systemd
/// reaps it (and every shell inside) when the scope stops.
pub fn ensure_server_running() {
    let active = std::process::Command::new("systemctl")
        .args(["--user", "is-active", "--quiet", identity().unit])
        .status();
    if matches!(active, Ok(s) if s.success()) {
        return;
    }

    // Resolve `sleep` to an absolute path. Systemd transient services
    // get a minimal environment, and the `_keepalive` pane spawns its
    // command via the user's login shell — which can't find `sleep` in
    // an empty PATH. Without this, the pane exits 127 immediately, tmux
    // sees an empty session, and (with default `exit-empty=on`) the
    // server self-terminates within milliseconds of starting. Direct
    // spawn (no user systemd) uses the same path so the keepalive
    // pane does not depend on `$PATH`.
    let sleep_path = sola_core::applications::resolve_in_path("sleep")
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| "sleep".to_string());

    if sola_core::env::user_systemd_available() && start_server_via_systemd(&sleep_path) {
        return;
    }
    start_server_direct(&sleep_path);
}

fn start_server_via_systemd(sleep_path: &str) -> bool {
    let status = std::process::Command::new("systemd-run")
        .args([
            "--user",
            "--quiet",
            "--collect",
            &format!("--unit={}", identity().unit),
            &format!("--description=tmux daemon ({})", identity().socket),
            "--property=Type=oneshot",
            "--property=RemainAfterExit=yes",
            "--property=KillMode=none",
            "--",
            "tmux",
            "-L",
            identity().socket,
            "new-session",
            "-d",
            "-s",
            "_keepalive",
            sleep_path,
            "infinity",
        ])
        .status();

    match status {
        Ok(s) if s.success() => {
            tracing::info!(unit = identity().unit, "started tmux systemd unit");
            true
        }
        Ok(s) => {
            tracing::warn!(
                unit = identity().unit,
                "systemd-run exited with {:?}",
                s.code()
            );
            false
        }
        Err(e) => {
            tracing::warn!(unit = identity().unit, "failed to start tmux unit: {e}");
            false
        }
    }
}

/// Keepalive session argv (`tmux new-session -d -s _keepalive <sleep> infinity`).
fn keepalive_args(sleep_path: &str) -> [&str; 6] {
    [
        "new-session",
        "-d",
        "-s",
        "_keepalive",
        sleep_path,
        "infinity",
    ]
}

fn start_server_direct(sleep_path: &str) {
    match tmux_cmd().args(keepalive_args(sleep_path)).status() {
        Ok(s) if s.success() => {
            tracing::info!("started tmux server (direct)");
        }
        Ok(s) => {
            tracing::warn!(code = ?s.code(), "tmux new-session -d failed");
        }
        Err(e) => {
            tracing::warn!("failed to spawn tmux: {e}");
        }
    }
}

pub fn list_sessions() -> Option<Vec<String>> {
    let output = tmux_cmd()
        .args(["ls", "-F", "#{session_name}"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .output()
        .ok()?;

    if output.status.success() {
        return Some(
            String::from_utf8_lossy(&output.stdout)
                .lines()
                .filter(|l| l.starts_with(identity().session_prefix))
                .map(String::from)
                .collect(),
        );
    }

    // "no server running" and "error connecting to <socket>" both mean
    // the tmux server doesn't exist — no live sessions either way. The
    // socket-missing path fires after `cleanup_stale_socket` deletes the
    // socket on startup; without this, reconciliation can't tell the
    // difference between "tmux is gone" and "tmux is broken."
    let stderr = String::from_utf8_lossy(&output.stderr);
    if stderr.contains("no server running") || stderr.contains("error connecting to") {
        Some(Vec::new())
    } else {
        tracing::warn!("tmux ls failed: {}", stderr.trim());
        None
    }
}

/// Best-effort: ask tmux for the foreground process's cwd in this pane.
///
/// Tmux derives this by walking the pane's controlling tty's foreground
/// process group and reading `/proc/<pid>/cwd`, so it works even when the
/// shell never emits OSC 7 (zsh on NixOS, etc). Returns `None` if the
/// session is gone or the path is empty.
pub fn pane_current_path(session: &str) -> Option<String> {
    let output = tmux_cmd()
        .args([
            "display-message",
            "-p",
            "-t",
            &pane_target(session),
            "-F",
            "#{pane_current_path}",
        ])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let path = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if path.is_empty() { None } else { Some(path) }
}

/// Each session's foreground pane pid, in one call. `None` when tmux did not
/// answer.
pub fn pane_pids() -> Option<HashMap<String, i32>> {
    let output = tmux_cmd()
        .args(["ls", "-F", "#{session_name} #{pane_pid}"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(parse_pane_pids(&String::from_utf8_lossy(&output.stdout)))
}

fn parse_pane_pids(text: &str) -> HashMap<String, i32> {
    text.lines()
        .filter_map(|line| {
            let (name, pid) = line.rsplit_once(' ')?;
            Some((name.to_string(), pid.parse().ok()?))
        })
        .collect()
}

/// Stamp a session environment variable (inherited by new panes / shells).
pub fn set_environment(session: &str, key: &str, value: &str) {
    let _ = tmux_cmd()
        .args([
            "set-environment",
            "-t",
            &session_target(session),
            key,
            value,
        ])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}

/// Unpin `session`'s window (a `resize-window` sets it to manual), so it
/// follows its clients again: the one that typed last sets its size.
pub fn follow_latest(session: &str) {
    let _ = tmux_cmd()
        .args(["set-window-option", "-u", "-t", &pane_target(session), "window-size"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}

pub fn resize_window(session: &str, cols: u16, rows: u16) {
    let _ = tmux_cmd()
        .args([
            "resize-window",
            "-t",
            &pane_target(session),
            "-x",
            &cols.to_string(),
            "-y",
            &rows.to_string(),
        ])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_name_format() {
        assert_eq!(session_name("abc-123"), "sola-abc-123");
        assert_eq!(
            pane_id_from_session("sola-abc-123").as_deref(),
            Some("abc-123")
        );
        assert_eq!(pane_id_from_session("other"), None);
    }

    #[test]
    fn pane_pids_keep_a_name_with_spaces_and_skip_what_is_not_a_pid() {
        let found = parse_pane_pids("sws-a 100\nmy session 200\nsws-b oops\nbare\n");
        assert_eq!(found.len(), 2);
        assert_eq!(found["sws-a"], 100);
        assert_eq!(found["my session"], 200);
    }

    #[test]
    fn session_target_is_exact_not_prefix() {
        assert_eq!(session_target("sws-ws-foo"), "=sws-ws-foo");
        assert_eq!(session_target("=sws-ws-foo"), "=sws-ws-foo");
        assert_eq!(session_target("sws-ws-foo-p"), "=sws-ws-foo-p");
        assert_eq!(session_target("=sws-ws-foo:"), "=sws-ws-foo");
        // tmux treats `=` as exact; without it, `sws-ws-foo` matches `sws-ws-foo-p`.
    }

    #[test]
    fn history_text_is_none_without_a_history() {
        assert_eq!(history_text("0\n\n"), "");
        assert_eq!(history_text("2\na\nb\n"), "a\nb\n");
        assert_eq!(history_text(""), "");
        let args = history_args("=s:");
        assert_eq!(args[5], ";");
        assert_eq!(args.iter().filter(|a| *a == "=s:").count(), 2);
    }

    #[test]
    fn pane_target_is_exact_session_current_pane() {
        // Bare `=session` is an exact *pane* name (`can't find pane`).
        assert_eq!(pane_target("sws-ws-foo"), "=sws-ws-foo:");
        assert_eq!(pane_target("=sws-ws-foo"), "=sws-ws-foo:");
        assert_eq!(pane_target("sws-ws-foo-p"), "=sws-ws-foo-p:");
        assert_eq!(pane_target("=sws-ws-foo:"), "=sws-ws-foo:");
        assert_ne!(pane_target("sws-ws-foo"), session_target("sws-ws-foo"));
    }

    #[test]
    fn config_path_under_sola_dir() {
        let path = config_path();
        assert!(path.to_string_lossy().contains("sola/tmux.conf"));
    }

    #[test]
    fn tmux_conf_disables_status() {
        assert!(TMUX_CONF.contains("status off"));
        assert!(TMUX_CONF.contains("prefix None"));
    }

    #[test]
    fn tmux_conf_ends_a_drop_down_with_its_session() {
        assert!(TMUX_CONF.contains(
            "set-hook -g session-closed \"run-shell 'tmux -S #{socket_path} kill-session -t =drop-#{hook_session_name}"
        ));
    }

    #[test]
    fn paste_bracketed_empty_skips_tmux() {
        assert!(paste_bracketed("no-such-session", "").is_ok());
        assert!(send_prompt("no-such-session", "", false).is_ok());
    }

    #[test]
    fn tmux_conf_advertises_kkp_capable_host() {
        // Grok (and peers) only negotiate kitty keyboard / Shift+Enter when
        // the session env identifies a known KKP-capable terminal. CSI-u
        // acceptance must be permanent (`always`) because apps request via
        // kitty push, which tmux ignores under request-based `on`.
        assert!(TMUX_CONF.contains("TERM_PROGRAM alacritty"));
        assert!(TMUX_CONF.contains("COLORTERM truecolor"));
        assert!(TMUX_CONF.contains("update-environment"));
        assert!(TMUX_CONF.contains("extended-keys always"));
        assert!(TMUX_CONF.contains("extended-keys-format csi-u"));
        assert!(TMUX_CONF.contains("xterm*:extkeys"));
        // Links and a program's copy cross tmux. See TMUX_CONF.
        assert!(TMUX_CONF.contains(":hyperlinks"));
        assert!(TMUX_CONF.contains("set-clipboard on"));
        // Alt-screen enter/exit must reach the outer grid. See TMUX_CONF.
        assert!(TMUX_CONF.contains("set -gu terminal-overrides"));
        assert!(!TMUX_CONF.contains("smcup@"));
        assert!(!TMUX_CONF.contains("rmcup@"));
    }

    #[test]
    fn keepalive_session_is_detached_sleep_infinity() {
        let args = keepalive_args("/bin/sleep");
        assert_eq!(
            args,
            [
                "new-session",
                "-d",
                "-s",
                "_keepalive",
                "/bin/sleep",
                "infinity",
            ]
        );
    }
}

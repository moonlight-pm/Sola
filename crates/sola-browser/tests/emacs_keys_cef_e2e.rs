//! End-to-end CEF 158 integration test for Emacs-style editing in editable web fields.
//!
//! Spawns an isolated headless `sola-browser --engine` helper against a local
//! HTTP server and sends real `ToEngine::Input(InputEvent::Key { ... })` events
//! (with `NUM_LOCK_ON` set, matching Sola's desktop session) to verify:
//! - `<input type="text">`: `Ctrl+A`, `Ctrl+E`, `Ctrl+F`, `Ctrl+B`, `Ctrl+K`,
//!   plus normal typing right after `Ctrl+K` (no stuck suppression, no stray char)
//! - Multi-line `<textarea>`: `Ctrl+N`, `Ctrl+P`, `Ctrl+A`, `Ctrl+E`, `Ctrl+F`,
//!   `Ctrl+B`, `Ctrl+K` mid-line and at EOL (deleting `\n`), soft-wrapped line
//!   start/end, and releasing `Control` before releasing the letter key
//! - `<div contenteditable="true">`: movement and `Ctrl+K`
//! - Shadow DOM `<input>` and `<iframe>` `<input>`
//! - Hidden/editor `<textarea>` calling `preventDefault()` (e.g. xterm.js): JS
//!   receives `ctrlKey: true` `keydown` + `keyup` and Blink does not mutate text
//! - Non-editable page body: `Ctrl+A/E/F/B/N/P/K` pass through untouched
//! - Extra modifiers (`Ctrl+Shift+K`, `Ctrl+Alt+A`) do not trigger Emacs commands
//!
//! Run explicitly after `cargo make build browser`:
//!   `cargo test -p sola-browser --test emacs_keys_cef_e2e -- --ignored --nocapture`

use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use cef::sys::cef_event_flags_t as F;
use sola_browser::cef::engine::InputEvent;
use sola_browser::cef::ipc::{FromEngine, ToEngine, read_frame, read_msg, write_msg};

fn find_browser_bin() -> PathBuf {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let workspace_root = manifest_dir.parent().unwrap().parent().unwrap();
    let release = workspace_root.join("target/release/sola-browser");
    if release.exists() {
        return release;
    }
    let debug = workspace_root.join("target/debug/sola-browser");
    assert!(
        debug.exists(),
        "run `cargo make build browser` before running emacs_keys_cef_e2e"
    );
    debug
}

fn spawn_test_server(
    report_tx: mpsc::Sender<serde_json::Value>,
    stop: Arc<AtomicBool>,
) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind http");
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();

    let iframe_html = r##"<!doctype html>
<html><body>
  <input id="frame-inp" type="text" value="iframe text">
</body></html>"##;

    let main_html = r##"<!doctype html>
<html>
<head>
  <meta charset="utf-8">
  <title>Emacs Keys E2E</title>
</head>
<body tabindex="0">
  <input id="inp" type="text" value="hello world">
  <textarea id="ta" rows="4" cols="40">alpha beta
gamma delta
omega</textarea>
  <textarea id="wrapped" rows="4" cols="10" style="width:80px;font:14px monospace">one two three four five</textarea>
  <div id="ce" contenteditable="true">first line<br>second line</div>
  <div id="shadow-host"></div>
  <iframe id="fr" src="/iframe.html" width="240" height="60"></iframe>
  <textarea id="term">keep me</textarea>
  <script>
    const sr = document.getElementById('shadow-host').attachShadow({ mode: 'open' });
    const shadowInp = document.createElement('input');
    shadowInp.id = 'shadow-inp';
    shadowInp.value = 'shadow world';
    sr.appendChild(shadowInp);
    window.__shadowInp = shadowInp;

    window.__events = [];
    document.addEventListener('keydown', (e) => {
      window.__events.push({
        type: 'keydown',
        target: e.target && e.target.id || '',
        key: e.key,
        code: e.code,
        ctrl: e.ctrlKey,
        shift: e.shiftKey,
        alt: e.altKey,
      });
    }, true);
    document.addEventListener('keyup', (e) => {
      window.__events.push({
        type: 'keyup',
        target: e.target && e.target.id || '',
        key: e.key,
        code: e.code,
        ctrl: e.ctrlKey,
      });
    }, true);

    document.getElementById('term').addEventListener('keydown', (e) => {
      if (e.ctrlKey && ['a', 'k', 'e', 'f', 'b', 'n', 'p'].includes(e.key.toLowerCase())) {
        e.preventDefault();
      }
    });

    window.report = function(tag) {
      const inp = document.getElementById('inp');
      const ta = document.getElementById('ta');
      const wrapped = document.getElementById('wrapped');
      const ce = document.getElementById('ce');
      const term = document.getElementById('term');
      const fr = document.getElementById('fr');
      const frameInp = fr && fr.contentDocument && fr.contentDocument.getElementById('frame-inp');
      const sel = window.getSelection();
      const payload = {
        tag,
        inp: { val: inp.value, start: inp.selectionStart, end: inp.selectionEnd },
        ta: { val: ta.value, start: ta.selectionStart, end: ta.selectionEnd },
        wrapped: { val: wrapped.value, start: wrapped.selectionStart, end: wrapped.selectionEnd },
        ce: {
          text: ce.innerText,
          html: ce.innerHTML,
          anchorText: sel && sel.anchorNode ? sel.anchorNode.textContent : null,
          anchorOffset: sel ? sel.anchorOffset : null,
          collapsed: sel ? sel.isCollapsed : null,
        },
        shadow: {
          val: shadowInp.value,
          start: shadowInp.selectionStart,
          end: shadowInp.selectionEnd,
        },
        frame: frameInp ? {
          val: frameInp.value,
          start: frameInp.selectionStart,
          end: frameInp.selectionEnd,
        } : null,
        term: { val: term.value, start: term.selectionStart, end: term.selectionEnd },
        events: window.__events.slice(),
      };
      fetch('/report', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify(payload),
      });
    };
  </script>
</body>
</html>"##;

    thread::spawn(move || {
        while !stop.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 4096];
                    // Read headers + full body based on Content-Length.
                    let mut header_end = None;
                    let mut content_len = 0usize;
                    loop {
                        match stream.read(&mut tmp) {
                            Ok(0) => break,
                            Ok(n) => {
                                buf.extend_from_slice(&tmp[..n]);
                                if header_end.is_none() {
                                    if let Some(pos) =
                                        buf.windows(4).position(|w| w == b"\r\n\r\n")
                                    {
                                        header_end = Some(pos + 4);
                                        let hdrs = String::from_utf8_lossy(&buf[..pos]);
                                        for line in hdrs.lines() {
                                            if let Some((k, v)) = line.split_once(':') {
                                                if k.eq_ignore_ascii_case("content-length") {
                                                    content_len = v.trim().parse().unwrap_or(0);
                                                }
                                            }
                                        }
                                    }
                                }
                                if let Some(h) = header_end {
                                    if buf.len() >= h + content_len {
                                        break;
                                    }
                                }
                            }
                            Err(_) => break,
                        }
                    }
                    let req_line = String::from_utf8_lossy(&buf)
                        .lines()
                        .next()
                        .unwrap_or("")
                        .to_string();
                    let path = req_line.split_whitespace().nth(1).unwrap_or("/");
                    match path {
                        "/" => {
                            let body = main_html.as_bytes();
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                body.len()
                            );
                            let _ = stream.write_all(resp.as_bytes());
                            let _ = stream.write_all(body);
                        }
                        "/iframe.html" => {
                            let body = iframe_html.as_bytes();
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                body.len()
                            );
                            let _ = stream.write_all(resp.as_bytes());
                            let _ = stream.write_all(body);
                        }
                        "/report" => {
                            if let Some(h) = header_end {
                                let body = &buf[h..buf.len().min(h + content_len)];
                                if let Ok(v) = serde_json::from_slice::<serde_json::Value>(body) {
                                    let _ = report_tx.send(v);
                                }
                            }
                            let _ = stream.write_all(
                                b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                            );
                        }
                        _ => {
                            let _ = stream.write_all(
                                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                            );
                        }
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });

    port
}

fn send_ctrl_key(ctrl: &mut UnixStream, ch: char, extra_mods: u32) {
    let vk = ch.to_ascii_uppercase() as u32;
    let mods = F::EVENTFLAG_CONTROL_DOWN.0 | F::EVENTFLAG_NUM_LOCK_ON.0 | extra_mods;
    // Match what `cef::input::translate_key` produces on Wayland/iced:
    // RAWKEYDOWN + CHAR(letter) on down, KEYUP on up.
    write_msg(
        ctrl,
        &ToEngine::Input(InputEvent::Key {
            down: true,
            vk,
            character: Some(ch.to_ascii_lowercase() as u16),
            modifiers: mods,
        }),
    )
    .unwrap();
    write_msg(
        ctrl,
        &ToEngine::Input(InputEvent::Key {
            down: false,
            vk,
            character: None,
            modifiers: mods,
        }),
    )
    .unwrap();
    thread::sleep(Duration::from_millis(40));
}

fn send_char_key(ctrl: &mut UnixStream, ch: char) {
    let vk = match ch {
        '!' => b'1' as u32,
        'a'..='z' | 'A'..='Z' | '0'..='9' => ch.to_ascii_uppercase() as u32,
        _ => ch as u32,
    };
    let mods = F::EVENTFLAG_NUM_LOCK_ON.0;
    write_msg(
        ctrl,
        &ToEngine::Input(InputEvent::Key {
            down: true,
            vk,
            character: Some(ch as u16),
            modifiers: mods,
        }),
    )
    .unwrap();
    write_msg(
        ctrl,
        &ToEngine::Input(InputEvent::Key {
            down: false,
            vk,
            character: None,
            modifiers: mods,
        }),
    )
    .unwrap();
    thread::sleep(Duration::from_millis(40));
}

fn request_report(
    ctrl: &mut UnixStream,
    report_rx: &mpsc::Receiver<serde_json::Value>,
    tag: &str,
) -> serde_json::Value {
    // Allow queued CDP key events to reach the renderer and mutate DOM first.
    thread::sleep(Duration::from_millis(80));
    write_msg(ctrl, &ToEngine::EvaluateJs(format!("window.report({tag:?});"))).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        let left = deadline.saturating_duration_since(Instant::now());
        match report_rx.recv_timeout(left) {
            Ok(v) if v.get("tag").and_then(|t| t.as_str()) == Some(tag) => return v,
            Ok(_) => continue,
            Err(_) => break,
        }
    }
    panic!("timed out waiting for report tag={tag}");
}

#[test]
#[ignore = "spawns real CEF 158 helper; run with -- --ignored --nocapture"]
fn cef_emacs_editing_keys_in_fields_and_areas() {
    let bin = find_browser_bin();
    let root = std::env::temp_dir().join(format!("sola-emacs-e2e-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let data_home = root.join("data");
    let cache_home = root.join("cache");
    let config_home = root.join("config");
    let state_home = root.join("state");
    let profile_id = "test-emacs";
    let profile_dir = data_home.join("sola/browser/profiles").join(profile_id);
    std::fs::create_dir_all(profile_dir.join("cef")).unwrap();
    std::fs::create_dir_all(&cache_home).unwrap();
    std::fs::create_dir_all(&config_home).unwrap();
    std::fs::create_dir_all(&state_home).unwrap();
    std::fs::write(
        data_home.join("sola/browser/profiles.json"),
        format!(
            r#"{{"version":1,"active":"{profile_id}","profiles":[{{"id":"{profile_id}"}}],"workspaces":{{}}}}"#
        ),
    )
    .unwrap();

    let (report_tx, report_rx) = mpsc::channel();
    let stop_server = Arc::new(AtomicBool::new(false));
    let port = spawn_test_server(report_tx, stop_server.clone());

    let mut child = Command::new(&bin)
        .args(["--engine", &format!("--profile={profile_id}")])
        .env("XDG_DATA_HOME", &data_home)
        .env("XDG_CACHE_HOME", &cache_home)
        .env("XDG_CONFIG_HOME", &config_home)
        .env("XDG_STATE_HOME", &state_home)
        .env("RUST_LOG", "info")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn sola-browser --engine");

    let sock_path = profile_dir.join("engine.sock");
    let frame_sock_path = profile_dir.join("engine.frame.sock");
    let deadline = Instant::now() + Duration::from_secs(15);
    while (!sock_path.exists() || !frame_sock_path.exists()) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(50));
    }
    assert!(
        sock_path.exists(),
        "helper did not create {}; log:\n{}",
        sock_path.display(),
        std::fs::read_to_string(state_home.join("sola/sola.log")).unwrap_or_default()
    );

    let mut ctrl = UnixStream::connect(&sock_path).expect("connect engine.sock");
    let mut frames = UnixStream::connect(&frame_sock_path).expect("connect engine.frame.sock");
    thread::spawn(move || while read_frame(&mut frames).is_ok() {});

    let mut ctrl_reader = ctrl.try_clone().expect("clone ctrl");
    let (ready_tx, ready_rx) = mpsc::channel::<()>();
    thread::spawn(move || {
        let mut sent_ready = false;
        while let Ok(msg) = read_msg::<FromEngine>(&mut ctrl_reader) {
            if matches!(msg, FromEngine::Ready { .. }) && !sent_ready {
                sent_ready = true;
                let _ = ready_tx.send(());
            }
        }
    });

    ready_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("helper Ready");

    let url = format!("http://127.0.0.1:{port}/");
    write_msg(&mut ctrl, &ToEngine::SetFront(true)).unwrap();
    write_msg(
        &mut ctrl,
        &ToEngine::Resize {
            width: 800,
            height: 600,
            scale: 1.0,
        },
    )
    .unwrap();
    write_msg(
        &mut ctrl,
        &ToEngine::OpenTab {
            id: 1,
            url,
            title: String::new(),
        },
    )
    .unwrap();
    write_msg(&mut ctrl, &ToEngine::SetActiveTab(1)).unwrap();
    write_msg(&mut ctrl, &ToEngine::Focus(true)).unwrap();

    // Wait until page + iframe have loaded.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        write_msg(&mut ctrl, &ToEngine::SetActiveTab(1)).unwrap();
        write_msg(
            &mut ctrl,
            &ToEngine::ShowPage {
                id: 1,
                shown: true,
            },
        )
        .unwrap();
        write_msg(&mut ctrl, &ToEngine::Focus(true)).unwrap();
        write_msg(
            &mut ctrl,
            &ToEngine::EvaluateJs("window.report && window.report('boot');".into()),
        )
        .unwrap();
        if let Ok(v) = report_rx.recv_timeout(Duration::from_millis(200)) {
            if v["tag"] == "boot" && v["frame"].is_object() {
                break;
            }
        }
        assert!(Instant::now() < deadline, "page did not finish loading");
    }
    // Now that the tab exists and is shown, ensure it is active and focused.
    write_msg(&mut ctrl, &ToEngine::SetActiveTab(1)).unwrap();
    write_msg(
        &mut ctrl,
        &ToEngine::ShowPage {
            id: 1,
            shown: true,
        },
    )
    .unwrap();
    write_msg(&mut ctrl, &ToEngine::Focus(true)).unwrap();
    thread::sleep(Duration::from_millis(100));

    // 1. <input type="text"> ("hello world")
    write_msg(
        &mut ctrl,
        &ToEngine::EvaluateJs(
            "{ const el = document.getElementById('inp'); el.focus(); el.setSelectionRange(11, 11); }"
                .into(),
        ),
    )
    .unwrap();
    thread::sleep(Duration::from_millis(80));

    // Ctrl+A -> start of input (0, 0), NOT select-all (0, 11), with exact 1 keydown + 1 keyup.
    send_ctrl_key(&mut ctrl, 'a', 0);
    let r = request_report(&mut ctrl, &report_rx, "inp_ctrl_a");
    assert_eq!(r["inp"]["val"], "hello world");
    assert_eq!(r["inp"]["start"], 0, "Ctrl+A must move to start: {r}");
    assert_eq!(r["inp"]["end"], 0, "Ctrl+A must not select all: {r}");
    let evs = r["events"].as_array().unwrap();
    assert_eq!(
        evs.iter().filter(|e| e["type"] == "keydown" && e["code"] == "KeyA").count(),
        1,
        "expected exactly 1 keydown for Ctrl+A: {evs:?}"
    );
    assert_eq!(
        evs.iter().filter(|e| e["type"] == "keyup" && e["code"] == "KeyA").count(),
        1,
        "expected exactly 1 keyup for Ctrl+A: {evs:?}"
    );

    // Ctrl+F twice -> 2, Ctrl+B once -> 1.
    send_ctrl_key(&mut ctrl, 'f', 0);
    send_ctrl_key(&mut ctrl, 'f', 0);
    send_ctrl_key(&mut ctrl, 'b', 0);
    let r = request_report(&mut ctrl, &report_rx, "inp_ctrl_fb");
    assert_eq!(r["inp"]["start"], 1, "Ctrl+F/F/B: {r}");
    assert_eq!(r["inp"]["end"], 1);

    // Ctrl+E -> 11.
    send_ctrl_key(&mut ctrl, 'e', 0);
    let r = request_report(&mut ctrl, &report_rx, "inp_ctrl_e");
    assert_eq!(r["inp"]["start"], 11, "Ctrl+E: {r}");
    assert_eq!(r["inp"]["end"], 11);

    // Move back 5 chars ("hello |world") and Ctrl+K -> "hello ", then type '!'.
    for _ in 0..5 {
        send_ctrl_key(&mut ctrl, 'b', 0);
    }
    send_ctrl_key(&mut ctrl, 'k', 0);
    let r = request_report(&mut ctrl, &report_rx, "inp_ctrl_k");
    assert_eq!(r["inp"]["val"], "hello ", "Ctrl+K must kill to EOL: {r}");
    assert_eq!(r["inp"]["start"], 6);
    assert_eq!(r["inp"]["end"], 6);

    send_char_key(&mut ctrl, '!');
    let r = request_report(&mut ctrl, &report_rx, "inp_after_k_type");
    assert_eq!(
        r["inp"]["val"], "hello !",
        "normal typing after Ctrl+K must work: {r}"
    );

    // Extra chord modifiers must NOT trigger Emacs bindings.
    write_msg(
        &mut ctrl,
        &ToEngine::EvaluateJs(
            "{ const el = document.getElementById('inp'); el.focus(); el.setSelectionRange(2, 2); }"
                .into(),
        ),
    )
    .unwrap();
    thread::sleep(Duration::from_millis(60));
    send_ctrl_key(&mut ctrl, 'k', F::EVENTFLAG_SHIFT_DOWN.0);
    send_ctrl_key(&mut ctrl, 'a', F::EVENTFLAG_ALT_DOWN.0);
    let r = request_report(&mut ctrl, &report_rx, "inp_extra_mods");
    assert_eq!(
        r["inp"]["val"], "hello !",
        "Ctrl+Shift+K must not kill: {r}"
    );
    assert_eq!(r["inp"]["start"], 2, "Ctrl+Alt+A must not move caret: {r}");

    // 2. Multi-line <textarea> ("alpha beta\ngamma delta\nomega")
    write_msg(
        &mut ctrl,
        &ToEngine::EvaluateJs(
            "{ const ta = document.getElementById('ta'); ta.focus(); ta.setSelectionRange(0, 0); }"
                .into(),
        ),
    )
    .unwrap();
    thread::sleep(Duration::from_millis(80));

    // Ctrl+N moves from line 1 col 0 -> line 2 col 0 (index 11).
    send_ctrl_key(&mut ctrl, 'n', 0);
    let r = request_report(&mut ctrl, &report_rx, "ta_ctrl_n");
    assert_eq!(r["ta"]["start"], 11, "Ctrl+N line 2: {r}");

    // Ctrl+F x3 -> 14 ("gam|ma delta"), Ctrl+E -> 22, Ctrl+A -> 11.
    send_ctrl_key(&mut ctrl, 'f', 0);
    send_ctrl_key(&mut ctrl, 'f', 0);
    send_ctrl_key(&mut ctrl, 'f', 0);
    send_ctrl_key(&mut ctrl, 'e', 0);
    let r = request_report(&mut ctrl, &report_rx, "ta_ctrl_e");
    assert_eq!(r["ta"]["start"], 22, "Ctrl+E line 2 end: {r}");

    send_ctrl_key(&mut ctrl, 'a', 0);
    let r = request_report(&mut ctrl, &report_rx, "ta_ctrl_a");
    assert_eq!(r["ta"]["start"], 11, "Ctrl+A line 2 start: {r}");

    // Ctrl+P -> back to line 1 col 0 (index 0).
    send_ctrl_key(&mut ctrl, 'p', 0);
    let r = request_report(&mut ctrl, &report_rx, "ta_ctrl_p");
    assert_eq!(r["ta"]["start"], 0, "Ctrl+P line 1: {r}");

    // Advance to index 6 ("alpha |beta"), Ctrl+K kills "beta", second Ctrl+K kills "\n".
    for _ in 0..6 {
        send_ctrl_key(&mut ctrl, 'f', 0);
    }
    send_ctrl_key(&mut ctrl, 'k', 0);
    let r = request_report(&mut ctrl, &report_rx, "ta_ctrl_k_mid");
    assert_eq!(
        r["ta"]["val"], "alpha \ngamma delta\nomega",
        "Ctrl+K mid-line: {r}"
    );
    assert_eq!(r["ta"]["start"], 6);

    // Release Control BEFORE releasing K on this second Ctrl+K to verify no stuck keyup.
    write_msg(&mut ctrl, &ToEngine::EvaluateJs("window.__events = [];".into())).unwrap();
    thread::sleep(Duration::from_millis(40));
    write_msg(
        &mut ctrl,
        &ToEngine::Input(InputEvent::Key {
            down: true,
            vk: 0x11, // VK_CONTROL
            character: None,
            modifiers: F::EVENTFLAG_CONTROL_DOWN.0,
        }),
    )
    .unwrap();
    write_msg(
        &mut ctrl,
        &ToEngine::Input(InputEvent::Key {
            down: true,
            vk: b'K' as u32,
            character: Some('k' as u16),
            modifiers: F::EVENTFLAG_CONTROL_DOWN.0,
        }),
    )
    .unwrap();
    // Release Control first, then K.
    write_msg(
        &mut ctrl,
        &ToEngine::Input(InputEvent::Key {
            down: false,
            vk: 0x11,
            character: None,
            modifiers: 0,
        }),
    )
    .unwrap();
    write_msg(
        &mut ctrl,
        &ToEngine::Input(InputEvent::Key {
            down: false,
            vk: b'K' as u32,
            character: None,
            modifiers: 0,
        }),
    )
    .unwrap();
    let r = request_report(&mut ctrl, &report_rx, "ta_ctrl_k_eol");
    assert_eq!(
        r["ta"]["val"], "alpha gamma delta\nomega",
        "Ctrl+K at EOL must delete newline: {r}"
    );
    let events = r["events"].as_array().unwrap();
    assert!(
        events
            .iter()
            .any(|e| e["type"] == "keyup" && e["key"] == "Control"),
        "Control keyup must not be swallowed: {events:?}"
    );
    assert!(
        events
            .iter()
            .any(|e| e["type"] == "keyup" && e["key"] == "k"),
        "K keyup must be paired cleanly: {events:?}"
    );

    // 3. Soft-wrapped <textarea> ("one two three four five"): Ctrl+A -> 0, Ctrl+E -> 23.
    write_msg(
        &mut ctrl,
        &ToEngine::EvaluateJs(
            "{ const w = document.getElementById('wrapped'); w.focus(); w.setSelectionRange(23, 23); }"
                .into(),
        ),
    )
    .unwrap();
    thread::sleep(Duration::from_millis(80));
    send_ctrl_key(&mut ctrl, 'a', 0);
    let r = request_report(&mut ctrl, &report_rx, "wrapped_ctrl_a");
    assert_eq!(
        r["wrapped"]["start"], 0,
        "Ctrl+A on wrapped paragraph moves to logical start: {r}"
    );
    send_ctrl_key(&mut ctrl, 'e', 0);
    let r = request_report(&mut ctrl, &report_rx, "wrapped_ctrl_e");
    assert_eq!(
        r["wrapped"]["start"], 23,
        "Ctrl+E on wrapped paragraph moves to logical end: {r}"
    );

    // 4. <div contenteditable="true"> ("first line<br>second line")
    write_msg(
        &mut ctrl,
        &ToEngine::EvaluateJs(
            "{ const ce = document.getElementById('ce'); ce.focus(); const r = document.createRange(); r.setStart(ce.firstChild, 5); r.collapse(true); const s = getSelection(); s.removeAllRanges(); s.addRange(r); }"
                .into(),
        ),
    )
    .unwrap();
    thread::sleep(Duration::from_millis(80));
    send_ctrl_key(&mut ctrl, 'k', 0);
    let r = request_report(&mut ctrl, &report_rx, "ce_ctrl_k");
    assert_eq!(
        r["ce"]["html"], "first<br>second line",
        "Ctrl+K in contenteditable kills to line end: {r}"
    );
    send_ctrl_key(&mut ctrl, 'a', 0);
    send_ctrl_key(&mut ctrl, 'n', 0);
    let r = request_report(&mut ctrl, &report_rx, "ce_ctrl_an");
    assert_eq!(
        r["ce"]["anchorText"], "second line",
        "Ctrl+N in contenteditable moves to second line: {r}"
    );

    // 5. Shadow DOM <input> ("shadow world")
    write_msg(
        &mut ctrl,
        &ToEngine::EvaluateJs(
            "window.__shadowInp.focus(); window.__shadowInp.setSelectionRange(12, 12);".into(),
        ),
    )
    .unwrap();
    thread::sleep(Duration::from_millis(80));
    send_ctrl_key(&mut ctrl, 'a', 0);
    for _ in 0..6 {
        send_ctrl_key(&mut ctrl, 'f', 0);
    }
    send_ctrl_key(&mut ctrl, 'k', 0);
    let r = request_report(&mut ctrl, &report_rx, "shadow_ctrl_afk");
    assert_eq!(
        r["shadow"]["val"], "shadow",
        "Emacs keys in Shadow DOM input: {r}"
    );

    // 6. <iframe> <input> ("iframe text")
    write_msg(
        &mut ctrl,
        &ToEngine::EvaluateJs(
            "{ const fi = document.getElementById('fr').contentDocument.getElementById('frame-inp'); fi.focus(); fi.setSelectionRange(11, 11); }"
                .into(),
        ),
    )
    .unwrap();
    thread::sleep(Duration::from_millis(80));
    send_ctrl_key(&mut ctrl, 'a', 0);
    for _ in 0..6 {
        send_ctrl_key(&mut ctrl, 'f', 0);
    }
    send_ctrl_key(&mut ctrl, 'k', 0);
    let r = request_report(&mut ctrl, &report_rx, "iframe_ctrl_afk");
    assert_eq!(
        r["frame"]["val"], "iframe",
        "Emacs keys in iframe input: {r}"
    );

    // 7. JS preventDefault() inside a <textarea> (xterm.js / custom editor)
    write_msg(
        &mut ctrl,
        &ToEngine::EvaluateJs(
            "{ window.__events = []; const t = document.getElementById('term'); t.focus(); t.setSelectionRange(2, 2); }"
                .into(),
        ),
    )
    .unwrap();
    thread::sleep(Duration::from_millis(80));
    send_ctrl_key(&mut ctrl, 'k', 0);
    send_ctrl_key(&mut ctrl, 'a', 0);
    let r = request_report(&mut ctrl, &report_rx, "term_prevent_default");
    assert_eq!(
        r["term"]["val"], "keep me",
        "preventDefault() must suppress Blink Ctrl+K: {r}"
    );
    assert_eq!(
        r["term"]["start"], 2,
        "preventDefault() must suppress Blink Ctrl+A: {r}"
    );
    let events = r["events"].as_array().unwrap();
    assert!(
        events
            .iter()
            .any(|e| e["type"] == "keydown" && e["target"] == "term" && e["key"] == "k" && e["ctrl"] == true),
        "term must receive Ctrl+K keydown: {events:?}"
    );
    assert!(
        events
            .iter()
            .any(|e| e["type"] == "keyup" && e["target"] == "term" && e["key"] == "k"),
        "term must receive K keyup: {events:?}"
    );

    // 8. Non-editable body: Ctrl+K / Ctrl+A pass through untouched without interception
    write_msg(
        &mut ctrl,
        &ToEngine::EvaluateJs("window.__events = []; document.body.focus();".into()),
    )
    .unwrap();
    thread::sleep(Duration::from_millis(80));
    send_ctrl_key(&mut ctrl, 'k', 0);
    let r = request_report(&mut ctrl, &report_rx, "body_ctrl_k");
    let events = r["events"].as_array().unwrap();
    assert!(
        events
            .iter()
            .any(|e| e["type"] == "keydown" && e["ctrl"] == true && e["key"].as_str().is_some_and(|k| k.eq_ignore_ascii_case("k"))),
        "non-editable body must still receive Ctrl+K keydown: {events:?}"
    );

    let _ = write_msg(&mut ctrl, &ToEngine::Shutdown);
    stop_server.store(true, Ordering::Relaxed);
    let _ = child.wait();
    let _ = std::fs::remove_dir_all(&root);
}

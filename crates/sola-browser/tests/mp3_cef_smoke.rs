//! Headless CEF end-to-end smoke test for the in-browser MP3 player.
//!
//! Spawns the compiled `sola-browser --engine` helper in an isolated temp
//! profile (no windows, no bus, no user files touched) against a local loopback
//! HTTP server serving valid MP3 frames across:
//! 1. Regular HTML page (sanity check: normal browsing unaffected)
//! 2. 302 redirect → `Content-Disposition: attachment` + `audio/mpeg` + `CORP: same-origin`
//! 3. `Content-Disposition: attachment` + `application/octet-stream`
//! 4. Inline `audio/mpeg` (no `Content-Disposition`)
//! 5. Local `file://.../*.mp3`
//! 6. Clicking the player's Download button saves to `~/Downloads`
//!
//! Run manually:
//! `cargo test -p sola-browser --test mp3_cef_smoke -- --ignored --nocapture`

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use sola_browser::agent::{AgentOp, AgentReply, AgentRequest};
use sola_browser::cef::ipc::{self, DownloadEvent, DownloadPhase, FromEngine, ToEngine};
use sola_browser::engine::{NavCmd, TabInfo};

/// ~5.2 s of valid MPEG-1 Layer III (128 kbps, 44.1 kHz, stereo) silent frames.
fn sample_mp3_bytes() -> Vec<u8> {
    let mut frame = vec![0u8; 417];
    frame[0] = 0xFF;
    frame[1] = 0xFB;
    frame[2] = 0x90;
    frame[3] = 0x00;
    let mut out = Vec::with_capacity(417 * 200);
    for _ in 0..200 {
        out.extend_from_slice(&frame);
    }
    out
}

fn spawn_test_server(mp3: Vec<u8>) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let port = listener.local_addr().unwrap().port();
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mp3 = mp3.clone();
            thread::spawn(move || handle_http(stream, &mp3));
        }
    });
    port
}

fn handle_http(mut stream: TcpStream, mp3: &[u8]) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let mut buf = [0u8; 4096];
    let n = match stream.read(&mut buf) {
        Ok(n) if n > 0 => n,
        _ => return,
    };
    let req = String::from_utf8_lossy(&buf[..n]);
    let path = req
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .unwrap_or("/");
    let range_hdr = req
        .lines()
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.trim().eq_ignore_ascii_case("range").then(|| v.trim())
        });

    let write_mp3 = |stream: &mut TcpStream, extra_headers: &str| {
        let total = mp3.len();
        if let Some(r) = range_hdr.and_then(|v| v.strip_prefix("bytes=")) {
            let (a, b) = r.split_once('-').unwrap_or(("0", ""));
            let start: usize = a.parse().unwrap_or(0).min(total.saturating_sub(1));
            let end: usize = b
                .parse()
                .ok()
                .map(|e: usize| e.min(total - 1))
                .unwrap_or(total - 1);
            let slice = &mp3[start..=end];
            let hdr = format!(
                "HTTP/1.1 206 Partial Content\r\n\
                 Accept-Ranges: bytes\r\n\
                 Content-Range: bytes {start}-{end}/{total}\r\n\
                 Content-Length: {}\r\n\
                 {extra_headers}\
                 Connection: close\r\n\r\n",
                slice.len()
            );
            let _ = stream.write_all(hdr.as_bytes());
            let _ = stream.write_all(slice);
        } else {
            let hdr = format!(
                "HTTP/1.1 200 OK\r\n\
                 Accept-Ranges: bytes\r\n\
                 Content-Length: {total}\r\n\
                 {extra_headers}\
                 Connection: close\r\n\r\n"
            );
            let _ = stream.write_all(hdr.as_bytes());
            let _ = stream.write_all(mp3);
        }
    };

    match path {
        "/page.html" => {
            let body = "<!doctype html><title>Normal Page</title><h1>Hello Sola</h1>";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
        }
        "/redirect.mp3" => {
            let resp = "HTTP/1.1 302 Found\r\nLocation: /cdn/track.mp3\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            let _ = stream.write_all(resp.as_bytes());
        }
        "/cdn/track.mp3" => {
            write_mp3(
                &mut stream,
                "Content-Type: audio/mpeg\r\n\
                 Content-Disposition: attachment; filename=\"james_ellis.mp3\"\r\n\
                 Cross-Origin-Resource-Policy: same-origin\r\n",
            );
        }
        "/octet.mp3" => {
            write_mp3(
                &mut stream,
                "Content-Type: application/octet-stream\r\n\
                 Content-Disposition: attachment; filename=\"octet.mp3\"\r\n",
            );
        }
        "/inline.mp3" => {
            write_mp3(&mut stream, "Content-Type: audio/mpeg\r\n");
        }
        _ => {
            let _ = stream.write_all(
                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
        }
    }
}

struct EngineHarness {
    child: Child,
    ctrl_tx: UnixStream,
    ev_rx: mpsc::Receiver<FromEngine>,
    tabs: Vec<TabInfo>,
    downloads: Vec<DownloadEvent>,
    next_agent_id: u64,
}

impl EngineHarness {
    fn spawn(root: &std::path::Path) -> Self {
        let data = root.join("data");
        let cache = root.join("cache");
        let state = root.join("state");
        let home = root.join("home");
        let log = root.join("log");
        for d in [&data, &cache, &state, &home, &log] {
            std::fs::create_dir_all(d).unwrap();
        }
        let browser_dir = data.join("sola/browser");
        std::fs::create_dir_all(&browser_dir).unwrap();
        std::fs::write(
            browser_dir.join("profiles.json"),
            r#"{"version":1,"active":"smoke","profiles":[{"id":"smoke"}]}"#,
        )
        .unwrap();

        let bin = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/debug/sola-browser");
        assert!(bin.is_file(), "expected debug binary at {}", bin.display());

        let child = Command::new(&bin)
            .args(["--engine", "--profile=smoke"])
            .env("XDG_DATA_HOME", &data)
            .env("XDG_CACHE_HOME", &cache)
            .env("XDG_STATE_HOME", &state)
            .env("HOME", &home)
            .env("SOLA_LOG_DIR", &log)
            .env("SOLA_NO_SELF_WATCH", "1")
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn sola-browser --engine");

        let sock = browser_dir.join("profiles/smoke/engine.sock");
        let frame_sock = browser_dir.join("profiles/smoke/engine.frame.sock");
        let deadline = Instant::now() + Duration::from_secs(15);
        let ctrl = loop {
            if let Ok(s) = UnixStream::connect(&sock) {
                break s;
            }
            assert!(Instant::now() < deadline, "timed out waiting for engine.sock");
            thread::sleep(Duration::from_millis(50));
        };
        let mut frame = loop {
            if let Ok(s) = UnixStream::connect(&frame_sock) {
                break s;
            }
            assert!(Instant::now() < deadline, "timed out waiting for engine.frame.sock");
            thread::sleep(Duration::from_millis(50));
        };
        // Drain frame socket so helper never blocks on frame writes.
        thread::spawn(move || {
            let mut buf = [0u8; 65536];
            while let Ok(n) = frame.read(&mut buf) {
                if n == 0 {
                    break;
                }
            }
        });

        let mut ctrl_rx = ctrl.try_clone().unwrap();
        let (ev_tx, ev_rx) = mpsc::channel();
        thread::spawn(move || {
            while let Ok(msg) = ipc::read_msg::<FromEngine>(&mut ctrl_rx) {
                if ev_tx.send(msg).is_err() {
                    break;
                }
            }
        });

        let mut h = Self {
            child,
            ctrl_tx: ctrl,
            ev_rx,
            tabs: Vec::new(),
            downloads: Vec::new(),
            next_agent_id: 1,
        };
        h.wait_ready();
        h.send(ToEngine::SetFront(true));
        h.send(ToEngine::Resize {
            width: 1024,
            height: 768,
            scale: 1.0,
        });
        h
    }

    fn send(&mut self, msg: ToEngine) {
        ipc::write_msg(&mut self.ctrl_tx, &msg).expect("write ToEngine");
    }

    fn wait_ready(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            if let Ok(ev) = self.ev_rx.recv_timeout(Duration::from_millis(100)) {
                if let FromEngine::Ready { tabs, .. } = ev {
                    self.tabs = tabs;
                    return;
                }
            }
        }
        panic!("timed out waiting for FromEngine::Ready");
    }

    fn pump(&mut self, timeout: Duration) -> Option<FromEngine> {
        let ev = self.ev_rx.recv_timeout(timeout).ok()?;
        match &ev {
            FromEngine::Tabs(t) => self.tabs = t.clone(),
            FromEngine::Download(d) => self.downloads.push(d.clone()),
            _ => {}
        }
        Some(ev)
    }

    fn wait_for_tab_title(&mut self, tab_id: u64, want_title: &str, timeout: Duration) -> TabInfo {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if let Some(t) = self.tabs.iter().find(|t| t.id.0 == tab_id) {
                if t.title == want_title && !t.is_loading {
                    return t.clone();
                }
            }
            let _ = self.pump(Duration::from_millis(50));
        }
        panic!(
            "timed out waiting for tab {tab_id} title={want_title:?}; tabs={:?}",
            self.tabs
        );
    }

    fn agent(&mut self, tab_id: u64, op: AgentOp) -> AgentReply {
        let id = self.next_agent_id;
        self.next_agent_id += 1;
        self.send(ToEngine::Agent(AgentRequest {
            id,
            tab: tab_id,
            op,
        }));
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if let Some(FromEngine::Agent(reply)) = self.pump(Duration::from_millis(50)) {
                if reply.id == id {
                    return reply;
                }
            }
        }
        panic!("timed out waiting for AgentReply id={id}");
    }

    fn wait_audio_duration(&mut self, tab_id: u64, timeout: Duration) -> String {
        let deadline = Instant::now() + timeout;
        let mut last = String::new();
        while Instant::now() < deadline {
            let reply = self.agent(tab_id, AgentOp::Links);
            if let Some(val) = reply.data {
                let s = val.to_string();
                let ok = val
                    .get("media")
                    .and_then(|m| m.as_array())
                    .is_some_and(|arr| {
                        arr.iter().any(|item| {
                            item.get("duration")
                                .and_then(|d| d.as_f64())
                                .is_some_and(|d| d > 0.5)
                        })
                    });
                if ok {
                    return s;
                }
                last = s;
            }
            thread::sleep(Duration::from_millis(120));
        }
        panic!("timed out waiting for decoded <audio> duration; last Links={last}");
    }
}

impl Drop for EngineHarness {
    fn drop(&mut self) {
        let _ = ipc::write_msg(&mut self.ctrl_tx, &ToEngine::Shutdown);
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Ok(Some(_)) = self.child.try_wait() {
                return;
            }
            thread::sleep(Duration::from_millis(50));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct SmokeDir(PathBuf);

impl SmokeDir {
    fn new() -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let p = std::env::temp_dir().join(format!("sola-mp3-smoke-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&p).unwrap();
        Self(p)
    }

    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for SmokeDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
#[ignore]
fn mp3_links_open_in_player_and_download_on_request() {
    let tmp = SmokeDir::new();
    let mp3 = sample_mp3_bytes();
    let local_mp3 = tmp.path().join("local.mp3");
    std::fs::write(&local_mp3, &mp3).unwrap();
    let port = spawn_test_server(mp3.clone());
    let base = format!("http://127.0.0.1:{port}");

    let mut h = EngineHarness::spawn(tmp.path());

    // 1. Normal HTML page still loads cleanly.
    h.send(ToEngine::OpenTab {
        id: 1,
        url: format!("{base}/page.html"),
        title: String::new(),
    });
    h.send(ToEngine::SetActiveTab(1));
    h.send(ToEngine::ShowPage { id: 1, shown: true });
    let t = h.wait_for_tab_title(1, "Normal Page", Duration::from_secs(10));
    assert!(t.url.ends_with("/page.html"), "got {}", t.url);
    assert!(h.downloads.is_empty(), "unexpected downloads: {:?}", h.downloads);
    eprintln!("PASS 1: normal HTML page loaded: {}", t.url);

    // 2. 302 redirect -> Content-Disposition: attachment + audio/mpeg + CORP: same-origin.
    h.send(ToEngine::OpenTab {
        id: 2,
        url: format!("{base}/redirect.mp3"),
        title: String::new(),
    });
    h.send(ToEngine::SetActiveTab(2));
    h.send(ToEngine::ShowPage { id: 2, shown: true });
    let t = h.wait_for_tab_title(2, "james_ellis.mp3", Duration::from_secs(10));
    assert!(t.url.ends_with("/cdn/track.mp3"), "got {}", t.url);
    let links = h.wait_audio_duration(2, Duration::from_secs(10));
    eprintln!("PASS 2: redirected attachment MP3 loaded in player: {links}");
    if let Ok(shot_dir) = std::env::var("SOLA_MP3_SMOKE_SHOT") {
        let dark_path = PathBuf::from(&shot_dir).join("mp3-player-dark.png");
        h.send(ToEngine::ColorScheme { light: false });
        thread::sleep(Duration::from_millis(200));
        let _ = h.agent(2, AgentOp::Screenshot { path: dark_path.display().to_string() });
        let light_path = PathBuf::from(&shot_dir).join("mp3-player-light.png");
        h.send(ToEngine::ColorScheme { light: true });
        thread::sleep(Duration::from_millis(200));
        let _ = h.agent(2, AgentOp::Screenshot { path: light_path.display().to_string() });
    }
    assert!(
        h.downloads.is_empty(),
        "MP3 should emit zero download events: {:?}",
        h.downloads
    );
    let dl_dir = tmp.path().join("home/Downloads");
    assert!(
        !dl_dir.join("james_ellis.mp3").exists(),
        "james_ellis.mp3 should not exist in Downloads before clicking Download"
    );

    // 3. Content-Disposition: attachment + application/octet-stream.
    h.send(ToEngine::Nav(NavCmd::LoadUrl(format!("{base}/octet.mp3"))));
    let t = h.wait_for_tab_title(2, "octet.mp3", Duration::from_secs(10));
    assert!(t.url.ends_with("/octet.mp3"), "got {}", t.url);
    let links = h.wait_audio_duration(2, Duration::from_secs(10));
    eprintln!("PASS 3: octet-stream attachment MP3 loaded in player: {links}");

    // 4. Inline audio/mpeg (no Content-Disposition).
    h.send(ToEngine::Nav(NavCmd::LoadUrl(format!("{base}/inline.mp3"))));
    let t = h.wait_for_tab_title(2, "inline.mp3", Duration::from_secs(10));
    assert!(t.url.ends_with("/inline.mp3"), "got {}", t.url);
    let links = h.wait_audio_duration(2, Duration::from_secs(10));
    eprintln!("PASS 4: inline audio/mpeg loaded in player: {links}");

    // 5. Local file:// MP3.
    let file_url = format!("file://{}", local_mp3.display());
    h.send(ToEngine::Nav(NavCmd::LoadUrl(file_url.clone())));
    let t = h.wait_for_tab_title(2, "local.mp3", Duration::from_secs(10));
    assert_eq!(t.url, file_url);
    let links = h.wait_audio_duration(2, Duration::from_secs(10));
    eprintln!("PASS 5: local file:// MP3 loaded in player: {links}");

    // 6. Reload back to redirected attachment MP3 and click Download button -> saves to Downloads!
    h.send(ToEngine::Nav(NavCmd::LoadUrl(format!("{base}/redirect.mp3"))));
    let _ = h.wait_for_tab_title(2, "james_ellis.mp3", Duration::from_secs(10));
    h.downloads.clear();
    h.send(ToEngine::EvaluateJs(
        "document.getElementById('download').click();".into(),
    ));
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut completed = false;
    while Instant::now() < deadline {
        if h.downloads
            .iter()
            .any(|d| d.state == DownloadPhase::Complete && d.filename == "james_ellis.mp3")
        {
            completed = true;
            break;
        }
        let _ = h.pump(Duration::from_millis(50));
    }
    assert!(completed, "Download button did not complete download: {:?}", h.downloads);
    let saved = std::fs::read(dl_dir.join("james_ellis.mp3")).expect("saved MP3 file");
    assert_eq!(saved.len(), mp3.len());
    eprintln!("PASS 6: Download button saved james_ellis.mp3 ({} bytes)", saved.len());

    // 7. Play position persists across reload AND full engine restart.
    let inline_url = format!("{base}/inline.mp3");
    h.send(ToEngine::Nav(NavCmd::LoadUrl(inline_url.clone())));
    let _ = h.wait_for_tab_title(2, "inline.mp3", Duration::from_secs(10));
    let _ = h.wait_audio_duration(2, Duration::from_secs(10));

    // Pause and seek to 2.00 s; the player saves immediately on seeked/pause.
    let _ = h.agent(
        2,
        AgentOp::Eval {
            expression: "(() => { const a = document.getElementById('audio'); a.pause(); a.currentTime = 2.0; return a.currentTime; })()".into(),
        },
    );
    let pos_path = tmp.path().join("data/sola/browser/shared/mp3-positions.json");
    let deadline = Instant::now() + Duration::from_secs(8);
    let mut saved_pos = None;
    while Instant::now() < deadline {
        let _ = h.pump(Duration::from_millis(50));
        if let Some(p) = sola_browser::mp3_player::load_position_from(&pos_path, &inline_url) {
            if p >= 1.5 {
                saved_pos = Some(p);
                break;
            }
        }
    }
    assert!(
        saved_pos.is_some(),
        "expected saved position in {} for {inline_url}",
        pos_path.display()
    );

    // Reload tab and verify position restores near 2.0 s.
    h.send(ToEngine::Nav(NavCmd::Reload));
    thread::sleep(Duration::from_millis(300));
    let _ = h.wait_audio_duration(2, Duration::from_secs(10));
    let wait_resumed = |h: &mut EngineHarness, tab: u64| -> f64 {
        let deadline = Instant::now() + Duration::from_secs(8);
        let mut last = 0.0;
        while Instant::now() < deadline {
            let reply = h.agent(
                tab,
                AgentOp::Eval {
                    expression: "document.getElementById('audio')?.currentTime ?? -1".into(),
                },
            );
            if let Some(cur) = reply.data.as_ref().and_then(|v| v.as_f64()) {
                last = cur;
                if cur >= 1.5 {
                    return cur;
                }
            }
            thread::sleep(Duration::from_millis(100));
        }
        panic!("MP3 player did not restore position >= 1.5s; last currentTime={last}");
    };
    let after_reload = wait_resumed(&mut h, 2);
    eprintln!("PASS 7a: MP3 position survived reload ({after_reload:.2}s)");

    // Full engine helper restart against the same data directory.
    drop(h);
    let mut h2 = EngineHarness::spawn(tmp.path());
    h2.send(ToEngine::OpenTab {
        id: 10,
        url: inline_url.clone(),
        title: String::new(),
    });
    h2.send(ToEngine::SetActiveTab(10));
    h2.send(ToEngine::ShowPage {
        id: 10,
        shown: true,
    });
    let _ = h2.wait_for_tab_title(10, "inline.mp3", Duration::from_secs(10));
    let _ = h2.wait_audio_duration(10, Duration::from_secs(10));
    let after_restart = wait_resumed(&mut h2, 10);
    eprintln!("PASS 7b: MP3 position survived engine restart ({after_restart:.2}s)");

    // 8. Offscreen tab in a non-front helper supports Snapshot and Screenshot.
    h2.send(ToEngine::SetFront(false));
    h2.send(ToEngine::OpenTab {
        id: 11,
        url: format!("{base}/page.html"),
        title: String::new(),
    });
    let t = h2.wait_for_tab_title(11, "Normal Page", Duration::from_secs(10));
    assert!(t.url.ends_with("/page.html"));
    let snap = h2.agent(
        11,
        AgentOp::Snapshot {
            interactive: false,
            subtree_backend: None,
            json: false,
        },
    );
    assert!(snap.ok, "offscreen snapshot failed: {:?}", snap.error);
    assert!(
        snap.yaml.as_deref().unwrap_or("").contains("Hello Sola"),
        "offscreen snapshot missing content: {:?}",
        snap.yaml
    );
    let shot_path = tmp.path().join("offscreen-shot.png");
    let shot = h2.agent(
        11,
        AgentOp::Screenshot {
            path: shot_path.display().to_string(),
        },
    );
    assert!(shot.ok, "offscreen screenshot failed: {:?}", shot.error);
    let shot_bytes = std::fs::read(&shot_path).expect("offscreen PNG exists");
    assert!(
        shot_bytes.starts_with(b"\x89PNG\r\n\x1a\n") && shot_bytes.len() > 200,
        "invalid offscreen PNG ({} bytes)",
        shot_bytes.len()
    );
    eprintln!(
        "PASS 8: offscreen non-front tab snapshot + screenshot OK ({} bytes)",
        shot_bytes.len()
    );
}

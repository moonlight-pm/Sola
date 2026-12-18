//! End-to-end CEF 158 integration test for dynamic favicon updates.
//!
//! Spawns an isolated headless `sola-browser --engine` helper against a local
//! HTTP server and verifies:
//! - Initial static `http://` PNG favicon
//! - Rapid 80ms Web Worker `<canvas>` `blob:` PNG animation (Dispatch pattern)
//! - Dynamic `data:image/png;base64,...` favicon
//! - Dynamic `data:image/svg+xml,...` favicon
//! - Dynamic `blob:` SVG favicon
//! - Restoring back to static `/icon.png`
//! - Zero spurious `/favicon.ico` 404 requests
//!
//! Run explicitly after `cargo make build browser`:
//!   `cargo test -p sola-browser --test favicon_cef_e2e -- --ignored --nocapture`

use std::collections::HashSet;
use std::io::{Cursor, Read, Write};
use std::net::TcpListener;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use base64::Engine as _;
use sola_browser::cef::ipc::{FromEngine, ToEngine, read_frame, read_msg, write_msg};
use sola_browser::favicon::png_hash;

fn solid_png(rgba: [u8; 4]) -> Vec<u8> {
    let img = image::RgbaImage::from_pixel(16, 16, image::Rgba(rgba));
    let mut out = Cursor::new(Vec::new());
    image::DynamicImage::ImageRgba8(img)
        .write_to(&mut out, image::ImageFormat::Png)
        .unwrap();
    out.into_inner()
}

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
        "run `cargo make build browser` before running favicon_cef_e2e"
    );
    debug
}

fn spawn_test_server(
    icon_png: Vec<u8>,
    data_png_b64: String,
    favicon_ico_hits: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind http");
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();

    let html = format!(
        r##"<!doctype html>
<html>
<head>
  <meta charset="utf-8">
  <title>Favicon E2E</title>
  <link id="fav" rel="icon" type="image/png" href="/icon.png">
</head>
<body>
  <p>Favicon E2E Test</p>
  <script>
    const DATA_PNG = "data:image/png;base64,{data_png_b64}";
    let worker = null;
    let prevBlob = null;

    function setFavicon(href, type) {{
      let link = document.getElementById('fav');
      if (!link) {{
        link = document.createElement('link');
        link.id = 'fav';
        link.rel = 'icon';
        document.head.appendChild(link);
      }}
      if (type) link.type = type;
      link.href = href;
    }}

    window.startBlobSpinner = function() {{
      window.stopBlobSpinner();
      const colors = ['#ff0000', '#00ff00', '#0000ff', '#ffff00', '#ff00ff', '#00ffff'];
      const canvas = document.createElement('canvas');
      canvas.width = 32;
      canvas.height = 32;
      const ctx = canvas.getContext('2d');
      let frame = 0;

      const workerSrc = 'setInterval(() => postMessage(1), 80);';
      const wUrl = URL.createObjectURL(new Blob([workerSrc], {{ type: 'application/javascript' }}));
      worker = new Worker(wUrl);
      worker.onmessage = () => {{
        ctx.clearRect(0, 0, 32, 32);
        ctx.fillStyle = colors[frame % colors.length];
        ctx.fillRect(0, 0, 32, 32);
        ctx.fillStyle = '#000000';
        ctx.fillRect((frame % 12) * 2, 4, 8, 8);
        frame++;
        canvas.toBlob((blob) => {{
          if (!blob) return;
          const url = URL.createObjectURL(blob);
          setFavicon(url, 'image/png');
          const old = prevBlob;
          prevBlob = url;
          if (old) URL.revokeObjectURL(old);
        }}, 'image/png');
      }};
    }};

    window.stopBlobSpinner = function() {{
      if (worker) {{
        worker.terminate();
        worker = null;
      }}
    }};

    window.setDataPng = function() {{
      window.stopBlobSpinner();
      setFavicon(DATA_PNG, 'image/png');
    }};

    window.setDataSvg = function() {{
      window.stopBlobSpinner();
      const svg = '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16"><rect width="16" height="16" fill="#ff8800"/></svg>';
      setFavicon('data:image/svg+xml,' + encodeURIComponent(svg), 'image/svg+xml');
    }};

    window.setBlobSvg = function() {{
      window.stopBlobSpinner();
      const svg = '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16"><circle cx="8" cy="8" r="7" fill="#00cc88"/></svg>';
      const url = URL.createObjectURL(new Blob([svg], {{ type: 'image/svg+xml' }}));
      setFavicon(url, 'image/svg+xml');
    }};

    window.restoreIdle = function() {{
      window.stopBlobSpinner();
      setFavicon('/icon.png', 'image/png');
    }};
  </script>
</body>
</html>"##
    );

    thread::spawn(move || {
        while !stop.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    let mut req = [0u8; 4096];
                    let n = stream.read(&mut req).unwrap_or(0);
                    let line = String::from_utf8_lossy(&req[..n]);
                    let path = line
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/");
                    match path {
                        "/" => {
                            let body = html.as_bytes();
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                body.len()
                            );
                            let _ = stream.write_all(resp.as_bytes());
                            let _ = stream.write_all(body);
                        }
                        "/icon.png" => {
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                icon_png.len()
                            );
                            let _ = stream.write_all(resp.as_bytes());
                            let _ = stream.write_all(&icon_png);
                        }
                        "/favicon.ico" => {
                            favicon_ico_hits.fetch_add(1, Ordering::Relaxed);
                            let _ = stream.write_all(
                                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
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

fn recv_matching(
    rx: &mpsc::Receiver<Vec<u8>>,
    timeout: Duration,
    mut pred: impl FnMut(&[u8]) -> bool,
) -> Option<Vec<u8>> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        let left = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(left) {
            Ok(png) if pred(&png) => return Some(png),
            Ok(_) => continue,
            Err(_) => return None,
        }
    }
    None
}

#[test]
#[ignore = "spawns real CEF 158 helper; run with -- --ignored --nocapture"]
fn cef_dynamic_favicons_blob_data_and_restore() {
    let bin = find_browser_bin();
    let root = std::env::temp_dir().join(format!("sola-favicon-e2e-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let data_home = root.join("data");
    let cache_home = root.join("cache");
    let config_home = root.join("config");
    let state_home = root.join("state");
    let profile_id = "test-favicon";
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

    let idle_png = solid_png([20, 80, 220, 255]);
    let data_png = solid_png([230, 40, 120, 255]);
    let data_png_b64 = base64::engine::general_purpose::STANDARD.encode(&data_png);

    let favicon_ico_hits = Arc::new(AtomicUsize::new(0));
    let stop_server = Arc::new(AtomicBool::new(false));
    let port = spawn_test_server(
        idle_png.clone(),
        data_png_b64,
        favicon_ico_hits.clone(),
        stop_server.clone(),
    );

    let mut child = Command::new(&bin)
        .args(["--engine", &format!("--profile={profile_id}")])
        .env("XDG_DATA_HOME", &data_home)
        .env("XDG_CACHE_HOME", &cache_home)
        .env("XDG_CONFIG_HOME", &config_home)
        .env("XDG_STATE_HOME", &state_home)
        .env("RUST_LOG", "debug")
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
    let (fav_tx, fav_rx) = mpsc::channel::<Vec<u8>>();
    let (ready_tx, ready_rx) = mpsc::channel::<()>();
    thread::spawn(move || {
        let mut sent_ready = false;
        while let Ok(msg) = read_msg::<FromEngine>(&mut ctrl_reader) {
            match msg {
                FromEngine::Ready { .. } => {
                    if !sent_ready {
                        sent_ready = true;
                        let _ = ready_tx.send(());
                    }
                }
                FromEngine::Favicon { tab_id, png } => {
                    eprintln!(
                        "[e2e] FromEngine::Favicon tab_id={tab_id} len={} hash={:016x}",
                        png.len(),
                        png_hash(&png)
                    );
                    let _ = fav_tx.send(png);
                }
                _ => {}
            }
        }
    });

    ready_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("helper Ready");

    let url = format!("http://127.0.0.1:{port}/");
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

    // 1. Initial static /icon.png
    let first = recv_matching(&fav_rx, Duration::from_secs(10), |p| !p.is_empty())
        .expect("initial /icon.png favicon");
    assert_eq!(&first[1..4], b"PNG");
    let idle_hash = png_hash(&first);
    eprintln!("[e2e] PASS phase 1: initial /icon.png (hash={idle_hash:016x})");

    // 2. 80ms Web Worker canvas blob: PNG animation (also while hidden/background)
    write_msg(&mut ctrl, &ToEngine::ShowPage { id: 1, shown: false }).unwrap();
    write_msg(
        &mut ctrl,
        &ToEngine::EvaluateJs("window.startBlobSpinner()".into()),
    )
    .unwrap();
    let mut blob_hashes = HashSet::new();
    let anim_deadline = Instant::now() + Duration::from_secs(5);
    while blob_hashes.len() < 6 && Instant::now() < anim_deadline {
        if let Some(png) = recv_matching(&fav_rx, Duration::from_secs(1), |p| {
            p.len() > 8 && &p[1..4] == b"PNG" && png_hash(p) != idle_hash
        }) {
            blob_hashes.insert(png_hash(&png));
        }
    }
    assert!(
        blob_hashes.len() >= 6,
        "expected >=6 distinct blob: PNG spinner frames while hidden, got {}; log:\n{}",
        blob_hashes.len(),
        std::fs::read_to_string(state_home.join("sola/sola.log")).unwrap_or_default()
    );
    eprintln!(
        "[e2e] PASS phase 2: blob: PNG animation while hidden ({} distinct frames, immediate revoke)",
        blob_hashes.len()
    );

    // 3. Inline data:image/png;base64,...
    let expected_data_hash = png_hash(&data_png);
    write_msg(
        &mut ctrl,
        &ToEngine::EvaluateJs("window.setDataPng()".into()),
    )
    .unwrap();
    let got_data = recv_matching(&fav_rx, Duration::from_secs(5), |p| {
        png_hash(p) == expected_data_hash
    })
    .expect("data:image/png favicon");
    assert_eq!(got_data, data_png);
    eprintln!("[e2e] PASS phase 3: data:image/png decoded inline verbatim");

    // 4. Inline data:image/svg+xml,...
    write_msg(
        &mut ctrl,
        &ToEngine::EvaluateJs("window.setDataSvg()".into()),
    )
    .unwrap();
    let data_svg_png = recv_matching(&fav_rx, Duration::from_secs(5), |p| {
        p.len() > 8 && &p[1..4] == b"PNG" && png_hash(p) != expected_data_hash
    })
    .expect("data:image/svg+xml favicon");
    let data_svg_hash = png_hash(&data_svg_png);
    eprintln!("[e2e] PASS phase 4: data:image/svg+xml rendered to PNG ({} bytes)", data_svg_png.len());

    // 5. Dynamic blob: SVG
    write_msg(
        &mut ctrl,
        &ToEngine::EvaluateJs("window.setBlobSvg()".into()),
    )
    .unwrap();
    let blob_svg_png = recv_matching(&fav_rx, Duration::from_secs(5), |p| {
        p.len() > 8
            && &p[1..4] == b"PNG"
            && png_hash(p) != data_svg_hash
            && png_hash(p) != expected_data_hash
    })
    .expect("blob: image/svg+xml favicon");
    eprintln!("[e2e] PASS phase 5: blob: SVG rendered to PNG ({} bytes)", blob_svg_png.len());

    // 6. Restore back to /icon.png
    write_msg(
        &mut ctrl,
        &ToEngine::EvaluateJs("window.restoreIdle()".into()),
    )
    .unwrap();
    let restored = recv_matching(&fav_rx, Duration::from_secs(5), |p| {
        png_hash(p) == idle_hash
    })
    .expect("restore /icon.png favicon");
    assert_eq!(png_hash(&restored), idle_hash);
    eprintln!("[e2e] PASS phase 6: restored /icon.png cleanly");

    assert_eq!(
        favicon_ico_hits.load(Ordering::Relaxed),
        0,
        "must not request /favicon.ico during dynamic favicon updates"
    );

    let _ = write_msg(&mut ctrl, &ToEngine::Shutdown);
    let wait_deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < wait_deadline {
        if child.try_wait().ok().flatten().is_some() {
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    let _ = child.kill();
    let _ = child.wait();
    stop_server.store(true, Ordering::Relaxed);
    let _ = std::fs::remove_dir_all(&root);
}

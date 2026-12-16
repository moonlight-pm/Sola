//! The open-app set as the session saves it (`session/apps.json`): each app
//! with the compositor it last ran on, so a session started after the
//! compositor went can tell an app that went with it from one that was
//! closed.

use std::collections::HashSet;
use std::path::Path;

use serde::{Deserialize, Serialize};
use sola_bus::topics::{SessionApp, Window};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Saved {
    pub app_id: String,
    pub command: String,
    /// The compositor it last ran on (`display::live`). None in a file from
    /// before it was kept, or when no compositor answered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display: Option<String>,
}

impl From<SessionApp> for Saved {
    fn from(app: SessionApp) -> Self {
        Saved {
            app_id: app.app_id,
            command: app.command,
            display: None,
        }
    }
}

/// One entry per app id (a second instance collapses into the first),
/// sorted by app id so an unchanged set saves the same file.
pub fn one_per_app(apps: impl IntoIterator<Item = Saved>) -> Vec<Saved> {
    let mut apps: Vec<Saved> = apps.into_iter().collect();
    apps.sort_by(|a, b| a.app_id.cmp(&b.app_id));
    apps.dedup_by(|a, b| a.app_id == b.app_id);
    apps
}

/// The apps a window list shows running. A window whose process is gone
/// does not count: the bus keeps an ended sola-river's records for its
/// return, so after the compositor went, the first list a new session reads
/// can name the apps that went with it.
pub fn running_apps(ws: &[Window]) -> HashSet<String> {
    ws.iter()
        .filter(|w| w.pid.is_none_or(|pid| Path::new(&format!("/proc/{pid}")).exists()))
        .map(|w| w.app_id.clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window(app_id: &str, pid: Option<u32>) -> Window {
        Window {
            window_id: 1,
            app_id: app_id.into(),
            title: String::new(),
            pid,
        }
    }

    #[test]
    fn a_window_whose_process_is_gone_does_not_count_as_running() {
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let dead = child.id();
        child.wait().unwrap();
        let ws = [
            window("sola-mail", Some(std::process::id())),
            window("sola-browser", Some(dead)),
            window("steam", None),
        ];
        let running = running_apps(&ws);
        assert!(running.contains("sola-mail"));
        assert!(!running.contains("sola-browser"), "its process is gone");
        assert!(running.contains("steam"), "no pid to tell by: it runs");
    }

    #[test]
    fn a_file_from_before_reads_with_no_display() {
        let old = r#"[{"app_id":"sola-mail","command":"/bin/sola-mail"}]"#;
        let apps: Vec<Saved> = serde_json::from_str(old).unwrap();
        assert_eq!(apps[0].display, None);
        // And an older session reads a new file: the extra field is skipped.
        let new = serde_json::to_string(&[Saved {
            display: Some("1-1".into()),
            ..apps[0].clone()
        }])
        .unwrap();
        let back: Vec<SessionApp> = serde_json::from_str(&new).unwrap();
        assert_eq!(back[0].app_id, "sola-mail");
    }
}

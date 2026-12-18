//! Page favicons on the shell's bar. Each page's latest favicon is written
//! as a picture file — named by its content, so a changed icon is a new
//! file the bar loads afresh — and named on the page's tab
//! (`TabWindows::set_icon`): the bar shows it in place of the browser's
//! globe or a wrapped web app's static catalog icon. A web app saved
//! without an icon (its page had none yet when it was made) also adopts
//! its page's favicon as its static catalog icon.
//!
//! To avoid unlink/write churn on looping animated favicons (such as a
//! 12-frame spinner at 12.5 Hz), each page retains a bounded LRU cache of
//! content-hashed PNG files on disk until the page closes.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use sola_bus::topics::Topic;

use super::App;
use crate::engine::{Engine, FaviconIpc, TabId};

/// Bounded per-page set of content-hashed favicon PNGs retained on disk.
/// Covers animated spinners (typically 8–16 frames) plus several status
/// states without disk churn while keeping cache usage small.
pub(super) const MAX_PER_PAGE: usize = 24;

/// Where the page favicons are kept while the browser runs.
fn default_dir() -> PathBuf {
    let cache = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
        .unwrap_or_else(|| PathBuf::from("/tmp"));
    cache.join("sola/browser/favicons")
}

/// Write `bytes` to a sibling temporary file and atomically rename it into
/// `path`, so `sola-shell` can never observe a partially written PNG.
fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("favicon.png");
    let tmp = path.with_file_name(format!(".{name}.{}.{seq}.tmp", std::process::id()));
    if let Err(e) = std::fs::write(&tmp, bytes) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

/// Bounded per-page on-disk cache of content-hashed favicon PNGs.
pub(super) struct FaviconCache {
    dir: PathBuf,
    max_per_page: usize,
    /// Per `page_id`, cached file paths in LRU order (oldest front, newest back).
    files: HashMap<String, VecDeque<PathBuf>>,
    dir_ready: bool,
}

impl FaviconCache {
    pub(super) fn new_default() -> Self {
        Self::with_dir(default_dir(), MAX_PER_PAGE)
    }

    pub(super) fn with_dir(dir: PathBuf, max_per_page: usize) -> Self {
        Self {
            dir,
            max_per_page: max_per_page.max(1),
            files: HashMap::new(),
            dir_ready: false,
        }
    }

    /// Drop the last run's favicons: every page sends its own again as it loads.
    pub(super) fn clear(&mut self) {
        self.files.clear();
        self.dir_ready = false;
        let _ = std::fs::remove_dir_all(&self.dir);
    }

    /// Write (or reuse) page `page_id`'s content-hashed favicon PNG; returns its path.
    ///
    /// Cache hits perform zero disk writes or unlinks, keeping looping animations
    /// warm in both the filesystem and `sola-shell`'s path-keyed iced image cache.
    pub(super) fn write(&mut self, page_id: &str, png: &[u8]) -> Option<String> {
        let hash = crate::favicon::png_hash(png);
        let path = self.dir.join(format!("{page_id}-{hash:016x}.png"));
        let already_tracked = self
            .files
            .get(page_id)
            .is_some_and(|list| list.iter().any(|p| p == &path));

        if already_tracked {
            if !path.exists() {
                if let Err(e) = self.ensure_dir().and_then(|()| write_atomic(&path, png)) {
                    tracing::warn!(path = %path.display(), error = %e, "page favicon: could not rewrite");
                    return None;
                }
            }
            if let Some(entry) = self.files.get_mut(page_id) {
                if let Some(pos) = entry.iter().position(|p| p == &path) {
                    if let Some(existing) = entry.remove(pos) {
                        entry.push_back(existing);
                    }
                }
            }
            return Some(path.display().to_string());
        }

        if !path.exists() {
            if let Err(e) = self.ensure_dir().and_then(|()| write_atomic(&path, png)) {
                tracing::warn!(path = %path.display(), error = %e, "page favicon: could not write");
                return None;
            }
        }
        let entry = self.files.entry(page_id.to_string()).or_default();
        entry.push_back(path.clone());
        while entry.len() > self.max_per_page {
            if let Some(evicted) = entry.pop_front() {
                let _ = std::fs::remove_file(evicted);
            }
        }
        Some(path.display().to_string())
    }

    /// Page `page_id` closed: remove all of its cached favicon files.
    pub(super) fn forget(&mut self, page_id: &str) {
        if let Some(paths) = self.files.remove(page_id) {
            for path in paths {
                let _ = std::fs::remove_file(path);
            }
        }
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return;
        };
        let prefix = format!("{page_id}-");
        for entry in entries.flatten() {
            if entry.file_name().to_string_lossy().starts_with(&prefix) {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }

    fn ensure_dir(&mut self) -> std::io::Result<()> {
        if !self.dir_ready || !self.dir.exists() {
            std::fs::create_dir_all(&self.dir)?;
            self.dir_ready = true;
        }
        Ok(())
    }
}

/// Keep only the latest favicon update per tab within a single drained batch.
fn coalesce_favicons(icons: Vec<FaviconIpc>) -> Vec<FaviconIpc> {
    let mut latest: HashMap<TabId, usize> = HashMap::new();
    for (idx, icon) in icons.iter().enumerate() {
        latest.insert(icon.tab_id, idx);
    }
    icons
        .into_iter()
        .enumerate()
        .filter(|(idx, icon)| latest.get(&icon.tab_id) == Some(idx))
        .map(|(_, icon)| icon)
        .collect()
}

/// Apply one tab's favicon update for both regular browser tabs and wrapped
/// web apps: updates `page_icons`, invokes `set_icon`, updates
/// `webapp_favicons`, and returns the web app id when the tab belongs to a
/// wrapped web app (so [`App::adopt_app_icon`] can run).
fn apply_favicon_update(
    tab: TabId,
    page_id: &str,
    png: Vec<u8>,
    cache: &mut FaviconCache,
    page_icons: &mut HashMap<TabId, String>,
    webapp_tabs: &HashMap<TabId, String>,
    webapp_favicons: &mut HashMap<TabId, Vec<u8>>,
    mut set_icon: impl FnMut(TabId, Option<String>),
) -> Option<String> {
    if png.is_empty() {
        page_icons.remove(&tab);
        set_icon(tab, None);
        return None;
    }
    let path = cache.write(page_id, &png);
    webapp_favicons.insert(tab, png);
    if let Some(path) = path {
        page_icons.insert(tab, path.clone());
        set_icon(tab, Some(path));
    }
    webapp_tabs.get(&tab).cloned()
}

impl<E: Engine> App<E> {
    /// The favicons the engine sent: kept for wrapping a page, written and
    /// named on both browser and wrapped web app tabs, and adopted as a web
    /// app's catalog icon when it has none yet.
    pub(super) fn drain_favicons(&mut self) {
        let icons: Vec<FaviconIpc> = self
            .engine
            .favicons_handle()
            .lock()
            .unwrap()
            .drain(..)
            .collect();
        for icon in coalesce_favicons(icons) {
            let tab = icon.tab_id;
            let page_id = self.page_id(tab);
            let adopt_app = apply_favicon_update(
                tab,
                &page_id,
                icon.png,
                &mut self.favicon_cache,
                &mut self.page_icons,
                &self.webapps.tabs,
                &mut self.webapps.favicons,
                |t, icon_path| self.windows.set_icon(t, icon_path),
            );
            if let Some(app_id) = adopt_app {
                self.adopt_app_icon(&app_id, tab);
            }
        }
    }

    /// Name each page's favicon on its window's tab (a window opened after
    /// its favicon came).
    pub(super) fn sync_page_icons(&mut self) {
        for (tab, path) in &self.page_icons {
            self.windows.set_icon(*tab, Some(path.clone()));
        }
    }

    /// A web app saved with the globe takes page `tab`'s favicon as its icon.
    fn adopt_app_icon(&mut self, app_id: &str, tab: TabId) {
        let Some(app) = self.webapps.apps.get(app_id) else {
            return;
        };
        if !app.icon.is_empty() && app.icon != "lucide/globe" {
            return;
        }
        let icon = self.save_icon(app_id, tab);
        if icon == "lucide/globe" {
            return;
        }
        let mut app = app.clone();
        app.icon = icon;
        tracing::info!(app = %app_id, icon = %app.icon, "web app takes its page's favicon");
        if let Ok(mut bus) = sola_kit::app::bus().lock() {
            if let Err(e) = bus.emit(Topic::Application(app.clone())) {
                tracing::warn!(error = %e, "web app icon failed");
            }
        }
        self.webapps.apps.insert(app_id.to_string(), app);
    }

    /// Page `tab` closed: its cached favicons go with it.
    pub(super) fn forget_page_icon(&mut self, tab: TabId) {
        self.page_icons.remove(&tab);
        if let Some(page_id) = self.page_ids.get(&tab).cloned() {
            self.favicon_cache.forget(&page_id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn temp_cache_dir(tag: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "sola-browser-favicon-test-{}-{}-{n}",
            std::process::id(),
            tag
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    fn count_files(dir: &PathBuf) -> usize {
        std::fs::read_dir(dir)
            .map(|rd| rd.flatten().count())
            .unwrap_or(0)
    }

    #[test]
    fn cache_reuses_looping_animation_frames_without_rewriting_or_unlinking() {
        let dir = temp_cache_dir("loop");
        let mut cache = FaviconCache::with_dir(dir.clone(), 16);

        // Simulate a 12-frame looping spinner: cycle 1 writes 12 files.
        let frames: Vec<Vec<u8>> = (0u8..12)
            .map(|i| vec![0x89, b'P', b'N', b'G', i, i.wrapping_mul(3)])
            .collect();
        let mut first_paths = Vec::new();
        let mut first_inodes = Vec::new();
        for frame in &frames {
            let p = cache.write("page-a", frame).expect("written");
            let ino = std::fs::metadata(&p).unwrap().ino();
            first_paths.push(p);
            first_inodes.push(ino);
        }
        assert_eq!(count_files(&dir), 12);

        // Cycles 2 and 3 hit the exact same files (identical paths & inodes).
        for _ in 0..2 {
            for (i, frame) in frames.iter().enumerate() {
                let p = cache.write("page-a", frame).expect("hit");
                assert_eq!(p, first_paths[i]);
                let ino = std::fs::metadata(&p).unwrap().ino();
                assert_eq!(ino, first_inodes[i], "cache hit must not unlink/rewrite");
            }
        }
        assert_eq!(count_files(&dir), 12);

        cache.clear();
    }

    #[test]
    fn cache_evicts_lru_past_cap_and_forget_clears_only_that_page() {
        let dir = temp_cache_dir("evict");
        let mut cache = FaviconCache::with_dir(dir.clone(), 3);

        let p1 = cache.write("page-1", b"frame-1").unwrap();
        let p2 = cache.write("page-1", b"frame-2").unwrap();
        let p3 = cache.write("page-1", b"frame-3").unwrap();
        // Touch frame-1 so frame-2 becomes the oldest (LRU).
        assert_eq!(cache.write("page-1", b"frame-1").unwrap(), p1);

        let p4 = cache.write("page-1", b"frame-4").unwrap();
        assert!(std::path::Path::new(&p1).exists(), "MRU frame-1 kept");
        assert!(!std::path::Path::new(&p2).exists(), "LRU frame-2 evicted");
        assert!(std::path::Path::new(&p3).exists(), "frame-3 kept");
        assert!(std::path::Path::new(&p4).exists(), "frame-4 kept");

        // A second page's files are unaffected when page-1 is forgotten.
        let other = cache.write("page-2", b"other-icon").unwrap();
        cache.forget("page-1");
        assert!(!std::path::Path::new(&p1).exists());
        assert!(!std::path::Path::new(&p3).exists());
        assert!(!std::path::Path::new(&p4).exists());
        assert!(std::path::Path::new(&other).exists());

        cache.clear();
    }

    #[test]
    fn webapp_tabs_update_per_tab_icon_and_clear_on_empty_png() {
        let dir = temp_cache_dir("webapp");
        let mut cache = FaviconCache::with_dir(dir.clone(), 16);
        let mut page_icons = HashMap::new();
        let mut webapp_tabs = HashMap::new();
        let mut webapp_favicons = HashMap::new();
        let tab = TabId(141);
        let app_id = "web-b378e9b0-3a96-42f0-99a3-56be3cfff6fe".to_string();
        webapp_tabs.insert(tab, app_id.clone());

        let mut sent: Vec<(TabId, Option<String>)> = Vec::new();
        let adopt = apply_favicon_update(
            tab,
            "dispatch-page",
            b"spinner-frame-1".to_vec(),
            &mut cache,
            &mut page_icons,
            &webapp_tabs,
            &mut webapp_favicons,
            |t, icon| sent.push((t, icon)),
        );
        assert_eq!(adopt.as_deref(), Some(app_id.as_str()));
        assert_eq!(sent.len(), 1);
        let path1 = sent[0].1.clone().expect("web app tab must call set_icon");
        assert_eq!(page_icons.get(&tab), Some(&path1));
        assert!(std::path::Path::new(&path1).exists());

        // Switching to a second dynamic frame updates the tab icon to a new path.
        let _ = apply_favicon_update(
            tab,
            "dispatch-page",
            b"spinner-frame-2".to_vec(),
            &mut cache,
            &mut page_icons,
            &webapp_tabs,
            &mut webapp_favicons,
            |t, icon| sent.push((t, icon)),
        );
        let path2 = sent[1].1.clone().expect("second frame calls set_icon");
        assert_ne!(path1, path2);
        assert_eq!(page_icons.get(&tab), Some(&path2));

        // Returning to idle icon reuses cached path and calls set_icon.
        let _ = apply_favicon_update(
            tab,
            "dispatch-page",
            b"spinner-frame-1".to_vec(),
            &mut cache,
            &mut page_icons,
            &webapp_tabs,
            &mut webapp_favicons,
            |t, icon| sent.push((t, icon)),
        );
        assert_eq!(sent[2].1.as_deref(), Some(path1.as_str()));

        // Empty PNG clears the per-tab override so the shell falls back to the app icon.
        let adopt_clear = apply_favicon_update(
            tab,
            "dispatch-page",
            Vec::new(),
            &mut cache,
            &mut page_icons,
            &webapp_tabs,
            &mut webapp_favicons,
            |t, icon| sent.push((t, icon)),
        );
        assert_eq!(adopt_clear, None);
        assert_eq!(sent[3], (tab, None));
        assert!(!page_icons.contains_key(&tab));

        cache.clear();
    }

    #[test]
    fn write_atomic_persists_bytes_without_leaving_temp_files() {
        let dir = temp_cache_dir("atomic");
        let mut cache = FaviconCache::with_dir(dir.clone(), 8);
        let payload = b"\x89PNG\r\n\x1a\nfake-atomic-payload";
        let path = cache.write("page-atomic", payload).expect("written");
        assert_eq!(std::fs::read(&path).unwrap(), payload);

        let names: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names.len(), 1, "expected only final PNG file, got {names:?}");
        assert!(!names[0].ends_with(".tmp"));

        cache.clear();
    }

    #[test]
    fn coalesce_favicons_keeps_latest_per_tab() {
        let icons = vec![
            FaviconIpc { tab_id: TabId(1), png: vec![1] },
            FaviconIpc { tab_id: TabId(2), png: vec![20] },
            FaviconIpc { tab_id: TabId(1), png: vec![2] },
            FaviconIpc { tab_id: TabId(1), png: vec![3] },
        ];
        let out = coalesce_favicons(icons);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].tab_id, TabId(2));
        assert_eq!(out[0].png, vec![20]);
        assert_eq!(out[1].tab_id, TabId(1));
        assert_eq!(out[1].png, vec![3]);
    }
}

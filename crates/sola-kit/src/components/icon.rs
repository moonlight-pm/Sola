//! Icon — resolves a name like `"lucide/settings"`, `"simpleicons/firefox"`,
//! or a filesystem path to a PNG to an iced widget.
//!
//! # Ref forms
//!
//! | Form | Example | Rendering |
//! |---|---|---|
//! | Pack SVG | `lucide/menu` | Theme-tinted stroke SVG via `sola-assets` |
//! | Pack raster | `apps/orca-ide` (`.png` under the pack) | Full-color bitmap, untinted |
//! | Absolute path | `/home/…/orca-ide.png` | Full-color bitmap, untinted |
//! | Home path | `~/.local/share/sola/icons/orca-ide.png` | Full-color bitmap, untinted |
//!
//! Pack SVGs resolve from `/opt/sola/share/icons/<pack>/<name>.svg`.
//! Raster pack names try `.png` / `.jpg` / `.webp` / `.gif` in the same
//! directory. Path refs are only used when the file exists.
//!
//! Raster icons are decoded and cached in a bounded LRU table of
//! `image::Handle::from_rgba` handles (validated against file length, mtime,
//! and inode). Because `iced_wgpu` loads `Handle::Rgba` synchronously and
//! uploads small bitmaps into the shared GPU atlas in the same render pass,
//! animated favicons and newly appearing icons render immediately with zero
//! blank-frame flicker and zero repeated disk/decode churn. Oversized files
//! fall back to `image::Handle::from_path`.
//!
//! For repeatedly-rendered **SVG** icons, build the handle once with
//! [`icon_handle`] and render it with [`icon_svg`] / [`icon_svg_colored`].
//!
//! First consumers: sola-shell menubar system-menu button, launcher rows,
//! tab bar favicons, switcher cards.

use std::collections::{HashMap, VecDeque};
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::SystemTime;

use iced::widget::{image, svg};
use iced::{ContentFit, Element, Length};

/// Maximum number of decoded raster icons retained in the process-wide LRU.
const RASTER_CACHE_CAP: usize = 256;
/// Maximum file size eligible for synchronous RGBA decode; larger files fall
/// back to `Handle::from_path` so we never block the UI thread on big images.
const MAX_RASTER_FILE_BYTES: u64 = 512 * 1024;
/// Maximum encoded dimensions we will decode synchronously (guards against
/// highly compressed image bombs).
const MAX_RASTER_DECODE_DIM: u32 = 1024;
/// Icons larger than this are thumbnailed down so every cached `Handle::Rgba`
/// stays well under `iced_wgpu`'s 2 MiB sync threshold and 512² shared atlas.
const MAX_RASTER_CACHED_DIM: u32 = 128;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    len: u64,
    modified: Option<SystemTime>,
    #[cfg(unix)]
    ino: u64,
}

impl FileStamp {
    fn from_meta(meta: &std::fs::Metadata) -> Self {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Self {
            len: meta.len(),
            modified: meta.modified().ok(),
            #[cfg(unix)]
            ino: meta.ino(),
        }
    }
}

struct CachedIcon {
    stamp: FileStamp,
    handle: image::Handle,
}

/// Bounded LRU cache mapping raster icon paths to decoded `Handle::Rgba`s.
struct RasterIconCache {
    capacity: usize,
    entries: HashMap<PathBuf, CachedIcon>,
    /// Oldest entry at the front, most recently used at the back.
    order: VecDeque<PathBuf>,
}

impl RasterIconCache {
    fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            entries: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    fn get(&mut self, path: &Path, stamp: FileStamp) -> Option<image::Handle> {
        let hit = self
            .entries
            .get(path)
            .filter(|entry| entry.stamp == stamp)
            .map(|entry| entry.handle.clone());
        if let Some(handle) = hit {
            self.touch(path);
            return Some(handle);
        }
        // Stale entry (file replaced/modified in place): drop it before re-decoding.
        self.remove(path);
        None
    }

    fn insert(&mut self, path: PathBuf, stamp: FileStamp, handle: image::Handle) {
        self.entries
            .insert(path.clone(), CachedIcon { stamp, handle });
        self.touch(&path);
        while self.entries.len() > self.capacity {
            if let Some(evicted) = self.order.pop_front() {
                self.entries.remove(&evicted);
            }
        }
    }

    fn remove(&mut self, path: &Path) {
        if self.entries.remove(path).is_some() {
            if let Some(pos) = self.order.iter().position(|p| p == path) {
                self.order.remove(pos);
            }
        }
    }

    fn touch(&mut self, path: &Path) {
        if self.order.back().is_some_and(|p| p == path) {
            return;
        }
        if let Some(pos) = self.order.iter().position(|p| p == path) {
            self.order.remove(pos);
        }
        self.order.push_back(path.to_path_buf());
    }
}

fn raster_cache() -> &'static Mutex<RasterIconCache> {
    static CACHE: OnceLock<Mutex<RasterIconCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(RasterIconCache::new(RASTER_CACHE_CAP)))
}

fn decode_rgba_handle(path: &Path) -> Option<image::Handle> {
    let bytes = std::fs::read(path).ok()?;
    if bytes.is_empty() || bytes.len() as u64 > MAX_RASTER_FILE_BYTES {
        return None;
    }
    let reader = ::image::ImageReader::new(Cursor::new(&bytes))
        .with_guessed_format()
        .ok()?;
    let (w, h) = reader.into_dimensions().ok()?;
    if w == 0 || h == 0 || w > MAX_RASTER_DECODE_DIM || h > MAX_RASTER_DECODE_DIM {
        return None;
    }
    let img = ::image::ImageReader::new(Cursor::new(&bytes))
        .with_guessed_format()
        .ok()?
        .decode()
        .ok()?;
    let img = if img.width() > MAX_RASTER_CACHED_DIM || img.height() > MAX_RASTER_CACHED_DIM {
        img.thumbnail(MAX_RASTER_CACHED_DIM, MAX_RASTER_CACHED_DIM)
    } else {
        img
    };
    let rgba = img.to_rgba8();
    let (w, h) = rgba.dimensions();
    Some(image::Handle::from_rgba(w, h, rgba.into_raw()))
}

fn raster_handle_in(cache: &Mutex<RasterIconCache>, path: &Path) -> image::Handle {
    let Ok(meta) = std::fs::metadata(path) else {
        if let Ok(mut g) = cache.lock() {
            g.remove(path);
        }
        return image::Handle::from_path(path.to_path_buf());
    };
    let stamp = FileStamp::from_meta(&meta);
    if let Ok(mut g) = cache.lock() {
        if let Some(handle) = g.get(path, stamp) {
            return handle;
        }
    }
    if meta.len() == 0 || meta.len() > MAX_RASTER_FILE_BYTES {
        if let Ok(mut g) = cache.lock() {
            g.remove(path);
        }
        return image::Handle::from_path(path.to_path_buf());
    }
    match decode_rgba_handle(path) {
        Some(handle) => {
            if let Ok(mut g) = cache.lock() {
                g.insert(path.to_path_buf(), stamp, handle.clone());
            }
            handle
        }
        None => image::Handle::from_path(path.to_path_buf()),
    }
}

/// Resolve a raster icon file path to a cached synchronous `Handle::Rgba`
/// (falling back to `Handle::Path` if oversized or unreadable).
pub fn raster_icon_handle(path: &Path) -> image::Handle {
    raster_handle_in(raster_cache(), path)
}

/// Build the `svg::Handle` for a named **pack SVG** once, so a caller can
/// stash it in its state and avoid re-reading from disk every frame.
/// `name` has the form `"<pack>/<icon>"` (e.g. `"lucide/menu"`). A
/// missing icon yields a zero-byte handle (renders as an empty box).
///
/// Path / raster refs are not handled here — use [`icon`].
pub fn icon_handle(name: &str) -> svg::Handle {
    svg::Handle::from_memory(sola_assets::icons::read_svg(name).unwrap_or_default())
}

/// Render a stored [`icon_handle`] tinted with the active theme's
/// foreground text color, sized to `size × size` logical pixels.
pub fn icon_svg<'a, Msg: 'a>(handle: svg::Handle, size: u16) -> Element<'a, Msg> {
    svg(handle)
        .width(Length::Fixed(size as f32))
        .height(Length::Fixed(size as f32))
        .style(|theme: &iced::Theme, _status| svg::Style {
            color: Some(theme.extended_palette().background.base.text),
        })
        .into()
}

/// Render a stored [`icon_handle`] with an explicit `color` override
/// instead of the theme's default foreground.
pub fn icon_svg_colored<'a, Msg: 'a>(
    handle: svg::Handle,
    size: u16,
    color: iced::Color,
) -> Element<'a, Msg> {
    svg(handle)
        .width(Length::Fixed(size as f32))
        .height(Length::Fixed(size as f32))
        .style(move |_theme: &iced::Theme, _status| svg::Style { color: Some(color) })
        .into()
}

/// Full-color raster icon (PNG/JPEG/…). No theme tint — app faces keep
/// their official colors. Decoded & cached as `Handle::Rgba` so `iced_wgpu`
/// uploads it synchronously in the same render pass without blank-frame flicker.
fn icon_raster<'a, Msg: 'a>(path: PathBuf, size: u16) -> Element<'a, Msg> {
    image(raster_icon_handle(&path))
        .width(Length::Fixed(size as f32))
        .height(Length::Fixed(size as f32))
        .content_fit(ContentFit::Contain)
        .into()
}

/// Convenience: resolve `name` and render it.
///
/// - Pack SVGs are tinted with the active theme's foreground.
/// - Pack rasters and filesystem paths render full-color (untinted).
///
/// Reads from disk on every call for SVG bytes; raster paths use the bounded
/// synchronous RGBA icon cache. For repeatedly-rendered pack SVGs, prefer
/// [`icon_handle`] + [`icon_svg`].
pub fn icon<'a, Msg: 'a>(name: &str, size: u16) -> Element<'a, Msg> {
    // Prefer SVG packs when both a stroke SVG and a raster exist under
    // the same pack/name (lucide etc.). Path refs and pack-only PNGs
    // fall through to raster.
    if sola_assets::icons::read_svg(name).is_some() {
        return icon_svg(icon_handle(name), size);
    }
    if let Some(path) = sola_assets::icons::raster_path(name) {
        return icon_raster(path, size);
    }
    // Missing: empty SVG box (same as historical missing lucide name).
    icon_svg(icon_handle(name), size)
}

/// Like [`icon`] but with an explicit `color` override for **SVG** pack
/// icons. Raster / path icons ignore `color` and render full-color — app
/// faces are not recolored. Use this when the target color is known at
/// call-site (e.g. the system-menu button's `text-secondary` tint).
pub fn icon_colored<'a, Msg: 'a>(name: &str, size: u16, color: iced::Color) -> Element<'a, Msg> {
    if sola_assets::icons::read_svg(name).is_some() {
        return icon_svg_colored(icon_handle(name), size, color);
    }
    if let Some(path) = sola_assets::icons::raster_path(name) {
        return icon_raster(path, size);
    }
    icon_svg_colored(icon_handle(name), size, color)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn temp_dir(tag: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "sola-kit-icon-test-{}-{}-{n}",
            std::process::id(),
            tag
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_png(path: &Path, w: u32, h: u32, rgba: [u8; 4]) {
        let img = ::image::RgbaImage::from_pixel(w, h, ::image::Rgba(rgba));
        let mut buf = Cursor::new(Vec::new());
        ::image::DynamicImage::ImageRgba8(img)
            .write_to(&mut buf, ::image::ImageFormat::Png)
            .unwrap();
        std::fs::write(path, buf.into_inner()).unwrap();
    }

    #[test]
    fn rgba_cache_hits_reuse_handle_id_and_pixels() {
        let dir = temp_dir("hit");
        let path = dir.join("frame-0.png");
        write_png(&path, 16, 16, [10, 200, 30, 255]);

        let cache = Mutex::new(RasterIconCache::new(8));
        let h1 = raster_handle_in(&cache, &path);
        let h2 = raster_handle_in(&cache, &path);

        assert_eq!(h1.id(), h2.id(), "cache hit must preserve iced image::Id");
        match h1 {
            image::Handle::Rgba {
                width,
                height,
                pixels,
                ..
            } => {
                assert_eq!((width, height), (16, 16));
                assert_eq!(&pixels[..4], &[10, 200, 30, 255]);
            }
            other => panic!("expected Handle::Rgba, got {other:?}"),
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rgba_cache_evicts_lru_entry_past_capacity() {
        let dir = temp_dir("lru");
        let p1 = dir.join("f1.png");
        let p2 = dir.join("f2.png");
        let p3 = dir.join("f3.png");
        write_png(&p1, 8, 8, [1, 0, 0, 255]);
        write_png(&p2, 8, 8, [2, 0, 0, 255]);
        write_png(&p3, 8, 8, [3, 0, 0, 255]);

        let cache = Mutex::new(RasterIconCache::new(2));
        let id1 = raster_handle_in(&cache, &p1).id();
        let id2 = raster_handle_in(&cache, &p2).id();
        // Touch p1 so p2 becomes least recently used.
        assert_eq!(raster_handle_in(&cache, &p1).id(), id1);

        // Inserting p3 evicts p2 while keeping p1.
        let id3 = raster_handle_in(&cache, &p3).id();
        assert_eq!(raster_handle_in(&cache, &p1).id(), id1, "MRU entry stays cached");
        assert_eq!(raster_handle_in(&cache, &p3).id(), id3);

        // p2 was evicted, so loading it again decodes a fresh Handle::Rgba with a new Id.
        let id2_reloaded = raster_handle_in(&cache, &p2).id();
        assert_ne!(id2_reloaded, id2, "evicted entry must re-decode on next miss");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rgba_cache_invalidates_when_static_icon_file_is_replaced() {
        let dir = temp_dir("replace");
        let path = dir.join("web-app.png");
        write_png(&path, 8, 8, [255, 0, 0, 255]);

        let cache = Mutex::new(RasterIconCache::new(8));
        let h1 = raster_handle_in(&cache, &path);

        // Replace via atomic rename (new inode, different pixels).
        let tmp = dir.join(".web-app.tmp");
        write_png(&tmp, 12, 12, [0, 0, 255, 255]);
        std::fs::rename(&tmp, &path).unwrap();

        let h2 = raster_handle_in(&cache, &path);
        assert_ne!(h1.id(), h2.id(), "replaced file must invalidate cached handle");
        match h2 {
            image::Handle::Rgba {
                width,
                height,
                pixels,
                ..
            } => {
                assert_eq!((width, height), (12, 12));
                assert_eq!(&pixels[..4], &[0, 0, 255, 255]);
            }
            other => panic!("expected Handle::Rgba, got {other:?}"),
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rgba_cache_thumbnails_large_icons_and_falls_back_for_huge_files() {
        let dir = temp_dir("bounds");
        let large_icon = dir.join("large-256.png");
        write_png(&large_icon, 256, 256, [40, 80, 120, 255]);

        let cache = Mutex::new(RasterIconCache::new(8));
        match raster_handle_in(&cache, &large_icon) {
            image::Handle::Rgba { width, height, .. } => {
                assert!(
                    width <= MAX_RASTER_CACHED_DIM && height <= MAX_RASTER_CACHED_DIM,
                    "expected thumbnailed <= {MAX_RASTER_CACHED_DIM}, got {width}x{height}"
                );
            }
            other => panic!("expected thumbnailed Handle::Rgba, got {other:?}"),
        }

        // Dimensions above MAX_RASTER_DECODE_DIM fall back to Handle::Path.
        let huge_dim = dir.join("huge-dim.png");
        write_png(&huge_dim, 1200, 1200, [1, 2, 3, 255]);
        assert!(
            matches!(raster_handle_in(&cache, &huge_dim), image::Handle::Path(..)),
            "oversized dimensions must fall back to Handle::Path"
        );

        // Files larger than MAX_RASTER_FILE_BYTES fall back to Handle::Path.
        let huge_file = dir.join("huge-file.png");
        std::fs::write(&huge_file, vec![0u8; (MAX_RASTER_FILE_BYTES + 1) as usize]).unwrap();
        assert!(
            matches!(raster_handle_in(&cache, &huge_file), image::Handle::Path(..)),
            "oversized file must fall back to Handle::Path"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}

//! Pure-Rust PDF rendering worker powered by `hayro`.
//!
//! A single background thread owns the parsed `Pdf` and its `RenderCache<'_>`
//! (reusing decoded fonts, glyphs, and images across pages) and fulfills
//! on-demand render requests via `tokio::sync::oneshot` channels so the UI
//! never polls or stalls.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread::JoinHandle;

use anyhow::{Context, Result, bail};
use hayro::hayro_interpret::InterpreterSettings;
use hayro::hayro_syntax::{LoadPdfError, Pdf};
use hayro::vello_cpu::color::palette::css::WHITE;
use hayro::vello_cpu::peniko::ImageAlphaType;
use hayro::{PixmapSettings, RenderCache, RenderSettings};
use tokio::sync::oneshot;

/// Cap rendered page bitmaps so giant posters cannot overflow `u16` or blow up RAM.
const MAX_RENDER_SIDE: f32 = 2400.0;
/// Base logical pixel scale from PDF points (72 pt/in → 90 px/in, ~765 px wide for US Letter).
pub const BASE_PT_SCALE: f32 = 1.25;
/// Supersampling factor for crisp HiDPI text.
const RENDER_SUPERSAMPLE: f32 = 2.0;

#[derive(Debug, Clone)]
pub struct RenderedPage {
    pub page_index: usize,
    pub generation: u64,
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

struct RenderJob {
    page_index: usize,
    zoom: f32,
    generation: u64,
    reply: oneshot::Sender<RenderedPage>,
}

pub struct PdfSession {
    page_sizes: Vec<(f32, f32)>,
    generation: Arc<AtomicU64>,
    tx: Option<mpsc::Sender<RenderJob>>,
    worker: Option<JoinHandle<()>>,
}

impl PdfSession {
    /// Open and validate a PDF file on disk, spawning its background render worker.
    pub fn open_path(path: &Path) -> Result<Self> {
        let bytes = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
        Self::open_bytes(bytes)
    }

    /// Open and validate a PDF from bytes in memory.
    pub fn open_bytes(bytes: Vec<u8>) -> Result<Self> {
        let data = Arc::new(bytes);
        let pdf = Pdf::new(Arc::clone(&data)).map_err(|err| match err {
            LoadPdfError::Decryption(_) => {
                anyhow::anyhow!("This PDF is password-protected and cannot be viewed in-app.")
            }
            LoadPdfError::Invalid => {
                anyhow::anyhow!("This file could not be opened as a valid PDF.")
            }
        })?;
        let page_sizes: Vec<(f32, f32)> = pdf
            .pages()
            .iter()
            .map(|p| {
                let (w, h) = p.render_dimensions();
                (w.max(1.0), h.max(1.0))
            })
            .collect();
        if page_sizes.is_empty() {
            bail!("This PDF has no pages.");
        }
        drop(pdf);

        let generation = Arc::new(AtomicU64::new(1));
        let (tx, rx) = mpsc::channel::<RenderJob>();
        let gen_w = Arc::clone(&generation);
        let worker = std::thread::Builder::new()
            .name("sola-signal-pdf".into())
            .spawn(move || worker_loop(data, rx, gen_w))
            .context("spawning PDF render thread")?;

        Ok(Self { page_sizes, generation, tx: Some(tx), worker: Some(worker) })
    }

    pub fn page_sizes(&self) -> &[(f32, f32)] {
        &self.page_sizes
    }

    pub fn current_generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    /// Invalidate any pending render jobs (e.g. after zoom changes) and return the new generation.
    pub fn bump_generation(&self) -> u64 {
        self.generation.fetch_add(1, Ordering::AcqRel) + 1
    }

    /// Queue a background render of `page_index` at `zoom`, returning a oneshot receiver.
    pub fn request_page(&self, page_index: usize, zoom: f32, generation: u64) -> Option<oneshot::Receiver<RenderedPage>> {
        let tx = self.tx.as_ref()?;
        let (reply, rx) = oneshot::channel();
        tx.send(RenderJob { page_index, zoom, generation, reply }).ok()?;
        Some(rx)
    }
}

impl Drop for PdfSession {
    fn drop(&mut self) {
        self.generation.fetch_add(1, Ordering::AcqRel);
        self.tx.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

/// Logical display size in UI pixels for a PDF page of `(pt_w, pt_h)` at `zoom`.
pub fn page_display_size((pt_w, pt_h): (f32, f32), zoom: f32) -> (f32, f32) {
    let scale = BASE_PT_SCALE * zoom.clamp(0.25, 4.0);
    ((pt_w * scale).max(40.0), (pt_h * scale).max(40.0))
}

fn compute_render_scale((pt_w, pt_h): (f32, f32), zoom: f32) -> f32 {
    let desired = BASE_PT_SCALE * zoom.clamp(0.25, 4.0) * RENDER_SUPERSAMPLE;
    let longest = pt_w.max(pt_h).max(1.0);
    let max_scale = MAX_RENDER_SIDE / longest;
    desired.min(max_scale).max(1.0 / longest)
}

fn worker_loop(data: Arc<Vec<u8>>, rx: mpsc::Receiver<RenderJob>, generation: Arc<AtomicU64>) {
    let Ok(pdf) = Pdf::new(data) else {
        return;
    };
    let cache = RenderCache::new();
    let interp = InterpreterSettings::default();
    let render_settings = RenderSettings::default();

    while let Ok(job) = rx.recv() {
        if job.generation < generation.load(Ordering::Acquire) || job.reply.is_closed() {
            continue;
        }
        let Some(page) = pdf.pages().get(job.page_index) else {
            continue;
        };
        let dims = page.render_dimensions();
        let scale = compute_render_scale(dims, job.zoom);
        let pixmap = hayro::render(
            page,
            &cache,
            &interp,
            &render_settings,
            &PixmapSettings { x_scale: scale, y_scale: scale, bg_color: WHITE },
        );
        let width = pixmap.width() as u32;
        let height = pixmap.height() as u32;
        if width == 0 || height == 0 {
            continue;
        }
        let rgba = pixmap.take_rgba8(ImageAlphaType::Alpha);
        let _ = job.reply.send(RenderedPage {
            page_index: job.page_index,
            generation: job.generation,
            width,
            height,
            rgba,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a minimal valid 1-page PDF with a filled dark rectangle on white paper.
    fn minimal_pdf() -> Vec<u8> {
        let mut pdf = Vec::new();
        let mut offsets = Vec::new();
        pdf.extend_from_slice(b"%PDF-1.4\n");

        let objects: [&[u8]; 5] = [
            b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n",
            b"2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n",
            b"3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 300] /Contents 4 0 R /Resources << >> >>\nendobj\n",
            b"4 0 obj\n<< /Length 36 >>\nstream\n0.1 0.2 0.3 rg 20 20 160 260 re f\nendstream\nendobj\n",
            b"5 0 obj\n<< /Producer (sola-signal-test) >>\nendobj\n",
        ];

        for obj in objects {
            offsets.push(pdf.len());
            pdf.extend_from_slice(obj);
        }

        let xref_pos = pdf.len();
        pdf.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", offsets.len() + 1).as_bytes());
        for off in offsets {
            pdf.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
        }
        pdf.extend_from_slice(
            format!("trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref_pos}\n%%EOF\n", objects.len() + 1)
                .as_bytes(),
        );
        pdf
    }

    #[test]
    fn renders_valid_pdf_page_to_rgba() {
        let session = PdfSession::open_bytes(minimal_pdf()).expect("opens minimal PDF");
        assert_eq!(session.page_sizes(), &[(200.0, 300.0)]);
        let generation = session.current_generation();
        let rx = session.request_page(0, 1.0, generation).expect("queued");
        let rendered = rx.blocking_recv().expect("rendered");
        assert_eq!(rendered.page_index, 0);
        assert_eq!(rendered.generation, generation);
        assert_eq!(rendered.rgba.len(), (rendered.width * rendered.height * 4) as usize);
        assert!(rendered.width >= 400 && rendered.height >= 600);

        // Corner pixel is white paper; center pixel is the drawn dark rectangle.
        assert_eq!(&rendered.rgba[0..4], &[255, 255, 255, 255]);
        let cx = rendered.width / 2;
        let cy = rendered.height / 2;
        let idx = ((cy * rendered.width + cx) * 4) as usize;
        assert!(rendered.rgba[idx] < 60, "expected dark rect R, got {}", rendered.rgba[idx]);
        assert!(rendered.rgba[idx + 2] > rendered.rgba[idx], "expected blue tint");
    }

    #[test]
    fn rejects_invalid_pdf_gracefully() {
        let err = PdfSession::open_bytes(b"not a pdf at all".to_vec()).err().expect("must fail");
        assert!(err.to_string().contains("valid PDF"), "unexpected error: {err}");
    }

    #[test]
    fn clamps_giant_poster_render_scale() {
        let scale = compute_render_scale((10_000.0, 10_000.0), 2.0);
        assert!((10_000.0 * scale) <= MAX_RENDER_SIDE + 1.0);
    }
}

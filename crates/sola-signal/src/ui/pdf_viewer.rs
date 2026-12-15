//! In-app PDF viewer overlay: continuous vertical scroll, lazy background page
//! rasterization via `hayro`, bounded LRU page cache, page stepping, and zoom.

use std::collections::{HashSet, VecDeque};
use std::path::PathBuf;

use iced::widget::scrollable::{AbsoluteOffset, Direction, Viewport};
use iced::widget::{Id as WidgetId, Space, button, column, container, image, opaque, row, text};
use iced::{Alignment, Color, ContentFit, Element, Length, Padding, Task};
use sola_kit::components::scroll;
use sola_kit::components::style::{BAR_H, PAD_CONTROL_SM, SPACE_LG, SPACE_MD, SPACE_SM};
use sola_kit::fonts;

use super::{App, Msg, style};
use crate::media::pdf::{PdfSession, page_display_size};
use crate::media::{MediaKind, MediaSource};

const PAGE_GAP: f32 = 16.0;
const CANVAS_PAD: f32 = 24.0;
const MAX_CACHED_PAGES: usize = 12;
const ZOOM_STEPS: &[f32] = &[0.5, 0.75, 1.0, 1.25, 1.5, 2.0];

pub fn pdf_scroll_id() -> WidgetId {
    WidgetId::new("signal-pdf-scroll")
}

pub struct PdfViewer {
    pub request_id: u64,
    pub source: MediaSource,
    pub state: PdfState,
    pub saved: bool,
}

pub enum PdfState {
    Loading { remote: bool },
    Ready(PdfDocState),
    Failed { message: String, is_html: bool },
}

pub struct PdfDocState {
    pub session: PdfSession,
    pub page_sizes: Vec<(f32, f32)>,
    pub current_page: usize,
    pub zoom: f32,
    pub generation: u64,
    pub cache: PdfPageCache,
    pub in_flight: HashSet<(usize, u64)>,
    pub scroll_y: f32,
    pub viewport_h: f32,
}

impl PdfViewer {
    pub fn loading_local(request_id: u64, path: PathBuf, name: Option<String>) -> Self {
        Self {
            request_id,
            source: MediaSource::Local { path, name },
            state: PdfState::Loading { remote: false },
            saved: false,
        }
    }

    pub fn loading_remote(request_id: u64, url: String, name: String) -> Self {
        Self {
            request_id,
            source: MediaSource::Remote { url, name, path: None },
            state: PdfState::Loading { remote: true },
            saved: false,
        }
    }

    pub fn suggested_name(&self) -> String {
        self.source.suggested_save_name(MediaKind::Pdf)
    }
}

impl PdfDocState {
    pub fn new(session: PdfSession) -> Self {
        let page_sizes = session.page_sizes().to_vec();
        let generation = session.current_generation();
        Self {
            session,
            page_sizes,
            current_page: 0,
            zoom: 1.0,
            generation,
            cache: PdfPageCache::new(MAX_CACHED_PAGES),
            in_flight: HashSet::new(),
            scroll_y: 0.0,
            viewport_h: 900.0,
        }
    }

    pub fn page_count(&self) -> usize {
        self.page_sizes.len()
    }

    pub fn zoom_percent(&self) -> u32 {
        (self.zoom * 100.0).round() as u32
    }

    pub fn can_zoom_out(&self) -> bool {
        self.zoom > ZOOM_STEPS[0] + 0.01
    }

    pub fn can_zoom_in(&self) -> bool {
        self.zoom < ZOOM_STEPS[ZOOM_STEPS.len() - 1] - 0.01
    }

    /// Y offset of the top of each page inside the scrollable column.
    pub fn page_y(&self, page_index: usize) -> f32 {
        let mut y = CANVAS_PAD;
        for &(w, h) in self.page_sizes.iter().take(page_index) {
            let (_, dh) = page_display_size((w, h), self.zoom);
            y += dh + PAGE_GAP;
        }
        y
    }

    /// Update viewport scroll metrics and return any newly needed page render tasks.
    pub fn on_scroll(&mut self, request_id: u64, viewport: Viewport) -> Task<Msg> {
        self.scroll_y = viewport.absolute_offset().y.max(0.0);
        let h = viewport.bounds().height;
        if h > 0.0 {
            self.viewport_h = h;
        }
        let (current, first, last) = visible_page_range(&self.page_sizes, self.zoom, self.scroll_y, self.viewport_h);
        self.current_page = current;
        self.schedule_range(request_id, first, last)
    }

    /// Queue renders for the pages currently in view (with ±1 page prefetch).
    pub fn schedule_visible(&mut self, request_id: u64) -> Task<Msg> {
        let (_, first, last) = visible_page_range(&self.page_sizes, self.zoom, self.scroll_y, self.viewport_h);
        self.schedule_range(request_id, first, last)
    }

    /// Jump to `target_page`, updating scroll offset and scheduling nearby renders.
    pub fn jump_to(&mut self, request_id: u64, target_page: usize) -> Task<Msg> {
        if self.page_sizes.is_empty() {
            return Task::none();
        }
        let page = target_page.min(self.page_sizes.len() - 1);
        self.current_page = page;
        let y = (self.page_y(page) - CANVAS_PAD).max(0.0);
        self.scroll_y = y;
        let scroll_task = iced::widget::operation::scroll_to(pdf_scroll_id(), AbsoluteOffset { x: 0.0, y });
        let render_task = self.schedule_visible(request_id);
        Task::batch([scroll_task, render_task])
    }

    /// Step zoom level (`-1` out, `+1` in, or reset to `1.0`), preserving approximate page position.
    pub fn set_zoom(&mut self, request_id: u64, new_zoom: f32) -> Task<Msg> {
        let clamped = new_zoom.clamp(ZOOM_STEPS[0], ZOOM_STEPS[ZOOM_STEPS.len() - 1]);
        if (clamped - self.zoom).abs() < 0.005 {
            return Task::none();
        }
        let anchor_page = self.current_page;
        self.zoom = clamped;
        self.generation = self.session.bump_generation();
        self.in_flight.clear();
        self.jump_to(request_id, anchor_page)
    }

    pub fn step_zoom(&mut self, request_id: u64, delta: isize) -> Task<Msg> {
        let next = next_zoom_step(self.zoom, delta);
        self.set_zoom(request_id, next)
    }

    fn schedule_range(&mut self, request_id: u64, first: usize, last: usize) -> Task<Msg> {
        if self.page_sizes.is_empty() {
            return Task::none();
        }
        let prefetch_start = first.saturating_sub(1);
        let prefetch_end = (last + 1).min(self.page_sizes.len() - 1);
        let generation = self.generation;
        let zoom = self.zoom;

        // Render visible pages first, then prefetch neighbors.
        let mut order: Vec<usize> = (first..=last.min(self.page_sizes.len() - 1)).collect();
        if prefetch_start < first {
            order.push(prefetch_start);
        }
        if prefetch_end > last {
            order.push(prefetch_end);
        }

        let mut tasks = Vec::new();
        for page_index in order {
            if self.cache.has_fresh(page_index, generation) || self.in_flight.contains(&(page_index, generation)) {
                continue;
            }
            if let Some(rx) = self.session.request_page(page_index, zoom, generation) {
                self.in_flight.insert((page_index, generation));
                tasks.push(Task::perform(
                    async move {
                        let rendered = rx.await.ok()?;
                        let handle = image::Handle::from_rgba(rendered.width, rendered.height, rendered.rgba);
                        Some((rendered.page_index, rendered.generation, handle))
                    },
                    move |done| Msg::PdfPageReady { request_id, rendered: done },
                ));
            }
        }
        Task::batch(tasks)
    }
}

/// Bounded LRU cache of rendered PDF page bitmaps. Keeps stale-zoom bitmaps as
/// temporary visual fallbacks while a new zoom level rasterizes so zooming never
/// flashes blank white pages.
pub struct PdfPageCache {
    capacity: usize,
    entries: VecDeque<CacheEntry>,
}

struct CacheEntry {
    page_index: usize,
    generation: u64,
    handle: image::Handle,
}

impl PdfPageCache {
    pub fn new(capacity: usize) -> Self {
        Self { capacity: capacity.max(1), entries: VecDeque::new() }
    }

    pub fn has_fresh(&self, page_index: usize, generation: u64) -> bool {
        self.entries.iter().any(|e| e.page_index == page_index && e.generation == generation)
    }

    pub fn get(&self, page_index: usize) -> Option<&image::Handle> {
        // Entries are pushed to the back on insert/update, so search from the back for the newest generation.
        self.entries
            .iter()
            .rev()
            .find(|e| e.page_index == page_index)
            .map(|e| &e.handle)
    }

    pub fn insert(&mut self, page_index: usize, generation: u64, handle: image::Handle) {
        self.entries.retain(|e| e.page_index != page_index);
        self.entries.push_back(CacheEntry { page_index, generation, handle });
        while self.entries.len() > self.capacity {
            self.entries.pop_front();
        }
    }
}

/// Compute `(current_page, first_visible_page, last_visible_page)` from scroll offset & viewport height.
pub fn visible_page_range(
    page_sizes: &[(f32, f32)],
    zoom: f32,
    scroll_y: f32,
    viewport_h: f32,
) -> (usize, usize, usize) {
    if page_sizes.is_empty() {
        return (0, 0, 0);
    }
    let top = scroll_y.max(0.0);
    let bottom = top + viewport_h.max(100.0);
    let focal = top + viewport_h.max(100.0) * 0.35;

    let mut y = CANVAS_PAD;
    let mut first = None;
    let mut last = 0usize;
    let mut current = 0usize;

    for (i, &(w, h)) in page_sizes.iter().enumerate() {
        let (_, dh) = page_display_size((w, h), zoom);
        let page_top = y;
        let page_bottom = y + dh;
        if page_bottom >= top && page_top <= bottom {
            first.get_or_insert(i);
            last = i;
        }
        if page_top <= focal {
            current = i;
        }
        y = page_bottom + PAGE_GAP;
    }

    let first = first.unwrap_or(current);
    let last = last.max(first);
    (current, first, last)
}

pub fn next_zoom_step(current: f32, delta: isize) -> f32 {
    if delta > 0 {
        ZOOM_STEPS
            .iter()
            .copied()
            .find(|&z| z > current + 0.01)
            .unwrap_or(ZOOM_STEPS[ZOOM_STEPS.len() - 1])
    } else if delta < 0 {
        ZOOM_STEPS
            .iter()
            .rev()
            .copied()
            .find(|&z| z < current - 0.01)
            .unwrap_or(ZOOM_STEPS[0])
    } else {
        1.0
    }
}

impl App {
    pub(super) fn view_pdf<'a>(&'a self, viewer: &'a PdfViewer) -> Element<'a, Msg> {
        let title = viewer.source.title("Document.pdf");
        let muted_fg = Color::from_rgba(1.0, 1.0, 1.0, 0.65);

        let mut left = row![text(title).size(14).font(fonts::ui_medium()).color(Color::WHITE)]
            .spacing(SPACE_MD)
            .align_y(Alignment::Center);

        if let PdfState::Ready(doc) = &viewer.state {
            left = left.push(
                text(format!("Page {} / {}", doc.current_page + 1, doc.page_count()))
                    .size(12)
                    .color(muted_fg),
            );
        }

        let bar_btn = |label: String, msg: Option<Msg>| {
            button(text(label).size(12).font(fonts::ui_medium()))
                .padding(PAD_CONTROL_SM)
                .style(style::lightbox_button)
                .on_press_maybe(msg)
        };

        let mut right = row![].spacing(SPACE_SM).align_y(Alignment::Center);
        if let PdfState::Ready(doc) = &viewer.state {
            if doc.page_count() > 1 {
                right = right
                    .push(bar_btn("Prev".into(), (doc.current_page > 0).then_some(Msg::PdfStepPage(-1))))
                    .push(bar_btn(
                        "Next".into(),
                        (doc.current_page + 1 < doc.page_count()).then_some(Msg::PdfStepPage(1)),
                    ));
            }
            right = right
                .push(bar_btn("−".into(), doc.can_zoom_out().then_some(Msg::PdfZoomStep(-1))))
                .push(bar_btn(format!("{}%", doc.zoom_percent()), Some(Msg::PdfZoomReset)))
                .push(bar_btn("+".into(), doc.can_zoom_in().then_some(Msg::PdfZoomStep(1))));
        }

        if let Some(url) = viewer.source.remote_url() {
            right = right.push(bar_btn("Open in Browser".into(), Some(Msg::OpenExternal(url.to_owned()))));
        } else if let Some(path) = viewer.source.local_path() {
            right = right.push(bar_btn(
                "Open Externally".into(),
                Some(Msg::OpenFile(path.to_string_lossy().into_owned())),
            ));
        }
        if viewer.source.local_path().is_some() {
            right = right.push(bar_btn(
                if viewer.saved { "Saved".into() } else { "Save As…".into() },
                Some(Msg::SaveViewed),
            ));
        }
        right = right.push(bar_btn("Close".into(), Some(Msg::CloseViewer)));

        let top_bar = container(
            row![left, Space::new().width(Length::Fill), right]
                .spacing(SPACE_MD)
                .align_y(Alignment::Center),
        )
        .width(Length::Fill)
        .height(BAR_H)
        .padding(Padding::from([0.0, SPACE_LG]))
        .center_y(BAR_H)
        .style(style::lightbox_bar);

        let hairline = container(Space::new().width(Length::Fill).height(1))
            .width(Length::Fill)
            .height(1)
            .style(style::lightbox_hairline);

        let body: Element<'a, Msg> = match &viewer.state {
            PdfState::Loading { remote } => {
                let status = if *remote { "Downloading PDF…" } else { "Opening PDF…" };
                let mut card = column![
                    text(status).size(15).font(fonts::ui_medium()).color(Color::WHITE),
                    text(title).size(13).color(muted_fg),
                ]
                .spacing(SPACE_SM)
                .align_x(Alignment::Center)
                .max_width(420);
                if let Some(url) = viewer.source.remote_url() {
                    card = card.push(
                        row![
                            bar_btn("Open in Browser".into(), Some(Msg::OpenExternal(url.to_owned()))),
                            bar_btn("Cancel".into(), Some(Msg::CloseViewer)),
                        ]
                        .spacing(SPACE_SM),
                    );
                }
                container(container(card).padding(SPACE_LG).style(style::lightbox_card))
                    .width(Length::Fill)
                    .height(Length::Fill)
                    .center_x(Length::Fill)
                    .center_y(Length::Fill)
                    .into()
            }
            PdfState::Failed { message, is_html } => {
                let heading = if *is_html { "Link points to a webpage" } else { "Could not open PDF in-app" };
                let mut actions = row![].spacing(SPACE_SM);
                if let Some(url) = viewer.source.remote_url() {
                    actions = actions.push(bar_btn("Open in Browser".into(), Some(Msg::OpenExternal(url.to_owned()))));
                } else if let Some(path) = viewer.source.local_path() {
                    actions = actions.push(bar_btn(
                        "Open Externally".into(),
                        Some(Msg::OpenFile(path.to_string_lossy().into_owned())),
                    ));
                }
                if viewer.source.local_path().is_some() {
                    actions = actions.push(bar_btn("Save As…".into(), Some(Msg::SaveViewed)));
                }
                actions = actions.push(bar_btn("Close".into(), Some(Msg::CloseViewer)));

                let card = column![
                    text(heading).size(15).font(fonts::ui_medium()).color(Color::WHITE),
                    text(message.as_str()).size(13).color(muted_fg).align_x(Alignment::Center),
                    actions,
                ]
                .spacing(SPACE_MD)
                .align_x(Alignment::Center)
                .max_width(440);

                container(container(card).padding(SPACE_LG).style(style::lightbox_card))
                    .width(Length::Fill)
                    .height(Length::Fill)
                    .center_x(Length::Fill)
                    .center_y(Length::Fill)
                    .into()
            }
            PdfState::Ready(doc) => {
                let mut pages = column![]
                    .spacing(PAGE_GAP)
                    .padding(Padding::from([CANVAS_PAD, SPACE_LG]))
                    .align_x(Alignment::Center)
                    .width(Length::Fill);

                for (i, &pt_size) in doc.page_sizes.iter().enumerate() {
                    let (w, h) = page_display_size(pt_size, doc.zoom);
                    let sheet: Element<'a, Msg> = match doc.cache.get(i) {
                        Some(handle) => container(
                            image(handle.clone())
                                .width(Length::Fixed(w))
                                .height(Length::Fixed(h))
                                .content_fit(ContentFit::Fill),
                        )
                        .style(style::pdf_page)
                        .into(),
                        None => container(text(format!("Page {}…", i + 1)).size(13))
                            .width(Length::Fixed(w))
                            .height(Length::Fixed(h))
                            .center_x(Length::Fixed(w))
                            .center_y(Length::Fixed(h))
                            .style(style::pdf_page)
                            .into(),
                    };
                    pages = pages.push(sheet);
                }

                scroll::scrollable(pages)
                    .id(pdf_scroll_id())
                    .direction(Direction::Both { vertical: scroll::bar(), horizontal: scroll::bar() })
                    .on_scroll(Msg::PdfScrolled)
                    .width(Length::Fill)
                    .height(Length::Fill)
                    .into()
            }
        };

        let overlay = container(column![top_bar, hairline, body])
            .width(Length::Fill)
            .height(Length::Fill)
            .style(style::lightbox_scrim);
        opaque(overlay)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lru_cache_evicts_oldest_and_updates_generation() {
        let mut cache = PdfPageCache::new(2);
        let dummy = || image::Handle::from_rgba(1, 1, vec![255, 255, 255, 255]);
        cache.insert(0, 1, dummy());
        cache.insert(1, 1, dummy());
        assert!(cache.has_fresh(0, 1));
        assert!(cache.has_fresh(1, 1));

        // Updating page 0 refreshes its recency and generation without evicting page 1.
        cache.insert(0, 2, dummy());
        assert!(cache.has_fresh(0, 2));
        assert!(!cache.has_fresh(0, 1));
        assert!(cache.get(1).is_some());

        // Inserting page 2 evicts page 1 (least recently used), keeping 0 and 2.
        cache.insert(2, 2, dummy());
        assert!(cache.get(1).is_none());
        assert!(cache.get(0).is_some());
        assert!(cache.get(2).is_some());
    }

    #[test]
    fn visible_range_tracks_scroll_position() {
        // 5 US Letter pages (612 x 792 pt -> 990 px tall at zoom 1.0).
        let pages = vec![(612.0, 792.0); 5];
        assert_eq!(visible_page_range(&pages, 1.0, 0.0, 800.0), (0, 0, 0));
        assert_eq!(visible_page_range(&pages, 1.0, 900.0, 800.0), (1, 0, 1));
        assert_eq!(visible_page_range(&pages, 1.0, 2100.0, 800.0), (2, 2, 2));
    }

    #[test]
    fn zoom_steps_bound_cleanly() {
        assert_eq!(next_zoom_step(1.0, 1), 1.25);
        assert_eq!(next_zoom_step(1.0, -1), 0.75);
        assert_eq!(next_zoom_step(2.0, 1), 2.0);
        assert_eq!(next_zoom_step(0.5, -1), 0.5);
        assert_eq!(next_zoom_step(1.5, 0), 1.0);
    }
}

//! In-app MP4 video player overlay: dark lightbox chrome, GPU-rendered YUV
//! surface, and a bottom transport bar (Play/Pause, seek, time, mute/volume).

use std::path::PathBuf;

use iced::widget::{Space, button, column, container, opaque, row, shader, slider, text};
use iced::{Alignment, Color, Element, Length, Padding};
use sola_kit::components::style::{BAR_H, PAD_CONTROL_SM, SPACE_LG, SPACE_MD, SPACE_SM};
use sola_kit::fonts;

use super::style::{self, MediaIcon};
use super::video_surface::VideoSurface;
use super::{App, Msg};
use crate::media::audio::PlayState;
use crate::media::video::{VideoPlayer, VideoSnapshot};
use crate::media::{MediaKind, MediaSource, format_time};

const TRANSPORT_H: f32 = 52.0;

pub struct VideoViewer {
    pub request_id: u64,
    pub source: MediaSource,
    pub state: VideoState,
    pub saved: bool,
}

pub enum VideoState {
    Loading { remote: bool },
    Ready { player: VideoPlayer, snapshot: VideoSnapshot },
    Failed { message: String, is_html: bool },
}

impl VideoViewer {
    pub fn loading_local(request_id: u64, path: PathBuf, name: Option<String>) -> Self {
        Self {
            request_id,
            source: MediaSource::Local { path, name },
            state: VideoState::Loading { remote: false },
            saved: false,
        }
    }

    pub fn loading_remote(request_id: u64, url: String, name: String) -> Self {
        Self {
            request_id,
            source: MediaSource::Remote { url, name, path: None },
            state: VideoState::Loading { remote: true },
            saved: false,
        }
    }

    pub fn is_playing(&self) -> bool {
        matches!(&self.state, VideoState::Ready { snapshot, .. } if snapshot.state == PlayState::Playing)
    }

    pub fn tick(&mut self) {
        if let VideoState::Ready { player, snapshot } = &mut self.state {
            *snapshot = player.snapshot();
        }
    }

    pub fn player(&self) -> Option<&VideoPlayer> {
        match &self.state {
            VideoState::Ready { player, .. } => Some(player),
            _ => None,
        }
    }

    pub fn snapshot(&self) -> Option<&VideoSnapshot> {
        match &self.state {
            VideoState::Ready { snapshot, .. } => Some(snapshot),
            _ => None,
        }
    }

    pub fn suggested_name(&self) -> String {
        self.source.suggested_save_name(MediaKind::Video)
    }
}

impl App {
    pub(super) fn view_video<'a>(&'a self, viewer: &'a VideoViewer) -> Element<'a, Msg> {
        let title = viewer.source.title("Video");
        let muted_fg = Color::from_rgba(1.0, 1.0, 1.0, 0.65);

        let mut left = row![text(title).size(14).font(fonts::ui_medium()).color(Color::WHITE)]
            .spacing(SPACE_MD)
            .align_y(Alignment::Center);

        if let VideoState::Ready { snapshot, .. } = &viewer.state {
            let (w, h) = snapshot.dimensions;
            if w > 0 && h > 0 {
                left = left.push(text(format!("{w} × {h}")).size(12).color(muted_fg));
            }
            if snapshot.duration_secs > 0.0 {
                left = left.push(text(format_time(snapshot.duration_secs)).size(12).color(muted_fg));
            }
        }

        let bar_btn = |label: &'static str, msg: Option<Msg>| {
            button(text(label).size(12).font(fonts::ui_medium()))
                .padding(PAD_CONTROL_SM)
                .style(style::lightbox_button)
                .on_press_maybe(msg)
        };

        let mut right = row![].spacing(SPACE_SM).align_y(Alignment::Center);
        if let Some(url) = viewer.source.remote_url() {
            right = right.push(bar_btn("Open in Browser", Some(Msg::OpenExternal(url.to_owned()))));
        } else if let Some(path) = viewer.source.local_path() {
            right = right.push(bar_btn("Open Externally", Some(Msg::OpenFile(path.to_string_lossy().into_owned()))));
        }
        if viewer.source.local_path().is_some() {
            right = right.push(bar_btn(if viewer.saved { "Saved" } else { "Save As…" }, Some(Msg::SaveViewed)));
        }
        right = right.push(bar_btn("Close", Some(Msg::CloseViewer)));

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

        let hairline = || {
            container(Space::new().width(Length::Fill).height(1))
                .width(Length::Fill)
                .height(1)
                .style(style::lightbox_hairline)
        };

        let mut layout = column![top_bar, hairline()];

        match &viewer.state {
            VideoState::Loading { remote } => {
                let status = if *remote { "Downloading video…" } else { "Opening video…" };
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
                            bar_btn("Open in Browser", Some(Msg::OpenExternal(url.to_owned()))),
                            bar_btn("Cancel", Some(Msg::CloseViewer)),
                        ]
                        .spacing(SPACE_SM),
                    );
                }
                layout = layout.push(
                    container(container(card).padding(SPACE_LG).style(style::lightbox_card))
                        .width(Length::Fill)
                        .height(Length::Fill)
                        .center_x(Length::Fill)
                        .center_y(Length::Fill),
                );
            }
            VideoState::Failed { message, is_html } => {
                layout = layout.push(video_error_pane(viewer, message, *is_html, muted_fg));
            }
            VideoState::Ready { player, snapshot } => {
                if let PlayState::Error(why) = &snapshot.state {
                    layout = layout.push(video_error_pane(viewer, why, false, muted_fg));
                } else {
                    let canvas = container(
                        shader(VideoSurface { frames: player.frame_slot() })
                            .width(Length::Fill)
                            .height(Length::Fill),
                    )
                    .width(Length::Fill)
                    .height(Length::Fill)
                    .padding(SPACE_MD);

                    let play_icon = match snapshot.state {
                        PlayState::Playing => MediaIcon::Pause,
                        PlayState::Ended => MediaIcon::Replay,
                        _ => MediaIcon::Play,
                    };
                    let play_btn = button(style::media_icon(play_icon, 16, Color::WHITE))
                        .padding(Padding::from([6.0, 10.0]))
                        .style(style::lightbox_button)
                        .on_press(Msg::VideoToggle);

                    let dur = snapshot.duration_secs.max(0.1);
                    let pos = snapshot.position_secs.clamp(0.0, dur);
                    let seek_bar = slider(0.0..=dur, pos, Msg::VideoSeek)
                        .step(0.05)
                        .width(Length::Fill)
                        .style(style::lightbox_slider);

                    let mut controls = row![
                        play_btn,
                        text(format_time(snapshot.position_secs)).size(12).font(fonts::mono()).color(Color::WHITE),
                        seek_bar,
                        text(format_time(snapshot.duration_secs)).size(12).font(fonts::mono()).color(muted_fg),
                    ]
                    .spacing(SPACE_MD)
                    .align_y(Alignment::Center);

                    if snapshot.has_audio {
                        let vol_icon = if snapshot.muted || snapshot.volume <= 0.001 {
                            MediaIcon::VolumeOff
                        } else {
                            MediaIcon::VolumeOn
                        };
                        let mute_btn = button(style::media_icon(vol_icon, 16, Color::WHITE))
                            .padding(Padding::from([6.0, 8.0]))
                            .style(style::lightbox_button)
                            .on_press(Msg::VideoToggleMute);
                        let vol_val = if snapshot.muted { 0.0 } else { snapshot.volume };
                        let vol_slider = slider(0.0..=1.0, vol_val, Msg::VideoVolume)
                            .step(0.02_f32)
                            .width(84.0)
                            .style(style::lightbox_slider);
                        controls = controls.push(mute_btn).push(vol_slider);
                    } else {
                        controls = controls.push(text("No audio").size(12).color(muted_fg));
                    }

                    let transport = container(controls)
                        .width(Length::Fill)
                        .height(TRANSPORT_H)
                        .padding(Padding::from([0.0, SPACE_LG]))
                        .center_y(TRANSPORT_H)
                        .style(style::lightbox_bar);

                    layout = layout.push(canvas).push(hairline()).push(transport);
                }
            }
        }

        let overlay = container(layout)
            .width(Length::Fill)
            .height(Length::Fill)
            .style(style::lightbox_scrim);
        opaque(overlay)
    }
}

fn video_error_pane<'a>(
    viewer: &'a VideoViewer,
    message: &'a str,
    is_html: bool,
    muted_fg: Color,
) -> Element<'a, Msg> {
    let heading = if is_html { "Link points to a webpage" } else { "Could not play video in-app" };
    let bar_btn = |label: &'static str, msg: Msg| {
        button(text(label).size(12).font(fonts::ui_medium()))
            .padding(PAD_CONTROL_SM)
            .style(style::lightbox_button)
            .on_press(msg)
    };
    let mut actions = row![].spacing(SPACE_SM);
    if let Some(url) = viewer.source.remote_url() {
        actions = actions.push(bar_btn("Open in Browser", Msg::OpenExternal(url.to_owned())));
    } else if let Some(path) = viewer.source.local_path() {
        actions = actions.push(bar_btn("Open Externally", Msg::OpenFile(path.to_string_lossy().into_owned())));
    }
    if viewer.source.local_path().is_some() {
        actions = actions.push(bar_btn("Save As…", Msg::SaveViewed));
    }
    actions = actions.push(bar_btn("Close", Msg::CloseViewer));

    let card = column![
        text(heading).size(15).font(fonts::ui_medium()).color(Color::WHITE),
        text(message).size(13).color(muted_fg).align_x(Alignment::Center),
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

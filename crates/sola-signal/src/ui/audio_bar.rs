//! In-app audio player UI: inline bubble cards for audio attachments & `.mp3`
//! links, plus a docked Now Playing bar above the composer so audio keeps
//! playing while scrolling or switching conversations.

use std::path::PathBuf;

use iced::widget::{Space, button, column, container, row, slider, text};
use iced::{Alignment, Element, Length, Padding, Theme};
use sola_kit::components::button as kit_btn;
use sola_kit::components::style::{SPACE_LG, SPACE_MD, SPACE_SM, SPACE_XS, mix, on_color};
use sola_kit::components::text as kit_text;
use sola_kit::fonts;

use super::list::h_hairline;
use super::style::{self, MediaIcon};
use super::{App, Msg};
use crate::media::audio::{AudioPlayer, AudioSnapshot, PlayState};
use crate::media::{MediaKind, MediaSource, format_time};

/// Currently loaded standalone audio track (plays independently of open conversation).
pub struct ActiveAudio {
    /// Unique identifier matching either an attachment's local path or a remote URL.
    pub key: String,
    pub request_id: u64,
    pub source: MediaSource,
    pub state: AudioState,
    pub saved: bool,
}

pub enum AudioState {
    Loading { remote: bool },
    Ready { player: AudioPlayer, snapshot: AudioSnapshot },
    Failed { message: String },
}

impl ActiveAudio {
    pub fn loading_local(request_id: u64, path: PathBuf, name: Option<String>) -> Self {
        let key = path.to_string_lossy().into_owned();
        Self {
            key,
            request_id,
            source: MediaSource::Local { path, name },
            state: AudioState::Loading { remote: false },
            saved: false,
        }
    }

    pub fn loading_remote(request_id: u64, url: String, name: String) -> Self {
        Self {
            key: url.clone(),
            request_id,
            source: MediaSource::Remote { url, name, path: None },
            state: AudioState::Loading { remote: true },
            saved: false,
        }
    }

    pub fn is_playing(&self) -> bool {
        matches!(&self.state, AudioState::Ready { snapshot, .. } if snapshot.state == PlayState::Playing)
    }

    pub fn tick(&mut self) {
        if let AudioState::Ready { player, snapshot } = &mut self.state {
            *snapshot = player.snapshot();
        }
    }

    pub fn player(&self) -> Option<&AudioPlayer> {
        match &self.state {
            AudioState::Ready { player, .. } => Some(player),
            _ => None,
        }
    }

    pub fn suggested_name(&self) -> String {
        self.source.suggested_save_name(MediaKind::Audio)
    }
}

/// Inline audio player card rendered inside a message bubble (for local audio
/// attachments or direct `.mp3`/audio URLs).
pub fn view_inline_audio<'a>(
    active: Option<&'a ActiveAudio>,
    key: &'a str,
    title: &'a str,
    subtitle: String,
    outgoing: bool,
    on_start: Msg,
) -> Element<'a, Msg> {
    let is_this = active.is_some_and(|a| a.key == key);
    if !is_this {
        let icon = style::media_icon_bubble(MediaIcon::Play, 16, outgoing);
        let body = row![
            container(icon).padding(Padding::from([4.0, 6.0])),
            column![
                text(title).size(14).font(fonts::ui_medium()),
                text(subtitle).size(12).style(bubble_muted(outgoing)),
            ]
            .spacing(2),
        ]
        .spacing(SPACE_SM)
        .align_y(Alignment::Center);
        let card = container(body).padding(Padding::from([SPACE_SM, SPACE_MD])).style(style::quote(outgoing));
        return button(card).on_press(on_start).padding(0).style(style::bare).into();
    }

    let audio = active.expect("checked is_some");
    let content: Element<'a, Msg> = match &audio.state {
        AudioState::Loading { remote } => {
            let status = if *remote { "Downloading audio…" } else { "Opening audio…" };
            column![
                text(title).size(13).font(fonts::ui_medium()),
                text(status).size(12).style(bubble_muted(outgoing)),
            ]
            .spacing(SPACE_XS)
            .into()
        }
        AudioState::Failed { message, .. } => {
            let mut col = column![
                text(title).size(13).font(fonts::ui_medium()),
                text(message.as_str()).size(12).style(bubble_muted(outgoing)),
            ]
            .spacing(SPACE_XS);
            if let Some(url) = audio.source.remote_url() {
                col = col.push(
                    button(text("Open in Browser").size(12).font(fonts::ui_medium()))
                        .on_press(Msg::OpenExternal(url.to_owned()))
                        .padding(Padding::from([2.0, 0.0]))
                        .style(style::bare),
                );
            }
            col.into()
        }
        AudioState::Ready { snapshot, .. } => {
            if let PlayState::Error(why) = &snapshot.state {
                column![
                    text(title).size(13).font(fonts::ui_medium()),
                    text(why.as_str()).size(12).style(bubble_muted(outgoing)),
                ]
                .spacing(SPACE_XS)
                .into()
            } else {
                let icon = match snapshot.state {
                    PlayState::Playing => MediaIcon::Pause,
                    PlayState::Ended => MediaIcon::Replay,
                    _ => MediaIcon::Play,
                };
                let toggle = button(style::media_icon_bubble(icon, 16, outgoing))
                    .on_press(Msg::AudioToggle)
                    .padding(Padding::from([4.0, 6.0]))
                    .style(style::bare);

                let dur = snapshot.duration_secs.unwrap_or(0.0).max(0.1);
                let pos = snapshot.position_secs.clamp(0.0, dur);
                let scrub = slider(0.0..=dur, pos, Msg::AudioSeek)
                    .step(0.1)
                    .width(Length::Fixed(180.0))
                    .style(style::audio_slider(outgoing));

                let time_label = match snapshot.duration_secs {
                    Some(d) if d > 0.0 => format!("{} / {}", format_time(snapshot.position_secs), format_time(d)),
                    _ => format_time(snapshot.position_secs),
                };

                let mute_icon = if snapshot.muted { MediaIcon::VolumeOff } else { MediaIcon::VolumeOn };
                let mute = button(style::media_icon_bubble(mute_icon, 14, outgoing))
                    .on_press(Msg::AudioToggleMute)
                    .padding(Padding::from([4.0, 4.0]))
                    .style(style::bare);

                column![
                    text(title).size(13).font(fonts::ui_medium()),
                    row![
                        toggle,
                        scrub,
                        text(time_label).size(11).font(fonts::mono()).style(bubble_muted(outgoing)),
                        mute,
                    ]
                    .spacing(SPACE_SM)
                    .align_y(Alignment::Center),
                ]
                .spacing(SPACE_XS)
                .into()
            }
        }
    };

    container(content)
        .padding(Padding::from([SPACE_SM, SPACE_MD]))
        .style(style::quote(outgoing))
        .into()
}

impl App {
    /// Docked Now Playing bar above the composer, visible whenever standalone audio is loaded.
    pub(super) fn view_audio_bar(&self) -> Option<Element<'_, Msg>> {
        let audio = self.audio.as_ref()?;
        let title = audio.source.title("Audio");

        let mut bar = row![].spacing(SPACE_SM).align_y(Alignment::Center);
        match &audio.state {
            AudioState::Loading { remote } => {
                let status = if *remote { "Downloading…" } else { "Opening…" };
                bar = bar
                    .push(style::media_icon_themed(MediaIcon::Audio, 15))
                    .push(text(title).size(13).font(fonts::ui_medium()).wrapping(text::Wrapping::None))
                    .push(kit_text::caption(status).style(kit_text::muted))
                    .push(Space::new().width(Length::Fill));
                if let Some(url) = audio.source.remote_url() {
                    bar = bar.push(
                        kit_btn::labeled_sm("Open in Browser", kit_btn::ghost)
                            .on_press(Msg::OpenExternal(url.to_owned())),
                    );
                }
            }
            AudioState::Failed { message, .. } => {
                bar = bar
                    .push(style::media_icon_themed(MediaIcon::Audio, 15))
                    .push(text(title).size(13).font(fonts::ui_medium()).wrapping(text::Wrapping::None))
                    .push(container(kit_text::caption(message.as_str()).style(kit_text::danger)).width(Length::Fill).clip(true));
                if let Some(url) = audio.source.remote_url() {
                    bar = bar.push(
                        kit_btn::labeled_sm("Open in Browser", kit_btn::secondary)
                            .on_press(Msg::OpenExternal(url.to_owned())),
                    );
                }
            }
            AudioState::Ready { snapshot, .. } => {
                if let PlayState::Error(why) = &snapshot.state {
                    bar = bar
                        .push(style::media_icon_themed(MediaIcon::Audio, 15))
                        .push(text(title).size(13).font(fonts::ui_medium()).wrapping(text::Wrapping::None))
                        .push(container(kit_text::caption(why.as_str()).style(kit_text::danger)).width(Length::Fill).clip(true));
                } else {
                    let icon = match snapshot.state {
                        PlayState::Playing => MediaIcon::Pause,
                        PlayState::Ended => MediaIcon::Replay,
                        _ => MediaIcon::Play,
                    };
                    let toggle = button(style::media_icon_themed(icon, 15))
                        .padding(Padding::from([4.0, 6.0]))
                        .style(kit_btn::ghost)
                        .on_press(Msg::AudioToggle);

                    let dur = snapshot.duration_secs.unwrap_or(0.0).max(0.1);
                    let pos = snapshot.position_secs.clamp(0.0, dur);
                    let scrub = slider(0.0..=dur, pos, Msg::AudioSeek)
                        .step(0.1)
                        .width(Length::Fill)
                        .style(style::bar_slider);

                    let time_str = match snapshot.duration_secs {
                        Some(d) if d > 0.0 => format!("{} / {}", format_time(snapshot.position_secs), format_time(d)),
                        _ => format_time(snapshot.position_secs),
                    };

                    let mute_icon = if snapshot.muted { MediaIcon::VolumeOff } else { MediaIcon::VolumeOn };
                    let mute_btn = button(style::media_icon_themed(mute_icon, 15))
                        .padding(Padding::from([4.0, 6.0]))
                        .style(kit_btn::ghost)
                        .on_press(Msg::AudioToggleMute);

                    bar = bar
                        .push(toggle)
                        .push(
                            container(text(title).size(13).font(fonts::ui_medium()).wrapping(text::Wrapping::None))
                                .max_width(200.0)
                                .clip(true),
                        )
                        .push(scrub)
                        .push(text(time_str).size(11).font(fonts::mono()))
                        .push(mute_btn);

                    if audio.source.local_path().is_some() {
                        bar = bar.push(
                            kit_btn::labeled_sm(if audio.saved { "Saved" } else { "Save As…" }, kit_btn::ghost)
                                .on_press(Msg::SaveActiveAudio),
                        );
                    }
                    if let Some(url) = audio.source.remote_url() {
                        bar = bar.push(
                            kit_btn::labeled_sm("Browser", kit_btn::ghost)
                                .on_press(Msg::OpenExternal(url.to_owned())),
                        );
                    }
                }
            }
        }

        let close = button(style::media_icon_themed(MediaIcon::Close, 14))
            .padding(Padding::from([4.0, 6.0]))
            .style(kit_btn::ghost)
            .on_press(Msg::AudioClose);
        bar = bar.push(close);

        Some(
            column![
                h_hairline(),
                container(bar)
                    .width(Length::Fill)
                    .padding(Padding::from([SPACE_SM, SPACE_LG]))
                    .style(style::audio_bar),
            ]
            .into(),
        )
    }
}

fn bubble_muted(outgoing: bool) -> impl Fn(&Theme) -> text::Style {
    move |theme| {
        let fill = style::bubble_color(theme, outgoing);
        text::Style { color: Some(mix(on_color(fill), fill, 0.65)) }
    }
}

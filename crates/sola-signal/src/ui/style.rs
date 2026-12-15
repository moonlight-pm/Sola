//! Styles for the panes, drawn as Mail's: the list on the raised fill, the
//! thread on the window's face, hairlines between.

use std::sync::OnceLock;

use iced::widget::{button, container, slider, svg, text_editor};
use iced::{Background, Border, Color, Element, Length, Shadow, Theme, Vector};
use sola_kit::components::icon::icon_handle;
use sola_kit::components::style::{HAIRLINE_A, RADIUS_LG, RADIUS_MD, RADIUS_PILL, mix, mix_white, on_color};
use sola_kit::components::text_input;

/// How much of a bubble's own fill a quote inside it keeps (the rest is black).
const QUOTE_SHADE: f32 = 0.8;
/// How much of someone's colour their name keeps (the rest is white).
const NAME_TINT: f32 = 0.6;

pub fn raised_color(theme: &Theme) -> Color {
    theme.extended_palette().background.weaker.color
}

/// The window's face: transparent in a tile, where the frame paints it.
pub fn canvas(theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(theme.extended_palette().background.base.color)),
        ..container::Style::default()
    }
}

pub fn raised(theme: &Theme) -> container::Style {
    container::Style { background: Some(Background::Color(raised_color(theme))), ..container::Style::default() }
}

pub fn hairline(theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(mix_white(raised_color(theme), HAIRLINE_A))),
        ..container::Style::default()
    }
}

/// A row of the list: the open one lifted, full bleed.
pub fn list_row(selected: bool) -> impl Fn(&Theme, button::Status) -> button::Style {
    move |theme, status| {
        let p = theme.extended_palette();
        let lift = p.background.strong.color;
        let fill = match (selected, status) {
            (true, _) => Some(lift),
            (false, button::Status::Hovered | button::Status::Pressed) => Some(mix(lift, raised_color(theme), 0.5)),
            _ => None,
        };
        button::Style {
            background: fill.map(Background::Color),
            text_color: p.background.base.text,
            ..button::Style::default()
        }
    }
}

/// What a bubble is filled with: ours in the accent, theirs lifted.
pub fn bubble_color(theme: &Theme, outgoing: bool) -> Color {
    let p = theme.extended_palette();
    if outgoing { p.primary.base.color } else { p.background.strong.color }
}

pub fn bubble(outgoing: bool, picked: bool) -> impl Fn(&Theme) -> container::Style {
    move |theme| {
        let fill = bubble_color(theme, outgoing);
        container::Style {
            background: Some(Background::Color(fill)),
            text_color: Some(on_color(fill)),
            border: Border {
                radius: RADIUS_LG.into(),
                width: if picked { 1.5 } else { 0.0 },
                color: on_color(fill),
            },
            ..container::Style::default()
        }
    }
}

/// A bubble is a button so it can be picked; it looks like its container.
pub fn bare(_theme: &Theme, _status: button::Status) -> button::Style {
    button::Style::default()
}

/// The quoted message inside a reply: a darker inset with an edge.
pub fn quote(outgoing: bool) -> impl Fn(&Theme) -> container::Style {
    move |theme| {
        let fill = bubble_color(theme, outgoing);
        container::Style {
            background: Some(Background::Color(mix(fill, Color::BLACK, QUOTE_SHADE))),
            text_color: Some(on_color(fill)),
            border: Border { radius: RADIUS_MD.into(), ..Border::default() },
            ..container::Style::default()
        }
    }
}

/// A reaction under a bubble; ours is edged in the accent.
pub fn reaction(mine: bool) -> impl Fn(&Theme) -> container::Style {
    move |theme| {
        let p = theme.extended_palette();
        container::Style {
            background: Some(Background::Color(p.background.strong.color)),
            text_color: Some(p.background.base.text),
            border: Border {
                radius: RADIUS_PILL.into(),
                width: 1.0,
                color: if mine { p.primary.base.color } else { mix_white(raised_color(theme), HAIRLINE_A) },
            },
            ..container::Style::default()
        }
    }
}

/// A line of the client's own in the thread (a timer change, a call).
pub fn note(theme: &Theme) -> container::Style {
    container::Style {
        text_color: Some(theme.extended_palette().secondary.base.text),
        ..container::Style::default()
    }
}

/// The picture of someone with none: a disc in a colour of their own.
pub fn avatar(seed: i64) -> impl Fn(&Theme) -> container::Style {
    const HUES: [Color; 8] = [
        Color::from_rgb(0.24, 0.47, 0.85),
        Color::from_rgb(0.80, 0.36, 0.36),
        Color::from_rgb(0.30, 0.62, 0.45),
        Color::from_rgb(0.72, 0.52, 0.22),
        Color::from_rgb(0.56, 0.42, 0.80),
        Color::from_rgb(0.25, 0.60, 0.66),
        Color::from_rgb(0.78, 0.42, 0.62),
        Color::from_rgb(0.46, 0.52, 0.60),
    ];
    move |_theme| container::Style {
        background: Some(Background::Color(HUES[seed.rem_euclid(HUES.len() as i64) as usize])),
        text_color: Some(Color::WHITE),
        border: Border { radius: RADIUS_PILL.into(), ..Border::default() },
        ..container::Style::default()
    }
}

/// The colour of a name over a bubble in a group, the avatar's.
pub fn name_color(seed: i64) -> Color {
    avatar(seed)(&Theme::Dark).background.map_or(Color::WHITE, |fill| match fill {
        Background::Color(color) => mix(color, Color::WHITE, NAME_TINT),
        _ => Color::WHITE,
    })
}

/// A card over the panes (the code to scan, a banner over the composer).
pub fn card(theme: &Theme) -> container::Style {
    let p = theme.extended_palette();
    container::Style {
        background: Some(Background::Color(p.background.strong.color)),
        text_color: Some(p.background.base.text),
        border: Border { radius: RADIUS_LG.into(), width: 1.0, color: mix_white(raised_color(theme), HAIRLINE_A) },
        ..container::Style::default()
    }
}

/// A selected member chip in the new-group form.
pub fn chip(theme: &Theme) -> container::Style {
    let p = theme.extended_palette();
    container::Style {
        background: Some(Background::Color(p.background.strong.color)),
        text_color: Some(p.background.base.text),
        border: Border { radius: RADIUS_PILL.into(), width: 1.0, color: mix_white(raised_color(theme), HAIRLINE_A) },
        ..container::Style::default()
    }
}

/// The selection mark on a contact row when picking group members.
pub fn checkbox(selected: bool) -> impl Fn(&Theme) -> container::Style {
    move |theme| {
        let p = theme.extended_palette();
        let (fill, border_color) = if selected {
            (Some(Background::Color(p.primary.base.color)), p.primary.base.color)
        } else {
            (None, mix_white(raised_color(theme), HAIRLINE_A * 2.0))
        };
        container::Style {
            background: fill,
            text_color: Some(if selected { on_color(p.primary.base.color) } else { p.background.base.text }),
            border: Border { radius: 5.0.into(), width: 1.5, color: border_color },
            ..container::Style::default()
        }
    }
}

/// A clickable card row (e.g. "Find +1… on Signal").
pub fn action_row(theme: &Theme, status: button::Status) -> button::Style {
    let p = theme.extended_palette();
    let raised = raised_color(theme);
    let fill = match status {
        button::Status::Hovered | button::Status::Pressed => p.background.strong.color,
        _ => mix_white(raised, 0.04),
    };
    button::Style {
        background: Some(Background::Color(fill)),
        text_color: p.background.base.text,
        border: Border { radius: RADIUS_MD.into(), width: 1.0, color: mix_white(raised, HAIRLINE_A) },
        ..button::Style::default()
    }
}

/// Dark backdrop for the in-app image viewer (readable in both light and dark themes).
pub fn lightbox_scrim(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(Color::from_rgba(0.04, 0.04, 0.05, 0.88))),
        text_color: Some(Color::WHITE),
        ..container::Style::default()
    }
}

/// Top control bar inside the in-app image viewer.
pub fn lightbox_bar(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(Color::from_rgba(0.08, 0.08, 0.09, 0.92))),
        text_color: Some(Color::WHITE),
        border: Border { color: Color::from_rgba(1.0, 1.0, 1.0, 0.10), width: 0.0, radius: 0.0.into() },
        ..container::Style::default()
    }
}

/// Hairline divider under the lightbox top bar.
pub fn lightbox_hairline(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(Color::from_rgba(1.0, 1.0, 1.0, 0.12))),
        ..container::Style::default()
    }
}

/// Compact button in the dark lightbox top bar.
pub fn lightbox_button(_theme: &Theme, status: button::Status) -> button::Style {
    let (bg, text_color) = match status {
        button::Status::Hovered => (Color::from_rgba(1.0, 1.0, 1.0, 0.14), Color::WHITE),
        button::Status::Pressed => (Color::from_rgba(1.0, 1.0, 1.0, 0.22), Color::WHITE),
        button::Status::Disabled => (Color::TRANSPARENT, Color::from_rgba(1.0, 1.0, 1.0, 0.35)),
        button::Status::Active => (Color::from_rgba(1.0, 1.0, 1.0, 0.06), Color::WHITE),
    };
    button::Style {
        background: Some(Background::Color(bg)),
        text_color,
        border: Border { radius: RADIUS_MD.into(), width: 1.0, color: Color::from_rgba(1.0, 1.0, 1.0, 0.14) },
        ..button::Style::default()
    }
}

/// The paper the code to scan is drawn on: white whatever the theme, so a
/// phone reads it.
pub fn paper(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(Color::WHITE)),
        border: Border { radius: RADIUS_MD.into(), ..Border::default() },
        ..container::Style::default()
    }
}

/// The frame around the composer's field.
pub fn field(theme: &Theme) -> container::Style {
    let raised = raised_color(theme);
    container::Style {
        background: Some(Background::Color(mix_white(raised, 0.04))),
        border: Border { radius: RADIUS_LG.into(), width: 1.0, color: mix_white(raised, HAIRLINE_A) },
        ..container::Style::default()
    }
}

pub fn editor(theme: &Theme, _status: text_editor::Status) -> text_editor::Style {
    let p = theme.extended_palette();
    text_editor::Style {
        background: Background::Color(Color::TRANSPARENT),
        border: Border { color: Color::TRANSPARENT, width: 0.0, radius: RADIUS_MD.into() },
        placeholder: Color { a: 0.75, ..p.secondary.base.color },
        value: p.background.base.text,
        selection: mix_white(p.background.weaker.color, 0.16),
    }
}

pub fn search(theme: &Theme, status: text_input::Status) -> text_input::Style {
    let p = theme.extended_palette();
    let raised = raised_color(theme);
    let edge = match status {
        text_input::Status::Focused { .. } => Color { a: 0.55, ..p.primary.base.color },
        _ => mix_white(raised, HAIRLINE_A),
    };
    text_input::Style {
        background: Background::Color(mix_white(raised, 0.04)),
        border: Border { color: edge, width: 1.0, radius: RADIUS_MD.into() },
        icon: p.secondary.base.text,
        placeholder: Color { a: 0.75, ..p.secondary.base.color },
        value: p.background.base.text,
        selection: mix_white(raised, 0.16),
    }
}

/// Elevated dark card inside the Video/PDF overlay (loading / error states).
pub fn lightbox_card(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(Color::from_rgba(0.11, 0.11, 0.13, 0.96))),
        text_color: Some(Color::WHITE),
        border: Border {
            radius: RADIUS_LG.into(),
            width: 1.0,
            color: Color::from_rgba(1.0, 1.0, 1.0, 0.14),
        },
        ..container::Style::default()
    }
}

/// A rendered PDF page sheet sitting on the dark viewer backdrop.
pub fn pdf_page(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(Color::WHITE)),
        text_color: Some(Color::from_rgb(0.35, 0.35, 0.38)),
        border: Border {
            radius: 3.0.into(),
            width: 1.0,
            color: Color::from_rgba(0.0, 0.0, 0.0, 0.25),
        },
        shadow: Shadow {
            color: Color::from_rgba(0.0, 0.0, 0.0, 0.45),
            offset: Vector::new(0.0, 4.0),
            blur_radius: 14.0,
        },
        ..container::Style::default()
    }
}

/// Docked Now Playing bar above the composer.
pub fn audio_bar(theme: &Theme) -> container::Style {
    let p = theme.extended_palette();
    container::Style {
        background: Some(Background::Color(raised_color(theme))),
        text_color: Some(p.background.base.text),
        ..container::Style::default()
    }
}

/// Compact dark-bar slider for the in-app video transport bar.
pub fn lightbox_slider(theme: &Theme, status: slider::Status) -> slider::Style {
    let accent = theme.extended_palette().primary.base.color;
    let handle_color = match status {
        slider::Status::Hovered | slider::Status::Dragged => Color::WHITE,
        slider::Status::Active => Color::from_rgba(1.0, 1.0, 1.0, 0.9),
    };
    slider::Style {
        rail: slider::Rail {
            backgrounds: (
                Background::Color(accent),
                Background::Color(Color::from_rgba(1.0, 1.0, 1.0, 0.22)),
            ),
            width: 4.0,
            border: Border { radius: 2.0.into(), width: 0.0, color: Color::TRANSPARENT },
        },
        handle: slider::Handle {
            shape: slider::HandleShape::Circle { radius: 6.0 },
            background: Background::Color(handle_color),
            border_width: 0.0,
            border_color: Color::TRANSPARENT,
        },
    }
}

/// Compact slider for inline bubble and docked audio players.
pub fn audio_slider(outgoing: bool) -> impl Fn(&Theme, slider::Status) -> slider::Style {
    move |theme, status| {
        let fill = bubble_color(theme, outgoing);
        let ink = on_color(fill);
        let track_bg = Color { a: 0.26, ..ink };
        let active = match status {
            slider::Status::Hovered | slider::Status::Dragged => ink,
            slider::Status::Active => Color { a: 0.9, ..ink },
        };
        slider::Style {
            rail: slider::Rail {
                backgrounds: (Background::Color(active), Background::Color(track_bg)),
                width: 4.0,
                border: Border { radius: 2.0.into(), width: 0.0, color: Color::TRANSPARENT },
            },
            handle: slider::Handle {
                shape: slider::HandleShape::Circle { radius: 5.5 },
                background: Background::Color(active),
                border_width: 0.0,
                border_color: Color::TRANSPARENT,
            },
        }
    }
}

/// Compact slider for the docked Now Playing bar on the raised theme surface.
pub fn bar_slider(theme: &Theme, status: slider::Status) -> slider::Style {
    let p = theme.extended_palette();
    let accent = p.primary.base.color;
    let handle = match status {
        slider::Status::Hovered | slider::Status::Dragged => p.background.base.text,
        slider::Status::Active => accent,
    };
    slider::Style {
        rail: slider::Rail {
            backgrounds: (
                Background::Color(accent),
                Background::Color(Color { a: 0.22, ..p.background.base.text }),
            ),
            width: 4.0,
            border: Border { radius: 2.0.into(), width: 0.0, color: Color::TRANSPARENT },
        },
        handle: slider::Handle {
            shape: slider::HandleShape::Circle { radius: 5.5 },
            background: Background::Color(handle),
            border_width: 0.0,
            border_color: Color::TRANSPARENT,
        },
    }
}

/// Cached SVG icon handles so repeatedly rendered media controls pay zero disk I/O.
#[derive(Clone, Copy)]
pub enum MediaIcon {
    Play,
    Pause,
    Replay,
    VolumeOn,
    VolumeOff,
    Video,
    Audio,
    Pdf,
    Close,
}

fn cached_handle(icon: MediaIcon) -> svg::Handle {
    match icon {
        MediaIcon::Play => {
            static H: OnceLock<svg::Handle> = OnceLock::new();
            H.get_or_init(|| icon_handle("lucide/play")).clone()
        }
        MediaIcon::Pause => {
            static H: OnceLock<svg::Handle> = OnceLock::new();
            H.get_or_init(|| icon_handle("lucide/pause")).clone()
        }
        MediaIcon::Replay => {
            static H: OnceLock<svg::Handle> = OnceLock::new();
            H.get_or_init(|| icon_handle("lucide/rotate-ccw")).clone()
        }
        MediaIcon::VolumeOn => {
            static H: OnceLock<svg::Handle> = OnceLock::new();
            H.get_or_init(|| icon_handle("lucide/volume-2")).clone()
        }
        MediaIcon::VolumeOff => {
            static H: OnceLock<svg::Handle> = OnceLock::new();
            H.get_or_init(|| icon_handle("lucide/volume-x")).clone()
        }
        MediaIcon::Video => {
            static H: OnceLock<svg::Handle> = OnceLock::new();
            H.get_or_init(|| icon_handle("lucide/film")).clone()
        }
        MediaIcon::Audio => {
            static H: OnceLock<svg::Handle> = OnceLock::new();
            H.get_or_init(|| icon_handle("lucide/audio-lines")).clone()
        }
        MediaIcon::Pdf => {
            static H: OnceLock<svg::Handle> = OnceLock::new();
            H.get_or_init(|| icon_handle("lucide/file-text")).clone()
        }
        MediaIcon::Close => {
            static H: OnceLock<svg::Handle> = OnceLock::new();
            H.get_or_init(|| icon_handle("lucide/x")).clone()
        }
    }
}

pub fn media_icon<'a, Msg: 'a>(icon: MediaIcon, size: u16, color: Color) -> Element<'a, Msg> {
    svg(cached_handle(icon))
        .width(Length::Fixed(size as f32))
        .height(Length::Fixed(size as f32))
        .style(move |_theme: &Theme, _| svg::Style { color: Some(color) })
        .into()
}

pub fn media_icon_themed<'a, Msg: 'a>(icon: MediaIcon, size: u16) -> Element<'a, Msg> {
    svg(cached_handle(icon))
        .width(Length::Fixed(size as f32))
        .height(Length::Fixed(size as f32))
        .style(|theme: &Theme, _| svg::Style {
            color: Some(theme.extended_palette().background.base.text),
        })
        .into()
}

pub fn media_icon_bubble<'a, Msg: 'a>(icon: MediaIcon, size: u16, outgoing: bool) -> Element<'a, Msg> {
    svg(cached_handle(icon))
        .width(Length::Fixed(size as f32))
        .height(Length::Fixed(size as f32))
        .style(move |theme: &Theme, _| svg::Style {
            color: Some(on_color(bubble_color(theme, outgoing))),
        })
        .into()
}

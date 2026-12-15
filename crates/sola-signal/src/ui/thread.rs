//! The open conversation: its messages, and the field to write the next.

use iced::widget::{Space, button, column, container, image, rich_text, row, span, text, text_editor};
use iced::{Alignment, ContentFit, Element, Length, Padding, Theme};
use sola_kit::components::button as kit_btn;
use sola_kit::components::icon::icon_handle;
use sola_kit::components::scroll;
use sola_kit::components::style::{BAR_H, RADIUS_LG, RADIUS_SM, SPACE_LG, SPACE_MD, SPACE_SM, SPACE_XS, mix, on_color};
use sola_kit::components::text as kit_text;
use sola_kit::components::text_input::text_input;
use sola_kit::components::toolbar::toolbar_icon_tip;
use sola_kit::fonts;

use super::audio_bar::{ActiveAudio, view_inline_audio};
use super::list::{avatar, h_hairline};
use super::style::{self, MediaIcon};
use super::{App, Msg, alias_id, editor_id, thread_id, when};
use crate::engine::duration;
use crate::media::{self, MediaKind};
use crate::store::chats::{Attachment, Bubble, Fetch, Kind, Status};

/// A bubble is no wider than this.
const BUBBLE_W: f32 = 520.0;
/// A picture in a bubble fits in a square of this side.
const PICTURE: f32 = 320.0;
/// The height of a picture waiting in the composer to be sent.
const ATTACHED: f32 = 64.0;
/// The field an alias is written in.
const ALIAS_W: f32 = 240.0;
/// Fixed-height slot under the thread for typing status so bubbles never shift.
const TYPING_H: f32 = 22.0;
const QUICK: [&str; 6] = ["👍", "❤️", "😂", "😮", "😢", "🙏"];

impl App {
    pub(super) fn view_thread(&self) -> Element<'_, Msg> {
        let Some(chat) = self.open_chat() else {
            return container(
                column![
                    kit_text::body("Pick a conversation").style(kit_text::muted),
                    row![
                        kit_btn::labeled_sm("New Conversation", kit_btn::secondary).on_press(Msg::NewChat),
                        kit_btn::labeled_sm("New Group", kit_btn::secondary).on_press(Msg::NewGroup),
                    ]
                    .spacing(SPACE_SM),
                ]
                .spacing(SPACE_MD)
                .align_x(Alignment::Center),
            )
            .width(Length::Fill)
            .height(Length::Fill)
            .center_x(Length::Fill)
            .center_y(Length::Fill)
            .into();
        };

        let mut heading = row![avatar(chat.id, &chat.title, 28.0)].spacing(SPACE_MD).align_y(Alignment::Center);
        let person = self.open_person().is_some();
        match self.aliasing.as_deref().filter(|_| person) {
            // Their own name shows in the empty field: what an empty alias leaves.
            Some(alias) => {
                heading = heading
                    .push(
                        text_input(chat.own_name.as_deref().unwrap_or(&chat.title), alias)
                            .id(alias_id())
                            .on_input(Msg::AliasInput)
                            .on_submit(Msg::AliasKeep)
                            .size(13)
                            .padding(Padding::from([5, 9]))
                            .width(ALIAS_W)
                            .style(style::search),
                    )
                    .push(kit_btn::labeled_sm("Done", kit_btn::primary).on_press(Msg::AliasKeep))
                    .push(kit_btn::labeled_sm("Cancel", kit_btn::ghost).on_press(Msg::Escape));
            }
            None => {
                heading = heading.push(text(chat.title.as_str()).size(15).font(fonts::ui_medium()));
                if let Some(own) = &chat.own_name {
                    heading = heading.push(kit_text::caption(own.as_str()).style(kit_text::muted));
                }
                if chat.group && (chat.member_count > 0 || chat.pending_count > 0) {
                    let summary = match (chat.member_count, chat.pending_count) {
                        (m, 0) => format!("{m} {}", if m == 1 { "member" } else { "members" }),
                        (m, p) => format!("{m} {} · {p} invited", if m == 1 { "member" } else { "members" }),
                    };
                    heading = heading.push(kit_text::caption(summary).style(kit_text::muted));
                }
            }
        }
        if chat.expire_timer > 0 {
            heading = heading.push(
                kit_text::caption(format!("Messages disappear after {}", duration(chat.expire_timer))).style(kit_text::muted),
            );
        }
        heading = heading.push(Space::new().width(Length::Fill));
        if let Some(note) = self.wire_note() {
            heading = heading.push(note);
        }
        if person && self.aliasing.is_none() {
            heading = heading.push(toolbar_icon_tip(icon_handle("lucide/pencil"), "Set an alias", Some(Msg::Alias)));
        }
        let bar = container(heading).height(BAR_H).padding(Padding::from([0.0, SPACE_LG])).center_y(BAR_H);

        let mut messages = column![]
            .spacing(SPACE_SM)
            .padding(Padding { top: SPACE_MD, right: SPACE_LG, bottom: SPACE_XS, left: SPACE_LG });
        if self.thread.len() as u32 >= self.limit {
            messages = messages.push(
                container(kit_btn::labeled_sm("Earlier Messages", kit_btn::ghost).on_press(Msg::Earlier))
                    .width(Length::Fill)
                    .center_x(Length::Fill),
            );
        }
        let mut before: Option<&Bubble> = None;
        for bubble in &self.thread {
            if before.is_none_or(|before| !when::same_day(before.received_at, bubble.received_at)) {
                messages = messages.push(
                    container(kit_text::caption(when::day(bubble.received_at)).style(kit_text::muted))
                        .width(Length::Fill)
                        .center_x(Length::Fill)
                        .padding(Padding::from([SPACE_SM, 0.0])),
                );
            }
            // In a group, a name over the first of someone's run of messages.
            let named = chat.group
                && !bubble.outgoing
                && bubble.kind == Kind::Text
                && before.is_none_or(|before| before.sender != bubble.sender || before.kind != Kind::Text);
            messages = messages.push(self.view_bubble(bubble, named));
            before = Some(bubble);
        }

        let typing: Element<'_, Msg> = match self.typing.label(chat.id) {
            Some(label) => kit_text::caption(label).style(kit_text::muted).into(),
            None => Space::new().height(0).into(),
        };
        let typing_bar = container(typing)
            .height(TYPING_H)
            .width(Length::Fill)
            .padding(Padding::from([0.0, SPACE_LG]))
            .center_y(TYPING_H);

        column![
            bar,
            h_hairline(),
            scroll::scrollable(messages).id(thread_id()).anchor_bottom().height(Length::Fill).width(Length::Fill),
            typing_bar,
            h_hairline(),
            self.view_composer(),
        ]
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
    }

    fn view_bubble<'a>(&'a self, bubble: &'a Bubble, named: bool) -> Element<'a, Msg> {
        if bubble.kind == Kind::Note {
            return container(kit_text::caption(bubble.body.as_str()).align_x(Alignment::Center))
                .width(Length::Fill)
                .center_x(Length::Fill)
                .padding(Padding::from([SPACE_XS, SPACE_LG]))
                .style(style::note)
                .into();
        }
        let out = bubble.outgoing;
        let picked = self.picked == Some(bubble.id);
        let mut inside = column![].spacing(SPACE_SM);
        if bubble.deleted {
            inside = inside.push(text("This message was deleted").size(14).style(faded(out)));
        } else {
            if let Some((author, quoted)) = &bubble.quote {
                let quoted = if quoted.is_empty() { "Attachment" } else { quoted.as_str() };
                inside = inside.push(
                    container(column![
                        text(author.as_str()).size(12).font(fonts::ui_medium()),
                        text(first_lines(quoted, 3)).size(13),
                    ])
                    .padding(Padding::from([SPACE_SM, SPACE_MD]))
                    .style(style::quote(out)),
                );
            }
            for attachment in &bubble.attachments {
                inside = inside.push(view_attachment(attachment, out, self.audio.as_ref()));
            }
            if !bubble.body.is_empty() {
                inside = inside.push(body(&bubble.body, out));
                for (url, kind, display_name) in media::extract_media_links(&bubble.body) {
                    inside = inside.push(view_media_link(url, kind, display_name, out, self.audio.as_ref()));
                }
            }
        }
        let mut meta = when::time(bubble.sent_at);
        if bubble.edited {
            meta.push_str(" · Edited");
        }
        if bubble.expires_in > 0 {
            meta.push_str(" · Disappears");
        }
        if out {
            meta.push_str(match bubble.status {
                Status::Sending => " · Sending…",
                Status::Sent => " · Sent",
                Status::Delivered => " · Delivered",
                Status::Read => " · Read",
                Status::Failed => " · Not sent",
            });
        }
        inside = inside.push(text(meta).size(11).style(faded(out)));

        let shell = button(container(inside).padding(Padding::from([SPACE_MD, SPACE_LG])).max_width(BUBBLE_W).style(style::bubble(out, picked)))
            .on_press(Msg::Pick(bubble.id))
            .padding(0)
            .style(style::bare);

        let mut stack = column![].spacing(SPACE_XS).align_x(if out { Alignment::End } else { Alignment::Start });
        if named {
            stack = stack.push(
                text(bubble.sender_name.as_str()).size(12).font(fonts::ui_medium()).color(style::name_color(bubble.sender)),
            );
        }
        stack = stack.push(shell);
        if !bubble.reactions.is_empty() {
            let mut reactions = row![].spacing(SPACE_XS);
            for (emoji, count, mine) in &bubble.reactions {
                let label = if *count > 1 { format!("{emoji} {count}") } else { emoji.clone() };
                reactions = reactions.push(
                    button(container(text(label).size(13)).padding(Padding::from([2.0, SPACE_MD])).style(style::reaction(*mine)))
                        .on_press(Msg::React(bubble.id, emoji.clone()))
                        .padding(0)
                        .style(style::bare),
                );
            }
            stack = stack.push(reactions);
        }
        if out && bubble.status == Status::Failed {
            stack = stack.push(kit_btn::labeled_sm("Try Again", kit_btn::secondary).on_press(Msg::Retry(bubble.id)));
        }
        if picked {
            stack = stack.push(self.view_actions(bubble));
        }
        let line = if out {
            row![Space::new().width(Length::Fill), stack]
        } else {
            row![stack, Space::new().width(Length::Fill)]
        };
        line.width(Length::Fill).into()
    }

    /// What can be done with the picked message.
    fn view_actions<'a>(&'a self, bubble: &'a Bubble) -> Element<'a, Msg> {
        let mut actions = row![].spacing(SPACE_XS).align_y(Alignment::Center);
        if !bubble.deleted {
            for emoji in QUICK {
                actions = actions.push(
                    button(text(emoji).size(16))
                        .on_press(Msg::React(bubble.id, emoji.to_owned()))
                        .padding(Padding::from([2.0, SPACE_SM]))
                        .style(kit_btn::ghost),
                );
            }
            actions = actions.push(kit_btn::labeled_sm("Reply", kit_btn::ghost).on_press(Msg::Reply(bubble.id)));
            if !bubble.body.is_empty() {
                actions = actions.push(kit_btn::labeled_sm("Copy", kit_btn::ghost).on_press(Msg::Copy(bubble.id)));
            }
            if bubble.outgoing && !bubble.body.is_empty() && bubble.attachments.is_empty() {
                actions = actions.push(kit_btn::labeled_sm("Edit", kit_btn::ghost).on_press(Msg::Edit(bubble.id)));
            }
            if bubble.outgoing {
                actions = actions.push(
                    kit_btn::labeled_sm("Delete for Everyone", kit_btn::ghost).on_press(Msg::Retract(bubble.id)),
                );
            }
        }
        actions = actions.push(kit_btn::labeled_sm("Delete Here", kit_btn::ghost).on_press(Msg::DeleteHere(bubble.id)));
        actions.wrap().into()
    }

    fn view_composer(&self) -> Element<'_, Msg> {
        let mut over = column![].spacing(SPACE_SM);
        let banner = |label: String| -> Element<'_, Msg> {
            container(
                row![
                    container(kit_text::caption(label).wrapping(text::Wrapping::None)).width(Length::Fill).clip(true),
                    kit_btn::labeled_sm("Cancel", kit_btn::ghost).on_press(Msg::Cancel),
                ]
                .spacing(SPACE_MD)
                .align_y(Alignment::Center),
            )
            .padding(Padding::from([SPACE_SM, SPACE_MD]))
            .style(style::card)
            .into()
        };
        if self.editing.is_some() {
            over = over.push(banner("Editing your message".into()));
        } else if let Some(quoted) = self.replying.and_then(|id| self.thread.iter().find(|bubble| bubble.id == id)) {
            let said = if quoted.body.is_empty() { "an attachment" } else { quoted.body.lines().next().unwrap_or_default() };
            let who = if quoted.outgoing { "yourself" } else { quoted.sender_name.as_str() };
            over = over.push(banner(format!("Replying to {who}: {said}")));
        }
        if !self.files.is_empty() {
            let mut files = row![].spacing(SPACE_SM);
            for (index, file) in self.files.iter().enumerate() {
                let name = file.file_name().and_then(|name| name.to_str()).unwrap_or("file");
                let extension = file.extension().and_then(|e| e.to_str()).unwrap_or_default().to_ascii_lowercase();
                // A picture shows as itself; playable/viewable media opens in-app on click.
                let path_str = file.to_string_lossy().into_owned();
                let what: Element<'_, Msg> = match extension.as_str() {
                    "png" | "jpg" | "jpeg" | "gif" | "webp" => {
                        let thumb = image(image::Handle::from_path(file))
                            .height(ATTACHED)
                            .content_fit(ContentFit::Contain)
                            .border_radius(RADIUS_SM);
                        button(thumb)
                            .on_press(Msg::ViewImage {
                                path: path_str,
                                name: Some(name.to_owned()),
                            })
                            .padding(0)
                            .style(style::bare)
                            .into()
                    }
                    _ => match media::extension_kind(&extension) {
                        Some(kind) => {
                            let (icon, press) = match kind {
                                MediaKind::Audio => (
                                    MediaIcon::Audio,
                                    Msg::PlayAudio { path: path_str, name: Some(name.to_owned()) },
                                ),
                                MediaKind::Video => (
                                    MediaIcon::Video,
                                    Msg::ViewVideo { path: path_str, name: Some(name.to_owned()) },
                                ),
                                MediaKind::Pdf => (
                                    MediaIcon::Pdf,
                                    Msg::ViewPdf { path: path_str, name: Some(name.to_owned()) },
                                ),
                            };
                            button(
                                row![style::media_icon_themed(icon, 14), kit_text::caption(name)]
                                    .spacing(SPACE_XS)
                                    .align_y(Alignment::Center),
                            )
                            .on_press(press)
                            .padding(0)
                            .style(style::bare)
                            .into()
                        }
                        None => kit_text::caption(name).into(),
                    },
                };
                files = files.push(
                    container(
                        row![
                            what,
                            button(text("×").size(14)).on_press(Msg::Unattach(index)).padding(Padding::from([0.0, SPACE_SM])).style(kit_btn::ghost),
                        ]
                        .spacing(SPACE_XS)
                        .align_y(Alignment::Center),
                    )
                    .padding(Padding::from([SPACE_XS, SPACE_MD]))
                    .style(style::card),
                );
            }
            over = over.push(files.wrap());
        }

        let editor = text_editor(&self.draft)
            .id(editor_id())
            .placeholder("Message")
            .on_action(Msg::Draft)
            .key_binding(|press| {
                use iced::keyboard::{Key, key::Named};
                match press.key.as_ref() {
                    // Enter sends; with Shift it is a new line.
                    Key::Named(Named::Enter) if !press.modifiers.shift() => Some(text_editor::Binding::Custom(Msg::Send)),
                    // Ours, not the editor's: the clipboard may hold a picture.
                    Key::Character("v") if press.modifiers.command() => Some(text_editor::Binding::Custom(Msg::Paste)),
                    _ => text_editor::Binding::from_key_press(press),
                }
            })
            .height(Length::Shrink)
            .max_height(180.0)
            .padding(Padding::from([SPACE_MD, SPACE_LG]))
            .font(fonts::ui())
            .size(14)
            .style(style::editor);
        let attach = toolbar_icon_tip(icon_handle("lucide/paperclip"), "Attach files", (self.editing.is_none()).then_some(Msg::Attach));
        let ready = !self.draft.text().trim().is_empty() || !self.files.is_empty();
        let send = toolbar_icon_tip(icon_handle("lucide/send"), "Send", ready.then_some(Msg::Send));
        over.push(
            row![attach, container(editor).width(Length::Fill).style(style::field), send]
                .spacing(SPACE_SM)
                .align_y(Alignment::End),
        )
        .padding(Padding::from([SPACE_MD, SPACE_LG]))
        .into()
    }
}

/// The lesser ink of a bubble: its time, a deleted message.
fn faded(outgoing: bool) -> impl Fn(&Theme) -> text::Style {
    move |theme| {
        let fill = style::bubble_color(theme, outgoing);
        text::Style { color: Some(mix(on_color(fill), fill, 0.6)) }
    }
}

fn first_lines(text: &str, lines: usize) -> String {
    let mut kept: Vec<&str> = text.lines().take(lines).collect();
    if text.lines().count() > lines {
        kept.push("…");
    }
    kept.join("\n")
}

/// A message's text, its web addresses made to open.
fn body(text: &str, outgoing: bool) -> Element<'_, Msg> {
    let mut spans = Vec::new();
    let mut cursor = 0;
    for (start, end, url) in media::find_urls(text) {
        if start > cursor {
            spans.push(span(&text[cursor..start]));
        }
        spans.push(span(url).underline(true).link(url.to_owned()));
        cursor = end;
    }
    if cursor < text.len() {
        spans.push(span(&text[cursor..]));
    }
    rich_text(spans)
        .size(14)
        .on_link_click(Msg::OpenLink)
        .style(move |theme: &Theme| text::Style { color: Some(on_color(style::bubble_color(theme, outgoing))) })
        .into()
}

fn size(bytes: u64) -> String {
    match bytes {
        0..1024 => format!("{bytes} B"),
        1024..1_048_576 => format!("{:.0} KB", bytes as f64 / 1024.0),
        _ => format!("{:.1} MB", bytes as f64 / 1_048_576.0),
    }
}

fn view_media_link<'a>(
    url: String,
    kind: MediaKind,
    display_name: String,
    outgoing: bool,
    active_audio: Option<&'a ActiveAudio>,
) -> Element<'a, Msg> {
    if kind == MediaKind::Audio {
        // Inline audio card inside the bubble; fetches only when clicked.
        let is_this = active_audio.is_some_and(|a| a.key == url);
        if is_this {
            let active = active_audio.expect("checked is_some");
            return view_inline_audio(
                Some(active),
                active.key.as_str(),
                active.source.title("Audio"),
                "Audio link · Play in app".into(),
                outgoing,
                Msg::OpenLink(url),
            );
        }
        let body = row![
            container(style::media_icon_bubble(MediaIcon::Play, 16, outgoing)).padding(Padding::from([4.0, 6.0])),
            column![
                text(display_name).size(13).font(fonts::ui_medium()),
                text("Audio link · Play in app").size(11).style(faded(outgoing)),
            ]
            .spacing(2),
        ]
        .spacing(SPACE_SM)
        .align_y(Alignment::Center);
        let card = container(body).padding(Padding::from([SPACE_SM, SPACE_MD])).style(style::quote(outgoing));
        return button(card).on_press(Msg::OpenLink(url)).padding(0).style(style::bare).into();
    }

    let (icon, subtitle) = match kind {
        MediaKind::Video => (MediaIcon::Video, "Video link · Play in app"),
        MediaKind::Pdf => (MediaIcon::Pdf, "PDF link · View in app"),
        MediaKind::Audio => unreachable!(),
    };
    let content = row![
        container(style::media_icon_bubble(icon, 16, outgoing)).padding(Padding::from([2.0, 4.0])),
        column![
            text(display_name).size(13).font(fonts::ui_medium()),
            text(subtitle).size(11).style(faded(outgoing)),
        ]
        .spacing(2),
    ]
    .spacing(SPACE_SM)
    .align_y(Alignment::Center);
    let card = container(content).padding(Padding::from([SPACE_SM, SPACE_MD])).style(style::quote(outgoing));
    button(card).on_press(Msg::OpenLink(url)).padding(0).style(style::bare).into()
}

fn view_attachment<'a>(
    attachment: &'a Attachment,
    outgoing: bool,
    active_audio: Option<&'a ActiveAudio>,
) -> Element<'a, Msg> {
    let picture = attachment.content_type.starts_with("image/");
    if let (true, Fetch::Here, Some(path)) = (picture, attachment.state, &attachment.path) {
        // Fit the picture in a square, keeping its shape where we know it.
        let (w, h) = match (attachment.width as f32, attachment.height as f32) {
            (w, h) if w > 0.0 && h > 0.0 => {
                let scale = (PICTURE / w).min(PICTURE / h).min(1.0);
                (w * scale, h * scale)
            }
            _ => (PICTURE, PICTURE * 0.75),
        };
        let picture = image(image::Handle::from_path(path))
            .width(w)
            .height(h)
            .content_fit(ContentFit::Contain)
            .border_radius(RADIUS_LG);
        let open = button(picture)
            .on_press(Msg::ViewImage { path: path.clone(), name: attachment.file_name.clone() })
            .padding(0)
            .style(style::bare);
        // As far from the bubble's top and bottom as from its sides.
        return container(open).padding(Padding::from([SPACE_SM, 0.0])).into();
    }

    let media_kind = media::attachment_kind(
        &attachment.content_type,
        attachment.file_name.as_deref(),
        attachment.path.as_deref(),
    );

    if let (Some(MediaKind::Audio), Fetch::Here, Some(path)) = (media_kind, attachment.state, &attachment.path) {
        let name = attachment.file_name.as_deref().unwrap_or("Audio");
        let subtitle = format!("Audio · {} · Play", size(attachment.size));
        return view_inline_audio(
            active_audio,
            path.as_str(),
            name,
            subtitle,
            outgoing,
            Msg::PlayAudio { path: path.clone(), name: attachment.file_name.clone() },
        );
    }

    let what = match media_kind {
        Some(kind) => kind.label(),
        None => match attachment.content_type.split('/').next() {
            Some("image") => "Photo",
            Some("video") => "Video",
            Some("audio") => "Audio",
            _ => "File",
        },
    };
    let name = attachment.file_name.as_deref().unwrap_or(what);
    let (state, press) = match (media_kind, attachment.state, &attachment.path) {
        (Some(MediaKind::Video), Fetch::Here, Some(path)) => (
            "Play",
            Some(Msg::ViewVideo { path: path.clone(), name: attachment.file_name.clone() }),
        ),
        (Some(MediaKind::Pdf), Fetch::Here, Some(path)) => (
            "View",
            Some(Msg::ViewPdf { path: path.clone(), name: attachment.file_name.clone() }),
        ),
        (Some(kind), Fetch::Failed, _) => (
            "Not fetched. Try again",
            Some(Msg::FetchAndOpen { attachment: attachment.id, kind }),
        ),
        (Some(kind), Fetch::Waiting, _) => (
            "Download",
            Some(Msg::FetchAndOpen { attachment: attachment.id, kind }),
        ),
        (_, Fetch::Here, Some(path)) => ("Open", Some(Msg::OpenFile(path.clone()))),
        (_, Fetch::Fetching, _) => ("Fetching…", None),
        (_, Fetch::Failed, _) => ("Not fetched. Try again", Some(Msg::Fetch(attachment.id))),
        _ => ("Download", Some(Msg::Fetch(attachment.id))),
    };

    let label = column![
        text(name).size(14).font(fonts::ui_medium()),
        text(format!("{what} · {} · {state}", size(attachment.size))).size(12).style(faded(outgoing)),
    ]
    .spacing(SPACE_XS);

    let inner: Element<'a, Msg> = match media_kind {
        Some(kind) => {
            let icon = match kind {
                MediaKind::Audio => MediaIcon::Audio,
                MediaKind::Video => MediaIcon::Video,
                MediaKind::Pdf => MediaIcon::Pdf,
            };
            row![
                container(style::media_icon_bubble(icon, 18, outgoing)).padding(Padding::from([2.0, 4.0])),
                label,
            ]
            .spacing(SPACE_SM)
            .align_y(Alignment::Center)
            .into()
        }
        None => label.into(),
    };
    let card = container(inner).padding(Padding::from([SPACE_SM, SPACE_MD])).style(style::quote(outgoing));
    button(card).on_press_maybe(press).padding(0).style(style::bare).into()
}

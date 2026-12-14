//! In-app image viewer: clicking a picture opens it here over the window
//! instead of handing it off to an external app.

use std::path::Path;

use iced::widget::{Space, button, column, container, image, mouse_area, opaque, row, text};
use iced::{Alignment, Color, ContentFit, Element, Length, Padding};
use sola_kit::components::style::{BAR_H, PAD_CONTROL_SM, SPACE_LG, SPACE_MD, SPACE_SM};
use sola_kit::fonts;

use super::{App, Msg, style};
use crate::store::chats::{Bubble, Fetch};

pub struct Lightbox {
    pub path: String,
    pub name: Option<String>,
    pub handle: image::Handle,
    pub dimensions: Option<(u32, u32)>,
    pub copied: bool,
    pub saved: bool,
}

impl Lightbox {
    pub fn open(path: String, name: Option<String>) -> Self {
        let dimensions = ::image::image_dimensions(&path).ok();
        let handle = image::Handle::from_path(&path);
        Self { path, name, handle, dimensions, copied: false, saved: false }
    }

    /// Suggested filename when saving a copy from the viewer.
    pub fn suggested_name(&self) -> String {
        if let Some(name) = self.name.as_deref().filter(|s| !s.is_empty()) {
            return name.to_owned();
        }
        let ext = Path::new(&self.path).extension().and_then(|e| e.to_str()).unwrap_or("png");
        format!("signal-photo.{ext}")
    }
}

/// Every fetched image currently shown in `thread`, in chronological order.
pub fn thread_images(thread: &[Bubble]) -> Vec<(String, Option<String>)> {
    let mut images = Vec::new();
    for bubble in thread {
        if bubble.deleted {
            continue;
        }
        for attachment in &bubble.attachments {
            if attachment.content_type.starts_with("image/")
                && attachment.state == Fetch::Here
                && let Some(path) = &attachment.path
            {
                images.push((path.clone(), attachment.file_name.clone()));
            }
        }
    }
    images
}

/// Find the current image's position and its adjacent images in `images`.
pub fn position(images: &[(String, Option<String>)], path: &str) -> Option<(usize, usize)> {
    let index = images.iter().position(|(p, _)| p == path)?;
    Some((index, images.len()))
}

/// Step to the previous (`-1`) or next (`+1`) image in `images`, if in bounds.
pub fn step(images: &[(String, Option<String>)], current: &str, delta: isize) -> Option<(String, Option<String>)> {
    let (index, len) = position(images, current)?;
    let next = index.checked_add_signed(delta)?;
    (next < len).then(|| images[next].clone())
}

impl App {
    pub(super) fn view_lightbox<'a>(&'a self, lightbox: &'a Lightbox) -> Element<'a, Msg> {
        let title = lightbox.name.as_deref().filter(|s| !s.is_empty()).unwrap_or("Photo");
        let muted = Color::from_rgba(1.0, 1.0, 1.0, 0.65);

        let mut left = row![text(title).size(14).font(fonts::ui_medium()).color(Color::WHITE)]
            .spacing(SPACE_MD)
            .align_y(Alignment::Center);
        if let Some((w, h)) = lightbox.dimensions {
            left = left.push(text(format!("{w} × {h}")).size(12).color(muted));
        }

        let images = thread_images(&self.thread);
        let pos = position(&images, &lightbox.path);
        if let Some((index, total)) = pos
            && total > 1
        {
            left = left.push(text(format!("{} / {total}", index + 1)).size(12).color(muted));
        }

        let btn = |label: &'static str, msg: Option<Msg>| {
            button(text(label).size(12).font(fonts::ui_medium()))
                .padding(PAD_CONTROL_SM)
                .style(style::lightbox_button)
                .on_press_maybe(msg)
        };

        let mut right = row![].spacing(SPACE_SM).align_y(Alignment::Center);
        if let Some((index, total)) = pos
            && total > 1
        {
            right = right
                .push(btn("Prev", (index > 0).then_some(Msg::StepImage(-1))))
                .push(btn("Next", (index + 1 < total).then_some(Msg::StepImage(1))));
        }
        right = right
            .push(btn(if lightbox.copied { "Copied" } else { "Copy" }, Some(Msg::CopyViewedImage)))
            .push(btn(if lightbox.saved { "Saved" } else { "Save As…" }, Some(Msg::SaveViewedImage)))
            .push(btn("Close", Some(Msg::CloseImage)));

        let bar = container(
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

        let picture = container(
            image(lightbox.handle.clone())
                .width(Length::Fill)
                .height(Length::Fill)
                .content_fit(ContentFit::ScaleDown),
        )
        .width(Length::Fill)
        .height(Length::Fill)
        .padding(SPACE_LG)
        .center_x(Length::Fill)
        .center_y(Length::Fill);

        // Clicking anywhere on the backdrop or picture closes the viewer.
        let canvas = mouse_area(picture).on_press(Msg::CloseImage);

        let overlay = container(column![bar, hairline, canvas])
            .width(Length::Fill)
            .height(Length::Fill)
            .style(style::lightbox_scrim);

        opaque(overlay)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::chats::{Attachment, Kind, Status};

    fn bubble_with(attachments: Vec<Attachment>, deleted: bool) -> Bubble {
        Bubble {
            id: 1,
            sender: 1,
            sender_name: "Ada".into(),
            sent_at: 0,
            received_at: 0,
            kind: Kind::Text,
            body: String::new(),
            quote: None,
            expires_in: 0,
            outgoing: false,
            status: Status::Read,
            edited: false,
            deleted,
            reactions: Vec::new(),
            attachments,
        }
    }

    fn att(content_type: &str, state: Fetch, path: Option<&str>, name: Option<&str>) -> Attachment {
        Attachment {
            id: 1,
            message: 1,
            content_type: content_type.into(),
            file_name: name.map(str::to_owned),
            size: 100,
            width: 100,
            height: 100,
            pointer: None,
            path: path.map(str::to_owned),
            state,
        }
    }

    #[test]
    fn collects_and_steps_fetched_thread_images() {
        let thread = vec![
            bubble_with(
                vec![
                    att("image/png", Fetch::Here, Some("/a.png"), Some("first.png")),
                    att("application/pdf", Fetch::Here, Some("/doc.pdf"), Some("doc.pdf")),
                    att("image/jpeg", Fetch::Waiting, None, None),
                ],
                false,
            ),
            bubble_with(vec![att("image/png", Fetch::Here, Some("/gone.png"), None)], true),
            bubble_with(vec![att("image/webp", Fetch::Here, Some("/b.webp"), None)], false),
        ];

        let imgs = thread_images(&thread);
        assert_eq!(imgs, vec![("/a.png".into(), Some("first.png".into())), ("/b.webp".into(), None)]);
        assert_eq!(position(&imgs, "/a.png"), Some((0, 2)));
        assert_eq!(step(&imgs, "/a.png", -1), None);
        assert_eq!(step(&imgs, "/a.png", 1), Some(("/b.webp".into(), None)));
        assert_eq!(step(&imgs, "/b.webp", 1), None);
        assert_eq!(step(&imgs, "/b.webp", -1), Some(("/a.png".into(), Some("first.png".into()))));
    }

    #[test]
    fn suggested_name_uses_attachment_name_or_extension() {
        let named = Lightbox::open("/tmp/abc.jpg".into(), Some("diagram.png".into()));
        assert_eq!(named.suggested_name(), "diagram.png");
        let unnamed = Lightbox::open("/tmp/abc.webp".into(), None);
        assert_eq!(unnamed.suggested_name(), "signal-photo.webp");
    }
}

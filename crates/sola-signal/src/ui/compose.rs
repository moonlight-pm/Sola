//! Starting a new 1:1 conversation or creating a new Signal group.

use iced::widget::{Id as WidgetId, Space, button, column, container, row, svg, text};
use iced::{Alignment, Element, Length, Padding, Theme};
use sola_kit::components::button as kit_btn;
use sola_kit::components::icon::{icon_handle, icon_svg};
use sola_kit::components::scroll;
use sola_kit::components::style::{BAR_H, SPACE_LG, SPACE_MD, SPACE_SM, SPACE_XS, on_color};
use sola_kit::components::text as kit_text;
use sola_kit::components::text_input::text_input;
use sola_kit::fonts;

use super::list::{avatar, h_hairline};
use super::{App, Msg, style};
use crate::engine::lookup;
use crate::store::chats::{Id, Recipient};

const AVATAR: f32 = 34.0;
const CHIP_AVATAR: f32 = 20.0;

pub fn new_chat_query_id() -> WidgetId {
    WidgetId::new("signal-new-chat-query")
}

pub fn group_name_id() -> WidgetId {
    WidgetId::new("signal-group-name")
}

pub fn group_filter_id() -> WidgetId {
    WidgetId::new("signal-group-filter")
}

#[derive(Debug, Clone)]
pub enum LookupState {
    Idle,
    Searching { request_id: u64, query: String },
    NotFound(String),
    Failed(String),
}

pub enum Compose {
    Chat {
        query: String,
        lookup: LookupState,
    },
    Group {
        name: String,
        filter: String,
        members: Vec<Id>,
        lookup: LookupState,
        creating: Option<u64>,
        error: Option<String>,
    },
}

pub(super) fn display_name(person: &Recipient, me: Id) -> String {
    if person.id == me { "Note to Self".into() } else { person.name() }
}

pub(super) fn subtitle(person: &Recipient, me: Id) -> Option<String> {
    if person.id == me {
        return Some("Message yourself".into());
    }
    let name = person.name();
    let own = person.own_name();
    if own != name {
        Some(own)
    } else {
        person.number.clone().filter(|number| number != &name)
    }
}

/// Whether `person` is a reachable contact worth offering in search or pickers.
pub(super) fn is_contact(person: &Recipient, me: Id) -> bool {
    !person.blocked
        && person.service_id().is_some()
        && (person.id == me
            || person.alias.as_deref().is_some_and(|s| !s.is_empty())
            || person.contact_name.as_deref().is_some_and(|s| !s.is_empty())
            || person.profile_name.as_deref().is_some_and(|s| !s.is_empty())
            || person.number.as_deref().is_some_and(|s| !s.is_empty()))
}

/// Match a contact against a search string by alias, contact name, profile name,
/// phone number (ignoring punctuation), or "Note to Self".
pub(super) fn contact_matches(person: &Recipient, me: Id, query: &str) -> bool {
    let query = query.trim().to_lowercase();
    if query.is_empty() {
        return true;
    }
    if person.id == me && "note to self".contains(&query) {
        return true;
    }
    if person.name().to_lowercase().contains(&query) || person.own_name().to_lowercase().contains(&query) {
        return true;
    }
    if let Some(number) = &person.number {
        if number.to_lowercase().contains(&query) {
            return true;
        }
        if !query.chars().any(|c| c.is_alphabetic()) {
            let query_digits: String = query.chars().filter(|c| c.is_ascii_digit()).collect();
            if !query_digits.is_empty() {
                let number_digits: String = number.chars().filter(|c| c.is_ascii_digit()).collect();
                if number_digits.contains(&query_digits) {
                    return true;
                }
            }
        }
    }
    false
}

/// Reachable contacts matching `query`, sorted alphabetically (with Note to Self last).
pub(super) fn filtered_contacts<'a>(
    people: &'a [Recipient],
    me: Id,
    query: &str,
    include_me: bool,
) -> Vec<&'a Recipient> {
    let mut matches: Vec<&Recipient> = people
        .iter()
        .filter(|person| (include_me || person.id != me) && is_contact(person, me) && contact_matches(person, me, query))
        .collect();
    matches.sort_by(|a, b| {
        let a_me = a.id == me;
        let b_me = b.id == me;
        a_me.cmp(&b_me).then_with(|| display_name(a, me).to_lowercase().cmp(&display_name(b, me).to_lowercase()))
    });
    matches
}

impl App {
    pub(super) fn view_compose<'a>(&'a self, compose: &'a Compose) -> Element<'a, Msg> {
        match compose {
            Compose::Chat { query, lookup } => self.view_new_chat(query, lookup),
            Compose::Group { name, filter, members, lookup, creating, error } => {
                self.view_new_group(name, filter, members, lookup, creating.is_some(), error.as_deref())
            }
        }
    }

    fn view_new_chat<'a>(&'a self, query: &'a str, lookup_state: &'a LookupState) -> Element<'a, Msg> {
        let mut heading = row![text("New Conversation").size(15).font(fonts::ui_medium())]
            .spacing(SPACE_MD)
            .align_y(Alignment::Center);
        heading = heading.push(Space::new().width(Length::Fill));
        if let Some(note) = self.wire_note() {
            heading = heading.push(note);
        }
        heading = heading
            .push(kit_btn::labeled_sm("New Group", kit_btn::secondary).on_press(Msg::NewGroup))
            .push(kit_btn::labeled_sm("Cancel", kit_btn::ghost).on_press(Msg::ComposeClose));
        let bar = container(heading).height(BAR_H).padding(Padding::from([0.0, SPACE_LG])).center_y(BAR_H);

        let field = text_input("Name, +phone number, or Signal username", query)
            .id(new_chat_query_id())
            .on_input(Msg::ComposeQuery)
            .on_submit(Msg::ComposeSubmit)
            .size(14)
            .padding(Padding::from([8, 12]))
            .style(style::search);

        let target = lookup::parse_target(query);
        let mut top = column![field].spacing(SPACE_SM).padding(Padding::from([SPACE_MD, SPACE_LG]));
        if query.trim().is_empty() {
            top = top.push(
                kit_text::caption("Pick a contact below, or enter a full phone number (+1…) or Signal username (name.01).")
                    .style(kit_text::muted),
            );
        }
        if let Some(lookup_bar) = lookup_banner(target.as_ref(), lookup_state, false) {
            top = top.push(lookup_bar);
        }

        let contacts = filtered_contacts(&self.people, self.me, query, true);
        let mut rows = column![];
        if contacts.is_empty() && target.is_none() {
            rows = rows.push(
                container(
                    kit_text::caption(
                        "No matching contacts. To start a conversation with someone new, enter a phone number starting with + or a Signal username (name.01).",
                    )
                    .style(kit_text::muted),
                )
                .padding(Padding::from([SPACE_MD, SPACE_LG])),
            );
        } else {
            for person in contacts {
                rows = rows.push(chat_contact_row(person, self.me));
            }
        }

        column![bar, h_hairline(), top, h_hairline(), scroll::scrollable(rows).height(Length::Fill).width(Length::Fill)]
            .width(Length::Fill)
            .height(Length::Fill)
            .into()
    }

    #[allow(clippy::too_many_arguments)]
    fn view_new_group<'a>(
        &'a self,
        name: &'a str,
        filter: &'a str,
        members: &'a [Id],
        lookup_state: &'a LookupState,
        creating: bool,
        error: Option<&'a str>,
    ) -> Element<'a, Msg> {
        let can_create = !name.trim().is_empty() && !members.is_empty() && !creating;
        let create_label = if creating { "Creating…" } else { "Create Group" };
        let mut heading = row![text("New Group").size(15).font(fonts::ui_medium())]
            .spacing(SPACE_MD)
            .align_y(Alignment::Center);
        heading = heading.push(Space::new().width(Length::Fill));
        if let Some(note) = self.wire_note() {
            heading = heading.push(note);
        }
        heading = heading
            .push(kit_btn::labeled_sm("Cancel", kit_btn::ghost).on_press(Msg::ComposeClose))
            .push(kit_btn::labeled_sm(create_label, kit_btn::primary).on_press_maybe(can_create.then_some(Msg::GroupCreate)));
        let bar = container(heading).height(BAR_H).padding(Padding::from([0.0, SPACE_LG])).center_y(BAR_H);

        let name_field = text_input("Group name", name)
            .id(group_name_id())
            .on_input(Msg::GroupName)
            .on_submit(Msg::GroupCreate)
            .size(14)
            .padding(Padding::from([8, 12]))
            .style(style::search);

        let mut form = column![name_field].spacing(SPACE_MD).padding(Padding::from([SPACE_MD, SPACE_LG]));
        if let Some(why) = error {
            form = form.push(kit_text::caption(why).style(kit_text::danger));
        }
        if members.is_empty() {
            form = form.push(kit_text::caption("Select at least one person below to add to the group.").style(kit_text::muted));
        } else {
            form = form.push(kit_text::caption(format!("Members ({})", members.len())).style(kit_text::muted));
            let mut chips = row![].spacing(SPACE_SM);
            for &id in members {
                let label = self
                    .people
                    .iter()
                    .find(|p| p.id == id)
                    .map(|p| display_name(p, self.me))
                    .unwrap_or_else(|| "Contact".into());
                let chip = container(
                    row![
                        avatar(id, &label, CHIP_AVATAR),
                        text(label).size(13),
                        button(text("×").size(14))
                            .on_press_maybe((!creating).then_some(Msg::GroupToggleMember(id)))
                            .padding(Padding::from([0.0, SPACE_XS]))
                            .style(kit_btn::ghost),
                    ]
                    .spacing(SPACE_XS)
                    .align_y(Alignment::Center),
                )
                .padding(Padding::from([3.0, SPACE_SM]))
                .style(style::chip);
                chips = chips.push(chip);
            }
            form = form.push(chips.wrap());
        }

        let filter_field = text_input("Filter contacts, or enter +phone or username to add", filter)
            .id(group_filter_id())
            .on_input(Msg::GroupFilter)
            .on_submit(Msg::GroupFilterSubmit)
            .size(13)
            .padding(Padding::from([6, 10]))
            .style(style::search);
        form = form.push(filter_field);

        let target = lookup::parse_target(filter);
        if let Some(lookup_bar) = lookup_banner(target.as_ref(), lookup_state, true) {
            form = form.push(lookup_bar);
        }

        let contacts = filtered_contacts(&self.people, self.me, filter, false);
        let mut rows = column![];
        if contacts.is_empty() && target.is_none() {
            rows = rows.push(
                container(
                    kit_text::caption(
                        "No matching contacts. Enter a phone number starting with + or a Signal username (name.01) to add someone new.",
                    )
                    .style(kit_text::muted),
                )
                .padding(Padding::from([SPACE_MD, SPACE_LG])),
            );
        } else {
            for person in contacts {
                let selected = members.contains(&person.id);
                rows = rows.push(group_contact_row(person, self.me, selected, !creating));
            }
        }

        column![bar, h_hairline(), form, h_hairline(), scroll::scrollable(rows).height(Length::Fill).width(Length::Fill)]
            .width(Length::Fill)
            .height(Length::Fill)
            .into()
    }
}

fn lookup_banner<'a>(
    target: Option<&lookup::Target>,
    state: &'a LookupState,
    for_group: bool,
) -> Option<Element<'a, Msg>> {
    let mut parts = column![].spacing(SPACE_XS);
    let mut any = false;
    match state {
        LookupState::Searching { query, .. } => {
            parts = parts.push(kit_text::caption(format!("Looking up {query} on Signal…")).style(kit_text::muted));
            any = true;
        }
        _ => {
            if let Some(target) = target {
                let label = target.label();
                let title = if for_group {
                    format!("Find and add {label} on Signal")
                } else {
                    format!("Find {label} on Signal")
                };
                let hint = if for_group {
                    "Press Enter to look up and add to this group"
                } else {
                    "Press Enter to look up and start a conversation"
                };
                let action = button(
                    row![
                        icon_svg(icon_handle("lucide/user-plus"), 16),
                        column![
                            text(title).size(13).font(fonts::ui_medium()),
                            kit_text::caption(hint).style(kit_text::muted),
                        ]
                        .spacing(2),
                    ]
                    .spacing(SPACE_MD)
                    .align_y(Alignment::Center),
                )
                .on_press(Msg::ComposeLookup)
                .padding(Padding::from([SPACE_SM, SPACE_MD]))
                .width(Length::Fill)
                .style(style::action_row);
                parts = parts.push(action);
                any = true;
            }
        }
    }
    match state {
        LookupState::NotFound(query) => {
            parts = parts.push(kit_text::caption(format!("No Signal account found for {query}.")).style(kit_text::muted));
            any = true;
        }
        LookupState::Failed(why) => {
            parts = parts.push(kit_text::caption(why.as_str()).style(kit_text::danger));
            any = true;
        }
        LookupState::Idle | LookupState::Searching { .. } => {}
    }
    any.then(|| parts.into())
}

fn chat_contact_row<'a>(person: &'a Recipient, me: Id) -> Element<'a, Msg> {
    let name = display_name(person, me);
    let mut words = column![text(name.clone()).size(14)].spacing(SPACE_XS);
    if let Some(sub) = subtitle(person, me) {
        words = words.push(kit_text::caption(sub).style(kit_text::muted));
    }
    button(row![avatar(person.id, &name, AVATAR), words].spacing(SPACE_MD).align_y(Alignment::Center))
        .on_press(Msg::OpenPerson(person.id))
        .padding(Padding::from([SPACE_SM, SPACE_LG]))
        .width(Length::Fill)
        .style(style::list_row(false))
        .into()
}

fn group_contact_row<'a>(person: &'a Recipient, me: Id, selected: bool, enabled: bool) -> Element<'a, Msg> {
    let name = display_name(person, me);
    let mut words = column![text(name.clone()).size(14)].spacing(SPACE_XS).width(Length::Fill);
    if let Some(sub) = subtitle(person, me) {
        words = words.push(kit_text::caption(sub).style(kit_text::muted));
    }
    let mark: Element<'a, Msg> = if selected {
        svg(icon_handle("lucide/check"))
            .width(Length::Fixed(12.0))
            .height(Length::Fixed(12.0))
            .style(|theme: &Theme, _| svg::Style {
                color: Some(on_color(theme.extended_palette().primary.base.color)),
            })
            .into()
    } else {
        Space::new().width(12).height(12).into()
    };
    let check = container(mark).width(18).height(18).center_x(18).center_y(18).style(style::checkbox(selected));
    button(row![avatar(person.id, &name, AVATAR), words, check].spacing(SPACE_MD).align_y(Alignment::Center))
        .on_press_maybe(enabled.then_some(Msg::GroupToggleMember(person.id)))
        .padding(Padding::from([SPACE_SM, SPACE_LG]))
        .width(Length::Fill)
        .style(style::list_row(selected))
        .into()
}

#[cfg(test)]
mod tests {
    use libsignal_core::{Aci, Pni};

    use super::*;

    fn person(id: Id, aci: Option<Aci>, pni: Option<Pni>, number: Option<&str>, name: Option<&str>) -> Recipient {
        Recipient {
            id,
            aci,
            pni,
            number: number.map(str::to_owned),
            profile_key: None,
            alias: None,
            contact_name: name.map(str::to_owned),
            profile_name: None,
            profile_at: 0,
            blocked: false,
        }
    }

    #[test]
    fn contact_filtering_matches_names_formatted_numbers_pnis_and_note_to_self() {
        let me = person(1, Some(Aci::from(uuid::Uuid::from_u128(1))), None, Some("+15550100"), Some("You"));
        let ada = person(2, Some(Aci::from(uuid::Uuid::from_u128(2))), None, Some("+15550101"), Some("Ada Lovelace"));
        let pni_only = person(3, None, Some(Pni::from(uuid::Uuid::from_u128(3))), Some("+15550199"), None);
        let mut blocked = person(4, Some(Aci::from(uuid::Uuid::from_u128(4))), None, Some("+15550188"), Some("Blocked"));
        blocked.blocked = true;
        let people = vec![me, ada, pni_only, blocked];

        // New conversation includes Note to Self (last) and PNI-only contacts, excludes blocked.
        let all: Vec<Id> = filtered_contacts(&people, 1, "", true).into_iter().map(|p| p.id).collect();
        assert_eq!(all, vec![3, 2, 1]);

        // Group picker excludes Note to Self.
        let group_all: Vec<Id> = filtered_contacts(&people, 1, "", false).into_iter().map(|p| p.id).collect();
        assert_eq!(group_all, vec![3, 2]);

        // Formatted phone number matches normalized E.164.
        let by_phone: Vec<Id> = filtered_contacts(&people, 1, "555-0199", true).into_iter().map(|p| p.id).collect();
        assert_eq!(by_phone, vec![3]);

        // "note" matches Note to Self.
        let self_match: Vec<Id> = filtered_contacts(&people, 1, "note", true).into_iter().map(|p| p.id).collect();
        assert_eq!(self_match, vec![1]);
    }
}

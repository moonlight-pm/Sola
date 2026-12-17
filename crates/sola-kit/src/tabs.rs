//! Windows opened as tabs (Next, slice 2): an app with a window per tab —
//! a terminal tab, a page, an agent session — opens each window through
//! [`TabWindows::open`]. That announces the tab (`Topic::Tab`) just before
//! the window opens, so the shell can tell which window it is and keep its
//! place in the tab bar; the shell answers with the window's sola-river id
//! and whether it is on screen (`Topic::WindowPlace`, whose `tab` is the
//! key). Subscribe to `TopicKind::WindowPlace` and feed every bus message to
//! [`TabWindows::update`]. [`TabWindows::set_activity`] puts a mark on the
//! tab's row in the bar (`Topic::TabActivity`: working, or waiting on a
//! decision). [`TabWindows::open_as`] opens a window as another app — the
//! browser hosting a web app's windows — under that app's id. Subscribe
//! to `TopicKind::CloseTab` too: [`TabWindows::close_request`] names the
//! window whose tab the shell asks to close (the tab bar's stoplight), to
//! handle as that window's `CloseRequested`.

use std::collections::HashMap;

use iced::{Task, window};
use sola_bus::Message;
use sola_bus::topics::{Activity, ShowTab, Tab, TabActivity, TabOpener, Topic};

struct Entry {
    key: String,
    /// The app the window is (the process's own, or one it hosts).
    app_id: String,
    seq: u32,
    background: bool,
    /// sola-river's id, once the shell has paired it.
    river: Option<u32>,
    /// The tab's own icon ([`TabWindows::set_icon`]).
    icon: Option<String>,
    /// On screen, per the shell (a window starts shown until it says).
    shown: bool,
    /// Last [`TabActivity`] sent; `None` until the first, which is always
    /// sent so a restarted app clears what it left behind.
    activity: Option<Activity>,
}

pub struct TabWindows {
    app_id: &'static str,
    /// Windows this process has opened as tabs.
    opened: u32,
    windows: HashMap<window::Id, Entry>,
    /// The tab key each sola-river window id last carried in its
    /// `WindowPlace`, so a retraction or a tab changed away reads as that
    /// key's pair taken back.
    keys_by_river: HashMap<u32, String>,
}

impl TabWindows {
    pub fn new(app_id: &'static str) -> Self {
        Self {
            app_id,
            opened: 0,
            windows: HashMap::new(),
            keys_by_river: HashMap::new(),
        }
    }

    /// The bus key of the app's tab `id`.
    pub fn key(&self, id: &str) -> String {
        format!("{}/{id}", self.app_id)
    }

    /// Open the window of the app's tab `id`, announcing it first. A
    /// `background` tab joins its zone behind the shown one, unfocused.
    pub fn open(
        &mut self,
        id: &str,
        settings: window::Settings,
        background: bool,
    ) -> (window::Id, Task<window::Id>) {
        self.open_as(self.app_id, id, settings, background)
    }

    /// [`Self::open`], for a tab opened from the app's tab `opener`: it lands
    /// on that tab's workspace, whichever one is showing.
    pub fn open_from(
        &mut self,
        opener: &str,
        id: &str,
        settings: window::Settings,
        background: bool,
    ) -> (window::Id, Task<window::Id>) {
        let opener_key = self.key(opener);
        self.open_as_from(self.app_id, id, settings, background, &opener_key)
    }

    /// [`Self::open_as`], for a tab opened from another tab `opener_key`
    /// (full bus key `<app_id>/<tab_id>`, or `workspace:<ws_id>`): it lands
    /// on that tab's workspace, whichever one is showing.
    pub fn open_as_from(
        &mut self,
        app_id: &str,
        id: &str,
        settings: window::Settings,
        background: bool,
        opener_key: &str,
    ) -> (window::Id, Task<window::Id>) {
        let key = format!("{app_id}/{id}");
        if let Ok(mut bus) = crate::app::bus().lock() {
            if let Err(e) = bus.emit(Topic::TabOpener(TabOpener {
                key,
                opener: opener_key.to_string(),
            })) {
                tracing::warn!(tab = %id, "announce tab opener failed: {e:?}");
            }
        }
        self.open_as(app_id, id, settings, background)
    }

    /// Open tab `id`'s window as app `app_id`: the tab is that app's (its
    /// key `<app_id>/<id>`), and `settings` should carry the same Wayland
    /// app id ([`crate::app::window_settings_transparent`]).
    ///
    /// A close request from the compositor (the tab bar's close on a
    /// window, a keyboard close) reaches the app as `CloseRequested`, so it
    /// closes the tab its own way. Left to iced, the window would just go
    /// and the app, with the tab still open, would put up a new one.
    pub fn open_as(
        &mut self,
        app_id: &str,
        id: &str,
        mut settings: window::Settings,
        background: bool,
    ) -> (window::Id, Task<window::Id>) {
        settings.exit_on_close_request = false;
        self.opened += 1;
        let key = format!("{app_id}/{id}");
        // The window names its tab in its Wayland app id; sola-river takes
        // it off and tells the shell, which pairs the two exactly.
        settings.platform_specific.application_id = format!(
            "{app_id}{}{}",
            sola_bus::topics::TAB_TOKEN_SEP,
            sola_bus::topics::tab_token(&key)
        );
        announce(&tab(&key, app_id, self.opened, None, background, None));
        let (wid, task) = window::open(settings);
        self.windows.insert(
            wid,
            Entry {
                key,
                app_id: app_id.to_string(),
                seq: self.opened,
                background,
                river: None,
                icon: None,
                shown: true,
                activity: None,
            },
        );
        (wid, task)
    }

    /// The tab's window is gone (or going): retract its announcement.
    pub fn close(&mut self, window: window::Id) {
        let Some(entry) = self.windows.remove(&window) else {
            return;
        };
        if let Ok(mut bus) = crate::app::bus().lock() {
            let _ = bus.retract(Topic::Tab(tab(&entry.key, &entry.app_id, entry.seq, None, false, None)));
            if entry.activity.is_some() {
                let _ = bus.retract(Topic::TabActivity(TabActivity {
                    key: entry.key.clone(),
                    activity: Activity::Idle,
                }));
            }
        }
    }

    /// Say what the tab is doing (its row's mark in the shell's tab bar).
    /// Sent when it changes; call it as often as is convenient.
    pub fn set_activity(&mut self, window: window::Id, activity: Activity) {
        let Some(entry) = self.windows.get_mut(&window) else {
            return;
        };
        if entry.activity == Some(activity) {
            return;
        }
        entry.activity = Some(activity);
        if let Ok(mut bus) = crate::app::bus().lock() {
            let key = entry.key.clone();
            if let Err(e) = bus.emit(Topic::TabActivity(TabActivity { key, activity })) {
                tracing::warn!(key = %entry.key, "tab activity failed: {e:?}");
            }
        }
    }

    /// The tab's own icon, a picture file (a page's favicon), shown on its
    /// row in the shell's bar in place of the app's; `None`, the app's.
    /// Announced again when it changes.
    pub fn set_icon(&mut self, window: window::Id, icon: Option<String>) {
        let Some(entry) = self.windows.get_mut(&window) else {
            return;
        };
        if entry.icon == icon {
            return;
        }
        entry.icon = icon;
        announce(&tab(
            &entry.key,
            &entry.app_id,
            entry.seq,
            entry.river,
            entry.background,
            entry.icon.clone(),
        ));
    }

    /// Ask the shell to show this tab's window and focus it.
    pub fn show(&self, window: window::Id) {
        let Some(entry) = self.windows.get(&window) else {
            return;
        };
        if let Ok(mut bus) = crate::app::bus().lock() {
            let _ = bus.emit(Topic::ShowTab(ShowTab {
                key: entry.key.clone(),
            }));
        }
    }

    /// Fold one bus message (`WindowPlace` records: a window's pair with a
    /// tab, shown changes, and their retractions). A new pair is announced
    /// back with the window's id. A pair taken back (the record retracted,
    /// or its tab changed away) from a window that is still ours (sola-river
    /// lost sight of it for a moment) is shown again, as a window starts,
    /// and announced again so the shell can pair it when it is back: a page
    /// left at rest would wait for a shown that never comes. Returns true
    /// when a window's shown state changed.
    pub fn update(&mut self, msg: &Message) -> bool {
        let Some(Topic::WindowPlace(place)) = Topic::parse(msg) else {
            return false;
        };
        let now = if msg.sticky { place.tab.clone() } else { None };
        let before = if msg.sticky || self.keys_by_river.contains_key(&place.window_id) {
            self.keys_by_river.get(&place.window_id).cloned()
        } else {
            place.tab.clone()
        };
        let mut changed = false;
        if let Some(old) = before.filter(|k| Some(k) != now.as_ref()) {
            self.keys_by_river.remove(&place.window_id);
            changed |= self.pair(&old, None, true);
        }
        if let Some(key) = now {
            self.keys_by_river.insert(place.window_id, key.clone());
            changed |= self.pair(&key, Some(place.window_id), place.shown);
        }
        changed
    }

    /// Set what the shell says of `key`'s window: its river id (`None`, the
    /// pair taken back) and whether it is shown.
    fn pair(&mut self, key: &str, river: Option<u32>, shown: bool) -> bool {
        let Some(entry) = self.windows.values_mut().find(|e| e.key == key) else {
            return false;
        };
        let shown_changed = entry.shown != shown;
        entry.shown = shown;
        if entry.river != river {
            entry.river = river;
            announce(&tab(key, &entry.app_id, entry.seq, river, entry.background, entry.icon.clone()));
        }
        shown_changed
    }

    /// The window `msg` asks to close (`Topic::CloseTab`, the tab bar's
    /// stoplight), when it is one of ours: close it as its own close dot
    /// would (the app's `window::Event::CloseRequested` path).
    pub fn close_request(&self, msg: &Message) -> Option<window::Id> {
        let Some(Topic::CloseTab(key)) = Topic::parse(msg) else {
            return None;
        };
        self.windows
            .iter()
            .find(|(_, e)| e.key == key)
            .map(|(id, _)| *id)
    }

    /// sola-river's id for this window, once paired.
    pub fn river_id(&self, window: window::Id) -> Option<u32> {
        self.windows.get(&window).and_then(|e| e.river)
    }

    /// Is this window on screen? True until the shell says otherwise.
    pub fn shown(&self, window: window::Id) -> bool {
        self.windows.get(&window).is_none_or(|e| e.shown)
    }

    pub fn len(&self) -> usize {
        self.windows.len()
    }

    pub fn is_empty(&self) -> bool {
        self.windows.is_empty()
    }
}

fn tab(
    key: &str,
    app_id: &str,
    seq: u32,
    window_id: Option<u32>,
    background: bool,
    icon: Option<String>,
) -> Tab {
    Tab {
        key: key.to_string(),
        app_id: app_id.to_string(),
        pid: std::process::id(),
        seq,
        window_id,
        background,
        icon,
    }
}

fn announce(tab: &Tab) {
    if let Ok(mut bus) = crate::app::bus().lock() {
        if let Err(e) = bus.emit(Topic::Tab(tab.clone())) {
            tracing::warn!(key = %tab.key, "announce tab failed: {e:?}");
        }
    }
}

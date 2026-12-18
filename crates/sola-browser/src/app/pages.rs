//! Pages and their profiles (Next slice 5). Each desktop workspace has a
//! profile of its own; every page window on it runs that profile, in that
//! profile's helper. A page opens under the showing workspace's profile
//! (or its opener's); a page whose window lands on another workspace
//! reopens there at the same URL under that workspace's profile, in the
//! same window. A web app's page, and a pinned page, keep theirs wherever
//! they go, until Adopt Workspace gives one the showing workspace's.
//! Sessions are saved per profile.

use std::collections::HashMap;

use sola_bus::Message;
use sola_bus::topics::Topic;

use super::{App, BLANK_URL};
use crate::engine::{Cmd, Engine, TabId, TabInfo};
use crate::session;

impl<E: Engine> App<E> {
    /// Open page `id` under `profile`: its helper runs it.
    pub(super) fn open_in(&self, profile: &str, id: TabId, url: String, title: String) {
        let _ = self.cmd_tx.send(Cmd::InProfile {
            profile: profile.to_string(),
            cmd: Box::new(Cmd::OpenTab { id, url, title }),
        });
    }

    /// The profile a page runs under (its helper's, else the one chrome
    /// opened it in).
    pub(super) fn profile_of(&self, id: TabId) -> String {
        self.cached_tabs
            .iter()
            .find(|t| t.id == id)
            .map(|t| t.profile.clone())
            .filter(|p| !p.is_empty())
            .unwrap_or_else(crate::profiles::showing_profile)
    }

    /// The showing workspace's profile, when page `tab` runs another (a web
    /// app's, a pinned page's): its window's menu offers Adopt Workspace.
    pub(crate) fn adoptable(&self, tab: TabId) -> Option<String> {
        let showing = crate::profiles::showing_workspace()?;
        let want = crate::profiles::profile_for_workspace(&showing);
        (self.profile_of(tab) != want).then_some(want)
    }

    /// Adopt Workspace: page `tab` reopens in its window under the showing
    /// workspace's profile, and keeps it wherever the window goes.
    pub(crate) fn adopt_workspace(&mut self, tab: TabId) {
        if let Some(profile) = self.adoptable(tab) {
            self.reopen_in(tab, &profile);
        }
    }

    /// Fold `Workspaces` / `WindowPlace`. Pages whose workspace wants
    /// another profile reopen under it. The shell says a window's workspace
    /// only once the window is where it belongs: a restarting shell moves
    /// windows for a moment while it pairs them, and says nothing of those.
    pub(super) fn on_workspace_message(&mut self, msg: &Message) {
        match Topic::parse(msg) {
            Some(Topic::Workspaces(w)) => {
                self.workspaces = w.workspaces.clone();
                crate::profiles::adopt_workspaces(&w.workspaces, &w.showing);
            }
            Some(Topic::WindowPlace(p)) => {
                if msg.sticky {
                    match &p.workspace {
                        Some(ws) => {
                            self.window_ws.insert(p.window_id, ws.clone());
                        }
                        None => {
                            self.window_ws.remove(&p.window_id);
                        }
                    }
                    let prev_tab = self.window_tab.get(&p.window_id).cloned();
                    match p.tab {
                        Some(tab) => {
                            if let Some(old) = prev_tab.filter(|o| o != &tab) {
                                self.tab_ws.remove(&old);
                            }
                            self.window_tab.insert(p.window_id, tab.clone());
                            match p.workspace {
                                Some(ws) => {
                                    self.tab_ws.insert(tab, ws);
                                }
                                None => {
                                    self.tab_ws.remove(&tab);
                                }
                            }
                        }
                        None => {
                            if let Some(old) = self.window_tab.remove(&p.window_id) {
                                self.tab_ws.remove(&old);
                            }
                        }
                    }
                } else {
                    self.window_ws.remove(&p.window_id);
                    if let Some(old) = self.window_tab.remove(&p.window_id) {
                        self.tab_ws.remove(&old);
                    }
                    if let Some(tab) = p.tab {
                        self.tab_ws.remove(&tab);
                    }
                }
            }
            _ => return,
        }
        self.rebind_pages();
    }

    /// Resolve a caller's target `(workspace_id, shell_opener_key)` from
    /// optional explicit `--workspace` and/or auto-injected `--opener`.
    pub(crate) fn resolve_caller_target(
        &self,
        workspace: Option<&str>,
        opener: Option<&str>,
    ) -> Result<(Option<String>, Option<String>), String> {
        resolve_target_workspace(&self.workspaces, &self.tab_ws, workspace, opener)
    }

    /// Every page whose window is on a workspace with another profile
    /// reopens under that workspace's profile.
    fn rebind_pages(&mut self) {
        let moves: Vec<(TabId, String)> = self
            .cached_tabs
            .iter()
            .filter(|t| !t.profile.is_empty())
            // A web app's window keeps its profile wherever it goes.
            .filter(|t| !self.webapps.tabs.contains_key(&t.id))
            .filter_map(|t| {
                let window = self.windows.window_of(t.id)?;
                let river = self.windows.river_id(window)?;
                let ws = self.window_ws.get(&river)?;
                let want = crate::profiles::profile_for_workspace(ws);
                (want != t.profile).then_some((t.id, want))
            })
            .collect();
        for (id, profile) in moves {
            self.reopen_in(id, &profile);
        }
        self.stop_unused_helpers();
    }

    /// Stop the helper of each profile no workspace runs and nothing uses
    /// (a deleted workspace's, once its pages reopened elsewhere).
    fn stop_unused_helpers(&self) {
        let mut used = crate::profiles::workspace_profiles();
        used.push(crate::profiles::registry_active_id());
        used.extend(self.cached_tabs.iter().map(|t| t.profile.clone()));
        used.extend(self.webapps.apps.values().filter_map(|a| a.profile.clone()));
        for p in crate::profiles::list() {
            if !used.contains(&p.id) {
                let _ = self.cmd_tx.send(Cmd::DropParkedProfile { profile_id: p.id });
            }
        }
    }

    /// Reopen page `old` at its URL under `profile`, in the same window:
    /// its key (the shell's tab), place and app (a web app's) stay; its
    /// back history and form state do not.
    pub(super) fn reopen_in(&mut self, old: TabId, profile: &str) {
        let Some(at) = self.cached_tabs.iter().position(|t| t.id == old) else {
            return;
        };
        let info = self.cached_tabs[at].clone();
        let url = if info.url.is_empty() {
            BLANK_URL.to_string()
        } else {
            info.url.clone()
        };
        let new = self.engine.alloc_tab_id();
        tracing::info!(
            old = old.0,
            new = new.0,
            from = %info.profile,
            to = %profile,
            %url,
            "page reopens under another profile"
        );
        if let Some(page_id) = self.page_ids.remove(&old) {
            self.page_ids.insert(new, page_id);
        }
        if let Some(app) = self.webapps.tabs.remove(&old) {
            self.webapps.tabs.insert(new, app);
        }
        if let Some(icon) = self.page_icons.remove(&old) {
            self.page_icons.insert(new, icon);
        }
        if let Some(png) = self.webapps.favicons.remove(&old) {
            self.webapps.favicons.insert(new, png);
        }
        self.cached_tabs[at] = TabInfo {
            is_loading: url != BLANK_URL,
            profile: profile.to_string(),
            ..TabInfo::chrome(new, url.clone(), info.title.clone())
        };
        self.windows.retarget(old, new);
        // Gone for good, even if its helper lists it once more before it
        // closes (unlike `closed_tabs`, never pruned: ids are not reused).
        self.retired_tabs.insert(old);
        self.closed_tabs.insert(old);
        let _ = self.cmd_tx.send(Cmd::CloseTab(old));
        self.open_in(profile, new, url, info.title);
        if self.cached_active == old {
            self.cached_active = new;
            self.shown_active = new;
            self.active_handle
                .store(new.0, std::sync::atomic::Ordering::Relaxed);
            self.slot().present_tab(new);
            let _ = self.cmd_tx.send(Cmd::SetActiveTab(new));
        }
        self.persist_session();
    }

    /// Every page as it is now: the engine's live view merged over chrome's,
    /// so a mid-navigation `about:blank` does not stand for the URL just
    /// committed.
    pub(super) fn page_snapshot(&self) -> Vec<TabInfo> {
        let live: Vec<TabInfo> = self
            .tabs_handle
            .lock()
            .unwrap()
            .iter()
            .filter(|t| !self.retired_tabs.contains(&t.id))
            .cloned()
            .collect();
        if live.is_empty() {
            self.cached_tabs.clone()
        } else {
            super::merge_tab_snapshot(&self.cached_tabs, &live, &self.closed_tabs)
        }
    }

    /// Write each profile's session (its pages) when it changed. A profile
    /// whose last page closed this run is saved empty.
    pub fn persist_session(&mut self) {
        let tabs = self.page_snapshot();
        let mut by_profile: Vec<(String, Vec<TabInfo>)> = Vec::new();
        for t in &tabs {
            if self.offscreen_tabs.contains(&t.id) {
                continue;
            }
            self.page_id(t.id);
            let profile = if t.profile.is_empty() {
                crate::profiles::showing_profile()
            } else {
                t.profile.clone()
            };
            match by_profile.iter_mut().find(|(p, _)| *p == profile) {
                Some((_, list)) => list.push(t.clone()),
                None => by_profile.push((profile, vec![t.clone()])),
            }
        }
        // Profiles saved before whose pages are all gone now.
        let emptied: Vec<String> = self
            .session_fp
            .keys()
            .filter(|p| !by_profile.iter().any(|(q, _)| q == *p))
            .cloned()
            .collect();
        for profile in emptied {
            by_profile.push((profile, Vec::new()));
        }
        for (profile, list) in by_profile {
            let session = if list.is_empty() {
                session::BrowserSession::default()
            } else {
                let active = if list.iter().any(|t| t.id == self.cached_active) {
                    self.cached_active
                } else {
                    list[0].id
                };
                session::session_from_tabs(
                    &list,
                    active,
                    &self.recently_closed,
                    &self.page_ids,
                    &self.webapps.tabs,
                )
            };
            let fp = session::fingerprint(&session);
            if self.session_fp.get(&profile) == Some(&fp) {
                continue;
            }
            session.save_to(&crate::profiles::session_path_for(&profile));
            self.session_fp.insert(profile, fp);
        }
    }
}

/// Which profiles' saved pages open at start: the workspaces', and the
/// registry's active one. A deleted workspace's profile keeps its pages
/// saved, unopened.
pub fn boot_profiles() -> Vec<String> {
    let mut out = vec![crate::profiles::registry_active_id()];
    for p in crate::profiles::workspace_profiles() {
        if !out.contains(&p) {
            out.push(p);
        }
    }
    out.retain(|p| !p.is_empty());
    out
}

/// The pages to open at start, each with its profile, and which is active
/// (the active profile's saved active page; a URL given on the command line
/// opens last and is active).
pub fn boot_pages(
    argv_url: Option<String>,
    default_url: &str,
) -> (Vec<(String, session::SessionTab)>, usize, Vec<session::ClosedTab>) {
    let profiles = boot_profiles();
    let active_profile = profiles.first().cloned().unwrap_or_default();
    let mut pages = Vec::new();
    let mut active = 0;
    let mut closed = Vec::new();
    for profile in &profiles {
        let saved = session::BrowserSession::load_from(&crate::profiles::session_path_for(profile));
        let is_active = *profile == active_profile;
        if is_active {
            closed = saved.closed.clone();
        }
        let argv = if is_active { argv_url.clone() } else { None };
        // Only the active profile gets a default page when it has none.
        if saved.tabs.is_empty() && argv.is_none() && !is_active {
            continue;
        }
        let start = pages.len();
        let (tabs, index) = saved.bootstrap(argv, default_url);
        if is_active {
            active = start + index;
        }
        pages.extend(tabs.into_iter().map(|t| (profile.clone(), t)));
    }
    (pages, active, closed)
}

/// Page profile tallies, for logs.
pub fn count_by_profile(pages: &[(String, session::SessionTab)]) -> HashMap<String, usize> {
    let mut out = HashMap::new();
    for (p, _) in pages {
        *out.entry(p.clone()).or_insert(0) += 1;
    }
    out
}

/// Pure resolver for caller workspace/opener targeting.
///
/// Returns `(target_workspace_id, shell_opener_key)`:
/// - Explicit `workspace` matches by id, case-insensitive name, or 1-based index.
///   When `opener` is already on that workspace it is kept so the new window
///   opens right beside the caller; otherwise `workspace:<id>` targets the
///   workspace directly (even if empty).
/// - Without `workspace`, `opener` resolves its workspace from `tab_ws` (from
///   `Topic::WindowPlace`) and passes `opener` straight through to the shell.
pub(crate) fn resolve_target_workspace(
    workspaces: &[sola_bus::topics::Workspace],
    tab_ws: &HashMap<String, String>,
    workspace: Option<&str>,
    opener: Option<&str>,
) -> Result<(Option<String>, Option<String>), String> {
    let opener = opener.map(str::trim).filter(|s| !s.is_empty());
    if let Some(raw_ws) = workspace.map(str::trim).filter(|s| !s.is_empty()) {
        let matched = find_workspace(workspaces, raw_ws).ok_or_else(|| {
            if workspaces.is_empty() {
                format!("unknown workspace {raw_ws}")
            } else {
                let names: Vec<String> = workspaces
                    .iter()
                    .enumerate()
                    .map(|(i, w)| format!("{}: {} ({})", i + 1, w.name, w.id))
                    .collect();
                format!("unknown workspace {raw_ws} (known: {})", names.join(", "))
            }
        })?;
        let shell_opener = match opener {
            Some(op) if tab_ws.get(op).map(String::as_str) == Some(matched.id.as_str()) => {
                Some(op.to_string())
            }
            _ => Some(format!("workspace:{}", matched.id)),
        };
        return Ok((Some(matched.id.clone()), shell_opener));
    }
    if let Some(op) = opener {
        let ws = tab_ws.get(op).cloned();
        return Ok((ws, Some(op.to_string())));
    }
    Ok((None, None))
}

fn find_workspace<'a>(
    workspaces: &'a [sola_bus::topics::Workspace],
    query: &str,
) -> Option<&'a sola_bus::topics::Workspace> {
    if let Some(w) = workspaces.iter().find(|w| w.id == query) {
        return Some(w);
    }
    if let Some(w) = workspaces
        .iter()
        .find(|w| w.name.eq_ignore_ascii_case(query))
    {
        return Some(w);
    }
    if let Ok(n) = query.parse::<usize>() {
        if n >= 1 {
            return workspaces.get(n - 1);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use sola_bus::topics::Workspace;

    fn sample_workspaces() -> Vec<Workspace> {
        vec![
            Workspace {
                id: "main".into(),
                name: "Main".into(),
            },
            Workspace {
                id: "ws-2".into(),
                name: "Work".into(),
            },
        ]
    }

    #[test]
    fn resolves_opener_workspace_from_tab_ws() {
        let ws = sample_workspaces();
        let mut tab_ws = HashMap::new();
        tab_ws.insert("sola-projects/ws-agent".into(), "ws-2".into());
        let (target_ws, opener) =
            resolve_target_workspace(&ws, &tab_ws, None, Some("sola-projects/ws-agent")).unwrap();
        assert_eq!(target_ws.as_deref(), Some("ws-2"));
        assert_eq!(opener.as_deref(), Some("sola-projects/ws-agent"));
    }

    #[test]
    fn resolves_explicit_workspace_by_id_name_or_number() {
        let ws = sample_workspaces();
        let mut tab_ws = HashMap::new();
        tab_ws.insert("sola-projects/ws-agent".into(), "ws-2".into());

        // Matches by 1-based number; keeps opener when it's on the same workspace.
        let (t, op) =
            resolve_target_workspace(&ws, &tab_ws, Some("2"), Some("sola-projects/ws-agent"))
                .unwrap();
        assert_eq!(t.as_deref(), Some("ws-2"));
        assert_eq!(op.as_deref(), Some("sola-projects/ws-agent"));

        // Explicit workspace overrides an opener on another workspace.
        let (t, op) =
            resolve_target_workspace(&ws, &tab_ws, Some("main"), Some("sola-projects/ws-agent"))
                .unwrap();
        assert_eq!(t.as_deref(), Some("main"));
        assert_eq!(op.as_deref(), Some("workspace:main"));

        // Matches by case-insensitive name with no opener.
        let (t, op) = resolve_target_workspace(&ws, &tab_ws, Some("work"), None).unwrap();
        assert_eq!(t.as_deref(), Some("ws-2"));
        assert_eq!(op.as_deref(), Some("workspace:ws-2"));

        // Unknown workspace returns a clear error listing known workspaces.
        let err = resolve_target_workspace(&ws, &tab_ws, Some("nope"), None).unwrap_err();
        assert!(err.contains("unknown workspace nope"), "{err}");
        assert!(err.contains("Work"), "{err}");
    }
}

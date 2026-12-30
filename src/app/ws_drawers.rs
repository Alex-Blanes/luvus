//! The WORKSPACES dock's two drawers below the open workspaces (this fork):
//! **Pinned** keeps closed workspaces the user had pinned, for good; **History**
//! lists the most recently closed ones. Both are per session and saved with it:
//! History is a view of the session's `closed_workspace_paths`, Pinned is
//! `pinned_closed_workspaces`. The server renders the sidebar, so none of this
//! crosses the client protocol.
//!
//! Pinned also keeps agent conversations, by session id: the row goes to the
//! pane running it, or resumes it when none is.
//!
//! A row whose folder holds old agent conversations unfolds to list them, and
//! clicking one reopens the workspace resuming it. They are read from disk on a
//! worker, and only for the rows of an unfolded drawer.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use super::{ws_name, App};
use crate::agent::SessionInfo;
use crate::i18n::Catalog;
use crate::ids::PaneId;
use crate::persist::{ClosedWorkspace, PinnedConversation};
use crate::platform::same_path;

/// Rows the History drawer shows at most.
pub(crate) const WS_HISTORY_MAX: usize = 10;
/// Conversations listed under one row at most.
const WS_CONVERSATIONS_MAX: usize = 5;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum WsDrawer {
    Pinned,
    History,
}

impl WsDrawer {
    pub(crate) const ALL: [WsDrawer; 2] = [WsDrawer::Pinned, WsDrawer::History];

    /// Its key in `config.collapsed_docks`, beside the docks' own fold state.
    /// History starts folded, so its key records the opposite: unfolded.
    pub(crate) fn fold_id(self) -> &'static str {
        match self {
            WsDrawer::Pinned => "workspaces.pinned",
            WsDrawer::History => "workspaces.history.open",
        }
    }
}

/// What a click on a drawer cell does.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum WsDrawerHit {
    Toggle(WsDrawer),
    Open(PathBuf),
    /// Fold or unfold a row's conversations.
    Unfold(PathBuf),
    /// Reopen the folder resuming that session id.
    Resume(PathBuf, String),
    Pin(PathBuf),
    Remove(WsDrawer, PathBuf),
    /// Pin that session id, one of the folder's conversations.
    PinConversation(PathBuf, String),
    UnpinConversation(String),
    /// Go to the pinned conversation, resuming it when no pane runs it.
    OpenConversation(String),
}

/// The old conversations of the folders in the drawers, as last read from disk.
#[derive(Default)]
pub(crate) struct WsConversations {
    by_folder: HashMap<PathBuf, Vec<SessionInfo>>,
    titles: HashMap<String, String>,
    /// The local time zone, looked up by the scan so drawing never does.
    zone: Option<jiff::tz::TimeZone>,
    /// The one row showing its conversations.
    unfolded: Option<PathBuf>,
    /// Folders of the last scan; a different set on screen asks for another.
    scanned: Vec<PathBuf>,
    inflight: bool,
}

impl App {
    /// Read the conversations of the folders in the unfolded drawers, on a
    /// worker, when those folders are not the ones already read.
    pub(super) fn scan_ws_conversations(&mut self, clients_attached: bool) {
        if !clients_attached || self.ws_conversations.inflight {
            return;
        }
        let folders: Vec<PathBuf> = WsDrawer::ALL
            .into_iter()
            .filter(|drawer| !self.ws_drawer_folded(*drawer))
            .flat_map(|drawer| self.ws_drawer_rows(drawer))
            .map(|(_, folder)| folder)
            .collect();
        if folders == self.ws_conversations.scanned {
            return;
        }
        if folders.is_empty() {
            self.ws_conversations.scanned.clear();
            return;
        }
        let wanted = folders.clone();
        let started = self.io_jobs.submit_parallel(self.app_tx.clone(), move |_| {
            let (by_folder, titles) = crate::agent::conversations(&wanted, WS_CONVERSATIONS_MAX);
            let zone = jiff::tz::TimeZone::system();
            Box::new(move |app| {
                let state = &mut app.ws_conversations;
                state.by_folder = by_folder;
                state.titles = titles;
                state.zone = Some(zone);
                state.inflight = false;
                true
            })
        });
        if started.is_ok() {
            self.ws_conversations.scanned = folders;
            self.ws_conversations.inflight = true;
        }
    }

    /// A row's conversations, newest first, without those running in a pane.
    pub(crate) fn ws_conversations_in(&self, folder: &Path) -> Vec<SessionInfo> {
        let Some(found) = self.ws_conversations.by_folder.get(folder) else {
            return Vec::new();
        };
        let live = self.live_session_ids(found);
        found
            .iter()
            .filter(|s| !live.contains(&s.session_id))
            .cloned()
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn set_ws_conversations_for_test(
        &mut self,
        folder: &Path,
        found: Vec<(SessionInfo, Option<&str>)>,
    ) {
        for (session, title) in &found {
            if let Some(title) = title {
                self.ws_conversations
                    .titles
                    .insert(session.session_id.clone(), title.to_string());
            }
        }
        let sessions = found.into_iter().map(|(session, _)| session).collect();
        self.ws_conversations
            .by_folder
            .insert(folder.into(), sessions);
    }

    pub(crate) fn ws_conversations_unfolded(&self, folder: &Path) -> bool {
        self.ws_conversations.unfolded.as_deref() == Some(folder)
    }

    pub(crate) fn ws_conversation_title(&self, s: &SessionInfo) -> Option<&str> {
        self.agent_row_title_for_session(&s.agent, &s.session_id)
            .or_else(|| {
                self.ws_conversations
                    .titles
                    .get(&s.session_id)
                    .or_else(|| self.session_titles.get(&s.session_id))
                    .map(String::as_str)
            })
    }

    /// When a conversation was last active, in local time: `19:40`,
    /// `yesterday 19:40`, `Dec 8`, `Dec 8 2025`.
    pub(crate) fn ws_conversation_when(&self, s: &SessionInfo) -> String {
        let zone = self.ws_conversations.zone.as_ref();
        when_label(
            s.updated,
            SystemTime::now(),
            zone.unwrap_or(&jiff::tz::TimeZone::UTC),
            self.catalog,
        )
    }

    /// Reopen `folder` with its first pane resuming that conversation.
    fn resume_ws_conversation(&mut self, folder: PathBuf, session_id: &str) {
        // Gone when it went live, or the folder was opened, since the last frame.
        let Some(s) = self
            .ws_conversations_in(&folder)
            .into_iter()
            .find(|s| s.session_id == session_id)
            .filter(|_| !self.workspaces.iter().any(|w| same_path(&w.cwd, &folder)))
        else {
            return;
        };
        self.reopen_workspace_resuming(folder, &s);
    }

    fn reopen_workspace_resuming(&mut self, folder: PathBuf, s: &SessionInfo) {
        let Some(resume) = crate::agent::resume_command(&s.agent, &s.session_id) else {
            return;
        };
        self.sidebar_focus = None;
        if self.create_workspace_at_with_focus(folder.clone(), true, Some(&resume)) {
            crate::persist::remember_workspace(&folder);
            self.bind_resumed(self.layout().focus, s);
        }
    }

    /// Whether any agent is pinned: lets the AGENTS dock skip a sort per frame.
    pub(crate) fn has_agent_pins(&self) -> bool {
        !self.pinned_agents.is_empty() || !self.pinned_conversations.is_empty()
    }

    pub(crate) fn agent_pinned(&self, pane: PaneId) -> bool {
        self.pinned_agents.contains(&pane)
            || self
                .status
                .get(&pane)
                .and_then(|status| status.agent_session.as_ref())
                .is_some_and(|session| self.conversation_pinned(&session.session_id))
    }

    pub(crate) fn conversation_pinned(&self, session_id: &str) -> bool {
        self.pinned_conversations
            .iter()
            .any(|p| p.session_id == session_id)
    }

    pub(super) fn pin_agent(&mut self, pane: PaneId) {
        self.pinned_agents.insert(pane);
        self.keep_agent_pins(&[]);
    }

    pub(super) fn unpin_agent(&mut self, pane: PaneId) {
        self.pinned_agents.remove(&pane);
        let session = self.status.get(&pane).and_then(|s| s.agent_session.clone());
        if let Some(session) = session {
            self.unpin_conversation(&session.session_id);
        }
    }

    /// Move the pins of live agents to their conversations, for those known by
    /// now, and refresh the pinned titles from `seen`, `(session id, title)`.
    pub(super) fn keep_agent_pins(&mut self, seen: &[(String, String)]) {
        let found: Vec<(PaneId, SessionInfo)> = self
            .pinned_agents
            .iter()
            .filter_map(|id| {
                let session = self.status.get(id)?.agent_session.as_ref()?;
                crate::agent::resume_command(&session.agent, &session.session_id)?;
                let s = SessionInfo {
                    agent: session.agent.clone(),
                    session_id: session.session_id.clone(),
                    cwd: self.panes.get(id)?.cwd.clone(),
                    updated: SystemTime::now(),
                };
                Some((*id, s))
            })
            .collect();
        for (id, session) in found {
            self.pinned_agents.remove(&id);
            self.pin_conversation(&session);
            if let Some(title) = self.pane_title(id) {
                self.pinned_conversations[0].title = title;
            }
        }
        for pinned in &mut self.pinned_conversations {
            if let Some((_, title)) = seen.iter().find(|(id, _)| *id == pinned.session_id) {
                pinned.title.clone_from(title);
            }
        }
    }

    /// Put a conversation at the top of the pinned ones. One from the AGENTS
    /// history may have no title yet: a worker looks for it on disk.
    pub(super) fn pin_conversation(&mut self, s: &SessionInfo) {
        let title = self
            .ws_conversation_title(s)
            .unwrap_or_default()
            .to_string();
        if title.is_empty() {
            let s = s.clone();
            // With no worker free the row keeps showing the agent and folder.
            let _ = self.io_jobs.submit_parallel(self.app_tx.clone(), move |_| {
                let found = crate::agent::conversation_title(&s);
                Box::new(move |app| {
                    let pinned = app
                        .pinned_conversations
                        .iter_mut()
                        .find(|p| p.session_id == s.session_id && p.title.is_empty());
                    let (Some(pinned), Some(title)) = (pinned, found) else {
                        return false;
                    };
                    pinned.title = title;
                    app.session_dirty = true;
                    true
                })
            });
        }
        self.pinned_conversations
            .retain(|p| p.session_id != s.session_id);
        self.pinned_conversations.insert(
            0,
            PinnedConversation {
                agent: s.agent.clone(),
                session_id: s.session_id.clone(),
                cwd: s.cwd.clone(),
                title,
            },
        );
        self.session_dirty = true;
        self.persist_session_now = true;
    }

    pub(super) fn unpin_conversation(&mut self, session_id: &str) {
        self.pinned_conversations
            .retain(|p| p.session_id != session_id);
        self.session_dirty = true;
        self.persist_session_now = true;
    }

    fn open_pinned_conversation(&mut self, session_id: &str) {
        let live = self.status.iter().find(|(id, status)| {
            self.panes.contains_key(id)
                && status
                    .agent_session
                    .as_ref()
                    .is_some_and(|s| s.session_id == session_id)
        });
        if let Some((&pane, _)) = live {
            self.sidebar_focus = None;
            self.focus_pane_global(pane);
            return;
        }
        let Some(s) = self
            .pinned_conversations
            .iter()
            .find(|p| p.session_id == session_id)
            .map(|p| SessionInfo {
                agent: p.agent.clone(),
                session_id: p.session_id.clone(),
                cwd: p.cwd.clone(),
                updated: SystemTime::now(),
            })
        else {
            return;
        };
        if !self.workspaces.iter().any(|w| same_path(&w.cwd, &s.cwd)) {
            self.reopen_workspace_resuming(s.cwd.clone(), &s);
            return;
        }
        // Resuming takes a row of the AGENTS history, which only lists the most
        // recent conversations: one pinned long ago may not be there.
        let listed = self
            .resumable
            .iter()
            .position(|r| r.session_id == s.session_id);
        let row = listed.unwrap_or_else(|| {
            self.resumable.push(s);
            self.resumable.len() - 1
        });
        self.sidebar_focus = None;
        self.resume_session(row);
    }

    /// A drawer's rows as `(name, folder)`, newest first.
    pub(crate) fn ws_drawer_rows(&self, drawer: WsDrawer) -> Vec<(String, PathBuf)> {
        match drawer {
            WsDrawer::Pinned => self
                .pinned_closed_workspaces
                .iter()
                .map(|w| (w.name.clone(), w.cwd.clone()))
                .collect(),
            WsDrawer::History => self
                .closed_workspace_paths
                .iter()
                .rev()
                .filter(|p| !self.is_pinned_closed(p) && !self.is_hidden_from_history(p))
                .take(WS_HISTORY_MAX)
                .map(|p| (ws_name(p), p.clone()))
                .collect(),
        }
    }

    pub(crate) fn ws_drawer_folded(&self, drawer: WsDrawer) -> bool {
        self.collapsed_docks.contains(drawer.fold_id()) != (drawer == WsDrawer::History)
    }

    fn is_hidden_from_history(&self, path: &Path) -> bool {
        self.hidden_history_paths.iter().any(|h| same_path(h, path))
    }

    /// A reopened folder shows up in History again the next time it closes.
    pub(super) fn unhide_from_history(&mut self, path: &Path) {
        let before = self.hidden_history_paths.len();
        self.hidden_history_paths.retain(|h| !same_path(h, path));
        if self.hidden_history_paths.len() != before {
            self.session_dirty = true;
        }
    }

    fn is_pinned_closed(&self, path: &Path) -> bool {
        self.pinned_closed_workspaces
            .iter()
            .any(|w| same_path(&w.cwd, path))
    }

    pub(crate) fn click_ws_drawer(&mut self, hit: WsDrawerHit) {
        match hit {
            WsDrawerHit::Toggle(drawer) => self.toggle_fold_id(drawer.fold_id()),
            WsDrawerHit::Open(path) => {
                self.sidebar_focus = None;
                self.open_workspace_at(path);
            }
            WsDrawerHit::Unfold(path) => {
                let state = &mut self.ws_conversations;
                state.unfolded = (state.unfolded.as_ref() != Some(&path)).then_some(path);
                // Read again: what is listed may have moved on outside luvus.
                state.scanned.clear();
            }
            WsDrawerHit::Resume(path, session_id) => {
                self.resume_ws_conversation(path, &session_id);
            }
            WsDrawerHit::PinConversation(path, session_id) => {
                let found = self.ws_conversations_in(&path);
                if let Some(s) = found.iter().find(|s| s.session_id == session_id) {
                    self.pin_conversation(s);
                }
            }
            WsDrawerHit::UnpinConversation(session_id) => self.unpin_conversation(&session_id),
            WsDrawerHit::OpenConversation(session_id) => {
                self.open_pinned_conversation(&session_id);
            }
            WsDrawerHit::Pin(path) => {
                let name = ws_name(&path);
                self.keep_pinned_closed(name, path);
            }
            // Unpinned, it falls back into History (its path is still closed).
            WsDrawerHit::Remove(WsDrawer::Pinned, path) => {
                self.pinned_closed_workspaces
                    .retain(|w| !same_path(&w.cwd, &path));
                self.unhide_from_history(&path);
                self.session_dirty = true;
                self.persist_session_now = true;
            }
            // Only hides the row: `closed_workspace_paths` keeps it, so an
            // attach from that folder still won't reopen it on its own.
            WsDrawerHit::Remove(WsDrawer::History, path) => {
                let closed = &self.closed_workspace_paths;
                self.hidden_history_paths
                    .retain(|h| closed.iter().any(|c| same_path(c, h)));
                self.hidden_history_paths.push(path);
                self.session_dirty = true;
                self.persist_session_now = true;
            }
        }
    }

    /// Put a closed workspace at the top of Pinned.
    pub(super) fn keep_pinned_closed(&mut self, name: String, cwd: PathBuf) {
        remember_pinned_closed(&mut self.pinned_closed_workspaces, name, cwd);
        self.session_dirty = true;
        self.persist_session_now = true;
    }

    /// Opening a folder that sits in Pinned takes it out, so the new workspace
    /// gets its old name and pin back.
    pub(super) fn take_pinned_closed(&mut self, cwd: &Path) -> Option<ClosedWorkspace> {
        let i = self
            .pinned_closed_workspaces
            .iter()
            .position(|w| same_path(&w.cwd, cwd))?;
        self.session_dirty = true;
        Some(self.pinned_closed_workspaces.remove(i))
    }
}

/// Also used by the snapshot taken while a close waits for its save.
pub(crate) fn remember_pinned_closed(
    pinned: &mut Vec<ClosedWorkspace>,
    name: String,
    cwd: PathBuf,
) {
    pinned.retain(|w| !same_path(&w.cwd, &cwd));
    pinned.insert(0, ClosedWorkspace { name, cwd });
}

fn when_label(at: SystemTime, now: SystemTime, zone: &jiff::tz::TimeZone, cat: &Catalog) -> String {
    let local = |time| {
        jiff::Timestamp::try_from(time).map(|instant| instant.to_zoned(zone.clone()).datetime())
    };
    let (Ok(at), Ok(now)) = (local(at), local(now)) else {
        return String::new();
    };
    let clock = format!("{:02}:{:02}", at.hour(), at.minute());
    if at.date() == now.date() {
        return clock;
    }
    if now.date().yesterday().is_ok_and(|day| day == at.date()) {
        return format!("{} {clock}", cat.ws_yesterday);
    }
    let day = cat.ws_day_of_month[at.month() as usize - 1].replace("{d}", &at.day().to_string());
    if at.year() == now.year() {
        day
    } else {
        format!("{day} {}", at.year())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app() -> App {
        let (tx, _rx) = std::sync::mpsc::channel();
        App::new(80, 24, tx).unwrap()
    }

    fn dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("luvus-ws-drawer-{}-{tag}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn closing_fills_history_and_a_pinned_close_goes_to_pinned() {
        let _env = crate::persist::test_env("ws-drawers-close");
        let mut app = app();
        let (a, b) = (dir("a"), dir("b"));
        assert!(app.open_workspace_at(a.clone()));
        assert!(app.open_workspace_at(b.clone()));
        let ib = app.workspaces.iter().position(|w| w.cwd == b).unwrap();
        app.rename_workspace(ib, "bee").unwrap();
        app.set_workspace_pinned(ib, true).unwrap();

        let ia = app.workspaces.iter().position(|w| w.cwd == a).unwrap();
        app.close_workspace(ia);
        let ib = app.workspaces.iter().position(|w| w.cwd == b).unwrap();
        app.close_workspace(ib);

        let history = app.ws_drawer_rows(WsDrawer::History);
        assert_eq!(
            history,
            vec![(ws_name(&a), a.clone())],
            "pinned one not in History"
        );
        assert_eq!(
            app.ws_drawer_rows(WsDrawer::Pinned),
            vec![("bee".to_string(), b.clone())]
        );

        // Reopening from Pinned restores the name and the pin, and empties the drawer.
        app.click_ws_drawer(WsDrawerHit::Open(b.clone()));
        let ws = app.workspaces.iter().find(|w| w.cwd == b).unwrap();
        assert_eq!(ws.name, "bee");
        assert!(ws.pinned);
        assert!(app.ws_drawer_rows(WsDrawer::Pinned).is_empty());

        // Pin from History, unpin back into it, then forget it.
        app.click_ws_drawer(WsDrawerHit::Pin(a.clone()));
        assert!(app.ws_drawer_rows(WsDrawer::History).is_empty());
        assert_eq!(app.ws_drawer_rows(WsDrawer::Pinned).len(), 1);
        app.click_ws_drawer(WsDrawerHit::Remove(WsDrawer::Pinned, a.clone()));
        assert_eq!(app.ws_drawer_rows(WsDrawer::History).len(), 1);
        app.click_ws_drawer(WsDrawerHit::Remove(WsDrawer::History, a.clone()));
        assert!(app.ws_drawer_rows(WsDrawer::History).is_empty());
        assert!(
            app.automatic_workspace_open_is_suppressed(&a),
            "hiding a History row keeps the closed-on-purpose record"
        );

        // Reopened and closed again, it is back in History.
        app.click_ws_drawer(WsDrawerHit::Open(a.clone()));
        let ia = app.workspaces.iter().position(|w| w.cwd == a).unwrap();
        app.close_workspace(ia);
        assert_eq!(app.ws_drawer_rows(WsDrawer::History).len(), 1);
    }

    #[test]
    fn history_starts_folded_and_pinned_open() {
        let _env = crate::persist::test_env("ws-drawers-fold");
        let mut app = app();
        assert!(!app.ws_drawer_folded(WsDrawer::Pinned));
        assert!(app.ws_drawer_folded(WsDrawer::History));
        app.click_ws_drawer(WsDrawerHit::Toggle(WsDrawer::History));
        assert!(!app.ws_drawer_folded(WsDrawer::History));
        assert!(app
            .config
            .collapsed_docks
            .contains(&WsDrawer::History.fold_id().to_string()));
    }

    #[test]
    fn history_is_newest_first_and_capped() {
        let _env = crate::persist::test_env("ws-drawers-cap");
        let mut app = app();
        app.closed_workspace_paths = (0..WS_HISTORY_MAX + 3)
            .map(|i| PathBuf::from(format!("/p{i}")))
            .collect();
        let rows = app.ws_drawer_rows(WsDrawer::History);
        assert_eq!(rows.len(), WS_HISTORY_MAX);
        assert_eq!(
            rows[0].1,
            PathBuf::from(format!("/p{}", WS_HISTORY_MAX + 2))
        );
    }

    #[test]
    fn pinned_closed_workspaces_survive_a_session_round_trip() {
        let _env = crate::persist::test_env("ws-drawers-roundtrip");
        let mut app = app();
        app.keep_pinned_closed("keep".into(), PathBuf::from("/keep"));
        app.hidden_history_paths = vec![PathBuf::from("/gone")];
        let json = serde_json::to_string(&crate::persist::snapshot(&app)).unwrap();
        let snap: crate::persist::SessionSnapshot = serde_json::from_str(&json).unwrap();
        let (tx, _rx) = std::sync::mpsc::channel();
        let restored = App::from_snapshot(snap, tx).expect("restore");
        assert_eq!(
            restored.pinned_closed_workspaces,
            app.pinned_closed_workspaces
        );
        assert_eq!(restored.hidden_history_paths, app.hidden_history_paths);
    }

    /// A close that waits for its save (an OSC 7577 command to forget) is written
    /// before the workspace goes; that snapshot must already know the pin.
    #[test]
    fn a_pinned_close_waiting_for_its_save_is_saved_as_pinned() {
        let _env = crate::persist::test_env("ws-drawers-pending-close");
        let mut app = app();
        app.workspaces[0].pinned = true;
        let (id, cwd) = (app.layout().focus, app.workspaces[0].cwd.clone());
        app.panes[&id].resume().lock().unwrap().may_be_saved = true;
        app.close_workspace(0);
        assert!(app.closing_panes().contains(&id), "the close is waiting");
        assert!(app.pinned_closed_workspaces.is_empty());
        let snap = crate::persist::snapshot(&app);
        assert_eq!(snap.pinned_closed_workspaces[0].cwd, cwd);
        app.drain_io_jobs();
    }

    #[test]
    fn when_label_reads_as_people_say_it() {
        let at = |text: &str| SystemTime::from(text.parse::<jiff::Timestamp>().unwrap());
        // A fixed +01:00, so 23:30Z already belongs to the next local day.
        let zone = jiff::tz::TimeZone::fixed(jiff::tz::offset(1));
        let es = crate::i18n::by_code("es");
        let when = |text: &str| when_label(at(text), at("2026-12-24T10:00:00Z"), &zone, es);
        assert_eq!(when("2026-12-24T08:05:00Z"), "09:05");
        assert_eq!(when("2026-12-22T23:30:00Z"), "ayer 00:30");
        assert_eq!(when("2026-12-22T18:40:00Z"), "22 dic");
        assert_eq!(when("2025-12-08T18:40:00Z"), "8 dic 2025");
        for code in crate::i18n::LANGS {
            let cat = crate::i18n::by_code(code);
            assert!(!cat.ws_yesterday.is_empty());
            assert!(cat.ws_day_of_month.iter().all(|m| m.contains("{d}")));
        }
    }

    /// Restores `$CLAUDE_CONFIG_DIR`; the caller holds `test_env`'s lock.
    struct ClaudeDir(Option<std::ffi::OsString>);
    impl Drop for ClaudeDir {
        fn drop(&mut self) {
            match self.0.take() {
                Some(dir) => std::env::set_var("CLAUDE_CONFIG_DIR", dir),
                None => std::env::remove_var("CLAUDE_CONFIG_DIR"),
            }
        }
    }

    #[test]
    fn a_closed_workspace_reopens_resuming_an_old_conversation() {
        let _env = crate::persist::test_env("ws-drawers-resume");
        let _claude = ClaudeDir(std::env::var_os("CLAUDE_CONFIG_DIR"));
        let store = crate::persist::config_dir().join("claude");
        std::env::set_var("CLAUDE_CONFIG_DIR", &store);
        let work = dir("resume");
        #[cfg(unix)]
        let work = work.canonicalize().unwrap();
        let encoded = work
            .to_string_lossy()
            .replace(|c: char| !c.is_ascii_alphanumeric(), "-");
        let project = store.join("projects").join(encoded);
        std::fs::create_dir_all(&project).unwrap();
        for id in ["one", "two"] {
            std::fs::write(
                project.join(format!("{id}.jsonl")),
                format!("{{\"type\":\"ai-title\",\"aiTitle\":\"title {id}\"}}\n"),
            )
            .unwrap();
        }

        let (tx, rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        // The resumed command is typed into a shell that ignores it.
        #[cfg(unix)]
        {
            app.config.shell = "/bin/cat".into();
        }
        // Pinned before any scan: its title is read from disk.
        app.pin_conversation(&SessionInfo {
            agent: "claude".into(),
            session_id: "one".into(),
            cwd: work.clone(),
            updated: SystemTime::now(),
        });
        while app.pinned_conversations[0].title.is_empty() {
            app.handle_event(rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap());
        }
        assert_eq!(app.pinned_conversations[0].title, "title one");

        app.keep_pinned_closed("mine".into(), work.clone());
        let scan = |app: &mut App| {
            app.scan_ws_conversations(true);
            assert!(app.ws_conversations.inflight, "a scan started");
            while app.ws_conversations.inflight {
                app.handle_event(rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap());
            }
        };
        app.scan_ws_conversations(false);
        assert!(!app.ws_conversations.inflight, "nobody is looking");
        scan(&mut app);
        app.scan_ws_conversations(true);
        assert!(
            !app.ws_conversations.inflight,
            "the same rows are not read again"
        );

        let found = app.ws_conversations_in(&work);
        assert_eq!(found.len(), 2);
        assert_eq!(
            app.ws_conversation_title(&found[0]),
            Some(format!("title {}", found[0].session_id).as_str())
        );

        // Unfolding reads them again; unfolding the same row twice folds it.
        app.click_ws_drawer(WsDrawerHit::Unfold(work.clone()));
        assert!(app.ws_conversations_unfolded(&work));
        scan(&mut app);
        app.click_ws_drawer(WsDrawerHit::Unfold(work.clone()));
        assert!(!app.ws_conversations_unfolded(&work));

        // One already running in a pane is neither listed nor resumed again.
        let pane = app.layout().focus;
        app.status.get_mut(&pane).unwrap().agent_session = Some(crate::app::AgentSession {
            agent: "claude".into(),
            session_id: "two".into(),
        });
        assert_eq!(app.ws_conversations_in(&work).len(), 1);
        let open = app.workspaces.len();
        app.click_ws_drawer(WsDrawerHit::Resume(work.clone(), "two".into()));
        assert_eq!(app.workspaces.len(), open);

        // Even when resumed sessions go to the active workspace, this one
        // reopens its own, with the name and the pin it had.
        app.config.layout.resume_in_new_workspace = false;
        app.click_ws_drawer(WsDrawerHit::Resume(work.clone(), "one".into()));
        assert_eq!(app.workspaces.len(), open + 1);
        let ws = app.ws();
        assert_eq!((ws.name.as_str(), ws.pinned), ("mine", true));
        assert_eq!((&ws.cwd, ws.tabs.len()), (&work, 1));
        let status = &app.status[&app.layout().focus];
        assert_eq!(status.agent, "claude");
        assert_eq!(status.agent_session.as_ref().unwrap().session_id, "one");
        assert!(app.ws_drawer_rows(WsDrawer::Pinned).is_empty());
    }

    fn claude(session_id: &str) -> crate::app::AgentSession {
        crate::app::AgentSession {
            agent: "claude".into(),
            session_id: session_id.into(),
        }
    }

    #[test]
    fn a_pinned_agent_stays_pinned_by_its_conversation() {
        let _env = crate::persist::test_env("ws-drawers-pin-agent");
        let mut app = app();
        let pane = app.layout().focus;

        // Pinned before the agent said which conversation it runs.
        app.pin_agent(pane);
        assert!(app.agent_pinned(pane));
        assert!(app.pinned_conversations.is_empty());
        app.status.get_mut(&pane).unwrap().agent_session = Some(claude("one"));
        app.keep_agent_pins(&[("one".into(), "fix the bridge".into())]);
        assert!(app.agent_pinned(pane));
        assert!(app.pinned_agents.is_empty(), "the conversation has the pin");
        assert_eq!(app.pinned_conversations[0].title, "fix the bridge");

        // The agent gone, its conversation is still pinned, also after a restart.
        app.status.get_mut(&pane).unwrap().agent_session = None;
        assert!(!app.agent_pinned(pane));
        let json = serde_json::to_string(&crate::persist::snapshot(&app)).unwrap();
        let snap: crate::persist::SessionSnapshot = serde_json::from_str(&json).unwrap();
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::from_snapshot(snap, tx).unwrap();
        assert!(app.conversation_pinned("one"));
        assert_eq!(app.pinned_conversations[0].title, "fix the bridge");

        // Whoever runs it next is pinned, and unpinning that agent forgets it.
        let pane = app.layout().focus;
        app.status.get_mut(&pane).unwrap().agent_session = Some(claude("one"));
        assert!(app.agent_pinned(pane));
        app.unpin_agent(pane);
        assert!(!app.agent_pinned(pane) && app.pinned_conversations.is_empty());
    }

    #[test]
    fn a_pinned_conversation_opens_where_it_belongs() {
        let _env = crate::persist::test_env("ws-drawers-open-pinned");
        let mut app = app();
        // The resumed command is typed into a shell that ignores it.
        #[cfg(unix)]
        {
            app.config.shell = "/bin/cat".into();
        }
        let work = dir("open-pinned");
        app.pin_conversation(&SessionInfo {
            agent: "claude".into(),
            session_id: "one".into(),
            cwd: work.clone(),
            updated: SystemTime::now(),
        });
        let open = WsDrawerHit::OpenConversation("one".into());
        let session = |app: &App| {
            let status = &app.status[&app.layout().focus];
            status.agent_session.as_ref().map(|s| s.session_id.clone())
        };

        // Its folder closed: the workspace comes back resuming it.
        let before = app.workspaces.len();
        app.click_ws_drawer(open.clone());
        assert_eq!(app.workspaces.len(), before + 1);
        assert!(same_path(&app.ws().cwd, &work));
        assert_eq!(session(&app).as_deref(), Some("one"));

        // Already running: go to that pane, without a second one.
        let (pane, panes) = (app.layout().focus, app.panes.len());
        app.active_ws = 0;
        app.click_ws_drawer(open.clone());
        assert_eq!((app.layout().focus, app.panes.len()), (pane, panes));

        // Folder open but the agent gone: a new tab in that workspace.
        app.status.get_mut(&pane).unwrap().agent_session = None;
        app.active_ws = 0;
        app.click_ws_drawer(open);
        assert_eq!(app.workspaces.len(), before + 1);
        assert_eq!(
            (app.ws().tabs.len(), session(&app).as_deref()),
            (2, Some("one"))
        );
        assert!(app.conversation_pinned("one"), "opening it keeps the pin");
    }
}

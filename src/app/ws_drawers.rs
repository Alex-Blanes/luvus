//! The WORKSPACES dock's two drawers below the open workspaces (this fork):
//! **Pinned** keeps closed workspaces the user had pinned, for good; **History**
//! lists the most recently closed ones. Both are per session and saved with it:
//! History is a view of the session's `closed_workspace_paths`, Pinned is
//! `pinned_closed_workspaces`. The server renders the sidebar, so none of this
//! crosses the client protocol.

use std::path::{Path, PathBuf};

use super::{ws_name, App};
use crate::persist::ClosedWorkspace;
use crate::platform::same_path;

/// Rows the History drawer shows at most.
pub(crate) const WS_HISTORY_MAX: usize = 10;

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
    Pin(PathBuf),
    Remove(WsDrawer, PathBuf),
}

impl App {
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
        self.pinned_closed_workspaces
            .retain(|w| !same_path(&w.cwd, &cwd));
        self.pinned_closed_workspaces
            .insert(0, ClosedWorkspace { name, cwd });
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
}

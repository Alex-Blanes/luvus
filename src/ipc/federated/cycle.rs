//! This fork: the direct next/previous workspace shortcuts follow the combined
//! Local and Machines list. A server knows only its own workspaces, so the
//! client answers those two chords itself and can cross to another machine.
use super::*;
use crate::app::Cmd;

/// One workspace of the list, by endpoint and workspace id.
pub(super) type Stop = (Endpoint, String);

/// The step `key` asks for. The owner-local config is read only for a chord
/// that can be a direct shortcut, so ordinary typing never touches the disk.
pub(super) fn step(key: &KeyEvent) -> Option<isize> {
    let typed = matches!(key.code, KeyCode::Char(_))
        && !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
    if key.kind != KeyEventKind::Press || key.modifiers.is_empty() || typed {
        return None;
    }
    let config = crate::config::load();
    if crate::app::PrefixSpec::parse(&config.prefix)
        .unwrap_or_default()
        .matches(key)
    {
        return None;
    }
    let keymap = crate::app::build_direct_keymap(&config.direct_keybindings);
    match crate::app::direct_command(&keymap, key)? {
        Cmd::NextWorkspace => Some(1),
        Cmd::PrevWorkspace => Some(-1),
        _ => None,
    }
}

/// The reachable workspaces in the order the dock lists them, and which one is
/// on screen. Folded groups count: folding hides rows, not workspaces.
fn stops(
    dock: &DockState,
    machines: &HashMap<String, MachineRuntime>,
    active: &Endpoint,
) -> (Vec<Stop>, Option<usize>) {
    let mut stops = Vec::new();
    let mut here = None;
    for row in machine_dock_rows(machines, active, &dock.local_workspaces) {
        let (endpoint, workspace) = match row {
            MachineDockRow::LocalWorkspace(workspace) => (Endpoint::Local, workspace),
            MachineDockRow::RemoteWorkspace(endpoint, workspace) => (endpoint, workspace),
            _ => continue,
        };
        if let Endpoint::Remote { machine_id, .. } = &endpoint {
            if !matches!(machines[machine_id].runtime.state, MachineState::Online) {
                continue;
            }
        }
        if workspace.active && same_selection(&endpoint, active) {
            here = Some(stops.len());
        }
        stops.push((endpoint, workspace.id));
    }
    (stops, here)
}

/// Forget the last step once the screen shows another workspace.
pub(super) fn settle(
    dock: &mut DockState,
    machines: &HashMap<String, MachineRuntime>,
    active: &Endpoint,
) {
    if let Some((from, _)) = &dock.cycle {
        let (stops, here) = stops(dock, machines, active);
        if here.map(|index| &stops[index]) != Some(from) {
            dock.cycle = None;
        }
    }
}

/// Show the workspace `delta` rows away. Returns false when the client has no
/// workspace to start from, and then the key goes to the server as before.
#[allow(clippy::too_many_arguments)]
pub(super) fn cycle_workspace(
    delta: isize,
    dock: &mut DockState,
    held: &mut HeldInput,
    active: &Endpoint,
    candidate: &mut Option<SurfaceCandidate>,
    pending_endpoint: &mut Option<Endpoint>,
    machines: &mut HashMap<String, MachineRuntime>,
    local_writer: &Arc<Mutex<crate::ipc::transport::Conn>>,
) -> Result<bool> {
    let (stops, here) = stops(dock, machines, active);
    let Some(here) = here else {
        return Ok(false);
    };
    // A second press can arrive before the first one shows. Continue from there.
    let start = dock
        .cycle
        .as_ref()
        .filter(|(from, _)| *from == stops[here])
        .and_then(|(_, to)| stops.iter().position(|stop| stop == to))
        .unwrap_or(here);
    let next = (start as isize + delta).rem_euclid(stops.len() as isize) as usize;
    let (endpoint, workspace_id) = stops[next].clone();
    dock.cycle = Some((stops[here].clone(), stops[next].clone()));

    // From here on, the same as a click on that row.
    let hover = dock.hover.clone();
    if claim_pointer_navigation(dock, hover.as_ref()) {
        send_dock_action(
            active,
            &ClientMessage::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            held,
            dock,
            active,
            machines,
            local_writer,
        )?;
    }
    let sent = send_dock_action(
        &endpoint,
        &ClientMessage::ShellWorkspaceFocus { workspace_id },
        held,
        dock,
        active,
        machines,
        local_writer,
    )?;
    let leaving = candidate
        .as_ref()
        .is_some_and(|pending| pending.endpoint != *active);
    if sent && (endpoint != *active || leaving) {
        request_user_switch(
            endpoint,
            dock,
            active,
            candidate,
            pending_endpoint,
            machines,
            local_writer,
        )?;
    } else if leaving {
        cancel_preparation(candidate, active, dock, |endpoint, interest| {
            send_interest(endpoint, interest, machines, local_writer)
        })?;
        dock.restore_at = Some(Instant::now());
    }
    Ok(true)
}

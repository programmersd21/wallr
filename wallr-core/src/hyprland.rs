//! hyprland workspace-aware wallpapers.
//!
//! listens on hyprland's event socket (`.socket2.sock` in
//! `$XDG_RUNTIME_DIR/hypr/$HYPRLAND_INSTANCE_SIGNATURE/`), and on relevant
//! events re-queries `.socket.sock` (`j/monitors`) for authoritative
//! active-workspace-per-output state, then applies the same
//! `wallpaper.workspaces` assignments as niri through wallr's IPC loopback.
//! only spawned when `HYPRLAND_INSTANCE_SIGNATURE` is set.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::Duration;

use crate::niri::WorkspaceInfo;

fn hypr_dir() -> Option<PathBuf> {
    let signature = std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE")?;
    if signature.is_empty() {
        return None;
    }
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")?;
    Some(PathBuf::from(runtime).join("hypr").join(signature))
}

/// events that can change which workspace is active where. everything else
/// on socket2 (windows, layouts, keyboards) is ignored.
fn is_relevant_event(line: &str) -> bool {
    let Some((event, _)) = line.split_once(">>") else {
        return false;
    };
    matches!(
        event,
        "workspace"
            | "workspacev2"
            | "focusedmon"
            | "createworkspace"
            | "createworkspacev2"
            | "destroyworkspace"
            | "destroyworkspacev2"
            | "moveworkspace"
            | "moveworkspacev2"
            | "renameworkspace"
            | "monitoradded"
            | "monitorremoved"
            | "monitorfocus"
    )
}

/// run one `j/<command>` query against the command socket and parse JSON.
fn query_json(socket_path: &std::path::Path, command: &str) -> Option<serde_json::Value> {
    let mut stream = UnixStream::connect(socket_path).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(3))).ok()?;
    stream.write_all(command.as_bytes()).ok()?;
    stream.shutdown(std::net::Shutdown::Write).ok()?;
    let mut response = String::new();
    stream.read_to_string(&mut response).ok()?;
    serde_json::from_str(&response).ok()
}

/// build workspace state from a `j/monitors` response: each monitor's
/// activeWorkspace becomes the active entry for that output.
fn state_from_monitors(monitors: &serde_json::Value) -> HashMap<u64, WorkspaceInfo> {
    let mut state = HashMap::new();
    let Some(outputs) = monitors.as_array() else {
        return state;
    };
    for output in outputs {
        let Some(output_name) = output.get("name").and_then(|v| v.as_str()) else {
            continue;
        };
        let Some(active) = output.get("activeWorkspace") else {
            continue;
        };
        let Some(id) = active.get("id").and_then(|v| v.as_u64()) else {
            continue;
        };
        state.insert(
            id,
            WorkspaceInfo {
                id,
                name: active
                    .get("name")
                    .and_then(|v| v.as_str())
                    .map(str::to_string),
                output: Some(output_name.to_string()),
                is_active: true,
            },
        );
    }
    state
}

/// focused output from a `j/monitors` response (the one with focused=true).
fn focused_output_from_monitors(monitors: &serde_json::Value) -> Option<String> {
    monitors.as_array()?.iter().find_map(|output| {
        let focused = output
            .get("focused")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if focused {
            output
                .get("name")
                .and_then(|v| v.as_str())
                .map(str::to_string)
        } else {
            None
        }
    })
}

/// what the event loop should do for one socket2 line.
#[derive(Debug, PartialEq)]
enum EventAction {
    /// state updated in place; apply assignments now, no query needed
    FastApply,
    /// state changed but nothing became active; no apply, no query
    StateOnly,
    /// fall back to a full `j/monitors` re-query
    Refresh,
    /// irrelevant event
    Ignore,
}

/// worker-side workspace state: ids/names/outputs plus the focused output.
struct HyprState {
    workspaces: HashMap<u64, WorkspaceInfo>,
    focused_output: Option<String>,
}

impl HyprState {
    fn find_by_ref(&self, reference: &str) -> Option<u64> {
        self.workspaces
            .values()
            .find(|ws| ws.name.as_deref() == Some(reference) || ws.id.to_string() == reference)
            .map(|ws| ws.id)
    }

    fn mark_active(&mut self, id: u64, output: &str) {
        for ws in self.workspaces.values_mut() {
            if ws.output.as_deref() == Some(output) {
                ws.is_active = ws.id == id;
            }
        }
        if let Some(ws) = self.workspaces.get_mut(&id) {
            ws.output = Some(output.to_string());
            ws.is_active = true;
        }
    }
}

/// fold one socket2 line into the state. the common switch events
/// (`focusedmon`, `workspace`, `workspacev2`) carry enough to update the
/// active workspace without a monitors re-query; rarer events (moves,
/// renames, monitor add/remove) fall back to a full refresh.
fn apply_event_line(state: &mut HyprState, line: &str) -> EventAction {
    let Some((event, payload)) = line.split_once(">>") else {
        return EventAction::Ignore;
    };
    match event {
        "focusedmon" => {
            let Some((monitor, reference)) = payload.split_once(',') else {
                return EventAction::Refresh;
            };
            state.focused_output = Some(monitor.to_string());
            match state.find_by_ref(reference) {
                Some(id) => {
                    state.mark_active(id, monitor);
                    EventAction::FastApply
                }
                None => EventAction::Refresh,
            }
        }
        "workspacev2" => {
            let Some((id_str, name)) = payload.split_once(',') else {
                return EventAction::Refresh;
            };
            let Ok(id) = id_str.parse::<u64>() else {
                return EventAction::Refresh;
            };
            let Some(output) = state.focused_output.clone() else {
                return EventAction::Refresh;
            };
            state.workspaces.insert(
                id,
                WorkspaceInfo {
                    id,
                    name: Some(name.to_string()),
                    output: Some(output.clone()),
                    is_active: true,
                },
            );
            state.mark_active(id, &output);
            EventAction::FastApply
        }
        "workspace" => {
            let Some(output) = state.focused_output.clone() else {
                return EventAction::Refresh;
            };
            match state.find_by_ref(payload) {
                Some(id) => {
                    state.mark_active(id, &output);
                    EventAction::FastApply
                }
                None => EventAction::Refresh,
            }
        }
        "createworkspacev2" => {
            if let Some((id_str, name)) = payload.split_once(',')
                && let Ok(id) = id_str.parse::<u64>()
            {
                state.workspaces.entry(id).or_insert(WorkspaceInfo {
                    id,
                    name: Some(name.to_string()),
                    output: state.focused_output.clone(),
                    is_active: false,
                });
            }
            EventAction::StateOnly
        }
        "destroyworkspacev2" => {
            let was_active = payload
                .split_once(',')
                .and_then(|(id_str, _)| id_str.parse::<u64>().ok())
                .is_some_and(|id| {
                    state
                        .workspaces
                        .remove(&id)
                        .map(|ws| ws.is_active)
                        .unwrap_or(false)
                });
            if was_active {
                EventAction::Refresh
            } else {
                EventAction::StateOnly
            }
        }
        "createworkspace" | "destroyworkspace" | "moveworkspace" | "moveworkspacev2"
        | "renameworkspace" | "monitoradded" | "monitorremoved" | "monitorfocus" => {
            EventAction::Refresh
        }
        _ => EventAction::Ignore,
    }
}

/// spawn the hyprland worker thread. only called when hyprland is detected.
pub fn spawn(
    handle: tokio::runtime::Handle,
    config_path: Option<PathBuf>,
    wallr_socket: PathBuf,
    overrides: std::sync::Arc<crate::niri::WorkspaceOverrides>,
) {
    let spawned = std::thread::Builder::new()
        .name("wallr-hyprland".into())
        .spawn(move || run(handle, config_path, wallr_socket, overrides));
    if let Err(error) = spawned {
        tracing::warn!("could not start hyprland workspace thread: {error}");
    }
}

fn run(
    handle: tokio::runtime::Handle,
    config_path: Option<PathBuf>,
    wallr_socket: PathBuf,
    overrides: std::sync::Arc<crate::niri::WorkspaceOverrides>,
) {
    let Some(dir) = hypr_dir() else {
        return;
    };
    let event_socket = dir.join(".socket2.sock");
    let command_socket = dir.join(".socket.sock");
    let mut applied: HashMap<String, (u64, String)> = HashMap::new();
    let mut assignments_cache = crate::niri::AssignmentsCache::new(config_path);
    let mut state = HyprState {
        workspaces: HashMap::new(),
        focused_output: None,
    };

    'connect: loop {
        let stream = match UnixStream::connect(&event_socket) {
            Ok(stream) => stream,
            Err(error) => {
                tracing::debug!("hyprland event socket unavailable, retrying: {error}");
                std::thread::sleep(Duration::from_secs(2));
                continue 'connect;
            }
        };
        // initial state up-front, exactly like processing the first event
        if let Some(monitors) = query_json(&command_socket, "j/monitors") {
            state.workspaces = state_from_monitors(&monitors);
            state.focused_output = focused_output_from_monitors(&monitors);
            let assignments = assignments_cache.refresh();
            crate::niri::apply_initial(
                &handle,
                assignments,
                &wallr_socket,
                &state.workspaces,
                &mut applied,
                &overrides,
            );
        }
        let reader = BufReader::new(stream);
        for line in reader.lines() {
            let Ok(line) = line else { break };
            if !is_relevant_event(&line) {
                continue;
            }
            match apply_event_line(&mut state, &line) {
                EventAction::FastApply => {
                    let assignments = assignments_cache.refresh();
                    crate::niri::apply_for_state(
                        &handle,
                        assignments,
                        &wallr_socket,
                        &state.workspaces,
                        &mut applied,
                        &overrides,
                    );
                }
                EventAction::Refresh => {
                    if let Some(monitors) = query_json(&command_socket, "j/monitors") {
                        state.workspaces = state_from_monitors(&monitors);
                        if let Some(focused) = focused_output_from_monitors(&monitors) {
                            state.focused_output = Some(focused);
                        }
                        let assignments = assignments_cache.refresh();
                        crate::niri::apply_for_state(
                            &handle,
                            assignments,
                            &wallr_socket,
                            &state.workspaces,
                            &mut applied,
                            &overrides,
                        );
                    }
                }
                EventAction::StateOnly | EventAction::Ignore => {}
            }
        }
        applied.clear();
        state.workspaces.clear();
        state.focused_output = None;
        std::thread::sleep(Duration::from_secs(2));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relevant_events_are_filtered() {
        for line in [
            "workspace>>2",
            "workspacev2>>2,code",
            "focusedmon>>eDP-1,2",
            "createworkspacev2>>5,chat",
            "destroyworkspacev2>>5,chat",
            "moveworkspacev2>>3,code,eDP-1",
            "monitoradded>>DP-1",
            "monitorremoved>>DP-1",
        ] {
            assert!(is_relevant_event(line), "{line}");
        }
        for line in [
            "windowopen>>0x123,1,kitty",
            "activewindowv2>>0x123,kitty",
            "keyboardlayout>>kbd,us",
            "garbage line",
            "",
        ] {
            assert!(!is_relevant_event(line), "{line}");
        }
    }

    #[test]
    fn state_from_monitors_shape() {
        let monitors: serde_json::Value = serde_json::from_str(
            r#"[{"name":"eDP-1","activeWorkspace":{"id":2,"name":"2"}},
                {"name":"DP-1","activeWorkspace":{"id":5,"name":"code"}}]"#,
        )
        .unwrap();
        let state = state_from_monitors(&monitors);
        assert_eq!(state.len(), 2);
        let code = &state[&5];
        assert_eq!(code.name.as_deref(), Some("code"));
        assert_eq!(code.output.as_deref(), Some("DP-1"));
        assert!(code.is_active);
        // malformed shapes degrade to empty state, never panic
        assert!(state_from_monitors(&serde_json::json!({"nope":1})).is_empty());
        assert!(state_from_monitors(&serde_json::json!([{"name":"x"}])).is_empty());
    }

    fn sample_state() -> HyprState {
        let mut workspaces = HashMap::new();
        workspaces.insert(
            1,
            WorkspaceInfo {
                id: 1,
                name: Some("1".into()),
                output: Some("eDP-1".into()),
                is_active: true,
            },
        );
        workspaces.insert(
            2,
            WorkspaceInfo {
                id: 2,
                name: Some("2".into()),
                output: Some("eDP-1".into()),
                is_active: false,
            },
        );
        HyprState {
            workspaces,
            focused_output: Some("eDP-1".into()),
        }
    }

    #[test]
    fn focusedmon_fast_path_marks_active_without_refresh() {
        let mut state = sample_state();
        assert_eq!(
            apply_event_line(&mut state, "focusedmon>>eDP-1,2"),
            EventAction::FastApply
        );
        assert!(state.workspaces[&2].is_active);
        assert!(!state.workspaces[&1].is_active);
        // unknown workspace: fall back to authoritative query
        assert_eq!(
            apply_event_line(&mut state, "focusedmon>>eDP-1,9"),
            EventAction::Refresh
        );
    }

    #[test]
    fn workspacev2_fast_path_upserts_and_activates() {
        let mut state = sample_state();
        assert_eq!(
            apply_event_line(&mut state, "workspacev2>>7,code"),
            EventAction::FastApply
        );
        let code = &state.workspaces[&7];
        assert_eq!(code.name.as_deref(), Some("code"));
        assert!(code.is_active);
        assert!(!state.workspaces[&1].is_active);
        // create is state-only (not active), destroy of inactive is state-only
        assert_eq!(
            apply_event_line(&mut state, "createworkspacev2>>8,chat"),
            EventAction::StateOnly
        );
        assert_eq!(
            apply_event_line(&mut state, "destroyworkspacev2>>8,chat"),
            EventAction::StateOnly
        );
        // destroying the active workspace needs a refresh to find the next one
        assert_eq!(
            apply_event_line(&mut state, "destroyworkspacev2>>7,code"),
            EventAction::Refresh
        );
        // without a known focused output we cannot fast-path
        let mut orphan = HyprState {
            workspaces: HashMap::new(),
            focused_output: None,
        };
        assert_eq!(
            apply_event_line(&mut orphan, "workspacev2>>2,2"),
            EventAction::Refresh
        );
    }

    /// live check against a running hyprland session (this dev host). run
    /// explicitly with: cargo test -p wallr-core live_hyprland -- --ignored
    #[test]
    #[ignore]
    fn live_hyprland_query() {
        let Some(dir) = hypr_dir() else {
            return;
        };
        let monitors =
            query_json(&dir.join(".socket.sock"), "j/monitors").expect("live hyprland query");
        let state = state_from_monitors(&monitors);
        assert!(!state.is_empty(), "expected at least one active workspace");
        for ws in state.values() {
            assert!(ws.output.is_some());
        }
    }
}

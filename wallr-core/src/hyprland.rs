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

fn refresh_state(command_socket: &std::path::Path) -> Option<HashMap<u64, WorkspaceInfo>> {
    let monitors = query_json(command_socket, "j/monitors")?;
    Some(state_from_monitors(&monitors))
}

/// spawn the hyprland worker thread. only called when hyprland is detected.
pub fn spawn(handle: tokio::runtime::Handle, config_path: Option<PathBuf>, wallr_socket: PathBuf) {
    let spawned = std::thread::Builder::new()
        .name("wallr-hyprland".into())
        .spawn(move || run(handle, config_path, wallr_socket));
    if let Err(error) = spawned {
        tracing::warn!("could not start hyprland workspace thread: {error}");
    }
}

fn run(handle: tokio::runtime::Handle, config_path: Option<PathBuf>, wallr_socket: PathBuf) {
    let Some(dir) = hypr_dir() else {
        return;
    };
    let event_socket = dir.join(".socket2.sock");
    let command_socket = dir.join(".socket.sock");
    let mut applied: HashMap<String, (u64, String)> = HashMap::new();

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
        if let Some(state) = refresh_state(&command_socket) {
            crate::niri::apply_for_state(
                &handle,
                &config_path,
                &wallr_socket,
                &state,
                &mut applied,
            );
        }
        let reader = BufReader::new(stream);
        for line in reader.lines() {
            let Ok(line) = line else { break };
            if !is_relevant_event(&line) {
                continue;
            }
            if let Some(state) = refresh_state(&command_socket) {
                crate::niri::apply_for_state(
                    &handle,
                    &config_path,
                    &wallr_socket,
                    &state,
                    &mut applied,
                );
            }
        }
        applied.clear();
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

    /// live check against a running hyprland session (this dev host). run
    /// explicitly with: cargo test -p wallr-core live_hyprland -- --ignored
    #[test]
    #[ignore]
    fn live_hyprland_query() {
        let Some(dir) = hypr_dir() else {
            return;
        };
        let state = refresh_state(&dir.join(".socket.sock")).expect("live hyprland query");
        assert!(!state.is_empty(), "expected at least one active workspace");
        for ws in state.values() {
            assert!(ws.output.is_some());
        }
    }
}

//! niri workspace-aware wallpapers.
//!
//! connects to the niri event stream (`$NIRI_SOCKET`), tracks which
//! workspace is active on each output, and applies the configured
//! per-workspace wallpaper (`wallpaper.workspaces`) through wallr's own IPC
//! loopback socket, so all playback/transition machinery stays shared with
//! normal sets. only spawned when `NIRI_SOCKET` is set; on every other
//! compositor this module does nothing.
//!
//! protocol references (niri wiki "IPC" + niri-ipc docs): write one JSON
//! line `{"Action":"EventStream"}`, then read JSON lines forever. events
//! are externally-tagged: `{"WorkspacesChanged":{"workspaces":[...]}}` and
//! `{"WorkspaceActivated":{"id":N,"focused":bool}}`. unknown variants and
//! fields are ignored, so newer niri versions degrade gracefully.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::Duration;

/// one workspace as niri reports it. only the fields wallr needs.
#[derive(Debug, Clone, PartialEq)]
pub struct WorkspaceInfo {
    pub id: u64,
    pub name: Option<String>,
    pub output: Option<String>,
    pub is_active: bool,
}

/// manual per-workspace wallpaper choices, shared between the daemon's IPC
/// handler and the workspace workers. when a user sets a wallpaper manually
/// (e.g. via ML4W or `wallr set`) while a workspace is active, that choice
/// is recorded here and wins over the config assignment for that workspace
/// for the rest of the session, instead of the assignment reverting it on
/// the next switch.
pub struct WorkspaceOverrides {
    active: std::sync::Mutex<HashMap<String, (u64, Option<String>)>>,
    manual: std::sync::Mutex<HashMap<(String, u64), String>>,
}

impl WorkspaceOverrides {
    pub(crate) fn new() -> Self {
        Self {
            active: std::sync::Mutex::new(HashMap::new()),
            manual: std::sync::Mutex::new(HashMap::new()),
        }
    }

    /// record which workspace is currently active on each output.
    pub(crate) fn sync_active(&self, state: &HashMap<u64, WorkspaceInfo>) {
        let Ok(mut active) = self.active.lock() else {
            return;
        };
        for ws in state.values() {
            if ws.is_active
                && let Some(output) = &ws.output
            {
                active.insert(output.clone(), (ws.id, ws.name.clone()));
            }
        }
    }

    /// record a manual wallpaper choice for the workspace active right now.
    pub(crate) fn record_manual(&self, output: &str, file: &str) {
        let (Ok(active), Ok(mut manual)) = (self.active.lock(), self.manual.lock()) else {
            return;
        };
        if let Some((ws_id, _)) = active.get(output) {
            manual.insert((output.to_string(), *ws_id), file.to_string());
        }
    }

    pub(crate) fn get(&self, output: &str, ws_id: u64) -> Option<String> {
        self.manual
            .lock()
            .ok()
            .and_then(|manual| manual.get(&(output.to_string(), ws_id)).cloned())
    }
}

/// a parsed event-stream line, reduced to what the daemon acts on.
#[derive(Debug, Clone, PartialEq)]
enum NiriEvent {
    /// complete replacement workspace list (also the initial state)
    WorkspacesChanged(Vec<WorkspaceInfo>),
    /// workspace `id` became the active one on its output
    Activated { id: u64 },
}

fn workspace_from_value(value: &serde_json::Value) -> Option<WorkspaceInfo> {
    let id = value.get("id")?.as_u64()?;
    Some(WorkspaceInfo {
        id,
        name: value
            .get("name")
            .and_then(|v| v.as_str())
            .map(str::to_string),
        output: value
            .get("output")
            .and_then(|v| v.as_str())
            .map(str::to_string),
        is_active: value
            .get("is_active")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
    })
}

/// parse one event-stream line. returns None for anything we do not act on
/// (unknown variants, keepalives, malformed lines) by design.
fn parse_event_line(line: &str) -> Option<NiriEvent> {
    let value: serde_json::Value = serde_json::from_str(line.trim()).ok()?;
    // externally tagged: {"Variant": {...}}; tolerate a tagged-object
    // spelling too, in case a future niri changes the envelope.
    let object = value.as_object()?;
    let (variant, payload) = if let Some(tagged) = object.get("variant").and_then(|v| v.as_str()) {
        (tagged.to_string(), value.clone())
    } else if object.len() == 1 {
        let (k, v) = object.iter().next()?;
        (k.clone(), v.clone())
    } else {
        return None;
    };
    match variant.as_str() {
        "WorkspacesChanged" => {
            let list = payload.get("workspaces")?.as_array()?;
            Some(NiriEvent::WorkspacesChanged(
                list.iter().filter_map(workspace_from_value).collect(),
            ))
        }
        "WorkspaceActivated" => Some(NiriEvent::Activated {
            id: payload.get("id")?.as_u64()?,
        }),
        _ => None,
    }
}

/// find the configured wallpaper file for a workspace, if any. a name match
/// wins over an id match (names survive restarts, ids do not).
fn wallpaper_for(
    assignments: &[wallr_common::config::WorkspaceWallpaper],
    workspace: &WorkspaceInfo,
) -> Option<String> {
    if let Some(name) = &workspace.name
        && let Some(found) = assignments
            .iter()
            .find(|a| a.name.as_deref() == Some(name.as_str()))
    {
        return Some(found.file.clone());
    }
    assignments
        .iter()
        .find(|a| a.id == Some(workspace.id))
        .map(|a| a.file.clone())
}

/// plan applies for the current state: one per output whose active workspace
/// has an assignment different from what this output already shows.
pub(crate) fn plan_applies(
    state: &HashMap<u64, WorkspaceInfo>,
    assignments: &[wallr_common::config::WorkspaceWallpaper],
    applied: &HashMap<String, (u64, String)>,
    overrides: &WorkspaceOverrides,
) -> Vec<(String, u64, String)> {
    let mut plan = Vec::new();
    let mut by_output: HashMap<&str, &WorkspaceInfo> = HashMap::new();
    for ws in state.values() {
        if ws.is_active
            && let Some(output) = &ws.output
        {
            by_output.insert(output.as_str(), ws);
        }
    }
    let mut outputs: Vec<&str> = by_output.keys().copied().collect();
    outputs.sort();
    for output in outputs {
        let ws = by_output[output];
        let Some(file) = overrides
            .get(output, ws.id)
            .or_else(|| wallpaper_for(assignments, ws))
        else {
            continue;
        };
        if applied
            .get(output)
            .is_none_or(|(id, f)| f != &file || *id != ws.id)
        {
            plan.push((output.to_string(), ws.id, file));
        }
    }
    plan
}

/// spawn the niri worker thread. failures to spawn are logged, never fatal:
/// per-output wallpapers keep working without workspace support.
pub fn spawn(
    handle: tokio::runtime::Handle,
    config_path: Option<PathBuf>,
    wallr_socket: PathBuf,
    overrides: std::sync::Arc<WorkspaceOverrides>,
) {
    let spawned = std::thread::Builder::new()
        .name("wallr-niri".into())
        .spawn(move || run(handle, config_path, wallr_socket, overrides));
    if let Err(error) = spawned {
        tracing::warn!("could not start niri workspace thread: {error}");
    }
}

/// config assignments cached by file mtime: one stat syscall per event
/// instead of a full read+parse, so hot workspace-switch paths stay cheap
/// while edits still take effect without a daemon restart.
pub(crate) struct AssignmentsCache {
    path: Option<PathBuf>,
    mtime: Option<std::time::SystemTime>,
    assignments: Vec<wallr_common::config::WorkspaceWallpaper>,
    loaded: bool,
}

impl AssignmentsCache {
    pub(crate) fn new(path: Option<PathBuf>) -> Self {
        Self {
            path,
            mtime: None,
            assignments: Vec::new(),
            loaded: false,
        }
    }

    pub(crate) fn refresh(&mut self) -> &[wallr_common::config::WorkspaceWallpaper] {
        let mtime = self
            .path
            .as_ref()
            .and_then(|p| std::fs::metadata(p).ok())
            .and_then(|m| m.modified().ok());
        if !self.loaded || mtime != self.mtime {
            self.assignments = load_assignments(&self.path);
            self.mtime = mtime;
            self.loaded = true;
        }
        &self.assignments
    }
}

fn load_assignments(
    config_path: &Option<PathBuf>,
) -> Vec<wallr_common::config::WorkspaceWallpaper> {
    // called only when the config mtime changes (see AssignmentsCache).
    match crate::config::load_config(config_path.as_deref()) {
        Ok(config) => config.wallpaper.workspaces,
        Err(error) => {
            tracing::debug!("niri: could not load config for workspace lookup: {error}");
            Vec::new()
        }
    }
}

/// apply configured workspace wallpapers for the current state through the
/// daemon's own IPC socket. shared by the niri and hyprland workers.
pub(crate) fn apply_for_state(
    handle: &tokio::runtime::Handle,
    assignments: &[wallr_common::config::WorkspaceWallpaper],
    wallr_socket: &std::path::Path,
    state: &HashMap<u64, WorkspaceInfo>,
    applied: &mut HashMap<String, (u64, String)>,
    overrides: &WorkspaceOverrides,
) {
    overrides.sync_active(state);
    if assignments.is_empty() {
        return;
    }
    for (output, ws_id, file) in plan_applies(state, assignments, applied, overrides) {
        // a manual set may have landed after planning (user changed the
        // wallpaper while this apply was being prepared): adopt it instead
        // of stomping it with the planned file.
        if let Some(manual) = overrides.get(&output, ws_id)
            && manual != file
        {
            applied.insert(output, (ws_id, manual));
            continue;
        }
        let expanded = match crate::config::expand_path(&file) {
            Ok(path) => path,
            Err(_) => continue,
        };
        let command = crate::ipc::IpcCommand::Preview {
            path: expanded.to_string_lossy().to_string(),
            effect: None,
            duration_ms: None,
            fps: None,
            no_theme: false,
            theme_override: None,
            monitor: Some(output.clone()),
            scaling_mode: None,
        };
        let socket_for_send = wallr_socket;
        let sent = handle
            .block_on(async move { crate::ipc::send_ipc_command(&socket_for_send, command).await });
        match sent {
            Ok(response) if response.success => {
                applied.insert(output, (ws_id, file));
            }
            Ok(response) => {
                tracing::warn!(
                    "niri workspace wallpaper not applied on {output}: {:?}",
                    response.message
                );
            }
            Err(error) => {
                tracing::debug!("niri workspace apply failed on {output}: {error}");
            }
        }
    }
}

/// initial-apply variant with bounded retries: at daemon startup the
/// worker can query the compositor before outputs register in the daemon,
/// and a single failed attempt would otherwise never be retried until the
/// next workspace event (which may not come for hours).
pub(crate) fn apply_initial(
    handle: &tokio::runtime::Handle,
    assignments: &[wallr_common::config::WorkspaceWallpaper],
    wallr_socket: &std::path::Path,
    state: &HashMap<u64, WorkspaceInfo>,
    applied: &mut HashMap<String, (u64, String)>,
    overrides: &WorkspaceOverrides,
) {
    for attempt in 0..20 {
        apply_for_state(handle, assignments, wallr_socket, state, applied, overrides);
        let pending = plan_applies(state, assignments, applied, overrides);
        if pending.is_empty() {
            return;
        }
        if attempt == 0 {
            tracing::debug!("workspace apply pending at startup, retrying: {pending:?}");
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
}

fn run(
    handle: tokio::runtime::Handle,
    config_path: Option<PathBuf>,
    wallr_socket: PathBuf,
    overrides: std::sync::Arc<WorkspaceOverrides>,
) {
    let socket = match std::env::var_os("NIRI_SOCKET") {
        Some(socket) if !socket.is_empty() => PathBuf::from(socket),
        _ => return,
    };
    let mut state: HashMap<u64, WorkspaceInfo> = HashMap::new();
    let mut applied: HashMap<String, (u64, String)> = HashMap::new();
    let mut assignments_cache = AssignmentsCache::new(config_path);

    'connect: loop {
        let stream = match UnixStream::connect(&socket) {
            Ok(stream) => stream,
            Err(error) => {
                tracing::debug!("niri event stream unavailable, retrying: {error}");
                std::thread::sleep(Duration::from_secs(2));
                continue 'connect;
            }
        };
        let mut writer = match stream.try_clone() {
            Ok(writer) => writer,
            Err(_) => {
                std::thread::sleep(Duration::from_secs(2));
                continue 'connect;
            }
        };
        if writer.write_all(b"{\"Action\":\"EventStream\"}\n").is_err() {
            std::thread::sleep(Duration::from_secs(2));
            continue 'connect;
        }
        let reader = BufReader::new(stream);
        for line in reader.lines() {
            let Ok(line) = line else { break };
            let Some(event) = parse_event_line(&line) else {
                continue;
            };
            match event {
                NiriEvent::WorkspacesChanged(list) => {
                    state = list.into_iter().map(|ws| (ws.id, ws)).collect();
                }
                NiriEvent::Activated { id } => {
                    for ws in state.values_mut() {
                        ws.is_active = ws.id == id;
                    }
                }
            }
            let assignments = assignments_cache.refresh();
            apply_for_state(
                &handle,
                assignments,
                &wallr_socket,
                &state,
                &mut applied,
                &overrides,
            );
        }
        // stream ended (compositor restart or disconnect): state will be
        // rebuilt from the initial WorkspacesChanged on reconnect; forget
        // applied marks so the current workspace is re-applied once.
        applied.clear();
        state.clear();
        std::thread::sleep(Duration::from_secs(2));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ws(id: u64, name: Option<&str>, output: Option<&str>, active: bool) -> WorkspaceInfo {
        WorkspaceInfo {
            id,
            name: name.map(str::to_string),
            output: output.map(str::to_string),
            is_active: active,
        }
    }

    fn assignment(
        id: Option<u64>,
        name: Option<&str>,
        file: &str,
    ) -> wallr_common::config::WorkspaceWallpaper {
        wallr_common::config::WorkspaceWallpaper {
            id,
            name: name.map(str::to_string),
            file: file.to_string(),
        }
    }

    #[test]
    fn parses_workspaces_changed() {
        let line = r#"{"WorkspacesChanged":{"workspaces":[{"id":3,"idx":1,"name":"code","output":"eDP-1","is_active":true,"is_focused":true},{"id":4,"idx":2,"name":null,"output":"eDP-1","is_active":false}]}}"#;
        match parse_event_line(line) {
            Some(NiriEvent::WorkspacesChanged(list)) => {
                assert_eq!(list.len(), 2);
                assert_eq!(list[0].name.as_deref(), Some("code"));
                assert!(list[0].is_active);
                assert_eq!(list[1].output.as_deref(), Some("eDP-1"));
            }
            other => panic!("expected WorkspacesChanged, got {other:?}"),
        }
    }

    #[test]
    fn parses_workspace_activated_and_ignores_unknown() {
        assert!(matches!(
            parse_event_line(r#"{"WorkspaceActivated":{"id":7,"focused":true}}"#),
            Some(NiriEvent::Activated { id: 7 })
        ));
        assert_eq!(
            parse_event_line(r#"{"WindowOpenedOrChanged":{"window":{"id":1}}}"#),
            None
        );
        assert_eq!(parse_event_line("not json"), None);
        assert_eq!(parse_event_line(r#"{"SomeFutureEvent":{"x":1}}"#), None);
        assert_eq!(
            parse_event_line(r#"{"WorkspacesChanged":{"workspaces":[{"idx":1}]}}"#),
            Some(NiriEvent::WorkspacesChanged(vec![]))
        );
    }

    #[test]
    fn name_match_wins_over_id() {
        let assignments = vec![
            assignment(Some(3), None, "/by-id.jpg"),
            assignment(None, Some("code"), "/by-name.jpg"),
        ];
        let workspace = ws(3, Some("code"), Some("eDP-1"), true);
        assert_eq!(
            wallpaper_for(&assignments, &workspace).as_deref(),
            Some("/by-name.jpg")
        );
        let unnamed = ws(3, None, Some("eDP-1"), true);
        assert_eq!(
            wallpaper_for(&assignments, &unnamed).as_deref(),
            Some("/by-id.jpg")
        );
        let other = ws(9, Some("other"), Some("eDP-1"), true);
        assert_eq!(wallpaper_for(&assignments, &other), None);
    }

    #[test]
    fn manual_override_wins_over_assignment() {
        let overrides = WorkspaceOverrides::new();
        let mut state = HashMap::new();
        state.insert(1, ws(1, Some("1"), Some("eDP-1"), true));
        overrides.sync_active(&state);
        overrides.record_manual("eDP-1", "/manual.jpg");
        // a manual set on a workspace never activated is ignored
        overrides.record_manual("DP-9", "/ignored.jpg");
        assert_eq!(overrides.get("eDP-1", 1).as_deref(), Some("/manual.jpg"));
        assert_eq!(overrides.get("DP-9", 1), None);

        let assignments = vec![assignment(None, Some("1"), "/config.jpg")];
        let plan = plan_applies(&state, &assignments, &HashMap::new(), &overrides);
        assert_eq!(
            plan,
            vec![("eDP-1".to_string(), 1, "/manual.jpg".to_string())]
        );
    }

    #[test]
    fn plan_applies_only_for_changes() {
        let assignments = vec![assignment(None, Some("code"), "/code.jpg")];
        let mut state = HashMap::new();
        state.insert(1, ws(1, Some("code"), Some("eDP-1"), true));
        state.insert(2, ws(2, Some("chat"), Some("eDP-1"), false));
        let applied = HashMap::new();
        let plan = plan_applies(&state, &assignments, &applied, &WorkspaceOverrides::new());
        assert_eq!(
            plan,
            vec![("eDP-1".to_string(), 1, "/code.jpg".to_string())]
        );

        // already applied -> no reload
        let mut applied = HashMap::new();
        applied.insert("eDP-1".to_string(), (1, "/code.jpg".to_string()));
        assert!(
            plan_applies(&state, &assignments, &applied, &WorkspaceOverrides::new()).is_empty()
        );

        // switching windows within the same workspace (active flag moves in
        // state) still resolves to the same file/id -> still no-op
        for info in state.values_mut() {
            info.is_active = info.id == 2;
        }
        assert!(
            plan_applies(&state, &assignments, &applied, &WorkspaceOverrides::new()).is_empty()
        );
    }
}

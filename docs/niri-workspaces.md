# niri workspaces

on niri, wallr can show a different wallpaper per workspace and switch to it
automatically when the active workspace changes. this only activates when
the daemon runs inside a niri session (`NIRI_SOCKET` is set); everywhere else
per-output wallpapers behave exactly as before.

assign wallpapers in `config.yaml`:

```yaml
wallpaper:
  workspaces:
    - name: code        # named workspace (stable across restarts)
      file: ~/Pictures/code.jpg
    - name: chat
      file: ~/Pictures/chat.mp4
    - id: 12            # unnamed workspace, by niri session id
      file: ~/Pictures/misc.png
```

a name match wins over an id match. workspaces without an assignment keep
whatever the output already shows. assignments are re-read on each workspace
switch, so edits take effect without restarting the daemon.

how it works: on startup the daemon opens niri's event stream
(`{"Action":"EventStream"}` on `$NIRI_SOCKET`), which sends the full
workspace state first and then deltas. wallr tracks the active workspace per
output from `WorkspacesChanged` / `WorkspaceActivated` events and applies
assignments through its own IPC, so transitions, scaling and effects behave
exactly like a normal `wallr set`. re-activating the workspace already shown
is a no-op (no reload, no decoder restart), and a compositor restart simply
reconnects the stream and re-applies the active workspace once. unknown
future niri event variants are ignored.

limitations: ids are only stable within one niri session, so prefer names
for anything that must survive restarts. there is no per-workspace scaling
mode or effect override; those stay per-output/global as configured.

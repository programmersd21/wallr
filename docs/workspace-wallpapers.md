# workspace wallpapers (niri, hyprland)

on niri and hyprland, wallr can show a different wallpaper per workspace and
switch to it automatically when the active workspace changes. this only
activates when the daemon runs inside one of those sessions (`NIRI_SOCKET`
or `HYPRLAND_INSTANCE_SIGNATURE` is set); everywhere else per-output
wallpapers behave exactly as before.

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
whatever the output already shows. manual changes stick: if you set a different wallpaper while on a
workspace (with `wallr set`, a restore, or ML4W), that choice is remembered
for that workspace for the rest of the session and wins over the config
assignment when you switch back, instead of being reverted. to make a manual
choice permanent across restarts, update its `file:` in the config.

assignments are cached and re-read only when the config file changes, and
switches are applied instantly (no transition), so flipping between
workspaces feels immediate. theming follows the wallpaper like a normal
set: with a theme provider configured, colors regenerate for the workspace
you land on; with `theme.provider: none` external tools (e.g. ml4w) stay in
charge. assignment edits take effect without restarting the daemon.

how it works: on niri the daemon consumes the event stream
(`{"Action":"EventStream"}` on `$NIRI_SOCKET`), which sends the full
workspace state first and then deltas (`WorkspacesChanged` /
`WorkspaceActivated`). on hyprland it listens on the event socket
(`.socket2.sock`) and re-queries `j/monitors` on relevant events
(workspace/focusedmon/monitor changes) for authoritative
active-workspace-per-output state. either way assignments are applied
through wallr's own IPC, so transitions, scaling, effects and video behave
exactly like a normal `wallr set`. re-activating the workspace already shown
is a no-op (no reload, no decoder restart), and a compositor restart simply
reconnects and re-applies the active workspace once. unknown future event
variants are ignored.

limitations: ids are only stable within one compositor session, so prefer
names for anything that must survive restarts. on hyprland, unnamed
workspaces match by their numeric id-as-name ("2", "3", ...), which is
stable for numbered workspaces. there is no per-workspace scaling mode or
effect override; those stay per-output/global as configured.

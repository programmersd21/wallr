# compositor support

wallr needs a wayland compositor that supports `wlr-layer-shell`.

| compositor | notes |
|:--|:--|
| hyprland | supported, including per-workspace wallpapers |
| sway | supported |
| niri | supported, including per-workspace wallpapers; see the rule below |
| mangowm | supported |
| kde plasma wayland | supported when layer-shell is available |
| gnome/mutter | unsupported; it does not provide the required protocol |

on niri, place the wallpaper layer behind the desktop:

```kdl
layer-rule {
    match namespace="^wallr$"
    place-within-backdrop true
}
```

compositor behavior can vary by version. include the compositor version and
`wallr doctor` output when reporting a problem.

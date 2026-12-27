# examples

```sh
# switch immediately
wallr set ~/Pictures/wallpaper.png --duration 0 --no-theme

# transition from a corner
wallr set ~/Pictures/wallpaper.png -e grow -o bottom_right -d 850ms

# angled wipe
wallr set ~/Pictures/wallpaper.png -e wipe -a 45 -d 800ms

# target one output
wallr set ~/Pictures/wallpaper.png --monitor DP-1

# your own transition shader (see docs/custom-effects.md)
wallr effects validate ~/.config/wallr/effects/aurora-reveal.wgsl
wallr set ~/Pictures/wallpaper.png --effect aurora-reveal
wallr effects reload   # after editing a shader the daemon already loaded

# control live playback
wallr ipc pause
wallr ipc resume
wallr ipc seek 1:30
wallr ipc info
```

see the [cli reference](cli-reference.md) for all commands and options.

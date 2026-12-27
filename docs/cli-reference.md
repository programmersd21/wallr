# cli reference

`wallr` is the client. `wallr-daemon` is the wayland service. both binaries
are installed by `cargo install wallr` and included in release archives.

```sh
wallr --help
wallr set --help
wallr-daemon --help
```

help is colored in interactive terminals. command descriptions and status
labels use lowercase text; paths and configuration values keep their spelling.

## client commands

| command | purpose |
|:--|:--|
| `wallr set <path>` | set an image, gif, or video wallpaper |
| `wallr doctor` | check the session and available providers |
| `wallr config get <key>` | read a configuration value |
| `wallr config set <key> <value>` | update a configuration value |
| `wallr config path` | print the active configuration path |
| `wallr reload` | reload configuration and run reload commands |
| `wallr history` | list recent wallpapers by output |
| `wallr history restore <index>` | restore a saved wallpaper |
| `wallr history clear` | clear saved wallpaper paths |
| `wallr monitor list` | list connected outputs |
| `wallr monitor current` | show the first output in deterministic order |
| `wallr ipc <command>` | control playback or query daemon state |
| `wallr quit` | stop the daemon |
| `wallr daemon` | start the daemon in the foreground |

`wallr config set` can repair an invalid config file. wallr saves the original
as a hidden `.broken-*` backup beside it before writing the repaired config.

client options:

| option | purpose |
|:--|:--|
| `-c, --config <path>` | use a configuration file |
| `-v`, `-vv` | show debug or trace logging |
| `-q, --quiet` | suppress non-error output |
| `-h, --help` | show help |
| `-V, --version` | show the version |

## setting a wallpaper

```sh
wallr set <path> [options]
```

| option | purpose |
|:--|:--|
| `-m, --monitor <output>` | target one output |
| `--mode <mode>` | choose `fill`, `fit`, `stretch`, `center`, or `tile` |
| `--fps <fps>` | cap video presentation at 1 to 240 fps |
| `-t, --theme <provider>` | choose `matugen`, `wallust`, `pywal`, or `none` |
| `--no-theme` | skip theme generation |
| `-e, --effect <name>` | choose a transition |
| `-d, --duration <time>` | set its duration, such as `700ms` or `1.2s` |
| `-o, --origin <point>` | choose a preset or normalized `x,y` point |
| `-a, --angle <degrees>` | set the wipe angle |
| `--direction <x,y>` | set a wipe or slide direction |
| `--easing <curve>` | choose the transition curve |
| `--from`, `--to` | set fade endpoints |
| `--frequency`, `--amplitude` | set wave parameters |
| `--softness <value>` | set wipe-edge softness |

use `-` as the path to read an image from standard input. input is limited to
256 mib and cached under `~/.cache/wallr/stdin` so history and restore can use
it after the command exits. the cache prunes oldest files above 1 gib. see the
[transition reference](effects-reference.md) for effect names and behavior.

## custom effects

```sh
wallr effects list                    # built-in transitions + discovered custom effects
wallr effects validate ./mine.wgsl    # parse and validate one shader file
wallr effects reload                  # recompile custom effects in the running daemon
```

custom effects live in `$XDG_CONFIG_HOME/wallr/effects/` (usually
`~/.config/wallr/effects/`) and are selected by filename like any built-in:
`wallr set <path> --effect <shader-name>`. see
[custom WGSL effects](custom-effects.md) for the shader interface.

## daemon

`wallr daemon` starts `wallr-daemon` and waits for it to exit. for direct use:

```sh
wallr-daemon [-c <path>] [--max-fps <fps>] [-v | -vv] [-q]
```

`--max-fps` accepts 1 to 240. `-v` enables debug logs; `-vv` enables trace
logs. without verbosity, the daemon is quiet. `--quiet` limits output to
errors. `-c, --config` selects a configuration file; `-h, --help` and
`-V, --version` show daemon help and version. `wallr set` starts it when
`daemon.auto_start` is enabled.

## ipc

| command | purpose |
|:--|:--|
| `pause` / `resume` | pause or resume gif and video playback |
| `seek <time>` | seek to seconds, `mm:ss`, or `hh:mm:ss` |
| `status` | show daemon state and the latest post-apply hook or theme warning |
| `info` | show gpu, decoder, and output details |
| `reload` | reload the running daemon |
| `blank` / `restore` | blank an output or restore its wallpaper |
| `stop` | stop the daemon |

use `--monitor <output>` on playback commands to target one output. without
it, supported playback commands apply to all outputs.

## history

```sh
wallr history [--limit <count>] [--monitor <output>]
wallr history restore <index> [--monitor <output>] [transition options]
wallr history clear [--monitor <output>]
```

history is stored separately for each output. index `1` is the newest entry.
without `--monitor`, restore chooses the output with the newest history entry.
`history.limit` in the configuration controls how many entries are retained
for each output. a missing wallpaper file cannot be restored.

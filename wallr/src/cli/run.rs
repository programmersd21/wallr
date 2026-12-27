// all decoding, rendering, and filesystem work is dispatched through
// `spawn_blocking`; a current-thread scheduler avoids keeping one idle async
// worker per cpu in the long-lived daemon and keeps the ipc-only cli light.
fn main() {
    let cli = parse_cli();
    let result = if matches!(
        &cli.command,
        Commands::Config {
            subcommand: ConfigCommands::Path
        }
    ) {
        // handled before any runtime or config loading - it just prints a path.
        let path = cli.config.clone().unwrap_or_else(config::config_path);
        println!("{}", path.display().to_string().cyan());
        return;
    } else if let Commands::Daemon { max_fps } = &cli.command {
        // run the daemon in the foreground and wait for it: this process is
        // just the launcher, the daemon subcommand owns the terminal.
        daemon_command(cli.config.as_deref(), *max_fps, cli.verbose, cli.quiet)
            .and_then(|mut command| command.status().map_err(Into::into))
            .and_then(|status| {
                if status.success() {
                    Ok(())
                } else {
                    anyhow::bail!("wallr-daemon exited with {status}")
                }
            })
    } else {
        match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(4)
            .build()
        {
            Ok(runtime) => runtime.block_on(async_main(cli)),
            Err(error) => Err(error.into()),
        }
    };
    if let Err(error) = result {
        eprintln!("{} {}", "error:".red().bold(), error);
        std::process::exit(1);
    }
}

async fn async_main(cli: WallrCli) -> Result<()> {
    // default is off: a wallpaper cli shouldn't spam the terminal. -v is
    // debug, -vv trace, -q errors only.
    let filter = if cli.quiet {
        "wallr=error"
    } else if cli.verbose > 1 {
        "wallr=trace"
    } else if cli.verbose == 1 {
        "wallr=debug"
    } else {
        "wallr=off"
    };

    let _ = tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::new(filter))
        .try_init();

    let config_path_owned = cli.config.clone();
    let config_path = config_path_owned.as_deref();
    let config = match config::load_config(config_path) {
        Ok(config) => config,
        // `wallr config set -c new.yaml` is also how users create a fresh
        // config file. Keep that one command lenient, but report a missing
        // explicit file to every other command instead of silently using
        // defaults with the wrong socket/paths.
        Err(_err)
            if matches!(
                &cli.command,
                Commands::Config {
                    subcommand: ConfigCommands::Set { .. }
                }
            ) =>
        {
            WallrConfig::default()
        }
        Err(err) => return Err(err.into()),
    };

    match cli.command {
        Commands::Set {
            path,
            no_theme,
            theme,
            fps,
            monitor,
            mode,
            effect_args,
        } => {
            let socket_path = config::expand_path(&config.daemon.socket)?;
            // a successful connect is the only reliable "is it up" check.
            let daemon_running = tokio::net::UnixStream::connect(&socket_path).await.is_ok();

            if !daemon_running {
                if !config.daemon.auto_start {
                    anyhow::bail!(
                        "daemon is not running and daemon.auto_start is false; \
                         start it with `wallr daemon`"
                    );
                }
                // start it detached: the daemon outlives this cli invocation.
                let _ = daemon_command(config_path_owned.as_deref(), None, 0, false)?
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn()?;

                // poll the socket instead of guessing at a startup delay.
                let mut waited = 0u64;
                loop {
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                    waited += 100;
                    if tokio::net::UnixStream::connect(&socket_path).await.is_ok() {
                        break;
                    }
                    if waited >= 3000 {
                        anyhow::bail!(
                            "daemon did not start within 3 seconds. \
                             run `wallr daemon` manually and check for errors."
                        );
                    }
                }
            }

            let (effect, duration_ms) = pick_effect(&effect_args)?;

            // a `-` path reads image bytes from stdin (like `awww img -`),
            // staging them in a private temp file: downstream code paths key
            // gif/static decoding off the file extension.
            let path = if path.as_os_str() == "-" {
                use std::io::Read;
                let mut bytes = Vec::new();
                std::io::stdin()
                    .take(MAX_STDIN_BYTES + 1)
                    .read_to_end(&mut bytes)?;
                anyhow::ensure!(!bytes.is_empty(), "no image data on stdin");
                anyhow::ensure!(
                    bytes.len() as u64 <= MAX_STDIN_BYTES,
                    "stdin image exceeds the {} MiB limit",
                    MAX_STDIN_BYTES / (1024 * 1024)
                );
                let ext = detect_image_extension(&bytes);
                stage_stdin(&bytes, ext)?
            } else {
                path
            };
            // the daemon wants an absolute path; one that can't be
            // canonicalized (already deleted?) is sent as-is and will fail
            // there with a better message.
            let canonical_path = path.canonicalize().unwrap_or_else(|_| path.clone());
            let response = send_ipc_command(
                socket_path,
                IpcCommand::Preview {
                    path: canonical_path.to_string_lossy().to_string(),
                    effect: Some(effect),
                    duration_ms,
                    fps,
                    no_theme,
                    theme_override: theme,
                    monitor,
                    scaling_mode: mode.or(Some(config.wallpaper.mode.clone())),
                },
            )
            .await;
            ensure_response(response?)?;
            println!("{} {}", "✓".green().bold(), "wallpaper applied".green());
        }

        Commands::Doctor => {
            let engine = WallpaperEngine::new(config)?;
            let report = engine.doctor();
            println!("\n{}", "wallr doctor".bold());
            println!("{}", "─".repeat(32).dimmed());
            for check in &report.checks {
                let icon = match check.status {
                    DiagnosticStatus::Pass => "✓".green(),
                    DiagnosticStatus::Warn => "!".yellow(),
                    DiagnosticStatus::Fail => "✗".red(),
                };
                println!(
                    "  {} {:<22} {}",
                    icon,
                    check.name.to_ascii_lowercase().bold(),
                    check.message.dimmed()
                );
            }
            println!();
            // fails are the only thing that makes doctor exit non-zero -
            // warns are informational.
            if report.has_failures() {
                std::process::exit(1);
            }
        }

        Commands::Config { subcommand } => match subcommand {
            ConfigCommands::Path => {
                let path = config_path_owned.unwrap_or_else(config::config_path);
                println!("{}", path.display().to_string().cyan());
            }
            ConfigCommands::Get { key } => {
                let yaml = serde_yaml::to_string(&config)?;
                let value: serde_yaml::Value = serde_yaml::from_str(&yaml)?;
                match config_value(&value, &key) {
                    Some(found) => println!("{}", serde_yaml::to_string(found)?.trim_end()),
                    None => anyhow::bail!("unknown config key: {key}"),
                }
            }
            ConfigCommands::Set { key, value } => {
                // edit the file in place if it exists, otherwise materialize
                // the full default config first - so the new file is complete,
                // not just the one key.
                let path = cli.config.clone().unwrap_or_else(config::config_path);
                let (mut yaml, _) = config_yaml_for_set(&path, &config)?;
                // try to parse the value as yaml (numbers, bools), fall back
                // to a plain string.
                let replacement: serde_yaml::Value =
                    serde_yaml::from_str(&value).unwrap_or(serde_yaml::Value::String(value));
                set_config_value(&mut yaml, &key, replacement)?;
                write_config_atomic(&path, &serde_yaml::to_string(&yaml)?)?;
                println!("{} {}", "updated".green(), path.display());
            }
        },

        Commands::Reload => {
            let socket_path = config::expand_path(&config.daemon.socket)?;
            if tokio::net::UnixStream::connect(&socket_path).await.is_ok() {
                // daemon is up: it reloads and applies live values.
                let response =
                    ensure_response(send_ipc_command(socket_path, IpcCommand::Reload).await?)?;
                println!(
                    "{} {}",
                    "✓".green().bold(),
                    "configuration reloaded".green()
                );
                if let Some(msg) = response.message {
                    print_cli_message(&msg);
                }
            } else {
                // no daemon: just run the reload hooks so the user's
                // remaining apps still pick up the new theme.
                let engine = WallpaperEngine::new(config)?;
                tokio::task::spawn_blocking(move || engine.reload_blocking()).await??;
                println!("{} configuration and hooks reloaded", "✓".green());
            }
        }

        Commands::History {
            limit,
            monitor,
            subcommand,
        } => {
            let socket_path = config::expand_path(&config.daemon.socket)?;
            let daemon_running = tokio::net::UnixStream::connect(&socket_path).await.is_ok();
            // reading and clearing work with or without a daemon: the file is
            // shared and flock-protected either way. restore needs one.
            match subcommand {
                None => {
                    if daemon_running {
                        let response = ensure_response(
                            send_ipc_command(
                                socket_path,
                                IpcCommand::HistoryList {
                                    monitor,
                                    limit: Some(limit),
                                },
                            )
                            .await?,
                        )?;
                        if let Some(msg) = response.message {
                            println!("{msg}");
                        }
                    } else {
                        let history = wallr_core::history::HistoryFile::open(
                            wallr_core::history::HistoryStore::default_path(),
                        )?;
                        let guard = history.lock()?;
                        let store = guard.load();
                        let entries = store.list(monitor.as_deref(), limit);
                        if entries.is_empty() {
                            println!("no wallpaper history");
                        } else {
                            for (mon, idx, entry) in entries {
                                println!(
                                    "[{mon}] #{idx}  {}  {}",
                                    entry.timestamp,
                                    entry.path.display()
                                );
                            }
                        }
                    }
                }
                Some(wallr_common::cli::HistoryCommands::Restore {
                    index,
                    monitor: restore_monitor,
                    effect_args,
                }) => {
                    let (effect, duration_ms) = pick_effect(&effect_args)?;
                    // the monitor can come from either the parent command
                    // (`wallr history -m X restore N`) or the subcommand.
                    let target_monitor = restore_monitor.or(monitor);
                    let response = ensure_response(
                        send_ipc_command(
                            socket_path,
                            IpcCommand::HistoryRestore {
                                index,
                                monitor: target_monitor,
                                effect: Some(effect),
                                duration_ms,
                            },
                        )
                        .await?,
                    )?;
                    if let Some(msg) = response.message {
                        print_cli_message(&msg);
                    }
                    println!("{} restored wallpaper from history", "✓".green().bold());
                }
                Some(wallr_common::cli::HistoryCommands::Clear {
                    monitor: clear_monitor,
                }) => {
                    let target_monitor = clear_monitor.or(monitor);
                    if daemon_running {
                        ensure_response(
                            send_ipc_command(
                                socket_path,
                                IpcCommand::HistoryClear {
                                    monitor: target_monitor,
                                },
                            )
                            .await?,
                        )?;
                    } else {
                        let history = wallr_core::history::HistoryFile::open(
                            wallr_core::history::HistoryStore::default_path(),
                        )?;
                        let guard = history.lock()?;
                        let mut store = guard.load();
                        store.clear(target_monitor.as_deref());
                        guard.save(&store)?;
                    }
                    println!("{} wallpaper history cleared", "✓".green().bold());
                }
            }
        }

        Commands::Monitor { subcommand } => {
            use wallr_common::cli::MonitorCommands;
            let socket_path = config::expand_path(&config.daemon.socket)?;
            let response = match subcommand {
                MonitorCommands::List => {
                    send_ipc_command(socket_path, IpcCommand::MonitorList).await?
                }
                MonitorCommands::Current => {
                    send_ipc_command(socket_path, IpcCommand::MonitorCurrent).await?
                }
            };
            let response = ensure_response(response)?;
            if let Some(msg) = response.message {
                print_cli_message(&msg);
            }
        }

        Commands::Effects { subcommand } => match subcommand {
            EffectsCommands::List => {
                println!("{}", "built-in effects".bold());
                for name in wallr_common::effect::effect_names() {
                    println!("  {name}");
                }
                println!("{}", "custom effects".bold());
                let directory = wallr_core::effects::effects_dir()?;
                let discovery = wallr_core::effects::discover(&directory)?;
                if discovery.files.is_empty() {
                    println!("  none found in {}", directory.display());
                } else {
                    for file in discovery.files {
                        println!("  {}", file.name);
                    }
                }
                for diagnostic in discovery.diagnostics {
                    eprintln!("{} {diagnostic}", "warning:".yellow().bold());
                }
            }
            EffectsCommands::Validate { path } => {
                let path = if path.is_absolute() {
                    path
                } else {
                    std::env::current_dir()?.join(path)
                };
                if path.extension().is_none_or(|extension| extension != "wgsl") {
                    anyhow::bail!("custom effects must use the .wgsl extension");
                }
                let name = path
                    .file_stem()
                    .and_then(|stem| stem.to_str())
                    .ok_or_else(|| anyhow::anyhow!("effect filename must be valid UTF-8"))?;
                if !wallr_common::effect::is_custom_effect_name(name) {
                    anyhow::bail!("invalid custom effect filename: {name}");
                }
                let source = wallr_core::effects::read_source(&path)?;
                wallr_core::effects::validate_source(&source)?;
                println!("{} {}", "✓".green().bold(), format!("{name} is valid WGSL").green());
            }
            EffectsCommands::Reload => {
                let socket_path = config::expand_path(&config.daemon.socket)?;
                let response = ensure_response(
                    send_ipc_command(socket_path, IpcCommand::EffectsReload).await?,
                )?;
                println!("{} custom effects reloaded", "✓".green().bold());
                if let Some(message) = response.message {
                    print_cli_message(&message);
                }
            }
        },

        Commands::Quit => {
            let socket_path = config::expand_path(&config.daemon.socket)?;
            if tokio::net::UnixStream::connect(&socket_path).await.is_ok() {
                let response =
                    ensure_response(send_ipc_command(socket_path, IpcCommand::Stop).await?)?;
                if let Some(msg) = response.message {
                    print_cli_message(&msg);
                }
            } else {
                anyhow::bail!("daemon is not running");
            }
        }

        Commands::Daemon { max_fps } => {
            let status = daemon_command(
                config_path_owned.as_deref(),
                max_fps,
                cli.verbose,
                cli.quiet,
            )?
            .status()?;
            if !status.success() {
                anyhow::bail!("wallr-daemon exited with {status}");
            }
        }

        Commands::Ipc { subcommand } => {
            let socket_path = config::expand_path(&config.daemon.socket)?;
            let cmd = match subcommand {
                IpcCommands::Pause { monitor } => IpcCommand::Pause { monitor },
                IpcCommands::Resume { monitor } => IpcCommand::Resume { monitor },
                IpcCommands::Reload => IpcCommand::Reload,
                IpcCommands::Stop => IpcCommand::Stop,
                IpcCommands::Status => IpcCommand::Status,
                IpcCommands::Info { monitor } => IpcCommand::Info { monitor },
                IpcCommands::Seek { timestamp, monitor } => {
                    // "1:30" and "90" and "1.5" all end up as milliseconds.
                    let timestamp_ms = wallr_common::cli::parse_timestamp_ms(&timestamp)
                        .map_err(|e| anyhow::anyhow!(e))?;
                    IpcCommand::Seek {
                        timestamp_ms,
                        monitor,
                    }
                }
                IpcCommands::Blank {
                    monitor,
                    effect_args,
                } => {
                    let (effect, duration_ms) = pick_effect(&effect_args)?;
                    // only send an effect if the user actually asked for one;
                    // none lets the daemon pick its own default.
                    let opt_effect = if effect_args.effect.is_some()
                        || effect_args.from.is_some()
                        || effect_args.to.is_some()
                    {
                        Some(effect)
                    } else {
                        None
                    };
                    IpcCommand::Blank {
                        monitor,
                        effect: opt_effect,
                        duration_ms,
                    }
                }
                IpcCommands::Restore {
                    monitor,
                    effect_args,
                } => {
                    let (effect, duration_ms) = pick_effect(&effect_args)?;
                    let opt_effect = if effect_args.effect.is_some()
                        || effect_args.from.is_some()
                        || effect_args.to.is_some()
                    {
                        Some(effect)
                    } else {
                        None
                    };
                    IpcCommand::Restore {
                        monitor,
                        effect: opt_effect,
                        duration_ms,
                    }
                }
            };
            let response = ensure_response(send_ipc_command(socket_path, cmd).await?)?;
            if let Some(msg) = response.message {
                print_cli_message(&msg);
            }
        }
    }

    Ok(())
}


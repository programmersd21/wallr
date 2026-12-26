// builds the command for the sibling wallr-daemon binary (same directory as
// this executable). used both to auto-start the daemon and for `wallr daemon`.
fn daemon_command(
    config_path: Option<&std::path::Path>,
    max_fps: Option<u32>,
    verbose: u8,
    quiet: bool,
) -> anyhow::Result<std::process::Command> {
    let daemon = std::env::current_exe()?.with_file_name("wallr-daemon");
    let mut command = std::process::Command::new(daemon);
    if let Some(path) = config_path {
        command.arg("--config").arg(path);
    }
    if let Some(fps) = max_fps {
        command.arg("--max-fps").arg(fps.to_string());
    }
    if verbose > 0 {
        command.arg(format!("-{}", "v".repeat(usize::from(verbose))));
    }
    if quiet {
        command.arg("--quiet");
    }
    Ok(command)
}

// rewrites clap's help template, recursively, for every subcommand. the
// default template is fine for --help but this one matches the manual.
fn help_command(command: clap::Command) -> clap::Command {
    command
        .help_template(
            "{before-help}{name}\n{about-with-newline}\nusage:\n  {usage}\n\narguments:\n{positionals}\noptions:\n{options}{after-help}",
        )
        .disable_help_flag(true)
        .mut_args(|arg| {
            if arg.get_id() == "help" {
                arg.help("show help")
            } else {
                arg
            }
        })
        .mut_subcommands(help_command)
}

fn parse_cli() -> WallrCli {
    let matches = help_command(WallrCli::command()).get_matches();
    WallrCli::from_arg_matches(&matches).unwrap_or_else(|error| error.exit())
}


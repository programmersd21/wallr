// unwraps a daemon response into a Result: success is Ok, everything else is
// an error carrying the daemon's message.
fn ensure_response(response: IpcResponse) -> anyhow::Result<IpcResponse> {
    if response.success {
        Ok(response)
    } else {
        anyhow::bail!(
            "{}",
            response
                .message
                .unwrap_or_else(|| "daemon reported failure".to_string())
        )
    }
}

// the daemon speaks plain text, so color is guessed from the shape of each
// line: error-ish lines go red, "label: value" gets a cyan label, the rest is
// green. indentation is preserved.
fn print_cli_message(message: &str) {
    for line in message.trim_end().lines() {
        let trimmed = line.trim_start();
        let indent = &line[..line.len() - trimmed.len()];
        let lower = trimmed.to_ascii_lowercase();

        if lower.starts_with("error")
            || lower.starts_with("failed")
            || lower.starts_with("no ")
            || lower.starts_with("unknown ")
        {
            println!("{}{}", indent, trimmed.red());
        } else if let Some((label, value)) = trimmed.split_once(':') {
            println!("{}{}: {}", indent, label.cyan().bold(), value.trim_start());
        } else {
            println!("{}{}", indent, trimmed.green());
        }
    }
}

/// combine cli `--effect`/override flags into the transition effect.
/// with no `--effect` flag the default is a plain linear crossfade,
/// matching awww's default `simple` feel; explicit `-e fade` keeps polish.
fn pick_effect(effect_args: &EffectArgs) -> anyhow::Result<(Effect, Option<u32>)> {
    effect_args.validate().map_err(anyhow::Error::msg)?;
    let effect = effect_args.to_effect(Effect::Fade(FadeParams {
        easing: wallr_common::effect::Easing::Linear,
        ..FadeParams::default()
    }));
    // duration is parsed here rather than by clap because "700ms"/"1.2s" are
    // a custom format; u32::try_from catches absurdly long ones.
    let duration_ms = effect_args
        .duration
        .as_deref()
        .map(wallr_common::config::parse_duration)
        .transpose()?
        .map(|duration| {
            u32::try_from(duration.as_millis()).map_err(|_| {
                anyhow::anyhow!(
                    "transition duration {}ms exceeds the supported maximum",
                    duration.as_millis()
                )
            })
        })
        .transpose()?;
    Ok((effect, duration_ms))
}


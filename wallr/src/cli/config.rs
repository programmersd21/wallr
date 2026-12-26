/// looks up a dot-separated key ("daemon.socket") in the yaml tree.
fn config_value<'a>(value: &'a serde_yaml::Value, key: &str) -> Option<&'a serde_yaml::Value> {
    key.split('.')
        .try_fold(value, |current, part| current.get(part))
}

// writes a dotted key too, but only if it already exists: a typo'd key is an
// error, not a new yaml branch that silently does nothing.
fn set_config_value(
    value: &mut serde_yaml::Value,
    key: &str,
    replacement: serde_yaml::Value,
) -> anyhow::Result<()> {
    let parts: Vec<&str> = key.split('.').collect();
    if parts.is_empty() {
        anyhow::bail!("config key cannot be empty");
    }
    let mut current = value;
    for part in &parts[..parts.len() - 1] {
        current = current
            .get_mut(*part)
            .ok_or_else(|| anyhow::anyhow!("unknown config key: {key}"))?;
    }
    let last = parts[parts.len() - 1];
    if last.is_empty() || current.get(last).is_none() {
        anyhow::bail!("unknown config key: {key}");
    }
    current[last] = replacement;
    Ok(())
}

fn config_yaml_for_set(
    path: &std::path::Path,
    fallback: &WallrConfig,
) -> anyhow::Result<(serde_yaml::Value, Option<std::path::PathBuf>)> {
    if !path.exists() {
        return Ok((serde_yaml::to_value(fallback)?, None));
    }

    match config::load_config(Some(path)) {
        Ok(existing) => Ok((serde_yaml::to_value(existing)?, None)),
        Err(error) => {
            let file_name = path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("config");
            let backup = (0u32..)
                .map(|attempt| {
                    path.with_file_name(format!(
                        ".{file_name}.broken-{}-{attempt}",
                        std::process::id()
                    ))
                })
                .find(|candidate| !candidate.exists())
                .ok_or_else(|| anyhow::anyhow!("could not choose a config backup path"))?;
            std::fs::copy(path, &backup)?;
            eprintln!(
                "{} invalid config backed up to {} ({error})",
                "warning:".yellow(),
                backup.display()
            );
            Ok((serde_yaml::to_value(fallback)?, Some(backup)))
        }
    }
}

fn write_config_atomic(path: &std::path::Path, contents: &str) -> anyhow::Result<()> {
    use std::io::Write as _;

    let parent = path.parent().unwrap_or_else(|| std::path::Path::new("."));
    std::fs::create_dir_all(parent)?;
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| anyhow::anyhow!("config path has no file name"))?;
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_nanos();
    let temporary = parent.join(format!(".{file_name}.{}.{}.tmp", std::process::id(), nonce));
    let permissions = std::fs::metadata(path)
        .ok()
        .map(|metadata| metadata.permissions());
    let result = (|| {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)?;
        file.write_all(contents.as_bytes())?;
        if let Some(permissions) = permissions {
            file.set_permissions(permissions)?;
        }
        file.sync_all()?;
        std::fs::rename(&temporary, path)?;
        std::fs::File::open(parent)?.sync_all()?;
        Ok::<_, anyhow::Error>(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}


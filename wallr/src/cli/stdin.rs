// magic-byte sniffing for stdin images - the extension matters because the
// daemon picks its gif/static/video pipeline by extension.
fn detect_image_extension(bytes: &[u8]) -> &'static str {
    if bytes.starts_with(b"GIF8") {
        "gif"
    } else if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        "png"
    } else if bytes.starts_with(b"\xff\xd8\xff") {
        "jpg"
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        "webp"
    } else {
        // let the image decoder report the actual format. png is the common
        // screenshot format and is also what grim emits.
        "png"
    }
}

// Stdin wallpapers need a durable path because wallpaper state and history
// may refer to them after this CLI process exits.
fn stage_stdin(bytes: &[u8], extension: &str) -> anyhow::Result<std::path::PathBuf> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;

    let directory = dirs::cache_dir()
        .ok_or_else(|| anyhow::anyhow!("could not find the user cache directory"))?
        .join("wallr")
        .join("stdin");
    std::fs::create_dir_all(&directory)?;
    let mut attempt = 0u32;
    loop {
        let path = directory.join(format!(
            "wallr-stdin-{}-{}-{}.{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos(),
            attempt,
            extension
        ));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
        {
            Ok(mut file) => {
                file.write_all(bytes)?;
                file.flush()?;
                drop(file);
                prune_stdin_cache(&directory, &path, MAX_STDIN_CACHE_BYTES)?;
                return Ok(path);
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                attempt = attempt.wrapping_add(1);
            }
            Err(err) => return Err(err.into()),
        }
    }
}

fn prune_stdin_cache(
    directory: &std::path::Path,
    newest: &std::path::Path,
    max_bytes: u64,
) -> std::io::Result<()> {
    let mut files = Vec::new();
    let mut total = 0u64;
    for entry in std::fs::read_dir(directory)? {
        let entry = entry?;
        if !entry.file_type()?.is_file()
            || !entry
                .file_name()
                .to_string_lossy()
                .starts_with("wallr-stdin-")
        {
            continue;
        }
        let metadata = entry.metadata()?;
        let size = metadata.len();
        total = total.saturating_add(size);
        if entry.path() != newest {
            files.push((
                metadata.modified().unwrap_or(std::time::UNIX_EPOCH),
                entry.path(),
                size,
            ));
        }
    }
    files.sort_by_key(|(modified, _, _)| *modified);
    for (_, path, size) in files {
        if total <= max_bytes {
            break;
        }
        std::fs::remove_file(path)?;
        total = total.saturating_sub(size);
    }
    Ok(())
}


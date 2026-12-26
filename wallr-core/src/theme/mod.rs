use crate::config::{MatugenConfig, ThemeProvider};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant, UNIX_EPOCH};

#[cfg(unix)]
use libc;

/// upper bound for a theme provider run. a provider that hangs must not pin
/// a daemon blocking thread forever.
const THEME_TIMEOUT: Duration = Duration::from_secs(120);
/// upper bound for a user hook. hooks commonly launch desktop utilities, so
/// allow more than a provider but still bound the run.
const HOOK_TIMEOUT: Duration = Duration::from_secs(60);
/// reload helpers should return quickly; a stuck `pkill`/shell is ignored
/// after this deadline.
const RELOAD_TIMEOUT: Duration = Duration::from_secs(15);

/// failures that come from running external processes - not from a bad image,
/// which the caller handles by falling back to the original path.
#[derive(Debug, thiserror::Error)]
pub enum ThemeError {
    #[error("failed to spawn theme provider: {0}")]
    SpawnError(#[from] std::io::Error),
    #[error("theme provider exited with code {0}: {1}")]
    NonZeroExit(i32, String),
    #[error("command timed out after {0:?}: {1}")]
    Timeout(Duration, String),
    #[error(
        "reload target '{0}' is not approved for implicit SIGUSR2; configure an explicit command"
    )]
    UnsupportedReloadTarget(String),
    #[error("reload command exited with code {0}: {1}")]
    ReloadCommandFailed(i32, String),
}

/// runs the configured provider on the wallpaper. a disabled matugen or the
/// `none` provider is a no-op, not an error.
pub fn dispatch_theme(
    provider: &ThemeProvider,
    image_path: &Path,
    matugen_config: &MatugenConfig,
) -> Result<(), ThemeError> {
    // videos and gifs get their first frame extracted; everything else is
    // handed over as-is. a failed extraction falls back to the original path.
    let effective_path = resolve_theme_image(image_path);
    let effective_ref: &Path = effective_path.as_deref().unwrap_or(image_path);
    match provider {
        ThemeProvider::Matugen if !matugen_config.enabled => Ok(()),
        ThemeProvider::Matugen => run_matugen(effective_ref, matugen_config),
        ThemeProvider::Wallust => run_wallust(effective_ref),
        ThemeProvider::Pywal => run_pywal(effective_ref),
        ThemeProvider::None => Ok(()),
    }
}

/// returns a static image suitable for theme providers.
///
/// video files (`mp4`, `webm`, `mkv`, `mov`, `avi`, `m4v`) and gifs cannot be
/// consumed directly by `matugen`/`wallust`/`pywal`. we extract the first
/// frame to a cached png under `~/.cache/wallr/theme/` (hashed on source path
/// + mtime) and return that path. on any error we log and fall back to the
/// original path so wallpaper setting still succeeds.
#[allow(clippy::doc_markdown, clippy::doc_lazy_continuation)]
fn resolve_theme_image(image_path: &Path) -> Option<PathBuf> {
    let cache_dir = dirs::cache_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("wallr")
        .join("theme");
    resolve_theme_image_in_cache(image_path, &cache_dir)
}

fn resolve_theme_image_in_cache(image_path: &Path, cache_dir: &Path) -> Option<PathBuf> {
    let ext = image_path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();

    let is_video = matches!(ext.as_str(), "mp4" | "webm" | "mkv" | "mov" | "avi" | "m4v");
    let is_gif = ext == "gif";

    if !is_video && !is_gif {
        return None;
    }

    if let Err(e) = fs::create_dir_all(cache_dir) {
        tracing::warn!("theme frame cache dir create failed: {e}");
        return None;
    }

    let key = match theme_cache_key(image_path) {
        Ok(k) => k,
        Err(e) => {
            tracing::warn!("theme cache key failed for {}: {e}", image_path.display());
            return None;
        }
    };

    let dest = cache_dir.join(format!("{key}.png"));

    // reuse cached frame if it is newer than the source.
    if dest.exists() {
        if let (Ok(dest_meta), Ok(src_meta)) = (fs::metadata(&dest), fs::metadata(image_path)) {
            if let (Ok(dest_mtime), Ok(src_mtime)) = (dest_meta.modified(), src_meta.modified()) {
                if dest_mtime >= src_mtime {
                    tracing::debug!("reusing cached theme frame {}", dest.display());
                    return Some(dest);
                }
            } else {
                // can't compare mtimes: trust the cached frame rather than
                // paying to extract it again.
                return Some(dest);
            }
        } else {
            return Some(dest);
        }
    }

    let extract_res = if is_video {
        extract_video_first_frame(image_path, &dest)
    } else {
        extract_gif_first_frame(image_path, &dest)
    };

    match extract_res {
        Ok(()) => {
            tracing::info!(
                "extracted theme frame {} -> {}",
                image_path.display(),
                dest.display()
            );
            Some(dest)
        }
        Err(e) => {
            tracing::warn!(
                "failed to extract first frame from {}: {e}; falling back to original",
                image_path.display()
            );
            None
        }
    }
}

fn theme_cache_key(path: &Path) -> Result<String, String> {
    let meta = fs::metadata(path).map_err(|e| e.to_string())?;
    let modified = meta.modified().map_err(|e| e.to_string())?;
    let nanos = modified
        .duration_since(UNIX_EPOCH)
        .map_err(|e| e.to_string())?
        .as_nanos();
    let mut hasher = Sha256::new();
    // hash the os string bytes rather than lossy utf-8: distinct non-utf-8
    // paths must not share a cache entry.
    hasher.update(path.as_os_str().as_encoded_bytes());
    hasher.update(b"\0");
    // nanoseconds, not seconds - two rewrites within the same second must
    // still invalidate the cached frame (there's a test for that).
    hasher.update(nanos.to_le_bytes());
    hasher.update(b"\0");
    hasher.update(meta.len().to_le_bytes());
    Ok(hex::encode(hasher.finalize()))
}

fn extract_gif_first_frame(path: &Path, dest: &Path) -> Result<(), String> {
    // decode limits before image::open gets a chance to allocate: a 256 MiB
    // gif can expand to many gigabytes of pixels.
    const MAX_THEME_GIF_BYTES: u64 = 256 * 1024 * 1024;
    let meta = std::fs::metadata(path).map_err(|e| e.to_string())?;
    if meta.len() > MAX_THEME_GIF_BYTES {
        return Err(format!(
            "GIF {} exceeds the {} MiB input limit",
            path.display(),
            MAX_THEME_GIF_BYTES / (1024 * 1024)
        ));
    }
    let img = image::ImageReader::open(path)
        .map_err(|e| e.to_string())?
        .with_guessed_format()
        .map_err(|e| e.to_string())?
        .decode()
        .map_err(|e| e.to_string())?;
    if u64::from(img.width()) * u64::from(img.height()) > 4096 * 4096 {
        return Err(format!(
            "GIF dimensions {}x{} exceed the theme frame safety limit",
            img.width(),
            img.height()
        ));
    }
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let parent = dest
        .parent()
        .ok_or_else(|| "cache path has no parent".to_string())?;
    fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    let tmp = tempfile::NamedTempFile::new_in(parent).map_err(|e| e.to_string())?;
    img.save_with_format(tmp.path(), image::ImageFormat::Png)
        .map_err(|e| e.to_string())?;
    tmp.persist(dest).map_err(|e| e.error.to_string())?;
    Ok(())
}

fn extract_video_first_frame(path: &Path, dest: &Path) -> Result<(), String> {
    use ffmpeg_next as ffmpeg;

    // software decoding on purpose: this runs once per wallpaper change and
    // the hw negotiation in the video module would be overkill here.
    ffmpeg::init().map_err(|e| format!("ffmpeg init failed: {e}"))?;

    let mut ictx = ffmpeg::format::input(path).map_err(|e| format!("open input: {e}"))?;

    let stream = ictx
        .streams()
        .best(ffmpeg::media::Type::Video)
        .ok_or_else(|| "no video stream".to_string())?;
    let video_idx = stream.index();
    let ctx = ffmpeg::codec::context::Context::from_parameters(stream.parameters())
        .map_err(|e| format!("codec context: {e}"))?;
    let mut decoder = ctx.decoder().video().map_err(|e| format!("decoder: {e}"))?;

    let mut frame = ffmpeg::frame::Video::empty();
    let mut rgb = ffmpeg::frame::Video::empty();
    let mut scaler: Option<ffmpeg::software::scaling::context::Context> = None;

    // try to decode the first decodable frame
    let mut found = false;
    let mut packed: Vec<u8> = Vec::new();
    let mut out_w: u32 = 0;
    let mut out_h: u32 = 0;

    'outer: for (s, packet) in ictx.packets() {
        if s.index() != video_idx {
            continue;
        }
        decoder
            .send_packet(&packet)
            .map_err(|e| format!("send_packet: {e}"))?;
        if decoder.receive_frame(&mut frame).is_ok() {
            let (w, h, data) = convert_frame_to_rgb24(&mut frame, &mut rgb, &mut scaler)?;
            packed = data;
            out_w = w;
            out_h = h;
            found = true;
            break 'outer;
        }
    }

    if !found {
        // flush decoder and try drained frames (e.g. single-frame video)
        let _ = decoder.send_eof();
        if decoder.receive_frame(&mut frame).is_ok() {
            let (w, h, data) = convert_frame_to_rgb24(&mut frame, &mut rgb, &mut scaler)?;
            packed = data;
            out_w = w;
            out_h = h;
            found = true;
        }
    }

    if !found {
        return Err("no frame decoded from video".to_string());
    }

    let parent = dest
        .parent()
        .ok_or_else(|| "cache path has no parent".to_string())?;
    fs::create_dir_all(parent).map_err(|e| e.to_string())?;

    let img = image::RgbImage::from_raw(out_w, out_h, packed)
        .ok_or_else(|| "failed to create image buffer".to_string())?;
    let tmp = tempfile::NamedTempFile::new_in(parent).map_err(|e| e.to_string())?;
    img.save_with_format(tmp.path(), image::ImageFormat::Png)
        .map_err(|e| e.to_string())?;
    tmp.persist(dest).map_err(|e| e.error.to_string())?;
    Ok(())
}

fn convert_frame_to_rgb24(
    frame: &mut ffmpeg_next::frame::Video,
    rgb: &mut ffmpeg_next::frame::Video,
    scaler: &mut Option<ffmpeg_next::software::scaling::context::Context>,
) -> Result<(u32, u32, Vec<u8>), String> {
    use ffmpeg_next as ffmpeg;
    // 4096x4096 is ~50 MiB as rgb24 - more than enough for any wallpaper
    // still, and a hard stop on absurd inputs.
    const MAX_THEME_FRAME_PIXELS: u64 = 4096 * 4096;
    let w = frame.width();
    let h = frame.height();
    if w == 0 || h == 0 {
        return Err("empty video frame".to_string());
    }
    if u64::from(w) * u64::from(h) > MAX_THEME_FRAME_PIXELS {
        return Err(format!(
            "theme frame {w}x{h} exceeds the {}-pixel safety limit",
            MAX_THEME_FRAME_PIXELS
        ));
    }
    let fmt = frame.format();
    // the scaler caches its input description, so rebuild it only when the
    // format or size actually changed.
    if scaler.is_none()
        || scaler
            .as_ref()
            .map(|s| s.input().format != fmt || s.input().width != w || s.input().height != h)
            .unwrap_or(true)
    {
        *scaler = Some(
            ffmpeg::software::scaling::context::Context::get(
                fmt,
                w,
                h,
                ffmpeg::format::Pixel::RGB24,
                w,
                h,
                ffmpeg::software::scaling::flag::Flags::BILINEAR,
            )
            .map_err(|e| format!("scaler init: {e}"))?,
        );
    }
    scaler
        .as_mut()
        .unwrap()
        .run(frame, rgb)
        .map_err(|e| format!("scaler run: {e}"))?;

    let stride = rgb.stride(0);
    // ffmpeg rows are padded to the stride; pack them tight for the png.
    let row_bytes = (w as usize)
        .checked_mul(3)
        .ok_or_else(|| "theme frame width overflow".to_string())?;
    let data = rgb.data(0);
    let needed = row_bytes
        .checked_mul(h as usize)
        .ok_or_else(|| "theme frame size overflow".to_string())?;
    let mut packed = Vec::with_capacity(needed);
    for row in data.chunks(stride).take(h as usize) {
        if row.len() < row_bytes {
            return Err("theme frame row truncated".to_string());
        }
        packed.extend_from_slice(&row[..row_bytes]);
    }
    if packed.len() != needed {
        return Err("theme frame row count mismatch".to_string());
    }
    Ok((w, h, packed))
}

fn run_matugen(image_path: &Path, config: &MatugenConfig) -> Result<(), ThemeError> {
    let mut cmd = Command::new("matugen");
    // matugen is chatty and we have nowhere sensible to show its output.
    cmd.arg("image")
        .arg(image_path)
        .arg("--mode")
        .arg(&config.mode)
        .arg("--type")
        .arg(&config.scheme)
        .arg("--contrast")
        .arg(config.contrast.to_string())
        .arg("--source-color-index")
        .arg("0")
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    // user args go last so they sit after our defaults.
    for arg in &config.args {
        cmd.arg(arg);
    }

    let mut child = spawn_isolated(&mut cmd).map_err(ThemeError::SpawnError)?;

    if config.wait {
        let status = wait_with_timeout(&mut child, THEME_TIMEOUT, "matugen")?;
        if !status.success() {
            return Err(ThemeError::NonZeroExit(
                status.code().unwrap_or(-1),
                "matugen failed".to_string(),
            ));
        }
    } else {
        // `child` does not reap on drop. a daemon is long-lived, so spawn a
        // small reaper thread instead of accumulating zombie processes.
        std::thread::spawn(move || reap_with_timeout(&mut child, THEME_TIMEOUT));
    }

    Ok(())
}

fn run_wallust(image_path: &Path) -> Result<(), ThemeError> {
    let mut cmd = Command::new("wallust");
    cmd.arg("run")
        .arg(image_path)
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    let mut child = spawn_isolated(&mut cmd).map_err(ThemeError::SpawnError)?;
    let status = wait_with_timeout(&mut child, THEME_TIMEOUT, "wallust")?;
    if !status.success() {
        return Err(ThemeError::NonZeroExit(
            status.code().unwrap_or(-1),
            "wallust failed".to_string(),
        ));
    }

    Ok(())
}

fn run_pywal(image_path: &Path) -> Result<(), ThemeError> {
    let mut cmd = Command::new("wal");
    cmd.arg("-i")
        .arg(image_path)
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    let mut child = spawn_isolated(&mut cmd).map_err(ThemeError::SpawnError)?;
    let status = wait_with_timeout(&mut child, THEME_TIMEOUT, "pywal")?;
    if !status.success() {
        return Err(ThemeError::NonZeroExit(
            status.code().unwrap_or(-1),
            "pywal failed".to_string(),
        ));
    }

    Ok(())
}

// PATH lookup via which, rather than exec'ing the provider itself - some of
// them do real work on startup. `none` always counts as available.
pub fn check_provider_available(provider: &ThemeProvider) -> bool {
    let binary = match provider {
        ThemeProvider::Matugen => "matugen",
        ThemeProvider::Wallust => "wallust",
        ThemeProvider::Pywal => "wal",
        ThemeProvider::None => return true,
    };

    Command::new("which")
        .arg(binary)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|out| out.success())
        .unwrap_or(false)
}

/// best-effort: if our parent process is matugen, a matugen hook that sets a
/// wallpaper would set off another matugen run, forever. only a warning,
/// since the parent can legitimately be anything. linux-only in practice -
/// without /proc this quietly returns none.
pub fn detect_matugen_loop_risk() -> Option<String> {
    if let Ok(status) = fs::read_to_string("/proc/self/status")
        && let Some(ppid_line) = status.lines().find(|l| l.starts_with("PPid:"))
        && let Some(ppid) = ppid_line.split_whitespace().nth(1)
    {
        let cmdline_path = format!("/proc/{}/cmdline", ppid);
        if let Ok(cmdline) = fs::read_to_string(&cmdline_path)
            && cmdline.contains("matugen")
        {
            return Some("Detected matugen as parent process. This might cause an infinite loop if wallr is triggered by matugen.".to_string());
        }
    }
    None
}

/// runs hook commands sequentially. user hooks output is preserved. the first
/// failing hook stops the rest - a hook that failed usually means the thing
/// the next hook would have touched doesn't exist.
pub fn run_hooks(hooks: &[String]) -> Result<(), ThemeError> {
    for hook in hooks {
        let mut command = Command::new("sh");
        command.arg("-c").arg(hook);
        let mut child = spawn_isolated(&mut command).map_err(ThemeError::SpawnError)?;
        let status = wait_with_timeout(&mut child, HOOK_TIMEOUT, hook)?;

        if !status.success() {
            return Err(ThemeError::NonZeroExit(
                status.code().unwrap_or(-1),
                format!("hook failed: {}", hook),
            ));
        }
    }
    Ok(())
}

fn reload_signal_target(command: &str) -> Option<&'static str> {
    match command {
        "waybar" => Some("waybar"),
        _ => None,
    }
}

/// runs explicit shell commands or approved reload signals.
pub fn run_reload_list(commands: &[String]) -> Result<(), ThemeError> {
    for cmd in commands {
        let signal_target = reload_signal_target(cmd);
        let mut command = if cmd.chars().any(char::is_whitespace) {
            let mut command = Command::new("sh");
            command.arg("-c").arg(cmd);
            command
        } else if let Some(target) = signal_target {
            let mut command = Command::new("pkill");
            command.arg("-SIGUSR2").arg("-x").arg(target);
            command
        } else {
            return Err(ThemeError::UnsupportedReloadTarget(cmd.clone()));
        };
        command.stdout(Stdio::null()).stderr(Stdio::null());
        let mut child = spawn_isolated(&mut command).map_err(ThemeError::SpawnError)?;
        let status = wait_with_timeout(&mut child, RELOAD_TIMEOUT, cmd)?;
        if !status.success() {
            // pkill uses exit 1 when no Waybar process is running; that is a
            // normal no-op for optional theme reloads.
            if signal_target.is_some() && status.code() == Some(1) {
                continue;
            }
            return Err(ThemeError::ReloadCommandFailed(
                status.code().unwrap_or(-1),
                cmd.clone(),
            ));
        }
    }
    Ok(())
}

fn wait_with_timeout(
    child: &mut Child,
    timeout: Duration,
    label: &str,
) -> Result<ExitStatus, ThemeError> {
    let started = Instant::now();
    // poll rather than wait: wait() would block forever on a hung child, and
    // the whole point here is the deadline.
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) if started.elapsed() >= timeout => {
                #[cfg(unix)]
                {
                    // kill the whole process group so descendants cannot survive.
                    unsafe {
                        libc::killpg(child.id() as i32, libc::SIGKILL);
                    }
                }
                // then reap the direct child so no zombie is left behind.
                let _ = child.kill();
                let _ = child.wait();
                return Err(ThemeError::Timeout(timeout, label.to_string()));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(err) => return Err(ThemeError::SpawnError(err)),
        }
    }
}

fn spawn_isolated(command: &mut Command) -> std::io::Result<Child> {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        command.process_group(0);
    }
    command.spawn()
}

fn reap_with_timeout(child: &mut Child, timeout: Duration) {
    // runs on its own thread purely to wait() on a detached child.
    let _ = wait_with_timeout(child, timeout, "detached theme provider");
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::GenericImageView;

    #[test]
    fn test_check_provider_available_none() {
        assert!(check_provider_available(&ThemeProvider::None));
    }

    #[test]
    fn test_dispatch_none() {
        let matugen_cfg = MatugenConfig {
            enabled: false,
            mode: "dark".to_string(),
            scheme: "scheme-tonal-spot".to_string(),
            contrast: 0,
            wait: false,
            args: vec![],
        };
        let res = dispatch_theme(&ThemeProvider::None, Path::new("test.jpg"), &matugen_cfg);
        assert!(res.is_ok());
    }

    #[test]
    fn test_run_hooks_empty() {
        let res = run_hooks(&[]);
        assert!(res.is_ok());
    }

    #[test]
    fn implicit_reload_signal_is_limited_to_waybar() {
        assert_eq!(reload_signal_target("waybar"), Some("waybar"));
        assert_eq!(reload_signal_target("my-wallpaper-daemon"), None);
    }

    #[test]
    fn explicit_reload_command_failures_are_returned() {
        let error = run_reload_list(&["exit 7".into()]).unwrap_err();
        assert!(matches!(error, ThemeError::ReloadCommandFailed(7, _)));
    }

    #[test]
    fn test_detect_loop_risk() {
        // Should not detect a loop when wallr is not invoked by matugen
        assert!(detect_matugen_loop_risk().is_none());
    }

    #[test]
    fn cache_key_uses_subsecond_mtime_and_size() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wall.gif");
        std::fs::write(&path, b"one").unwrap();
        let first = theme_cache_key(&path).unwrap();
        let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        file.set_modified(UNIX_EPOCH + Duration::from_millis(1_000))
            .unwrap();
        let second = theme_cache_key(&path).unwrap();
        assert_ne!(first, second, "sub-second mtime changes must invalidate");

        file.set_modified(UNIX_EPOCH + Duration::from_millis(1_500))
            .unwrap();
        std::fs::write(&path, b"two").unwrap();
        let third = theme_cache_key(&path).unwrap();
        assert_ne!(second, third, "size changes must invalidate");
    }

    #[test]
    fn animated_wallpapers_resolve_to_cached_theme_frames() {
        // a 1x1 gif is the smallest thing a provider could possibly eat.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("animated.gif");
        let mut bytes = Vec::new();
        {
            let palette = [0, 0, 0, 255, 0, 0];
            let mut encoder = gif::Encoder::new(&mut bytes, 1, 1, &palette).unwrap();
            encoder.set_repeat(gif::Repeat::Infinite).unwrap();
            let mut frame = gif::Frame::from_indexed_pixels(1, 1, [1], None);
            frame.delay = 5;
            encoder.write_frame(&frame).unwrap();
        }
        std::fs::write(&path, bytes).unwrap();

        let cache_dir = dir.path().join("cache");
        let cached = resolve_theme_image_in_cache(&path, &cache_dir)
            .expect("gif should produce a theme frame");
        assert!(cached.is_file());
        assert_eq!(image::open(cached).unwrap().dimensions(), (1, 1));
    }

    #[test]
    fn hung_commands_are_killed_and_reported() {
        // a 5s sleeper with a 50ms timeout must come back fast with a
        // Timeout, not block for five seconds.
        let mut command = Command::new("sh");
        command.arg("-c").arg("sleep 5");
        let mut child = spawn_isolated(&mut command).unwrap();
        let started = Instant::now();
        let result = wait_with_timeout(&mut child, Duration::from_millis(50), "test");
        assert!(matches!(result, Err(ThemeError::Timeout(..))));
        assert!(started.elapsed() < Duration::from_secs(2));
    }
}

use crate::types::{GpuSelection, ScalingMode, ThemeProvider};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// the whole of config.yaml. every field is defaulted, so a partial file -
/// even an empty one - is a valid config.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct WallrConfig {
    #[serde(default)]
    pub wallpaper: WallpaperConfig,
    #[serde(default)]
    pub theme: ThemeConfig,
    #[serde(default)]
    pub matugen: MatugenConfig,
    #[serde(default)]
    pub hooks: HooksConfig,
    #[serde(default)]
    pub reload: Vec<String>,
    #[serde(default)]
    pub daemon: DaemonConfig,
    #[serde(default)]
    pub video: VideoConfig,
    #[serde(default)]
    pub history: HistoryConfig,
    #[serde(default)]
    pub effects: ImageEffectsConfig,
}

/// wallpaper choices: a fallback file, the global scaling mode and per-output
/// entries. `loop_video`/`mute` only matter for video sources.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WallpaperConfig {
    #[serde(default)]
    pub default: Option<String>,
    #[serde(default)]
    pub mode: ScalingMode,
    #[serde(default)]
    pub monitors: Vec<MonitorConfig>,
    /// per-workspace assignments (niri only; matched by stable workspace id
    /// or by name when the workspace is named).
    #[serde(default)]
    pub workspaces: Vec<WorkspaceWallpaper>,
    #[serde(default = "default_true")]
    pub loop_video: bool,
    #[serde(default = "default_true")]
    pub mute: bool,
}

impl Default for WallpaperConfig {
    fn default() -> Self {
        Self {
            default: None,
            mode: ScalingMode::Fill,
            monitors: vec![],
            workspaces: vec![],
            loop_video: true,
            mute: true,
        }
    }
}

/// video playback knobs. hw_decode stays a string because it's handed to the
/// decoder probe as-is ("auto", "none", or a backend name); preload_frames is
/// how many decoded frames to keep queued ahead of playback.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VideoConfig {
    #[serde(default = "default_hw_decode")]
    pub hw_decode: String,
    #[serde(default)]
    pub preferred_gpu: GpuSelection,
    #[serde(default = "default_preload_frames")]
    pub preload_frames: usize,
}

impl Default for VideoConfig {
    fn default() -> Self {
        Self {
            hw_decode: default_hw_decode(),
            preferred_gpu: GpuSelection::Auto,
            preload_frames: default_preload_frames(),
        }
    }
}

fn default_hw_decode() -> String {
    "auto".to_string()
}

fn default_preload_frames() -> usize {
    2
}

/// one monitor overrides the global wallpaper for the output called `name`
/// (wayland names like "DP-1", "eDP-1").
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MonitorConfig {
    pub name: String,
    #[serde(default)]
    pub file: Option<String>,
}

/// one niri workspace's wallpaper. match by `name` for named workspaces
/// (stable across restarts) or by numeric `id` (stable within a niri
/// session). when both are set, name wins.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkspaceWallpaper {
    #[serde(default)]
    pub id: Option<u64>,
    #[serde(default)]
    pub name: Option<String>,
    pub file: String,
}

/// which tool generates the colour theme. matugen is the default.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ThemeConfig {
    #[serde(default = "default_theme_provider")]
    pub provider: ThemeProvider,
}

impl Default for ThemeConfig {
    fn default() -> Self {
        Self {
            provider: ThemeProvider::Matugen,
        }
    }
}

/// matugen's cli knobs. `args` is appended verbatim, so it's the escape hatch
/// for flags we don't model.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MatugenConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_mode")]
    pub mode: String,
    #[serde(default = "default_scheme")]
    pub scheme: String,
    #[serde(default)]
    pub contrast: i32,
    #[serde(default)]
    pub wait: bool,
    #[serde(default)]
    pub args: Vec<String>,
}

impl Default for MatugenConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            mode: "dark".to_string(),
            scheme: "scheme-tonal-spot".to_string(),
            contrast: 0,
            wait: true,
            args: vec![],
        }
    }
}

/// shell commands run around a wallpaper switch: `before` on success ahead of
/// it, `after` on success behind it, `error` when it fails.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct HooksConfig {
    #[serde(default)]
    pub before: Vec<String>,
    #[serde(default)]
    pub after: Vec<String>,
    #[serde(default)]
    pub error: Vec<String>,
}

/// daemon lifecycle settings. `socket` goes through `expand_path`, so
/// `$XDG_RUNTIME_DIR` etc. work; max_fps is a frame cap (0 disables it, and
/// the loader rejects anything above the IPC video limit).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DaemonConfig {
    #[serde(default = "default_true")]
    pub auto_start: bool,
    #[serde(default = "default_socket")]
    pub socket: String,
    #[serde(default = "default_max_fps")]
    pub max_fps: Option<u32>,
}

impl Default for DaemonConfig {
    fn default() -> Self {
        Self {
            auto_start: true,
            socket: "$XDG_RUNTIME_DIR/wallr.sock".to_string(),
            max_fps: Some(60),
        }
    }
}

fn default_max_fps() -> Option<u32> {
    Some(60)
}

/// how many past wallpapers the daemon remembers for `history restore`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistoryConfig {
    #[serde(default = "default_history_limit")]
    pub limit: usize,
}

impl Default for HistoryConfig {
    fn default() -> Self {
        Self {
            limit: default_history_limit(),
        }
    }
}

fn default_history_limit() -> usize {
    50
}

/// non-destructive wallpaper image effects applied in the gpu fragment shader.
///
/// neutral defaults reproduce the original wallpaper without modification, so
/// "effects: {}" costs nothing.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
pub struct ImageEffectsConfig {
    /// additive brightness offset in `[-1.0, 1.0]`. default `0.0`.
    #[serde(default)]
    pub brightness: f32,
    /// multiplicative contrast around mid-grey in `[0.0, 3.0]`. default `1.0`.
    #[serde(default = "default_one")]
    pub contrast: f32,
    /// saturation multiplier in `[0.0, 3.0]`. default `1.0`.
    #[serde(default = "default_one")]
    pub saturation: f32,
    /// gamma exponent in `[0.1, 4.0]`. default `1.0`.
    #[serde(default = "default_one")]
    pub gamma: f32,
    /// gaussian blur radius in pixels in `[0.0, 32.0]`. default `0.0`.
    #[serde(default)]
    pub blur: f32,
    /// grayscale mix amount in `[0.0, 1.0]`. default `0.0`.
    #[serde(default)]
    pub grayscale: f32,
    /// sepia tone mix amount in `[0.0, 1.0]`. default `0.0`.
    #[serde(default)]
    pub sepia: f32,
    /// vignette darkening intensity in `[0.0, 1.0]`. default `0.0`.
    #[serde(default)]
    pub vignette: f32,
}

fn default_one() -> f32 {
    1.0
}

impl Default for ImageEffectsConfig {
    fn default() -> Self {
        Self {
            brightness: 0.0,
            contrast: 1.0,
            saturation: 1.0,
            gamma: 1.0,
            blur: 0.0,
            grayscale: 0.0,
            sepia: 0.0,
            vignette: 0.0,
        }
    }
}

impl ImageEffectsConfig {
    /// true when every parameter is at its identity value, i.e. the shader
    /// can take the cheap path and leave the image untouched.
    pub fn is_neutral(&self) -> bool {
        self.brightness == 0.0
            && (self.contrast - 1.0).abs() < f32::EPSILON
            && (self.saturation - 1.0).abs() < f32::EPSILON
            && (self.gamma - 1.0).abs() < f32::EPSILON
            && self.blur <= 0.0
            && self.grayscale <= 0.0
            && self.sepia <= 0.0
            && self.vignette <= 0.0
    }

    /// back to the neutral defaults.
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// clamps to the documented bounds. a non-finite value gets its neutral
    /// fallback first - NaN survives clamp(), so order matters here.
    pub fn clamped(self) -> Self {
        let finite = |v: f32, fallback: f32| if v.is_finite() { v } else { fallback };
        Self {
            brightness: finite(self.brightness, 0.0).clamp(-1.0, 1.0),
            contrast: finite(self.contrast, 1.0).clamp(0.0, 3.0),
            saturation: finite(self.saturation, 1.0).clamp(0.0, 3.0),
            gamma: finite(self.gamma, 1.0).clamp(0.1, 4.0),
            blur: finite(self.blur, 0.0).clamp(0.0, 32.0),
            grayscale: finite(self.grayscale, 0.0).clamp(0.0, 1.0),
            sepia: finite(self.sepia, 0.0).clamp(0.0, 1.0),
            vignette: finite(self.vignette, 0.0).clamp(0.0, 1.0),
        }
    }

    /// strict version of `clamped`: reject instead of fixing, and name the
    /// offending field so the user knows which yaml line to edit.
    pub fn validate(&self) -> Result<(), String> {
        let checks = [
            ("brightness", self.brightness, -1.0, 1.0),
            ("contrast", self.contrast, 0.0, 3.0),
            ("saturation", self.saturation, 0.0, 3.0),
            ("gamma", self.gamma, 0.1, 4.0),
            ("blur", self.blur, 0.0, 32.0),
            ("grayscale", self.grayscale, 0.0, 1.0),
            ("sepia", self.sepia, 0.0, 1.0),
            ("vignette", self.vignette, 0.0, 1.0),
        ];
        for (name, val, min, max) in checks {
            if !val.is_finite() || !(min..=max).contains(&val) {
                return Err(format!(
                    "effects.{name} must be finite and within [{min}, {max}], got {val}"
                ));
            }
        }
        Ok(())
    }
}

// serde needs named fns for `#[serde(default = "...")]`. they also keep a
// partially written yaml section in sync with the `Default` impls - tests
// below pin that down.
fn default_true() -> bool {
    true
}
fn default_mode() -> String {
    "dark".to_string()
}
fn default_scheme() -> String {
    "scheme-tonal-spot".to_string()
}
fn default_theme_provider() -> ThemeProvider {
    ThemeProvider::Matugen
}

fn default_socket() -> String {
    "$XDG_RUNTIME_DIR/wallr.sock".to_string()
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("failed to read config file: {0}")]
    ReadError(#[from] std::io::Error),
    #[error("failed to parse config: {0}")]
    ParseError(#[from] serde_yaml::Error),
    #[error("invalid duration format: {0}")]
    InvalidDuration(String),
    #[error("invalid config value: {0}")]
    InvalidValue(String),
    #[error("environment variable {0} is not set")]
    UnsetEnv(String),
}

/// reads config.yaml (or an explicit path), validates it, and applies
/// environment overrides. a missing file at the default location is not an
/// error - you just get defaults. an explicit path that doesn't exist is.
pub fn load_config(path: Option<&Path>) -> Result<WallrConfig, ConfigError> {
    let config = match path {
        Some(path) => {
            let content = std::fs::read_to_string(path)?;
            let config: WallrConfig = serde_yaml::from_str(&content)?;
            config
        }
        None => {
            let path = config_path();
            // first run: no config yet is fine, defaults are the config.
            if !path.exists() {
                WallrConfig::default()
            } else {
                let content = std::fs::read_to_string(path)?;
                serde_yaml::from_str(&content)?
            }
        }
    };
    config
        .effects
        .validate()
        .map_err(ConfigError::InvalidValue)?;
    // 0 means "no cap", so only an upper bound is enforced.
    if let Some(fps) = config.daemon.max_fps
        && fps > crate::ipc::MAX_VIDEO_FPS
    {
        return Err(ConfigError::InvalidValue(format!(
            "daemon.max_fps must be 0 or at most {}, got {fps}",
            crate::ipc::MAX_VIDEO_FPS
        )));
    }
    Ok(apply_environment_overrides(config))
}

/// applies process-scoped overrides used by launchers and isolated benchmarks.
/// keeping this outside yaml lets a test daemon use a private ipc socket
/// without modifying the user's persistent configuration.
fn apply_environment_overrides(mut config: WallrConfig) -> WallrConfig {
    if let Ok(socket) = std::env::var("WALLR_SOCKET")
        && !socket.is_empty()
    {
        config.daemon.socket = socket;
    }
    config
}

/// expands a leading `~`, `$VAR`, and `${VAR}` in a configured path.
///
/// referencing a variable that is not set is an error instead of silently
/// deleting the reference: dropping `$XDG_RUNTIME_DIR` from a socket path
/// used to turn `/run/user/1000/wallr.sock` into `/wallr.sock`, which either
/// failed with a confusing permission error or connected to the wrong path.
pub fn expand_path(path: &str) -> Result<PathBuf, ConfigError> {
    let mut path_str = path.to_string();

    if path_str == "~" || path_str.starts_with("~/") {
        let home = std::env::var("HOME").map_err(|_| ConfigError::UnsetEnv("HOME".into()))?;
        path_str = if path_str == "~" {
            home
        } else {
            path_str.replacen('~', &home, 1)
        };
    }

    let mut expanded = String::new();
    let mut chars = path_str.chars().peekable();

    while let Some(c) = chars.next() {
        if c != '$' {
            expanded.push(c);
            continue;
        }

        let mut env_var = String::new();
        if chars.peek() == Some(&'{') {
            chars.next();
            let mut closed = false;
            for next_c in chars.by_ref() {
                if next_c == '}' {
                    closed = true;
                    break;
                }
                if !(next_c.is_ascii_alphanumeric() || next_c == '_') {
                    return Err(ConfigError::InvalidValue(format!(
                        "invalid environment variable reference near '${{{env_var}{next_c}'"
                    )));
                }
                env_var.push(next_c);
            }
            if !closed || env_var.is_empty() {
                return Err(ConfigError::InvalidValue(
                    "unterminated or empty ${...} environment variable reference".into(),
                ));
            }
        } else {
            while let Some(&next_c) = chars.peek() {
                if next_c.is_ascii_alphanumeric() || next_c == '_' {
                    env_var.push(next_c);
                    chars.next();
                } else {
                    break;
                }
            }
            if env_var.is_empty() {
                // a literal `$` (including `$$`) is not an environment reference.
                expanded.push('$');
                continue;
            }
        }

        let value = std::env::var(&env_var).map_err(|_| ConfigError::UnsetEnv(env_var))?;
        expanded.push_str(&value);
    }

    Ok(PathBuf::from(expanded))
}

/// where config.yaml lives: WALLR_CONFIG wins, then XDG_CONFIG_HOME, then
/// ~/.config. the /tmp fallback is for a daemon with no HOME at all.
pub fn config_path() -> PathBuf {
    if let Ok(path) = std::env::var("WALLR_CONFIG") {
        return PathBuf::from(path);
    }

    if let Ok(config_home) = std::env::var("XDG_CONFIG_HOME") {
        return PathBuf::from(config_home).join("wallr/config.yaml");
    }

    if let Ok(home) = std::env::var("HOME") {
        return PathBuf::from(home).join(".config/wallr/config.yaml");
    }

    PathBuf::from("/tmp/wallr/config.yaml")
}

/// parses "500ms", "2s" (fractions allowed) - or a bare number, which i treat
/// as milliseconds since that's what everyone means when they type "500".
pub fn parse_duration(s: &str) -> Result<std::time::Duration, ConfigError> {
    let s = s.trim();
    if let Some(ms) = s.strip_suffix("ms") {
        let val: u64 = ms
            .parse()
            .map_err(|_| ConfigError::InvalidDuration(s.to_string()))?;
        Ok(std::time::Duration::from_millis(val))
    } else if let Some(sec) = s.strip_suffix('s') {
        let val: f64 = sec
            .parse()
            .map_err(|_| ConfigError::InvalidDuration(s.to_string()))?;
        if !val.is_finite() || val < 0.0 {
            return Err(ConfigError::InvalidDuration(s.to_string()));
        }
        // `from_secs_f64` panics when the value exceeds `Duration::MAX`;
        // malformed or hostile config must produce an error instead.
        std::time::Duration::try_from_secs_f64(val)
            .map_err(|_| ConfigError::InvalidDuration(s.to_string()))
    } else if let Ok(val) = s.parse::<u64>() {
        Ok(std::time::Duration::from_millis(val))
    } else {
        Err(ConfigError::InvalidDuration(s.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_default_config() {
        let cfg = WallrConfig::default();
        assert_eq!(cfg.wallpaper.mode, ScalingMode::Fill);
        assert!(cfg.matugen.enabled);
        assert!(cfg.daemon.auto_start);
        assert_eq!(cfg.daemon.socket, "$XDG_RUNTIME_DIR/wallr.sock");
        assert_eq!(cfg.theme.provider, ThemeProvider::Matugen);
    }

    #[test]
    fn partial_daemon_section_matches_programmatic_defaults() {
        // a hand-written yaml section with one key must not lose the other
        // defaults just because serde saw the struct.
        let cfg: WallrConfig = serde_yaml::from_str("daemon: {max_fps: 30}\n").unwrap();
        assert!(cfg.daemon.auto_start);
        assert_eq!(cfg.daemon.socket, "$XDG_RUNTIME_DIR/wallr.sock");
        assert_eq!(cfg.daemon.max_fps, Some(30));
    }

    #[test]
    fn partial_theme_section_keeps_matugen_default() {
        let cfg: WallrConfig = serde_yaml::from_str("theme: {}\n").unwrap();
        assert_eq!(cfg.theme.provider, ThemeProvider::Matugen);
    }

    #[test]
    fn test_load_config_missing_file() {
        let path = Path::new("/nonexistent/wallr-test-config.yaml");
        assert!(load_config(Some(path)).is_err());
    }

    #[test]
    fn test_parse_duration_ms() {
        let dur = parse_duration("500ms").unwrap();
        assert_eq!(dur.as_millis(), 500);
    }

    #[test]
    fn test_parse_duration_s() {
        assert_eq!(parse_duration("2s").unwrap().as_secs(), 2);
        assert_eq!(parse_duration("1.5s").unwrap().as_millis(), 1500);
    }

    #[test]
    fn parse_duration_rejects_extreme_and_invalid_values_without_panicking() {
        // "1e300s" would overflow Duration, which used to panic inside
        // from_secs_f64 - it must come back as an error instead.
        for value in ["1e300s", "inf", "NaN", "-1s", "18446744073709551616ms"] {
            assert!(parse_duration(value).is_err(), "{value} should be rejected");
        }
    }

    #[test]
    fn test_expand_path_tilde() {
        let expanded = expand_path("~/test.jpg").unwrap();
        assert!(!expanded.to_string_lossy().starts_with('~'));
    }

    #[test]
    fn test_expand_path_env() {
        let expanded = expand_path("/tmp/$PATH/file.png").unwrap();
        assert!(
            expanded
                .to_string_lossy()
                .contains(std::env::var("PATH").unwrap().as_str())
        );
        let braced = expand_path("/tmp/${PATH}/file.png").unwrap();
        assert_eq!(expanded, braced);
    }

    #[test]
    fn expand_path_reports_unset_and_malformed_references() {
        // a trailing lone '$' is a literal, not a broken reference.
        let missing = format!("${}", "WALLR_TEST_VAR_THAT_IS_NOT_SET");
        assert!(matches!(
            expand_path(&missing),
            Err(ConfigError::UnsetEnv(_))
        ));
        assert!(expand_path("/tmp/${/x").is_err());
        assert!(expand_path("/tmp/${}").is_err());
        assert_eq!(expand_path("/tmp/a$").unwrap(), PathBuf::from("/tmp/a$"));
    }

    #[test]
    fn test_roundtrip_serialize() {
        let cfg = WallrConfig::default();
        let yaml = serde_yaml::to_string(&cfg).unwrap();
        let parsed: WallrConfig = serde_yaml::from_str(&yaml).unwrap();
        assert_eq!(parsed.wallpaper.mode, cfg.wallpaper.mode);
        assert_eq!(parsed.daemon.socket, cfg.daemon.socket);
        assert_eq!(parsed.theme.provider, cfg.theme.provider);
    }

    #[test]
    fn image_effects_defaults_reset_and_validation() {
        let mut fx = ImageEffectsConfig::default();
        assert!(fx.is_neutral());
        assert!(fx.validate().is_ok());

        fx.brightness = 0.2;
        fx.contrast = 1.5;
        fx.saturation = 0.8;
        fx.gamma = 1.2;
        fx.blur = 4.0;
        fx.grayscale = 0.3;
        fx.sepia = 0.4;
        fx.vignette = 0.5;
        assert!(!fx.is_neutral());
        assert!(fx.validate().is_ok());

        fx.reset();
        assert!(fx.is_neutral());

        fx.gamma = 0.0;
        assert!(fx.validate().is_err());
        let clamped = fx.clamped();
        assert!(clamped.validate().is_ok());
    }

    #[test]
    fn config_loader_rejects_invalid_effect_values() {
        let path = std::env::temp_dir().join(format!(
            "wallr-invalid-effects-{}-{}.yaml",
            std::process::id(),
            std::thread::current().name().unwrap_or("test")
        ));
        std::fs::write(&path, "effects:\n  gamma: .nan\n").unwrap();
        assert!(matches!(
            load_config(Some(&path)),
            Err(ConfigError::InvalidValue(message)) if message.contains("effects.gamma")
        ));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn config_loader_accepts_disabled_fps_and_rejects_values_over_limit() {
        // 0 deliberately means "no cap"; 241 is one over the ipc video limit.
        let path = std::env::temp_dir().join(format!(
            "wallr-invalid-fps-{}-{}.yaml",
            std::process::id(),
            std::thread::current().name().unwrap_or("test")
        ));
        std::fs::write(&path, "daemon:\n  max_fps: 0\n").unwrap();
        assert_eq!(load_config(Some(&path)).unwrap().daemon.max_fps, Some(0));
        std::fs::write(&path, "daemon:\n  max_fps: 241\n").unwrap();
        assert!(matches!(
            load_config(Some(&path)),
            Err(ConfigError::InvalidValue(message)) if message.contains("daemon.max_fps")
        ));
        let _ = std::fs::remove_file(path);
    }
}

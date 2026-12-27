#![recursion_limit = "256"]

use anyhow::Result;
use clap::{CommandFactory, FromArgMatches};
use colored::Colorize;
use tracing_subscriber::EnvFilter;
use wallr_common::cli::{
    Commands, ConfigCommands, EffectArgs, EffectsCommands, IpcCommands, WallrCli,
};
use wallr_common::config::{self, WallrConfig};
use wallr_common::effect::{Effect, FadeParams};
use wallr_core::ipc::{IpcCommand, IpcResponse, send_ipc_command};
use wallr_core::wallpaper::{DiagnosticStatus, WallpaperEngine};

/// upper bound for `wallr set -` input. it is read before any format
/// detection or staging, so an endless pipe must not grow memory without
/// limit.
const MAX_STDIN_BYTES: u64 = 256 * 1024 * 1024;
const MAX_STDIN_CACHE_BYTES: u64 = 1024 * 1024 * 1024;

include!("cli/config.rs");
include!("cli/output.rs");
include!("cli/stdin.rs");
include!("cli/process.rs");
include!("cli/run.rs");
#[cfg(test)]
mod tests {
    use super::{
        WallrConfig, config_value, config_yaml_for_set, detect_image_extension, prune_stdin_cache,
        set_config_value, write_config_atomic,
    };

    #[test]
    fn detects_stdin_formats_from_magic() {
        // unknown bytes default to png on purpose - the decoder gives a real
        // error later if that guess is wrong.
        assert_eq!(detect_image_extension(b"GIF89a...."), "gif");
        assert_eq!(detect_image_extension(b"\x89PNG\r\n\x1a\n...."), "png");
        assert_eq!(detect_image_extension(b"\xff\xd8\xff...."), "jpg");
        assert_eq!(detect_image_extension(b"RIFF1234WEBP...."), "webp");
        assert_eq!(detect_image_extension(b"unknown"), "png");
    }

    #[test]
    fn stdin_cache_is_bounded_and_keeps_the_newest_wallpaper() {
        let directory = std::env::temp_dir().join(format!(
            "wallr-stdin-cache-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&directory).unwrap();
        let older = directory.join("wallr-stdin-old.png");
        let middle = directory.join("wallr-stdin-middle.png");
        let newest = directory.join("wallr-stdin-new.png");
        std::fs::write(&older, b"12345").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(2));
        std::fs::write(&middle, b"12345").unwrap();
        std::fs::write(&newest, b"12345").unwrap();

        prune_stdin_cache(&directory, &newest, 10).unwrap();

        assert!(newest.exists());
        let total = std::fs::read_dir(&directory)
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.metadata().unwrap().len())
            .sum::<u64>();
        assert!(total <= 10);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn config_set_rejects_unknown_final_keys() {
        let mut value = serde_yaml::from_str("wallpaper:\n  mode: fill\n").unwrap();
        assert!(set_config_value(&mut value, "wallpaper.nope", serde_yaml::Value::Null).is_err());
        assert!(set_config_value(&mut value, "wallpaper.mode", serde_yaml::Value::Null).is_ok());
    }

    #[test]
    fn config_set_can_repair_a_broken_file_and_preserves_backup() {
        let directory = std::env::temp_dir().join(format!(
            "wallr-config-repair-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&directory).unwrap();
        let path = directory.join("config.yaml");
        let broken = "wallpaper: [broken";
        std::fs::write(&path, broken).unwrap();

        let (mut yaml, backup) = config_yaml_for_set(&path, &WallrConfig::default()).unwrap();

        let backup = backup.expect("broken config should be backed up");
        assert_eq!(std::fs::read_to_string(backup).unwrap(), broken);
        set_config_value(
            &mut yaml,
            "wallpaper.mode",
            serde_yaml::Value::String("fit".into()),
        )
        .unwrap();
        write_config_atomic(&path, &serde_yaml::to_string(&yaml).unwrap()).unwrap();
        let repaired: serde_yaml::Value =
            serde_yaml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            config_value(&repaired, "wallpaper.mode"),
            Some(&serde_yaml::Value::String("fit".into()))
        );
        std::fs::remove_dir_all(directory).unwrap();
    }
}

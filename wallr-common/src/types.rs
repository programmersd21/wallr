//! Shared data types: wallpaper scaling, theme providers, GPU preference.
//!
//! These enums travel over IPC and live in config files, so they live in the
//! common crate where both the client and the daemon engine can use them
//! without pulling in GPU or Wayland dependencies.

use serde::{Deserialize, Serialize};

/// How the wallpaper source is mapped onto the monitor surface.
/// `Fill` crops to cover the whole output, `Fit` letterboxes, `Stretch` ignores
/// aspect ratio, `Center` keeps native size and `Tile` repeats.
#[derive(Debug, Clone, Serialize, Deserialize, clap::ValueEnum, Default, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum ScalingMode {
    #[default]
    Fill,
    Fit,
    Stretch,
    Center,
    Tile,
}

/// External tool we shell out to for generating a colour palette from the
/// current wallpaper. `None` disables theme generation entirely.
#[derive(Debug, Clone, Serialize, Deserialize, clap::ValueEnum, Default, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum ThemeProvider {
    Matugen,
    Wallust,
    Pywal,
    #[default]
    None,
}

/// Which GPU adapter the renderer should pick. `Named` matches an adapter
/// name substring, for machines where auto/integrated/discrete isn't enough.
#[derive(Debug, Clone, Serialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum GpuSelection {
    #[default]
    Auto,
    Integrated,
    Discrete,
    Named(String),
}

// Hand-rolled because `Named` swallows every string that isn't one of the
// three keywords - the derive would only know the fixed variant names.
impl<'de> serde::Deserialize<'de> for GpuSelection {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        match value.as_str() {
            "auto" => Ok(GpuSelection::Auto),
            "integrated" => Ok(GpuSelection::Integrated),
            "discrete" => Ok(GpuSelection::Discrete),
            other => Ok(GpuSelection::Named(other.to_string())),
        }
    }
}

// Inverse of the deserializer above, so a config value survives a
// load -> display -> save round trip.
impl std::fmt::Display for GpuSelection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Auto => write!(f, "auto"),
            Self::Integrated => write!(f, "integrated"),
            Self::Discrete => write!(f, "discrete"),
            Self::Named(name) => write!(f, "{}", name),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gpu_selection_display() {
        assert_eq!(GpuSelection::Auto.to_string(), "auto");
        assert_eq!(GpuSelection::Integrated.to_string(), "integrated");
        assert_eq!(GpuSelection::Discrete.to_string(), "discrete");
        assert_eq!(
            GpuSelection::Named("NVIDIA".to_string()).to_string(),
            "NVIDIA"
        );
    }

    #[test]
    fn gpu_selection_default() {
        assert_eq!(GpuSelection::default(), GpuSelection::Auto);
    }

    #[test]
    fn gpu_selection_deserializes_scalar_names() {
        let named: GpuSelection = serde_yaml::from_str("NVIDIA").unwrap();
        assert_eq!(named, GpuSelection::Named("NVIDIA".to_string()));
        let auto: GpuSelection = serde_yaml::from_str("auto").unwrap();
        assert_eq!(auto, GpuSelection::Auto);
    }
}

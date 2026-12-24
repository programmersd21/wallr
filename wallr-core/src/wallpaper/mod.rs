use crate::config::{ThemeProvider, WallrConfig};
use crate::theme;
use anyhow::Result;
use std::path::Path;
use tracing::info;

/// what the client asked for on this invocation: skip the theme, override the
/// provider, or target one monitor.
#[derive(Debug, Clone)]
pub struct SetOptions {
    pub no_theme: bool,
    /// Per-invocation theme provider override (wins over config.theme.provider).
    pub theme_provider: Option<ThemeProvider>,
    pub monitor: Option<String>,
}

/// outcome of one `wallr doctor` check.
#[derive(Debug, Clone)]
pub enum DiagnosticStatus {
    Pass,
    Warn,
    Fail,
}

#[derive(Debug, Clone)]
pub struct DiagnosticCheck {
    pub name: String,
    pub status: DiagnosticStatus,
    pub message: String,
}

#[derive(Debug, Clone)]
pub struct DiagnosticReport {
    pub checks: Vec<DiagnosticCheck>,
}

impl DiagnosticReport {
    /// warns are not failures - only a Fail makes doctor exit non-zero.
    pub fn has_failures(&self) -> bool {
        self.checks
            .iter()
            .any(|check| matches!(check.status, DiagnosticStatus::Fail))
    }
}

#[derive(Debug, thiserror::Error)]
pub enum WallpaperError {
    #[error("Theme error: {0}")]
    Theme(#[from] crate::theme::ThemeError),
    #[error("Custom error: {0}")]
    Custom(String),
}

/// the client-side engine: validates the file and drives theme generation and
/// hooks. actual rendering is the daemon's job.
pub struct WallpaperEngine {
    pub config: WallrConfig,
}

impl WallpaperEngine {
    pub fn new(config: WallrConfig) -> Result<Self, WallpaperError> {
        Ok(Self { config })
    }

    pub fn doctor(&self) -> DiagnosticReport {
        let mut checks = Vec::new();

        if std::env::var("WAYLAND_DISPLAY").is_ok() {
            checks.push(DiagnosticCheck {
                name: "Wayland Session".to_string(),
                status: DiagnosticStatus::Pass,
                message: "Wayland display socket detected.".to_string(),
            });
            // layer-shell can only be probed by actually binding it, which
            // needs the daemon - so this is a warn, not a pass.
            checks.push(DiagnosticCheck {
                    name: "wlr-layer-shell".to_string(),
                    status: DiagnosticStatus::Warn,
                    message: "Protocol probing occurs when the daemon binds layer-shell; run wallr daemon for a definitive check.".to_string(),
                });
        } else {
            checks.push(DiagnosticCheck {
                name: "Wayland Session".to_string(),
                status: DiagnosticStatus::Fail,
                message: "$WAYLAND_DISPLAY is not set. wallr requires a Wayland environment."
                    .to_string(),
            });
        }

        // which binary each provider actually needs. note pywal's is `wal`,
        // not `pywal` - that trips people up.
        let provider_binary = match self.config.theme.provider {
            ThemeProvider::Matugen => Some("matugen"),
            ThemeProvider::Wallust => Some("wallust"),
            ThemeProvider::Pywal => Some("wal"),
            ThemeProvider::None => None,
        };

        if let Some(bin) = provider_binary {
            let is_available = theme::check_provider_available(&self.config.theme.provider);
            if is_available {
                checks.push(DiagnosticCheck {
                    name: format!("Theme Provider ({})", bin),
                    status: DiagnosticStatus::Pass,
                    message: format!("Binary '{}' is available on PATH.", bin),
                });
            } else {
                checks.push(DiagnosticCheck {
                    name: format!("Theme Provider ({})", bin),
                    status: DiagnosticStatus::Fail,
                    message: format!("Binary '{}' was not found on PATH.", bin),
                });
            }
        }

        if let Some(warning) = theme::detect_matugen_loop_risk() {
            // matugen can end up re-triggering the wallpaper set that started
            // it; better to warn than to let the user discover it as a fork bomb.
            checks.push(DiagnosticCheck {
                name: "Infinite Loop Risk".to_string(),
                status: DiagnosticStatus::Warn,
                message: warning,
            });
        } else {
            checks.push(DiagnosticCheck {
                name: "Infinite Loop Risk".to_string(),
                status: DiagnosticStatus::Pass,
                message: "No immediate parent loop risks detected.".to_string(),
            });
        }

        DiagnosticReport { checks }
    }

    /// Asynchronous entry point. The engine keeps no Wayland state, so the
    /// blocking hook/theme work is safe to run on a dedicated worker thread.
    pub async fn set_wallpaper(
        &self,
        path: &Path,
        options: &SetOptions,
    ) -> Result<(), WallpaperError> {
        let config = self.config.clone();
        let path = path.to_path_buf();
        let options = options.clone();
        match tokio::task::spawn_blocking(move || {
            let mut engine = WallpaperEngine::new(config)?;
            engine.set_wallpaper_blocking(&path, &options)
        })
        .await
        {
            Ok(result) => result,
            // the blocking task panicked - the join error is all we get.
            Err(err) => Err(WallpaperError::Custom(format!(
                "wallpaper task failed: {err}"
            ))),
        }
    }

    /// Synchronous implementation for callers that must run it on a blocking
    /// worker. Theme providers and hooks spawn and wait for external
    /// processes; running them directly on a Tokio worker stalls the IPC
    /// loop and every other task on that runtime.
    pub fn set_wallpaper_blocking(
        &mut self,
        path: &Path,
        options: &SetOptions,
    ) -> Result<(), WallpaperError> {
        self.run_before_hooks_blocking()?;
        self.set_wallpaper_after_apply_blocking(path, options)
    }

    pub fn run_before_hooks_blocking(&self) -> Result<(), WallpaperError> {
        if let Err(error) = theme::run_hooks(&self.config.hooks.before) {
            let _ = theme::run_hooks(&self.config.hooks.error);
            return Err(error.into());
        }
        Ok(())
    }

    /// runs the pipeline that follows a successful render. daemon callers
    /// that already ran before-hooks use this entry point to preserve order.
    pub fn set_wallpaper_after_apply_blocking(
        &mut self,
        path: &Path,
        options: &SetOptions,
    ) -> Result<(), WallpaperError> {
        info!("Setting wallpaper to: {:?}", path);

        let result = (|| {
            self.validate_wallpaper_file(path)?;
            if !options.no_theme {
                let provider = options
                    .theme_provider
                    .as_ref()
                    .unwrap_or(&self.config.theme.provider);
                if *provider != ThemeProvider::None {
                    theme::dispatch_theme(provider, path, &self.config.matugen)?;
                }
            }
            theme::run_reload_list(&self.config.reload)?;
            theme::run_hooks(&self.config.hooks.after)?;
            Ok::<(), WallpaperError>(())
        })();
        if result.is_err() {
            // error hooks are best-effort: their failure must not mask the
            // original error, hence the ignored result.
            let _ = theme::run_hooks(&self.config.hooks.error);
        }
        result
    }

    fn validate_wallpaper_file(&self, path: &Path) -> Result<(), WallpaperError> {
        if !path.is_file() {
            return Err(WallpaperError::Custom(format!(
                "wallpaper file not found: {}",
                path.display()
            )));
        }
        // Rendering happens in the daemon before this engine runs; this step
        // only validates that the source file still exists for theme/hooks.
        Ok(())
    }

    pub fn reload(&self) -> Result<(), WallpaperError> {
        // thin wrapper; the real work is in the blocking variant below.
        self.reload_blocking()
    }

    /// synchronous implementation for blocking workers; see
    /// [`WallpaperEngine::set_wallpaper_blocking`].
    pub fn reload_blocking(&self) -> Result<(), WallpaperError> {
        info!("Running reload commands...");
        theme::run_reload_list(&self.config.reload)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_wallpaper_file_rejects_missing_file() {
        let engine = WallpaperEngine::new(WallrConfig::default()).unwrap();
        let result = engine.validate_wallpaper_file(Path::new("/definitely/missing/wallpaper.png"));
        assert!(result.is_err());
    }

    #[test]
    fn set_wallpaper_blocking_rejects_missing_file() {
        let mut engine = WallpaperEngine::new(WallrConfig::default()).unwrap();
        let options = SetOptions {
            no_theme: true,
            theme_provider: None,
            monitor: None,
        };
        let result =
            engine.set_wallpaper_blocking(Path::new("/definitely/missing/wallpaper.png"), &options);
        assert!(result.is_err());
    }

    #[test]
    fn set_wallpaper_blocking_accepts_existing_file() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("wall.png");
        std::fs::write(&path, b"not a real image").unwrap();
        let mut engine = WallpaperEngine::new(WallrConfig::default()).unwrap();
        let options = SetOptions {
            no_theme: true,
            theme_provider: None,
            monitor: None,
        };
        assert!(engine.set_wallpaper_blocking(&path, &options).is_ok());
    }

    #[test]
    fn before_hook_runs_before_apply_and_post_apply_does_not_repeat_it() {
        let temp = tempfile::tempdir().unwrap();
        let wallpaper = temp.path().join("wall.png");
        let marker = temp.path().join("before-ran");
        std::fs::write(&wallpaper, b"wallpaper").unwrap();
        let mut config = WallrConfig::default();
        config.hooks.before = vec![format!("printf ran > '{}'", marker.display())];
        let mut engine = WallpaperEngine::new(config).unwrap();
        let options = SetOptions {
            no_theme: true,
            theme_provider: None,
            monitor: None,
        };

        engine.run_before_hooks_blocking().unwrap();
        assert!(marker.exists());
        std::fs::remove_file(&marker).unwrap();
        engine
            .set_wallpaper_after_apply_blocking(&wallpaper, &options)
            .unwrap();
        assert!(!marker.exists());
    }

    #[test]
    fn failed_before_hook_returns_an_error() {
        let mut config = WallrConfig::default();
        config.hooks.before = vec!["exit 7".into()];
        let engine = WallpaperEngine::new(config).unwrap();
        assert!(engine.run_before_hooks_blocking().is_err());
    }

    #[test]
    fn diagnostic_report_has_failures_only_when_fail_present() {
        let passing = DiagnosticReport {
            checks: vec![DiagnosticCheck {
                name: "pass".to_string(),
                status: DiagnosticStatus::Pass,
                message: "ok".to_string(),
            }],
        };
        let warning_only = DiagnosticReport {
            checks: vec![DiagnosticCheck {
                name: "warn".to_string(),
                status: DiagnosticStatus::Warn,
                message: "warn".to_string(),
            }],
        };
        let failing = DiagnosticReport {
            checks: vec![
                DiagnosticCheck {
                    name: "pass".to_string(),
                    status: DiagnosticStatus::Pass,
                    message: "ok".to_string(),
                },
                DiagnosticCheck {
                    name: "fail".to_string(),
                    status: DiagnosticStatus::Fail,
                    message: "bad".to_string(),
                },
            ],
        };

        assert!(!passing.has_failures());
        assert!(!warning_only.has_failures());
        assert!(failing.has_failures());
    }

    #[tokio::test]
    async fn set_wallpaper_async_rejects_missing_file() {
        let engine = WallpaperEngine::new(WallrConfig::default()).unwrap();
        let options = SetOptions {
            no_theme: true,
            theme_provider: None,
            monitor: None,
        };
        let result = engine
            .set_wallpaper(Path::new("/definitely/missing/wallpaper.png"), &options)
            .await;
        assert!(result.is_err());
    }
}

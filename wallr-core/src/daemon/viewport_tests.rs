    use super::{
        LivePacer, RenderWorker, VideoPresentAction, WallpaperSettings, advance_gif_slots,
        clamp_max_fps, clamp_preload_frames, configured_wallpaper_path, crop_fill_to_output,
        enqueue_latest, fractional_buffer_dimensions, is_transient_wallpaper_error,
        is_unsupported_animated_format, is_usable_wallpaper_file, next_gif_frame_boundary,
        persist_wallpaper_at, read_wallpaper_settings, read_wallpaper_state, safe_state_component,
        set_theme_error_if_current, sort_named_targets, transformed_output_dimensions,
        transition_frame_complete, unique_output_name, validate_live_config, video_present_action,
        video_restart_backoff, video_stall_timeout, viewport_destination, wallpaper_source_id,
        write_wallpaper_settings, write_wallpaper_state,
    };
    use crate::renderer::FrameStatus;

    #[test]
    fn live_pacer_does_not_lose_notify_before_wait() {
        let pacer = LivePacer::new();
        let revision = pacer.revision();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        pacer.notify();

        let started = std::time::Instant::now();
        pacer.wait_until_after(revision, deadline);

        assert!(started.elapsed() < std::time::Duration::from_millis(100));
    }

    #[test]
    fn transition_waits_for_presented_final_frame() {
        assert!(!transition_frame_complete(1.0, FrameStatus::TimedOut));
        assert!(!transition_frame_complete(1.0, FrameStatus::Lost));
        assert!(transition_frame_complete(1.0, FrameStatus::Presented));
        assert!(!transition_frame_complete(0.99, FrameStatus::Presented));
    }

    #[test]
    fn duplicate_output_names_get_unique_stable_keys() {
        let existing = vec!["Acme Panel".to_string(), "Acme Panel-8".to_string()];
        assert_eq!(
            unique_output_name("Acme Panel", 8, &existing),
            "Acme Panel-8-2"
        );
        assert_eq!(
            unique_output_name("Different Panel", 9, &existing),
            "Different Panel"
        );
    }

    #[test]
    fn monitor_wallpaper_overrides_global_default() {
        let config = crate::config::WallpaperConfig {
            default: Some("/wallpapers/default.png".into()),
            monitors: vec![crate::config::MonitorConfig {
                name: "DP-2".into(),
                file: Some("/wallpapers/monitor.png".into()),
            }],
            ..Default::default()
        };
        assert_eq!(
            configured_wallpaper_path(&config, "DP-2"),
            Some(std::path::PathBuf::from("/wallpapers/monitor.png"))
        );
        assert_eq!(
            configured_wallpaper_path(&config, "DP-1"),
            Some(std::path::PathBuf::from("/wallpapers/default.png"))
        );
    }

    #[test]
    fn unsafe_monitor_names_cannot_escape_state_directories() {
        assert_eq!(safe_state_component("DP-1"), "DP-1");
        assert_eq!(safe_state_component("../outside"), "2e2e2f6f757473696465");
        assert_ne!(safe_state_component("."), ".");
    }

    #[test]
    fn wallpaper_scaling_and_fps_settings_round_trip() {
        let directory = std::env::temp_dir().join(format!(
            "wallr-settings-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        write_wallpaper_settings(
            &directory,
            "DP-1",
            WallpaperSettings {
                scaling_mode: 3,
                max_fps: Some(24),
            },
        )
        .unwrap();
        let settings = read_wallpaper_settings(&directory, "DP-1").unwrap();
        assert_eq!(settings.scaling_mode, 3);
        assert_eq!(settings.max_fps, Some(24));

        write_wallpaper_settings(
            &directory,
            "DP-2",
            WallpaperSettings {
                scaling_mode: 1,
                max_fps: None,
            },
        )
        .unwrap();
        assert_eq!(
            read_wallpaper_settings(&directory, "DP-2").unwrap().max_fps,
            None
        );
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn theme_queue_keeps_only_the_newest_pending_job() {
        let (sender, receiver) = crossbeam_channel::bounded(1);
        sender.try_send(1).unwrap();
        enqueue_latest(&sender, &receiver, 2).unwrap();
        assert_eq!(receiver.try_recv().unwrap(), 2);
    }

    #[test]
    fn render_worker_keeps_only_the_latest_pending_request() {
        let mut worker = RenderWorker::new();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let (result_tx, result_rx) = std::sync::mpsc::channel();
        worker
            .submit(Box::new(move || {
                let _ = started_tx.send(());
                let _ = release_rx.recv();
            }))
            .unwrap();
        started_rx.recv().unwrap();
        worker
            .submit(Box::new({
                let result_tx = result_tx.clone();
                move || {
                    let _ = result_tx.send(1);
                }
            }))
            .unwrap();
        worker
            .submit(Box::new(move || {
                let _ = result_tx.send(2);
            }))
            .unwrap();
        release_tx.send(()).unwrap();

        assert_eq!(
            result_rx.recv_timeout(std::time::Duration::from_secs(1)),
            Ok(2)
        );
        assert!(result_rx.try_recv().is_err());
    }

    #[test]
    fn output_transform_swaps_dimensions_for_quarter_turns() {
        use wayland_client::protocol::wl_output::Transform;
        for transform in [
            Transform::_90,
            Transform::_270,
            Transform::Flipped90,
            Transform::Flipped270,
        ] {
            assert_eq!(
                transformed_output_dimensions(1920, 1080, transform),
                (1080, 1920)
            );
        }
        assert_eq!(
            transformed_output_dimensions(1920, 1080, Transform::Normal),
            (1920, 1080)
        );
    }

    #[test]
    fn fractional_scale_rounds_buffer_dimensions_to_nearest_pixel() {
        assert_eq!(
            fractional_buffer_dimensions((1920, 1080), 120),
            (1920, 1080)
        );
        assert_eq!(
            fractional_buffer_dimensions((1920, 1080), 150),
            (2400, 1350)
        );
        assert_eq!(fractional_buffer_dimensions((1, 1), 180), (2, 2));
        assert_eq!(fractional_buffer_dimensions((0, 0), 120), (1, 1));
    }

    #[test]
    fn video_watchdog_uses_frame_rate_aware_timeout_and_bounded_backoff() {
        assert_eq!(video_stall_timeout(None), std::time::Duration::from_secs(5));
        assert_eq!(
            video_stall_timeout(Some(0.5)),
            std::time::Duration::from_secs(8)
        );
        assert_eq!(
            video_stall_timeout(Some(0.01)),
            std::time::Duration::from_secs(60)
        );
        assert_eq!(video_restart_backoff(0), std::time::Duration::from_secs(1));
        assert_eq!(video_restart_backoff(1), std::time::Duration::from_secs(2));
        assert_eq!(video_restart_backoff(2), std::time::Duration::from_secs(4));
        assert_eq!(video_restart_backoff(3), std::time::Duration::from_secs(4));
    }

    #[test]
    fn theme_status_ignores_stale_jobs_and_clears_after_current_success() {
        let generation = std::sync::atomic::AtomicU64::new(5);
        let last_error = std::sync::Mutex::new(None);

        set_theme_error_if_current(&generation, &last_error, 4, Some("stale".into()));
        assert_eq!(*last_error.lock().unwrap(), None);

        set_theme_error_if_current(&generation, &last_error, 5, Some("hook failed".into()));
        assert_eq!(*last_error.lock().unwrap(), Some("hook failed".into()));

        set_theme_error_if_current(&generation, &last_error, 5, None);
        assert_eq!(*last_error.lock().unwrap(), None);
    }

    #[test]
    fn apng_is_rejected_instead_of_being_shown_as_a_static_frame() {
        assert!(is_unsupported_animated_format(std::path::Path::new(
            "wallpaper.apng"
        )));
        assert!(is_unsupported_animated_format(std::path::Path::new(
            "wallpaper.APNG"
        )));
        assert!(!is_unsupported_animated_format(std::path::Path::new(
            "wallpaper.gif"
        )));
    }

    #[test]
    fn crops_cover_scaled_static_image_to_output_dimensions() {
        let mut source = image::RgbaImage::new(4, 2);
        for (x, _, pixel) in source.enumerate_pixels_mut() {
            *pixel = image::Rgba([x as u8, 0, 0, 255]);
        }

        let cropped = crop_fill_to_output(&source, 2, 2).expect("cover image can be cropped");
        assert_eq!(cropped.dimensions(), (2, 2));
        assert_eq!(cropped.get_pixel(0, 0).0, [1, 0, 0, 255]);
        assert_eq!(cropped.get_pixel(1, 1).0, [2, 0, 0, 255]);
    }

    #[test]
    fn refuses_fill_crop_when_scaled_image_does_not_cover_output() {
        let source = image::RgbaImage::new(2, 2);
        assert!(crop_fill_to_output(&source, 3, 2).is_none());
        assert!(crop_fill_to_output(&source, 2, 0).is_none());
    }

    #[test]
    fn gif_slots_never_flip_to_an_unuploaded_frame() {
        // Warm path: idle texture already holds the target frame.
        let advanced = advance_gif_slots(0, 0, 1, 1, true);
        assert_eq!((advanced.0, advanced.1, advanced.3), (1, 1, true));

        // Upload failure: keep presenting the old frame, retry later.
        let retry = advance_gif_slots(0, 0, 2, 1, false);
        assert_eq!((retry.0, retry.1, retry.3), (0, 0, false));

        // Retry succeeds once the decoder catches up.
        let retried = advance_gif_slots(0, 0, 2, 1, true);
        assert_eq!((retried.0, retried.1, retried.3), (1, 1, true));

        // Same-frame repeats keep the current texture.
        let same = advance_gif_slots(1, 1, 2, 1, true);
        assert_eq!((same.0, same.1, same.3), (1, 1, true));

        // Skip-ahead jump after a busy present still lands on the newest
        // frame, never on a stale texture.
        let jump = advance_gif_slots(1, 1, 2, 4, true);
        assert_eq!((jump.0, jump.1, jump.3), (0, 4, true));
    }

    #[test]
    fn gif_frame_boundary_keeps_large_loop_counts() {
        let elapsed = std::time::Duration::from_secs(5_000_000_000);
        let total = std::time::Duration::from_secs(1);
        let frame_start = std::time::Duration::from_millis(500);
        assert_eq!(
            next_gif_frame_boundary(elapsed, total, frame_start),
            elapsed + frame_start
        );
    }

    #[test]
    fn preserves_complete_configure_size() {
        assert_eq!(
            viewport_destination((3072, 1728), (3840, 2160)),
            Some((3072, 1728))
        );
    }

    #[test]
    fn derives_missing_dimension_from_physical_aspect_ratio() {
        assert_eq!(
            viewport_destination((0, 1728), (3840, 2160)),
            Some((3072, 1728))
        );
        assert_eq!(
            viewport_destination((3072, 0), (3840, 2160)),
            Some((3072, 1728))
        );
        assert_eq!(viewport_destination((0, 0), (3840, 2160)), None);
    }

    #[test]
    fn retries_recoverable_video_surface_failures() {
        assert_eq!(
            video_present_action(FrameStatus::TimedOut),
            VideoPresentAction::Retry
        );
        assert_eq!(
            video_present_action(FrameStatus::Outdated),
            VideoPresentAction::Reconfigure
        );
        assert_eq!(
            video_present_action(FrameStatus::Lost),
            VideoPresentAction::Reconfigure
        );
    }

    #[test]
    fn rotates_wallpaper_state_only_after_successful_persistence() {
        let temporary = tempfile::tempdir().expect("temporary directory");
        let first = temporary.path().join("first.jpg");
        let second = temporary.path().join("second.jpg");
        std::fs::write(&first, b"first").expect("first wallpaper");
        std::fs::write(&second, b"second").expect("second wallpaper");

        persist_wallpaper_at(temporary.path(), "DP-1", &first).expect("persist first");
        assert_eq!(
            read_wallpaper_state(temporary.path(), "last_wallpaper", "DP-1"),
            Some(first.clone())
        );
        assert_eq!(
            read_wallpaper_state(temporary.path(), "previous_wallpaper", "DP-1"),
            None
        );

        persist_wallpaper_at(temporary.path(), "DP-1", &second).expect("persist second");
        assert_eq!(
            read_wallpaper_state(temporary.path(), "last_wallpaper", "DP-1"),
            Some(second)
        );
        assert_eq!(
            read_wallpaper_state(temporary.path(), "previous_wallpaper", "DP-1"),
            Some(first)
        );

        let missing = temporary.path().join("missing.jpg");
        write_wallpaper_state(temporary.path(), "last_wallpaper", "DP-1", &missing)
            .expect("persist missing path for restore test");
        assert_eq!(
            read_wallpaper_state(temporary.path(), "last_wallpaper", "DP-1"),
            Some(missing)
        );
    }

    #[test]
    fn wallpaper_state_preserves_non_utf8_and_whitespace() {
        use std::os::unix::ffi::OsStringExt;

        let temporary = tempfile::tempdir().expect("temporary directory");
        let wallpaper = std::path::PathBuf::from(std::ffi::OsString::from_vec(
            b" /tmp/wallpaper-\xff.jpg ".to_vec(),
        ));

        write_wallpaper_state(temporary.path(), "last_wallpaper", "DP-1", &wallpaper)
            .expect("persist wallpaper path");

        assert_eq!(
            read_wallpaper_state(temporary.path(), "last_wallpaper", "DP-1"),
            Some(wallpaper)
        );
    }

    #[test]
    fn retries_only_explicitly_transient_errors() {
        let timed_out = anyhow::Error::new(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "temporary timeout",
        ));
        let missing = anyhow::Error::new(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "missing wallpaper",
        ));
        let recoverable_video = anyhow::Error::new(crate::video::VideoError::QueueFull);

        assert!(is_transient_wallpaper_error(&timed_out));
        assert!(is_transient_wallpaper_error(&recoverable_video));
        assert!(!is_transient_wallpaper_error(&missing));
        assert!(!is_transient_wallpaper_error(&anyhow::anyhow!(
            "invalid dimensions"
        )));
    }

    #[test]
    fn live_video_params_stay_bounded() {
        assert_eq!(clamp_preload_frames(0), 1);
        assert_eq!(clamp_preload_frames(2), 2);
        assert_eq!(clamp_preload_frames(100), 3);
        assert_eq!(clamp_max_fps(None), None);
        assert_eq!(clamp_max_fps(Some(0)), None);
        assert_eq!(clamp_max_fps(Some(60)), Some(60));
        assert_eq!(clamp_max_fps(Some(10_000)), Some(240));
    }

    #[test]
    fn watcher_requires_non_empty_files() {
        let temporary = tempfile::tempdir().expect("temporary directory");
        let empty = temporary.path().join("empty.jpg");
        let filled = temporary.path().join("filled.jpg");
        std::fs::write(&empty, b"").expect("empty file");
        std::fs::write(&filled, b"data").expect("filled file");
        assert!(!is_usable_wallpaper_file(&empty));
        assert!(is_usable_wallpaper_file(&filled));
        assert!(!is_usable_wallpaper_file(
            &temporary.path().join("missing.jpg")
        ));
    }

    #[test]
    fn wallpaper_source_id_detects_replaced_contents() {
        let temporary = tempfile::tempdir().expect("temporary directory");
        let path = temporary.path().join("wall.jpg");
        std::fs::write(&path, b"first").expect("write first");
        let first = wallpaper_source_id(&path).expect("source id");
        // Replacing contents changes identity, even at the same path.
        std::fs::write(&path, b"second").expect("write second");
        let second = wallpaper_source_id(&path).expect("source id");
        assert_ne!(first, second);
    }

    #[test]
    fn wallpaper_source_id_is_stable_for_unchanged_file() {
        let temporary = tempfile::tempdir().expect("temporary directory");
        let path = temporary.path().join("wall.jpg");
        std::fs::write(&path, b"same").expect("write");
        let first = wallpaper_source_id(&path).expect("source id");
        let second = wallpaper_source_id(&path).expect("source id");
        assert_eq!(first, second);
    }

    #[test]
    fn named_targets_are_sorted_for_deterministic_monitor_selection() {
        let mut targets = vec![("zeta".to_string(), 0), ("alpha".to_string(), 0)];
        sort_named_targets(&mut targets);
        let names: Vec<&str> = targets.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(names, vec!["alpha", "zeta"]);
    }

    #[test]
    fn reload_rejects_absurd_live_values() {
        let mut cfg = crate::config::WallrConfig::default();
        assert!(validate_live_config(&cfg).is_ok());
        cfg.video.preload_frames = 1000;
        assert!(validate_live_config(&cfg).is_err());
        cfg.video.preload_frames = 2;
        cfg.daemon.max_fps = Some(0);
        assert!(validate_live_config(&cfg).is_ok());
        cfg.daemon.max_fps = Some(crate::ipc::MAX_VIDEO_FPS + 1);
        assert!(validate_live_config(&cfg).is_err());
    }
use super::*;

    use super::*;

    #[test]
    fn receive_errors_distinguish_backpressure_eof_and_failure() {
        assert!(matches!(
            classify_receive_error(
                ffmpeg::Error::Other {
                    errno: ffmpeg::error::EAGAIN,
                },
                false,
            ),
            ReceiveError::NeedInput
        ));
        assert!(matches!(
            classify_receive_error(ffmpeg::Error::Eof, true),
            ReceiveError::Drained
        ));
        assert!(matches!(
            classify_receive_error(ffmpeg::Error::Eof, false),
            ReceiveError::Fatal(ffmpeg::Error::Eof)
        ));
        assert!(matches!(
            classify_receive_error(ffmpeg::Error::InvalidData, false),
            ReceiveError::Recoverable(ffmpeg::Error::InvalidData)
        ));
        assert!(matches!(
            classify_receive_error(ffmpeg::Error::External, false),
            ReceiveError::Fatal(ffmpeg::Error::External)
        ));
    }

    #[test]
    fn loop_duration_uses_last_decoded_pts_when_output_is_fps_limited() {
        let output_last_pts = Duration::from_millis(1800);
        let decoded_last_pts = Duration::from_millis(1900);
        let decoded_interval = Duration::from_millis(100);

        assert_eq!(
            effective_loop_duration(None, Some(decoded_last_pts), decoded_interval),
            Duration::from_secs(2)
        );
        assert_ne!(
            effective_loop_duration(None, Some(output_last_pts), decoded_interval),
            Duration::from_secs(2)
        );
    }

    #[test]
    fn seek_ack_timeout_invalidates_the_late_request() {
        let (sender, receiver) = std::sync::mpsc::channel();
        let epoch = AtomicU64::new(7);
        let result = wait_for_seek_ack(
            receiver,
            Duration::from_secs(2),
            7,
            &epoch,
            Duration::from_millis(1),
        );
        drop(sender);

        assert!(matches!(result, Err(VideoError::SeekTimeout(_))));
        assert_eq!(epoch.load(Ordering::Acquire), 8);
    }

    #[test]
    fn hardware_transfer_fallback_requires_consecutive_failures() {
        let mut failures = 0;
        assert!(!record_hw_transfer_failure(&mut failures));
        assert!(!record_hw_transfer_failure(&mut failures));
        assert!(record_hw_transfer_failure(&mut failures));
        failures = 0;
        assert!(!record_hw_transfer_failure(&mut failures));
    }

    #[test]
    fn output_fps_cap_skips_expensive_frame_preparation() {
        // 16ms after the last frame is under a 30fps interval (33ms), so it
        // must be skipped; 34ms is due; 0 means uncapped.
        let last = Duration::ZERO;
        assert!(!frame_due_for_upload(
            Duration::from_millis(16),
            30,
            Some(last)
        ));
        assert!(frame_due_for_upload(
            Duration::from_millis(34),
            30,
            Some(last)
        ));
        assert!(frame_due_for_upload(
            Duration::from_millis(16),
            0,
            Some(last)
        ));
        assert!(frame_due_for_upload(Duration::ZERO, 30, None));
    }

    #[test]
    fn nvidia_probe_detects_vendor_via_sysfs_layout() {
        // fake a /sys/class/drm tree: vendor is read from card*/device/vendor,
        // and the hex is compared case-insensitively.
        let temp = tempfile::tempdir().expect("tempdir");
        let card0 = temp.path().join("card0");
        let card1 = temp.path().join("card1");

        std::fs::create_dir_all(card0.join("device")).expect("dirs");
        std::fs::create_dir_all(card1.join("device")).expect("dirs");
        assert!(!any_nvidia_card(temp.path()));

        std::fs::write(card1.join("device/vendor"), "0x10de\n").expect("vendor");
        assert!(any_nvidia_card(temp.path()));

        std::fs::write(card1.join("device/vendor"), "0x1002\n").expect("vendor");
        assert!(!any_nvidia_card(temp.path()));
    }

    #[test]
    fn render_node_probe_detects_render_entries() {
        let temp = tempfile::tempdir().expect("tempdir");
        assert!(!any_render_node(temp.path()));
        std::fs::create_dir_all(temp.path().join("renderD128")).expect("create");
        assert!(any_render_node(temp.path()));
    }

    #[test]
    fn ffmpeg_seek_timestamp_uses_microseconds() {
        assert_eq!(ffmpeg_seek_timestamp(Duration::ZERO).unwrap(), 0);
        assert_eq!(
            ffmpeg_seek_timestamp(Duration::from_secs(1)).unwrap(),
            1_000_000
        );
        assert_eq!(
            ffmpeg_seek_timestamp(Duration::from_millis(1500)).unwrap(),
            1_500_000
        );
    }

    #[test]
    fn ffmpeg_seek_timestamp_rejects_overflow() {
        let huge = Duration::from_secs(u64::MAX);
        assert!(ffmpeg_seek_timestamp(huge).is_err());
    }

    #[test]
    fn bounded_video_frame_queue_enforces_count_and_bytes() {
        let mut queue = std::collections::VecDeque::new();
        let frame = |size: usize, index: u64| VideoFrame {
            data: VideoFrameData::Rgba(vec![0; size]),
            width: 1,
            height: 1,
            pts: Duration::ZERO,
            index,
        };

        assert_eq!(
            push_bounded_video_frame(&mut queue, frame(4, 1), 2, 10).unwrap(),
            0
        );
        assert_eq!(
            push_bounded_video_frame(&mut queue, frame(4, 2), 2, 10).unwrap(),
            0
        );
        assert_eq!(
            push_bounded_video_frame(&mut queue, frame(4, 3), 2, 10).unwrap(),
            1
        );
        assert_eq!(queue.len(), 2);
        assert_eq!(queued_video_frame_bytes(&queue), 8);
        assert_eq!(queue.front().map(|frame| frame.index), Some(2));
        assert_eq!(queue.back().map(|frame| frame.index), Some(3));

        assert!(push_bounded_video_frame(&mut queue, frame(11, 4), 2, 10).is_err());
    }

    #[test]
    fn frame_queue_wait_wakes_on_decode_and_exits_when_cancelled() {
        let queue = Arc::new(VideoFrameQueue::new(
            1,
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        ));
        assert!(!queue.wait_for_frame(Duration::from_millis(1)));

        let producer_queue = queue.clone();
        let producer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(5));
            producer_queue
                .push_bounded(
                    VideoFrame {
                        data: VideoFrameData::Rgba(vec![0]),
                        width: 1,
                        height: 1,
                        pts: Duration::ZERO,
                        index: 0,
                    },
                    1,
                    1,
                )
                .expect("test frame fits");
        });
        assert!(queue.wait_for_frame(Duration::from_secs(1)));
        producer.join().expect("test producer");
    }

    #[test]
    fn frame_queue_control_notification_interrupts_indefinite_wait() {
        let paused = Arc::new(AtomicBool::new(true));
        let queue = Arc::new(VideoFrameQueue::new(
            1,
            paused.clone(),
            Arc::new(AtomicBool::new(false)),
        ));
        let worker_queue = queue.clone();
        let worker = std::thread::spawn(move || {
            worker_queue.wait_until_resumed();
        });
        std::thread::sleep(Duration::from_millis(5));
        paused.store(false, Ordering::Release);
        queue.notify();
        worker.join().expect("queue waiter");
    }

    #[test]
    fn real_video_seek_lands_near_requested_timestamp() {
        // Requires the FFmpeg CLI; CI installs it and fixture failures fail the test.
        let (_temp, path) = make_test_video().expect("ffmpeg must generate the video fixture");
        let decoder = VideoDecoder::new(&path, HwAccel::Software).expect("decoder");
        assert!(wait_for_frame(&decoder, Duration::from_secs(3)).is_some());

        decoder
            .seek(Duration::from_millis(1000))
            .expect("seek middle");
        let frame = wait_for_frame(&decoder, Duration::from_secs(3)).expect("frame after seek");
        assert!(
            frame.pts >= Duration::from_millis(900) && frame.pts <= Duration::from_millis(1400),
            "frame pts {:?} was not near 1s",
            frame.pts
        );

        // A failed seek must not poison later seeks.
        assert!(decoder.seek(Duration::from_secs(u64::MAX)).is_err());
        decoder
            .seek(Duration::from_millis(1500))
            .expect("seek after failure");
        let frame = wait_for_frame(&decoder, Duration::from_secs(3)).expect("frame after failure");
        assert!(
            frame.pts >= Duration::from_millis(1400),
            "frame pts {:?} was not near 1.5s",
            frame.pts
        );

        // A second seek must not return frames from the first position.
        decoder.seek(Duration::ZERO).expect("seek beginning");
        let frame = wait_for_frame(&decoder, Duration::from_secs(3)).expect("frame after rewind");
        assert!(
            frame.pts <= Duration::from_millis(300),
            "frame pts {:?} was not near the beginning",
            frame.pts
        );
    }

    #[test]
    fn mid_stream_size_change_produces_frames_at_the_new_size() {
        // regression test for the stale-scaler bug: the scaler was keyed on
        // pixel format only, so after a mid-stream resolution change every
        // frame failed conversion and was silently dropped. concatenated
        // raw h264 segments are the reliable way to make one stream whose
        // SPS (and therefore frame size) changes halfway through.
        let (_temp, path) =
            make_size_change_video().expect("ffmpeg must generate the resolution-change fixture");
        let decoder = VideoDecoder::new(&path, HwAccel::Software).expect("decoder");
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let mut saw_old_size = false;
        let mut saw_new_size = false;
        while std::time::Instant::now() < deadline && !saw_new_size {
            if let Some(frame) = decoder.next_frame() {
                if (frame.width, frame.height) == (64, 64) {
                    saw_old_size = true;
                }
                if (frame.width, frame.height) == (128, 64) {
                    saw_new_size = true;
                }
            } else {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        assert!(saw_old_size, "expected frames at the original 64x64 size");
        assert!(
            saw_new_size,
            "expected frames at the new 128x64 size after the change"
        );
    }

    fn make_size_change_video() -> anyhow::Result<(tempfile::TempDir, std::path::PathBuf)> {
        let temp = tempfile::tempdir()?;
        let seg = |name: &str, size: &str| -> anyhow::Result<std::path::PathBuf> {
            let path = temp.path().join(name);
            let output = std::process::Command::new("ffmpeg")
                .args([
                    "-hide_banner",
                    "-loglevel",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    &format!("testsrc=duration=1:size={size}:rate=10"),
                    "-c:v",
                    "libx264",
                    "-pix_fmt",
                    "yuv420p",
                    "-g",
                    "1",
                    "-y",
                ])
                .arg(&path)
                .output()
                .map_err(|error| anyhow::anyhow!("failed to execute ffmpeg: {error}"))?;
            if !output.status.success() {
                anyhow::bail!(
                    "ffmpeg failed to generate {name}: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
            }
            Ok(path)
        };
        let first = seg("a.h264", "64x64")?;
        let second = seg("b.h264", "128x64")?;
        let joined = temp.path().join("joined.h264");
        let mut out = std::fs::File::create(&joined)?;
        use std::io::Write;
        out.write_all(&std::fs::read(&first)?)?;
        out.write_all(&std::fs::read(&second)?)?;
        drop(out);
        Ok((temp, joined))
    }

    #[test]
    fn loop_wrap_uses_absolute_monotonic_pts() {
        // frames must not wrap back to zero at the loop seam: the decoder
        // adds a loop offset so pts keep increasing across loops (the
        // scheduler's monotonic timeline depends on it).
        let (_temp, path) = make_test_video().expect("ffmpeg must generate the video fixture");
        let decoder = VideoDecoder::new(&path, HwAccel::Software).expect("decoder");
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let mut last_pts = Duration::ZERO;
        let mut crossed_wrap = false;
        let mut count = 0u64;
        while std::time::Instant::now() < deadline && !crossed_wrap {
            match decoder.next_frame() {
                Some(frame) => {
                    count += 1;
                    assert!(
                        frame.pts >= last_pts,
                        "pts went backwards: {last_pts:?} -> {:?}",
                        frame.pts
                    );
                    last_pts = frame.pts;
                    if frame.pts >= Duration::from_secs(2) {
                        crossed_wrap = true;
                    }
                }
                None => std::thread::sleep(Duration::from_millis(2)),
            }
        }
        assert!(
            crossed_wrap,
            "never crossed the 2s loop seam ({count} frames)"
        );
        assert!(
            count > 20,
            "expected >20 frames across the wrap, got {count}"
        );
    }

    #[test]
    fn eof_drains_delayed_frames_before_looping() {
        // with B-frame reordering the decoder still holds frames at packet
        // EOF. send_eof + drain must deliver every frame of the loop before
        // wrapping (previously the drain discarded them).
        let (_temp, path) = make_bframe_video().expect("ffmpeg must generate the B-frame fixture");
        let decoder = VideoDecoder::new(&path, HwAccel::Software).expect("decoder");
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let mut first_loop_frames = 0u64;
        let mut done = false;
        while std::time::Instant::now() < deadline && !done {
            match decoder.next_frame() {
                Some(frame) => {
                    if frame.pts < Duration::from_secs(2) {
                        first_loop_frames += 1;
                    } else {
                        done = true;
                    }
                }
                None => std::thread::sleep(Duration::from_millis(2)),
            }
        }
        assert!(done, "never reached the second loop");
        assert_eq!(
            first_loop_frames, 20,
            "first loop must deliver all 20 frames (delayed frames drained at EOF)"
        );
    }

    #[test]
    fn pause_resume_does_not_drop_packets() {
        // pausing must not lose the packet that was already demuxed when
        // pause landed: pts must stay contiguous across pause/resume cycles.
        let (_temp, path) = make_test_video().expect("ffmpeg must generate the video fixture");
        let decoder = VideoDecoder::new(&path, HwAccel::Software).expect("decoder");
        let mut pts_list: Vec<Duration> = Vec::new();
        let deadline = std::time::Instant::now() + Duration::from_secs(15);
        let mut cycles = 0;
        while pts_list.len() < 30 && std::time::Instant::now() < deadline {
            match decoder.next_frame() {
                Some(frame) => {
                    pts_list.push(frame.pts);
                    if pts_list.len() == 6 * (cycles + 1) && cycles < 4 {
                        cycles += 1;
                        decoder.pause();
                        std::thread::sleep(Duration::from_millis(150));
                        decoder.resume();
                    }
                }
                None => std::thread::sleep(Duration::from_millis(2)),
            }
        }
        assert!(pts_list.len() >= 30, "only {} frames", pts_list.len());
        for pair in pts_list.windows(2) {
            // monotonic with no gap larger than two frame intervals (100ms
            // nominal at 10fps; 250ms allowance for the seek-free seeks the
            // decoder does at the loop seam is not needed here since pts are
            // absolute, but early frames from the queue may straddle pauses).
            assert!(
                pair[1] >= pair[0] && pair[1].saturating_sub(pair[0]) <= Duration::from_millis(250),
                "pts gap or regression across pause: {:?} -> {:?}",
                pair[0],
                pair[1]
            );
        }
    }

    #[test]
    fn non_looping_decoder_reports_ended() {
        let (_temp, path) = make_test_video().expect("ffmpeg must generate the video fixture");
        let decoder =
            VideoDecoder::with_preload(&path, HwAccel::Software, 2, false).expect("decoder");
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let mut count = 0u64;
        let mut ended = false;
        while std::time::Instant::now() < deadline {
            if decoder.decoder_state() == DecoderState::Ended {
                ended = true;
                // frames already queued still belong to the finished loop.
                while decoder.next_frame().is_some() {
                    count += 1;
                }
                break;
            }
            match decoder.next_frame() {
                Some(_) => count += 1,
                None => std::thread::sleep(Duration::from_millis(2)),
            }
        }
        assert!(ended, "non-looping decoder never reported Ended");
        assert!(count >= 19, "expected ~20 frames before Ended, got {count}");
    }

    #[test]
    fn ended_decoder_wait_wakes_for_control_without_polling() {
        let (tx, rx) = crossbeam_channel::unbounded();
        let worker = std::thread::spawn(move || {
            let mut pending_seek = None;
            let mut loop_video = false;
            wait_for_ended_control(&rx, &mut pending_seek, &mut loop_video);
            loop_video
        });

        tx.send(DecoderControl::SetLoopVideo(true)).unwrap();
        assert!(worker.join().unwrap());
    }

    fn make_bframe_video() -> anyhow::Result<(tempfile::TempDir, std::path::PathBuf)> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("bframe-test.mp4");
        let output = std::process::Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc=duration=2:size=64x64:rate=10",
                "-c:v",
                "mpeg4",
                "-bf",
                "2",
                "-g",
                "1",
                "-q:v",
                "2",
                "-y",
            ])
            .arg(&path)
            .output()
            .map_err(|error| anyhow::anyhow!("failed to execute ffmpeg: {error}"))?;
        if !output.status.success() {
            anyhow::bail!(
                "ffmpeg failed to generate the B-frame fixture: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        Ok((temp, path))
    }

    fn make_test_video() -> anyhow::Result<(tempfile::TempDir, std::path::PathBuf)> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("seek-test.mp4");
        let output = std::process::Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc=duration=2:size=64x64:rate=10",
                "-c:v",
                "mpeg4",
                "-g",
                "1",
                "-q:v",
                "2",
                "-y",
            ])
            .arg(&path)
            .output()
            .map_err(|error| anyhow::anyhow!("failed to execute ffmpeg: {error}"))?;
        if !output.status.success() {
            anyhow::bail!(
                "ffmpeg failed to generate the video fixture: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        Ok((temp, path))
    }


    fn wait_for_frame(decoder: &VideoDecoder, timeout: Duration) -> Option<VideoFrame> {
        let deadline = std::time::Instant::now() + timeout;
        while std::time::Instant::now() < deadline {
            if let Some(frame) = decoder.next_frame() {
                return Some(frame);
            }
            if decoder.decoder_state() == DecoderState::Failed {
                return None;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        None
    }

    #[test]
    fn test_is_video_file() {
        assert!(VideoDecoder::is_video_file("test.mp4"));
        assert!(VideoDecoder::is_video_file("test.MP4"));
        assert!(VideoDecoder::is_video_file("test.webm"));
        assert!(VideoDecoder::is_video_file("test.mkv"));
        assert!(VideoDecoder::is_video_file("test.mov"));
        assert!(!VideoDecoder::is_video_file("test.jpg"));
        assert!(!VideoDecoder::is_video_file("test.gif"));
        assert!(!VideoDecoder::is_video_file("test.png"));
    }

    #[test]
    fn test_hwaccel_names() {
        assert_eq!(HwAccel::Vaapi.name(), "VAAPI");
        assert_eq!(HwAccel::Nvdec.name(), "NVDEC");
        assert_eq!(HwAccel::Software.name(), "Software");
    }

    #[test]
    fn decoder_states_have_stable_diagnostic_names() {
        assert_eq!(
            DecoderState::HardwareNegotiating.name(),
            "hardware negotiation"
        );
        assert_eq!(DecoderState::HardwareActive.name(), "hardware active");
        assert_eq!(DecoderState::SoftwareFallback.name(), "software fallback");
        assert_eq!(
            DecoderState::from_code(DecoderState::Failed.code()),
            DecoderState::Failed
        );
        assert_eq!(software_decoder_state(true), DecoderState::SoftwareFallback);
        assert_eq!(software_decoder_state(false), DecoderState::SoftwareActive);
    }

    #[test]
    fn decoder_shutdown_wait_is_bounded() {
        let thread = thread::spawn(|| thread::sleep(Duration::from_millis(200)));
        let start = std::time::Instant::now();

        join_decoder_thread(thread, Duration::from_millis(20));

        assert!(start.elapsed() < Duration::from_millis(150));
    }

    #[test]
    fn software_frame_from_hardware_decoder_reports_fallback() {
        assert_eq!(
            frame_decoder_state(HwAccel::Nvdec, false),
            DecoderState::SoftwareFallback
        );
        assert_eq!(
            frame_decoder_state(HwAccel::Nvdec, true),
            DecoderState::HardwareActive
        );
        assert_eq!(
            frame_decoder_state(HwAccel::Software, false),
            DecoderState::SoftwareActive
        );
    }

    #[test]
    fn fallback_history_survives_recovery_and_software_frames() {
        let fallback = AtomicBool::new(false);
        assert_eq!(
            observe_software_frame(HwAccel::Software, &fallback),
            DecoderState::SoftwareActive
        );
        assert!(!fallback.load(Ordering::Acquire));
        assert_eq!(
            observe_software_frame(HwAccel::Nvdec, &fallback),
            DecoderState::SoftwareFallback
        );
        assert_eq!(
            frame_decoder_state(HwAccel::Nvdec, true),
            DecoderState::HardwareActive
        );
        assert!(fallback.load(Ordering::Acquire));
        assert_eq!(
            observe_software_frame(HwAccel::Software, &fallback),
            DecoderState::SoftwareFallback
        );
    }

    #[test]
    fn failed_decoder_cannot_pass_after_producing_frames() {
        assert!(!probe_succeeded(300, DecoderState::Failed));
        assert!(!probe_succeeded(30, DecoderState::SoftwareActive));
        assert!(probe_succeeded(31, DecoderState::SoftwareActive));
        assert!(probe_succeeded(300, DecoderState::HardwareActive));
    }

    #[test]
    fn probe_fails_on_low_frames_even_when_hardware_active() {
        assert!(!probe_succeeded(0, DecoderState::HardwareActive));
        assert!(!probe_succeeded(
            PROBE_MIN_FRAMES,
            DecoderState::HardwareActive
        ));
        assert!(probe_succeeded(
            PROBE_MIN_FRAMES + 1,
            DecoderState::HardwareActive
        ));
    }

    #[test]
    fn test_hwaccel_from_config() {
        assert_eq!(HwAccel::from_config("vaapi"), HwAccel::Vaapi);
        assert_eq!(HwAccel::from_config("nvdec"), HwAccel::Nvdec);
        assert_eq!(HwAccel::from_config("software"), HwAccel::Software);
        assert_eq!(HwAccel::from_config("auto"), HwAccel::Auto);
        assert_eq!(HwAccel::from_config("unknown"), HwAccel::Auto);
    }

    #[test]
    fn packs_strided_rows() {
        let y = [1, 2, 3, 99, 99, 4, 5, 6, 99, 99, 7, 8, 9, 99, 99];
        let uv = [10, 11, 12, 13, 99, 99, 14, 15, 16, 17, 99, 99];
        let (packed_y, packed_uv) = copy_nv12_data(&y, 5, &uv, 6, 3, 3).unwrap();
        assert_eq!(packed_y, [1, 2, 3, 4, 5, 6, 7, 8, 9]);
        assert_eq!(packed_uv, [10, 11, 12, 13, 14, 15, 16, 17]);
    }

    #[test]
    fn selects_yuv_matrix_and_range() {
        // tagged values win; unspecified ones fall back to resolution-based
        // guessing (1080p -> bt709, 576p -> bt601).
        assert_eq!(
            select_yuv_color(
                ffmpeg::color::Space::BT2020NCL,
                ffmpeg::color::Range::JPEG,
                3840,
                2160,
            ),
            YuvColorInfo {
                matrix: YuvMatrix::Bt2020,
                range: YuvRange::Full,
            }
        );
        assert_eq!(
            select_yuv_color(
                ffmpeg::color::Space::Unspecified,
                ffmpeg::color::Range::Unspecified,
                1920,
                1080,
            ),
            YuvColorInfo {
                matrix: YuvMatrix::Bt709,
                range: YuvRange::Limited,
            }
        );
        assert_eq!(
            select_yuv_color(
                ffmpeg::color::Space::Unspecified,
                ffmpeg::color::Range::MPEG,
                720,
                576,
            ),
            YuvColorInfo {
                matrix: YuvMatrix::Bt601,
                range: YuvRange::Limited,
            }
        );
    }

    #[test]
    fn hardware_format_negotiation_selects_only_the_matching_backend() {
        // cuda device but a list without AV_PIX_FMT_CUDA: decline rather than
        // pick something the device can't produce.
        let formats = [
            ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_YUV420P,
            ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_CUDA,
            ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_NONE,
        ];
        assert_eq!(
            choose_hw_pixel_format(
                Some(ffmpeg::ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_CUDA),
                formats.as_ptr()
            ),
            ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_CUDA
        );

        let software_only = [
            ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_YUV420P,
            ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_NONE,
        ];
        assert_eq!(
            choose_hw_pixel_format(
                Some(ffmpeg::ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_CUDA),
                software_only.as_ptr()
            ),
            ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_NONE
        );
    }
    #[test]
    fn rejects_truncated_or_inverted_frame_rows() {
        assert!(copy_packed_rows(&[0; 10], 5, 6, 2).is_err());
        assert!(copy_packed_rows(&[0; 10], 5, 5, 3).is_err());
        assert!(copy_packed_rows(&[0; 10], 4, 5, 2).is_err());
        assert!(copy_packed_rows(&[0; 15], 5, 3, 3).is_ok());
    }
    #[test]
    fn effective_loop_duration_prefers_known_then_derives_from_pts() {
        // known container duration wins outright.
        assert_eq!(
            effective_loop_duration(
                Some(Duration::from_secs(8)),
                Some(Duration::from_millis(7900)),
                Duration::from_millis(100),
            ),
            Duration::from_secs(8)
        );
        // unknown duration: derive from the last decoded pts + one interval.
        assert_eq!(
            effective_loop_duration(
                None,
                Some(Duration::from_millis(7900)),
                Duration::from_millis(100),
            ),
            Duration::from_secs(8)
        );
        // nothing decoded yet: a single nominal interval, never 3600s.
        assert_eq!(
            effective_loop_duration(None, None, Duration::from_millis(33)),
            Duration::from_millis(33)
        );
        // a zero container duration is as good as unknown.
        assert_eq!(
            effective_loop_duration(
                Some(Duration::ZERO),
                Some(Duration::from_secs(2)),
                Duration::from_millis(40),
            ),
            Duration::from_millis(2040)
        );
    }

    #[test]
    fn untrusted_duration_values_never_panic() {
        for value in [f64::NAN, f64::INFINITY, -1.0, f64::MAX] {
            assert!(duration_from_seconds(value).is_err(), "{value}");
        }
        assert_eq!(
            duration_from_seconds(1.5).unwrap(),
            Duration::from_millis(1500)
        );
        assert_eq!(duration_from_seconds(0.0).unwrap(), Duration::ZERO);
    }

fn normalizes_negative_start_pts_without_dropping_frames() {
    let time_base = ffmpeg::Rational(1, 1000);
    let mut origin = None;
    assert_eq!(
        pts_to_duration(Some(-80), time_base, Duration::ZERO, 0, &mut origin),
        Some(Duration::ZERO)
    );
    assert_eq!(
        pts_to_duration(Some(-64), time_base, Duration::ZERO, 1, &mut origin),
        Some(Duration::from_millis(16))
    );
}

#[test]
fn hw_device_ctx_guard_unrefs_on_drop_and_transfers_on_into_raw() {
    // a null guard must drop cleanly (av_buffer_unref tolerates null),
    // and into_raw must hand ownership over without unref'ing - the
    // codec context becomes the owner from that point.
    let guard = HwDeviceCtx(std::ptr::null_mut());
    drop(guard);
    let guard = HwDeviceCtx(std::ptr::null_mut());
    assert!(guard.into_raw().is_null());
}

#[test]
fn accepts_8k_frames_but_rejects_unbounded_allocations() {
    assert!(validate_video_dimensions(7680, 4320).is_ok());
    assert!(validate_video_dimensions(16_384, 16_384).is_err());
    assert!(validate_video_dimensions(20_000, 1).is_err());
}

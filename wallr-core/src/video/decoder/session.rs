impl VideoDecoder {
    /// default for a wallpaper: 2 preloaded frames, looping on.
    pub fn new<P: AsRef<Path>>(path: P, hw_accel: HwAccel) -> VideoResult<Self> {
        Self::with_preload(path, hw_accel, 2, true)
    }

    /// opens the file, extracts metadata and spawns the decode thread.
    /// metadata is read on the calling thread first, so a broken file fails
    /// here instead of halfway through playback.
    pub fn with_preload<P: AsRef<Path>>(
        path: P,
        hw_accel: HwAccel,
        preload_frames: usize,
        loop_video: bool,
    ) -> VideoResult<Self> {
        Self::with_preload_scaled(path, hw_accel, preload_frames, loop_video, 0, 0)
    }

    /// like `with_preload`, but decoded frames are downscaled decoder-side
    /// to fit inside `max_width`x`max_height` (0 = no limit, never upscale).
    /// this bounds queue and GPU texture memory by the target output rather
    /// than the source resolution.
    pub fn with_preload_scaled<P: AsRef<Path>>(
        path: P,
        hw_accel: HwAccel,
        preload_frames: usize,
        loop_video: bool,
        max_width: u32,
        max_height: u32,
    ) -> VideoResult<Self> {
        let path = path.as_ref().to_path_buf();

        ensure_ffmpeg_init()?;

        let metadata = Self::extract_metadata(&path)?;

        tracing::info!(
            "Opened video: {}x{} @ {:.2} fps, duration: {:?}, codec: {}",
            metadata.width,
            metadata.height,
            metadata.fps,
            metadata.duration,
            metadata.codec
        );

        // aggressively bounded decoded-frame queue: wallpaper playback never
        // needs a backlog. at most `preload` frames are in flight, plus one
        // pending frame in `VideoPlayback`. stale frames are dropped by the
        // scheduler rather than preserved. all transfers are moves.
        let preload = preload_frames.clamp(1, 3);
        let dropped_frames = Arc::new(AtomicU64::new(0));
        let (control_tx, control_rx) = crossbeam_channel::unbounded();

        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_flag_clone = stop_flag.clone();
        let pause_requested = Arc::new(AtomicBool::new(false));
        let pause_requested_clone = pause_requested.clone();
        let frame_queue = Arc::new(VideoFrameQueue::new(
            preload,
            pause_requested.clone(),
            stop_flag.clone(),
        ));
        let seek_epoch = Arc::new(AtomicU64::new(0));
        let seek_epoch_clone = seek_epoch.clone();
        let hw_in_use = Arc::new(AtomicU8::new(0));
        let hw_in_use_clone = hw_in_use.clone();
        let decoder_state = Arc::new(AtomicU8::new(DecoderState::Initializing.code()));
        let decoder_state_clone = decoder_state.clone();
        let fallback_occurred = Arc::new(AtomicBool::new(false));
        let fallback_clone = fallback_occurred.clone();
        let max_output_fps = Arc::new(AtomicU32::new(0));
        let max_output_fps_clone = max_output_fps.clone();
        let frame_queue_clone = frame_queue.clone();
        let frame_queue_exit = frame_queue.clone();
        let dropped_frames_clone = dropped_frames.clone();

        let decode_thread = thread::Builder::new()
            .name("wallr-video-decoder".to_string())
            .spawn(move || {
                let used = Self::decode_loop(
                    path,
                    hw_accel,
                    frame_queue_clone,
                    preload,
                    dropped_frames_clone,
                    control_rx,
                    stop_flag_clone,
                    pause_requested_clone,
                    seek_epoch_clone,
                    hw_in_use_clone.clone(),
                    decoder_state_clone.clone(),
                    fallback_clone,
                    max_output_fps_clone,
                    loop_video,
                    max_width,
                    max_height,
                );
                let used = match used {
                    Ok(used) => used,
                    Err(e) => {
                        tracing::error!("Video decode loop: {}", e);
                        decoder_state_clone.store(DecoderState::Failed.code(), Ordering::Release);
                        HwAccel::Software
                    }
                };
                tracing::info!("Decode thread exited (backend: {})", used.name());
                // update again on exit in case it wasn't set during init
                hw_in_use_clone.store(used.code(), Ordering::Relaxed);
                frame_queue_exit.notify();
            })
            .map_err(|e| VideoError::SoftwareDecoderInit(e.into()))?;

        Ok(Self {
            metadata,
            frame_queue,
            dropped_frames,
            control_tx,
            stop_flag,
            pause_requested,
            seek_epoch,
            hw_in_use,
            decoder_state,
            fallback_occurred,
            max_output_fps,
            decode_thread: Some(decode_thread),
        })
    }

    /// caps the rate of frames leaving the decoder. none or 0 means uncapped;
    /// the atomic stores 0 for both because it can't hold an Option.
    pub fn set_max_output_fps(&self, fps: Option<u32>) {
        self.max_output_fps
            .store(fps.filter(|fps| *fps > 0).unwrap_or(0), Ordering::Release);
    }

    fn extract_metadata(path: &Path) -> VideoResult<VideoMetadata> {
        // opening + building a decoder here just to read the header is a bit
        // wasteful, but it's what gives us codec name and frame rate.
        let ictx = ffmpeg::format::input(&path).map_err(|e| VideoError::FileOpen {
            path: path.to_path_buf(),
            source: std::io::Error::other(e.to_string()),
        })?;

        let stream = ictx
            .streams()
            .best(ffmpeg::media::Type::Video)
            .ok_or_else(|| VideoError::NoVideoStream(path.to_path_buf()))?;

        let decoder = ffmpeg::codec::context::Context::from_parameters(stream.parameters())
            .and_then(|ctx| ctx.decoder().video())
            .map_err(|e| VideoError::SoftwareDecoderInit(e.into()))?;

        let width = decoder.width();
        let height = decoder.height();
        let codec = decoder
            .codec()
            .map(|c| c.name().to_string())
            .unwrap_or_else(|| "unknown".to_string());

        let frame_rate = stream.avg_frame_rate();
        // broken containers report 0/0 or garbage here - 30fps is the least
        // surprising guess, and only affects pacing, not correctness.
        let fps = if frame_rate.numerator() > 0 && frame_rate.denominator() > 0 {
            let fps = frame_rate.numerator() as f64 / frame_rate.denominator() as f64;
            if fps.is_finite() && fps > 0.0 {
                fps
            } else {
                30.0
            }
        } else {
            30.0
        };

        let duration = container_duration(&stream, ictx.duration());

        if width == 0 || height == 0 {
            return Err(VideoError::UnsupportedFormat(
                "video has empty dimensions".to_string(),
            ));
        }
        validate_video_dimensions(width, height)?;
        let total_frames = duration
            .map(|d| (d.as_secs_f64() * fps).min(u64::MAX as f64) as u64)
            .unwrap_or(0);

        Ok(VideoMetadata {
            width,
            height,
            duration,
            fps,
            codec,
            format: ictx.format().name().to_string(),
            total_frames,
        })
    }

    fn init_hw_device(hw_accel: HwAccel) -> Option<(HwDeviceCtx, &'static str)> {
        // va-api render nodes are enumerated instead of hardcoding
        // renderD128 so multi-gpu systems use the first working node and
        // stay on the same physical gpu as the compositor where possible.
        // nvdec keeps its device index; videotoolbox needs no device string.
        if hw_accel == HwAccel::Vaapi {
            return Self::init_vaapi_device();
        }
        let (type_name, device) = match hw_accel {
            HwAccel::Nvdec => ("cuda", Some(c"0")),
            HwAccel::VideoToolbox => ("videotoolbox", None),
            HwAccel::Software | HwAccel::Auto | HwAccel::Vaapi => return None,
        };

        let type_name_c = CString::new(type_name).ok()?;

        // SAFETY: c strings passed to ffmpeg; returned device ctx owned by codec context.
        unsafe {
            let hw_type = ffmpeg::ffi::av_hwdevice_find_type_by_name(type_name_c.as_ptr());
            if hw_type == ffmpeg::ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_NONE {
                tracing::warn!("{} hardware type unavailable", hw_accel.name());
                return None;
            }

            let mut device_ctx: *mut ffmpeg::ffi::AVBufferRef = std::ptr::null_mut();
            let device_ptr: *const c_char = device.map(|d| d.as_ptr()).unwrap_or(std::ptr::null());
            let ret = ffmpeg::ffi::av_hwdevice_ctx_create(
                &mut device_ctx,
                hw_type,
                device_ptr,
                std::ptr::null_mut(),
                0,
            );
            if ret < 0 || device_ctx.is_null() {
                tracing::warn!("{} device init failed ({})", hw_accel.name(), ret);
                return None;
            }
            Some((HwDeviceCtx(device_ctx), type_name))
        }
    }

    fn init_vaapi_device() -> Option<(HwDeviceCtx, &'static str)> {
        let type_name_c = CString::new("vaapi").ok()?;
        // SAFETY: read-only ffmpeg type lookup with a valid c string.
        let hw_type = unsafe { ffmpeg::ffi::av_hwdevice_find_type_by_name(type_name_c.as_ptr()) };
        if hw_type == ffmpeg::ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_NONE {
            tracing::warn!("VAAPI hardware type unavailable");
            return None;
        }
        // first render node that initializes wins - we can't easily tell which
        // one belongs to the same gpu as the compositor, so trying is simplest.
        for candidate in vaapi_device_candidates() {
            // SAFETY: candidate is a valid NUL-terminated path; the returned
            // device ctx is owned by the codec context on success.
            let result = unsafe {
                let mut device_ctx: *mut ffmpeg::ffi::AVBufferRef = std::ptr::null_mut();
                let ret = ffmpeg::ffi::av_hwdevice_ctx_create(
                    &mut device_ctx,
                    hw_type,
                    candidate.as_ptr(),
                    std::ptr::null_mut(),
                    0,
                );
                if ret < 0 || device_ctx.is_null() {
                    None
                } else {
                    Some((HwDeviceCtx(device_ctx), "vaapi"))
                }
            };
            if result.is_some() {
                return result;
            }
        }
        tracing::warn!("VAAPI device init failed on all render nodes");
        None
    }

    /// try to build a decoder with a hardware device context attached.
    fn try_hw_decoder(
        parameters: &ffmpeg::codec::Parameters,
        hw_accel: HwAccel,
    ) -> Option<(ffmpeg::codec::decoder::Video, HwAccel)> {
        // RAII: the guard unrefs the device context on every early return
        // below; ownership moves to the codec context only at assignment.
        let (device_ctx, _) = Self::init_hw_device(hw_accel)?;

        let mut context =
            ffmpeg::codec::context::Context::from_parameters(parameters.clone()).ok()?;

        let codec = hardware_decoder(parameters.id(), hw_accel)?;

        // SAFETY: the raw pointer is a valid ffmpeg allocation whose
        // ownership transfers to the codec context here; the codec context
        // unrefs it when dropped, so the guard must not also unref it.
        unsafe {
            (*context.as_mut_ptr()).hw_device_ctx = device_ctx.into_raw();
            // without this callback ffmpeg happily decodes to system memory
            // even with a device attached.
            (*context.as_mut_ptr()).get_format = Some(select_hw_pixel_format);
        }

        match context
            .decoder()
            .open_as(codec)
            .and_then(|opened| opened.video())
        {
            Ok(decoder) => {
                tracing::info!(
                    "Hardware decoder initialized: {} using {}; awaiting negotiated hardware frame",
                    hw_accel.name(),
                    codec.name()
                );
                Some((decoder, hw_accel))
            }
            Err(e) => {
                tracing::warn!("{} decode init failed: {}", hw_accel.name(), e);
                None
            }
        }
    }

    /// build a decoder with appropriate hardware acceleration fallback.
    ///
    /// - auto: try all hardware backends in priority order, then software
    /// - explicit backend (vaapi, nvdec, videotoolbox): try that backend, then software
    /// - software: use the software decoder only (no hardware attempts)
    fn build_decoder(
        parameters: &ffmpeg::codec::Parameters,
        hw_accel: HwAccel,
    ) -> VideoResult<(ffmpeg::codec::decoder::Video, HwAccel, DecoderState)> {
        let mut hardware_attempted = false;
        match hw_accel {
            HwAccel::Auto => {
                // probe only what this machine can actually use, in
                // vendor-matched priority: nvdec for nvidia hardware, vaapi
                // for everything else with a render node. never probe nvdec
                // on amd/igpu machines (that makes ffmpeg try to load
                // libcuda.so.1, print a cuda error, then fall through).
                let mut tried = 0;
                for backend in HwAccel::auto_hardware_order() {
                    tried += 1;
                    hardware_attempted = true;
                    if let Some(result) = Self::try_hw_decoder(parameters, backend) {
                        return Ok((result.0, result.1, DecoderState::HardwareNegotiating));
                    }
                }
                if tried == 0 {
                    tracing::info!("No hardware decoder present, using software decoder");
                } else {
                    tracing::info!("Hardware decoders failed, using software decoder");
                }
            }
            HwAccel::Software => {
                // explicit software request: skip hardware entirely
                tracing::info!("Software decoder explicitly requested");
            }
            specific => {
                // try the requested hardware backend first
                hardware_attempted = true;
                if let Some(result) = Self::try_hw_decoder(parameters, specific) {
                    return Ok((result.0, result.1, DecoderState::HardwareNegotiating));
                }
                // fall back to software
                tracing::info!(
                    "{} hardware decoder failed, falling back to software",
                    specific.name()
                );
            }
        }

        // software fallback. an unavailable software decoder (unsupported
        // codec) is a normal error, not a reason to panic the decode thread.
        let decoder = ffmpeg::codec::context::Context::from_parameters(parameters.clone())
            .and_then(|ctx| ctx.decoder().video())
            .map_err(|e| VideoError::UnsupportedCodec(e.to_string()))?;
        let state = software_decoder_state(hardware_attempted);
        Ok((decoder, HwAccel::Software, state))
    }

    /// runs on the decode thread until stop is set. shape: drain control
    /// messages, handle seek/pause, demux packets, decode frames, push into
    /// the bounded queue. control is checked between packets and while the
    /// queue is full, so a blocked queue never blocks pause or seek.
    #[allow(clippy::too_many_arguments)]
    fn decode_loop(
        path: std::path::PathBuf,
        hw_accel: HwAccel,
        frame_queue: Arc<VideoFrameQueue>,
        frame_capacity: usize,
        dropped_frames: Arc<AtomicU64>,
        control_rx: Receiver<DecoderControl>,
        stop_flag: Arc<AtomicBool>,
        pause_requested: Arc<AtomicBool>,
        seek_epoch: Arc<AtomicU64>,
        hw_in_use: Arc<AtomicU8>,
        decoder_state: Arc<AtomicU8>,
        fallback_occurred: Arc<AtomicBool>,
        max_output_fps: Arc<AtomicU32>,
        loop_video: bool,
        max_width: u32,
        max_height: u32,
    ) -> VideoResult<HwAccel> {
        let mut ictx = ffmpeg::format::input(&path).map_err(|e| VideoError::FileOpen {
            path: path.clone(),
            source: std::io::Error::other(e.to_string()),
        })?;

        let stream = ictx
            .streams()
            .best(ffmpeg::media::Type::Video)
            .ok_or_else(|| VideoError::NoVideoStream(path.clone()))?;

        let (
            video_stream_index,
            stream_parameters,
            time_base,
            stream_start,
            known_duration,
            nominal_interval,
        ) = {
            let time_base = stream.time_base();
            let start = stream.start_time();
            let stream_start =
                if start != i64::MIN && time_base.numerator() > 0 && time_base.denominator() > 0 {
                    let seconds = start as f64 * time_base.numerator() as f64
                        / time_base.denominator() as f64;
                    seconds.is_finite().then_some(seconds)
                } else {
                    None
                };
            let rate = stream.avg_frame_rate();
            let nominal_interval = if rate.numerator() > 0 && rate.denominator() > 0 {
                Duration::from_secs_f64(f64::from(rate.denominator()) / f64::from(rate.numerator()))
            } else {
                Duration::from_millis(33)
            };
            (
                stream.index(),
                stream.parameters().clone(),
                time_base,
                stream_start,
                container_duration(&stream, ictx.duration()),
                nominal_interval,
            )
        };

        let (mut decoder, mut used_hw, initial_state) =
            Self::build_decoder(&stream_parameters, hw_accel)?;
        tracing::info!("Decoder in use: {}", used_hw.name());
        decoder_state.store(initial_state.code(), Ordering::Release);
        fallback_occurred.store(
            initial_state == DecoderState::SoftwareFallback,
            Ordering::Release,
        );

        let mut scaler: Option<ffmpeg::software::scaling::Context> = None;
        // (format, width, height): a mid-stream size change with the same
        // pixel format must also rebuild the scaler (#14).
        let mut scaler_src: Option<(ffmpeg::format::Pixel, u32, u32, u32, u32)> = None;

        // local decode-thread state. the atomics above are the only things
        // shared with the outside world.
        let mut paused: bool;
        let mut pending_seek: Option<SeekRequest> = None;
        let mut frame_index = 0u64;
        let mut pts_origin: Option<f64> = stream_start;
        let mut last_output_pts = None;
        let mut last_decoded_pts = None;
        let mut last_good_position = Duration::ZERO;
        let mut hardware_frame_seen = false;
        let mut hw_transfer_failures = 0;
        let mut decoded_frame = ffmpeg::frame::Video::empty();
        let mut sw_frame = ffmpeg::frame::Video::empty();
        let mut converted_frame = ffmpeg::frame::Video::empty();

        // absolute-timeline state: frames handed to the scheduler carry
        // `loop_offset + in-loop pts`; the offset grows by the effective
        // loop length at each wrap and resets to zero on seek (the
        // scheduler rebases to the seek target at the same moment).
        let mut loop_video = loop_video;
        let mut loop_offset = Duration::ZERO;
        let mut pts_base = Duration::ZERO;
        let mut last_decoded_interval: Option<Duration> = None;
        // a packet demuxed but not yet sent to the decoder. pausing or
        // breaking out for a seek must never lose it (seek drops it on
        // purpose: the position changes).
        let mut held_packet: Option<(usize, ffmpeg::packet::Packet)> = None;
        // true between packet EOF (`send_eof` called) and the decoder
        // draining empty.
        let mut flushing_eof = false;
        let mut eof_sent = false;
        let mut eof_send_blocked = false;
        let mut packet_send_blocked = false;
        // non-looping EOF reached and drained; parked until seek/stop.
        let mut ended = false;

        'outer: loop {
            if stop_flag.load(Ordering::Relaxed) {
                break;
            }

            // coalesce control messages before doing any work: only the last
            // seek matters, earlier ones get a "superseded" ack.
            collect_control(&control_rx, &mut pending_seek, &mut loop_video);
            paused = pause_requested.load(Ordering::Acquire);

            if let Some((ts, epoch, ack)) = pending_seek.take() {
                // a seek owns the timeline: a held packet and EOF-flush
                // state belong to the old position.
                if seek_epoch.load(Ordering::Acquire) != epoch {
                    let _ = ack.send((
                        epoch,
                        Some(VideoError::SeekFailed(
                            ts,
                            anyhow::anyhow!("seek was superseded before execution"),
                        )),
                    ));
                    continue;
                }
                held_packet = None;
                flushing_eof = false;
                eof_sent = false;
                eof_send_blocked = false;
                packet_send_blocked = false;
                ended = false;
                match Self::apply_seek(&mut ictx, &mut decoder, ts) {
                    Ok(()) => {
                        if seek_epoch.load(Ordering::Acquire) != epoch {
                            if Self::apply_seek(&mut ictx, &mut decoder, last_good_position)
                                .is_err()
                            {
                                decoder_state.store(DecoderState::Failed.code(), Ordering::Release);
                                break 'outer;
                            }
                            continue;
                        }
                        last_good_position = ts;
                        last_output_pts = None;
                        last_decoded_pts = None;
                        last_decoded_interval = None;
                        loop_offset = Duration::ZERO;
                        pts_base = ts;
                        frame_index = 0;
                        // frames queued before the seek are from the old position.
                        frame_queue.clear();
                        let _ = ack.send((epoch, None));
                    }
                    Err(err) => {
                        // a failed demuxer seek may leave ffmpeg's internal
                        // position undefined. recover to the last decoded
                        // position; if that also fails the decoder is no
                        // longer trustworthy.
                        if Self::apply_seek(&mut ictx, &mut decoder, last_good_position).is_ok() {
                            last_output_pts = None;
                            last_decoded_pts = None;
                            last_decoded_interval = None;
                            loop_offset = Duration::ZERO;
                            pts_base = last_good_position;
                            frame_index = 0;
                            frame_queue.clear();
                            let _ = ack.send((epoch, Some(err)));
                        } else {
                            decoder_state.store(DecoderState::Failed.code(), Ordering::Release);
                            let _ = ack.send((epoch, Some(err)));
                            break 'outer;
                        }
                    }
                }
            }

            if ended {
                // non-looping stream finished and drained. park until a
                // seek (handled above) or stop arrives.
                if !wait_for_ended_control(&control_rx, &mut pending_seek, &mut loop_video) {
                    break 'outer;
                }
                continue;
            }

            if paused {
                let epoch = seek_epoch.load(Ordering::Acquire);
                frame_queue.wait_while(|_| {
                    pause_requested.load(Ordering::Acquire)
                        && !stop_flag.load(Ordering::Acquire)
                        && seek_epoch.load(Ordering::Acquire) == epoch
                });
                continue;
            }

            // feed loop: demux -> decode -> queue. packets are pulled one at
            // a time through `held_packet` so breaking out for pause/seek
            // never loses an already-demuxed packet. at packet EOF we call
            // `send_eof` and keep receiving through the same processing path
            // until the decoder is drained, so delayed frames are delivered
            // instead of discarded.
            let mut drained_eof = false;
            'feed: loop {
                if stop_flag.load(Ordering::Relaxed) {
                    break 'outer;
                }

                if !flushing_eof {
                    let next = match held_packet.take() {
                        Some(held) => Some(held),
                        None => ictx
                            .packets()
                            .next()
                            .map(|(stream, packet)| (stream.index(), packet)),
                    };
                    match next {
                        Some((stream_index, packet)) => {
                            held_packet = Some((stream_index, packet));
                            collect_control(&control_rx, &mut pending_seek, &mut loop_video);
                            paused = pause_requested.load(Ordering::Acquire);
                            // break out so the seek/pause handling at the top
                            // of 'outer runs promptly. the held packet is
                            // kept (pause) or dropped by the seek handler.
                            if paused || pending_seek.is_some() {
                                break 'feed;
                            }
                            if let Some((stream_index, packet)) = held_packet.take() {
                                if stream_index != video_stream_index {
                                    // audio and subtitle packets: demuxed,
                                    // then ignored.
                                    continue 'feed;
                                }
                                // a corrupt or transiently unreadable packet
                                // must not end playback: skip it and keep
                                // decoding. previously a single send_packet
                                // error terminated the thread, silently
                                // freezing the video forever.
                                if let Err(error) = decoder.send_packet(&packet) {
                                    if is_again(&error) {
                                        // FFmpeg requires receive_frame to
                                        // make progress before this packet is
                                        // retried. Keep ownership here.
                                        held_packet = Some((stream_index, packet));
                                        packet_send_blocked = true;
                                    } else if matches!(error, ffmpeg::Error::InvalidData) {
                                        tracing::warn!("invalid video packet skipped");
                                        continue 'feed;
                                    } else {
                                        return Err(VideoError::DecodeFailed(anyhow::anyhow!(
                                            "failed to submit video packet: {error}"
                                        )));
                                    }
                                } else {
                                    packet_send_blocked = false;
                                }
                            }
                        }
                        None => {
                            // packet EOF: send EOF below, then receive every
                            // delayed frame before deciding the stream drained.
                            flushing_eof = true;
                        }
                    }
                }

                if flushing_eof && !eof_sent {
                    match decoder.send_eof() {
                        Ok(()) | Err(ffmpeg::Error::Eof) => eof_sent = true,
                        Err(error) if is_again(&error) => eof_send_blocked = true,
                        Err(error) => {
                            return Err(VideoError::DecodeFailed(anyhow::anyhow!(
                                "failed to submit decoder EOF: {error}"
                            )));
                        }
                    }
                }

                // receive/process loop: one copy serves packet-driven frames
                // and the EOF flush.
                loop {
                    if stop_flag.load(Ordering::Relaxed) {
                        break 'outer;
                    }
                    if let Err(error) = decoder.receive_frame(&mut decoded_frame) {
                        match classify_receive_error(error, flushing_eof) {
                            ReceiveError::NeedInput if packet_send_blocked => {
                                return Err(VideoError::DecodeFailed(anyhow::anyhow!(
                                    "decoder returned EAGAIN from send_packet and receive_frame without progress"
                                )));
                            }
                            ReceiveError::NeedInput if eof_send_blocked => {
                                return Err(VideoError::DecodeFailed(anyhow::anyhow!(
                                    "decoder returned EAGAIN from send_eof and receive_frame without progress"
                                )));
                            }
                            ReceiveError::NeedInput if !flushing_eof => break,
                            ReceiveError::NeedInput if !eof_sent => match decoder.send_eof() {
                                Ok(()) | Err(ffmpeg::Error::Eof) => eof_sent = true,
                                Err(error) if is_again(&error) => {
                                    eof_send_blocked = true;
                                }
                                Err(error) => {
                                    return Err(VideoError::DecodeFailed(anyhow::anyhow!(
                                        "decoder requested input after packet EOF, but EOF could not be submitted: {error}"
                                    )));
                                }
                            },
                            ReceiveError::NeedInput => {
                                return Err(VideoError::DecodeFailed(anyhow::anyhow!(
                                    "decoder requested input after accepting EOF"
                                )));
                            }
                            ReceiveError::Drained => {
                                drained_eof = true;
                                break 'feed;
                            }
                            ReceiveError::Recoverable(error) => {
                                tracing::warn!("decoder skipped invalid frame data: {error}");
                                break;
                            }
                            ReceiveError::Fatal(error) => {
                                return Err(VideoError::DecodeFailed(anyhow::anyhow!(error)));
                            }
                        }
                        continue;
                    }

                    packet_send_blocked = false;
                    eof_send_blocked = false;

                    if stop_flag.load(Ordering::Relaxed) {
                        break 'outer;
                    }
                    collect_control(&control_rx, &mut pending_seek, &mut loop_video);
                    paused = pause_requested.load(Ordering::Acquire);
                    if pending_seek.is_some() {
                        // the seek handler flushes the decoder, so dropping
                        // this in-flight frame is safe.
                        break 'feed;
                    }
                    if paused {
                        let epoch = seek_epoch.load(Ordering::Acquire);
                        frame_queue.wait_while(|_| {
                            !stop_flag.load(Ordering::Acquire)
                                && seek_epoch.load(Ordering::Acquire) == epoch
                                && pause_requested.load(Ordering::Acquire)
                        });
                        if seek_epoch.load(Ordering::Acquire) != epoch {
                            break 'feed;
                        }
                        if stop_flag.load(Ordering::Relaxed) {
                            break 'outer;
                        }
                    }

                    let pts_duration = match pts_to_duration(
                        decoded_frame.timestamp(),
                        time_base,
                        nominal_interval,
                        pts_base,
                        frame_index,
                        &mut pts_origin,
                    ) {
                        Some(duration) => duration,
                        None => {
                            tracing::warn!("video frame dropped: invalid presentation timestamp");
                            continue;
                        }
                    };
                    if let Some(previous) = last_decoded_pts
                        && pts_duration > previous
                    {
                        last_decoded_interval = Some(pts_duration - previous);
                    }
                    last_decoded_pts = Some(pts_duration);
                    if !frame_due_for_upload(
                        pts_duration,
                        max_output_fps.load(Ordering::Acquire),
                        last_output_pts,
                    ) {
                        // over the fps cap: count it as dropped and move on
                        // before the expensive hw transfer / conversion.
                        frame_index = frame_index.wrapping_add(1);
                        dropped_frames.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }

                    // hw frames still live on the gpu - this tells us whether
                    // we need the download-to-system-memory step below.
                    let is_hw_frame = unsafe { !(*decoded_frame.as_ptr()).hw_frames_ctx.is_null() };

                    let src_frame = if is_hw_frame {
                        // pull the frame back to system memory. slow, but the
                        // conversion and upload are ours to do.
                        let ret = unsafe {
                            ffmpeg::ffi::av_frame_unref(sw_frame.as_mut_ptr());
                            ffmpeg::ffi::av_hwframe_transfer_data(
                                sw_frame.as_mut_ptr(),
                                decoded_frame.as_ptr(),
                                0,
                            )
                        };
                        if ret < 0 {
                            tracing::warn!("hwframe transfer failed: {ret}");
                            if record_hw_transfer_failure(&mut hw_transfer_failures) {
                                match Self::build_decoder(&stream_parameters, HwAccel::Software) {
                                    Ok((software, _, _)) => {
                                        tracing::warn!(
                                            "hardware frame transfer failed repeatedly; continuing with software decoding"
                                        );
                                        let mut software = software;
                                        if let Err(error) = Self::apply_seek(
                                            &mut ictx,
                                            &mut software,
                                            last_good_position,
                                        ) {
                                            decoder_state.store(
                                                DecoderState::Failed.code(),
                                                Ordering::Release,
                                            );
                                            return Err(error);
                                        }
                                        decoder = software;
                                        used_hw = HwAccel::Software;
                                        fallback_occurred.store(true, Ordering::Release);
                                        hw_in_use
                                            .store(HwAccel::Software.code(), Ordering::Release);
                                        decoder_state.store(
                                            DecoderState::SoftwareFallback.code(),
                                            Ordering::Release,
                                        );
                                        scaler = None;
                                        scaler_src = None;
                                        pts_base = last_good_position;
                                        last_output_pts = None;
                                        last_decoded_pts = None;
                                        last_decoded_interval = None;
                                        frame_index = 0;
                                        frame_queue.clear();
                                        hw_transfer_failures = 0;
                                    }
                                    Err(error) => {
                                        decoder_state
                                            .store(DecoderState::Failed.code(), Ordering::Release);
                                        return Err(error);
                                    }
                                }
                            }
                            continue;
                        }
                        hw_transfer_failures = 0;
                        hardware_frame_seen = true;
                        hw_in_use.store(used_hw.code(), Ordering::Release);
                        decoder_state
                            .store(frame_decoder_state(used_hw, true).code(), Ordering::Release);
                        &sw_frame
                    } else {
                        hw_in_use.store(HwAccel::Software.code(), Ordering::Release);
                        // preserve initialization fallback and remember any software
                        // frames even if hardware decoding resumes later.
                        decoder_state.store(
                            observe_software_frame(used_hw, &fallback_occurred).code(),
                            Ordering::Release,
                        );
                        &decoded_frame
                    };

                    let width = src_frame.width();
                    let height = src_frame.height();
                    // conversion failures (unexpected pixel format, hardware
                    // readback hiccup) skip the frame instead of killing the
                    // decode thread. previous behavior froze playback forever
                    // on the first hiccup.
                    let data = match convert_frame(
                        src_frame,
                        &decoded_frame,
                        &mut scaler,
                        &mut scaler_src,
                        &mut converted_frame,
                        width,
                        height,
                        max_width,
                        max_height,
                        &decoder,
                    ) {
                        Ok(data) => data,
                        Err(e) => {
                            tracing::warn!("video frame conversion skipped: {e}");
                            continue;
                        }
                    };

                    let (frame_width, frame_height) =
                        scaled_dimensions(width, height, max_width, max_height);
                    let video_frame = VideoFrame {
                        data,
                        width: frame_width,
                        height: frame_height,
                        // absolute timeline: the scheduler compares against
                        // its own monotonic clock, seam included.
                        pts: loop_offset.saturating_add(pts_duration),
                        index: frame_index,
                    };
                    last_output_pts = Some(pts_duration);
                    frame_index = frame_index.wrapping_add(1);

                    {
                        match frame_queue.push_bounded(
                            video_frame,
                            frame_capacity,
                            MAX_VIDEO_FRAME_QUEUE_BYTES,
                        ) {
                            Ok(dropped) => {
                                dropped_frames.fetch_add(dropped as u64, Ordering::Relaxed);
                                // only move the recovery point forward for
                                // frames that actually made it into the queue.
                                // in-loop pts: recovery seeks are demuxer seeks.
                                last_good_position = pts_duration;
                            }
                            Err(_) => {
                                dropped_frames.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                    }

                    // Keep the decoder close to presentation. The bounded
                    // queue replaces its oldest frame, then this wait lets
                    // the renderer consume before decoding further ahead.
                    let epoch = seek_epoch.load(Ordering::Acquire);
                    frame_queue.wait_while(|state| {
                        !stop_flag.load(Ordering::Acquire)
                            && seek_epoch.load(Ordering::Acquire) == epoch
                            && (pause_requested.load(Ordering::Acquire)
                                || state.frames.len() >= frame_capacity)
                    });
                    if seek_epoch.load(Ordering::Acquire) != epoch {
                        break 'feed;
                    }
                    if stop_flag.load(Ordering::Relaxed) {
                        break 'outer;
                    }
                }

                // otherwise the decoder needs another packet or EOF drain
                // retry: loop the feed.
            }

            if drained_eof && !paused {
                flushing_eof = false;
                eof_sent = false;
                eof_send_blocked = false;
                if loop_video {
                    tracing::debug!("End of stream after {} frames, looping", frame_index);
                    // advance the absolute timeline by this loop's length
                    // (known container duration, or derived from decoded
                    // pts) before rewinding, so the next loop's frames line
                    // up with the scheduler's monotonic clock.
                    let effective = effective_loop_duration(
                        known_duration,
                        last_decoded_pts,
                        last_decoded_interval.unwrap_or(nominal_interval),
                    );
                    loop_offset = loop_offset.saturating_add(effective);
                    ictx.seek(0, ..)
                        .map_err(|e| VideoError::SeekFailed(Duration::ZERO, e.into()))?;
                    decoder.flush();
                    frame_index = 0;
                    pts_base = Duration::ZERO;
                    last_output_pts = None;
                    last_decoded_pts = None;
                    last_decoded_interval = None;
                } else {
                    ended = true;
                    decoder_state.store(DecoderState::Ended.code(), Ordering::Release);
                    tracing::debug!("Video ended after {} frames (non-looping)", frame_index);
                }
            }
        }

        // report what actually produced frames, not what we hoped to use. a
        // decoder that negotiated hw but only ever emitted software frames
        // counts as a software fallback.
        if hardware_frame_seen {
            Ok(used_hw)
        } else {
            if used_hw != HwAccel::Software {
                decoder_state.store(DecoderState::SoftwareFallback.code(), Ordering::Release);
            }
            Ok(HwAccel::Software)
        }
    }

    fn apply_seek(
        ictx: &mut ffmpeg::format::context::Input,
        decoder: &mut ffmpeg::codec::decoder::Video,
        ts: Duration,
    ) -> VideoResult<()> {
        let ts_micros = ffmpeg_seek_timestamp(ts)?;
        match ictx.seek(ts_micros, ..) {
            Ok(()) => {
                decoder.flush();
                // a flush alone isn't enough: frames decoded before the seek
                // can still come out, so drain them into the void.
                let mut drain = ffmpeg::frame::Video::empty();
                while decoder.receive_frame(&mut drain).is_ok() {}
                tracing::info!("Seeked to {:?}", ts);
                Ok(())
            }
            Err(e) => {
                tracing::warn!("Seek to {:?} failed: {}", ts, e);
                Err(VideoError::SeekFailed(ts, anyhow::anyhow!(e)))
            }
        }
    }

    /// pops the oldest prepared frame. none when the queue is empty or its
    /// lock is poisoned (which means the decode thread is gone anyway).
    pub fn next_frame(&self) -> Option<VideoFrame> {
        self.frame_queue.pop_front()
    }

    pub(crate) fn wait_for_frame(&self, timeout: Duration) -> bool {
        self.frame_queue.wait_for_frame(timeout)
    }

    pub fn metadata(&self) -> &VideoMetadata {
        &self.metadata
    }

    pub fn decoder_info(&self) -> DecoderInfo {
        let hw_accel = self.hw_accel_in_use();
        DecoderInfo {
            codec_name: self.metadata.codec.clone(),
            hardware_accel: if hw_accel != HwAccel::Software {
                Some(hw_accel.name().to_string())
            } else {
                None
            },
            pixel_format: "NV12/RGBA".to_string(),
            dropped_frames: self.dropped_frames(),
            state: self.decoder_state(),
        }
    }

    pub fn hw_accel_in_use(&self) -> HwAccel {
        // these numbers are HwAccel::code(); anything else (including "never
        // set") reads as software.
        match self.hw_in_use.load(Ordering::Acquire) {
            2 => HwAccel::Vaapi,
            3 => HwAccel::Nvdec,
            4 => HwAccel::VideoToolbox,
            _ => HwAccel::Software,
        }
    }

    pub fn pause(&self) {
        // the queue notification wakes the decoder so it can park promptly.
        self.pause_requested.store(true, Ordering::Release);
        self.frame_queue.notify();
    }

    pub fn resume(&self) {
        self.pause_requested.store(false, Ordering::Release);
        self.frame_queue.notify();
    }

    /// changes loop behaviour on the decode thread without reopening the
    /// file. takes effect at the next EOF (or immediately for a parked
    /// ended stream looping back around is still required — see
    /// `seek(Duration::ZERO)` to restart an ended non-looping stream).
    pub fn set_loop_video(&self, enabled: bool) {
        let _ = self.control_tx.send(DecoderControl::SetLoopVideo(enabled));
    }

    pub fn seek(&self, timestamp: Duration) -> VideoResult<()> {
        let epoch = self.seek_epoch.fetch_add(1, Ordering::AcqRel) + 1;
        let (ack_tx, ack_rx) = std::sync::mpsc::channel();
        self.control_tx
            .send(DecoderControl::Seek((timestamp, epoch, ack_tx)))
            .map_err(|_| VideoError::ChannelDisconnected)?;
        self.frame_queue.notify();
        wait_for_seek_ack(ack_rx, timestamp, epoch, &self.seek_epoch, SEEK_ACK_TIMEOUT)
    }

    /// throws away everything queued. used right after a seek, when the
    /// queued frames belong to the old position.
    pub fn drain(&mut self) {
        self.frame_queue.clear();
    }

    pub(crate) fn frame_queue_handle(&self) -> Arc<VideoFrameQueue> {
        self.frame_queue.clone()
    }

    pub fn dropped_frames(&self) -> u64 {
        self.dropped_frames.load(Ordering::Relaxed)
    }

    pub fn decoder_state(&self) -> DecoderState {
        DecoderState::from_code(self.decoder_state.load(Ordering::Acquire))
    }

    /// Whether this decoder has ever fallen back, including before recovery.
    pub fn fallback_occurred(&self) -> bool {
        self.fallback_occurred.load(Ordering::Acquire)
    }

    pub fn is_video_file<P: AsRef<Path>>(path: P) -> bool {
        // extension sniffing only - the real answer comes from ffmpeg when
        // the file actually gets opened.
        path.as_ref()
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|ext| {
                matches!(
                    ext.to_lowercase().as_str(),
                    "mp4" | "webm" | "mkv" | "mov" | "avi" | "m4v"
                )
            })
    }
}


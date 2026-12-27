/// RAII owner for an `AVBufferRef` hardware device context. dropping it
/// unrefs the context; `into_raw` transfers ownership to the codec context
/// (which unrefs it when freed) without unref'ing here. this closes the
/// leak where an early failure between device creation and codec-context
/// assignment dropped the raw pointer on the floor.
struct HwDeviceCtx(*mut ffmpeg::ffi::AVBufferRef);

impl HwDeviceCtx {
    fn into_raw(self) -> *mut ffmpeg::ffi::AVBufferRef {
        let ptr = self.0;
        std::mem::forget(self);
        ptr
    }
}

impl Drop for HwDeviceCtx {
    fn drop(&mut self) {
        // SAFETY: `self.0` is either null or a valid ffmpeg buffer ref owned
        // solely by this guard; av_buffer_unref handles both and nulls it.
        unsafe {
            ffmpeg::ffi::av_buffer_unref(&mut self.0);
        }
    }
}

/// find a decoder for this codec that advertises support for the requested
/// hardware device context. ffmpeg's default decoder can be a software-only
/// implementation (for example libdav1d), even when a hardware decoder for
/// the same codec is available.
fn hardware_decoder(id: ffmpeg::codec::Id, hw_accel: HwAccel) -> Option<ffmpeg::Codec> {
    let device_type = match hw_accel {
        HwAccel::Nvdec => ffmpeg::ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_CUDA,
        HwAccel::Vaapi => ffmpeg::ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI,
        HwAccel::VideoToolbox => ffmpeg::ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_VIDEOTOOLBOX,
        HwAccel::Auto | HwAccel::Software => return None,
    };

    // SAFETY: ffmpeg owns the codec registry and returned codec/config pointers;
    // they remain valid for the process lifetime. the iterator is local.
    unsafe {
        let mut iterator = std::ptr::null_mut();
        loop {
            let codec = ffmpeg::ffi::av_codec_iterate(&mut iterator);
            if codec.is_null() {
                return None;
            }
            if ffmpeg::ffi::av_codec_is_decoder(codec) == 0 || (*codec).id != id.into() {
                continue;
            }

            let mut index = 0;
            // walk this codec's hw configs looking for one that supports our
            // device type *and* the hw_device_ctx method (some only do
            // hw_frames_ctx, which we don't set up).
            loop {
                let config = ffmpeg::ffi::avcodec_get_hw_config(codec, index);
                if config.is_null() {
                    break;
                }
                if (*config).device_type == device_type
                    && (*config).methods
                        & ffmpeg::ffi::AV_CODEC_HW_CONFIG_METHOD_HW_DEVICE_CTX as i32
                        != 0
                {
                    return Some(ffmpeg::Codec::wrap(codec));
                }
                index += 1;
            }
        }
    }
}

fn validate_video_dimensions(width: u32, height: u32) -> VideoResult<()> {
    // two stages: absurd on its face, then an allocation estimate (4 bytes
    // per pixel) so ffmpeg never gets asked to allocate a bomb.
    if width > MAX_VIDEO_DIMENSION || height > MAX_VIDEO_DIMENSION {
        return Err(VideoError::UnsupportedFormat(format!(
            "video dimensions {width}x{height} exceed the {MAX_VIDEO_DIMENSION}x{MAX_VIDEO_DIMENSION} safety limit"
        )));
    }
    let pixels = u64::from(width)
        .checked_mul(u64::from(height))
        .ok_or_else(|| VideoError::UnsupportedFormat("video dimensions overflow".to_string()))?;
    let estimated_bytes = pixels
        .checked_mul(4)
        .ok_or_else(|| VideoError::UnsupportedFormat("video frame size overflow".to_string()))?;
    if estimated_bytes > MAX_DECODED_FRAME_BYTES {
        return Err(VideoError::UnsupportedFormat(format!(
            "decoded video frame {width}x{height} requires approximately {:.1} MiB, exceeding the {:.0} MiB safety limit",
            estimated_bytes as f64 / (1024.0 * 1024.0),
            MAX_DECODED_FRAME_BYTES as f64 / (1024.0 * 1024.0)
        )));
    }
    Ok(())
}

/// select the hardware pixel format advertised by ffmpeg for the attached
/// device. merely attaching `hw_device_ctx` does not make a decoder produce
/// hardware frames; ffmpeg calls this callback during codec negotiation.
unsafe extern "C" fn select_hw_pixel_format(
    context: *mut ffmpeg::ffi::AVCodecContext,
    formats: *const ffmpeg::ffi::AVPixelFormat,
) -> ffmpeg::ffi::AVPixelFormat {
    if context.is_null() || formats.is_null() {
        return ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_NONE;
    }

    let device_type = unsafe {
        (*context).hw_device_ctx.as_ref().and_then(|device| {
            (!device.data.is_null())
                .then(|| (*(device.data as *const ffmpeg::ffi::AVHWDeviceContext)).type_)
        })
    };
    choose_hw_pixel_format(device_type, formats)
}

fn choose_hw_pixel_format(
    device_type: Option<ffmpeg::ffi::AVHWDeviceType>,
    formats: *const ffmpeg::ffi::AVPixelFormat,
) -> ffmpeg::ffi::AVPixelFormat {
    // which hw format our device can actually produce.
    let preferred = match device_type {
        Some(ffmpeg::ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_CUDA) => {
            ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_CUDA
        }
        Some(ffmpeg::ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI) => {
            ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_VAAPI
        }
        Some(ffmpeg::ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_VIDEOTOOLBOX) => {
            ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_VIDEOTOOLBOX
        }
        _ => ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_NONE,
    };

    if preferred != ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_NONE {
        // the list is NUL-terminated ("none" as sentinel), not length-prefixed.
        let mut current = formats;
        loop {
            let format = unsafe { *current };
            if format == ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_NONE {
                break;
            }
            if format == preferred {
                return format;
            }
            current = unsafe { current.add(1) };
        }
    }

    ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_NONE
}

fn ensure_ffmpeg_init() -> VideoResult<()> {
    use std::sync::OnceLock;
    // ffmpeg init is global, so once per process is enough; the Result is
    // cached so a failure doesn't get retried forever.
    static INIT: OnceLock<Result<(), String>> = OnceLock::new();
    let result = INIT.get_or_init(|| {
        ffmpeg::init().map_err(|e| format!("FFmpeg init: {e}"))?;
        // metadata extraction opens the input once on the calling thread so
        // a failed video never replaces active playback; the decode thread
        // then opens it a second time for the actual stream. the two opens
        // are intentional: the first validates cheaply before committing.
        Ok(())
    });
    result
        .as_ref()
        .map_err(|e| VideoError::SoftwareDecoderInit(anyhow::anyhow!(e.clone())))
        .map(|_| ())
}

/// container-reported duration in seconds, converted safely. `None` means
/// the container publishes no usable duration (stream and container both
/// silent or invalid) — callers must not fabricate one.
fn container_duration(
    stream: &ffmpeg::format::stream::Stream,
    ictx_duration: i64,
) -> Option<Duration> {
    let duration_ts = stream.duration();
    let time_base = stream.time_base();
    let seconds = if duration_ts > 0 && time_base.denominator() > 0 {
        duration_ts as f64 * time_base.numerator() as f64 / time_base.denominator() as f64
    } else {
        ictx_duration as f64 / ffmpeg::ffi::AV_TIME_BASE as f64
    };
    if seconds.is_finite() && seconds > 0.0 {
        duration_from_seconds(seconds).ok()
    } else {
        None
    }
}

/// how long one loop of this stream is, for advancing the decoder's absolute
/// loop offset at a wrap. a known container duration wins; otherwise derive
/// it from the decoded timeline: last in-loop pts plus one frame interval.
fn effective_loop_duration(
    known: Option<Duration>,
    last_in_loop_pts: Option<Duration>,
    frame_interval: Duration,
) -> Duration {
    match known {
        Some(duration) if !duration.is_zero() => duration,
        _ => last_in_loop_pts
            .unwrap_or(Duration::ZERO)
            .saturating_add(frame_interval),
    }
}

/// coalesces pending control messages: only the newest seek survives (older
/// ones are acked as superseded), loop-mode changes apply immediately.
fn collect_control(
    control_rx: &Receiver<DecoderControl>,
    pending_seek: &mut Option<SeekRequest>,
    loop_video: &mut bool,
) {
    while let Ok(control) = control_rx.try_recv() {
        match control {
            DecoderControl::Seek(request) => {
                if let Some(previous) = pending_seek.take() {
                    let _ = previous.2.send((
                        previous.1,
                        Some(VideoError::SeekFailed(
                            previous.0,
                            anyhow::anyhow!("seek superseded"),
                        )),
                    ));
                }
                *pending_seek = Some(request);
            }
            DecoderControl::SetLoopVideo(enabled) => {
                *loop_video = enabled;
            }
        }
    }
}

/// converts untrusted container timing to a `Duration` without panicking on
/// NaN, negative, infinite, or beyond-`Duration::MAX` values.
fn duration_from_seconds(seconds: f64) -> VideoResult<Duration> {
    if !seconds.is_finite() || seconds < 0.0 {
        return Err(VideoError::InvalidDuration(format!(
            "container reported {seconds} seconds"
        )));
    }
    Duration::try_from_secs_f64(seconds)
        .map_err(|_| VideoError::InvalidDuration(format!("{seconds} seconds is out of range")))
}

/// converts an untrusted presentation timestamp to a `Duration`.
///
/// container pts values are arbitrary user-controlled data: streams with edit
/// lists start before zero, and `AV_NOPTS_VALUE` can surface as an extreme
/// negative value. `Duration::from_secs_f64` panics on negative, NaN, and
/// out-of-range input - and the release profile builds with
/// `panic = "abort"`, so a malformed pts would abort the daemon. returns
/// `None` for every timestamp that cannot be represented; the decode loop
/// drops the frame and keeps playing.
fn pts_to_duration(
    timestamp: Option<i64>,
    time_base: ffmpeg::Rational,
    nominal_interval: Duration,
    fallback_base: Duration,
    frame_index: u64,
    pts_origin: &mut Option<f64>,
) -> Option<Duration> {
    let pts = match timestamp {
        Some(pts) => pts,
        None => {
            // missing pts: derive the position from the stream's nominal frame
            // interval, then rebase it at the most recent seek/loop boundary.
            let offset =
                Duration::try_from_secs_f64(frame_index as f64 * nominal_interval.as_secs_f64())
                    .ok()?;
            return Some(fallback_base.saturating_add(offset));
        }
    };
    if time_base.numerator() <= 0 || time_base.denominator() <= 0 {
        return None;
    }
    let seconds = pts as f64 * time_base.numerator() as f64 / time_base.denominator() as f64;
    if !seconds.is_finite() {
        return None;
    }
    // some valid containers use an edit list or codec delay that makes the
    // first pts negative. normalize the stream against its first timestamp
    // instead of dropping those frames and appearing frozen at startup.
    let origin = *pts_origin.get_or_insert(seconds);
    let normalized = seconds - origin;
    if !normalized.is_finite() || normalized < 0.0 {
        return None;
    }
    // frames that decode but cannot schedule anywhere (u64::MAX ms and
    // beyond) are dropped; every reasonable container publishes times far
    // below this. ten years, for the record.
    let deadline = Duration::from_secs(24 * 3600 * 3650);
    Duration::try_from_secs_f64(normalized)
        .ok()
        .filter(|duration| *duration <= deadline)
}

/// fps cap for the expensive part of the pipeline. no cap (0) passes
/// everything; otherwise a frame is due once a full interval has passed since
/// the last one we let through.
fn frame_due_for_upload(pts: Duration, max_fps: u32, last_pts: Option<Duration>) -> bool {
    if max_fps == 0 {
        return true;
    }
    let interval = Duration::from_secs_f64(1.0 / f64::from(max_fps));
    last_pts.is_none_or(|last| pts.saturating_sub(last) >= interval)
}

// decoder state helpers. "fallback" is a sticky bit: once we've decoded a
// software frame from a hardware-negotiated decoder, that counts even if
// hardware frames resume afterwards (that's what the fallback tests pin).
const fn software_decoder_state(hardware_attempted: bool) -> DecoderState {
    if hardware_attempted {
        DecoderState::SoftwareFallback
    } else {
        DecoderState::SoftwareActive
    }
}

const fn frame_decoder_state(selected_backend: HwAccel, hardware_frame: bool) -> DecoderState {
    if hardware_frame {
        DecoderState::HardwareActive
    } else if matches!(selected_backend, HwAccel::Software) {
        DecoderState::SoftwareActive
    } else {
        DecoderState::SoftwareFallback
    }
}

fn observe_software_frame(selected_backend: HwAccel, fallback: &AtomicBool) -> DecoderState {
    if selected_backend != HwAccel::Software {
        fallback.store(true, Ordering::Release);
    }
    software_decoder_state(fallback.load(Ordering::Acquire))
}

/// true when any `/sys/class/drm/card*` sibling reports nvidia vendor 0x10de.
fn nvidia_gpu_present() -> bool {
    any_nvidia_card(std::path::Path::new("/sys/class/drm"))
}

fn any_nvidia_card(root: &std::path::Path) -> bool {
    let Ok(entries) = std::fs::read_dir(root) else {
        return false;
    };
    entries.filter_map(|e| e.ok()).any(|entry| {
        let name = entry.file_name().to_string_lossy().into_owned();
        // skip renderD* and friends - the vendor file lives under card*
        // entries only.
        if !name.starts_with("card") {
            return false;
        }
        std::fs::read_to_string(entry.path().join("device/vendor"))
            .is_ok_and(|vendor| vendor.trim().eq_ignore_ascii_case("0x10de"))
    })
}

/// true when a usable drm render node exists (`/dev/dri/renderD*`).
fn vaapi_available() -> bool {
    any_render_node(std::path::Path::new("/dev/dri"))
}

fn any_render_node(root: &std::path::Path) -> bool {
    let Ok(entries) = std::fs::read_dir(root) else {
        return false;
    };
    entries
        .filter_map(|e| e.ok())
        .any(|entry| entry.file_name().to_string_lossy().starts_with("renderD"))
}

/// va-api render-node candidates in probe order. enumerates
/// `/dev/dri/renderD*` so hybrid/multi-gpu systems try every node instead
/// of assuming renderD128; falls back to renderD128 when enumeration fails.
fn vaapi_device_candidates() -> Vec<CString> {
    let mut candidates = Vec::new();
    if let Ok(entries) = std::fs::read_dir("/dev/dri") {
        let mut nodes: Vec<String> = entries
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with("renderD"))
            .collect();
        nodes.sort();
        for node in nodes {
            let path = format!("/dev/dri/{node}");
            if let Ok(c) = CString::new(path) {
                candidates.push(c);
            }
        }
    }
    if candidates.is_empty()
        && let Ok(fallback) = CString::new("/dev/dri/renderD128")
    {
        candidates.push(fallback);
    }
    candidates
}

/// copies a strided plane into a tightly packed one. ffmpeg pads rows to a
/// stride, and that padding is garbage we don't want to upload (or count
/// toward the frame byte budget). every length is checked, since the source
/// buffer comes from a decoder we only half trust.
fn copy_packed_rows(
    source: &[u8],
    stride: usize,
    row_bytes: usize,
    height: usize,
) -> VideoResult<Vec<u8>> {
    let invalid = |message: String| VideoError::FormatConversionFailed(anyhow::anyhow!(message));
    if height == 0 {
        return Err(invalid("frame has zero height".to_string()));
    }
    if stride < row_bytes {
        return Err(invalid(format!(
            "frame stride {stride} is smaller than row width {row_bytes}"
        )));
    }
    let needed = stride
        .checked_mul(height)
        .ok_or_else(|| invalid("frame stride overflow".to_string()))?;
    if source.len() < needed {
        return Err(invalid(format!(
            "frame buffer {} is smaller than required {needed}",
            source.len()
        )));
    }
    let capacity = row_bytes
        .checked_mul(height)
        .ok_or_else(|| invalid("frame size overflow".to_string()))?;
    let mut packed = Vec::with_capacity(capacity);
    for row in source.chunks(stride).take(height) {
        packed.extend_from_slice(&row[..row_bytes]);
    }
    Ok(packed)
}

/// converts decoded frames to NV12, avoiding a full-resolution cpu RGB
/// conversion and reducing queued/uploaded frame bytes versus RGBA. the gpu
/// does the actual YUV -> RGB in `nv12_to_rgb.wgsl`.
fn scaler_needs_rebuild(
    current: Option<(ffmpeg::format::Pixel, u32, u32, u32, u32)>,
    src_format: ffmpeg::format::Pixel,
    width: u32,
    height: u32,
    dest_width: u32,
    dest_height: u32,
) -> bool {
    current != Some((src_format, width, height, dest_width, dest_height))
}

/// fit `width`x`height` inside `max_width`x`max_height` preserving aspect,
/// never upscaling. a zero max means "no limit". results are rounded down
/// to even dimensions (NV12 subsampling) with a floor of 2.
pub(crate) fn scaled_dimensions(
    width: u32,
    height: u32,
    max_width: u32,
    max_height: u32,
) -> (u32, u32) {
    if max_width == 0 || max_height == 0 || (width <= max_width && height <= max_height) {
        return (width, height);
    }
    let scale = (max_width as f64 / width as f64).min(max_height as f64 / height as f64);
    let even_down = |v: f64| -> u32 { ((v as u32) & !1).max(2) };
    (
        even_down(width as f64 * scale),
        even_down(height as f64 * scale),
    )
}

#[allow(clippy::too_many_arguments)]
fn convert_frame(
    src_frame: &ffmpeg::frame::Video,
    decoded_frame: &ffmpeg::frame::Video,
    scaler: &mut Option<ffmpeg::software::scaling::Context>,
    scaler_src: &mut Option<(ffmpeg::format::Pixel, u32, u32, u32, u32)>,
    converted_frame: &mut ffmpeg::frame::Video,
    width: u32,
    height: u32,
    max_width: u32,
    max_height: u32,
    decoder: &ffmpeg::codec::decoder::Video,
) -> VideoResult<VideoFrameData> {
    // decoder-side downscale to the target output: a 4k frame headed for a
    // 1080p surface stays 4k through decode, but queue/upload/texture memory
    // is the 1080p size. never upscales; aspect is preserved.
    let (dest_width, dest_height) = scaled_dimensions(width, height, max_width, max_height);
    if src_frame.format() == ffmpeg::format::Pixel::NV12
        && dest_width == width
        && dest_height == height
    {
        // already NV12 (the usual result of a hw download): just copy planes.
        let color_space = match decoded_frame.color_space() {
            ffmpeg::color::Space::Unspecified => decoder.color_space(),
            value => value,
        };
        let color_range = match decoded_frame.color_range() {
            ffmpeg::color::Range::Unspecified => decoder.color_range(),
            value => value,
        };
        let color = select_yuv_color(color_space, color_range, width, height);
        let (y_plane, uv_plane) = copy_nv12_planes(src_frame)?;
        Ok(VideoFrameData::Nv12 {
            y_plane,
            uv_plane,
            color,
        })
    } else {
        let src_format = src_frame.format();
        // rebuild the scaler when the source format *or size* changes - it's
        // not cheap to construct, but reusing a scaler built for other
        // dimensions fails every conversion after a mid-stream resize.
        if scaler_needs_rebuild(*scaler_src, src_format, width, height, dest_width, dest_height) {
            *scaler = Some(
                ffmpeg::software::scaling::context::Context::get(
                    src_format,
                    width,
                    height,
                    ffmpeg::format::Pixel::NV12,
                    dest_width,
                    dest_height,
                    ffmpeg::software::scaling::Flags::FAST_BILINEAR,
                )
                .map_err(|e| VideoError::FormatConversionFailed(e.into()))?,
            );
            *scaler_src = Some((src_format, width, height, dest_width, dest_height));
            // the destination frame still carries the previous size/format;
            // swscale rejects it with "Output changed" until it reallocates.
            *converted_frame = ffmpeg::frame::Video::empty();
        }

        scaler
            .as_mut()
            .ok_or_else(|| {
                VideoError::FormatConversionFailed(anyhow::anyhow!(
                    "scaler not initialized after rebuild"
                ))
            })?
            .run(src_frame, converted_frame)
            .map_err(|e| VideoError::FormatConversionFailed(e.into()))?;
        let color_space = match decoded_frame.color_space() {
            ffmpeg::color::Space::Unspecified => decoder.color_space(),
            value => value,
        };
        let color_range = match decoded_frame.color_range() {
            ffmpeg::color::Range::Unspecified => decoder.color_range(),
            value => value,
        };
        let color = select_yuv_color(color_space, color_range, width, height);
        let (y_plane, uv_plane) = copy_nv12_planes(converted_frame)?;
        Ok(VideoFrameData::Nv12 {
            y_plane,
            uv_plane,
            color,
        })
    }
}

/// nv12 is a full-res y plane plus a half-res interleaved uv plane (one uv
/// pair per 2x2 block of pixels).
fn copy_nv12_planes(frame: &ffmpeg::frame::Video) -> VideoResult<(Vec<u8>, Vec<u8>)> {
    copy_nv12_data(
        frame.data(0),
        frame.stride(0),
        frame.data(1),
        frame.stride(1),
        frame.width() as usize,
        frame.height() as usize,
    )
}

fn copy_nv12_data(
    y_source: &[u8],
    y_stride: usize,
    uv_source: &[u8],
    uv_stride: usize,
    width: usize,
    height: usize,
) -> VideoResult<(Vec<u8>, Vec<u8>)> {
    if width == 0 || height == 0 {
        return Err(VideoError::FormatConversionFailed(anyhow::anyhow!(
            "NV12 frame is empty"
        )));
    }
    let chroma_width = width.div_ceil(2);
    let chroma_height = height.div_ceil(2);
    let uv_row = chroma_width.checked_mul(2).ok_or_else(|| {
        VideoError::FormatConversionFailed(anyhow::anyhow!("NV12 chroma row overflow"))
    })?;
    Ok((
        copy_packed_rows(y_source, y_stride, width, height)?,
        copy_packed_rows(uv_source, uv_stride, uv_row, chroma_height)?,
    ))
}

fn select_yuv_color(
    space: ffmpeg::color::Space,
    range: ffmpeg::color::Range,
    width: u32,
    height: u32,
) -> YuvColorInfo {
    // the container's tag wins. when it's unspecified, guess from resolution:
    // anything hd-ish is bt709, the rest is bt601 (the sdtv default).
    let matrix = match space {
        ffmpeg::color::Space::BT470BG | ffmpeg::color::Space::SMPTE170M => YuvMatrix::Bt601,
        ffmpeg::color::Space::BT709 => YuvMatrix::Bt709,
        ffmpeg::color::Space::BT2020NCL => YuvMatrix::Bt2020,
        _ if width >= 1280 || height > 576 => YuvMatrix::Bt709,
        _ => YuvMatrix::Bt601,
    };
    let range = match range {
        ffmpeg::color::Range::JPEG => YuvRange::Full,
        ffmpeg::color::Range::MPEG | ffmpeg::color::Range::Unspecified => YuvRange::Limited,
    };
    YuvColorInfo { matrix, range }
}

impl Drop for VideoDecoder {
    fn drop(&mut self) {
        // signal, then join: the thread must be gone before the shared state
        // it writes into is dropped.
        self.stop_flag.store(true, Ordering::Relaxed);
        self.frame_queue.notify();
        let _ = self.control_tx.send(DecoderControl::SetLoopVideo(false));
        if let Some(thread) = self.decode_thread.take() {
            join_decoder_thread(thread, Duration::from_secs(2));
        }
    }
}

fn join_decoder_thread(thread: thread::JoinHandle<()>, timeout: Duration) {
    let deadline = std::time::Instant::now() + timeout;
    while !thread.is_finished() && std::time::Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }

    if thread.is_finished() {
        if thread.join().is_err() {
            tracing::warn!("video decoder thread panicked during shutdown");
        }
    } else {
        tracing::warn!("video decoder did not stop within {timeout:?}; detaching it");
    }
}

fn wait_for_ended_control(
    control_rx: &Receiver<DecoderControl>,
    pending_seek: &mut Option<SeekRequest>,
    loop_video: &mut bool,
) -> bool {
    match control_rx.recv() {
        Ok(DecoderControl::Seek(request)) => *pending_seek = Some(request),
        Ok(DecoderControl::SetLoopVideo(enabled)) => *loop_video = enabled,
        Err(_) => return false,
    }
    true
}

#[cfg(test)]
mod tests;

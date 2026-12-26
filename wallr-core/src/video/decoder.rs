//! the decode half of video playback: opens a file with ffmpeg, negotiates a
//! hardware decoder (vaapi/nvdec/videotoolbox) with software fallback, and
//! feeds a bounded queue of prepared frames to the render thread.

use crate::video::error::{VideoError, VideoResult};
use crossbeam_channel::{Receiver, Sender};
use ffmpeg_next as ffmpeg;
use std::collections::VecDeque;
use std::ffi::{CString, c_char};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

// sanity limits for untrusted containers: 16k on a side and 128 MiB for one
// decoded frame. everything past that is a decompression bomb, not a wallpaper.
const MAX_VIDEO_DIMENSION: u32 = 16_384;
const MAX_DECODED_FRAME_BYTES: u64 = 128 * 1024 * 1024;

/// which decoder backend to try. the variants line up with the ffmpeg
/// hwdevice types of the same name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HwAccel {
    /// try all hardware backends in priority order, then software
    Auto,
    /// linux, via the drm render nodes
    Vaapi,
    /// nvidia, via cuda
    Nvdec,
    /// macos
    VideoToolbox,
    Software,
}

/// what the decoder is doing right now, stored as a `u8` in an atomic (see
/// `code`/`from_code`). the names are for diagnostics output only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecoderState {
    Initializing,
    HardwareNegotiating,
    HardwareActive,
    SoftwareActive,
    SoftwareFallback,
    Failed,
    /// non-looping stream reached EOF and every delayed frame was drained.
    Ended,
}

impl DecoderState {
    // the state crosses thread boundaries as a u8, so these two are a wire
    // format: change one and you must change the other.
    const fn code(self) -> u8 {
        match self {
            Self::Initializing => 0,
            Self::HardwareNegotiating => 1,
            Self::HardwareActive => 2,
            Self::SoftwareActive => 3,
            Self::SoftwareFallback => 4,
            Self::Failed => 5,
            Self::Ended => 6,
        }
    }

    const fn from_code(code: u8) -> Self {
        match code {
            1 => Self::HardwareNegotiating,
            2 => Self::HardwareActive,
            3 => Self::SoftwareActive,
            4 => Self::SoftwareFallback,
            5 => Self::Failed,
            6 => Self::Ended,
            _ => Self::Initializing,
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::Initializing => "initializing",
            Self::HardwareNegotiating => "hardware negotiation",
            Self::HardwareActive => "hardware active",
            Self::SoftwareActive => "software active",
            Self::SoftwareFallback => "software fallback",
            Self::Failed => "failed",
            Self::Ended => "ended",
        }
    }
}

/// minimum frames a decode probe must produce before it counts as usable.
pub const PROBE_MIN_FRAMES: u64 = 30;

#[derive(Debug)]
enum ReceiveError {
    NeedInput,
    Drained,
    Recoverable(ffmpeg::Error),
    Fatal(ffmpeg::Error),
}

fn classify_receive_error(error: ffmpeg::Error, flushing_eof: bool) -> ReceiveError {
    match error {
        ffmpeg::Error::Other { errno } if errno == ffmpeg::error::EAGAIN => ReceiveError::NeedInput,
        ffmpeg::Error::Eof if flushing_eof => ReceiveError::Drained,
        error @ ffmpeg::Error::InvalidData => ReceiveError::Recoverable(error),
        error => ReceiveError::Fatal(error),
    }
}

fn is_again(error: &ffmpeg::Error) -> bool {
    matches!(error, ffmpeg::Error::Other { errno } if *errno == ffmpeg::error::EAGAIN)
}

/// whether a decode probe run should be reported as successful.
///
/// a run passes only when it produced more than [`PROBE_MIN_FRAMES`] frames
/// *and* the decoder never reported failure. checking the frame count alone
/// would let a decoder that failed after decoding part of the stream pass.
pub const fn probe_succeeded(frames: u64, state: DecoderState) -> bool {
    frames > PROBE_MIN_FRAMES && !matches!(state, DecoderState::Failed)
}

impl HwAccel {
    pub fn name(&self) -> &'static str {
        match self {
            HwAccel::Auto => "Auto",
            HwAccel::Vaapi => "VAAPI",
            HwAccel::Nvdec => "NVDEC",
            HwAccel::VideoToolbox => "VideoToolbox",
            HwAccel::Software => "Software",
        }
    }

    const fn code(self) -> u8 {
        match self {
            HwAccel::Auto => 0,
            HwAccel::Software => 1,
            HwAccel::Vaapi => 2,
            HwAccel::Nvdec => 3,
            HwAccel::VideoToolbox => 4,
        }
    }

    pub fn from_config(value: &str) -> HwAccel {
        // unknown values quietly mean auto - a typo in config.yaml shouldn't
        // stop the wallpaper.
        match value.trim().to_ascii_lowercase().as_str() {
            "vaapi" => HwAccel::Vaapi,
            "nvdec" | "nvidia" | "cuda" => HwAccel::Nvdec,
            "software" | "none" | "off" => HwAccel::Software,
            _ => HwAccel::Auto,
        }
    }

    /// hardware backends in priority order for auto-detection, matched to
    /// the gpu actually present. probing nvdec on an amd or igpu machine
    /// makes ffmpeg attempt to load `libcuda.so.1` first, fail, and print a
    /// scary cuda warning before ever reaching vaapi; only nvidia hardware
    /// should ever touch the nvdec path.
    #[cfg(target_os = "linux")]
    fn auto_hardware_order() -> Vec<HwAccel> {
        let mut order = Vec::new();
        if nvidia_gpu_present() {
            order.push(HwAccel::Nvdec);
        }
        if vaapi_available() {
            order.push(HwAccel::Vaapi);
        }
        order
    }
}

/// everything we got out of the container header before decoding a single
/// frame. `total_frames` is an estimate (duration * fps), not a real count.
#[derive(Debug, Clone)]
pub struct VideoMetadata {
    pub width: u32,
    pub height: u32,
    /// container-reported duration, or `None` when the container does not
    /// publish one (unknown-duration streams loop by derived PTS instead).
    pub duration: Option<Duration>,
    pub fps: f64,
    pub codec: String,
    pub format: String,
    pub total_frames: u64,
}

/// a decoded frame: either already-converted RGBA, or raw NV12 planes plus
/// the color tags the gpu conversion shader needs.
#[derive(Debug)]
pub enum VideoFrameData {
    Rgba(Vec<u8>),
    Nv12 {
        y_plane: Vec<u8>,
        uv_plane: Vec<u8>,
        color: YuvColorInfo,
    },
}

impl VideoFrameData {
    pub fn len(&self) -> usize {
        match self {
            Self::Rgba(data) => data.len(),
            Self::Nv12 {
                y_plane, uv_plane, ..
            } => y_plane.len() + uv_plane.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// color matrix + range as tagged in the bitstream. get these wrong and the
/// wallpaper looks washed out (or very contrasty) instead of broken.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct YuvColorInfo {
    pub matrix: YuvMatrix,
    pub range: YuvRange,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum YuvMatrix {
    Bt601,
    Bt709,
    Bt2020,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum YuvRange {
    Limited,
    Full,
}

/// one decoded frame plus its timing, ready to hand to the scheduler.
#[derive(Debug)]
pub struct VideoFrame {
    pub data: VideoFrameData,
    pub width: u32,
    pub height: u32,
    pub pts: Duration,
    pub index: u64,
}

/// snapshot of decoder status for the `info` command.
#[derive(Debug, Clone)]
pub struct DecoderInfo {
    pub codec_name: String,
    pub hardware_accel: Option<String>,
    pub pixel_format: String,
    pub dropped_frames: u64,
    pub state: DecoderState,
}

// seeks run on the decode thread, so the caller sends a request down the
// control channel and blocks on the ack. the epoch makes a stale ack (from a
// superseded seek) detectable instead of silently accepted.
type SeekAck = (u64, Option<VideoError>);
type SeekRequest = (Duration, u64, std::sync::mpsc::Sender<SeekAck>);

fn wait_for_seek_ack(
    receiver: std::sync::mpsc::Receiver<SeekAck>,
    timestamp: Duration,
    epoch: u64,
    current_epoch: &AtomicU64,
    timeout: Duration,
) -> VideoResult<()> {
    match receiver.recv_timeout(timeout) {
        Ok((ack_epoch, None)) if ack_epoch == epoch => Ok(()),
        Ok((ack_epoch, Some(error))) if ack_epoch == epoch => Err(error),
        Ok(_) => Err(VideoError::SeekFailed(
            timestamp,
            anyhow::anyhow!("stale seek acknowledgement"),
        )),
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            Err(VideoError::ChannelDisconnected)
        }
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            let _ = current_epoch.compare_exchange(
                epoch,
                epoch.wrapping_add(1),
                Ordering::AcqRel,
                Ordering::Acquire,
            );
            Err(VideoError::SeekTimeout(timestamp))
        }
    }
}

enum DecoderControl {
    Seek(SeekRequest),
    SetLoopVideo(bool),
}

pub(crate) struct VideoFrameQueue {
    state: Mutex<FrameQueueState>,
    ready: Condvar,
    pause_requested: Arc<AtomicBool>,
    stop_requested: Arc<AtomicBool>,
}

struct FrameQueueState {
    frames: VecDeque<VideoFrame>,
    revision: u64,
}

impl VideoFrameQueue {
    fn new(
        capacity: usize,
        pause_requested: Arc<AtomicBool>,
        stop_requested: Arc<AtomicBool>,
    ) -> Self {
        Self {
            state: Mutex::new(FrameQueueState {
                frames: VecDeque::with_capacity(capacity),
                revision: 0,
            }),
            ready: Condvar::new(),
            pause_requested,
            stop_requested,
        }
    }

    pub(crate) fn wait_for_frame(&self, timeout: Duration) -> bool {
        let Ok(state) = self.state.lock() else {
            return false;
        };
        if !state.frames.is_empty() {
            return true;
        }
        let revision = state.revision;
        let Ok((state, _)) = self.ready.wait_timeout_while(state, timeout, |state| {
            state.frames.is_empty()
                && state.revision == revision
                && !self.stop_requested.load(Ordering::Acquire)
        }) else {
            return false;
        };
        !state.frames.is_empty()
    }

    fn wait_while(&self, should_wait: impl Fn(&FrameQueueState) -> bool) {
        let Ok(state) = self.state.lock() else {
            return;
        };
        let revision = state.revision;
        drop(self.ready.wait_while(state, |state| {
            state.revision == revision && should_wait(state)
        }));
    }

    pub(crate) fn wait_until_resumed(&self) {
        self.wait_while(|_| {
            self.pause_requested.load(Ordering::Acquire)
                && !self.stop_requested.load(Ordering::Acquire)
        });
    }

    fn clear(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.frames.clear();
            state.revision = state.revision.wrapping_add(1);
        }
        self.ready.notify_all();
    }

    fn pop_front(&self) -> Option<VideoFrame> {
        let mut state = self.state.lock().ok()?;
        let frame = state.frames.pop_front();
        if frame.is_some() {
            state.revision = state.revision.wrapping_add(1);
            self.ready.notify_all();
        }
        frame
    }

    fn push_bounded(
        &self,
        frame: VideoFrame,
        max_frames: usize,
        max_bytes: usize,
    ) -> VideoResult<usize> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| VideoError::ChannelDisconnected)?;
        let result = push_bounded_video_frame(&mut state.frames, frame, max_frames, max_bytes);
        if result.is_ok() {
            state.revision = state.revision.wrapping_add(1);
            self.ready.notify_all();
        }
        result
    }

    fn notify(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.revision = state.revision.wrapping_add(1);
        }
        self.ready.notify_all();
    }
}

/// owns the decode thread and the shared state it talks through: atomics for
/// flags, a mutexed queue for frame bytes. dropping it stops and joins the
/// thread.
pub struct VideoDecoder {
    metadata: VideoMetadata,
    frame_queue: Arc<VideoFrameQueue>,
    dropped_frames: Arc<AtomicU64>,
    control_tx: Sender<DecoderControl>,
    stop_flag: Arc<AtomicBool>,
    pause_requested: Arc<AtomicBool>,
    seek_epoch: Arc<AtomicU64>,
    hw_in_use: Arc<AtomicU8>,
    decoder_state: Arc<AtomicU8>,
    fallback_occurred: Arc<AtomicBool>,
    max_output_fps: Arc<AtomicU32>,
    decode_thread: Option<thread::JoinHandle<()>>,
}

/// maximum total bytes retained by a decoder's frame queue. this bounds
/// memory use even when only a few very large frames are queued.
pub(crate) const MAX_VIDEO_FRAME_QUEUE_BYTES: usize = 256 * 1024 * 1024;
const SEEK_ACK_TIMEOUT: Duration = Duration::from_secs(5);
const HW_TRANSFER_FAILURE_LIMIT: u8 = 3;

fn record_hw_transfer_failure(consecutive: &mut u8) -> bool {
    *consecutive = consecutive.saturating_add(1);
    *consecutive >= HW_TRANSFER_FAILURE_LIMIT
}

pub(crate) fn queued_video_frame_bytes(queue: &std::collections::VecDeque<VideoFrame>) -> usize {
    queue
        .iter()
        .map(|frame| frame.data.len())
        // saturating: a wrap-around would make a huge queue look small and
        // slip past the byte budget.
        .fold(0usize, usize::saturating_add)
}

/// push a frame while enforcing both frame-count and byte budgets.
///
/// returns the number of older frames dropped to make room, or an error if
/// the frame itself exceeds the byte budget. oldest goes first - the newest
/// frame is the one worth showing.
pub(crate) fn push_bounded_video_frame(
    queue: &mut std::collections::VecDeque<VideoFrame>,
    frame: VideoFrame,
    max_frames: usize,
    max_bytes: usize,
) -> VideoResult<usize> {
    if max_frames == 0 || frame.data.len() > max_bytes {
        return Err(VideoError::QueueFull);
    }
    let frame_bytes = frame.data.len();
    let mut dropped = 0usize;
    while queue.len() >= max_frames
        || queued_video_frame_bytes(queue).saturating_add(frame_bytes) > max_bytes
    {
        if queue.pop_front().is_some() {
            dropped += 1;
        } else {
            break;
        }
    }
    queue.push_back(frame);
    Ok(dropped)
}

// ffmpeg seeks in AV_TIME_BASE units, which is microseconds. converting
// through u128 so a Duration::MAX request errors instead of wrapping to a
// negative (i.e. backwards) seek.
pub(crate) fn ffmpeg_seek_timestamp(timestamp: Duration) -> VideoResult<i64> {
    let micros = timestamp.as_micros();
    if micros > i64::MAX as u128 {
        return Err(VideoError::SeekFailed(
            timestamp,
            anyhow::anyhow!("seek timestamp exceeds representable FFmpeg time"),
        ));
    }
    Ok(micros as i64)
}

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
        let mut scaler_src: Option<(ffmpeg::format::Pixel, u32, u32)> = None;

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
                        &decoder,
                    ) {
                        Ok(data) => data,
                        Err(e) => {
                            tracing::warn!("video frame conversion skipped: {e}");
                            continue;
                        }
                    };

                    let video_frame = VideoFrame {
                        data,
                        width,
                        height,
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
    fallback_base: Duration,
    frame_index: u64,
    pts_origin: &mut Option<f64>,
) -> Option<Duration> {
    let pts = match timestamp {
        Some(pts) => pts,
        None => {
            // missing pts: fall back to the nominal position of this frame
            // since the last loop/seek boundary. `fallback_base` is the seek
            // target (zero after a natural loop), so synthetic pts restart
            // at each boundary instead of accumulating across loops.
            return Duration::try_from_secs_f64(frame_index as f64 / 30.0)
                .ok()
                .map(|offset| fallback_base.saturating_add(offset));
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
    current: Option<(ffmpeg::format::Pixel, u32, u32)>,
    src_format: ffmpeg::format::Pixel,
    width: u32,
    height: u32,
) -> bool {
    current != Some((src_format, width, height))
}

#[allow(clippy::too_many_arguments)]
fn convert_frame(
    src_frame: &ffmpeg::frame::Video,
    decoded_frame: &ffmpeg::frame::Video,
    scaler: &mut Option<ffmpeg::software::scaling::Context>,
    scaler_src: &mut Option<(ffmpeg::format::Pixel, u32, u32)>,
    converted_frame: &mut ffmpeg::frame::Video,
    width: u32,
    height: u32,
    decoder: &ffmpeg::codec::decoder::Video,
) -> VideoResult<VideoFrameData> {
    if src_frame.format() == ffmpeg::format::Pixel::NV12 {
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
        if scaler_needs_rebuild(*scaler_src, src_format, width, height) {
            *scaler = Some(
                ffmpeg::software::scaling::context::Context::get(
                    src_format,
                    width,
                    height,
                    ffmpeg::format::Pixel::NV12,
                    width,
                    height,
                    ffmpeg::software::scaling::Flags::FAST_BILINEAR,
                )
                .map_err(|e| VideoError::FormatConversionFailed(e.into()))?,
            );
            *scaler_src = Some((src_format, width, height));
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
mod tests {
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
}
#[test]
// note: these two live outside `mod tests` (the mod ended above). #[test]
// still collects them, but it's an odd place for them.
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

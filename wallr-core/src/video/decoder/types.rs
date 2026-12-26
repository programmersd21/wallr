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


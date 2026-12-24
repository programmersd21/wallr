//! Error types for video wallpaper operations.

use std::path::PathBuf;

pub type VideoResult<T> = Result<T, VideoError>;

/// everything the video path can fail with, roughly grouped by stage:
/// opening the file, decoding, converting/uploading frames, and playback
/// plumbing. `EndOfStream` and `QueueFull` double as control flow, not just
/// failures.
#[derive(Debug, thiserror::Error)]
pub enum VideoError {
    #[error("failed to open video file: {path}")]
    FileOpen {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("unsupported video format: {0}")]
    UnsupportedFormat(String),

    #[error("no video stream found in {0}")]
    NoVideoStream(PathBuf),

    #[error("video codec not supported: {0}")]
    UnsupportedCodec(String),

    #[error("hardware decoder initialization failed: {backend}")]
    HardwareDecoderInit {
        backend: String,
        #[source]
        source: anyhow::Error,
    },

    #[error("all hardware decoders failed, falling back to software")]
    HardwareDecoderFallback,

    #[error("software decoder initialization failed")]
    SoftwareDecoderInit(#[source] anyhow::Error),

    #[error("failed to decode video frame")]
    DecodeFailed(#[source] anyhow::Error),

    #[error("failed to convert frame format")]
    FormatConversionFailed(#[source] anyhow::Error),

    #[error("failed to upload frame to GPU texture")]
    TextureUploadFailed(#[source] anyhow::Error),

    #[error("invalid presentation timestamp")]
    InvalidPts,

    #[error("invalid video duration: {0}")]
    InvalidDuration(String),

    #[error("video duration could not be determined")]
    UnknownDuration,

    #[error("failed to seek to timestamp {0:?}")]
    SeekFailed(std::time::Duration, #[source] anyhow::Error),

    #[error("seek to timestamp {0:?} timed out")]
    SeekTimeout(std::time::Duration),

    #[error("GPU adapter not found: {0}")]
    AdapterNotFound(String),

    #[error("failed to create GPU resources")]
    GpuResourceCreation(#[source] anyhow::Error),

    #[error("video playback channel disconnected")]
    ChannelDisconnected,

    #[error("video frame queue is full")]
    QueueFull,

    #[error("end of stream reached")]
    EndOfStream,
}

impl VideoError {
    /// true when playback can keep going - a single bad frame or a full
    /// queue doesn't mean the rest of the video is broken.
    pub fn is_recoverable(&self) -> bool {
        matches!(
            self,
            VideoError::DecodeFailed(_) | VideoError::QueueFull | VideoError::InvalidPts
        )
    }

    /// true when hardware acceleration is the problem, i.e. the caller
    /// should retry with the software decoder instead of giving up.
    pub fn is_hardware_unavailable(&self) -> bool {
        matches!(
            self,
            VideoError::HardwareDecoderInit { .. } | VideoError::HardwareDecoderFallback
        )
    }
}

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


include!("decoder/types.rs");
include!("decoder/session.rs");
include!("decoder/ffmpeg.rs");

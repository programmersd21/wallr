mod image;

use ::image::{DynamicImage, GenericImageView, RgbaImage};
use image::{prepared_image_dimensions, validate_texture_dimensions, validate_texture_memory};
use wgpu::util::DeviceExt;

use crate::video::{GpuSelection, VideoFrameData, YuvColorInfo, YuvMatrix, YuvRange};

// safety caps for untrusted image data: 256 MiB for one gpu texture and
// 512 MiB for a cpu-side static decode.
const MAX_STATIC_DECODE_BYTES: u64 = 512 * 1024 * 1024;


include!("renderer/device.rs");
include!("renderer/image_prepare.rs");
include!("renderer/frame.rs");
include!("renderer/tests.rs");

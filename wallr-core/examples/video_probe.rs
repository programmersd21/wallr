//! Standalone video decode probe.
//!
//! Usage: `cargo run --release --example video_probe -- <video> [vaapi|nvdec|software]`
//!
//! Decodes the file for a few seconds and reports frame rate, timing, and the
//! backend actually used - no Wayland or GPU required.

use std::process::ExitCode;
use std::time::{Duration, Instant};
use wallr_core::video::{HwAccel, VideoDecoder, probe_succeeded};

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let path = args.next().expect("usage: video_probe <video> [backend]");
    if path == "--capabilities" {
        // no video needed, just report what this ffmpeg build supports.
        print_capabilities();
        return ExitCode::SUCCESS;
    }
    // default to software: it always works, and a wrong hw pick just muddies the numbers.
    let backend = match args.next().as_deref() {
        Some("vaapi") => HwAccel::Vaapi,
        Some("nvdec") => HwAccel::Nvdec,
        Some("software") | Some("sw") => HwAccel::Software,
        _ => HwAccel::Software,
    };

    let decoder = match VideoDecoder::new(&path, backend) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("failed to init decoder: {e}");
            return ExitCode::FAILURE;
        }
    };

    let meta = decoder.metadata().clone();
    println!(
        "file: {path}\nresolution: {}x{}\nfps: {:.2}\nduration: {:?}\ncodec: {}\ncontainer: {}",
        meta.width, meta.height, meta.fps, meta.duration, meta.codec, meta.format
    );
    println!("requested backend: {}", backend.name().to_ascii_lowercase());

    let mut count = 0u64;
    let mut dropped = 0u64;
    let start = Instant::now();
    let deadline = Duration::from_secs(5);

    // decode for at most 5 seconds or 300 frames, whichever ends first - long
    // enough to get a stable fps number, short enough to be pleasant.
    while start.elapsed() < deadline && count < 300 {
        match decoder.next_frame() {
            Some(frame) => {
                count += 1;
                // every 25th frame: enough to see pts advancing, not a wall of text.
                if count % 25 == 1 {
                    println!(
                        "  frame {count}: pts={:?} {}x{} bytes={}",
                        frame.pts,
                        frame.width,
                        frame.height,
                        frame.data.len()
                    );
                }
            }
            None => {
                // the decoder produces frames on its own thread; nothing yet
                // is not an error, just yield and try again.
                dropped += 1;
                std::thread::sleep(Duration::from_millis(2));
            }
        }
    }

    let elapsed = start.elapsed();
    let fps = count as f64 / elapsed.as_secs_f64();
    println!(
        "decoded {count} frames in {elapsed:?} ({fps:.1} fps, {} idle polls)",
        dropped
    );
    let state = decoder.decoder_state();
    println!(
        "active backend: {} (state: {}, dropped frames: {})",
        decoder.hw_accel_in_use().name().to_ascii_lowercase(),
        state.name(),
        decoder.dropped_frames()
    );
    println!("fallback occurred: {}", decoder.fallback_occurred());
    // the same pass/fail rule the daemon's probe uses: enough frames *and*
    // the decoder never reported failure.
    let passed = probe_succeeded(count, state);
    println!("result: {}", if passed { "pass" } else { "fail" });
    if passed {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn print_capabilities() {
    println!(
        "cuda: {}",
        if h264_supports_pixel_format(ffmpeg_next::ffi::AVPixelFormat::AV_PIX_FMT_CUDA) {
            "enabled"
        } else {
            "disabled"
        }
    );
    for (name, backend) in [("vaapi", "vaapi"), ("videotoolbox", "videotoolbox")] {
        let backend = std::ffi::CString::new(backend).expect("static backend name");
        let available = unsafe {
            ffmpeg_next::ffi::av_hwdevice_find_type_by_name(backend.as_ptr())
                != ffmpeg_next::ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_NONE
        };
        println!("{name}: {}", if available { "enabled" } else { "disabled" });
    }
}

fn h264_supports_pixel_format(pixel_format: ffmpeg_next::ffi::AVPixelFormat) -> bool {
    // walks h264's hw configs looking for one that can produce this pix fmt.
    unsafe {
        let codec =
            ffmpeg_next::ffi::avcodec_find_decoder(ffmpeg_next::ffi::AVCodecID::AV_CODEC_ID_H264);
        if codec.is_null() {
            return false;
        }
        let mut index = 0;
        loop {
            let config = ffmpeg_next::ffi::avcodec_get_hw_config(codec, index);
            if config.is_null() {
                return false;
            }
            if (*config).pix_fmt == pixel_format {
                return true;
            }
            index += 1;
        }
    }
}

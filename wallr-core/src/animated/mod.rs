//! animated wallpaper (gif) streaming and playback timing.
//!
//! the daemon parses the gif header blocks once to learn frame delays and
//! total duration (no pixel decode), then decodes frames on demand with the
//! fast `gif` crate. recently displayed frames are cached in memory, raw
//! when they fit the budget and zstd-compressed otherwise, up to
//! [`CACHE_BUDGET`]. larger animations stream the uncached tail on demand so
//! peak RSS stays bounded and the cache drops entirely with the wallpaper.

use std::path::Path;
use std::time::Duration;

use gif::DisposalMethod;

/// maximum bytes of decoded frame data kept in ram. frames beyond this are
/// still decoded on demand, but not cached across loop wraps.
// keep animated wallpapers bounded: 32 MiB fits roughly 4 full 1080p RGBA
// frames raw, or ~20-30 photographic GIF frames zstd-compressed. larger
// animations stream-decode the uncached tail each loop (a few fps of decode)
// instead of retaining 100+ MiB that can never be returned to the idle
// baseline after the wallpaper is replaced.
const CACHE_BUDGET: usize = 32 * 1024 * 1024;
// decode working set: canvas + scratch + one decoded frame (3x frame bytes),
// enforced in `gif_allocation_sizes`.
const MAX_GIF_WORKING_SET: usize = 512 * 1024 * 1024;
/// maximum gif file size accepted before any pixel work. a wallpaper
/// animation larger than this is almost certainly malformed or hostile, and
/// reading it whole would defeat the working-set limits below.
pub const MAX_GIF_INPUT_BYTES: usize = 256 * 1024 * 1024;
/// bound the per-frame metadata vector as well as decoded pixels.
pub const MAX_GIF_FRAMES: usize = 100_000;

/// a cached frame: raw RGBA8 or zstd-compressed RGBA8. the whole animation
/// uses one representation, chosen at decode time: raw when the full decoded
/// size fits [`CACHE_BUDGET`] (small wallpapers -> memcpy-speed loops),
/// zstd otherwise (big wallpapers compress ~30:1 and still fit).
#[derive(Clone)]
enum CachedFrame {
    Raw(Vec<u8>),
    Zstd(Vec<u8>),
}

/// streaming gif decoder over an in-memory snapshot. the snapshot is
/// reference-counted so loop restarts re-decode from ram instead of
/// re-opening and re-reading the file on every animation wrap.
struct GifReader {
    decoder: gif::Decoder<std::io::BufReader<std::io::Cursor<std::sync::Arc<[u8]>>>>,
}

/// one decoded gif frame: its rectangle within the logical screen. `rgba` is
/// the rectangle's own pixels, not the composited canvas.
struct DecodedFrame {
    left: u16,
    top: u16,
    width: u16,
    height: u16,
    dispose: DisposalMethod,
    rgba: Vec<u8>,
}

impl GifReader {
    fn open_bytes(bytes: std::sync::Arc<[u8]>) -> anyhow::Result<Self> {
        let mut options = gif::DecodeOptions::new();
        options.set_color_output(gif::ColorOutput::RGBA);
        let decoder = options.read_info(std::io::BufReader::new(std::io::Cursor::new(bytes)))?;
        Ok(Self { decoder })
    }

    /// decodes the next frame into RGBA8. returns `None` on end of stream or
    /// a truncated/corrupt tail (the caller restarts the stream).
    fn next_rgba(&mut self) -> Option<DecodedFrame> {
        match self.decoder.read_next_frame() {
            Ok(Some(frame)) => Some(DecodedFrame {
                left: frame.left,
                top: frame.top,
                width: frame.width,
                height: frame.height,
                dispose: frame.dispose,
                rgba: frame.buffer.as_ref().to_vec(),
            }),
            Ok(None) | Err(_) => None,
        }
    }
}

struct GifInfo {
    width: u32,
    height: u32,
    // one delay per image descriptor, in stream order.
    delays: Vec<Duration>,
    /// true when every frame is full-canvas with no transparency, so the
    /// decoder can skip canvas compositing entirely.
    opaque: bool,
}

pub struct AnimatedImage {
    /// in-memory snapshot of the gif file taken at `decode` time. frame
    /// streaming and loop restarts decode from this snapshot: one file read
    /// per wallpaper set instead of one per set plus one per loop wrap, and
    /// a mid-play file replacement can never tear a looping animation.
    bytes: std::sync::Arc<[u8]>,
    pub width: u32,
    pub height: u32,
    // timeline from the header scan (see scan_gif).
    delays: Vec<Duration>,
    total: Duration,
    /// per-frame cached data, `none` when not (yet) cached.
    cache: Vec<Option<CachedFrame>>,
    cache_bytes: usize,
    reader: Option<GifReader>,
    /// index of the next frame the streaming decoder will produce.
    next_index: usize,
    /// canvas for transparency compositing; also the scratch target for
    /// freshly decoded opaque frames.
    canvas: Vec<u8>,
    scratch: Vec<u8>,
    scratch_index: Option<usize>,
    /// persistent zstd context, reused across frames (creating one per call
    /// is measurably slower).
    decompressor: zstd::bulk::Decompressor<'static>,
    // saved canvas rect for frames with disposal method "previous".
    prev_save: Vec<u8>,
    // flips to false as soon as one non-opaque frame shows up; see decode_next.
    opaque: bool,
    // one representation for the whole animation, picked at decode time.
    raw_cache: bool,
}

impl AnimatedImage {
    /// parses `path`'s gif header for timing metadata without decoding any
    /// pixels. returns `Ok(None)` when the file is not a gif so callers can
    /// keep their existing static-image path.
    pub fn decode(path: &Path) -> anyhow::Result<Option<Self>> {
        // the animation pipeline is currently gif-specific. avoid reading
        // every png/jpeg/webp into a temporary buffer before the normal image
        // loader reads it again; static wallpaper switches are the hot path.
        let is_gif = path
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| extension.eq_ignore_ascii_case("gif"));
        if !is_gif {
            return Ok(None);
        }
        let metadata = std::fs::metadata(path)?;
        anyhow::ensure!(
            metadata.len() <= MAX_GIF_INPUT_BYTES as u64,
            "GIF file {} is {} bytes, exceeding the {} MiB input limit",
            path.display(),
            metadata.len(),
            MAX_GIF_INPUT_BYTES / (1024 * 1024)
        );
        let mut bytes = Vec::with_capacity(metadata.len() as usize);
        {
            // read one byte past the limit so a file that grows between
            // stat and read is caught by the re-check below.
            use std::io::Read;
            let file = std::fs::File::open(path)?;
            file.take((MAX_GIF_INPUT_BYTES + 1) as u64)
                .read_to_end(&mut bytes)?;
        }
        anyhow::ensure!(
            bytes.len() <= MAX_GIF_INPUT_BYTES,
            "GIF file {} grew beyond the {} MiB input limit while reading",
            path.display(),
            MAX_GIF_INPUT_BYTES / (1024 * 1024)
        );
        let bytes: std::sync::Arc<[u8]> = std::sync::Arc::from(bytes);
        let Some(info) = scan_gif(&bytes)? else {
            return Ok(None);
        };
        if info.delays.is_empty() {
            return Ok(None);
        }
        let total = info.delays.iter().copied().sum();
        // raw_size is what caching every frame uncompressed would cost; if
        // that fits the budget we never pay for compression.
        let (pixels, raw_size) = gif_allocation_sizes(info.width, info.height, info.delays.len())?;
        let frame_count = info.delays.len();
        let raw_cache = raw_size <= CACHE_BUDGET;
        if !raw_cache {
            tracing::debug!(
                "GIF too large for raw cache ({:.1}MB > {}MB), using zstd",
                raw_size as f64 / 1e6,
                CACHE_BUDGET / 1024 / 1024
            );
        }
        Ok(Some(Self {
            bytes: bytes.clone(),
            width: info.width,
            height: info.height,
            delays: info.delays,
            total,
            cache: vec![None; frame_count],
            cache_bytes: 0,
            reader: Some(GifReader::open_bytes(bytes)?),
            next_index: 0,
            canvas: vec![0; pixels * 4],
            scratch: vec![0; pixels * 4],
            scratch_index: None,
            decompressor: zstd::bulk::Decompressor::new()?,
            prev_save: Vec::new(),
            opaque: info.opaque,
            raw_cache,
        }))
    }

    fn restart(&mut self) {
        // rewind the streaming decoder and wipe all compositing state; the
        // snapshot bytes are still there, so this is cheap.
        self.reader = GifReader::open_bytes(self.bytes.clone()).ok();
        self.next_index = 0;
        self.canvas.fill(0);
        self.prev_save.clear();
        self.scratch_index = None;
    }

    /// decodes the next frame, compositing it onto the canvas and caching it.
    /// returns `false` at end of stream / on error.
    fn decode_next(&mut self) -> bool {
        let index = self.next_index;
        let Some(reader) = self.reader.as_mut() else {
            return false;
        };
        let Some(f) = reader.next_rgba() else {
            return false;
        };
        let (w, h) = (self.width as usize, self.height as usize);
        let fw = f.width as usize;
        let fh = f.height as usize;
        let left = f.left as usize;
        let top = f.top as usize;

        // the gif crate decodes a frame's rectangle, but the compositor and
        // canvas indexing below assume the rectangle is inside the logical
        // screen. validate before any slicing: a malformed file must fail
        // safely instead of panicking the daemon.
        let Some(right) = left.checked_add(fw) else {
            return false;
        };
        let Some(bottom) = top.checked_add(fh) else {
            return false;
        };
        if right > w || bottom > h || f.rgba.len() != fw.saturating_mul(fh).saturating_mul(4) {
            return false;
        }

        let full_canvas =
            left == 0 && top == 0 && fw == w && fh == h && f.rgba.len() == self.canvas.len();
        if self.opaque && full_canvas {
            // fast path: nothing to blend, the frame *is* the canvas.
            self.canvas.copy_from_slice(&f.rgba);
            self.remember_frame(index);
        } else {
            if self.opaque {
                // the scan advertised an opaque full-canvas stream, but the
                // decoder produced something else. fall back to compositing
                // for the rest of this animation.
                self.opaque = false;
            }
            // transparency compositing: the frame's rect is blended onto the
            // persistent canvas, then the disposal method is applied.
            if f.dispose == DisposalMethod::Previous {
                let need = fw * fh * 4;
                if self.prev_save.len() != need {
                    self.prev_save = vec![0; need];
                }
                for y in 0..fh {
                    let src = (y * w + left) * 4;
                    self.prev_save[y * fw * 4..(y + 1) * fw * 4]
                        .copy_from_slice(&self.canvas[src..src + fw * 4]);
                }
            }

            for y in 0..fh {
                let src = &f.rgba[y * fw * 4..(y + 1) * fw * 4];
                let dst = ((top + y) * w + left) * 4;
                for px in 0..fw {
                    let si = px * 4;
                    // alpha 0 means "leave what's underneath" - gif has no
                    // partial alpha, only on/off.
                    if src[si + 3] != 0 {
                        let di = dst + si;
                        self.canvas[di..di + 4].copy_from_slice(&src[si..si + 4]);
                    }
                }
            }

            // cache the fully composited frame before applying disposal,
            // which prepares the canvas for the *next* frame rather than this
            // one.
            self.remember_frame(index);

            match f.dispose {
                DisposalMethod::Background => {
                    // clear the rect to transparent before the next frame.
                    for y in 0..fh {
                        let dst = ((top + y) * w + left) * 4;
                        self.canvas[dst..dst + fw * 4].fill(0);
                    }
                }
                DisposalMethod::Previous => {
                    // put back what was under the rect, saved above.
                    for y in 0..fh {
                        let dst = ((top + y) * w + left) * 4;
                        self.canvas[dst..dst + fw * 4]
                            .copy_from_slice(&self.prev_save[y * fw * 4..(y + 1) * fw * 4]);
                    }
                }
                _ => {}
            }
        }

        self.next_index += 1;
        true
    }

    fn remember_frame(&mut self, index: usize) {
        if self.cache.get(index).is_some_and(Option::is_none) {
            if self.raw_cache {
                self.cache_bytes += self.canvas.len();
                self.cache[index] = Some(CachedFrame::Raw(self.canvas.clone()));
            } else {
                let compressed =
                    zstd::bulk::compress(&self.canvas, 1).unwrap_or_else(|_| self.canvas.clone());
                if self.cache_bytes + compressed.len() <= CACHE_BUDGET {
                    self.cache_bytes += compressed.len();
                    self.cache[index] = Some(CachedFrame::Zstd(compressed));
                }
            }
        }

        if self.cache.get(index).is_some_and(Option::is_some) {
            self.scratch_index = None;
        } else {
            self.scratch.copy_from_slice(&self.canvas);
            self.scratch_index = Some(index);
        }
    }

    /// ensure `index` is decoded, advancing the streaming decoder as needed.
    /// frames already in the cache are skipped without re-decoding.
    /// restarts from frame 0 on loop wrap or end of stream.
    fn ensure_upto(&mut self, index: usize) {
        // going backwards means the playhead wrapped; the decoder can't rewind
        // in place, so start over.
        if index < self.next_index {
            self.restart();
        }
        let mut guard = 0;
        while self.next_index <= index {
            // do not skip cached frames without consuming the decoder: the
            // decoded stream position and `next_index` must stay in lockstep.
            // otherwise a later uncached tail frame is stored under the wrong
            // index after a loop wrap. re-decoding a cached prefix still uses
            // the same cache entry (decode_next only inserts when absent).
            let before = self.next_index;
            if !self.decode_next() {
                // end of stream while seeking forward: restart from 0.
                self.restart();
            }
            guard += 1;
            // safety valve against truncated streams that never progress.
            if self.next_index == before || guard > self.delays.len() + 1 {
                break;
            }
        }
    }

    /// RGBA8 bytes of the first frame, used as the transition's incoming
    /// image.
    pub fn first_frame(&mut self) -> &[u8] {
        self.frame_at(0)
    }

    pub fn frame_at(&mut self, index: usize) -> &[u8] {
        // callers compute the index from elapsed time and can overshoot by
        // one at the end of the last delay - clamp instead of failing.
        let index = index.min(self.delays.len().saturating_sub(1));
        self.ensure_upto(index);
        match self.cache.get(index) {
            Some(Some(CachedFrame::Raw(raw))) => return raw,
            Some(Some(CachedFrame::Zstd(compressed))) => {
                let size = self.canvas.len();
                let used = self
                    .decompressor
                    .decompress_to_buffer(compressed, &mut self.scratch[..size])
                    .unwrap_or(0);
                if used == size {
                    return &self.scratch[..used];
                }
                // decompression failed or was short: the canvas holds the
                // last decoded frame, which is better than nothing.
                return &self.canvas;
            }
            _ if self.scratch_index == Some(index) => return &self.scratch,
            _ => {}
        }
        &self.canvas
    }

    /// decompresses the frame at `index` directly into `out` (which must be
    /// exactly `width * height * 4` bytes), skipping the shared scratch
    /// buffer. returns `false` when the frame is not cached yet.
    pub fn decompress_into(&mut self, index: usize, out: &mut [u8]) -> bool {
        let index = index.min(self.delays.len().saturating_sub(1));
        self.ensure_upto(index);
        match self.cache.get(index) {
            Some(Some(CachedFrame::Raw(raw))) if raw.len() == out.len() => {
                out.copy_from_slice(raw);
                true
            }
            Some(Some(CachedFrame::Zstd(compressed))) => self
                .decompressor
                .decompress_to_buffer(compressed, out)
                .map(|used| used == out.len())
                .unwrap_or(false),
            _ if self.scratch_index == Some(index) => {
                out.copy_from_slice(&self.scratch);
                true
            }
            _ => false,
        }
    }

    /// index of the frame to display at `elapsed` time, looping forever.
    pub fn frame_index_at(&self, elapsed: Duration) -> usize {
        // max(1) so a zero-duration animation doesn't divide by zero.
        let total_ms = self.total.as_millis().max(1);
        let mut t = elapsed.as_millis() % total_ms;
        for (i, delay) in self.delays.iter().enumerate() {
            let ms = delay.as_millis();
            if t < ms {
                return i;
            }
            t -= ms;
        }
        self.delays.len() - 1
    }

    /// cumulative time at which frame `index` begins. for `index == len` this
    /// equals the total duration (the next wrap back to frame 0).
    pub fn frame_start(&self, index: usize) -> Duration {
        self.delays.iter().take(index).copied().sum()
    }

    pub fn frame_count(&self) -> usize {
        self.delays.len()
    }

    // cache stats for the info command.
    pub fn cache_bytes(&self) -> usize {
        self.cache_bytes
    }

    pub fn raw_cached(&self) -> usize {
        self.cache
            .iter()
            .filter(|c| matches!(c, Some(CachedFrame::Raw(_))))
            .count()
    }

    pub fn zstd_cached(&self) -> usize {
        self.cache
            .iter()
            .filter(|c| matches!(c, Some(CachedFrame::Zstd(_))))
            .count()
    }

    pub fn total_duration(&self) -> Duration {
        self.total
    }
}

fn gif_allocation_sizes(
    width: u32,
    height: u32,
    frame_count: usize,
) -> anyhow::Result<(usize, usize)> {
    // returns (canvas pixels, what caching every frame raw would cost).
    // everything here is a limit check before we allocate anything.
    anyhow::ensure!(width > 0 && height > 0, "GIF logical screen is empty");
    anyhow::ensure!(
        frame_count <= MAX_GIF_FRAMES,
        "GIF has {frame_count} frames, exceeding the {MAX_GIF_FRAMES} frame limit"
    );
    let pixels = usize::try_from(u64::from(width) * u64::from(height))?;
    let frame_bytes = pixels
        .checked_mul(4)
        .ok_or_else(|| anyhow::anyhow!("GIF frame size overflow for {width}x{height}"))?;
    let working_set = frame_bytes
        .checked_mul(3)
        .ok_or_else(|| anyhow::anyhow!("GIF working-set overflow for {width}x{height}"))?;
    anyhow::ensure!(
        working_set <= MAX_GIF_WORKING_SET,
        "GIF {width}x{height} requires approximately {:.1} MiB of decode working memory, exceeding the {} MiB safety limit",
        working_set as f64 / (1024.0 * 1024.0),
        MAX_GIF_WORKING_SET / 1024 / 1024
    );
    Ok((pixels, frame_bytes.saturating_mul(frame_count)))
}

/// parses gif header blocks (screen descriptor, graphic control extensions,
/// image descriptors) without decoding pixel data, returning the timeline.
/// this is a hand-rolled walker because the gif crate wants to decode as it
/// reads, and we only want delays here.
fn scan_gif(bytes: &[u8]) -> anyhow::Result<Option<GifInfo>> {
    if bytes.len() < 13 || &bytes[0..3] != b"GIF" {
        return Ok(None);
    }
    let width = u16::from_le_bytes([bytes[6], bytes[7]]) as u32;
    let height = u16::from_le_bytes([bytes[8], bytes[9]]) as u32;
    anyhow::ensure!(
        width > 0 && height > 0,
        "GIF logical screen dimensions are zero"
    );
    let packed = bytes[10];
    // global color table, if the flag is set: 3 bytes per color, 2^((n&7)+1) colors.
    let gct_size = if packed & 0x80 != 0 {
        3usize * (1usize << ((packed & 0x07) + 1))
    } else {
        0
    };
    let mut pos = match 13usize.checked_add(gct_size) {
        Some(pos) => pos,
        None => return Ok(None),
    };
    if pos > bytes.len() {
        return Ok(None);
    }

    let mut delays = Vec::new();
    let mut opaque = true;
    let mut frame_count = 0usize;
    // a graphic control extension applies to the next image descriptor.
    // multiple GCEs can legally precede one image; the last one wins, and a
    // trailing GCE without an image must not create a phantom frame.
    let mut pending_delay: Option<Duration> = None;
    let mut pending_transparency = false;

    while pos < bytes.len() {
        match bytes[pos] {
            0x3B => break, // trailer
            0x2C => {
                // image descriptor: left, top, w, h (u16 each), packed byte.
                if pos + 10 > bytes.len() {
                    break;
                }
                let left = u16::from_le_bytes([bytes[pos + 1], bytes[pos + 2]]) as u32;
                let top = u16::from_le_bytes([bytes[pos + 3], bytes[pos + 4]]) as u32;
                let iw = u16::from_le_bytes([bytes[pos + 5], bytes[pos + 6]]) as u32;
                let ih = u16::from_le_bytes([bytes[pos + 7], bytes[pos + 8]]) as u32;
                anyhow::ensure!(iw > 0 && ih > 0, "GIF image descriptor has zero dimensions");
                anyhow::ensure!(
                    left.checked_add(iw).is_some_and(|right| right <= width)
                        && top.checked_add(ih).is_some_and(|bottom| bottom <= height),
                    "GIF image rectangle {left},{top} {iw}x{ih} exceeds logical screen {width}x{height}"
                );
                let ipacked = bytes[pos + 9];
                pos += 10;
                if ipacked & 0x80 != 0 {
                    pos += 3 * (1 << ((ipacked & 0x07) + 1));
                }
                if pos >= bytes.len() {
                    break;
                }
                pos += 1; // LZW minimum code size
                pos = skip_sub_blocks(bytes, pos);
                // anything less than a full opaque canvas means the decoder
                // will have to composite.
                if left != 0 || top != 0 || iw != width || ih != height {
                    opaque = false;
                }
                if pending_transparency {
                    opaque = false;
                }
                frame_count += 1;
                anyhow::ensure!(
                    frame_count <= MAX_GIF_FRAMES,
                    "GIF has more than {MAX_GIF_FRAMES} frames"
                );
                delays.push(pending_delay.take().unwrap_or(Duration::from_millis(20)));
                pending_transparency = false;
            }
            0x21 => {
                // extension: 0xF9 = graphic control extension (delay).
                if pos + 2 > bytes.len() {
                    break;
                }
                if bytes[pos + 1] == 0xF9 {
                    if pos + 8 > bytes.len() {
                        break;
                    }
                    // GCE block size must be 4 and the block terminator must
                    // be zero; otherwise the delay fields are not where the
                    // spec says they are.
                    anyhow::ensure!(
                        bytes[pos + 2] == 4 && bytes[pos + 7] == 0,
                        "malformed GIF graphic control extension"
                    );
                    let gce_packed = bytes[pos + 3];
                    let centis = u16::from_le_bytes([bytes[pos + 4], bytes[pos + 5]]);
                    // centiseconds, except 0 which really means "as fast as
                    // possible". clamped so a broken header can't spin the
                    // playhead or freeze it for minutes.
                    let millis = if centis == 0 { 20 } else { centis as u64 * 10 };
                    pending_delay = Some(
                        Duration::from_millis(millis)
                            .clamp(Duration::from_millis(20), Duration::from_secs(5)),
                    );
                    pending_transparency = gce_packed & 0x01 != 0;
                    pos += 8;
                    continue;
                }
                pos += 2;
                pos = skip_sub_blocks(bytes, pos);
            }
            _ => break, // corrupt block: stop scanning
        }
    }

    if frame_count == 0 {
        return Ok(None);
    }
    anyhow::ensure!(
        delays.len() == frame_count,
        "GIF frame timing metadata is inconsistent"
    );
    Ok(Some(GifInfo {
        width,
        height,
        delays,
        opaque,
    }))
}

/// skips a run of length-prefixed data sub-blocks; returns the position after
/// the terminating zero-length block.
fn skip_sub_blocks(bytes: &[u8], mut pos: usize) -> usize {
    // past the end counts as "done" - a truncated file just yields what it has.
    loop {
        if pos >= bytes.len() {
            return bytes.len();
        }
        let n = bytes[pos] as usize;
        pos += 1;
        if n == 0 {
            return pos;
        }
        pos += n;
        if pos > bytes.len() {
            return bytes.len();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn delays() -> Vec<Duration> {
        vec![
            Duration::from_millis(100),
            Duration::from_millis(200),
            Duration::from_millis(300),
        ]
    }

    fn anim_with(delays: Vec<Duration>) -> AnimatedImage {
        AnimatedImage {
            bytes: std::sync::Arc::from(Vec::new()),
            width: 1,
            height: 1,
            total: delays.iter().copied().sum(),
            cache: vec![None; delays.len()],
            cache_bytes: 0,
            reader: None,
            next_index: 0,
            canvas: vec![0; 4],
            scratch: vec![0; 4],
            scratch_index: None,
            decompressor: zstd::bulk::Decompressor::new().unwrap(),
            prev_save: Vec::new(),
            opaque: true,
            raw_cache: true,
            delays,
        }
    }

    #[test]
    fn frame_index_tracks_delays() {
        // boundaries: the 100ms frame owns [0, 100), the next starts exactly at 100.
        let anim = anim_with(delays());
        assert_eq!(anim.frame_index_at(Duration::ZERO), 0);
        assert_eq!(anim.frame_index_at(Duration::from_millis(99)), 0);
        assert_eq!(anim.frame_index_at(Duration::from_millis(100)), 1);
        assert_eq!(anim.frame_index_at(Duration::from_millis(299)), 1);
        assert_eq!(anim.frame_index_at(Duration::from_millis(300)), 2);
        assert_eq!(anim.frame_index_at(Duration::from_millis(599)), 2);
    }

    #[test]
    fn frame_index_loops() {
        let anim = anim_with(delays());
        // 600ms is one full cycle; the playhead wraps back to frame 0.
        assert_eq!(anim.frame_index_at(Duration::from_millis(600)), 0);
        assert_eq!(anim.frame_index_at(Duration::from_millis(610)), 0);
        assert_eq!(anim.frame_index_at(Duration::from_millis(700)), 1);
        assert_eq!(anim.frame_index_at(Duration::from_millis(3000)), 0);
    }

    #[test]
    fn scan_rejects_non_gif() {
        assert!(scan_gif(b"not a gif at all").unwrap().is_none());
        assert!(scan_gif(&[0u8; 100]).unwrap().is_none());
    }

    #[test]
    fn rejects_gif_working_sets_before_allocating_canvases() {
        assert!(gif_allocation_sizes(7_680, 4_320, 2).is_ok());
        assert!(gif_allocation_sizes(16_384, 16_384, 1).is_err());
    }
    fn encoded_gif(frames: usize) -> Vec<u8> {
        let colors: [[u8; 4]; 4] = [
            [255, 0, 0, 255],
            [0, 255, 0, 255],
            [0, 0, 255, 255],
            [255, 255, 0, 255],
        ];
        let palette = [0, 0, 0, 255, 0, 0, 0, 255, 0, 0, 0, 255];
        let mut out = Vec::new();
        {
            let mut encoder = gif::Encoder::new(&mut out, 2, 2, &palette).unwrap();
            encoder.set_repeat(gif::Repeat::Infinite).unwrap();
            for index in 0..frames {
                let color = colors[index % colors.len()];
                let mut rgba = color.repeat(4);
                let mut frame = gif::Frame::from_rgba_speed(2, 2, &mut rgba, 10);
                frame.delay = 10;
                encoder.write_frame(&frame).unwrap();
            }
        }
        out
    }

    fn gif_with_extra_gce() -> Vec<u8> {
        let mut bytes = b"GIF89a".to_vec();
        bytes.extend([2, 0, 2, 0, 0x80, 0, 0]);
        bytes.extend([0, 0, 0, 255, 255, 255]);
        fn gce(bytes: &mut Vec<u8>, delay: u16) {
            bytes.extend([
                0x21,
                0xF9,
                4,
                0,
                (delay & 0xff) as u8,
                (delay >> 8) as u8,
                0,
                0,
            ]);
        }
        gce(&mut bytes, 10);
        gce(&mut bytes, 20); // applies to the following image; the first is superseded
        bytes.extend([0x2C, 0, 0, 0, 0, 2, 0, 2, 0, 0]);
        bytes.extend([2, 1, 0, 0]);
        gce(&mut bytes, 30);
        bytes.extend([0x2C, 0, 0, 0, 0, 2, 0, 2, 0, 0]);
        bytes.extend([2, 1, 0, 0]);
        gce(&mut bytes, 40); // no image follows: must not become a phantom frame
        bytes.push(0x3B);
        bytes
    }

    #[test]
    fn scan_aligns_gce_delays_with_image_frames() {
        let info = scan_gif(&gif_with_extra_gce()).unwrap().unwrap();
        assert_eq!(info.delays.len(), 2);
        assert_eq!(info.delays[0], Duration::from_millis(200));
        assert_eq!(info.delays[1], Duration::from_millis(300));
    }

    #[test]
    fn scan_rejects_out_of_bounds_and_empty_screens() {
        let mut bytes = gif_with_extra_gce();
        // First image descriptor width lives at the offset after its GCE.
        bytes[8] = 0; // logical width = 0
        assert!(scan_gif(&bytes).is_err());

        let mut bytes = gif_with_extra_gce();
        // Widen the first image to 3 pixels inside a 2-pixel screen.
        let descriptor = bytes
            .windows(10)
            .position(|window| window[0] == 0x2C)
            .unwrap();
        bytes[descriptor + 5] = 3;
        bytes[descriptor + 6] = 0;
        assert!(scan_gif(&bytes).is_err());
    }

    #[test]
    fn input_and_metadata_limits_reject_before_huge_allocations() {
        let temporary = tempfile::tempdir().unwrap();
        let path = temporary.path().join("huge.gif");
        let file = std::fs::File::create(&path).unwrap();
        file.set_len((MAX_GIF_INPUT_BYTES + 1) as u64).unwrap();
        assert!(AnimatedImage::decode(&path).is_err());
        assert!(gif_allocation_sizes(2, 2, MAX_GIF_FRAMES + 1).is_err());
    }

    #[test]
    fn uncached_tail_after_loop_wrap_uses_the_right_frames() {
        // force the zstd path, drop all but frame 0 from the cache, wrap the
        // stream and check frame 2 still decodes to the right pixels. this is
        // the case where a desynced decoder would hand back the wrong frame.
        let temporary = tempfile::tempdir().unwrap();
        let path = temporary.path().join("animation.gif");
        std::fs::write(&path, encoded_gif(3)).unwrap();

        let mut expected = AnimatedImage::decode(&path).unwrap().unwrap();
        let expected_frame = expected.frame_at(2).to_vec();

        let mut anim = AnimatedImage::decode(&path).unwrap().unwrap();
        anim.raw_cache = false;
        anim.frame_at(2); // cache the whole animation as zstd
        for slot in anim.cache.iter_mut().skip(1) {
            *slot = None;
        }
        anim.cache_bytes = 0;
        anim.restart();
        assert_eq!(anim.frame_at(2), expected_frame.as_slice());
    }

    #[test]
    fn opaque_fast_path_caches_frames_when_compressed_budget_allows() {
        let temporary = tempfile::tempdir().unwrap();
        let path = temporary.path().join("opaque.gif");
        std::fs::write(&path, encoded_gif(3)).unwrap();
        let mut anim = AnimatedImage::decode(&path).unwrap().unwrap();
        anim.raw_cache = false;

        anim.frame_at(0);

        assert!(anim.cache[0].is_some());
    }

    #[test]
    fn direct_upload_decodes_uncached_frame_after_cache_budget_is_full() {
        let temporary = tempfile::tempdir().unwrap();
        let path = temporary.path().join("large.gif");
        std::fs::write(&path, encoded_gif(3)).unwrap();
        let mut expected = AnimatedImage::decode(&path).unwrap().unwrap();
        let expected_frame = expected.frame_at(2).to_vec();

        let mut anim = AnimatedImage::decode(&path).unwrap().unwrap();
        anim.cache_bytes = CACHE_BUDGET;
        let mut out = vec![0; expected_frame.len()];

        assert!(anim.decompress_into(2, &mut out));
        assert_eq!(out, expected_frame);
    }
}

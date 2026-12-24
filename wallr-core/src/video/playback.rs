use crate::video::{
    DecoderInfo, FrameScheduler, HwAccel, VideoDecoder, VideoError, VideoFrame, VideoMetadata,
};
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// playback state for one video. decoder, scheduler and the prefetched frame
/// each get their own mutex so the render thread and the control thread don't
/// fight over a single lock.
pub struct VideoPlayback {
    decoder: Mutex<Option<VideoDecoder>>,
    scheduler: Mutex<Option<FrameScheduler>>,
    pending_frame: Mutex<Option<VideoFrame>>,
    /// identifies the current playback. async tasks capture it and bail when it
    /// changes, so a slow decoder from an old wallpaper can't stomp the new one.
    generation: AtomicU64,
}

/// a decoder that's open and validated but not committed yet. lets the caller
/// inspect metadata (and refuse it) before tearing down whatever is playing.
pub struct PreparedVideoPlayback {
    decoder: VideoDecoder,
    metadata: VideoMetadata,
    first_frame: Option<VideoFrame>,
}

impl PreparedVideoPlayback {
    pub fn metadata(&self) -> &VideoMetadata {
        &self.metadata
    }

    /// the prefetched first frame, if one arrived before the timeout. none
    /// just means the caller starts from a blank surface for a moment.
    pub fn take_first_frame(&mut self) -> Option<VideoFrame> {
        self.first_frame.take()
    }

    pub fn set_max_output_fps(&self, fps: Option<u32>) {
        self.decoder.set_max_output_fps(fps);
    }
}

impl VideoPlayback {
    pub fn new() -> Self {
        Self {
            decoder: Mutex::new(None),
            scheduler: Mutex::new(None),
            pending_frame: Mutex::new(None),
            // u64::MAX = "no playback", so no real generation ever matches it.
            generation: AtomicU64::new(u64::MAX),
        }
    }

    /// prepare-and-commit in one step: no metadata validation, no wait for the
    /// first frame. the daemon uses the split version below; this is the
    /// simple path.
    pub fn start(
        &self,
        path: &Path,
        hw_accel: HwAccel,
        preload_frames: usize,
        loop_video: bool,
        generation: u64,
    ) -> Result<VideoMetadata, crate::video::error::VideoError> {
        let prepared = Self::prepare(
            path,
            hw_accel,
            preload_frames,
            loop_video,
            Duration::from_millis(0),
            |_| Ok(()),
        )?;
        Ok(self.commit(prepared, generation))
    }

    /// opens the decoder, hands metadata to `validate` (which may reject the
    /// video), then waits up to `first_frame_timeout` for a first frame.
    /// a timeout is only a warning - playback can start blank and catch up.
    pub fn prepare<F>(
        path: &Path,
        hw_accel: HwAccel,
        preload_frames: usize,
        loop_video: bool,
        first_frame_timeout: Duration,
        validate: F,
    ) -> Result<PreparedVideoPlayback, crate::video::error::VideoError>
    where
        F: FnOnce(&VideoMetadata) -> Result<(), crate::video::error::VideoError>,
    {
        let decoder = VideoDecoder::with_preload(path, hw_accel, preload_frames, loop_video)?;
        let metadata = decoder.metadata().clone();
        validate(&metadata)?;
        let deadline = Instant::now() + first_frame_timeout;
        // poll instead of blocking: the decoder has no blocking wait api, and
        // a 5ms nap costs nothing next to decoding a frame.
        let first_frame = loop {
            if let Some(frame) = decoder.next_frame() {
                break Some(frame);
            }
            if decoder.decoder_state() == crate::video::DecoderState::Failed {
                return Err(crate::video::VideoError::DecodeFailed(anyhow::anyhow!(
                    "decoder failed before producing a frame"
                )));
            }
            if Instant::now() >= deadline {
                tracing::warn!("Timed out waiting for first video frame");
                break None;
            }
            std::thread::sleep(Duration::from_millis(5));
        };

        Ok(PreparedVideoPlayback {
            decoder,
            metadata,
            first_frame,
        })
    }

    /// swaps a prepared decoder in, killing whatever was playing. the
    /// generation is bumped before the new state lands so stale tasks from the
    /// old video see the change and give up.
    pub fn commit(&self, prepared: PreparedVideoPlayback, generation: u64) -> VideoMetadata {
        let PreparedVideoPlayback {
            decoder,
            metadata,
            first_frame,
        } = prepared;
        let scheduler = FrameScheduler::new(Some(metadata.duration));
        self.stop();
        self.generation.store(generation, Ordering::Release);
        *self.lock_decoder() = Some(decoder);
        *self.lock_scheduler() = Some(scheduler);
        *self.lock_pending() = first_frame;
        tracing::info!(
            "Video started: {}x{} @ {:.2} fps, {:?}",
            metadata.width,
            metadata.height,
            metadata.fps,
            metadata.duration
        );
        metadata
    }

    pub fn stop(&self) {
        self.generation.store(u64::MAX, Ordering::Release);
        *self.lock_decoder() = None;
        *self.lock_scheduler() = None;
        *self.lock_pending() = None;
    }

    /// stops playback only when `generation` is still active.
    /// superseded callers cannot stop their successor's playback.
    pub fn stop_generation(&self, generation: u64) {
        let mut decoder = self.lock_decoder();
        let mut scheduler = self.lock_scheduler();
        let mut pending = self.lock_pending();
        // hold all three locks while checking, otherwise a start could slip in
        // between the check and the clear.
        if self.generation.load(Ordering::Acquire) != generation {
            return;
        }
        self.generation.store(u64::MAX, Ordering::Release);
        *decoder = None;
        *scheduler = None;
        *pending = None;
    }

    pub fn pause(&self) {
        // both sides pause: the scheduler stops handing out deadlines and the
        // decoder stops filling its queue, so nothing races ahead.
        if let Some(s) = self.lock_scheduler().as_mut() {
            s.pause();
        }
        if let Some(d) = self.lock_decoder().as_ref() {
            d.pause();
        }
    }

    pub fn resume(&self) {
        if let Some(s) = self.lock_scheduler().as_mut() {
            s.resume();
        }
        if let Some(d) = self.lock_decoder().as_ref() {
            d.resume();
        }
    }

    pub fn seek(&self, timestamp: Duration) -> Result<(), crate::video::error::VideoError> {
        let mut decoder = self.lock_decoder();
        let mut scheduler = self.lock_scheduler();
        let mut pending = self.lock_pending();
        let scheduler = scheduler.as_mut().ok_or_else(|| {
            VideoError::SeekFailed(timestamp, anyhow::anyhow!("no video is playing"))
        })?;
        if let Some(duration) = scheduler.duration()
            && timestamp > duration
        {
            return Err(VideoError::SeekFailed(
                timestamp,
                anyhow::anyhow!("Position exceeds video duration"),
            ));
        }
        if let Some(d) = decoder.as_mut() {
            d.seek(timestamp)?;
            // frames queued before the seek point are now garbage.
            d.drain();
        }
        scheduler.seek(timestamp)?;
        // the prefetched frame is from the old position too - drop it or it
        // flashes once after the seek.
        *pending = None;
        tracing::info!("Video seeked to {:?}", timestamp);
        Ok(())
    }

    pub fn next_frame(&self) -> Option<VideoFrame> {
        self.next_frame_for_generation(None)
    }

    /// a frame only while `generation` is still active - lets a task keep
    /// pulling frames without risking that they belong to a dead video.
    pub fn next_frame_in_generation(&self, generation: u64) -> Option<VideoFrame> {
        self.next_frame_for_generation(Some(generation))
    }

    fn next_frame_for_generation(&self, generation: Option<u64>) -> Option<VideoFrame> {
        let mut decoder = self.lock_decoder();
        if generation.is_some_and(|expected| self.generation.load(Ordering::Acquire) != expected) {
            return None;
        }
        let mut scheduler = self.lock_scheduler();
        let mut pending = self.lock_pending();
        let (Some(decoder), Some(scheduler)) = (decoder.as_mut(), scheduler.as_mut()) else {
            return None;
        };

        take_due_frame(scheduler, &mut pending, || decoder.next_frame())
    }

    /// polls for the first frame, same 5ms nap as `prepare`.
    pub fn wait_first_frame(&self, timeout: Duration) -> Option<VideoFrame> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(frame) = self.next_frame() {
                return Some(frame);
            }
            if Instant::now() >= deadline {
                tracing::warn!("Timed out waiting for first video frame");
                return None;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// how long until the buffered frame should go on screen. none when
    /// there's no pending frame - nothing to schedule then.
    pub fn time_until_next_frame(&self) -> Option<Duration> {
        self.time_until_next_frame_for_generation(None)
    }

    /// Returns a deadline only when `generation` is still active.
    pub fn time_until_next_frame_in_generation(&self, generation: u64) -> Option<Duration> {
        self.time_until_next_frame_for_generation(Some(generation))
    }

    fn time_until_next_frame_for_generation(&self, generation: Option<u64>) -> Option<Duration> {
        let scheduler = self.lock_scheduler();
        let pending = self.lock_pending();
        if generation.is_some_and(|expected| self.generation.load(Ordering::Acquire) != expected) {
            return None;
        }
        let (Some(scheduler), Some(frame)) = (scheduler.as_ref(), pending.as_ref()) else {
            return None;
        };
        scheduler.time_until_next_frame(frame.pts)
    }

    pub fn metadata(&self) -> Option<VideoMetadata> {
        self.lock_decoder().as_ref().map(|d| d.metadata().clone())
    }

    pub fn decoder_info(&self) -> Option<DecoderInfo> {
        self.lock_decoder().as_ref().map(|d| d.decoder_info())
    }

    pub fn decoder_state(&self) -> Option<crate::video::DecoderState> {
        self.lock_decoder()
            .as_ref()
            .map(VideoDecoder::decoder_state)
    }

    pub fn hw_accel_in_use(&self) -> HwAccel {
        self.lock_decoder()
            .as_ref()
            .map(VideoDecoder::hw_accel_in_use)
            .unwrap_or(HwAccel::Software)
    }

    pub fn position(&self) -> Option<Duration> {
        self.lock_scheduler().as_ref().map(|s| s.current_position())
    }

    pub fn is_paused(&self) -> bool {
        self.lock_scheduler()
            .as_ref()
            .map(|s| s.is_paused())
            .unwrap_or(false)
    }

    pub fn is_playing(&self) -> bool {
        // a decoder is the thing that makes playback "exist"; scheduler and
        // pending frame come and go around it.
        self.lock_decoder().is_some()
    }

    // a poisoned lock means some other thread panicked while holding it.
    // recovering is deliberate: the daemon shouldn't die with the wallpaper.
    fn lock_decoder(&self) -> std::sync::MutexGuard<'_, Option<VideoDecoder>> {
        self.decoder.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn lock_scheduler(&self) -> std::sync::MutexGuard<'_, Option<FrameScheduler>> {
        self.scheduler.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn lock_pending(&self) -> std::sync::MutexGuard<'_, Option<VideoFrame>> {
        self.pending_frame.lock().unwrap_or_else(|p| p.into_inner())
    }
}

/// picks the frame to hand to the renderer: the newest one that's due, while
/// keeping the first not-yet-due frame buffered. late frames are skipped on
/// purpose - showing them all would make playback drift behind instead of
/// catching up.
fn take_due_frame(
    scheduler: &mut FrameScheduler,
    pending: &mut Option<VideoFrame>,
    mut next_frame: impl FnMut() -> Option<VideoFrame>,
) -> Option<VideoFrame> {
    let mut selected = None;

    if let Some(frame) = pending.take() {
        if !scheduler.should_display(frame.pts) {
            *pending = Some(frame);
            return None;
        }
        if scheduler.should_upload(frame.pts) {
            selected = Some(frame);
        }
    }

    while let Some(frame) = next_frame() {
        if !scheduler.should_display(frame.pts) {
            *pending = Some(frame);
            break;
        }
        if scheduler.should_upload(frame.pts) {
            selected = Some(frame);
        }
    }

    selected
}

impl Default for VideoPlayback {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    fn frame(pts_ms: u64) -> VideoFrame {
        VideoFrame {
            data: crate::video::VideoFrameData::Rgba(vec![pts_ms as u8]),
            width: 1,
            height: 1,
            pts: Duration::from_millis(pts_ms),
            index: pts_ms,
        }
    }

    #[test]
    fn retains_future_frame_until_due() {
        // a frame ahead of its time must stay buffered, not be dropped...
        let mut scheduler = FrameScheduler::new(Some(Duration::from_secs(1)));
        let mut pending = None;
        let mut frames = VecDeque::from([frame(0), frame(100)]);

        let first = take_due_frame(&mut scheduler, &mut pending, || frames.pop_front()).unwrap();
        assert_eq!(first.pts, Duration::ZERO);
        assert_eq!(pending.as_ref().unwrap().pts, Duration::from_millis(100));

        scheduler.seek(Duration::from_millis(110)).unwrap();
        let second = take_due_frame(&mut scheduler, &mut pending, || None).unwrap();
        assert_eq!(second.pts, Duration::from_millis(100));
        assert!(pending.is_none());
    }

    #[test]
    fn seek_without_active_video_returns_error() {
        let playback = VideoPlayback::new();
        assert!(playback.seek(Duration::from_secs(1)).is_err());
    }

    #[test]
    fn scheduler_rejects_seek_beyond_duration_and_keeps_position() {
        let mut scheduler = FrameScheduler::new(Some(Duration::from_secs(2)));
        scheduler.seek(Duration::from_millis(500)).unwrap();
        let before = scheduler.current_position();
        assert!(scheduler.seek(Duration::from_secs(3)).is_err());
        assert!(scheduler.current_position() >= before);
    }

    #[test]
    fn selects_latest_due_frame() {
        // ...and when several frames are late, the newest one wins so we
        // don't play the backlog in slow motion.
        let mut scheduler = FrameScheduler::new(Some(Duration::from_secs(1)));
        scheduler.seek(Duration::from_millis(50)).unwrap();
        let mut pending = None;
        let mut frames = VecDeque::from([frame(0), frame(16), frame(32), frame(100)]);

        let selected = take_due_frame(&mut scheduler, &mut pending, || frames.pop_front()).unwrap();
        assert_eq!(selected.pts, Duration::from_millis(32));
        assert_eq!(pending.as_ref().unwrap().pts, Duration::from_millis(100));
    }
}

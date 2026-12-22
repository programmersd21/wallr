use crate::video::VideoFrameData;
use crate::video::error::{VideoError, VideoResult};
use std::time::{Duration, Instant};

/// move-only scheduler representation. frame bytes travel
/// ffmpeg -> bounded queue -> one pending frame -> gpu upload by ownership
/// transfer; cloning a decoded frame is never required on the hot path.
#[derive(Debug)]
pub struct ScheduledFrame {
    pub data: VideoFrameData,
    pub width: u32,
    pub height: u32,
    pub pts: Duration,
    pub index: u64,
}

impl ScheduledFrame {
    pub fn new(data: VideoFrameData, width: u32, height: u32, pts: Duration, index: u64) -> Self {
        Self {
            data,
            width,
            height,
            pts,
            index,
        }
    }
}

/// the playback clock: where we are in the clip and whether a decoded frame is
/// due yet. positions are on the video timeline (looping), not wall time.
pub struct FrameScheduler {
    start_time: Instant,
    /// position at `start_time`. storing an offset instead of subtracting
    /// from `Instant::now()` avoids underflow panics when seeking beyond the
    /// system uptime (a valid multi-hour video on a freshly booted host).
    position_offset: Duration,
    duration: Duration,
    paused: bool,
    pause_duration: Duration,
    pause_start: Option<Instant>,
    current_frame_index: u64,
    last_frame_pts: Option<Duration>,
}

impl FrameScheduler {
    pub fn new(duration: Duration) -> Self {
        Self {
            start_time: Instant::now(),
            position_offset: Duration::ZERO,
            duration,
            paused: false,
            pause_duration: Duration::ZERO,
            pause_start: None,
            current_frame_index: 0,
            last_frame_pts: None,
        }
    }

    pub fn current_position(&self) -> Duration {
        // while paused the clock reads as of the pause instant, not now.
        let base = if self.paused {
            self.pause_start.unwrap_or(self.start_time)
        } else {
            Instant::now()
        };
        let elapsed = base
            .saturating_duration_since(self.start_time)
            .saturating_add(self.position_offset)
            .saturating_sub(self.pause_duration);
        // modulo = looping. max(1) keeps a zero-duration clip from dividing by
        // zero and panicking.
        let total_nanos = self.duration.as_nanos().max(1);
        let position_nanos = elapsed.as_nanos() % total_nanos;
        Duration::new(
            (position_nanos / 1_000_000_000) as u64,
            (position_nanos % 1_000_000_000) as u32,
        )
    }

    pub fn pause(&mut self) {
        // idempotent: pausing twice must not lose the first pause_start.
        if !self.paused {
            self.paused = true;
            self.pause_start = Some(Instant::now());
            tracing::debug!("Video paused at {:?}", self.current_position());
        }
    }

    pub fn resume(&mut self) {
        if self.paused {
            if let Some(pause_start) = self.pause_start.take() {
                self.pause_duration += pause_start.elapsed();
            }
            self.paused = false;
            tracing::debug!("Video resumed at {:?}", self.current_position());
        }
    }

    pub fn is_paused(&self) -> bool {
        self.paused
    }

    pub fn seek(&mut self, position: Duration) -> VideoResult<()> {
        if position > self.duration {
            return Err(VideoError::SeekFailed(
                position,
                anyhow::anyhow!("Position exceeds video duration"),
            ));
        }
        // rebase the clock so the position reads exactly `position` right now,
        // then keep paused state: a paused player stays paused after a seek.
        let now = Instant::now();
        self.start_time = now;
        self.position_offset = position;
        self.pause_duration = Duration::ZERO;
        self.pause_start = self.paused.then_some(now);
        self.last_frame_pts = None;
        tracing::info!("Seeked to {:?}", position);
        Ok(())
    }

    /// back to the beginning, unlike `seek`: this also unpauses and forgets
    /// frame counters, for when a video is replaced rather than scrubbed.
    pub fn reset(&mut self) {
        self.start_time = Instant::now();
        self.position_offset = Duration::ZERO;
        self.pause_duration = Duration::ZERO;
        self.pause_start = None;
        self.paused = false;
        self.current_frame_index = 0;
        self.last_frame_pts = None;
    }

    /// a frame is due when its pts is at or before our position. the rest of
    /// this fn is about the loop seam, where pts jumps back to zero.
    pub fn should_display(&self, frame_pts: Duration) -> bool {
        if self.paused {
            return false;
        }
        let current = self.current_position();
        // the suppression avoids showing a previous loop's final frame
        // immediately after a wrap. it is only meaningful for clips longer
        // than the suppression window; applying it to short clips rejects
        // valid non-zero-pts frames.
        if self.duration > Duration::from_millis(100)
            && current < Duration::from_millis(100)
            && frame_pts > self.duration.saturating_sub(Duration::from_millis(100))
        {
            return false;
        }
        // pts going backwards while the clock is already past it means the
        // decoder wrapped around - hold the old frame back instead of
        // flashing it again.
        if let Some(last_pts) = self.last_frame_pts
            && frame_pts < last_pts
            && current >= last_pts
        {
            return false;
        }
        frame_pts <= current
    }

    /// throttles uploads: a frame within 5ms of the last uploaded one is
    /// invisible to the eye and costs a full texture upload, so skip it.
    pub fn should_upload(&mut self, frame_pts: Duration) -> bool {
        if let Some(last_pts) = self.last_frame_pts
            && frame_pts.abs_diff(last_pts) < Duration::from_millis(5)
        {
            return false;
        }
        self.last_frame_pts = Some(frame_pts);
        true
    }

    pub fn next_frame_index(&mut self) -> u64 {
        let idx = self.current_frame_index;
        // wrapping is theoretical here (u64 frames is ~forever), but it keeps
        // the increment total instead of a panic-in-debug.
        self.current_frame_index = self.current_frame_index.wrapping_add(1);
        idx
    }

    pub fn duration(&self) -> Duration {
        self.duration
    }

    /// how long to sleep before `next_frame_pts` is due. zero means it's
    /// already late; none means paused, so there's nothing to schedule.
    pub fn time_until_next_frame(&self, next_frame_pts: Duration) -> Option<Duration> {
        if self.paused {
            return None;
        }
        let current = self.current_position();
        if next_frame_pts <= current {
            return Some(Duration::ZERO);
        }
        Some(next_frame_pts - current)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    #[test]
    fn test_scheduler_position_advances() {
        let scheduler = FrameScheduler::new(Duration::from_secs(10));
        thread::sleep(Duration::from_millis(100));
        let pos = scheduler.current_position();
        assert!(pos >= Duration::from_millis(90));
        assert!(pos <= Duration::from_millis(150));
    }

    #[test]
    fn test_scheduler_loops() {
        // pretend the clock started 250ms ago on a 100ms clip: we must be
        // 50ms into the second loop, not 250ms.
        let mut scheduler = FrameScheduler::new(Duration::from_millis(100));
        scheduler.start_time = Instant::now() - Duration::from_millis(250);
        let pos = scheduler.current_position();
        assert!(pos >= Duration::from_millis(40));
        assert!(pos <= Duration::from_millis(60));
    }

    #[test]
    fn test_pause_resume() {
        let mut scheduler = FrameScheduler::new(Duration::from_secs(10));
        thread::sleep(Duration::from_millis(50));

        scheduler.pause();
        assert!(scheduler.is_paused());
        let pos_at_pause = scheduler.current_position();

        thread::sleep(Duration::from_millis(100));
        let pos_during_pause = scheduler.current_position();

        assert!((pos_during_pause.as_millis() as i64 - pos_at_pause.as_millis() as i64).abs() < 10);

        scheduler.resume();
        assert!(!scheduler.is_paused());
    }

    #[test]
    fn test_seek() {
        let mut scheduler = FrameScheduler::new(Duration::from_secs(60));
        assert!(scheduler.seek(Duration::from_secs(30)).is_ok());
        let pos = scheduler.current_position();
        assert!(pos >= Duration::from_secs(29));
        assert!(pos <= Duration::from_secs(31));
        assert!(scheduler.seek(Duration::from_secs(100)).is_err());
    }

    #[test]
    fn test_should_upload_deduplication() {
        // 102 is only 2ms after 100: too close, skipped. 200 is new.
        let mut scheduler = FrameScheduler::new(Duration::from_secs(10));
        assert!(scheduler.should_upload(Duration::from_millis(100)));
        assert!(!scheduler.should_upload(Duration::from_millis(102)));
        assert!(scheduler.should_upload(Duration::from_millis(200)));
    }

    #[test]
    fn test_waits_for_clock_before_decoder_wrap() {
        let mut scheduler = FrameScheduler::new(Duration::from_secs(1));
        scheduler.seek(Duration::from_millis(950)).unwrap();
        assert!(scheduler.should_upload(Duration::from_millis(900)));
        assert!(!scheduler.should_display(Duration::ZERO));

        scheduler.position_offset = Duration::from_millis(10);
        assert!(scheduler.should_display(Duration::ZERO));
    }

    #[test]
    fn should_display_does_not_underflow_for_short_videos() {
        // durations under the 100ms suppression window used to underflow
        // `duration - 100ms`; catch_unwind turns a regression into a failed
        // assert instead of a crashing test run.
        let scheduler = FrameScheduler::new(Duration::from_millis(50));
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            scheduler.should_display(Duration::from_millis(25));
            scheduler.should_display(Duration::from_millis(49));
            scheduler.should_display(Duration::ZERO);
        }));
        assert!(
            result.is_ok(),
            "should_display must not panic on short videos"
        );
    }

    #[test]
    fn seek_beyond_system_uptime_does_not_panic() {
        // a year-long video seeked 300 days in, on a host that's been up for
        // minutes - this is the case that used to underflow.
        let mut scheduler = FrameScheduler::new(Duration::from_secs(365 * 24 * 3600));
        let target = Duration::from_secs(300 * 24 * 3600);
        scheduler.seek(target).unwrap();
        let position = scheduler.current_position();
        assert!(position >= target - Duration::from_secs(1));
        assert!(position <= target + Duration::from_secs(1));
    }

    #[test]
    fn maximum_duration_keeps_a_large_seek_position() {
        // Duration::MAX is the nastiest input for the modulo math.
        let mut scheduler = FrameScheduler::new(Duration::MAX);
        let target = Duration::from_secs(u64::MAX - 2);
        scheduler.seek(target).unwrap();
        let position = scheduler.current_position();
        assert!(position >= target);
        assert!(position <= target + Duration::from_secs(1));
    }
}

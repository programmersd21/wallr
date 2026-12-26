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

/// the playback clock: where we are in the clip and whether a decoded frame
/// is due yet.
///
/// one monotonic timeline. the decoder owns loop counting: every frame's
/// `pts` is absolute (`loop_offset + in-loop pts`, where the offset grows by
/// the loop length at each wrap). this clock's absolute position advances
/// monotonically and never wraps, so a frame is due exactly when
/// `frame_pts_abs <= current_position_abs()` — no seam heuristics. modulo
/// arithmetic is used only to *report* the in-loop position
/// (`current_position()`), never to decide display. `seek` rebases both
/// sides: the decoder resets its loop offset and this clock rebases to the
/// seek target, keeping the two timelines in sync.
///
/// the clock is injectable (`with_clock`) so long loop/seam tests run fast
/// and deterministically instead of sleeping in real time.
pub struct FrameScheduler {
    start_time: Instant,
    /// absolute position at `start_time`. storing an offset instead of
    /// subtracting from the clock avoids underflow when seeking beyond the
    /// system uptime (a valid multi-hour video on a freshly booted host).
    position_offset: Duration,
    /// total in-loop duration, or `None` when the container does not say
    /// (unknown-duration streams). never a fabricated value.
    duration: Option<Duration>,
    paused: bool,
    pause_duration: Duration,
    pause_start: Option<Instant>,
    current_frame_index: u64,
    last_frame_pts: Option<Duration>,
    clock: std::sync::Arc<dyn Fn() -> Instant + Send + Sync>,
}

impl FrameScheduler {
    pub fn new(duration: Option<Duration>) -> Self {
        Self::with_clock(duration, Instant::now)
    }

    pub fn with_clock(
        duration: Option<Duration>,
        clock: impl Fn() -> Instant + Send + Sync + 'static,
    ) -> Self {
        let clock: std::sync::Arc<dyn Fn() -> Instant + Send + Sync> = std::sync::Arc::new(clock);
        Self {
            start_time: clock(),
            position_offset: Duration::ZERO,
            duration,
            paused: false,
            pause_duration: Duration::ZERO,
            pause_start: None,
            current_frame_index: 0,
            last_frame_pts: None,
            clock,
        }
    }

    fn now(&self) -> Instant {
        (self.clock)()
    }

    /// monotonic absolute position on the playback timeline. never wraps.
    pub fn current_position_abs(&self) -> Duration {
        // while paused the clock reads as of the pause instant, not now.
        let base = if self.paused {
            self.pause_start.unwrap_or(self.start_time)
        } else {
            self.now()
        };
        base.saturating_duration_since(self.start_time)
            .saturating_add(self.position_offset)
            .saturating_sub(self.pause_duration)
    }

    /// reported in-loop position: the absolute position modulo the known
    /// duration. for unknown-duration streams this is the absolute position.
    /// reporting only — display decisions use `current_position_abs()`.
    pub fn current_position(&self) -> Duration {
        let abs = self.current_position_abs();
        match self.duration {
            Some(duration) if !duration.is_zero() => {
                let total_nanos = duration.as_nanos().max(1);
                let position_nanos = abs.as_nanos() % total_nanos;
                Duration::new(
                    (position_nanos / 1_000_000_000) as u64,
                    (position_nanos % 1_000_000_000) as u32,
                )
            }
            _ => abs,
        }
    }

    pub fn pause(&mut self) {
        // idempotent: pausing twice must not lose the first pause_start.
        if !self.paused {
            self.paused = true;
            self.pause_start = Some(self.now());
            tracing::debug!("Video paused at {:?}", self.current_position());
        }
    }

    pub fn resume(&mut self) {
        if self.paused {
            if let Some(pause_start) = self.pause_start.take() {
                self.pause_duration = self
                    .pause_duration
                    .saturating_add(self.now().saturating_duration_since(pause_start));
            }
            self.paused = false;
            tracing::debug!("Video resumed at {:?}", self.current_position());
        }
    }

    pub fn is_paused(&self) -> bool {
        self.paused
    }

    /// rebases the clock to an in-loop target. the caller must have reset
    /// the decoder's loop offset at the same time (see `VideoDecoder::seek`),
    /// so absolute frame pts and this clock stay on the same timeline.
    pub fn seek(&mut self, position: Duration) -> VideoResult<()> {
        if let Some(duration) = self.duration
            && position > duration
        {
            return Err(VideoError::SeekFailed(
                position,
                anyhow::anyhow!("Position exceeds video duration"),
            ));
        }
        // rebase the clock so the position reads exactly `position` right now,
        // then keep paused state: a paused player stays paused after a seek.
        let now = self.now();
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
        self.start_time = self.now();
        self.position_offset = Duration::ZERO;
        self.pause_duration = Duration::ZERO;
        self.pause_start = None;
        self.paused = false;
        self.current_frame_index = 0;
        self.last_frame_pts = None;
    }

    /// a frame is due when its absolute pts is at or before our absolute
    /// position. monotonic timelines make the loop seam unremarkable: the
    /// next loop's first frame carries pts == loop length, due exactly when
    /// the clock crosses it.
    pub fn should_display(&self, frame_pts_abs: Duration) -> bool {
        if self.paused {
            return false;
        }
        frame_pts_abs <= self.current_position_abs()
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

    pub fn duration(&self) -> Option<Duration> {
        self.duration
    }

    /// how long to sleep before `next_frame_pts_abs` is due. zero means it's
    /// already late; none means paused, so there's nothing to schedule.
    pub fn time_until_next_frame(&self, next_frame_pts: Duration) -> Option<Duration> {
        if self.paused {
            return None;
        }
        let current = self.current_position_abs();
        if next_frame_pts <= current {
            return Some(Duration::ZERO);
        }
        Some(next_frame_pts - current)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use std::thread;

    /// deterministic clock: tests advance it explicitly instead of sleeping.
    #[derive(Clone)]
    struct ManualClock(Arc<Mutex<Instant>>);

    impl ManualClock {
        fn new() -> Self {
            Self(Arc::new(Mutex::new(Instant::now())))
        }
        fn now(&self) -> Instant {
            *self.0.lock().unwrap()
        }
        fn advance(&self, by: Duration) {
            *self.0.lock().unwrap() += by;
        }
        fn scheduler(&self, duration: Option<Duration>) -> FrameScheduler {
            let clock = self.clone();
            FrameScheduler::with_clock(duration, move || clock.now())
        }
    }

    #[test]
    fn test_scheduler_position_advances() {
        let clock = ManualClock::new();
        let scheduler = clock.scheduler(Some(Duration::from_secs(10)));
        clock.advance(Duration::from_millis(100));
        let pos = scheduler.current_position();
        assert_eq!(pos, Duration::from_millis(100));
    }

    #[test]
    fn absolute_position_is_monotonic_and_report_wraps() {
        // one monotonic timeline: the absolute position never wraps, only
        // the reported (in-loop) position does.
        let clock = ManualClock::new();
        let scheduler = clock.scheduler(Some(Duration::from_millis(100)));
        clock.advance(Duration::from_millis(250));
        assert_eq!(scheduler.current_position_abs(), Duration::from_millis(250));
        assert_eq!(scheduler.current_position(), Duration::from_millis(50));
    }

    #[test]
    fn loop_seam_frame_with_absolute_pts_displays_when_clock_crosses() {
        // a lagging decoder produces the next loop's first frame (absolute
        // pts == duration) 150 ms early relative to the clock. it must not
        // display before the seam and must display right after it - with no
        // wrap heuristic involved.
        let clock = ManualClock::new();
        let mut scheduler = clock.scheduler(Some(Duration::from_secs(1)));
        clock.advance(Duration::from_millis(850));
        let loop_two_first = Duration::from_secs(1) + Duration::ZERO; // loop offset + in-loop pts 0
        assert!(!scheduler.should_display(loop_two_first));
        assert_eq!(
            scheduler.time_until_next_frame(loop_two_first),
            Some(Duration::from_millis(150))
        );
        clock.advance(Duration::from_millis(150));
        assert!(scheduler.should_display(loop_two_first));
        scheduler.seek(Duration::ZERO).unwrap();
        // after a seek the decoder resets its loop offset, so in-loop pts
        // compare against the rebased clock.
        assert!(scheduler.should_display(Duration::ZERO));
    }

    #[test]
    fn pause_at_the_seam_freezes_the_clock() {
        let clock = ManualClock::new();
        let mut scheduler = clock.scheduler(Some(Duration::from_secs(1)));
        clock.advance(Duration::from_millis(995));
        scheduler.pause();
        clock.advance(Duration::from_secs(30));
        assert_eq!(scheduler.current_position_abs(), Duration::from_millis(995));
        assert!(!scheduler.should_display(Duration::from_secs(1)));
        scheduler.resume();
        clock.advance(Duration::from_millis(5));
        assert!(scheduler.should_display(Duration::from_secs(1)));
    }

    #[test]
    fn unknown_duration_never_wraps_and_seek_is_unbounded() {
        let clock = ManualClock::new();
        let mut scheduler = clock.scheduler(None);
        clock.advance(Duration::from_secs(90));
        assert_eq!(scheduler.current_position(), Duration::from_secs(90));
        assert_eq!(scheduler.current_position_abs(), Duration::from_secs(90));
        // no fabricated 3600s bound: a seek past any guessed duration works.
        assert!(scheduler.seek(Duration::from_secs(7200)).is_ok());
        assert_eq!(scheduler.current_position_abs(), Duration::from_secs(7200));
        assert!(scheduler.should_display(Duration::from_secs(7200)));
    }


    #[test]
    fn resume_uses_the_injected_clock() {
        let clock = ManualClock::new();
        let mut scheduler = clock.scheduler(None);

        clock.advance(Duration::from_millis(40));
        scheduler.pause();
        clock.advance(Duration::from_secs(5));
        scheduler.resume();

        assert_eq!(scheduler.current_position_abs(), Duration::from_millis(40));

        clock.advance(Duration::from_millis(25));
        assert_eq!(scheduler.current_position_abs(), Duration::from_millis(65));
    }

    #[test]
    fn repeated_pause_and_resume_preserve_elapsed_playback_time() {
        let clock = ManualClock::new();
        let mut scheduler = clock.scheduler(None);

        clock.advance(Duration::from_millis(10));
        scheduler.pause();
        clock.advance(Duration::from_secs(2));
        scheduler.resume();

        clock.advance(Duration::from_millis(20));
        scheduler.pause();
        clock.advance(Duration::from_secs(3));
        scheduler.resume();

        clock.advance(Duration::from_millis(5));
        assert_eq!(scheduler.current_position_abs(), Duration::from_millis(35));
    }

    #[test]
    fn test_pause_resume() {
        let clock = ManualClock::new();
        let mut scheduler = clock.scheduler(Some(Duration::from_secs(10)));
        clock.advance(Duration::from_millis(50));

        scheduler.pause();
        assert!(scheduler.is_paused());
        let pos_at_pause = scheduler.current_position();

        clock.advance(Duration::from_millis(100));
        let pos_during_pause = scheduler.current_position();

        assert!((pos_during_pause.as_millis() as i64 - pos_at_pause.as_millis() as i64).abs() < 10);

        scheduler.resume();
        assert!(!scheduler.is_paused());
    }

    #[test]
    fn test_seek() {
        let clock = ManualClock::new();
        let mut scheduler = clock.scheduler(Some(Duration::from_secs(60)));
        assert!(scheduler.seek(Duration::from_secs(30)).is_ok());
        assert_eq!(scheduler.current_position(), Duration::from_secs(30));
        assert!(scheduler.seek(Duration::from_secs(100)).is_err());
        // a rejected seek keeps the previous position.
        assert_eq!(scheduler.current_position(), Duration::from_secs(30));
    }

    #[test]
    fn seek_near_eof_is_allowed() {
        let clock = ManualClock::new();
        let mut scheduler = clock.scheduler(Some(Duration::from_secs(2)));
        assert!(scheduler.seek(Duration::from_millis(1990)).is_ok());
        assert_eq!(
            scheduler.current_position_abs(),
            Duration::from_millis(1990)
        );
        assert!(scheduler.seek(Duration::from_millis(3000)).is_err());
    }

    #[test]
    fn test_should_upload_deduplication() {
        // 102 is only 2ms after 100: too close, skipped. 200 is new.
        let clock = ManualClock::new();
        let mut scheduler = clock.scheduler(Some(Duration::from_secs(10)));
        assert!(scheduler.should_upload(Duration::from_millis(100)));
        assert!(!scheduler.should_upload(Duration::from_millis(102)));
        assert!(scheduler.should_upload(Duration::from_millis(200)));
    }

    #[test]
    fn should_display_does_not_underflow_for_short_videos() {
        let clock = ManualClock::new();
        let scheduler = clock.scheduler(Some(Duration::from_millis(50)));
        clock.advance(Duration::from_millis(25));
        assert!(scheduler.should_display(Duration::from_millis(25)));
        assert!(!scheduler.should_display(Duration::from_millis(49)));
        assert!(scheduler.should_display(Duration::ZERO));
    }

    #[test]
    fn seek_beyond_system_uptime_does_not_panic() {
        let clock = ManualClock::new();
        let mut scheduler = clock.scheduler(Some(Duration::from_secs(365 * 24 * 3600)));
        let target = Duration::from_secs(300 * 24 * 3600);
        scheduler.seek(target).unwrap();
        assert_eq!(scheduler.current_position_abs(), target);
    }

    #[test]
    fn maximum_duration_keeps_a_large_seek_position() {
        // Duration::MAX is the nastiest input for the position math.
        let clock = ManualClock::new();
        let mut scheduler = clock.scheduler(Some(Duration::MAX));
        let target = Duration::from_secs(u64::MAX - 2);
        scheduler.seek(target).unwrap();
        assert_eq!(scheduler.current_position_abs(), target);
    }

    #[test]
    fn real_clock_still_advances() {
        let scheduler = FrameScheduler::new(Some(Duration::from_secs(10)));
        thread::sleep(Duration::from_millis(20));
        assert!(scheduler.current_position_abs() >= Duration::from_millis(10));
    }
}

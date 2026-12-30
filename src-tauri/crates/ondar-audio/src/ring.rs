//! The bridge between the decode thread and the audio callback.
//!
//! [`RingSource`] is a [`rodio::Source`] that pops interleaved samples from an SPSC ring
//! buffer. It never blocks: on underrun it emits silence and counts the event. This keeps
//! blocking network reads and Symphonia work off the real-time thread entirely.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use rodio::{ChannelCount, SampleRate, Source};
use rtrb::{Consumer, Producer, RingBuffer};

/// Seconds of audio the ring can hold. This does *not* bound latency-to-live. Two different
/// figures matter, and they are driven by different things — neither of them this ring:
///
/// - **First audible sample** is the time until `fill_target` (1.0 s, half this ring) has been
///   *decoded* into it, gated by whichever is slower — bytes arriving or decoding. Burst-less,
///   bytes arrive at 1×, so it is `max(prefetch_secs, 1.0 s) + ~0.25 s`: measured 1.285 /
///   1.281 / 2.240 / 3.247 s at prefetch 0.51 / 1.02 / 2.05 / 3.07 s — note the floor, where
///   below ~1 s of prefetch `fill_target` takes over as the constraint and 8 KB and 16 KB give
///   the same figure. With a burst the bytes are already present, so only decode time remains:
///   0.12–0.15 s regardless of prefetch, against a `max(prefetch, burst)` of 4.10 s. An
///   earlier comment here claimed `≈ max(prefetch_secs, burst_secs)`; the burst case falsifies
///   it by a factor of ~30.
/// - **`IcyMetadata` freshness** ≈ `max(prefetch_secs, burst_secs) − ring_occupancy`, where
///   `ring_occupancy = min(RING_SECONDS, max(prefetch_secs, burst_secs))` — once decoding
///   starts, the decoder drains that head start faster than real time until the ring is full
///   and it blocks on ring space; whatever didn't fit in the ring is the residual lag behind
///   the server's real-time position, which is where in-band ICY metadata lives. The occupancy
///   is capped by the ring but is *not* always the full `RING_SECONDS` — a head start smaller
///   than the ring never fills it, which is why the subtrahend is the `min`, not a flat
///   `RING_SECONDS`.
///
/// Re-measured 2026-09-11 via `scripts/stall-server.py --mode metaint`, five samples per cell
/// over 55 s (docs/DEVELOPMENT.md "Stall testing"): the model fits to within 0.15 s across prefetch
/// 8192–49152 B and burst 0/65536/131072 B. Earlier figures here were taken against a harness
/// that paced 3.57% slow, which made freshness decay ~0.3 s per 10 s through every run and
/// produced an apparent 0.49 s miss at the smallest point that was recorded as "unexplained".
/// It was the harness; with pacing fixed the residual is ~0.025 s there and the special case
/// is gone. See ONDAR.md's latency table.
pub const RING_SECONDS: usize = 2;

/// Shared, cross-thread view of one ring's occupancy. The audio callback (consumer) advances
/// `underruns`; the decode thread (producer) reports `fill` on its own cadence. The engine
/// thread polls both to drive buffering supervision (see `engine::tick`) — this is what lets
/// starvation be noticed even while the decode thread is blocked on a stalled network read.
pub struct RingStats {
    /// Monotonic count of underrun *events* (contiguous silent runs), not silent samples —
    /// see [`RingSource::next`]. Never reset; the engine derives "did anything new happen"
    /// by snapshotting and comparing, not by clearing this back to zero.
    pub underruns: AtomicU64,
    pub fill: AtomicUsize,
    pub capacity: usize,
    /// Monotonic count of samples the decode thread has pushed. Advanced on the same 1024-
    /// sample cadence as `fill`, at a point only reached *after* a successful push, so it
    /// stops dead while that thread is blocked in a network read. The engine's watchdog
    /// derives "no decode progress" from this rather than from `fill`, which is confounded:
    /// the audio callback zeroes `fill` on underrun and the decode thread stops updating it
    /// while blocked, so a stalled network and a momentarily starved but healthy ring look
    /// identical through it.
    pub pushed: AtomicU64,
    /// Monotonic count of calls the audio callback has made into [`RingSource::next`], real
    /// samples and underrun silence alike, advanced by [`PULL_STRIDE`] once per that many calls
    /// (F1 instrument 7d, 0.1.1). It means "the output device is pulling": it stops dead when the
    /// callback stops — the output device lost — while the ring and the state stand still, which
    /// nothing else here can see (an underrun needs a pull). The engine's tick reads it; nothing
    /// in the callback logs or locks.
    pub pulled: AtomicU64,
}

/// How many [`RingSource::next`] calls one advance of [`RingStats::pulled`] stands for: the
/// decode side's 1024-sample cadence, so the callback pays one relaxed atomic per 1024 samples.
pub const PULL_STRIDE: u32 = 1024;

pub struct RingHandle {
    pub producer: Producer<f32>,
    pub stats: Arc<RingStats>,
}

pub struct RingSource {
    consumer: Consumer<f32>,
    stats: Arc<RingStats>,
    sample_rate: SampleRate,
    channels: ChannelCount,
    /// Whether the current silent run has already been counted, so a contiguous run of
    /// underrun samples advances `stats.underruns` and zeroes `stats.fill` exactly once, not
    /// once per silent sample.
    in_underrun: bool,
    /// Once the producer is gone and the ring is drained, the source ends so rodio can
    /// drop it and the `Player` queue can move on to a replacement.
    finished: bool,
    /// Calls since `stats.pulled` last advanced; see [`PULL_STRIDE`].
    pulls: u32,
}

pub fn ring(sample_rate: SampleRate, channels: ChannelCount) -> (RingHandle, RingSource) {
    let capacity = sample_rate.get() as usize * channels.get() as usize * RING_SECONDS;
    let (producer, consumer) = RingBuffer::<f32>::new(capacity);
    let stats = Arc::new(RingStats {
        underruns: AtomicU64::new(0),
        fill: AtomicUsize::new(0),
        capacity,
        pushed: AtomicU64::new(0),
        pulled: AtomicU64::new(0),
    });
    (
        RingHandle {
            producer,
            stats: stats.clone(),
        },
        RingSource {
            consumer,
            stats,
            sample_rate,
            channels,
            in_underrun: false,
            finished: false,
            pulls: 0,
        },
    )
}

impl Iterator for RingSource {
    type Item = f32;

    #[inline]
    fn next(&mut self) -> Option<f32> {
        if self.finished {
            return None;
        }
        self.pulls += 1;
        if self.pulls == PULL_STRIDE {
            self.pulls = 0;
            self.stats
                .pulled
                .fetch_add(u64::from(PULL_STRIDE), Ordering::Relaxed);
        }
        if let Ok(s) = self.consumer.pop() {
            self.in_underrun = false;
            Some(s)
        } else {
            if self.consumer.is_abandoned() {
                self.finished = true;
                return None;
            }
            if !self.in_underrun {
                self.in_underrun = true;
                self.stats.underruns.fetch_add(1, Ordering::Relaxed);
                // The decode thread only reports `fill` every 1024 samples and may be
                // blocked on a stalled network read for many seconds; stamping 0 here
                // (from the thread that just observed the ring is actually empty) stops
                // the engine's tick() from reading a stale high `fill` and immediately
                // "recovering" while nothing has actually changed.
                self.stats.fill.store(0, Ordering::Relaxed);
            }
            Some(0.0)
        }
    }
}

impl Source for RingSource {
    fn current_span_len(&self) -> Option<usize> {
        None
    }
    fn channels(&self) -> ChannelCount {
        self.channels
    }
    fn sample_rate(&self) -> SampleRate {
        self.sample_rate
    }
    fn total_duration(&self) -> Option<Duration> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::num::NonZero;

    #[test]
    fn underrun_run_increments_underruns_once() {
        let (mut h, mut src) = ring(NonZero::new(100).unwrap(), NonZero::new(1).unwrap());
        h.producer.push(0.5).unwrap();
        assert_eq!(src.next(), Some(0.5));
        assert_eq!(h.stats.underruns.load(Ordering::Relaxed), 0);
        // A run of three consecutive underrun pops must count as one event, not three.
        assert_eq!(src.next(), Some(0.0));
        assert_eq!(src.next(), Some(0.0));
        assert_eq!(src.next(), Some(0.0));
        assert_eq!(h.stats.underruns.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn underrun_zeroes_stale_fill_and_counts_separate_runs() {
        let (mut h, mut src) = ring(NonZero::new(100).unwrap(), NonZero::new(1).unwrap());
        // As if the decode thread reported a near-full ring just before hanging.
        h.stats.fill.store(80, Ordering::Relaxed);
        assert_eq!(src.next(), Some(0.0));
        assert_eq!(h.stats.fill.load(Ordering::Relaxed), 0);
        assert_eq!(h.stats.underruns.load(Ordering::Relaxed), 1);

        // A push+pop ends the run; a second, separate underrun run increments again.
        h.producer.push(0.25).unwrap();
        assert_eq!(src.next(), Some(0.25));
        assert_eq!(src.next(), Some(0.0));
        assert_eq!(h.stats.underruns.load(Ordering::Relaxed), 2);
    }

    /// F1 instrument 7d: `pulled` counts the callback's calls, samples and underrun silence
    /// alike, one stride at a time, and stands still while nobody calls `next()` — a lost output
    /// device. **Fails if** silence is not counted (a starved ring would read as a stalled
    /// device), if the stride is not applied, or if pushes move it.
    #[test]
    fn pulled_counts_every_call_and_stands_still_without_a_consumer() {
        let (mut h, mut src) = ring(NonZero::new(48_000).unwrap(), NonZero::new(1).unwrap());
        for _ in 0..PULL_STRIDE / 2 {
            h.producer.push(0.5).unwrap();
        }
        // Half the stride as samples, half as underrun silence: one advance.
        for _ in 0..PULL_STRIDE {
            src.next();
        }
        assert_eq!(h.stats.underruns.load(Ordering::Relaxed), 1);
        assert_eq!(
            h.stats.pulled.load(Ordering::Relaxed),
            u64::from(PULL_STRIDE)
        );
        // The device stops pulling: the producer fills the ring, `pulled` does not move.
        for _ in 0..PULL_STRIDE * 4 {
            h.producer.push(0.25).unwrap();
        }
        assert_eq!(
            h.stats.pulled.load(Ordering::Relaxed),
            u64::from(PULL_STRIDE)
        );
        // One call short of the next stride: still one advance.
        for _ in 0..PULL_STRIDE - 1 {
            src.next();
        }
        assert_eq!(
            h.stats.pulled.load(Ordering::Relaxed),
            u64::from(PULL_STRIDE)
        );
        src.next();
        assert_eq!(
            h.stats.pulled.load(Ordering::Relaxed),
            2 * u64::from(PULL_STRIDE)
        );
    }

    #[test]
    fn ends_when_producer_dropped_and_drained() {
        let (h, mut src) = ring(NonZero::new(100).unwrap(), NonZero::new(2).unwrap());
        let mut p = h.producer;
        p.push(1.0).unwrap();
        drop(p);
        assert_eq!(src.next(), Some(1.0));
        assert_eq!(src.next(), None);
        assert_eq!(src.next(), None);
    }
}

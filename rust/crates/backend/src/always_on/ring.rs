// SPDX-License-Identifier: GPL-3.0-only
//! Bounded in-memory PCM ring buffer and non-blocking live tap for Always-On mode.
use bytes::Bytes;
use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};
use tokio::sync::mpsc;

pub const DEFAULT_RING_CAPACITY_MS: u64 = 5_000;
const LIVE_TAP_CHANNEL_CAPACITY: usize = 256;

#[derive(Clone, Debug)]
pub struct PcmFrame {
    pub start_unix_ms: u64,
    pub end_unix_ms: u64,
    pub bytes: Bytes,
    pub rms: f64,
}

#[derive(Clone, Debug)]
pub enum LiveTapEvent {
    Pcm(PcmFrame),
    Discontinuity,
    Ended,
}

struct ActiveTap {
    id: u64,
    tx: mpsc::Sender<LiveTapEvent>,
    dropped_frames: Arc<AtomicU64>,
}

struct RingInner {
    capacity_ms: u64,
    frames: VecDeque<PcmFrame>,
    next_tap_id: u64,
    tap: Option<ActiveTap>,
}

pub struct LiveTapGuard {
    id: u64,
    ring: Arc<RollingRing>,
    dropped_frames: Arc<AtomicU64>,
}

impl LiveTapGuard {
    pub fn id(&self) -> u64 {
        self.id
    }

    pub fn dropped_frames(&self) -> u64 {
        self.dropped_frames.load(Ordering::Acquire)
    }

    pub fn detach(self) {
        self.ring.detach_tap(self.id);
    }
}

impl Drop for LiveTapGuard {
    fn drop(&mut self) {
        self.ring.detach_tap(self.id);
    }
}

pub struct RollingRing {
    inner: Mutex<RingInner>,
}

impl RollingRing {
    pub fn new(capacity_ms: u64) -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(RingInner {
                capacity_ms: capacity_ms.max(500),
                frames: VecDeque::new(),
                next_tap_id: 1,
                tap: None,
            }),
        })
    }

    /// Push a newly captured PCM frame into the rolling pre-roll ring and
    /// non-blockingly forward it to any attached live mark tap.
    pub fn push(&self, frame: PcmFrame) {
        let mut inner = self.inner.lock().unwrap();
        if let Some(tap) = &inner.tap {
            match tap.tx.try_send(LiveTapEvent::Pcm(frame.clone())) {
                Ok(()) => {}
                Err(mpsc::error::TrySendError::Full(_)) => {
                    tap.dropped_frames.fetch_add(1, Ordering::Relaxed);
                }
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    inner.tap = None;
                }
            }
        }
        let cutoff = frame.end_unix_ms.saturating_sub(inner.capacity_ms);
        inner.frames.push_back(frame);
        while inner
            .frames
            .front()
            .is_some_and(|oldest| oldest.end_unix_ms <= cutoff)
        {
            inner.frames.pop_front();
        }
    }

    pub fn notify_discontinuity(&self) {
        let mut inner = self.inner.lock().unwrap();
        if let Some(tap) = &inner.tap
            && let Err(mpsc::error::TrySendError::Closed(_)) =
                tap.tx.try_send(LiveTapEvent::Discontinuity)
        {
            inner.tap = None;
        }
    }

    pub fn notify_stream_ended(&self) {
        let mut inner = self.inner.lock().unwrap();
        if let Some(tap) = inner.tap.take() {
            let _ = tap.tx.try_send(LiveTapEvent::Ended);
        }
    }

    /// Atomically snapshot up to `preroll_ms` of trailing PCM frames and attach
    /// a live tap under one lock so there is zero gap and zero duplicate frame.
    pub fn attach_tap(
        self: &Arc<Self>,
        preroll_ms: u64,
    ) -> (LiveTapGuard, Vec<PcmFrame>, mpsc::Receiver<LiveTapEvent>) {
        let (tx, rx) = mpsc::channel(LIVE_TAP_CHANNEL_CAPACITY);
        let dropped_frames = Arc::new(AtomicU64::new(0));
        let mut inner = self.inner.lock().unwrap();
        let id = inner.next_tap_id;
        inner.next_tap_id = inner.next_tap_id.wrapping_add(1).max(1);
        let preroll = if preroll_ms == 0 {
            Vec::new()
        } else if let Some(latest_end) = inner.frames.back().map(|f| f.end_unix_ms) {
            let cutoff = latest_end.saturating_sub(preroll_ms);
            inner
                .frames
                .iter()
                .filter(|frame| frame.end_unix_ms > cutoff)
                .cloned()
                .collect()
        } else {
            Vec::new()
        };
        inner.tap = Some(ActiveTap {
            id,
            tx,
            dropped_frames: Arc::clone(&dropped_frames),
        });
        let guard = LiveTapGuard {
            id,
            ring: Arc::clone(self),
            dropped_frames,
        };
        (guard, preroll, rx)
    }

    pub fn detach_tap(&self, id: u64) {
        let mut inner = self.inner.lock().unwrap();
        if inner.tap.as_ref().is_some_and(|tap| tap.id == id) {
            inner.tap = None;
        }
    }

    /// Wipe all buffered audio from RAM (called on Pause/Suspend/Disable/Clear).
    pub fn clear(&self) {
        let mut inner = self.inner.lock().unwrap();
        inner.frames.clear();
    }

    pub fn latest_end_unix_ms(&self) -> Option<u64> {
        self.inner
            .lock()
            .unwrap()
            .frames
            .back()
            .map(|f| f.end_unix_ms)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(start_ms: u64, len_ms: u64, value: u8) -> PcmFrame {
        PcmFrame {
            start_unix_ms: start_ms,
            end_unix_ms: start_ms + len_ms,
            bytes: Bytes::from(vec![value; (len_ms * 32) as usize]),
            rms: 0.1,
        }
    }

    #[test]
    fn attach_tap_snapshots_preroll_with_zero_gap_or_duplicate() {
        let ring = RollingRing::new(1_000);
        for i in 0..10u64 {
            ring.push(frame(1_000 + i * 40, 40, i as u8));
        }
        let (_guard, preroll, mut rx) = ring.attach_tap(150);
        // Latest end is 1400; cutoff is 1250 -> frames ending at 1280, 1320, 1360, 1400 (4 frames).
        assert_eq!(preroll.len(), 4);
        assert_eq!(preroll[0].start_unix_ms, 1_240);
        assert_eq!(preroll.last().unwrap().end_unix_ms, 1_400);

        ring.push(frame(1_400, 40, 10));
        let next = rx.try_recv().unwrap();
        let LiveTapEvent::Pcm(live) = next else {
            panic!("expected live pcm");
        };
        assert_eq!(live.start_unix_ms, 1_400);
        assert_eq!(live.end_unix_ms, 1_440);
    }

    #[test]
    fn ring_trims_old_frames_and_clears_ram() {
        let ring = RollingRing::new(500);
        for i in 0..30u64 {
            ring.push(frame(i * 40, 40, 1));
        }
        let (_guard, preroll, _rx) = ring.attach_tap(10_000);
        let total_ms: u64 = preroll
            .iter()
            .map(|f| f.end_unix_ms - f.start_unix_ms)
            .sum();
        assert!(total_ms <= 540, "ring should stay bounded, got {total_ms}ms");
        ring.clear();
        assert_eq!(ring.latest_end_unix_ms(), None);
    }
}

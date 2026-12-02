// SPDX-License-Identifier: GPL-3.0-only
//! Serialize claim, AX capture, posting and observation handoff. Snapshots
//! can replay unclaimed work while the final-paste fence survives resync.
use serde_json::Value;
use std::collections::VecDeque;

pub const PASTE_QUEUE_CAPACITY: usize = 64;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WindowId<E = u32> {
    Cg(u32),
    Ax(E),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Foreground<E = u32> {
    pub pid: i32,
    pub window: WindowId<E>,
}

impl<E> Foreground<E> {
    pub fn cg(pid: i32, window_id: u32) -> Self {
        Self {
            pid,
            window: WindowId::Cg(window_id),
        }
    }

    pub fn ax(pid: i32, window: E) -> Self {
        Self {
            pid,
            window: WindowId::Ax(window),
        }
    }

    pub fn matches(&self, other: &Self, equal: &impl Fn(&E, &E) -> bool) -> bool {
        self.pid == other.pid
            && match (&self.window, &other.window) {
                (WindowId::Cg(a), WindowId::Cg(b)) => a == b,
                (WindowId::Ax(a), WindowId::Ax(b)) => equal(a, b),
                _ => false,
            }
    }
}

pub enum TargetBinding<E> {
    Blocked(&'static str),
    AxTextElement {
        foreground: Foreground<E>,
        element_ref: E,
    },
    PidAndWindow(Foreground<E>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PasteTransport {
    Directed(i32),
    Global,
}

impl<E> TargetBinding<E> {
    pub fn transport(
        &self,
        mut current: impl FnMut() -> Self,
        equal: impl Fn(&E, &E) -> bool,
        needs_global: impl FnOnce(i32) -> bool,
    ) -> Result<PasteTransport, &'static str> {
        let expected_pid = match self {
            Self::Blocked(reason) => return Err(reason),
            Self::AxTextElement { foreground, .. } | Self::PidAndWindow(foreground) => {
                foreground.pid
            }
        };
        let verify = |actual| match (self, actual) {
            (_, Self::Blocked(reason)) => Err(reason),
            (
                Self::AxTextElement {
                    foreground,
                    element_ref,
                },
                Self::AxTextElement {
                    foreground: actual,
                    element_ref: focused,
                },
            ) if foreground.matches(&actual, &equal) && equal(element_ref, &focused) => Ok(()),
            (Self::PidAndWindow(bound), Self::PidAndWindow(actual))
                if bound.matches(&actual, &equal) =>
            {
                Ok(())
            }
            _ => Err("Paste target changed"),
        };
        verify(current())?;
        if needs_global(expected_pid) {
            verify(current())?;
            Ok(PasteTransport::Global)
        } else {
            Ok(PasteTransport::Directed(expected_pid))
        }
    }
}

pub fn ordered_pending_pastes(pastes: &Value) -> Vec<&Value> {
    let mut ordered: Vec<_> = pastes.as_array().into_iter().flatten().collect();
    ordered.sort_unstable_by(|a, b| {
        let key = |value: &Value| value["paste_seq"].as_u64().unwrap_or(0);
        key(a)
            .cmp(&key(b))
            .then_with(|| a["token"].as_str().cmp(&b["token"].as_str()))
    });
    ordered
}

/// Only one final delivery is admitted per backend generation. Keep the fence
/// across resync and cancellation, including claims with a lost response.
#[derive(Default)]
pub struct FinalPasteFence(Option<u64>);
impl FinalPasteFence {
    pub fn claim(&mut self, generation: u64) -> bool {
        if self.0.is_some_and(|last| generation <= last) {
            return false;
        }
        self.0 = Some(generation);
        true
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Delivery {
    pub token: String,
    pub epoch: u64,
    pub generation: u64,
    pub final_paste: bool,
}
#[derive(Default)]
pub struct PasteLane {
    active: Option<Delivery>,
    queued: VecDeque<Delivery>,
}
impl PasteLane {
    pub fn has_work(&self) -> bool {
        self.active.is_some() || !self.queued.is_empty()
    }
    pub fn enqueue(&mut self, delivery: Delivery) -> Result<(), &'static str> {
        if self
            .active
            .as_ref()
            .is_some_and(|active| active.token == delivery.token)
            || self
                .queued
                .iter()
                .any(|queued| queued.token == delivery.token)
        {
            return Ok(());
        }
        if self.queued.len() >= PASTE_QUEUE_CAPACITY {
            return Err("Paste delivery queue is full");
        }
        self.queued.push_back(delivery);
        Ok(())
    }
    pub fn next(&mut self, epoch: u64, generation: u64) -> Option<Delivery> {
        if self.active.is_some() {
            return None;
        }
        while let Some(delivery) = self.queued.pop_front() {
            if delivery.epoch == epoch && delivery.generation == generation {
                self.active = Some(delivery.clone());
                return Some(delivery);
            }
        }
        None
    }
    pub fn complete(&mut self, delivery: &Delivery) {
        if self.active.as_ref() == Some(delivery) {
            self.active = None;
        }
    }
    pub fn clear(&mut self) {
        self.active = None;
        self.queued.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn job(token: &str, epoch: u64, generation: u64) -> Delivery {
        Delivery {
            token: token.into(),
            epoch,
            generation,
            final_paste: true,
        }
    }
    #[test]
    fn asynchronous_capture_preserves_single_claim_and_fifo() {
        let mut lane = PasteLane::default();
        lane.enqueue(job("first", 1, 7)).unwrap();
        let first = lane.next(1, 7).unwrap();
        lane.enqueue(job("second", 1, 7)).unwrap();
        lane.enqueue(job("third", 1, 7)).unwrap();
        assert_eq!(lane.next(1, 7), None);
        lane.complete(&first);
        let second = lane.next(1, 7).unwrap();
        assert_eq!(second.token, "second");
        lane.complete(&first); // A delayed duplicate cannot complete second.
        assert_eq!(lane.next(1, 7), None);
        lane.complete(&second);
        assert_eq!(lane.next(1, 7).unwrap().token, "third");
    }
    #[test]
    fn cancellation_isolates_queued_and_late_active_work() {
        let mut lane = PasteLane::default();
        lane.enqueue(job("old", 1, 7)).unwrap();
        let old = lane.next(1, 7).unwrap();
        assert!(lane.has_work());
        lane.clear();
        assert!(!lane.has_work());
        lane.enqueue(job("new", 3, 8)).unwrap();
        let new = lane.next(3, 8).unwrap();
        lane.complete(&old);
        assert_eq!(lane.next(3, 8), None);
        lane.complete(&new);
        lane.enqueue(job("late-old", 1, 7)).unwrap();
        assert_eq!(lane.next(3, 8), None);
    }
    #[test]
    fn repeated_resync_is_deduplicated_and_overflow_is_bounded() {
        let mut lane = PasteLane::default();
        for _ in 0..100 {
            lane.enqueue(job("one", 1, 7)).unwrap();
        }
        assert_eq!(lane.queued.len(), 1);
        for index in 1..PASTE_QUEUE_CAPACITY {
            lane.enqueue(job(&index.to_string(), 1, 7)).unwrap();
        }
        assert!(lane.enqueue(job("overflow", 1, 7)).is_err());
        assert_eq!(lane.queued.len(), PASTE_QUEUE_CAPACITY);
    }
}

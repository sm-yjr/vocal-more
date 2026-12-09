// SPDX-License-Identifier: GPL-3.0-only
//! Lightweight AppKit termination helper without private class method swizzling.
use super::catch_callback_unwind;
use crate::bridge::CommandSink;
use anyhow::Result;
use block2::RcBlock;
use objc2::{MainThreadMarker, msg_send, rc::Retained, runtime::AnyObject};
use objc2_app_kit::NSApplication;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

/// Coordinates clean application termination after a bounded shutdown flush.
pub struct TerminationGate {
    _main_thread: MainThreadMarker,
    finished: Arc<AtomicBool>,
}

impl TerminationGate {
    pub fn install(mtm: MainThreadMarker, _commands: CommandSink) -> Result<Self> {
        Ok(Self {
            _main_thread: mtm,
            finished: Arc::new(AtomicBool::new(false)),
        })
    }

    pub fn is_waiting(&self) -> bool {
        false
    }

    /// Initiate standard AppKit termination on the next main-queue turn so this
    /// may safely be called while GPUI's App is borrowed. Repeated calls are no-ops.
    pub fn finish(&mut self) -> Result<()> {
        if self.finished.swap(true, Ordering::AcqRel) {
            return Ok(());
        }
        let operation = RcBlock::new(sendable_callback(|| {
            catch_callback_unwind(|| {
                let mtm = MainThreadMarker::new().expect("termination runs on the main thread");
                NSApplication::sharedApplication(mtm).terminate(None);
            });
        }));
        unsafe {
            let queue: Retained<AnyObject> =
                msg_send![super::class(c"NSOperationQueue"), mainQueue];
            let _: () = msg_send![&*queue, addOperationWithBlock: &*operation];
        }
        Ok(())
    }
}

fn sendable_callback<F: Send + Sync>(callback: F) -> F {
    callback
}

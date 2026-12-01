// SPDX-License-Identifier: GPL-3.0-only
//! One ordinary thread owns the native stream and the optional stopped graph.
use super::*;
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::time::Instant;

const IDLE_RETENTION: Duration = Duration::from_secs(30 * 60);
const VOICE_PROCESSING_RETENTION: Duration = Duration::from_secs(5 * 60);

pub(super) struct Capture {
    pub lease: NativeLease,
    pub wake: SessionWake,
    pub dsp: Dsp,
    pub device: Option<DeviceOptions>,
    pub tx: mpsc::Sender<Input>,
    pub stop: CancellationToken,
    pub cancel: CancellationToken,
    pub startup_deadline: tokio::time::Instant,
}
enum Command {
    Prepare(Dsp, Option<DeviceOptions>),
    Capture(Capture),
}
pub(super) struct Worker {
    tx: SyncSender<Command>,
    preparing: Arc<AtomicBool>,
    closed: CancellationToken,
}
impl Worker {
    pub fn new(symbols: Arc<NativeSymbols>) -> Result<Self> {
        // At most one prepare plus one admitted recording, including during a
        // stalled prepare. A recording's existing startup deadline still wins.
        let (tx, rx) = sync_channel(2);
        let preparing = Arc::new(AtomicBool::new(false));
        let closed = CancellationToken::new();
        let flag = preparing.clone();
        let stop = closed.clone();
        std::thread::Builder::new()
            .name("vocal-more-native-owner".into())
            .spawn(move || run(&symbols, rx, &flag, &stop))?;
        Ok(Self {
            tx,
            preparing,
            closed,
        })
    }
    pub fn prepare(&self, dsp: Dsp, device: Option<DeviceOptions>) -> Result<bool> {
        if self.preparing.swap(true, Ordering::AcqRel) {
            return Ok(false);
        }
        if self.tx.try_send(Command::Prepare(dsp, device)).is_err() {
            self.preparing.store(false, Ordering::Release);
            return Ok(false);
        }
        Ok(true)
    }
    pub fn capture(&self, request: Capture) -> Result<()> {
        self.tx
            .try_send(Command::Capture(request))
            .map_err(|_| anyhow::anyhow!("native owner is unavailable or busy"))
    }
}
impl Drop for Worker {
    fn drop(&mut self) {
        // No join on the command/UI thread. Dropping the only sender wakes an
        // idle owner; an in-flight native call rejects publication on return.
        self.closed.cancel();
    }
}

enum Route {
    Watched(u64),
    Enumerated(Value),
    Unknown,
}

impl Route {
    fn read(symbols: &NativeSymbols) -> Self {
        if let (Some(epoch), Some(_)) = (symbols.route_epoch, symbols.route_matches) {
            let epoch = unsafe { epoch() };
            if epoch != 0 {
                return Self::Watched(epoch);
            }
        }
        match symbols.devices() {
            Ok(devices) if !devices.is_null() => Self::Enumerated(devices),
            _ => Self::Unknown,
        }
    }

    fn matches(&self, current: &Self, handle: &Handle<'_>) -> bool {
        match (self, current) {
            (Self::Watched(old), Self::Watched(new)) if old == new => {
                let symbols = handle.symbols;
                // A stable epoch skips enumeration. Still check this device's
                // UID and channels, which can change without a list notification.
                unsafe {
                    symbols.route_matches.unwrap()(handle.raw)
                        && symbols.route_epoch.unwrap()() == *new
                }
            }
            (Self::Enumerated(old), Self::Enumerated(new)) => old == new,
            _ => false,
        }
    }
}

struct Warm<'a> {
    handle: Handle<'a>,
    dsp: Dsp,
    device: Option<DeviceOptions>,
    route: Route,
    retained_at: Instant,
}
impl Warm<'_> {
    fn remaining(&self) -> Duration {
        let retention = if self.device.as_ref().is_none_or(|d| d.voice_processing) {
            VOICE_PROCESSING_RETENTION
        } else {
            IDLE_RETENTION
        };
        retention.saturating_sub(self.retained_at.elapsed())
    }

    fn matches(&self, dsp: &Dsp, device: &Option<DeviceOptions>, route: &Route) -> bool {
        &self.dsp == dsp
            && &self.device == device
            && !self.remaining().is_zero()
            && self.route.matches(route, &self.handle)
    }
}

fn run(
    symbols: &NativeSymbols,
    rx: Receiver<Command>,
    preparing: &AtomicBool,
    closed: &CancellationToken,
) {
    let mut warm: Option<Warm<'_>> = None;
    loop {
        let wait = warm.as_ref().map_or(IDLE_RETENTION, Warm::remaining);
        let command = match rx.recv_timeout(wait) {
            Ok(command) => command,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                warm = None;
                symbols.set_warm(false);
                continue;
            }
            Err(_) => break,
        };
        if closed.is_cancelled() {
            break;
        }
        match command {
            Command::Prepare(dsp, device) => {
                if !symbols.busy.load(Ordering::Acquire)
                    && !symbols.quarantined.load(Ordering::Acquire)
                {
                    let mut route = Route::read(symbols);
                    if warm
                        .as_ref()
                        .is_none_or(|w| !w.matches(&dsp, &device, &route))
                    {
                        if warm.take().is_some() {
                            route = Route::read(symbols);
                        }
                        let result = (|| -> Result<Warm<'_>> {
                            ensure!(
                                !symbols.quarantined.load(Ordering::Acquire),
                                "native cleanup failed"
                            );
                            ensure!(
                                symbols
                                    .authorization
                                    .is_some_and(|call| unsafe { call() } == 3),
                                "microphone is not authorized"
                            );
                            let handle = create_handle(symbols, &dsp, device.as_ref())?;
                            if closed.is_cancelled() {
                                bail!("audio owner closed");
                            }
                            let mut error = [0 as c_char; 512];
                            let code = unsafe {
                                symbols.prepare.unwrap()(
                                    handle.raw,
                                    error.as_mut_ptr(),
                                    error.len(),
                                )
                            };
                            ensure!(code == 0, "native graph preparation failed");
                            Ok(Warm {
                                handle,
                                dsp,
                                device,
                                route,
                                retained_at: Instant::now(),
                            })
                        })();
                        if let Ok(prepared) = result
                            && !closed.is_cancelled()
                        {
                            warm = Some(prepared);
                        }
                    }
                }
                symbols.set_warm(warm.is_some());
                preparing.store(false, Ordering::Release);
            }
            Command::Capture(request) => {
                // The lease remains owned until capture AND teardown finish.
                // A caller timing out only cancels; it never destroys our handle.
                let mut discontinuity = false;
                let result = (|| -> Result<()> {
                    if request.cancel.is_cancelled() {
                        return Ok(());
                    }
                    if request.stop.is_cancelled() {
                        return Ok(());
                    }
                    let mut route = if symbols.supports_reuse() {
                        Route::read(symbols)
                    } else {
                        Route::Unknown
                    };
                    if warm
                        .as_ref()
                        .is_some_and(|w| !w.matches(&request.dsp, &request.device, &route))
                    {
                        warm = None;
                        route = Route::read(symbols);
                    }
                    symbols.begin_session();
                    ensure!(
                        !symbols.quarantined.load(Ordering::Acquire),
                        "native cleanup failed; restart host"
                    );
                    if request.cancel.is_cancelled() || request.stop.is_cancelled() {
                        return Ok(());
                    }
                    let mut reused = warm.is_some();
                    let mut handle = match warm.take() {
                        Some(warm) => warm.handle,
                        None => create_handle(symbols, &request.dsp, request.device.as_ref())?,
                    };
                    handle.session_success = Some(!request.wake.deadline_exceeded());
                    if request.cancel.is_cancelled()
                        || request.stop.is_cancelled()
                        || closed.is_cancelled()
                    {
                        return handle.close_cold(symbols.finish_drain);
                    }
                    let reusable = {
                        let mut retried = false;
                        loop {
                            let captured =
                                capture(&mut handle, &request, reused, &mut discontinuity);
                            handle.session_success =
                                Some(captured.is_ok() && !request.wake.deadline_exceeded());
                            match captured? {
                                CaptureEnd::Closed => break false,
                                CaptureEnd::Warm => break true,
                                CaptureEnd::RetryRoute => {
                                    handle.session_success = Some(false);
                                    ensure!(
                                        !retried,
                                        "native audio route changed during cold rebuild"
                                    );
                                    handle.close_cold(symbols.finish_drain)?;
                                    drop(handle);
                                    if request.cancel.is_cancelled()
                                        || request.stop.is_cancelled()
                                        || closed.is_cancelled()
                                    {
                                        return Ok(());
                                    }
                                    ensure!(
                                        tokio::time::Instant::now() < request.startup_deadline,
                                        "native audio route changed after the startup budget"
                                    );
                                    route = if symbols.supports_reuse() {
                                        Route::read(symbols)
                                    } else {
                                        Route::Unknown
                                    };
                                    ensure!(
                                        tokio::time::Instant::now() < request.startup_deadline,
                                        "native audio route changed after the startup budget"
                                    );
                                    symbols.begin_session();
                                    handle = create_handle(
                                        symbols,
                                        &request.dsp,
                                        request.device.as_ref(),
                                    )?;
                                    handle.session_success = Some(false);
                                    if tokio::time::Instant::now() >= request.startup_deadline
                                        || request.cancel.is_cancelled()
                                        || request.stop.is_cancelled()
                                        || closed.is_cancelled()
                                    {
                                        return handle.close_cold(symbols.finish_drain);
                                    }
                                    reused = false;
                                    retried = true;
                                }
                            }
                        }
                    };
                    let success = !request.wake.deadline_exceeded();
                    if reusable
                        && success
                        && request.stop.is_cancelled()
                        && !request.cancel.is_cancelled()
                        && !closed.is_cancelled()
                        && symbols.controls.lock().unwrap().dsp.is_none()
                    {
                        // Drain reached EOS and removed the tap. A resumed
                        // session resets queues, converter and stateful DSP.
                        symbols.finish_session(true, Some(symbols.snapshot(handle.raw)));
                        handle.session_success = None;
                        warm = Some(Warm {
                            handle,
                            dsp: request.dsp.clone(),
                            device: request.device.clone(),
                            route,
                            retained_at: Instant::now(),
                        });
                    } else {
                        handle.close_cold(symbols.finish_drain)?;
                    }
                    Ok(())
                })();
                symbols.finish_session(result.is_ok() && !request.wake.deadline_exceeded(), None);
                symbols.set_warm(warm.is_some());
                drop(request.lease);
                match result {
                    Ok(()) => {
                        let _ = request.tx.blocking_send(Input::Finish { discontinuity });
                    }
                    Err(error) => {
                        let _ = request.tx.blocking_send(Input::Fault {
                            error: error.to_string(),
                            discontinuity,
                        });
                    }
                }
            }
        }
    }
}

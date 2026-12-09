// SPDX-License-Identifier: GPL-3.0-only
//! One ordinary thread owns the native stream and the optional stopped graph.
use super::*;
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::time::Instant;

const IDLE_RETENTION: Duration = Duration::from_secs(30 * 60);
const VOICE_PROCESSING_RETENTION: Duration = Duration::from_secs(5 * 60);
const STANDBY_IDLE_TIMEOUT: Duration = Duration::from_secs(90);

pub(super) struct Capture {
    pub wake: SessionWake,
    pub dsp: Dsp,
    pub device: Option<DeviceOptions>,
    pub include_preroll: bool,
    pub stop: CancellationToken,
    pub cancel: CancellationToken,
    pub startup_deadline: tokio::time::Instant,
}
enum Command {
    Prepare(Dsp, Option<DeviceOptions>),
    ReconcileStandby,
    Capture(Capture, NativeLease, mpsc::Sender<Input>),
}
#[derive(Default)]
struct InProcessStandbyDesired {
    suspended: bool,
    policy: Option<(Dsp, DeviceOptions, u32)>,
    release_waiters: Vec<SyncSender<Result<()>>>,
    version: u64,
}
pub(super) struct Worker {
    tx: SyncSender<Command>,
    preparing: Arc<AtomicBool>,
    standby_desired: Arc<Mutex<InProcessStandbyDesired>>,
    closed: CancellationToken,
}
impl Worker {
    pub fn new(symbols: Arc<NativeSymbols>) -> Result<Self> {
        // At most one prepare/standby plus one admitted recording/release.
        let (tx, rx) = sync_channel(4);
        let preparing = Arc::new(AtomicBool::new(false));
        let standby_desired = Arc::new(Mutex::new(InProcessStandbyDesired::default()));
        let closed = CancellationToken::new();
        let flag = preparing.clone();
        let desired = standby_desired.clone();
        let stop = closed.clone();
        std::thread::Builder::new()
            .name("vocal-more-native-owner".into())
            .spawn(move || run(&symbols, rx, &flag, &desired, &stop))?;
        Ok(Self {
            tx,
            preparing,
            standby_desired,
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
    pub fn enter_standby(&self, dsp: Dsp, device: DeviceOptions, preroll_ms: u32) -> Result<bool> {
        if self.closed.is_cancelled() {
            return Ok(false);
        }
        {
            let mut desired = self.standby_desired.lock().unwrap();
            desired.suspended = false;
            desired.policy = Some((dsp, device, preroll_ms));
            desired.version = desired.version.wrapping_add(1);
        }
        let _ = self.tx.try_send(Command::ReconcileStandby);
        Ok(true)
    }
    pub fn release_standby(&self) -> Result<()> {
        if self.closed.is_cancelled() {
            return Ok(());
        }
        let (tx, rx) = sync_channel(1);
        {
            let mut desired = self.standby_desired.lock().unwrap();
            desired.suspended = true;
            desired.policy = None;
            desired.version = desired.version.wrapping_add(1);
            desired.release_waiters.push(tx);
        }
        let _ = self.tx.try_send(Command::ReconcileStandby);
        rx.recv_timeout(Duration::from_secs(2))
            .map_err(|_| anyhow::anyhow!("native standby release timed out"))?
    }
    pub fn capture(
        &self,
        request: Capture,
        lease: NativeLease,
        tx: mpsc::Sender<Input>,
    ) -> Result<()> {
        self.tx
            .try_send(Command::Capture(request, lease, tx))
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

struct Standby<'a> {
    handle: Handle<'a>,
    device: DeviceOptions,
    route: Route,
    preroll_ms: u32,
    armed_at: Instant,
    idle_timeout: Duration,
}

impl Standby<'_> {
    fn remaining(&self) -> Duration {
        self.idle_timeout.saturating_sub(self.armed_at.elapsed())
    }

    fn healthy(&self) -> bool {
        self.handle
            .symbols
            .standby_healthy
            .is_some_and(|check| unsafe { check(self.handle.raw) })
    }

    fn matches(&self, device: &DeviceOptions, route: &Route) -> bool {
        !device.voice_processing
            && &self.device == device
            && !self.remaining().is_zero()
            && self.healthy()
            && self.route.matches(route, &self.handle)
    }
}

fn static_standby_reason(bytes: &[c_char]) -> &'static str {
    let raw = unsafe { std::ffi::CStr::from_ptr(bytes.as_ptr()) }
        .to_str()
        .unwrap_or("");
    match raw {
        "eligible" => "eligible",
        "bluetooth_input" => "bluetooth_input",
        "virtual_or_aggregate_input" => "virtual_or_aggregate_input",
        "device_unavailable" => "device_unavailable",
        "unsupported_format" => "unsupported_format",
        "voice_processing" => "voice_processing",
        _ => "bypassed",
    }
}

pub(super) struct Engine<'a> {
    symbols: &'a NativeSymbols,
    warm: Option<Warm<'a>>,
    standby: Option<Standby<'a>>,
}

impl<'a> Engine<'a> {
    pub fn new(symbols: &'a NativeSymbols) -> Self {
        Self {
            symbols,
            warm: None,
            standby: None,
        }
    }

    pub fn idle_wait(&self) -> Option<Duration> {
        if let Some(standby) = &self.standby {
            return Some(standby.remaining());
        }
        self.warm.as_ref().map(Warm::remaining)
    }

    pub fn release_standby(&mut self, reason: &'static str) -> Result<()> {
        let result = if let Some(mut standby) = self.standby.take() {
            standby.handle.release_standby()
        } else {
            Ok(())
        };
        self.symbols.set_standby("inactive", Some(reason));
        result
    }

    pub fn enter_standby(
        &mut self,
        dsp: Dsp,
        device: DeviceOptions,
        preroll_ms: u32,
        closed: &CancellationToken,
    ) -> Result<bool> {
        let symbols = self.symbols;
        if device.voice_processing {
            let _ = self.release_standby("voice_processing");
            symbols.set_standby("bypassed", Some("voice_processing"));
            return Ok(false);
        }
        if !symbols.supports_standby() {
            symbols.set_standby("unsupported", None);
            return Ok(false);
        }
        let route = Route::read(symbols);
        if let Some(standby) = &mut self.standby
            && standby.preroll_ms == preroll_ms
            && standby.matches(&device, &route)
        {
            standby.armed_at = Instant::now();
            symbols.set_standby("ready", Some("eligible"));
            return Ok(true);
        }
        if let Some(mut old) = self.standby.take() {
            old.handle.release_standby()?;
        }
        self.warm = None;
        symbols.set_warm(false);

        ensure!(
            !symbols.quarantined.load(Ordering::Acquire),
            "native cleanup failed"
        );
        let auth_status = symbols
            .authorization
            .map(|call| unsafe { call() })
            .unwrap_or(0);
        if auth_status != 3 {
            symbols.set_standby("bypassed", Some("permission_required"));
            return Ok(false);
        }
        if closed.is_cancelled() {
            return Ok(false);
        }

        symbols.set_standby("arming", None);
        let route = Route::read(symbols);
        let handle = create_handle(symbols, &dsp, Some(&device))?;
        if closed.is_cancelled() {
            return Ok(false);
        }
        let mut error = [0 as c_char; 512];
        let code = unsafe {
            symbols.enter_standby.unwrap()(handle.raw, preroll_ms, error.as_mut_ptr(), error.len())
        };
        match code {
            0 => {
                if closed.is_cancelled() {
                    let mut handle = handle;
                    let _ = handle.release_standby();
                    symbols.set_standby("inactive", None);
                    return Ok(false);
                }
                self.standby = Some(Standby {
                    handle,
                    device,
                    route,
                    preroll_ms,
                    armed_at: Instant::now(),
                    idle_timeout: STANDBY_IDLE_TIMEOUT,
                });
                symbols.set_standby("ready", Some("eligible"));
                Ok(true)
            }
            1 => {
                // Soft bypass (e.g. Bluetooth or virtual/aggregate input).
                let reason = static_standby_reason(&error);
                drop(handle);
                symbols.set_standby("bypassed", Some(reason));
                // Keep a stopped prepared graph ready for non-standby routes.
                self.prepare(dsp, Some(device), closed);
                Ok(false)
            }
            _ => {
                drop(handle);
                symbols.set_standby("inactive", Some("failed"));
                bail!("native audio standby failed");
            }
        }
    }

    pub fn on_idle_timeout(&mut self) -> bool {
        let mut expired_standby = false;
        if self
            .standby
            .as_ref()
            .is_some_and(|s| s.remaining().is_zero())
        {
            let _ = self.release_standby("idle_timeout");
            expired_standby = true;
        }
        if self.warm.as_ref().is_some_and(|w| w.remaining().is_zero()) {
            self.warm = None;
            self.symbols.set_warm(false);
        }
        expired_standby
    }

    pub fn prepare(
        &mut self,
        dsp: Dsp,
        device: Option<DeviceOptions>,
        closed: &CancellationToken,
    ) -> bool {
        let symbols = self.symbols;
        let mut route = Route::read(symbols);
        if self
            .warm
            .as_ref()
            .is_none_or(|w| !w.matches(&dsp, &device, &route))
        {
            if self.warm.take().is_some() {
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
                    symbols.prepare.unwrap()(handle.raw, error.as_mut_ptr(), error.len())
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
                self.warm = Some(prepared);
            }
        }
        symbols.set_warm(self.warm.is_some());
        self.warm.is_some()
    }

    pub fn record(
        &mut self,
        request: &Capture,
        closed: &CancellationToken,
        mut emit: impl FnMut(Input) -> bool,
    ) -> Result<()> {
        let symbols = self.symbols;
        let result = (|| {
            if request.cancel.is_cancelled() {
                return Ok(());
            }
            if request.stop.is_cancelled() {
                return Ok(());
            }
            let mut route = if symbols.supports_reuse() || symbols.supports_standby() {
                Route::read(symbols)
            } else {
                Route::Unknown
            };
            let standby_handle = if let Some(ref device) = request.device
                && self
                    .standby
                    .as_ref()
                    .is_some_and(|s| s.matches(device, &route))
            {
                self.standby.take().map(|s| s.handle)
            } else {
                if let Some(mut stale) = self.standby.take() {
                    stale.handle.release_standby()?;
                    symbols.set_standby("inactive", None);
                    route = Route::read(symbols);
                }
                None
            };
            if standby_handle.is_none()
                && self
                    .warm
                    .as_ref()
                    .is_some_and(|w| !w.matches(&request.dsp, &request.device, &route))
            {
                self.warm = None;
                symbols.set_warm(false);
                route = Route::read(symbols);
            }
            symbols.begin_session();
            ensure!(
                !symbols.quarantined.load(Ordering::Acquire),
                "native cleanup failed; restart host"
            );
            if request.cancel.is_cancelled() || request.stop.is_cancelled() {
                if let Some(mut handle) = standby_handle {
                    handle.release_standby()?;
                }
                return Ok(());
            }
            let (mut mode, mut handle) = if let Some(handle) = standby_handle {
                (
                    CaptureStart::StandbyPromote {
                        include_preroll: request.include_preroll,
                    },
                    handle,
                )
            } else if let Some(warm) = self.warm.take() {
                (CaptureStart::WarmResume, warm.handle)
            } else {
                (
                    CaptureStart::Cold,
                    create_handle(symbols, &request.dsp, request.device.as_ref())?,
                )
            };
            handle.session_success = Some(!request.wake.deadline_exceeded());
            if request.cancel.is_cancelled() || request.stop.is_cancelled() || closed.is_cancelled()
            {
                return handle.close_cold(symbols.finish_drain);
            }
            let reusable = {
                let mut retried = false;
                loop {
                    let captured = capture(&mut handle, request, mode, &mut emit);
                    handle.session_success =
                        Some(captured.is_ok() && !request.wake.deadline_exceeded());
                    match captured? {
                        CaptureEnd::Closed => break false,
                        CaptureEnd::Warm => break true,
                        CaptureEnd::RetryRoute => {
                            handle.session_success = Some(false);
                            ensure!(!retried, "native audio route changed during cold rebuild");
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
                            handle = create_handle(symbols, &request.dsp, request.device.as_ref())?;
                            handle.session_success = Some(false);
                            if tokio::time::Instant::now() >= request.startup_deadline
                                || request.cancel.is_cancelled()
                                || request.stop.is_cancelled()
                                || closed.is_cancelled()
                            {
                                return handle.close_cold(symbols.finish_drain);
                            }
                            mode = CaptureStart::Cold;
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
                self.warm = Some(Warm {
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
        if self.standby.is_none() {
            symbols.set_standby("inactive", None);
        }
        symbols.set_warm(self.warm.is_some());
        result
    }
}

fn reconcile_in_process_standby(
    engine: &mut Engine<'_>,
    symbols: &NativeSymbols,
    desired: &Mutex<InProcessStandbyDesired>,
    closed: &CancellationToken,
    last_version: &mut u64,
    allow_rearm_same_version: bool,
) {
    loop {
        let (suspended, policy, version, has_waiters) = {
            let guard = desired.lock().unwrap();
            (
                guard.suspended,
                guard.policy.clone(),
                guard.version,
                !guard.release_waiters.is_empty(),
            )
        };
        if suspended {
            let result = engine.release_standby("released");
            if has_waiters {
                let waiters = {
                    let mut guard = desired.lock().unwrap();
                    if guard.suspended {
                        std::mem::take(&mut guard.release_waiters)
                    } else {
                        Vec::new()
                    }
                };
                let err_msg = result.err().map(|e| e.to_string());
                for tx in waiters {
                    let reply = match &err_msg {
                        None => Ok(()),
                        Some(msg) => Err(anyhow::anyhow!("{msg}")),
                    };
                    let _ = tx.send(reply);
                }
            }
            break;
        }
        let Some((dsp, device, preroll_ms)) = policy else {
            break;
        };
        if !allow_rearm_same_version && *last_version == version {
            break;
        }
        *last_version = version;
        if !symbols.busy.load(Ordering::Acquire) && !symbols.quarantined.load(Ordering::Acquire) {
            let _ = engine.enter_standby(dsp, device, preroll_ms, closed);
        }
        if !desired.lock().unwrap().suspended {
            break;
        }
    }
}

fn run(
    symbols: &NativeSymbols,
    rx: Receiver<Command>,
    preparing: &AtomicBool,
    standby_desired: &Mutex<InProcessStandbyDesired>,
    closed: &CancellationToken,
) {
    let mut engine = Engine::new(symbols);
    let mut last_standby_version = 0;
    loop {
        reconcile_in_process_standby(
            &mut engine,
            symbols,
            standby_desired,
            closed,
            &mut last_standby_version,
            false,
        );
        let command = match engine.idle_wait() {
            Some(wait) => match rx.recv_timeout(wait) {
                Ok(command) => command,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    // Always expire stale warm/standby handles so an expired warm graph
                    // cannot spin `recv_timeout(Duration::ZERO)` when standby is suspended.
                    if engine.on_idle_timeout() {
                        let mut desired = standby_desired.lock().unwrap();
                        if !desired.suspended {
                            desired.policy = None;
                        }
                    }
                    continue;
                }
                Err(_) => break,
            },
            None => match rx.recv() {
                Ok(command) => command,
                Err(_) => break,
            },
        };
        if closed.is_cancelled() {
            break;
        }
        match command {
            Command::Prepare(dsp, device) => {
                if !symbols.busy.load(Ordering::Acquire)
                    && !symbols.quarantined.load(Ordering::Acquire)
                    && engine.standby.is_none()
                {
                    engine.prepare(dsp, device, closed);
                }
                preparing.store(false, Ordering::Release);
            }
            Command::ReconcileStandby => {
                reconcile_in_process_standby(
                    &mut engine,
                    symbols,
                    standby_desired,
                    closed,
                    &mut last_standby_version,
                    false,
                );
            }
            Command::Capture(request, lease, tx) => {
                let result =
                    engine.record(&request, closed, |input| tx.blocking_send(input).is_ok());
                drop(lease);
                let terminal = match result {
                    Ok(()) => Input::Finish,
                    Err(error) => Input::Fault(error.to_string()),
                };
                let _ = tx.blocking_send(terminal);
            }
        }
    }
    let waiters = std::mem::take(&mut standby_desired.lock().unwrap().release_waiters);
    for tx in waiters {
        let _ = tx.send(Ok(()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn standby_idle_timeout_is_ninety_seconds_and_idle_policy_has_no_timer() {
        assert_eq!(STANDBY_IDLE_TIMEOUT, Duration::from_secs(90));
        let desired = InProcessStandbyDesired::default();
        assert!(desired.policy.is_none());
        assert!(!desired.suspended);
    }
}

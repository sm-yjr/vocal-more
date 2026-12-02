// SPDX-License-Identifier: GPL-3.0-only
//! Supervised transport. The owner is the only thread allowed to spawn or reap.
mod child;
mod protocol;

pub use child::run_audio_helper;

use super::*;
use protocol::{Capabilities, Command, Event, Id, Message, Pcm, Terminal};
use std::{
    io::BufReader,
    process::{Child, Command as ProcessCommand, Stdio},
    sync::{
        atomic::AtomicU64,
        mpsc::{self as std_mpsc, Receiver, RecvTimeoutError, SyncSender},
    },
    thread::{self, JoinHandle},
    time::Instant as Clock,
};

const STARTUP_BUDGET: Duration = Duration::from_secs(3);
const POLL: Duration = Duration::from_millis(5);
const IDLE_POLL: Duration = Duration::from_millis(50);
const REAP_AND_IPC_GRACE: Duration = Duration::from_secs(1);

/// Per-call budgets for the helper watchdog. Startup is also capped by Core's
/// absolute session deadline, even if this configuration permits more time.
#[derive(Clone, Copy, Debug)]
pub struct HelperTimeouts {
    pub handshake: Duration,
    pub prepare: Duration,
    pub startup: Duration,
    pub drain: Duration,
    pub finish: Duration,
    pub destroy: Duration,
    pub query: Duration,
    pub shutdown: Duration,
}

impl Default for HelperTimeouts {
    fn default() -> Self {
        Self {
            handshake: STARTUP_BUDGET,
            prepare: Duration::from_secs(3),
            startup: STARTUP_BUDGET,
            drain: Duration::from_millis(500),
            finish: Duration::from_millis(250),
            destroy: Duration::from_millis(250),
            query: Duration::from_secs(3),
            shutdown: Duration::from_millis(200),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) enum Stage {
    Idle,
    Prepare,
    Start,
    Capture,
    Drain,
    Join,
    Destroy,
}

impl Stage {
    fn detail(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Prepare => "prepare",
            Self::Start => "start/resume",
            Self::Capture => "capture (no PCM)",
            Self::Drain => "pause/begin_drain",
            Self::Join => "join/finish_drain",
            Self::Destroy => "destroy",
        }
    }
}

struct TrackedChild {
    child: Child,
    reaped: bool,
}

impl TrackedChild {
    fn kill_and_wait(&mut self) -> std::io::Result<()> {
        if !self.reaped {
            // A process that exited between detection and kill still needs wait.
            let _ = self.child.kill();
            loop {
                match self.child.wait() {
                    Ok(_) => {
                        self.reaped = true;
                        break;
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(error) => return Err(error),
                }
            }
        }
        Ok(())
    }

    fn exited(&mut self) -> std::io::Result<bool> {
        if !self.reaped {
            self.reaped = self.child.try_wait()?.is_some();
        }
        Ok(self.reaped)
    }
}

impl Drop for TrackedChild {
    fn drop(&mut self) {
        let _ = self.kill_and_wait();
    }
}

type Incoming = Result<(Message, Clock)>;

struct Process {
    child: TrackedChild,
    output: Receiver<Incoming>,
    commands: SyncSender<Message>,
    write_failed: Arc<AtomicBool>,
    generation: u64,
}

impl Process {
    fn spawn(binary: &Path, library: &Path, generation: u64) -> Result<Self> {
        let mut child = TrackedChild {
            child: ProcessCommand::new(binary)
                .arg("--library")
                .arg(library)
                .arg("--generation")
                .arg(generation.to_string())
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::inherit())
                .spawn()
                .context("spawn audio helper")?,
            reaped: false,
        };
        let mut stdout = BufReader::new(
            child
                .child
                .stdout
                .take()
                .context("helper stdout unavailable")?,
        );
        let mut stdin = child
            .child
            .stdin
            .take()
            .context("helper stdin unavailable")?;
        let (events, output) = std_mpsc::sync_channel(16);
        let (commands, outgoing) = std_mpsc::sync_channel(8);
        let write_failed = Arc::new(AtomicBool::new(false));
        let failed = write_failed.clone();
        thread::Builder::new()
            .name("audio-helper-ipc-reader".into())
            .spawn(move || {
                loop {
                    match protocol::read(&mut stdout) {
                        Ok(Some(message)) => {
                            if events.send(Ok((message, Clock::now()))).is_err() {
                                break;
                            }
                        }
                        Ok(None) => break,
                        Err(error) => {
                            let _ = events.send(Err(error.context("audio helper IPC read")));
                            break;
                        }
                    }
                }
            })?;
        thread::Builder::new()
            .name("audio-helper-ipc-writer".into())
            .spawn(move || {
                while let Ok(message) = outgoing.recv() {
                    if protocol::write(&mut stdin, message).is_err() {
                        failed.store(true, Ordering::Release);
                        break;
                    }
                }
            })?;
        Ok(Self {
            child,
            output,
            commands,
            write_failed,
            generation,
        })
    }

    fn send(&self, id: Id, command: Command) -> Result<()> {
        self.commands
            .try_send(Message::Command(id, command))
            .context("audio helper command channel stalled or closed")
    }

    fn poll(&self, wait: Duration) -> Result<Option<(Message, Clock)>> {
        ensure!(
            !self.write_failed.load(Ordering::Acquire),
            "audio helper IPC write failed"
        );
        match self.output.recv_timeout(wait) {
            Ok(event) => event.map(Some),
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => bail!("audio helper exited or closed IPC"),
        }
    }
}

#[derive(Clone, Copy, Default, Serialize)]
struct ReceivedPcm {
    generation: u64,
    session_id: u64,
    last_seq: Option<u64>,
    start_sample: u64,
    end_sample: u64,
}

#[derive(Default)]
struct Health {
    native: Value,
    capabilities: Option<Capabilities>,
    devices: Option<Value>,
    generation: u64,
    pid: Option<u32>,
    restarts: u64,
    recovery_reason: Option<String>,
    recovery_at: Option<Clock>,
    recovery_ms: Option<f64>,
    last_session: Option<Value>,
    received: ReceivedPcm,
    fault_pcm: Option<ReceivedPcm>,
    handoff_error: Option<String>,
    stale_frames: u64,
}

impl Health {
    fn observe(&mut self, diagnostics: Value) {
        if let Some(last) = diagnostics
            .get("last_session")
            .filter(|value| !value.is_null())
        {
            self.last_session = Some(last.clone());
        }
        self.native = diagnostics;
    }

    fn diagnostics(&self) -> Value {
        let mut value = self.native.as_object().cloned().unwrap_or_default();
        if let Some(last) = &self.last_session {
            value.insert("last_session".into(), last.clone());
        }
        if let Some(capabilities) = self.capabilities {
            value.insert("abi_version".into(), json!(capabilities.abi_version));
        }
        value.extend([
            ("helper_generation".into(), json!(self.generation)),
            ("helper_pid".into(), json!(self.pid)),
            ("helper_restart_count".into(), json!(self.restarts)),
            (
                "helper_last_recovery_reason".into(),
                json!(self.recovery_reason),
            ),
            (
                "helper_last_recovery_to_first_pcm_ms".into(),
                json!(self.recovery_ms),
            ),
            ("helper_received_pcm".into(), json!(self.received)),
            ("helper_last_fault_pcm".into(), json!(self.fault_pcm)),
            ("helper_handoff_error".into(), json!(self.handoff_error)),
            (
                "helper_stale_frames_dropped".into(),
                json!(self.stale_frames),
            ),
        ]);
        Value::Object(value)
    }
}

#[derive(Default)]
struct Shared {
    health: Mutex<Health>,
    pending_dsp: Mutex<Option<Dsp>>,
    busy: AtomicBool,
    preparing: AtomicBool,
    quarantined: AtomicBool,
    closed: CancellationToken,
}

struct Lease(Arc<Shared>);

impl Drop for Lease {
    fn drop(&mut self) {
        let mut pending = self.0.pending_dsp.lock().unwrap();
        pending.take();
        self.0.busy.store(false, Ordering::Release);
    }
}

enum Work {
    Prepare(Dsp, Option<DeviceOptions>),
    Capture(worker::Capture, mpsc::Sender<Input>, Lease),
    Devices(SyncSender<Result<Value>>),
    Close,
}

/// These platform calls are independent of the helper and its CoreAudio owner.
struct PlatformSymbols {
    _library: Library,
    authorization: Option<Authorization>,
    transliterate: Option<Transliterate>,
}

impl PlatformSymbols {
    fn load(path: &Path) -> Option<Self> {
        // SAFETY: the caller selected this trusted dylib. Resolve only the TCC
        // status and CFStringTransform bridges and retain the loaded library.
        unsafe {
            let library = Library::new(path).ok()?;
            Some(Self {
                authorization: library
                    .get(b"vm_audio_microphone_authorization\0")
                    .ok()
                    .map(|v| *v),
                transliterate: library.get(b"vm_platform_transliterate\0").ok().map(|v| *v),
                _library: library,
            })
        }
    }
}

pub(super) struct Supervisor {
    path: PathBuf,
    platform: Option<PlatformSymbols>,
    shared: Arc<Shared>,
    queue: SyncSender<Work>,
    owner: Mutex<Option<JoinHandle<()>>>,
    query_wait: Duration,
    cancel_handoff_budget: Duration,
}

impl Supervisor {
    pub(super) fn new(binary: PathBuf, path: PathBuf, timeouts: HelperTimeouts) -> Result<Self> {
        let binary = std::fs::canonicalize(binary).context("audio helper executable not found")?;
        let path = std::fs::canonicalize(path).context("native audio library not found")?;
        ensure!(binary.is_file(), "audio helper path is not a file");
        ensure!(path.is_file(), "native audio library path is not a file");
        let platform = PlatformSymbols::load(&path);
        let shared = Arc::new(Shared::default());
        let (queue, work) = std_mpsc::sync_channel(4);
        let mut owner = Owner {
            shared: shared.clone(),
            binary,
            library: path.clone(),
            timeouts,
            process: None,
            next_generation: AtomicU64::new(0),
            next_request: 0,
            idle_stage: None,
        };
        let owner = thread::Builder::new()
            .name("audio-helper-supervisor".into())
            .spawn(move || owner.run(&work))?;
        Ok(Self {
            path,
            platform,
            shared,
            queue,
            owner: Mutex::new(Some(owner)),
            query_wait: timeouts.handshake
                + timeouts.prepare
                + timeouts.query
                + timeouts.finish
                + timeouts.destroy
                + IDLE_POLL,
            cancel_handoff_budget: timeouts.drain
                + timeouts.finish
                + timeouts.destroy
                + REAP_AND_IPC_GRACE,
        })
    }

    fn submit(&self, work: Work) -> Result<()> {
        ensure!(
            !self.shared.closed.is_cancelled(),
            "audio helper is shut down"
        );
        ensure!(
            !self.quarantined(),
            "audio helper is permanently unavailable"
        );
        self.queue
            .try_send(work)
            .context("audio helper supervisor is unavailable or busy")
    }

    fn cached_devices(&self) -> Result<Value> {
        self.shared
            .health
            .lock()
            .unwrap()
            .devices
            .clone()
            .context("audio helper devices unavailable during capture or preparation")
    }

    fn close(&self) {
        let mut owner = self.owner.lock().unwrap();
        if let Some(owner) = owner.take() {
            self.shared.closed.cancel();
            let _ = self.queue.try_send(Work::Close);
            let _ = owner.join();
        }
    }
}

impl Drop for Supervisor {
    fn drop(&mut self) {
        self.close();
    }
}

impl AudioBackend for Supervisor {
    fn can_prepare(&self) -> Result<bool> {
        let reuse = self
            .shared
            .health
            .lock()
            .unwrap()
            .capabilities
            .is_none_or(|c| c.reuse);
        Ok(reuse
            && !self.shared.preparing.load(Ordering::Acquire)
            && self.microphone_authorization()? == 3)
    }

    fn prepare(&self, dsp: Dsp, device: Option<DeviceOptions>) -> Result<bool> {
        if self.shared.preparing.swap(true, Ordering::AcqRel) {
            return Ok(false);
        }
        if self.submit(Work::Prepare(dsp, device)).is_err() {
            self.shared.preparing.store(false, Ordering::Release);
            return Ok(false);
        }
        Ok(true)
    }

    fn diagnostics(&self) -> Value {
        self.shared.health.lock().unwrap().diagnostics()
    }
    fn busy(&self) -> bool {
        self.shared.busy.load(Ordering::Acquire)
    }
    fn preview_dsp(&self, dsp: Dsp) -> Result<()> {
        ensure!(
            self.shared
                .health
                .lock()
                .unwrap()
                .capabilities
                .is_none_or(|c| c.dsp),
            "native DSP extension unavailable"
        );
        let mut pending = self.shared.pending_dsp.lock().unwrap();
        if self.busy() {
            *pending = Some(dsp);
        }
        Ok(())
    }
    fn list_devices(&self) -> Result<Value> {
        ensure!(
            !self.shared.closed.is_cancelled(),
            "audio helper is shut down"
        );
        if self.busy() || self.shared.preparing.load(Ordering::Acquire) {
            return self.cached_devices();
        }
        let (tx, rx) = std_mpsc::sync_channel(1);
        self.submit(Work::Devices(tx))?;
        rx.recv_timeout(self.query_wait)
            .context("audio helper query timed out")?
    }
    fn microphone_authorization(&self) -> Result<i32> {
        let call = self
            .platform
            .as_ref()
            .and_then(|symbols| symbols.authorization)
            .context("native permission extension unavailable")?;
        read_authorization(call)
    }
    fn transliterate(&self, text: &str) -> Option<String> {
        transliterate(self.platform.as_ref()?.transliterate?, text)
    }
    fn quarantined(&self) -> bool {
        self.shared.quarantined.load(Ordering::Acquire)
    }
    fn path(&self) -> &Path {
        &self.path
    }
    fn capture(&self, request: worker::Capture, tx: mpsc::Sender<Input>) -> Result<()> {
        self.shared
            .busy
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| {
                anyhow::anyhow!("previous native audio call or cleanup is still in flight")
            })?;
        self.submit(Work::Capture(request, tx, Lease(self.shared.clone())))
    }
    fn cancel_handoff_budget(&self) -> Option<Duration> {
        Some(self.cancel_handoff_budget)
    }
    fn shutdown(&self) {
        self.close();
    }
}

struct Owner {
    shared: Arc<Shared>,
    binary: PathBuf,
    library: PathBuf,
    timeouts: HelperTimeouts,
    process: Option<Process>,
    next_generation: AtomicU64,
    next_request: u64,
    idle_stage: Option<Clock>,
}

impl Owner {
    fn id(&mut self, session: u64) -> Id {
        self.next_request += 1;
        Id {
            generation: self.process.as_ref().unwrap().generation,
            session,
            request: self.next_request,
        }
    }

    fn ensure_process(&mut self, deadline: Clock) -> Result<()> {
        ensure!(
            !self.shared.closed.is_cancelled(),
            "audio helper is shut down"
        );
        ensure!(
            !self.shared.quarantined.load(Ordering::Acquire),
            "cannot confirm old audio helper exited"
        );
        ensure!(
            Clock::now() < deadline,
            "audio helper startup deadline exceeded"
        );
        if self.process.is_some() {
            return Ok(());
        }
        let generation = self.next_generation.fetch_add(1, Ordering::Relaxed) + 1;
        let process = Process::spawn(&self.binary, &self.library, generation)?;
        {
            let mut health = self.shared.health.lock().unwrap();
            health.generation = generation;
            health.pid = Some(process.child.child.id());
        }
        self.process = Some(process);
        let deadline = deadline.min(Clock::now() + self.timeouts.handshake);
        loop {
            self.check_deadline(deadline, "startup handshake")?;
            if let Some((message, _)) = self.process.as_ref().unwrap().poll(POLL)? {
                match message {
                    Message::Event(id, Event::Hello(capabilities))
                        if id.generation == generation && id.session == 0 && id.request == 0 =>
                    {
                        ensure!(
                            capabilities.abi_version == 2,
                            "unsupported native audio helper ABI"
                        );
                        self.shared.health.lock().unwrap().capabilities = Some(capabilities);
                        return Ok(());
                    }
                    _ => bail!("invalid audio helper handshake"),
                }
            }
        }
    }

    fn check_deadline(&self, deadline: Clock, site: &str) -> Result<()> {
        ensure!(
            !self.shared.closed.is_cancelled(),
            "audio helper is shut down"
        );
        ensure!(
            Clock::now() < deadline,
            "audio helper {site} deadline exceeded"
        );
        if let Some(idle) = self.idle_stage {
            ensure!(
                Clock::now() < idle,
                "audio helper idle destroy deadline exceeded"
            );
        }
        Ok(())
    }

    fn idle_event(&mut self, id: Id, stage: Stage, diagnostics: Value) {
        if self
            .process
            .as_ref()
            .is_some_and(|process| process.generation == id.generation)
            && id.session == 0
            && id.request == 0
        {
            self.idle_stage = match stage {
                Stage::Join => Some(Clock::now() + self.timeouts.finish),
                Stage::Destroy => Some(Clock::now() + self.timeouts.destroy),
                _ => None,
            };
            self.shared.health.lock().unwrap().observe(diagnostics);
        }
    }

    fn poll_idle(&mut self) -> Result<()> {
        while let Some(process) = &self.process {
            if self.shared.quarantined.load(Ordering::Acquire) {
                break;
            }
            if let Some(deadline) = self.idle_stage {
                self.check_deadline(deadline, "idle destroy")?;
            }
            match process.poll(Duration::ZERO)? {
                Some((Message::Event(id, Event::Stage(stage, diagnostics)), _)) => {
                    self.idle_event(id, stage, diagnostics)
                }
                Some(_) => {} // e.g. a control acknowledgement overtaken by the terminal
                None => break,
            }
        }
        Ok(())
    }

    fn call(
        &mut self,
        command: Command,
        budget: Duration,
        site: &'static str,
    ) -> Result<std::result::Result<Value, String>> {
        self.ensure_process(Clock::now() + self.timeouts.handshake)?;
        let id = self.id(0);
        let start = Clock::now();
        let mut deadline = start + budget;
        let outer_deadline = deadline + self.timeouts.finish + self.timeouts.destroy;
        let mut site = site;
        self.process.as_ref().unwrap().send(id, command)?;
        loop {
            self.check_deadline(deadline.min(outer_deadline), site)?;
            let wait = deadline.saturating_duration_since(Clock::now()).min(POLL);
            let Some((message, received_at)) = self.process.as_ref().unwrap().poll(wait)? else {
                continue;
            };
            match message {
                Message::Event(msg_id, Event::Stage(stage, diagnostics)) if msg_id == id => {
                    deadline = match stage {
                        Stage::Join => received_at + self.timeouts.finish,
                        Stage::Destroy => received_at + self.timeouts.destroy,
                        _ => start + budget,
                    };
                    site = stage.detail();
                    self.shared.health.lock().unwrap().observe(diagnostics);
                }
                Message::Event(
                    msg_id,
                    Event::Reply {
                        result,
                        diagnostics,
                        poisoned,
                    },
                ) if msg_id == id => {
                    self.shared.health.lock().unwrap().observe(diagnostics);
                    if poisoned {
                        bail!("audio helper native cleanup could not be verified");
                    }
                    // An explicit native error leaves a healthy transport.
                    return Ok(result);
                }
                Message::Event(msg_id, Event::Stage(stage, diagnostics)) => {
                    self.idle_event(msg_id, stage, diagnostics)
                }
                _ => {}
            }
        }
    }

    fn list_devices(&mut self) -> Result<std::result::Result<Value, String>> {
        let result = self.call(Command::Devices, self.timeouts.query, "list_devices")?;
        if let Ok(value) = &result {
            self.shared.health.lock().unwrap().devices = Some(value.clone());
        }
        Ok(result)
    }

    /// Detect and reap in one owner operation. Retaining the returned transport
    /// lets capture drain its pipe and channel after waitpid, before advancing.
    fn recover(&mut self, reason: &str) -> Option<Process> {
        let process = self.process.as_mut()?;
        let detected_at = Clock::now();
        let reaped = process.child.kill_and_wait().is_ok();
        let mut health = self.shared.health.lock().unwrap();
        health.restarts += 1;
        health.recovery_reason = Some(reason.to_owned());
        health.recovery_at = Some(detected_at);
        health.recovery_ms = None;
        health.fault_pcm = None;
        health.native["warm_prepared"] = json!(false);
        self.idle_stage = None;
        if !reaped {
            self.shared.quarantined.store(true, Ordering::Release);
            return None; // Never replace a process whose exit could not be proved.
        }
        health.pid = None;
        self.process.take()
    }

    fn close_process(&mut self) {
        if self.process.is_none() {
            return;
        }
        let id = self.id(0);
        let process = self.process.as_mut().unwrap();
        if process.send(id, Command::Shutdown).is_ok() {
            let deadline = Clock::now() + self.timeouts.shutdown;
            while Clock::now() < deadline {
                if process.child.exited().unwrap_or(false) {
                    break;
                }
                // The child may be completing a drain or sending diagnostics.
                let _ = process.output.recv_timeout(POLL);
                if process.child.exited().unwrap_or(false) {
                    break;
                }
                thread::sleep(POLL);
            }
        }
        if process.child.kill_and_wait().is_err() {
            self.shared.quarantined.store(true, Ordering::Release);
            return;
        }
        self.process = None;
        let mut health = self.shared.health.lock().unwrap();
        health.pid = None;
        health.native["warm_prepared"] = json!(false);
    }

    fn run(&mut self, work: &Receiver<Work>) {
        while !self.shared.closed.is_cancelled() {
            if let Err(error) = self.poll_idle() {
                self.recover(&error.to_string());
            }
            let next = if self.process.is_some() {
                work.recv_timeout(IDLE_POLL)
            } else {
                work.recv().map_err(|_| RecvTimeoutError::Disconnected)
            };
            match next {
                Ok(Work::Prepare(dsp, device)) => {
                    if let Err(error) = self.call(
                        Command::Prepare(dsp, device),
                        self.timeouts.prepare,
                        "prepare",
                    ) && !self.shared.closed.is_cancelled()
                    {
                        self.recover(&error.to_string());
                    }
                    self.shared.preparing.store(false, Ordering::Release);
                }
                Ok(Work::Devices(output)) => {
                    let result = self.list_devices();
                    if let Err(error) = &result
                        && !self.shared.closed.is_cancelled()
                    {
                        self.recover(&error.to_string());
                    }
                    let _ = output.send(result.and_then(|value| value.map_err(anyhow::Error::msg)));
                }
                Ok(Work::Capture(request, input, lease)) => {
                    self.record(request, input, lease, work)
                }
                Ok(Work::Close) | Err(RecvTimeoutError::Disconnected) => break,
                Err(RecvTimeoutError::Timeout) => {}
            }
        }
        self.close_process();
    }

    fn service_active(&self, work: &Receiver<Work>) {
        match work.try_recv() {
            Ok(Work::Devices(output)) => {
                let result = self
                    .shared
                    .health
                    .lock()
                    .unwrap()
                    .devices
                    .clone()
                    .context("audio helper devices unavailable during capture");
                let _ = output.send(result);
            }
            // This prepare raced capture admission. There is already a graph
            // owner, just as when the in-process worker rejects idle prepare.
            Ok(Work::Prepare(..)) => self.shared.preparing.store(false, Ordering::Release),
            Ok(Work::Close) | Err(_) => {}
            Ok(Work::Capture(..)) => unreachable!("only one capture lease is admitted"),
        }
    }

    fn record(
        &mut self,
        request: worker::Capture,
        input: mpsc::Sender<Input>,
        lease: Lease,
        work: &Receiver<Work>,
    ) {
        let mut capture = CaptureRelay::new(request, input);
        let outcome = self.capture(&mut capture, work);
        let mut handoff = Ok(());
        if let Err(error) = &outcome
            && !self.shared.closed.is_cancelled()
        {
            let transport = self.recover(&error.to_string());
            handoff = capture.flush_pending(&self.shared.closed);
            if let Some(transport) = transport
                && handoff.is_ok()
            {
                handoff = self.forward_recovered_pcm(transport, &mut capture);
            }
            if capture.id.session != 0 {
                let mut health = self.shared.health.lock().unwrap();
                health.fault_pcm = Some(capture.range);
                health.native["phase"] = json!("failed");
                let mut last = health.native.clone();
                if let Some(last) = last.as_object_mut() {
                    last.remove("last_session");
                }
                health.last_session = Some(last);
            }
        }
        drop(lease);
        if handoff.is_ok() {
            capture.pending = Some(match outcome {
                Ok(Terminal::Completed | Terminal::Discontinuity) => Input::Finish,
                Ok(Terminal::Cancelled) => Input::Fault("audio helper session cancelled".into()),
                Ok(Terminal::Error(error)) => Input::Fault(error),
                Err(error) => Input::Fault(error.to_string()),
            });
            handoff = capture.flush_pending(&self.shared.closed);
        }
        if let Err(error) = handoff {
            self.shared.health.lock().unwrap().handoff_error = Some(error.to_string());
        }
    }

    fn forward_recovered_pcm(&self, transport: Process, capture: &mut CaptureRelay) -> Result<()> {
        // A successful wait makes EOF inevitable. Keep every complete PCM
        // frame transferred before SIGKILL in original pipe order.
        while let Ok(event) = transport.output.recv() {
            let input = match event {
                Ok((Message::Pcm(id, pcm), at)) => {
                    capture.pcm(id, pcm, at, &self.shared).ok().flatten()
                }
                Ok((Message::Event(id, Event::Discontinuity(_)), _)) if id == capture.id => {
                    Some(Input::Discontinuity)
                }
                _ => None,
            };
            if let Some(input) = input {
                capture.pending = Some(input);
                capture.flush_pending(&self.shared.closed)?;
            }
        }
        Ok(())
    }

    fn capture(&mut self, relay: &mut CaptureRelay, work: &Receiver<Work>) -> Result<Terminal> {
        if relay.request.cancel.is_cancelled() {
            return Ok(Terminal::Cancelled);
        }
        if relay.request.stop.is_cancelled() {
            return Ok(Terminal::Completed);
        }
        let absolute_startup = relay.request.startup_deadline.into_std();
        self.ensure_process(absolute_startup)?;
        let startup = absolute_startup.min(Clock::now() + self.timeouts.startup);
        let session = self.next_request + 1;
        relay.id = self.id(session);
        relay.range = ReceivedPcm {
            generation: relay.id.generation,
            session_id: session,
            ..ReceivedPcm::default()
        };
        {
            let mut health = self.shared.health.lock().unwrap();
            health.received = relay.range;
        }
        let command = Command::Start(
            relay.request.dsp.clone(),
            relay.request.device.clone(),
            startup.saturating_duration_since(Clock::now()).as_millis() as u64,
        );
        self.process.as_ref().unwrap().send(relay.id, command)?;
        let mut watchdog = Watchdog::new(startup, self.timeouts);
        let mut cancelled = false;
        let mut stopped = false;
        loop {
            self.service_active(work);
            // Leases cover both native teardown and acknowledgement. None of
            // these pipe writes are allowed to block the watchdog.
            if !cancelled && relay.request.cancel.is_cancelled() {
                cancelled = true;
                watchdog.stopping(Clock::now(), self.timeouts);
                let id = self.id(session);
                self.process.as_ref().unwrap().send(id, Command::Cancel)?;
            } else if !cancelled && !stopped && relay.request.stop.is_cancelled() {
                stopped = true;
                watchdog.stopping(
                    relay
                        .request
                        .wake
                        .stop_admitted_at()
                        .map_or_else(Clock::now, Instant::into_std),
                    self.timeouts,
                );
                let id = self.id(session);
                self.process.as_ref().unwrap().send(id, Command::Stop)?;
            } else if !cancelled && !stopped {
                let dsp = self.shared.pending_dsp.lock().unwrap().take();
                if let Some(dsp) = dsp {
                    let id = self.id(session);
                    self.process
                        .as_ref()
                        .unwrap()
                        .send(id, Command::SetDsp(dsp))?;
                }
            }
            let (deadline, stage) = watchdog.deadline(relay.range.last_seq.is_some());
            self.check_deadline(deadline, stage.detail())?;
            if !relay.try_deliver()? {
                thread::sleep(POLL);
                continue;
            }
            let wait = deadline.saturating_duration_since(Clock::now()).min(POLL);
            let Some((message, received_at)) = self.process.as_ref().unwrap().poll(wait)? else {
                continue;
            };
            match message {
                Message::Pcm(id, pcm) => {
                    relay.pending = relay.pcm(id, pcm, received_at, &self.shared)?;
                    if relay.pending.is_some() {
                        watchdog.pcm_at = Some(received_at);
                    }
                }
                Message::Event(id, Event::Stage(stage, diagnostics)) if id.session == 0 => {
                    self.idle_event(id, stage, diagnostics)
                }
                Message::Event(id, event) if id == relay.id => match event {
                    Event::Stage(stage, diagnostics) => {
                        watchdog.stage(stage, received_at, self.timeouts);
                        self.shared.health.lock().unwrap().observe(diagnostics);
                    }
                    Event::Ready(diagnostics) => {
                        self.shared.health.lock().unwrap().observe(diagnostics);
                        relay.pending = Some(Input::Ready);
                    }
                    Event::Snapshot(diagnostics) => {
                        self.shared.health.lock().unwrap().observe(diagnostics)
                    }
                    Event::Discontinuity(diagnostics) => {
                        self.shared.health.lock().unwrap().observe(diagnostics);
                        relay.pending = Some(Input::Discontinuity);
                    }
                    Event::Terminal {
                        status,
                        diagnostics,
                        poisoned,
                    } => {
                        self.shared.health.lock().unwrap().observe(diagnostics);
                        ensure!(
                            !poisoned,
                            "audio helper native cleanup could not be verified"
                        );
                        return Ok(status);
                    }
                    _ => bail!("unexpected audio helper capture response"),
                },
                Message::Event(
                    id,
                    Event::Reply {
                        result: Err(error), ..
                    },
                ) if id.generation == relay.id.generation && id.session == session => {
                    bail!("audio helper control: {error}");
                }
                _ => {}
            }
        }
    }
}

struct Watchdog {
    stage: Stage,
    stage_deadline: Clock,
    startup: Clock,
    stop_deadline: Option<Clock>,
    pcm_at: Option<Clock>,
}

impl Watchdog {
    fn new(startup: Clock, timeouts: HelperTimeouts) -> Self {
        Self {
            stage: Stage::Prepare,
            stage_deadline: Clock::now() + timeouts.prepare,
            startup,
            stop_deadline: None,
            pcm_at: None,
        }
    }

    fn stage(&mut self, stage: Stage, at: Clock, timeouts: HelperTimeouts) {
        self.stage = stage;
        self.stage_deadline = at
            + match stage {
                Stage::Idle | Stage::Start | Stage::Capture => STARTUP_BUDGET,
                Stage::Prepare => timeouts.prepare,
                Stage::Drain => timeouts.drain,
                Stage::Join => timeouts.finish,
                Stage::Destroy => timeouts.destroy,
            };
    }

    fn stopping(&mut self, at: Clock, timeouts: HelperTimeouts) {
        self.stop_deadline.get_or_insert(at + timeouts.drain);
    }

    fn deadline(&self, first_pcm: bool) -> (Clock, Stage) {
        let mut deadline = match self.stage {
            Stage::Capture if first_pcm => self.pcm_at.unwrap() + STARTUP_BUDGET,
            _ if !first_pcm => self.stage_deadline.min(self.startup),
            _ => self.stage_deadline,
        };
        if let Some(stop_deadline) = self.stop_deadline {
            match self.stage {
                Stage::Join | Stage::Destroy => {}
                Stage::Capture | Stage::Drain if stop_deadline < deadline => {
                    return (stop_deadline, Stage::Drain);
                }
                _ => deadline = deadline.min(stop_deadline),
            }
        }
        (deadline, self.stage)
    }
}

struct CaptureRelay {
    id: Id,
    request: worker::Capture,
    input: mpsc::Sender<Input>,
    pending: Option<Input>,
    range: ReceivedPcm,
}

impl CaptureRelay {
    fn new(request: worker::Capture, input: mpsc::Sender<Input>) -> Self {
        Self {
            id: Id::default(),
            request,
            input,
            pending: None,
            range: ReceivedPcm::default(),
        }
    }

    fn try_deliver(&mut self) -> Result<bool> {
        let Some(input) = self.pending.take() else {
            return Ok(true);
        };
        match self.input.try_send(input) {
            Ok(()) => Ok(true),
            Err(mpsc::error::TrySendError::Full(input)) => {
                self.pending = Some(input);
                Ok(false)
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                bail!("Core archive receiver closed before audio helper handoff");
            }
        }
    }

    fn flush_pending(&mut self, closed: &CancellationToken) -> Result<()> {
        while !self.try_deliver()? {
            ensure!(
                !closed.is_cancelled(),
                "audio helper shut down during archive handoff"
            );
            thread::sleep(POLL);
        }
        Ok(())
    }

    fn pcm(&mut self, id: Id, pcm: Pcm, at: Clock, shared: &Shared) -> Result<Option<Input>> {
        if id != self.id {
            shared.health.lock().unwrap().stale_frames += 1;
            return Ok(None);
        }
        ensure!(
            Some(pcm.seq)
                == self
                    .range
                    .last_seq
                    .map_or(Some(0), |last| last.checked_add(1))
                && pcm.start_sample == self.range.end_sample,
            "audio helper PCM sequence or sample offset mismatch"
        );
        self.range.last_seq = Some(pcm.seq);
        self.range.end_sample = pcm
            .start_sample
            .checked_add(u64::from(pcm.frame_count))
            .context("audio helper PCM sample counter overflow")?;
        let produced_at = Instant::from_std(at);
        self.request.wake.record_pcm_at(produced_at);
        let mut health = shared.health.lock().unwrap();
        health.received = self.range;
        if pcm.seq == 0
            && health.generation == self.range.generation
            && health.pid.is_some()
            && let Some(detected_at) = health.recovery_at.take()
        {
            health.recovery_ms =
                Some(at.saturating_duration_since(detected_at).as_secs_f64() * 1000.0);
        }
        Ok(Some(Input::Pcm {
            bytes: pcm.bytes,
            rms: Some(f64::from(pcm.rms)),
            produced_at,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn relay(input: mpsc::Sender<Input>) -> CaptureRelay {
        CaptureRelay::new(
            worker::Capture {
                wake: SessionWake::default(),
                dsp: Dsp::default(),
                device: None,
                stop: CancellationToken::new(),
                cancel: CancellationToken::new(),
                startup_deadline: Instant::now(),
            },
            input,
        )
    }

    #[cfg(unix)]
    #[test]
    fn load_helper_does_not_spawn_an_unexecutable_file() -> Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        let audio = NativeAudio::load_helper(file.path().into(), file.path().into())?;
        assert_eq!(audio.diagnostics()["helper_generation"], 0);
        assert_eq!(audio.diagnostics()["helper_pid"], Value::Null);
        let error = audio.list_devices().unwrap_err();
        assert!(error.to_string().contains("spawn audio helper"));
        assert!(!audio.quarantined());
        Ok(())
    }

    #[test]
    fn relay_reports_closed_core_receiver() {
        let (input, output) = mpsc::channel(1);
        let mut relay = relay(input);
        relay.pending = Some(Input::Pcm {
            bytes: Bytes::from_static(&[0, 0]),
            rms: None,
            produced_at: Instant::now(),
        });
        drop(output);
        let error = relay.try_deliver().unwrap_err();
        assert!(error.to_string().contains("archive receiver closed"));
    }

    #[test]
    fn relay_drops_stale_identifiers_without_advancing_the_pcm_cursor() -> Result<()> {
        let (input, _output) = mpsc::channel(1);
        let shared = Shared::default();
        let mut relay = relay(input);
        let id = Id {
            generation: 2,
            session: 3,
            request: 3,
        };
        relay.id = id;
        let pcm = || Pcm {
            seq: 0,
            start_sample: 0,
            frame_count: 1,
            rms: 0.0,
            bytes: Bytes::from_static(&[0, 0]),
        };
        for stale in [
            Id {
                generation: 1,
                ..id
            },
            Id { session: 2, ..id },
            Id { request: 2, ..id },
        ] {
            assert!(relay.pcm(stale, pcm(), Clock::now(), &shared)?.is_none());
        }
        assert_eq!(relay.range.end_sample, 0);
        assert_eq!(relay.range.last_seq, None);
        assert_eq!(shared.health.lock().unwrap().stale_frames, 3);
        assert!(relay.pcm(id, pcm(), Clock::now(), &shared)?.is_some());
        assert_eq!(relay.range.end_sample, 1);
        assert!(relay.pcm(id, pcm(), Clock::now(), &shared).is_err());
        Ok(())
    }
}

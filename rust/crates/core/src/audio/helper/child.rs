// SPDX-License-Identifier: GPL-3.0-only
//! Only this process loads and calls the capture ABI in supervised mode.
use super::protocol::{self, Capabilities, Command, Event, Id, Message, Pcm, Terminal};
use super::*;
use std::io::{BufReader, Stdout};
use std::sync::mpsc::{self as std_mpsc, RecvTimeoutError, SyncSender};
use std::{io, thread};

// The native graph or a HAL listener can be wedged when IPC dies. Unix
// _exit releases process resources without running native static destructors.
fn exit_on_ipc_loss(status: std::ffi::c_int) -> ! {
    #[cfg(unix)]
    {
        unsafe extern "C" {
            fn _exit(status: std::ffi::c_int) -> !;
        }
        // SAFETY: _exit only terminates the current process and never returns.
        unsafe { _exit(status) }
    }
    #[cfg(not(unix))]
    std::process::exit(status)
}

struct Output {
    id: Mutex<Id>,
    writer: Mutex<Stdout>,
}

impl Output {
    fn send(&self, message: Message) {
        if protocol::write(&mut self.writer.lock().unwrap().lock(), message).is_err() {
            exit_on_ipc_loss(1);
        }
    }

    fn event(&self, id: Id, event: Event) {
        self.send(Message::Event(id, event));
    }

    fn idle(&self, generation: u64) {
        let mut id = self.id.lock().unwrap();
        *id = Id {
            generation,
            ..Id::default()
        };
    }
}

#[derive(Clone, Default)]
struct Signals {
    stop: CancellationToken,
    cancel: CancellationToken,
    wake: SessionWake,
}

enum Work {
    Command(Id, Command),
    Capture(Id, worker::Capture, NativeLease),
}

fn read_commands(
    generation: u64,
    queue: SyncSender<Work>,
    symbols: &Arc<NativeSymbols>,
    active: &Mutex<Option<(u64, Signals)>>,
    output: &Output,
) -> Result<()> {
    let stdin = io::stdin();
    let mut input = BufReader::new(stdin.lock());
    while let Some((id, command)) = protocol::receive_command(&mut input)? {
        if id.generation != generation {
            continue;
        }
        match command {
            Command::Start(dsp, device, startup_ms) => {
                ensure!(
                    id.session != 0 && startup_ms <= 3_000,
                    "invalid audio start message"
                );
                validate(&dsp, device.as_ref())?;
                let signals = Signals::default();
                let lease = symbols.claim(signals.wake.clone())?;
                *active.lock().unwrap() = Some((id.session, signals.clone()));
                queue
                    .try_send(Work::Capture(
                        id,
                        worker::Capture {
                            dsp,
                            device,
                            stop: signals.stop,
                            cancel: signals.cancel,
                            wake: signals.wake,
                            startup_deadline: Instant::now() + Duration::from_millis(startup_ms),
                        },
                        lease,
                    ))
                    .context("dispatch audio capture")?;
            }
            Command::Stop | Command::Cancel | Command::SetDsp(_) => {
                let active = active.lock().unwrap();
                let Some((session, signals)) = active.as_ref() else {
                    continue;
                };
                if *session != id.session {
                    continue;
                }
                let result = match command {
                    Command::Stop => {
                        signals.stop.cancel();
                        signals.wake.signal();
                        Ok(())
                    }
                    Command::Cancel => {
                        signals.cancel.cancel();
                        signals.wake.signal();
                        Ok(())
                    }
                    Command::SetDsp(dsp) => dsp.validate().and_then(|()| symbols.preview(dsp)),
                    _ => unreachable!(),
                };
                drop(active);
                reply(output, symbols, id, result.map(|()| Value::Null));
            }
            Command::Shutdown => {
                if let Some((_, signals)) = active.lock().unwrap().as_ref() {
                    signals.cancel.cancel();
                    signals.wake.signal();
                }
                queue
                    .try_send(Work::Command(id, command))
                    .context("dispatch audio shutdown")?;
            }
            _ => queue
                .try_send(Work::Command(id, command))
                .context("dispatch audio command")?,
        }
    }
    Ok(())
}

fn validate(dsp: &Dsp, device: Option<&DeviceOptions>) -> Result<()> {
    dsp.validate()?;
    if let Some(device) = device {
        device.validate()?;
    }
    Ok(())
}

fn reply(output: &Output, symbols: &NativeSymbols, id: Id, result: Result<Value>) {
    output.event(
        id,
        Event::Reply {
            result: result.map_err(|error| error.to_string()),
            diagnostics: symbols.diagnostic_value(),
            poisoned: symbols.quarantined.load(Ordering::Acquire),
        },
    );
}

fn record(
    engine: &mut worker::Engine<'_>,
    symbols: &NativeSymbols,
    output: &Output,
    active: &Mutex<Option<(u64, Signals)>>,
    id: Id,
    request: worker::Capture,
    lease: NativeLease,
) {
    let mut seq = 0;
    let mut start_sample = 0;
    let mut discontinuity = false;
    let result = engine.record(&request, &CancellationToken::new(), |input| {
        match input {
            Input::Ready => output.event(id, Event::Ready(symbols.diagnostic_value())),
            Input::Discontinuity => {
                discontinuity = true;
                output.event(id, Event::Discontinuity(symbols.diagnostic_value()));
            }
            Input::Pcm { bytes, rms, .. } => {
                if seq == 0 {
                    output.event(id, Event::Snapshot(symbols.diagnostic_value()));
                }
                let frame_count = (bytes.len() / 2) as u32;
                output.send(Message::Pcm(
                    id,
                    Pcm {
                        seq,
                        start_sample,
                        frame_count,
                        rms: rms.unwrap_or_default() as f32,
                        bytes,
                    },
                ));
                seq += 1;
                start_sample += u64::from(frame_count);
            }
            Input::Finish | Input::Fault(_) => unreachable!(),
        }
        true
    });
    // Close the reader's session before the terminal permits another Start.
    {
        let mut active = active.lock().unwrap();
        *active = None;
        drop(lease);
    }
    let status = match result {
        Err(error) => Terminal::Error(error.to_string()),
        Ok(()) if request.cancel.is_cancelled() => Terminal::Cancelled,
        Ok(()) if discontinuity => Terminal::Discontinuity,
        Ok(()) => Terminal::Completed,
    };
    output.event(
        id,
        Event::Terminal {
            status,
            diagnostics: symbols.diagnostic_value(),
            poisoned: symbols.quarantined.load(Ordering::Acquire),
        },
    );
}

pub fn run_audio_helper(library: &Path, generation: u64) -> Result<()> {
    let idle = Id {
        generation,
        ..Id::default()
    };
    let output = Arc::new(Output {
        id: Mutex::new(idle),
        writer: Mutex::new(io::stdout()),
    });
    let observer = output.clone();
    let symbols = NativeSymbols::load(
        library,
        Some(Box::new(move |stage, diagnostics| {
            let id = *observer.id.lock().unwrap();
            observer.event(id, Event::Stage(stage, diagnostics));
        })),
    )?;
    let active = Arc::new(Mutex::new(None));
    let (tx, rx) = std_mpsc::sync_channel(2);
    let (reader_symbols, reader_active, reader_output) =
        (symbols.clone(), active.clone(), output.clone());
    thread::Builder::new()
        .name("audio-helper-control".into())
        .spawn(move || {
            let result = read_commands(
                generation,
                tx,
                &reader_symbols,
                &reader_active,
                &reader_output,
            );
            exit_on_ipc_loss(i32::from(result.is_err()));
        })?;
    output.event(
        idle,
        Event::Hello(Capabilities {
            abi_version: 2,
            reuse: symbols.supports_reuse(),
            dsp: symbols.set_dsp.is_some(),
        }),
    );
    let mut engine = worker::Engine::new(&symbols);
    let open = CancellationToken::new();
    loop {
        let work = match engine.idle_wait() {
            Some(wait) => rx.recv_timeout(wait),
            None => rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
        };
        match work {
            Err(RecvTimeoutError::Timeout) => {
                engine.evict();
                ensure!(
                    !symbols.quarantined.load(Ordering::Acquire),
                    "idle audio cleanup failed"
                );
                output.event(idle, Event::Stage(Stage::Idle, symbols.diagnostic_value()));
            }
            Err(RecvTimeoutError::Disconnected) => return Ok(()),
            Ok(Work::Capture(id, request, lease)) => {
                *output.id.lock().unwrap() = id;
                record(&mut engine, &symbols, &output, &active, id, request, lease);
                output.idle(generation);
            }
            Ok(Work::Command(id, command)) => {
                *output.id.lock().unwrap() = id;
                let result = match command {
                    Command::Prepare(dsp, device) => validate(&dsp, device.as_ref()).map(|()| {
                        json!(symbols.supports_reuse() && engine.prepare(dsp, device, &open))
                    }),
                    Command::Devices => symbols.devices(),
                    Command::Authorization => symbols.authorization().map(|status| json!(status)),
                    Command::Shutdown => {
                        engine.evict();
                        reply(&output, &symbols, id, Ok(Value::Null));
                        return Ok(());
                    }
                    _ => unreachable!(),
                };
                reply(&output, &symbols, id, result);
                output.idle(generation);
            }
        }
    }
}

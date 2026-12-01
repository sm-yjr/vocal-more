// SPDX-License-Identifier: GPL-3.0-only
//! Full application protocol; the Python process is only a platform/UI client.
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{
    io::{BufRead, Write},
    path::PathBuf,
    time::Duration,
};
use tokio::sync::{mpsc, oneshot};
use vocal_more_backend::{
    application::{Application, Options},
    provider::Endpoints,
};
use vocal_more_core::audio::NativeAudio;

fn options() -> Result<Options> {
    let mut args = std::env::args().skip(1);
    let mut import = None;
    let mut data = None;
    let mut native = None;
    let mut http = None;
    let mut ws = None;
    let mut test = false;
    while let Some(flag) = args.next() {
        if flag == "--version" {
            println!(
                "Vocal More Rust backend {}",
                vocal_more_backend::PRODUCT_VERSION
            );
            std::process::exit(0)
        }
        if flag == "--allow-test-sources" {
            test = true;
            continue;
        }
        let value = args
            .next()
            .with_context(|| format!("missing value for {flag}"))?;
        match flag.as_str() {
            "--data-dir" => data = Some(PathBuf::from(value)),
            "--native-library" => native = Some(PathBuf::from(value)),
            "--import-python" => import = Some(PathBuf::from(value)),
            "--fixture-http" => http = Some(value),
            "--fixture-websocket" => ws = Some(value),
            _ => bail!("unknown option: {flag}"),
        }
    }
    let mut options = Options::new(
        data.context("--data-dir is required; use a separate Rust backend data directory")?,
    );
    options.native = native.map(NativeAudio::load).transpose()?;
    options.allow_test_sources = test;
    options.import_from = import;
    if http.is_some() || ws.is_some() {
        ensure!(test, "fixture endpoints require --allow-test-sources");
        options.endpoints = Endpoints::loopback(
            &http.context("--fixture-http is required")?,
            &ws.context("--fixture-websocket is required")?,
        )?;
    } else {
        options.environment_key = std::env::var("DASHSCOPE_API_KEY").ok();
    }
    Ok(options)
}
fn error(id: Value, code: i32, message: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
}

fn main() -> Result<()> {
    vocal_more_core::diagnostics::init();
    let options = options()?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .max_blocking_threads(4)
        .thread_name("vocal-more-backend")
        .enable_all()
        .build()?;
    let result = runtime.block_on(run(options));
    runtime.shutdown_timeout(Duration::from_secs(1));
    result
}
async fn run(options: Options) -> Result<()> {
    let app = Application::open(options).await?;
    let (lines, input) = mpsc::channel(64);
    let (exit, stdin_exit) = oneshot::channel();
    std::thread::Builder::new()
        .name("vocal-more-rpc-input".into())
        .spawn(move || {
            let _ = exit.send(read_input(std::io::stdin().lock(), &lines));
        })?;
    serve(
        &app,
        input,
        stdin_exit,
        || std::io::stdout().lock(),
        Duration::from_secs(2),
    )
    .await
}

struct Request {
    id: Option<Value>,
    method: String,
    params: Value,
}

type Input = std::result::Result<Request, Value>;

fn parse_input(line: &[u8]) -> Option<Input> {
    if line.iter().all(u8::is_ascii_whitespace) {
        return None;
    }
    let Ok(request) = serde_json::from_slice::<Value>(line) else {
        return Some(Err(error(Value::Null, -32700, "invalid JSON")));
    };
    let id = request.get("id").cloned();
    let method = request["method"].as_str().filter(|_| {
        request["jsonrpc"] == "2.0"
            && id
                .as_ref()
                .is_none_or(|id| id.is_null() || id.is_number() || id.is_string())
    });
    Some(match method {
        Some(method) => Ok(Request {
            id,
            method: method.into(),
            params: request.get("params").cloned().unwrap_or(json!({})),
        }),
        None => Err(error(Value::Null, -32600, "invalid JSON-RPC request")),
    })
}

fn read_input(mut reader: impl BufRead, lines: &mpsc::Sender<Input>) -> Option<Value> {
    loop {
        let mut line = Vec::new();
        let mut oversized = false;
        let mut eof = false;
        loop {
            let available = reader.fill_buf().ok()?;
            if available.is_empty() {
                eof = true;
                break;
            }
            let count = available
                .iter()
                .position(|b| *b == b'\n')
                .map_or(available.len(), |i| i + 1);
            let ended = available[count - 1] == b'\n';
            if line.len() + count <= 1024 * 1024 && !oversized {
                line.extend_from_slice(&available[..count]);
            } else {
                oversized = true;
                line.clear();
            }
            reader.consume(count);
            if ended {
                break;
            }
        }
        let input = if oversized {
            Some(Err(error(
                Value::Null,
                -32600,
                "request line exceeds 1 MiB",
            )))
        } else {
            parse_input(&line)
        };
        if let Some(input) = input {
            if let Ok(request) = &input
                && request.method == "shutdown"
                && request.params.is_object()
            {
                return request.id.clone();
            }
            if lines.blocking_send(input).is_err() {
                return None;
            }
        }
        if eof {
            return None;
        }
    }
}

fn writer_error<T>(_: mpsc::error::SendError<T>) -> anyhow::Error {
    anyhow::anyhow!("RPC stdout writer stopped")
}

async fn serve<W: Write>(
    app: &Application,
    input: mpsc::Receiver<Input>,
    mut stdin_exit: oneshot::Receiver<Option<Value>>,
    writer: impl FnOnce() -> W + Send + 'static,
    flush_timeout: Duration,
) -> Result<()> {
    let (output, mut writes) = mpsc::channel::<Value>(256);
    let (flushed, mut finished) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("vocal-more-rpc-output".into())
        .spawn(move || {
            let mut writer = writer();
            let result = (|| -> Result<()> {
                let mut encoded = Vec::with_capacity(4096);
                while let Some(value) = writes.blocking_recv() {
                    encoded.clear();
                    serde_json::to_writer(&mut encoded, &value)?;
                    encoded.push(b'\n');
                    writer
                        .write_all(&encoded)
                        .context("RPC stdout write failed")?;
                    writer.flush().context("RPC stdout flush failed")?;
                }
                Ok(())
            })();
            let _ = flushed.send(result);
        })?;

    let mut writer_result = None;
    let mut exit_id = None;
    let mut loop_finished = false;
    let mut signal_result = Ok(());
    {
        let protocol = protocol_loop(app, input, &output);
        tokio::pin!(protocol);
        let mut exit_deadline = None;
        loop {
            tokio::select! {
                biased;
                result = &mut finished => {
                    writer_result = Some(result.context("RPC stdout writer panicked").and_then(|r| r));
                    break;
                }
                signal = tokio::signal::ctrl_c() => {
                    signal_result = signal;
                    break;
                }
                result = &mut stdin_exit, if exit_deadline.is_none() => {
                    exit_id = result.unwrap_or_default();
                    if output.capacity() == 0 {
                        break;
                    }
                    // Drain already admitted input in FIFO order when the
                    // client is reading. EOF/shutdown do not wait indefinitely
                    // behind a blocked reply or a slow request.
                    exit_deadline = Some(tokio::time::Instant::now() + flush_timeout);
                }
                _ = async { tokio::time::sleep_until(exit_deadline.unwrap()).await }, if exit_deadline.is_some() => break,
                result = &mut protocol => {
                    // If stdout failed, finished will carry the underlying
                    // writer error after we close the application.
                    loop_finished = result.is_ok();
                    break;
                }
            }
        }
    }
    // The reader signals exit before dropping the ordinary command sender.
    // The protocol loop may drain that channel before repolling the signal.
    if loop_finished
        && exit_id.is_none()
        && let Ok(id) = stdin_exit.try_recv()
    {
        exit_id = id;
    }
    let closed = app.close().await;
    // The blocking thread does not own the application or runtime. Bound the
    // final reply and writer drain together so a dead reader cannot hold exit.
    if let Some(result) = writer_result {
        result?;
    } else {
        tokio::time::timeout(flush_timeout, async {
            if let Some(id) = exit_id {
                let reply = match &closed {
                    Ok(()) => json!({"jsonrpc":"2.0","id":id,"result":{"ok":true,"closed":true}}),
                    Err(error) => error_reply(id, error),
                };
                // The writer result below carries the concrete I/O error.
                let _ = output.send(reply).await;
            }
            drop(output);
            finished.await.context("RPC stdout writer panicked")?
        })
        .await
        .context("RPC stdout flush timed out")??;
    }
    signal_result?;
    closed
}

fn error_reply(id: Value, failure: &anyhow::Error) -> Value {
    error(id, -32000, &failure.to_string())
}

#[derive(Default)]
struct Telemetry {
    // At most the latest level and partial result wait for stdout capacity.
    audio: Option<Value>,
    partial: Option<Value>,
}

impl Telemetry {
    fn slot(&mut self, frame: &Value) -> Option<&mut Option<Value>> {
        match frame["method"].as_str()? {
            "audio_level" => Some(&mut self.audio),
            "partial_result" => Some(&mut self.partial),
            _ => None,
        }
    }

    fn is_pending(&self) -> bool {
        self.partial.is_some() || self.audio.is_some()
    }

    fn take(&mut self) -> Option<Value> {
        self.partial.take().or_else(|| self.audio.take())
    }

    async fn publish(&mut self, output: &mpsc::Sender<Value>, frame: Value) -> Result<()> {
        if let Some(slot) = self.slot(&frame) {
            match output.try_send(frame) {
                Ok(()) => *slot = None,
                Err(mpsc::error::TrySendError::Full(frame)) => *slot = Some(frame),
                Err(mpsc::error::TrySendError::Closed(_)) => bail!("RPC stdout writer stopped"),
            }
        } else {
            if matches!(
                frame["method"].as_str(),
                Some("final_result" | "state_changed")
            ) {
                *self = Self::default();
            }
            output.send(frame).await.map_err(writer_error)?;
        }
        Ok(())
    }
}

async fn protocol_loop(
    app: &Application,
    mut input: mpsc::Receiver<Input>,
    output: &mpsc::Sender<Value>,
) -> Result<()> {
    let mut events = app.subscribe();
    let mut telemetry = Telemetry::default();
    loop {
        tokio::select! {
            frame = input.recv() => {
                let Some(frame) = frame else { break };
                let reply = match frame {
                    Err(reply) => reply,
                    Ok(Request { id, method, params }) => {
                        let result = app.call(&method, params).await;
                        let Some(id) = id else { continue; };
                        match result {
                            Ok(value) => json!({"jsonrpc":"2.0","id":id,"result":value}),
                            Err(failure) => error_reply(id, &failure),
                        }
                    }
                };
                output.send(reply).await.map_err(writer_error)?;
            }
            event = events.recv() => {
                match event {
                    Ok(event) => telemetry.publish(output, event).await?,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        telemetry = Telemetry::default();
                        if let Ok(snapshot) = app.call("snapshot", json!({})).await {
                            output.send(json!({"jsonrpc":"2.0","method":"resync","params":snapshot}))
                                .await.map_err(writer_error)?;
                        }
                    }
                    Err(_) => break,
                }
            }
            permit = output.reserve(), if telemetry.is_pending() => {
                permit.map_err(writer_error)?.send(telemetry.take().unwrap());
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;

    struct GatedWriter {
        entered: Option<tokio::sync::oneshot::Sender<()>>,
        release: std::sync::mpsc::Receiver<()>,
    }

    impl Write for GatedWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if let Some(entered) = self.entered.take() {
                let _ = entered.send(());
                let _ = self.release.recv();
            }
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn shutdown_closes_application_while_stdout_is_blocked() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let app = Application::open(Options::new(dir.path().into())).await?;
        let (send, input) = mpsc::channel(4);
        send.send(parse_input(br#"{"jsonrpc":"2.0","id":1,"method":"status"}"#).unwrap())
            .await?;
        let (entered, writing) = oneshot::channel();
        let (exit, stdin_exit) = oneshot::channel();
        let (release, wait) = std::sync::mpsc::channel();
        let (result, sent) = tokio::join!(
            serve(
                &app,
                input,
                stdin_exit,
                move || GatedWriter {
                    entered: Some(entered),
                    release: wait
                },
                Duration::from_millis(20)
            ),
            async {
                writing.await?;
                let id = read_input(
                    &br#"{"jsonrpc":"2.0","id":2,"method":"shutdown"}"#[..],
                    &send,
                );
                assert_eq!(id, Some(json!(2)));
                exit.send(id).unwrap();
                drop(send);
                Ok::<_, anyhow::Error>(())
            }
        );
        sent?;
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("stdout flush timed out")
        );
        assert!(app.call("status", json!({})).await.is_err());
        release.send(())?;
        Ok(())
    }

    #[tokio::test]
    async fn full_stdout_coalesces_telemetry_and_preserves_every_admitted_reply() -> Result<()> {
        let (output, mut writes) = mpsc::channel(1);
        let mut telemetry = Telemetry::default();
        for i in 0..1000 {
            telemetry
                .publish(&output, json!({"method":"audio_level","params":{"i":i}}))
                .await?;
            telemetry
                .publish(&output, json!({"method":"partial_result","params":{"i":i}}))
                .await?;
        }
        assert_eq!(writes.recv().await.unwrap()["params"]["i"], 0);
        assert_eq!(telemetry.take().unwrap()["params"]["i"], 999);
        assert_eq!(telemetry.take().unwrap()["params"]["i"], 999);
        assert!(telemetry.take().is_none());

        let dir = tempfile::tempdir()?;
        let app = Application::open(Options::new(dir.path().into())).await?;
        let (input, commands) = mpsc::channel(3);
        for id in 1..=3 {
            let request = json!({"jsonrpc":"2.0","id":id,"method":"status"});
            input
                .send(parse_input(request.to_string().as_bytes()).unwrap())
                .await?;
        }
        drop(input);
        let (output, mut writes) = mpsc::channel(1);
        output.send(json!({"method":"gate"})).await?;
        let protocol = protocol_loop(&app, commands, &output);
        tokio::pin!(protocol);
        assert!(
            tokio::time::timeout(Duration::from_millis(30), &mut protocol)
                .await
                .is_err()
        );
        assert!(app.call("status", json!({})).await.is_ok());
        let (exited, mut done) = tokio::sync::oneshot::channel();
        let (protocol_result, ids) = tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(
                async {
                    let result = protocol.await;
                    let _ = exited.send(());
                    result
                },
                async {
                    let mut ids = Vec::new();
                    // Also drain events emitted after the last reply. They may
                    // fill the bounded output before the loop observes EOF.
                    loop {
                        let frame = tokio::select! {
                            biased;
                            frame = writes.recv() => frame,
                            _ = &mut done => None,
                        };
                        let Some(frame) = frame else { break };
                        if let Some(id) = frame["id"].as_u64() {
                            ids.push(id);
                        }
                    }
                    ids
                },
            )
        })
        .await
        .context("protocol did not drain the bounded stdout queue")?;
        protocol_result?;
        assert_eq!(ids, [1, 2, 3]);
        app.close().await
    }

    #[tokio::test]
    async fn eof_closes_with_a_saturated_stdout_queue() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let app = Application::open(Options::new(dir.path().into())).await?;
        let (input, commands) = mpsc::channel(300);
        let (exit, stdin_exit) = oneshot::channel();
        let (entered, writing) = oneshot::channel();
        let (release, wait) = std::sync::mpsc::channel();
        for id in 0..270 {
            let request = json!({"jsonrpc":"2.0","id":id,"method":"status"});
            input
                .send(parse_input(request.to_string().as_bytes()).unwrap())
                .await?;
        }
        let (served, eof) = tokio::join!(
            serve(
                &app,
                commands,
                stdin_exit,
                move || GatedWriter {
                    entered: Some(entered),
                    release: wait
                },
                Duration::from_millis(25)
            ),
            async {
                writing.await?;
                // Over 256 frames were admitted while the writer waited.
                tokio::time::timeout(Duration::from_secs(3), async {
                    while input.capacity() < 280 {
                        tokio::task::yield_now().await;
                    }
                })
                .await?;
                tokio::time::sleep(Duration::from_millis(25)).await;
                let id = read_input(&b""[..], &input);
                exit.send(id).unwrap();
                drop(input);
                Ok::<_, anyhow::Error>(())
            }
        );
        eof?;
        assert!(
            served
                .unwrap_err()
                .to_string()
                .contains("stdout flush timed out")
        );
        assert!(app.call("status", json!({})).await.is_err());
        let _ = release.send(());
        Ok(())
    }

    #[tokio::test]
    async fn writer_failure_closes_application_and_propagates() -> Result<()> {
        struct BrokenPipe;
        impl Write for BrokenPipe {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                Err(io::ErrorKind::BrokenPipe.into())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let dir = tempfile::tempdir()?;
        let app = Application::open(Options::new(dir.path().into())).await?;
        let (send, input) = mpsc::channel(1);
        send.send(parse_input(br#"{"jsonrpc":"2.0","id":1,"method":"status"}"#).unwrap())
            .await?;
        let (_exit, stdin_exit) = oneshot::channel();
        let error = tokio::time::timeout(
            Duration::from_secs(3),
            serve(
                &app,
                input,
                stdin_exit,
                || BrokenPipe,
                Duration::from_secs(1),
            ),
        )
        .await?
        .unwrap_err();
        assert!(error.to_string().contains("RPC stdout write failed"));
        assert!(app.call("status", json!({})).await.is_err());
        Ok(())
    }
}

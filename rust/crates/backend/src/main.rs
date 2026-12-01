// SPDX-License-Identifier: GPL-3.0-only
//! Full application protocol; the Python process is only a platform/UI client.
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{
    io::{BufRead, Write},
    path::PathBuf,
    time::Duration,
};
use tokio::sync::mpsc;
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
    std::thread::Builder::new()
        .name("vocal-more-rpc-input".into())
        .spawn(move || {
            let stdin = std::io::stdin();
            let mut reader = stdin.lock();
            loop {
                let mut line = Vec::new();
                let mut oversized = false;
                let mut eof = false;
                loop {
                    let available = match reader.fill_buf() {
                        Ok(b) => b,
                        Err(_) => return,
                    };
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
                if eof && line.is_empty() && !oversized {
                    break;
                }
                if lines
                    .blocking_send(if oversized {
                        Err("request line exceeds 1 MiB")
                    } else {
                        Ok(line)
                    })
                    .is_err()
                {
                    break;
                }
                if eof {
                    break;
                }
            }
        })?;
    serve(
        &app,
        input,
        || std::io::stdout().lock(),
        Duration::from_secs(2),
    )
    .await
}

type Input = std::result::Result<Vec<u8>, &'static str>;

fn queue_output(output: &mpsc::Sender<Value>, frame: Value) -> Result<()> {
    match output.try_send(frame) {
        Ok(()) => Ok(()),
        Err(mpsc::error::TrySendError::Full(_)) => bail!("RPC stdout queue is full"),
        Err(mpsc::error::TrySendError::Closed(_)) => bail!("RPC stdout writer stopped"),
    }
}

async fn serve<W: Write>(
    app: &Application,
    input: mpsc::Receiver<Input>,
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
    let protocol = tokio::select! {
        biased;
        result = &mut finished => {
            writer_result = Some(result.context("RPC stdout writer panicked").and_then(|r| r));
            Ok(None)
        }
        signal = tokio::signal::ctrl_c() => signal.map(|()| None).map_err(Into::into),
        result = protocol_loop(app, input, &output) => result,
    };
    let closed = app.close().await;
    let shutdown_reply = if let Ok(Some(id)) = &protocol {
        let reply = match &closed {
            Ok(()) => json!({"jsonrpc":"2.0","id":id,"result":{"ok":true,"closed":true}}),
            Err(error) => error_reply(id.clone(), error),
        };
        queue_output(&output, reply)
    } else {
        Ok(())
    };
    drop(output);
    // The blocking thread does not own the application or runtime. After a
    // bounded flush, process exit can release a pipe whose reader never drains.
    if let Some(result) = writer_result {
        result?;
    } else {
        tokio::time::timeout(flush_timeout, finished)
            .await
            .context("RPC stdout flush timed out")?
            .context("RPC stdout writer panicked")??;
    }
    protocol?;
    shutdown_reply?;
    closed
}

fn error_reply(id: Value, failure: &anyhow::Error) -> Value {
    error(id, -32000, &failure.to_string())
}

async fn protocol_loop(
    app: &Application,
    mut input: mpsc::Receiver<Input>,
    output: &mpsc::Sender<Value>,
) -> Result<Option<Value>> {
    let mut events = app.subscribe();
    loop {
        tokio::select! {
            line = input.recv() => {
                let Some(line) = line else { break };
                let line = match line {
                    Ok(line) => line,
                    Err(message) => {
                        queue_output(output, error(Value::Null, -32600, message))?;
                        continue;
                    }
                };
                if line.iter().all(u8::is_ascii_whitespace) {
                    continue;
                }
                let Ok(request) = serde_json::from_slice::<Value>(&line) else {
                    queue_output(output, error(Value::Null, -32700, "invalid JSON"))?;
                    continue;
                };
                let id = request.get("id").cloned().unwrap_or(Value::Null);
                let Some(method) = request["method"].as_str().filter(|_| {
                    request["jsonrpc"] == "2.0" && (id.is_null() || id.is_number() || id.is_string())
                }) else {
                    queue_output(output, error(Value::Null, -32600, "invalid JSON-RPC request"))?;
                    continue;
                };
                let params = request.get("params").cloned().unwrap_or(json!({}));
                if method == "shutdown" && params.is_object() {
                    return Ok(request.get("id").cloned());
                }
                let result = app.call(method, params).await;
                if request.get("id").is_some() {
                    let reply = match result {
                        Ok(value) => json!({"jsonrpc":"2.0","id":id,"result":value}),
                        Err(failure) => error_reply(id, &failure),
                    };
                    queue_output(output, reply)?;
                }
            }
            event = events.recv() => {
                match event {
                    Ok(event) => queue_output(output, event)?,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        if let Ok(snapshot) = app.call("snapshot", json!({})).await {
                            queue_output(output, json!({"jsonrpc":"2.0","method":"resync","params":snapshot}))?;
                        }
                    }
                    Err(_) => break,
                }
            }
        }
    }
    Ok(None)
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
        send.send(Ok(br#"{"jsonrpc":"2.0","id":1,"method":"status"}"#.to_vec()))
            .await?;
        let (entered, writing) = tokio::sync::oneshot::channel();
        let (release, wait) = std::sync::mpsc::channel();
        let (result, sent) = tokio::join!(
            serve(
                &app,
                input,
                move || GatedWriter {
                    entered: Some(entered),
                    release: wait
                },
                Duration::from_millis(20)
            ),
            async {
                writing.await?;
                send.send(Ok(
                    br#"{"jsonrpc":"2.0","id":2,"method":"shutdown"}"#.to_vec()
                ))
                .await?;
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
        send.send(Ok(br#"{"jsonrpc":"2.0","id":1,"method":"status"}"#.to_vec()))
            .await?;
        let error = tokio::time::timeout(
            Duration::from_secs(3),
            serve(&app, input, || BrokenPipe, Duration::from_secs(1)),
        )
        .await?
        .unwrap_err();
        assert!(error.to_string().contains("RPC stdout write failed"));
        assert!(app.call("status", json!({})).await.is_err());
        Ok(())
    }
}

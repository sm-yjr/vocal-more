// SPDX-License-Identifier: GPL-3.0-only
//! AppKit panels require the process main thread, so this test has its own main.
use anyhow::{Context, Result, ensure};
use std::{
    io::{BufRead, BufReader, Read, Write},
    process::{Command, Stdio},
    sync::mpsc,
    time::Duration,
};
use vocal_more_desktop::host::{
    run_host_delivery_trace, run_host_lifecycle_checks, validate_host_delivery_trace,
};

const TRACE_CHILD: &str = "VOCAL_MORE_NATIVE_TRACE_CHILD";

fn capture_native_trace() -> Result<()> {
    let data = tempfile::tempdir()?;
    let mut child = Command::new(std::env::current_exe()?)
        .env(TRACE_CHILD, data.path())
        .env("VOCAL_MORE_TRACE_TIMINGS", "1")
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut ack = child.stdin.take().context("native trace fixture stdin")?;
    let stderr = child.stderr.take().context("native trace fixture stderr")?;
    let (finished, log) = mpsc::channel();
    std::thread::spawn(move || {
        let result = (|| -> std::io::Result<String> {
            let mut result = String::new();
            for line in BufReader::new(stderr).lines() {
                let line = line?;
                if line.starts_with("vocal_more_timing stage=quit_complete ") {
                    // The host is about to let AppKit terminate. Keep the
                    // process alive until its asynchronous trace reaches us.
                    ack.write_all(&[1])?;
                }
                result.push_str(&line);
                result.push('\n');
            }
            Ok(result)
        })();
        let _ = finished.send(result);
    });
    let log = match log.recv_timeout(Duration::from_secs(45)) {
        Ok(log) => log?,
        Err(error) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(error).context("native trace child did not finish");
        }
    };
    let status = child.wait()?;
    validate_host_delivery_trace(&log).with_context(|| {
        // Print fixture errors without echoing the captured trace or payloads.
        format!("native trace child exited {status}")
    })?;
    ensure!(status.success(), "native trace child exited {status}");
    println!("PASS native Quartz, capture, capsule, paste recipient and quit trace");
    Ok(())
}

fn main() {
    let trace_data = std::env::var_os(TRACE_CHILD);
    let trace_child = trace_data.is_some();
    if !trace_child && let Err(error) = capture_native_trace() {
        eprintln!("Host lifecycle acceptance failed: {error:#}");
        std::process::exit(1);
    }
    let data = (!trace_child).then(|| tempfile::tempdir().expect("isolated host data"));
    let fixture_data = trace_data
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| data.as_ref().unwrap().path().to_path_buf());
    gpui_kit::application().run(move |cx| {
        cx.set_activation_policy(gpui_kit::ActivationPolicy::Accessory);
        gpui_kit::init(cx);
        let result = vocal_more_desktop::theme::install(cx).and_then(|()| {
            if trace_child {
                run_host_delivery_trace(cx, &fixture_data, || {
                    let mut ack = [0];
                    std::io::stdin()
                        .read_exact(&mut ack)
                        .expect("trace acknowledgement");
                    assert_eq!(ack, [1]);
                })
            } else {
                run_host_lifecycle_checks(cx, &fixture_data)
            }
        });
        if let Err(error) = result {
            eprintln!("Host lifecycle acceptance failed: {error:#}");
            std::process::exit(1);
        }
        if !trace_child {
            // This fixture closes its panel and waits for backend shutdown.
            // The trace child instead runs the production termination path.
            drop(data);
            std::process::exit(0);
        }
    });
    if !trace_child {
        eprintln!("AppKit exited before running Host lifecycle acceptance");
        std::process::exit(1);
    }
}

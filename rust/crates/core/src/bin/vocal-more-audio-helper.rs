// SPDX-License-Identifier: GPL-3.0-only
use anyhow::{Context, Result, bail};
use std::path::PathBuf;
use vocal_more_core::audio::run_audio_helper;

fn main() {
    if let Err(error) = run() {
        eprintln!("vocal-more-audio-helper: {error:#}");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let mut library = None;
    let mut generation = None;
    let mut args = std::env::args_os().skip(1);
    while let Some(flag) = args.next() {
        match flag.to_str() {
            Some("--version") => {
                println!("vocal-more-audio-helper {}", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            Some("--library") => {
                library = Some(PathBuf::from(
                    args.next().context("missing --library path")?,
                ))
            }
            Some("--generation") => {
                generation = Some(
                    args.next()
                        .context("missing --generation value")?
                        .to_str()
                        .context("invalid generation")?
                        .parse()?,
                );
            }
            _ => bail!("unknown option {flag:?}"),
        }
    }
    let library = match library {
        Some(path) => path,
        None => std::env::current_exe()?
            .parent()
            .context("missing helper executable directory")?
            .join("../Frameworks/libvocal_more_audio.dylib"),
    };
    run_audio_helper(&library, generation.context("--generation is required")?)
}

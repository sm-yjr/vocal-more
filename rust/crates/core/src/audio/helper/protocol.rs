// SPDX-License-Identifier: GPL-3.0-only
use super::{DeviceOptions, Dsp, Stage};
use anyhow::{Context, Result, bail, ensure};
use bytes::Bytes;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io::{ErrorKind, Read, Write};

const MAX_FRAME: usize = 256 * 1024;
const COMMAND: u8 = 1;
const EVENT: u8 = 2;
const PCM: u8 = 3;
const HEADER: usize = 1 + 3 * 8;
const PCM_HEADER: usize = 2 * 8 + 2 * 4;

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub(super) struct Id {
    pub generation: u64,
    pub session: u64,
    pub request: u64,
}

#[derive(Debug, Serialize, Deserialize)]
pub(super) enum Command {
    Prepare(Dsp, Option<DeviceOptions>),
    Start(Dsp, Option<DeviceOptions>, u64),
    Stop,
    Cancel,
    SetDsp(Dsp),
    Devices,
    Authorization,
    Shutdown,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub(super) struct Capabilities {
    pub abi_version: u32,
    pub reuse: bool,
    pub dsp: bool,
}

#[derive(Debug, Serialize, Deserialize)]
pub(super) enum Terminal {
    Completed,
    Cancelled,
    Discontinuity,
    Error(String),
}

#[derive(Debug, Serialize, Deserialize)]
pub(super) enum Event {
    Hello(Capabilities),
    Stage(Stage, Value),
    Ready(Value),
    Snapshot(Value),
    Discontinuity(Value),
    Reply {
        result: std::result::Result<Value, String>,
        diagnostics: Value,
        poisoned: bool,
    },
    Terminal {
        status: Terminal,
        diagnostics: Value,
        poisoned: bool,
    },
}

#[derive(Debug)]
pub(super) struct Pcm {
    pub seq: u64,
    pub start_sample: u64,
    pub frame_count: u32,
    pub rms: f32,
    pub bytes: Bytes,
}

#[derive(Debug)]
pub(super) enum Message {
    Command(Id, Command),
    Event(Id, Event),
    Pcm(Id, Pcm),
}

fn header(out: &mut Vec<u8>, tag: u8, id: Id) {
    out.push(tag);
    for field in [id.generation, id.session, id.request] {
        out.extend_from_slice(&field.to_le_bytes());
    }
}

pub(super) fn write(out: &mut impl Write, message: Message) -> Result<()> {
    let mut frame = Vec::new();
    match message {
        Message::Command(id, command) => {
            header(&mut frame, COMMAND, id);
            serde_json::to_writer(&mut frame, &command)?;
        }
        Message::Event(id, event) => {
            header(&mut frame, EVENT, id);
            serde_json::to_writer(&mut frame, &event)?;
        }
        Message::Pcm(id, pcm) => {
            header(&mut frame, PCM, id);
            frame.extend_from_slice(&pcm.seq.to_le_bytes());
            frame.extend_from_slice(&pcm.start_sample.to_le_bytes());
            frame.extend_from_slice(&pcm.frame_count.to_le_bytes());
            frame.extend_from_slice(&pcm.rms.to_le_bytes());
            frame.extend_from_slice(&pcm.bytes);
        }
    }
    ensure!(frame.len() <= MAX_FRAME, "audio helper frame too large");
    out.write_all(&(frame.len() as u32).to_le_bytes())?;
    out.write_all(&frame)?;
    out.flush()?;
    Ok(())
}

pub(super) fn read(input: &mut impl Read) -> Result<Option<Message>> {
    let mut len = [0; 4];
    loop {
        match input.read(&mut len[..1]) {
            Ok(0) => return Ok(None),
            Ok(_) => break,
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(error) => return Err(error.into()),
        }
    }
    input.read_exact(&mut len[1..])?;
    let len = u32::from_le_bytes(len) as usize;
    ensure!(
        (HEADER..=MAX_FRAME).contains(&len),
        "invalid audio helper frame length {len}"
    );
    let mut frame = vec![0; len];
    input.read_exact(&mut frame)?;
    let tag = frame[0];
    let u64_at = |offset| u64::from_le_bytes(frame[offset..offset + 8].try_into().unwrap());
    let id = Id {
        generation: u64_at(1),
        session: u64_at(9),
        request: u64_at(17),
    };
    let payload = &frame[HEADER..];
    Ok(Some(match tag {
        COMMAND => Message::Command(id, serde_json::from_slice(payload)?),
        EVENT => Message::Event(id, serde_json::from_slice(payload)?),
        PCM => {
            ensure!(
                payload.len() >= PCM_HEADER,
                "truncated audio helper PCM header"
            );
            let frame_count = u32::from_le_bytes(payload[16..20].try_into()?);
            let rms = f32::from_le_bytes(payload[20..24].try_into()?);
            ensure!(
                (1..=crate::BLOCK_FRAMES as u32).contains(&frame_count)
                    && payload.len() - PCM_HEADER == frame_count as usize * 2
                    && (0.0..=1.0).contains(&rms),
                "invalid audio helper PCM payload"
            );
            let seq = u64_at(HEADER);
            let start_sample = u64_at(HEADER + 8);
            let bytes = Bytes::from(frame).slice(HEADER + PCM_HEADER..);
            Message::Pcm(
                id,
                Pcm {
                    seq,
                    start_sample,
                    frame_count,
                    rms,
                    bytes,
                },
            )
        }
        other => bail!("unknown audio helper frame tag {other}"),
    }))
}

pub(super) fn receive_command(input: &mut impl Read) -> Result<Option<(Id, Command)>> {
    read(input)?
        .map(|message| match message {
            Message::Command(id, command) => Ok((id, command)),
            _ => Err(anyhow::anyhow!("expected an audio helper command")),
        })
        .transpose()
        .context("audio helper command stream")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_oversized_and_truncated_frames() {
        let len = ((MAX_FRAME + 1) as u32).to_le_bytes();
        assert!(
            read(&mut len.as_slice())
                .unwrap_err()
                .to_string()
                .contains("frame length")
        );
        assert!(read(&mut &len[..3]).is_err());
        assert!(read(&mut &[][..]).unwrap().is_none());
    }
}

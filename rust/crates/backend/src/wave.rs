// SPDX-License-Identifier: GPL-3.0-only
//! File-based, bounded chunking with the existing 250 ms / 12 s silence policy.
use anyhow::{Result, ensure};
use std::{
    fs::File,
    io::{BufReader, Read, Seek, SeekFrom},
    path::Path,
};

const HEADER: [u8; 44] =
    *b"RIFF\0\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0\x80\x3e\0\0\0\x7d\0\0\x02\0\x10\0data\0\0\0\0";

enum WaveReader {
    Pcm(BufReader<File>, u32),
    Other(hound::WavReader<BufReader<File>>),
}
impl WaveReader {
    fn frames(&self) -> u32 {
        match self {
            Self::Pcm(_, frames) => *frames,
            Self::Other(reader) => reader.duration(),
        }
    }
}

pub struct WaveChunks {
    reader: WaveReader,
    next_frame: u32,
    max_frames: usize,
}
impl WaveChunks {
    pub fn open(path: &Path) -> Result<Self> {
        Self::with_duration(path, 180)
    }
    pub fn with_duration(path: &Path, seconds: u32) -> Result<Self> {
        ensure!(
            (1..=180).contains(&seconds),
            "chunk duration must be 1–180 seconds"
        );
        let mut input = BufReader::new(File::open(path)?);
        let mut header = [0; HEADER.len()];
        let reader = if input.read_exact(&mut header).is_ok()
            && header[..4] == HEADER[..4]
            && header[8..40] == HEADER[8..40]
        {
            let bytes = u32::from_le_bytes(header[40..44].try_into().unwrap());
            ensure!(bytes.is_multiple_of(2), "incomplete PCM frame");
            WaveReader::Pcm(input, bytes / 2)
        } else {
            input.rewind()?;
            let reader = hound::WavReader::new(input)?;
            let spec = reader.spec();
            ensure!(
                spec.sample_rate == 16000
                    && spec.channels == 1
                    && spec.bits_per_sample == 16
                    && spec.sample_format == hound::SampleFormat::Int,
                "recording must use 16 kHz mono PCM16"
            );
            WaveReader::Other(reader)
        };
        Ok(Self {
            reader,
            next_frame: 0,
            max_frames: seconds as usize * 16000,
        })
    }
    pub fn duration(&self) -> f64 {
        self.reader.frames() as f64 / 16000.0
    }
    pub fn next_chunk(&mut self) -> Result<Option<Vec<u8>>> {
        let remaining = (self.reader.frames() - self.next_frame) as usize;
        if remaining == 0 {
            return Ok(None);
        }
        let frames = remaining.min(self.max_frames);
        let mut pcm = match &mut self.reader {
            WaveReader::Pcm(input, _) => {
                input.seek(SeekFrom::Start(
                    HEADER.len() as u64 + u64::from(self.next_frame) * 2,
                ))?;
                let mut pcm = vec![0; frames * 2];
                input.read_exact(&mut pcm)?;
                pcm
            }
            WaveReader::Other(reader) => {
                reader.seek(self.next_frame)?;
                let mut pcm = Vec::with_capacity(frames * 2);
                for sample in reader.samples::<i16>().take(frames) {
                    pcm.extend_from_slice(&sample?.to_le_bytes());
                }
                pcm
            }
        };
        let count = if remaining > self.max_frames {
            silence_end(pcm.as_chunks::<2>().0)
        } else {
            pcm.len() / 2
        };
        ensure!(count > 0, "WAV ended before its declared frame count");
        self.next_frame += count as u32;
        pcm.truncate(count * 2);
        Ok(Some(pcm))
    }
}

fn silence_end(samples: &[[u8; 2]]) -> usize {
    let window = 4000;
    if samples.len() <= window {
        return samples.len();
    }
    let begin = window.max(samples.len().saturating_sub(12 * 16000));
    let mut best = samples.len();
    let mut best_rms = f64::INFINITY;
    let mut end = samples.len();
    while end >= begin {
        let window = &samples[end.saturating_sub(window)..end];
        let rms = (window
            .iter()
            .map(|s| f64::from(i16::from_le_bytes(*s)).powi(2))
            .sum::<f64>()
            / window.len() as f64)
            .sqrt()
            / 32767.0;
        if rms < best_rms {
            best_rms = rms;
            best = end;
        }
        if rms <= 0.015 {
            return end;
        }
        if end < 4000 {
            break;
        }
        end -= 4000;
    }
    best
}

pub fn wav_bytes(pcm: &[u8]) -> Result<Vec<u8>> {
    ensure!(pcm.len().is_multiple_of(2), "incomplete PCM frame");
    let bytes = u32::try_from(pcm.len())?;
    let riff_size = bytes
        .checked_add(36)
        .ok_or_else(|| anyhow::anyhow!("WAV size limit reached"))?;
    let mut header = HEADER;
    header[4..8].copy_from_slice(&riff_size.to_le_bytes());
    header[40..44].copy_from_slice(&bytes.to_le_bytes());
    let mut wav = Vec::with_capacity(HEADER.len() + pcm.len());
    wav.extend_from_slice(&header);
    wav.extend_from_slice(pcm);
    Ok(wav)
}

pub fn join_segments(segments: &[String]) -> String {
    let mut output = String::new();
    for segment in segments.iter().map(|s| s.trim()).filter(|s| !s.is_empty()) {
        if !output.is_empty()
            && !output.ends_with(['。', '！', '？', '!', '?', '\n'])
            && !segment.starts_with([
                '，', '。', '！', '？', '、', '；', '：', ',', '.', '!', '?', ';', ':',
            ])
        {
            output.push('\n');
        }
        output.push_str(segment);
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, io::Cursor};

    #[test]
    fn wav_encoding_and_byte_chunks_match_hound_with_noncanonical_headers() -> Result<()> {
        let samples: Vec<i16> = (0..43_000)
            .map(|i| {
                if (11_900..16_000).contains(&i) {
                    0
                } else {
                    (i % 5000) as i16 + 1500
                }
            })
            .collect();
        let pcm: Vec<u8> = samples
            .iter()
            .flat_map(|sample| sample.to_le_bytes())
            .collect();
        let mut reference = Cursor::new(Vec::new());
        let mut writer = hound::WavWriter::new(
            &mut reference,
            hound::WavSpec {
                channels: 1,
                sample_rate: 16_000,
                bits_per_sample: 16,
                sample_format: hound::SampleFormat::Int,
            },
        )?;
        for sample in samples {
            writer.write_sample(sample)?;
        }
        writer.finalize()?;
        let wav = wav_bytes(&pcm)?;
        assert_eq!(wav, reference.into_inner());
        let mut with_junk = wav.clone();
        with_junk.splice(12..12, *b"JUNK\x02\0\0\0xx");
        let riff_size = (with_junk.len() as u32 - 8).to_le_bytes();
        with_junk[4..8].copy_from_slice(&riff_size);
        let dir = tempfile::tempdir()?;
        let fast = dir.path().join("fast.wav");
        let fallback = dir.path().join("fallback.wav");
        fs::write(&fast, &wav)?;
        fs::write(&fallback, &with_junk)?;
        let mut fast = WaveChunks::with_duration(&fast, 1)?;
        let mut fallback = WaveChunks::with_duration(&fallback, 1)?;
        let mut reconstructed = Vec::new();
        while let Some(chunk) = fast.next_chunk()? {
            assert_eq!(Some(&chunk), fallback.next_chunk()?.as_ref());
            reconstructed.extend_from_slice(&chunk);
        }
        assert!(fallback.next_chunk()?.is_none());
        assert_eq!(reconstructed, pcm);
        Ok(())
    }
}

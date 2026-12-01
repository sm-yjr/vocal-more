// SPDX-License-Identifier: GPL-3.0-only
//! File-based, bounded chunking with the existing 250 ms / 12 s silence policy.
use anyhow::{Result, ensure};
use base64::{display::Base64Display, engine::general_purpose::STANDARD};
use std::{
    fmt::{self, Write},
    fs::File,
    io::{BufReader, Read, Seek, SeekFrom},
    path::Path,
};

const HEADER: [u8; 44] =
    *b"RIFF\0\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0\x80\x3e\0\0\0\x7d\0\0\x02\0\x10\0data\0\0\0\0";

enum WaveReader {
    Pcm(BufReader<File>, u32),
    Other(hound::WavReader<BufReader<File>>),
    #[cfg(target_os = "macos")]
    Flac {
        file: crate::history::flac::AudioFile,
        frames: u32,
        position: u32,
    },
}
impl WaveReader {
    fn frames(&self) -> u32 {
        match self {
            Self::Pcm(_, frames) => *frames,
            Self::Other(reader) => reader.duration(),
            #[cfg(target_os = "macos")]
            Self::Flac { frames, .. } => *frames,
        }
    }
}

pub struct WaveChunks {
    reader: WaveReader,
    next_frame: u32,
    max_frames: usize,
    end_frame: u32,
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
        let has_header = input.read_exact(&mut header).is_ok();
        let pcm_header = has_header && header[..4] == HEADER[..4] && header[8..40] == HEADER[8..40];
        #[cfg(target_os = "macos")]
        if &header[..4] == b"fLaC" {
            let end_frame = crate::history::flac::declared_frames(path)?.try_into()?;
            return Ok(Self {
                reader: WaveReader::Flac {
                    file: crate::history::flac::AudioFile::open(path)?,
                    frames: end_frame,
                    position: 0,
                },
                next_frame: 0,
                max_frames: seconds as usize * 16000,
                end_frame,
            });
        }
        let reader = if pcm_header {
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
            end_frame: reader.frames(),
            reader,
            next_frame: 0,
            max_frames: seconds as usize * 16000,
        })
    }
    pub(crate) fn restrict_bytes(&mut self, range: std::ops::Range<u64>) -> Result<()> {
        ensure!(
            range.start.is_multiple_of(2)
                && range.end.is_multiple_of(2)
                && range.start <= range.end
                && range.end / 2 <= u64::from(self.reader.frames()),
            "invalid PCM recovery range"
        );
        self.next_frame = (range.start / 2).try_into()?;
        self.end_frame = (range.end / 2).try_into()?;
        Ok(())
    }

    pub fn duration(&self) -> f64 {
        self.reader.frames() as f64 / 16000.0
    }
    pub fn next_chunk(&mut self) -> Result<Option<Vec<u8>>> {
        let remaining = (self.end_frame - self.next_frame) as usize;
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
            #[cfg(target_os = "macos")]
            WaveReader::Flac { file, position, .. } => {
                if self.next_frame != *position {
                    file.seek(self.next_frame)?;
                }
                let mut pcm = vec![0; frames * 2];
                let mut read = 0;
                while read < pcm.len() {
                    let count = file.read(&mut pcm[read..])?;
                    ensure!(count > 0, "FLAC ended before its declared frame count");
                    read += count;
                }
                *position = self.next_frame + frames as u32;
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

fn wav_header(pcm: &[u8]) -> Result<[u8; 44]> {
    ensure!(pcm.len().is_multiple_of(2), "incomplete PCM frame");
    let bytes = u32::try_from(pcm.len())?;
    let riff_size = bytes
        .checked_add(36)
        .ok_or_else(|| anyhow::anyhow!("WAV size limit reached"))?;
    let mut header = HEADER;
    header[4..8].copy_from_slice(&riff_size.to_le_bytes());
    header[40..44].copy_from_slice(&bytes.to_le_bytes());
    Ok(header)
}

pub fn wav_bytes(pcm: &[u8]) -> Result<Vec<u8>> {
    let mut wav = Vec::with_capacity(HEADER.len() + pcm.len());
    wav.extend_from_slice(&wav_header(pcm)?);
    wav.extend_from_slice(pcm);
    Ok(wav)
}

pub(crate) struct WavDataUrl<'a> {
    prefix: &'a str,
    header: [u8; 44],
    pcm: &'a [u8],
}

impl<'a> WavDataUrl<'a> {
    pub(crate) fn new(prefix: &'a str, pcm: &'a [u8]) -> Result<Self> {
        Ok(Self {
            prefix,
            header: wav_header(pcm)?,
            pcm,
        })
    }

    pub(crate) fn length(&self) -> usize {
        self.prefix.len() + (self.header.len() + self.pcm.len()).div_ceil(3) * 4
    }
}

impl fmt::Display for WavDataUrl<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.prefix)?;
        if let Some((&first_sample_byte, rest)) = self.pcm.split_first() {
            // Complete the header's last Base64 triplet with one PCM byte.
            // Both slices can then be encoded directly, without a WAV copy.
            let mut first_triplets = [0; 45];
            first_triplets[..44].copy_from_slice(&self.header);
            first_triplets[44] = first_sample_byte;
            write!(
                formatter,
                "{}{}",
                Base64Display::new(&first_triplets, &STANDARD),
                Base64Display::new(rest, &STANDARD)
            )
        } else {
            write!(formatter, "{}", Base64Display::new(&self.header, &STANDARD))
        }
    }
}

pub(crate) fn wav_data_url(prefix: &str, pcm: &[u8]) -> Result<String> {
    let audio = WavDataUrl::new(prefix, pcm)?;
    let mut result = String::with_capacity(audio.length());
    write!(&mut result, "{audio}")?;
    Ok(result)
}

pub fn join_segments(segments: &[String]) -> String {
    let mut output = String::new();
    for segment in segments {
        append_file_segment(&mut output, segment);
    }
    output
}

pub(crate) fn append_file_segment(output: &mut String, segment: &str) {
    let segment = segment.trim();
    if segment.is_empty() {
        return;
    }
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

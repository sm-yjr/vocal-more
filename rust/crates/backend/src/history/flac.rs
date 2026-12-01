// SPDX-License-Identifier: GPL-3.0-only
use anyhow::{Result, ensure};
use sha2::{Digest, Sha256};
use std::{ffi::c_void, os::unix::ffi::OsStrExt, path::Path, ptr};
use tokio_util::sync::CancellationToken;

const FILE_DATA_FORMAT: u32 = u32::from_be_bytes(*b"ffmt");
const CLIENT_DATA_FORMAT: u32 = u32::from_be_bytes(*b"cfmt");
const FLAC: u32 = u32::from_be_bytes(*b"flac");
const LINEAR_PCM: u32 = u32::from_be_bytes(*b"lpcm");
const SIGNED_PACKED: u32 = (1 << 2) | (1 << 3);

#[derive(Default)]
#[repr(C)]
struct StreamFormat {
    sample_rate: f64,
    format_id: u32,
    flags: u32,
    bytes_per_packet: u32,
    frames_per_packet: u32,
    bytes_per_frame: u32,
    channels: u32,
    bits_per_channel: u32,
    reserved: u32,
}

#[repr(C)]
struct AudioBuffer {
    channels: u32,
    size: u32,
    data: *mut c_void,
}

#[repr(C)]
struct MonoBufferList {
    count: u32,
    buffer: AudioBuffer,
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFURLCreateFromFileSystemRepresentation(
        allocator: *const c_void,
        bytes: *const u8,
        length: isize,
        is_directory: u8,
    ) -> *const c_void;
    fn CFRelease(object: *const c_void);
}

#[link(name = "AudioToolbox", kind = "framework")]
unsafe extern "C" {
    fn ExtAudioFileOpenURL(url: *const c_void, file: *mut *mut c_void) -> i32;
    fn ExtAudioFileDispose(file: *mut c_void) -> i32;
    fn ExtAudioFileGetProperty(
        file: *mut c_void,
        property: u32,
        size: *mut u32,
        value: *mut c_void,
    ) -> i32;
    fn ExtAudioFileSetProperty(
        file: *mut c_void,
        property: u32,
        size: u32,
        value: *const c_void,
    ) -> i32;
    fn ExtAudioFileSeek(file: *mut c_void, frame: i64) -> i32;
    fn ExtAudioFileRead(file: *mut c_void, frames: *mut u32, buffers: *mut MonoBufferList) -> i32;
}

pub(crate) struct AudioFile(*mut c_void);

// SAFETY: This handle has unique ownership. It may move between blocking
// threads, but all reads/seeks require &mut self and are serialized.
unsafe impl Send for AudioFile {}

impl Drop for AudioFile {
    fn drop(&mut self) {
        // SAFETY: OpenURL returned this uniquely owned file handle.
        unsafe { ExtAudioFileDispose(self.0) };
    }
}

#[derive(Debug)]
pub(super) struct CodecStatus {
    status: i32,
    operation: &'static str,
}

impl std::fmt::Display for CodecStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} failed (OSStatus {})", self.operation, self.status)
    }
}

impl std::error::Error for CodecStatus {}

fn check(status: i32, operation: &'static str) -> Result<()> {
    if status != 0 {
        return Err(CodecStatus { status, operation }.into());
    }
    Ok(())
}

pub(super) fn verify(
    path: &Path,
    expected_frames: u32,
    expected_digest: &[u8],
    cancel: &CancellationToken,
) -> Result<()> {
    let digest = decode_digest(path, u64::from(expected_frames), cancel)?;
    ensure!(
        digest == expected_digest,
        "lossless PCM verification failed"
    );
    Ok(())
}

pub(super) fn declared_digest(path: &Path, cancel: &CancellationToken) -> Result<(u64, [u8; 32])> {
    let frames = declared_frames(path)?;
    Ok((frames, decode_digest(path, frames, cancel)?))
}

pub(crate) fn declared_frames(path: &Path) -> Result<u64> {
    use std::io::Read;
    let mut header = [0u8; 42];
    std::fs::File::open(path)?.read_exact(&mut header)?;
    ensure!(
        &header[..4] == b"fLaC" && header[4] & 0x7f == 0 && header[5..8] == [0, 0, 34],
        "missing FLAC STREAMINFO"
    );
    let min_block = u16::from_be_bytes(header[8..10].try_into()?);
    let max_block = u16::from_be_bytes(header[10..12].try_into()?);
    let fields = u64::from_be_bytes(header[18..26].try_into()?);
    ensure!(
        min_block >= 16 && max_block >= min_block && fields >> 44 > 0,
        "invalid FLAC STREAMINFO"
    );
    let frames = fields & ((1 << 36) - 1);
    if frames == 0 {
        return Err(super::UnverifiedAudioFormat.into());
    }
    Ok(frames)
}

impl AudioFile {
    pub(crate) fn open(path: &Path) -> Result<Self> {
        let bytes = path.as_os_str().as_bytes();
        // SAFETY: The byte slice stays live for the call. The returned URL is
        // released after OpenURL, which does not transfer the caller's reference.
        let file = unsafe {
            let url = CFURLCreateFromFileSystemRepresentation(
                ptr::null(),
                bytes.as_ptr(),
                bytes.len().try_into()?,
                0,
            );
            ensure!(!url.is_null(), "cannot create FLAC file URL");
            let mut file = ptr::null_mut();
            let status = ExtAudioFileOpenURL(url, &mut file);
            CFRelease(url);
            check(status, "open FLAC")?;
            ensure!(!file.is_null(), "AudioToolbox returned a null file");
            AudioFile(file)
        };
        let mut format = StreamFormat::default();
        let mut size = size_of::<StreamFormat>() as u32;
        // SAFETY: The property is an AudioStreamBasicDescription and format
        // provides initialized writable storage with the ABI's size and layout.
        check(
            unsafe {
                ExtAudioFileGetProperty(
                    file.0,
                    FILE_DATA_FORMAT,
                    &mut size,
                    ptr::from_mut(&mut format).cast(),
                )
            },
            "inspect FLAC format",
        )?;
        ensure!(
            size == size_of::<StreamFormat>() as u32 && format.format_id == FLAC,
            "unexpected FLAC source format"
        );
        // For FLAC, format flags specify the source bit depth.
        if format.sample_rate != 16_000.0 || format.channels != 1 || format.flags != 1 {
            return Err(super::UnverifiedAudioFormat.into());
        }
        let pcm = StreamFormat {
            sample_rate: 16_000.0,
            format_id: LINEAR_PCM,
            flags: SIGNED_PACKED,
            bytes_per_packet: 2,
            frames_per_packet: 1,
            bytes_per_frame: 2,
            channels: 1,
            bits_per_channel: 16,
            reserved: 0,
        };
        // SAFETY: PCM is a valid little-endian mono AudioStreamBasicDescription.
        check(
            unsafe {
                ExtAudioFileSetProperty(
                    file.0,
                    CLIENT_DATA_FORMAT,
                    size,
                    ptr::from_ref(&pcm).cast(),
                )
            },
            "configure FLAC decoder",
        )?;

        Ok(file)
    }

    pub(crate) fn seek(&mut self, frame: u32) -> Result<()> {
        // SAFETY: The live handle is exclusively borrowed for this call.
        check(
            unsafe { ExtAudioFileSeek(self.0, i64::from(frame)) },
            "seek FLAC",
        )
    }

    pub(crate) fn read(&mut self, pcm: &mut [u8]) -> Result<usize> {
        let mut frames = (pcm.len() / 2).try_into()?;
        let mut list = MonoBufferList {
            count: 1,
            buffer: AudioBuffer {
                channels: 1,
                size: pcm.len().try_into()?,
                data: pcm.as_mut_ptr().cast(),
            },
        };
        // SAFETY: The buffer is writable for its declared size and the handle is
        // exclusively borrowed. Core Audio writes little-endian PCM16.
        check(
            unsafe { ExtAudioFileRead(self.0, &mut frames, &mut list) },
            "decode FLAC",
        )?;
        ensure!(frames as usize <= pcm.len() / 2, "invalid FLAC frame count");
        ensure!(list.buffer.size == frames * 2, "invalid FLAC byte count");
        Ok(list.buffer.size as usize)
    }
}

fn decode_digest(
    path: &Path,
    expected_frames: u64,
    cancel: &CancellationToken,
) -> Result<[u8; 32]> {
    let mut file = AudioFile::open(path)?;
    let mut buffer = [0; 64 * 1024];
    let mut total = 0;
    let mut digest = Sha256::new();
    loop {
        ensure!(!cancel.is_cancelled(), "history verification cancelled");
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        total += (count / 2) as u64;
        ensure!(total <= expected_frames, "decoded FLAC has excess frames");
        digest.update(&buffer[..count]);
    }
    ensure!(total == expected_frames, "incomplete FLAC decode");
    Ok(digest.finalize().into())
}

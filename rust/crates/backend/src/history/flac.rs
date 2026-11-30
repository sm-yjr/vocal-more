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
    fn ExtAudioFileRead(file: *mut c_void, frames: *mut u32, buffers: *mut MonoBufferList) -> i32;
}

struct AudioFile(*mut c_void);

impl Drop for AudioFile {
    fn drop(&mut self) {
        // SAFETY: OpenURL returned this uniquely owned file handle.
        unsafe { ExtAudioFileDispose(self.0) };
    }
}

fn check(status: i32, operation: &str) -> Result<()> {
    ensure!(status == 0, "{operation} failed (OSStatus {status})");
    Ok(())
}

pub(super) fn verify(
    path: &Path,
    expected_frames: u32,
    expected_digest: &[u8],
    cancel: &CancellationToken,
) -> Result<()> {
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
        size == size_of::<StreamFormat>() as u32 && format.format_id == FLAC
            && format.sample_rate == 16_000.0 && format.channels == 1
            // For FLAC, format flags specify the source bit depth.
            && format.flags == 1,
        "unexpected FLAC source format"
    );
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
            ExtAudioFileSetProperty(file.0, CLIENT_DATA_FORMAT, size, ptr::from_ref(&pcm).cast())
        },
        "configure FLAC decoder",
    )?;

    let mut buffer = [0i16; 32768];
    let mut total = 0;
    let mut digest = Sha256::new();
    loop {
        ensure!(!cancel.is_cancelled(), "history verification cancelled");
        let mut frames = buffer.len() as u32;
        let mut list = MonoBufferList {
            count: 1,
            buffer: AudioBuffer {
                channels: 1,
                size: frames * 2,
                data: buffer.as_mut_ptr().cast(),
            },
        };
        // SAFETY: The one-element AudioBufferList points to a writable 64 KiB
        // buffer of the declared capacity. Check the returned size before use.
        check(
            unsafe { ExtAudioFileRead(file.0, &mut frames, &mut list) },
            "decode FLAC",
        )?;
        ensure!(frames <= buffer.len() as u32, "invalid FLAC frame count");
        if frames == 0 {
            break;
        }
        ensure!(list.buffer.size == frames * 2, "invalid FLAC byte count");
        total += u64::from(frames);
        ensure!(
            total <= u64::from(expected_frames),
            "decoded FLAC has excess frames"
        );
        // SAFETY: These are the initialized bytes written by ExtAudioFileRead.
        let bytes = unsafe {
            std::slice::from_raw_parts(buffer.as_ptr().cast(), list.buffer.size as usize)
        };
        digest.update(bytes);
    }
    ensure!(
        total == u64::from(expected_frames) && &digest.finalize()[..] == expected_digest,
        "lossless PCM verification failed"
    );
    Ok(())
}

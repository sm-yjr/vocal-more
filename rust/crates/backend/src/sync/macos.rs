// SPDX-License-Identifier: GPL-3.0-only
//! macOS iCloud Drive path resolution, ubiquitous-item download trigger,
//! and local-only hardware fingerprint bridge.

use anyhow::Result;
use std::path::{Path, PathBuf};

/// Root iCloud Drive CloudDocs directory on macOS:
/// `$HOME/Library/Mobile Documents/com~apple~CloudDocs`.
/// Returns `Some(path)` only if iCloud Drive is present as a directory.
pub fn icloud_drive_root() -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        let home = std::env::var_os("HOME")?;
        if home.is_empty() {
            return None;
        }
        let cloud_docs = PathBuf::from(home)
            .join("Library")
            .join("Mobile Documents")
            .join("com~apple~CloudDocs");
        if !cloud_docs.is_dir() {
            return None;
        }
        Some(cloud_docs)
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

/// Default iCloud Drive sync folder on macOS:
/// `$HOME/Library/Mobile Documents/com~apple~CloudDocs/Vocal More/sync`.
/// Returns `None` if iCloud Drive is unavailable or on non-macOS targets.
pub fn default_icloud_sync_dir() -> Option<PathBuf> {
    icloud_drive_root().map(|cloud_docs| cloud_docs.join("Vocal More").join("sync"))
}

/// Parses an iCloud Drive evicted placeholder filename `.<logical>.icloud`
/// and returns `<logical>` when valid.
pub fn parse_icloud_placeholder_name(file_name: &str) -> Option<String> {
    let inner = file_name.strip_prefix('.')?.strip_suffix(".icloud")?;
    if inner.is_empty() || inner.starts_with('.') {
        return None;
    }
    Some(inner.to_owned())
}

/// Computes a local-only hardware fingerprint using Darwin `gethostuuid(2)`
/// hashed with SHA-256 (truncated to 32 hex characters).
///
/// This fingerprint MUST stay strictly local in `icloud-sync-state.json`
/// and MUST NEVER be written to any cloud sync file.
pub fn hardware_fingerprint() -> Option<String> {
    #[cfg(target_os = "macos")]
    {
        use sha2::{Digest, Sha256};

        #[repr(C)]
        struct Timespec {
            tv_sec: i64,
            tv_nsec: i64,
        }

        unsafe extern "C" {
            fn gethostuuid(id: *mut u8, wait: *const Timespec) -> i32;
        }

        let mut raw_uuid = [0u8; 16];
        let timeout = Timespec {
            tv_sec: 0,
            tv_nsec: 100_000_000,
        };
        let rc = unsafe { gethostuuid(raw_uuid.as_mut_ptr(), &timeout) };
        if rc != 0 || raw_uuid == [0u8; 16] {
            return None;
        }

        let mut hasher = Sha256::new();
        hasher.update(b"vocal-more:hw-fp:v1:");
        hasher.update(raw_uuid);
        let digest = hasher.finalize();
        Some(hex_encode(&digest[..16]))
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

/// Non-blockingly requests macOS iCloud Drive to download an evicted ubiquitous
/// item via `NSFileManager.defaultManager.startDownloadingUbiquitousItemAtURL:error:`.
///
/// Returns `Ok(true)` if Foundation accepted the download request, `Ok(false)`
/// if the path is not an iCloud ubiquitous item or on non-macOS platforms.
pub fn trigger_ubiquitous_download(path: &Path) -> Result<bool> {
    #[cfg(target_os = "macos")]
    {
        use std::ffi::{CString, c_char, c_void};
        use std::os::unix::ffi::OsStrExt;

        #[link(name = "Foundation", kind = "framework")]
        unsafe extern "C" {}

        #[link(name = "objc")]
        unsafe extern "C" {
            fn objc_getClass(name: *const c_char) -> *mut c_void;
            fn sel_registerName(name: *const c_char) -> *mut c_void;
            fn objc_msgSend();
            fn objc_autoreleasePoolPush() -> *mut c_void;
            fn objc_autoreleasePoolPop(pool: *mut c_void);
        }

        struct AutoreleasePool(*mut c_void);
        impl Drop for AutoreleasePool {
            fn drop(&mut self) {
                if !self.0.is_null() {
                    unsafe { objc_autoreleasePoolPop(self.0) };
                }
            }
        }

        let c_path = CString::new(path.as_os_str().as_bytes())?;
        let _pool = AutoreleasePool(unsafe { objc_autoreleasePoolPush() });

        unsafe {
            let ns_string_cls = objc_getClass(c"NSString".as_ptr());
            let ns_url_cls = objc_getClass(c"NSURL".as_ptr());
            let ns_fm_cls = objc_getClass(c"NSFileManager".as_ptr());
            if ns_string_cls.is_null() || ns_url_cls.is_null() || ns_fm_cls.is_null() {
                return Ok(false);
            }

            let sel_str_utf8 = sel_registerName(c"stringWithUTF8String:".as_ptr());
            let msg_str_utf8: unsafe extern "C" fn(
                *mut c_void,
                *mut c_void,
                *const c_char,
            ) -> *mut c_void = std::mem::transmute(objc_msgSend as *const ());
            let ns_path = msg_str_utf8(ns_string_cls, sel_str_utf8, c_path.as_ptr());
            if ns_path.is_null() {
                return Ok(false);
            }

            let sel_file_url = sel_registerName(c"fileURLWithPath:".as_ptr());
            let msg_file_url: unsafe extern "C" fn(
                *mut c_void,
                *mut c_void,
                *mut c_void,
            ) -> *mut c_void = std::mem::transmute(objc_msgSend as *const ());
            let ns_url = msg_file_url(ns_url_cls, sel_file_url, ns_path);
            if ns_url.is_null() {
                return Ok(false);
            }

            let sel_default_mgr = sel_registerName(c"defaultManager".as_ptr());
            let msg_default_mgr: unsafe extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void =
                std::mem::transmute(objc_msgSend as *const ());
            let fm = msg_default_mgr(ns_fm_cls, sel_default_mgr);
            if fm.is_null() {
                return Ok(false);
            }

            let sel_start_dl =
                sel_registerName(c"startDownloadingUbiquitousItemAtURL:error:".as_ptr());
            let msg_start_dl: unsafe extern "C" fn(
                *mut c_void,
                *mut c_void,
                *mut c_void,
                *mut *mut c_void,
            ) -> i8 = std::mem::transmute(objc_msgSend as *const ());
            let mut err: *mut c_void = std::ptr::null_mut();
            let started = msg_start_dl(fm, sel_start_dl, ns_url, &mut err);
            Ok(started != 0)
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = path;
        Ok(false)
    }
}

#[cfg(target_os = "macos")]
fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_icloud_placeholder_names() {
        assert_eq!(
            parse_icloud_placeholder_name(".550e8400-e29b-41d4-a716-446655440000.json.icloud"),
            Some("550e8400-e29b-41d4-a716-446655440000.json".into())
        );
        assert_eq!(parse_icloud_placeholder_name("normal.json"), None);
        assert_eq!(parse_icloud_placeholder_name("..hidden.icloud"), None);
        assert_eq!(parse_icloud_placeholder_name("..icloud"), None);
        assert_eq!(parse_icloud_placeholder_name(".icloud"), None);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_hardware_fingerprint_is_stable_32_hex() {
        let fp1 = hardware_fingerprint().expect("macOS gethostuuid should succeed");
        let fp2 = hardware_fingerprint().expect("macOS gethostuuid should succeed");
        assert_eq!(fp1, fp2);
        assert_eq!(fp1.len(), 32);
        assert!(fp1.bytes().all(|b| b.is_ascii_hexdigit()));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_trigger_ubiquitous_download_handles_non_icloud_path_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("550e8400-e29b-41d4-a716-446655440000.json");
        let res = trigger_ubiquitous_download(&path).unwrap();
        assert!(!res);
    }
}

// SPDX-License-Identifier: GPL-3.0-only
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::{fs, io::Write, path::Path};

pub const MAX_DOCUMENT_BYTES: u64 = 2 * 1024 * 1024;

pub fn read_yaml(path: &Path) -> Result<Option<Value>> {
    if !path.try_exists()? {
        return Ok(None);
    }
    ensure!(
        fs::metadata(path)?.len() <= MAX_DOCUMENT_BYTES,
        "document exceeds 2 MiB"
    );
    let text = fs::read_to_string(path).context("cannot read settings document")?;
    // Never include parser snippets: a malformed document can contain API keys.
    serde_saphyr::from_str(&text)
        .map(Some)
        .map_err(|_| anyhow::anyhow!("invalid YAML document"))
}

pub fn write_yaml(path: &Path, value: &impl serde::Serialize) -> Result<()> {
    write_yaml_with_sync_hook(path, value, None)?.require_sync()
}

pub(crate) type DirectorySyncHook = std::sync::Arc<dyn Fn() -> std::io::Result<()> + Send + Sync>;

pub(crate) fn write_yaml_with_sync_hook(
    path: &Path,
    value: &impl serde::Serialize,
    before_sync: Option<&DirectorySyncHook>,
) -> Result<Durability> {
    let text = encode_yaml(value)?;
    prepare_atomic_write_limited(path, text.as_bytes(), MAX_DOCUMENT_BYTES)?
        .commit_with_sync_hook(before_sync)
}

pub(crate) fn encode_yaml(value: &impl serde::Serialize) -> Result<String> {
    let text = serde_saphyr::to_string(value).context("cannot serialize settings document")?;
    ensure!(
        text.len() as u64 <= MAX_DOCUMENT_BYTES,
        "document exceeds 2 MiB"
    );
    Ok(text)
}

pub fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    atomic_write_limited(path, bytes, MAX_DOCUMENT_BYTES)
}

/// A durable temporary file is invisible until explicitly committed. Dropping
/// a preparation (cancellation/failure) removes only its own temporary file.
pub struct PreparedWrite {
    temporary: tempfile::TempPath,
    destination: std::path::PathBuf,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum Durability {
    Confirmed,
    DirectorySyncFailed,
}

#[derive(Debug)]
pub(crate) struct DirectorySyncFailed;

impl std::fmt::Display for DirectorySyncFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("document published, but parent-directory sync failed twice")
    }
}

impl std::error::Error for DirectorySyncFailed {}

impl Durability {
    pub(crate) fn require_sync(self) -> Result<()> {
        if matches!(self, Self::DirectorySyncFailed) {
            return Err(DirectorySyncFailed.into());
        }
        Ok(())
    }

    pub(crate) fn warn_if_uncertain(self) {
        if matches!(self, Self::DirectorySyncFailed) {
            let _ = writeln!(
                std::io::stderr(),
                "warning: document published, but parent-directory sync failed twice"
            );
        }
    }
}

impl PreparedWrite {
    pub fn commit(self) -> Result<()> {
        self.commit_with_sync_hook(None)?.require_sync()
    }

    // An error here means the destination was never replaced. Directory
    // sync can only affect the durability of an already published document.
    pub(crate) fn commit_with_sync_hook(
        self,
        before_sync: Option<&DirectorySyncHook>,
    ) -> Result<Durability> {
        let parent = self
            .destination
            .parent()
            .context("document needs a parent directory")?;
        fs::rename(&self.temporary, &self.destination)?;
        let sync_parent = || -> std::io::Result<()> {
            if let Some(hook) = before_sync {
                hook()?;
            }
            sync_directory(parent)
        };
        Ok(if sync_parent().is_ok() || sync_parent().is_ok() {
            Durability::Confirmed
        } else {
            Durability::DirectorySyncFailed
        })
    }
}

pub fn prepare_atomic_write_limited(
    path: &Path,
    bytes: &[u8],
    limit: u64,
) -> Result<PreparedWrite> {
    ensure!(bytes.len() as u64 <= limit, "document exceeds size limit");
    let parent = path.parent().context("document needs a parent directory")?;
    fs::create_dir_all(parent)?;
    let mut file = tempfile::Builder::new()
        .prefix(".history-prepared-")
        .suffix(".tmp")
        .tempfile_in(parent)?;
    file.write_all(bytes)?;
    file.as_file().sync_all()?;
    Ok(PreparedWrite {
        temporary: file.into_temp_path(),
        destination: path.into(),
    })
}

pub fn atomic_write_limited(path: &Path, bytes: &[u8], limit: u64) -> Result<()> {
    prepare_atomic_write_limited(path, bytes, limit)?.commit()
}

/// Install a process-crash recovery record before text delivery. The publisher
/// later uses the full-sync index path for confirmed power-loss durability.
pub(crate) fn write_commit_journal(path: &Path, value: &impl serde::Serialize) -> Result<()> {
    let bytes = serde_json::to_vec(value)?;
    ensure!(
        bytes.len() as u64 <= MAX_DOCUMENT_BYTES,
        "commit journal exceeds size limit"
    );
    let parent = path
        .parent()
        .context("commit journal needs a parent directory")?;
    let mut file = tempfile::Builder::new()
        .prefix(".commit-prepared-")
        .suffix(".tmp")
        .tempfile_in(parent)?;
    file.write_all(&bytes)?;
    file.as_file().sync_data()?;
    fs::rename(file.path(), path)?;
    Ok(())
}

pub(crate) fn sync_directory(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    fs::File::open(path)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

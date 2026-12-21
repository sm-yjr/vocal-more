// SPDX-License-Identifier: GPL-3.0-only
//! Rolling segmented WAV storage + SQLite timeline index for Always-On mode.
use anyhow::{Context, Result, bail, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    fs::{self, File, OpenOptions},
    io::{BufWriter, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;
use vocal_more_core::runtime::SPEECH_RMS_THRESHOLD;

pub const SAMPLE_RATE: u32 = vocal_more_core::SAMPLE_RATE;
pub const CHANNELS: u16 = 1;
pub const PCM_BYTES_PER_MS: u64 = (SAMPLE_RATE as u64 * CHANNELS as u64 * 2) / 1_000;
const WAV_HEADER_BYTES: u64 = 44;
const ACTIVE_FLUSH_INTERVAL_BYTES: u64 = 32 * 1024;
const MAX_WAV_PCM_BYTES: u64 = u32::MAX as u64 - 36;
const MAX_RETAINED_EVENTS: i64 = 5_000;
const SCHEMA_VERSION: u32 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetentionPolicy {
    pub retention_hours: u64,
    pub max_storage_mb: u64,
    pub segment_seconds: u64,
}

impl Default for RetentionPolicy {
    fn default() -> Self {
        Self {
            retention_hours: 24,
            max_storage_mb: 1024,
            segment_seconds: 60,
        }
    }
}

impl RetentionPolicy {
    pub fn max_storage_bytes(self) -> u64 {
        self.max_storage_mb.saturating_mul(1024 * 1024)
    }

    pub fn retention_ms(self) -> u64 {
        self.retention_hours.saturating_mul(3_600_000)
    }

    pub fn segment_target_bytes(self) -> u64 {
        self.segment_seconds
            .max(1)
            .saturating_mul(SAMPLE_RATE as u64 * 2)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TimelineSegment {
    pub id: String,
    pub session_id: String,
    pub start_unix_ms: u64,
    pub end_unix_ms: u64,
    pub sample_rate: u32,
    pub channels: u16,
    pub pcm_bytes: u64,
    pub duration_ms: u64,
    pub speech_ms: u64,
    pub peak_rms: f64,
    pub avg_rms: f64,
    pub file_name: String,
    pub status: String,
    pub discontinuity: bool,
    pub device_name: String,
    pub created_unix_ms: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MarkedSpan {
    pub id: String,
    pub kind: String,
    pub start_unix_ms: u64,
    pub end_unix_ms: u64,
    pub recording_id: Option<String>,
    pub app_bundle_id: Option<String>,
    pub app_name: Option<String>,
    pub window_title: Option<String>,
    pub transcript: String,
    pub status: String,
    pub metadata: Value,
    pub created_unix_ms: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TimelineEventRecord {
    pub id: i64,
    pub unix_ms: u64,
    pub kind: String,
    pub detail: Value,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct StorageSummary {
    pub total_bytes: u64,
    pub segment_count: u64,
    pub sealed_segment_count: u64,
    pub span_count: u64,
    pub oldest_unix_ms: Option<u64>,
    pub newest_unix_ms: Option<u64>,
    pub total_duration_ms: u64,
    pub total_speech_ms: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct PruneReport {
    pub deleted_segments: u64,
    pub freed_bytes: u64,
}

#[derive(Clone, Debug)]
pub struct AudioRangeSlice {
    pub pcm: Vec<u8>,
    pub requested_start_unix_ms: u64,
    pub requested_end_unix_ms: u64,
    pub actual_start_unix_ms: Option<u64>,
    pub actual_end_unix_ms: Option<u64>,
    pub covered_ms: u64,
    pub missing_gap_ms: u64,
    pub has_discontinuity: bool,
    pub segment_ids: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct AppendOutcome {
    pub frame_start_unix_ms: u64,
    pub frame_end_unix_ms: u64,
    pub active_segment_duration_ms: u64,
    pub sealed: Option<TimelineSegment>,
}

struct ActiveSegmentWriter {
    id: String,
    session_id: String,
    start_unix_ms: u64,
    pcm_bytes: u64,
    unflushed_bytes: u64,
    speech_ms: u64,
    peak_rms: f64,
    rms_sum: f64,
    rms_blocks: u64,
    file_name: String,
    part_path: PathBuf,
    final_path: PathBuf,
    device_name: String,
    created_unix_ms: u64,
    writer: BufWriter<File>,
}

impl ActiveSegmentWriter {
    fn duration_ms(&self) -> u64 {
        self.pcm_bytes / PCM_BYTES_PER_MS
    }

    fn end_unix_ms(&self) -> u64 {
        self.start_unix_ms.saturating_add(self.duration_ms())
    }

    fn avg_rms(&self) -> f64 {
        if self.rms_blocks == 0 {
            0.0
        } else {
            self.rms_sum / self.rms_blocks as f64
        }
    }
}

pub struct AlwaysOnStore {
    root: PathBuf,
    segments_dir: PathBuf,
    conn: Connection,
    active: Option<ActiveSegmentWriter>,
    last_segment_end_unix_ms: u64,
}

impl AlwaysOnStore {
    pub fn open(root: impl AsRef<Path>) -> Result<Self> {
        let root = root.as_ref().to_path_buf();
        let segments_dir = root.join("segments");
        fs::create_dir_all(&segments_dir).context("create always_on segments directory")?;
        let db_path = root.join("timeline.sqlite");
        let conn = Connection::open(&db_path).context("open always_on timeline.sqlite")?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "busy_timeout", 3000)?;
        init_schema(&conn)?;

        let mut store = Self {
            root,
            segments_dir,
            conn,
            active: None,
            last_segment_end_unix_ms: 0,
        };
        store.recover_unsealed()?;
        store.last_segment_end_unix_ms = store.query_max_end_unix_ms()?;
        Ok(store)
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn active_segment_duration_ms(&self) -> u64 {
        self.active.as_ref().map_or(0, ActiveSegmentWriter::duration_ms)
    }

    pub fn append_pcm(
        &mut self,
        session_id: &str,
        wall_unix_ms: u64,
        pcm: &[u8],
        rms: f64,
        device_name: &str,
        segment_target_bytes: u64,
    ) -> Result<AppendOutcome> {
        ensure!(
            !pcm.is_empty() && pcm.len().is_multiple_of(2),
            "always-on PCM chunk must contain complete 16-bit mono frames"
        );
        if self.active.is_none() {
            let start_unix_ms = wall_unix_ms.max(self.last_segment_end_unix_ms);
            self.open_segment(session_id, start_unix_ms, device_name)?;
        }
        let active = self.active.as_mut().expect("active segment opened");
        let frame_start_unix_ms = active.end_unix_ms();
        let pcm_len = pcm.len() as u64;
        ensure!(
            active.pcm_bytes.saturating_add(pcm_len) <= MAX_WAV_PCM_BYTES,
            "segment exceeded WAV size limit"
        );
        active.writer.write_all(pcm)?;
        active.pcm_bytes += pcm_len;
        active.unflushed_bytes += pcm_len;
        let frame_ms = pcm_len / PCM_BYTES_PER_MS;
        let clamped_rms = if rms.is_finite() { rms.max(0.0) } else { 0.0 };
        if clamped_rms >= SPEECH_RMS_THRESHOLD {
            active.speech_ms = active.speech_ms.saturating_add(frame_ms);
        }
        if clamped_rms > active.peak_rms {
            active.peak_rms = clamped_rms;
        }
        active.rms_sum += clamped_rms;
        active.rms_blocks += 1;
        let frame_end_unix_ms = active.end_unix_ms();

        let target = segment_target_bytes.max(SAMPLE_RATE as u64 * 2);
        let should_roll = active.pcm_bytes >= target;
        if !should_roll && active.unflushed_bytes >= ACTIVE_FLUSH_INTERVAL_BYTES {
            active.writer.flush()?;
            active.unflushed_bytes = 0;
            self.sync_active_metadata()?;
        }

        let sealed = if should_roll {
            self.seal_active(false)?
        } else {
            None
        };

        Ok(AppendOutcome {
            frame_start_unix_ms,
            frame_end_unix_ms,
            active_segment_duration_ms: self.active_segment_duration_ms(),
            sealed,
        })
    }

    pub fn seal_active(&mut self, discontinuity: bool) -> Result<Option<TimelineSegment>> {
        let Some(mut active) = self.active.take() else {
            return Ok(None);
        };
        let duration_ms = active.duration_ms();
        let end_unix_ms = active.end_unix_ms();
        let avg_rms = active.avg_rms();
        active.writer.flush()?;
        let mut file = active.writer.into_inner().map_err(|e| e.into_error())?;
        if active.pcm_bytes == 0 {
            drop(file);
            let _ = fs::remove_file(&active.part_path);
            self.conn
                .execute("DELETE FROM segments WHERE id = ?1", params![active.id])?;
            return Ok(None);
        }
        write_wav_header(&mut file, active.pcm_bytes as u32)?;
        file.flush()?;
        drop(file);
        fs::rename(&active.part_path, &active.final_path)
            .with_context(|| format!("seal segment {}", active.file_name))?;

        self.conn.execute(
            "UPDATE segments
             SET end_unix_ms = ?2, pcm_bytes = ?3, duration_ms = ?4, speech_ms = ?5,
                 peak_rms = ?6, avg_rms = ?7, status = 'sealed', discontinuity = ?8
             WHERE id = ?1",
            params![
                active.id,
                end_unix_ms as i64,
                active.pcm_bytes as i64,
                duration_ms as i64,
                active.speech_ms as i64,
                active.peak_rms,
                avg_rms,
                i64::from(discontinuity),
            ],
        )?;
        self.last_segment_end_unix_ms = self.last_segment_end_unix_ms.max(end_unix_ms);
        Ok(Some(TimelineSegment {
            id: active.id,
            session_id: active.session_id,
            start_unix_ms: active.start_unix_ms,
            end_unix_ms,
            sample_rate: SAMPLE_RATE,
            channels: CHANNELS,
            pcm_bytes: active.pcm_bytes,
            duration_ms,
            speech_ms: active.speech_ms,
            peak_rms: active.peak_rms,
            avg_rms,
            file_name: active.file_name,
            status: "sealed".into(),
            discontinuity,
            device_name: active.device_name,
            created_unix_ms: active.created_unix_ms,
        }))
    }

    pub fn flush_active(&mut self) -> Result<()> {
        if let Some(active) = self.active.as_mut() {
            active.writer.flush()?;
            active.unflushed_bytes = 0;
            self.sync_active_metadata()?;
        }
        Ok(())
    }

    pub fn extract_pcm_range(
        &mut self,
        start_unix_ms: u64,
        end_unix_ms: u64,
    ) -> Result<AudioRangeSlice> {
        ensure!(
            end_unix_ms > start_unix_ms,
            "range end_unix_ms must be greater than start_unix_ms"
        );
        self.flush_active()?;
        let segments = self.query_overlapping_segments(start_unix_ms, end_unix_ms)?;
        let requested_ms = end_unix_ms - start_unix_ms;
        let mut pcm = Vec::new();
        let mut actual_start: Option<u64> = None;
        let mut actual_end: Option<u64> = None;
        let mut covered_ms = 0u64;
        let mut has_discontinuity = false;
        let mut segment_ids = Vec::new();

        for seg in segments {
            let overlap_start = seg.start_unix_ms.max(start_unix_ms);
            let overlap_end = seg.end_unix_ms.min(end_unix_ms);
            if overlap_end <= overlap_start || seg.pcm_bytes == 0 {
                continue;
            }
            let start_offset = ((overlap_start - seg.start_unix_ms) * PCM_BYTES_PER_MS) & !1;
            let end_offset = (((overlap_end - seg.start_unix_ms) * PCM_BYTES_PER_MS) & !1)
                .min(seg.pcm_bytes & !1);
            if end_offset <= start_offset {
                continue;
            }
            let path = self.segment_file_path(&seg);
            if !path.is_file() {
                continue;
            }
            let mut file = File::open(&path)
                .with_context(|| format!("open always-on segment {}", path.display()))?;
            let file_len = file.metadata()?.len();
            let readable_pcm = file_len.saturating_sub(WAV_HEADER_BYTES) & !1;
            let clamped_end = end_offset.min(readable_pcm);
            if clamped_end <= start_offset {
                continue;
            }
            let to_read = (clamped_end - start_offset) as usize;
            file.seek(SeekFrom::Start(WAV_HEADER_BYTES + start_offset))?;
            let prev_len = pcm.len();
            pcm.resize(prev_len + to_read, 0);
            file.read_exact(&mut pcm[prev_len..])?;

            let seg_covered_ms = (clamped_end - start_offset) / PCM_BYTES_PER_MS;
            let seg_actual_start = seg.start_unix_ms + start_offset / PCM_BYTES_PER_MS;
            let seg_actual_end = seg_actual_start + seg_covered_ms;
            if actual_start.is_none() {
                actual_start = Some(seg_actual_start);
            }
            actual_end = Some(seg_actual_end);
            covered_ms = covered_ms.saturating_add(seg_covered_ms);
            has_discontinuity |= seg.discontinuity;
            segment_ids.push(seg.id);
        }

        let missing_gap_ms = requested_ms.saturating_sub(covered_ms);
        Ok(AudioRangeSlice {
            pcm,
            requested_start_unix_ms: start_unix_ms,
            requested_end_unix_ms: end_unix_ms,
            actual_start_unix_ms: actual_start,
            actual_end_unix_ms: actual_end,
            covered_ms,
            missing_gap_ms,
            has_discontinuity,
            segment_ids,
        })
    }

    pub fn write_slice_wav(&self, slice: &AudioRangeSlice, destination: &Path) -> Result<()> {
        ensure!(!slice.pcm.is_empty(), "audio slice contains no PCM frames");
        ensure!(
            slice.pcm.len() as u64 <= MAX_WAV_PCM_BYTES && slice.pcm.len().is_multiple_of(2),
            "invalid audio slice size"
        );
        let mut file = File::create(destination)?;
        write_wav_header(&mut file, slice.pcm.len() as u32)?;
        file.write_all(&slice.pcm)?;
        file.flush()?;
        Ok(())
    }

    pub fn record_span(&mut self, span: &MarkedSpan) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO spans (
                id, kind, start_unix_ms, end_unix_ms, recording_id,
                app_bundle_id, app_name, window_title, transcript, status,
                metadata_json, created_unix_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            params![
                span.id,
                span.kind,
                span.start_unix_ms as i64,
                span.end_unix_ms as i64,
                span.recording_id,
                span.app_bundle_id,
                span.app_name,
                span.window_title,
                span.transcript,
                span.status,
                span.metadata.to_string(),
                span.created_unix_ms as i64,
            ],
        )?;
        Ok(())
    }

    pub fn record_event(&mut self, unix_ms: u64, kind: &str, detail: &Value) -> Result<()> {
        self.conn.execute(
            "INSERT INTO events (unix_ms, kind, detail_json) VALUES (?1, ?2, ?3)",
            params![unix_ms as i64, kind, detail.to_string()],
        )?;
        Ok(())
    }

    pub fn list_segments(
        &mut self,
        start_unix_ms: Option<u64>,
        end_unix_ms: Option<u64>,
        limit: usize,
    ) -> Result<Vec<TimelineSegment>> {
        self.flush_active()?;
        let limit = limit.clamp(1, 500) as i64;
        let start = start_unix_ms.unwrap_or(0) as i64;
        let end = end_unix_ms.unwrap_or(i64::MAX as u64) as i64;
        let mut stmt = self.conn.prepare(
            "SELECT id, session_id, start_unix_ms, end_unix_ms, sample_rate, channels,
                    pcm_bytes, duration_ms, speech_ms, peak_rms, avg_rms, file_name,
                    status, discontinuity, device_name, created_unix_ms
             FROM segments
             WHERE end_unix_ms >= ?1 AND start_unix_ms <= ?2
             ORDER BY start_unix_ms DESC
             LIMIT ?3",
        )?;
        let rows = stmt
            .query_map(params![start, end, limit], row_to_segment)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn list_spans(
        &self,
        start_unix_ms: Option<u64>,
        end_unix_ms: Option<u64>,
        limit: usize,
    ) -> Result<Vec<MarkedSpan>> {
        let limit = limit.clamp(1, 500) as i64;
        let start = start_unix_ms.unwrap_or(0) as i64;
        let end = end_unix_ms.unwrap_or(i64::MAX as u64) as i64;
        let mut stmt = self.conn.prepare(
            "SELECT id, kind, start_unix_ms, end_unix_ms, recording_id,
                    app_bundle_id, app_name, window_title, transcript, status,
                    metadata_json, created_unix_ms
             FROM spans
             WHERE end_unix_ms >= ?1 AND start_unix_ms <= ?2
             ORDER BY start_unix_ms DESC
             LIMIT ?3",
        )?;
        let rows = stmt
            .query_map(params![start, end, limit], |row| {
                let meta_raw: String = row.get(10)?;
                let metadata = serde_json::from_str(&meta_raw).unwrap_or_else(|_| json!({}));
                Ok(MarkedSpan {
                    id: row.get(0)?,
                    kind: row.get(1)?,
                    start_unix_ms: row.get::<_, i64>(2)?.max(0) as u64,
                    end_unix_ms: row.get::<_, i64>(3)?.max(0) as u64,
                    recording_id: row.get(4)?,
                    app_bundle_id: row.get(5)?,
                    app_name: row.get(6)?,
                    window_title: row.get(7)?,
                    transcript: row.get(8)?,
                    status: row.get(9)?,
                    metadata,
                    created_unix_ms: row.get::<_, i64>(11)?.max(0) as u64,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn list_events(&self, limit: usize) -> Result<Vec<TimelineEventRecord>> {
        let limit = limit.clamp(1, 500) as i64;
        let mut stmt = self.conn.prepare(
            "SELECT id, unix_ms, kind, detail_json
             FROM events
             ORDER BY id DESC
             LIMIT ?1",
        )?;
        let rows = stmt
            .query_map(params![limit], |row| {
                let raw: String = row.get(3)?;
                Ok(TimelineEventRecord {
                    id: row.get(0)?,
                    unix_ms: row.get::<_, i64>(1)?.max(0) as u64,
                    kind: row.get(2)?,
                    detail: serde_json::from_str(&raw).unwrap_or_else(|_| json!({})),
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn storage_summary(&self) -> Result<StorageSummary> {
        let mut summary: StorageSummary = self.conn.query_row(
            "SELECT
                COALESCE(SUM(pcm_bytes + 44), 0),
                COUNT(*),
                COALESCE(SUM(CASE WHEN status IN ('sealed', 'recovered') THEN 1 ELSE 0 END), 0),
                MIN(start_unix_ms),
                MAX(end_unix_ms),
                COALESCE(SUM(duration_ms), 0),
                COALESCE(SUM(speech_ms), 0)
             FROM segments",
            [],
            |row| {
                Ok(StorageSummary {
                    total_bytes: row.get::<_, i64>(0)?.max(0) as u64,
                    segment_count: row.get::<_, i64>(1)?.max(0) as u64,
                    sealed_segment_count: row.get::<_, i64>(2)?.max(0) as u64,
                    span_count: 0,
                    oldest_unix_ms: row.get::<_, Option<i64>>(3)?.map(|v| v.max(0) as u64),
                    newest_unix_ms: row.get::<_, Option<i64>>(4)?.map(|v| v.max(0) as u64),
                    total_duration_ms: row.get::<_, i64>(5)?.max(0) as u64,
                    total_speech_ms: row.get::<_, i64>(6)?.max(0) as u64,
                })
            },
        )?;
        summary.span_count = self
            .conn
            .query_row("SELECT COUNT(*) FROM spans", [], |r| r.get::<_, i64>(0))?
            .max(0) as u64;
        if let Some(active) = &self.active {
            let active_disk = active.pcm_bytes + WAV_HEADER_BYTES;
            // Ensure in-memory unflushed bytes are reflected accurately.
            let stored_active: Option<i64> = self
                .conn
                .query_row(
                    "SELECT pcm_bytes FROM segments WHERE id = ?1",
                    params![active.id],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(stored) = stored_active {
                let delta = active.pcm_bytes.saturating_sub(stored.max(0) as u64);
                summary.total_bytes = summary.total_bytes.saturating_add(delta);
                summary.total_duration_ms = summary
                    .total_duration_ms
                    .saturating_add(delta / PCM_BYTES_PER_MS);
            } else {
                summary.total_bytes = summary.total_bytes.saturating_add(active_disk);
            }
            let active_end = active.end_unix_ms();
            summary.newest_unix_ms = Some(summary.newest_unix_ms.map_or(active_end, |m| m.max(active_end)));
        }
        Ok(summary)
    }

    pub fn prune_retention(
        &mut self,
        now_unix_ms: u64,
        policy: RetentionPolicy,
        pinned_range: Option<(u64, u64)>,
    ) -> Result<PruneReport> {
        let cutoff_unix_ms = now_unix_ms.saturating_sub(policy.retention_ms());
        let max_bytes = policy.max_storage_bytes();
        let active_id = self.active.as_ref().map(|a| a.id.clone());

        let mut stmt = self.conn.prepare(
            "SELECT id, start_unix_ms, end_unix_ms, pcm_bytes, file_name, status
             FROM segments
             ORDER BY start_unix_ms ASC",
        )?;
        let rows: Vec<(String, u64, u64, u64, String, String)> = stmt
            .query_map([], |row| {
                Ok((
                    row.get(0)?,
                    row.get::<_, i64>(1)?.max(0) as u64,
                    row.get::<_, i64>(2)?.max(0) as u64,
                    row.get::<_, i64>(3)?.max(0) as u64,
                    row.get(4)?,
                    row.get(5)?,
                ))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        drop(stmt);

        let mut total_bytes: u64 = rows
            .iter()
            .map(|(_, _, _, pcm, _, _)| pcm.saturating_add(WAV_HEADER_BYTES))
            .sum();
        let mut to_delete = Vec::new();
        for (id, seg_start, seg_end, pcm, file_name, status) in rows {
            if status == "recording" || active_id.as_deref() == Some(id.as_str()) {
                continue;
            }
            if let Some((pin_start, pin_end)) = pinned_range
                && seg_end >= pin_start
                && seg_start <= pin_end
            {
                continue;
            }
            let expired = seg_end < cutoff_unix_ms;
            let over_budget = total_bytes > max_bytes;
            if expired || over_budget {
                let bytes = pcm.saturating_add(WAV_HEADER_BYTES);
                total_bytes = total_bytes.saturating_sub(bytes);
                to_delete.push((id, file_name, bytes));
            }
        }

        let mut report = PruneReport::default();
        if !to_delete.is_empty() {
            let tx = self.conn.transaction()?;
            for (id, file_name, bytes) in &to_delete {
                let path = self.segments_dir.join(file_name);
                if path.exists() {
                    let _ = fs::remove_file(&path);
                }
                tx.execute("DELETE FROM segments WHERE id = ?1", params![id])?;
                report.deleted_segments += 1;
                report.freed_bytes = report.freed_bytes.saturating_add(*bytes);
            }
            tx.execute(
                "INSERT INTO events (unix_ms, kind, detail_json) VALUES (?1, 'retention_pruned', ?2)",
                params![
                    now_unix_ms as i64,
                    json!({
                        "deleted_segments": report.deleted_segments,
                        "freed_bytes": report.freed_bytes,
                        "retention_hours": policy.retention_hours,
                        "max_storage_mb": policy.max_storage_mb,
                    })
                    .to_string()
                ],
            )?;
            tx.commit()?;
        }

        // Bound event log rows so SQLite stays tiny over months of operation.
        self.conn.execute(
            "DELETE FROM events
             WHERE id NOT IN (SELECT id FROM events ORDER BY id DESC LIMIT ?1)",
            params![MAX_RETAINED_EVENTS],
        )?;
        Ok(report)
    }

    pub fn clear_all(&mut self) -> Result<PruneReport> {
        // Seal/discard active writer cleanly first so no open file handle lingers.
        if let Some(mut active) = self.active.take() {
            let _ = active.writer.flush();
            drop(active.writer);
            let _ = fs::remove_file(&active.part_path);
        }
        let summary = self.storage_summary()?;
        if let Ok(entries) = fs::read_dir(&self.segments_dir) {
            for entry in entries.flatten() {
                let _ = fs::remove_file(entry.path());
            }
        }
        let tx = self.conn.transaction()?;
        tx.execute("DELETE FROM segments", [])?;
        tx.execute("DELETE FROM spans", [])?;
        tx.execute("DELETE FROM events", [])?;
        tx.commit()?;
        self.last_segment_end_unix_ms = 0;
        Ok(PruneReport {
            deleted_segments: summary.segment_count,
            freed_bytes: summary.total_bytes,
        })
    }

    fn open_segment(
        &mut self,
        session_id: &str,
        start_unix_ms: u64,
        device_name: &str,
    ) -> Result<()> {
        let id = Uuid::new_v4().to_string();
        let file_name = format!("seg_{start_unix_ms}_{id}.wav");
        let final_path = self.segments_dir.join(&file_name);
        let part_path = self.segments_dir.join(format!("{file_name}.part"));
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .read(true)
            .open(&part_path)
            .with_context(|| format!("create always-on segment {}", part_path.display()))?;
        write_wav_header(&mut file, 0)?;
        file.flush()?;
        let created_unix_ms = unix_now_ms();
        self.conn.execute(
            "INSERT INTO segments (
                id, session_id, start_unix_ms, end_unix_ms, sample_rate, channels,
                pcm_bytes, duration_ms, speech_ms, peak_rms, avg_rms, file_name,
                status, discontinuity, device_name, created_unix_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, 0, 0, 0.0, 0.0, ?7, 'recording', 0, ?8, ?9)",
            params![
                id,
                session_id,
                start_unix_ms as i64,
                start_unix_ms as i64,
                SAMPLE_RATE as i64,
                CHANNELS as i64,
                file_name,
                device_name,
                created_unix_ms as i64,
            ],
        )?;
        self.active = Some(ActiveSegmentWriter {
            id,
            session_id: session_id.to_owned(),
            start_unix_ms,
            pcm_bytes: 0,
            unflushed_bytes: 0,
            speech_ms: 0,
            peak_rms: 0.0,
            rms_sum: 0.0,
            rms_blocks: 0,
            file_name,
            part_path,
            final_path,
            device_name: device_name.to_owned(),
            created_unix_ms,
            writer: BufWriter::with_capacity(64 * 1024, file),
        });
        Ok(())
    }

    fn sync_active_metadata(&self) -> Result<()> {
        let Some(active) = &self.active else {
            return Ok(());
        };
        let duration_ms = active.duration_ms();
        let end_unix_ms = active.end_unix_ms();
        self.conn.execute(
            "UPDATE segments
             SET end_unix_ms = ?2, pcm_bytes = ?3, duration_ms = ?4,
                 speech_ms = ?5, peak_rms = ?6, avg_rms = ?7
             WHERE id = ?1",
            params![
                active.id,
                end_unix_ms as i64,
                active.pcm_bytes as i64,
                duration_ms as i64,
                active.speech_ms as i64,
                active.peak_rms,
                active.avg_rms(),
            ],
        )?;
        Ok(())
    }

    fn query_overlapping_segments(
        &self,
        start_unix_ms: u64,
        end_unix_ms: u64,
    ) -> Result<Vec<TimelineSegment>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, session_id, start_unix_ms, end_unix_ms, sample_rate, channels,
                    pcm_bytes, duration_ms, speech_ms, peak_rms, avg_rms, file_name,
                    status, discontinuity, device_name, created_unix_ms
             FROM segments
             WHERE end_unix_ms > ?1 AND start_unix_ms < ?2
             ORDER BY start_unix_ms ASC",
        )?;
        let rows = stmt
            .query_map(
                params![start_unix_ms as i64, end_unix_ms as i64],
                row_to_segment,
            )?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    fn segment_file_path(&self, seg: &TimelineSegment) -> PathBuf {
        if seg.status == "recording" {
            let part = self.segments_dir.join(format!("{}.part", seg.file_name));
            if part.is_file() {
                return part;
            }
        }
        self.segments_dir.join(&seg.file_name)
    }

    fn query_max_end_unix_ms(&self) -> Result<u64> {
        let max: Option<i64> = self
            .conn
            .query_row("SELECT MAX(end_unix_ms) FROM segments", [], |r| r.get(0))?;
        Ok(max.map_or(0, |v| v.max(0) as u64))
    }

    fn recover_unsealed(&mut self) -> Result<()> {
        let entries = fs::read_dir(&self.segments_dir)?;
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            let Some(final_name) = name.strip_suffix(".part") else {
                continue;
            };
            let len = path.metadata().map(|m| m.len()).unwrap_or(0);
            if len <= WAV_HEADER_BYTES {
                let _ = fs::remove_file(&path);
                let _ = self.conn.execute(
                    "DELETE FROM segments WHERE file_name = ?1",
                    params![final_name],
                );
                continue;
            }
            let pcm_bytes = (len - WAV_HEADER_BYTES) & !1;
            if pcm_bytes == 0 || pcm_bytes > MAX_WAV_PCM_BYTES {
                let _ = fs::remove_file(&path);
                let _ = self.conn.execute(
                    "DELETE FROM segments WHERE file_name = ?1",
                    params![final_name],
                );
                continue;
            }
            let mut file = OpenOptions::new().read(true).write(true).open(&path)?;
            if len != WAV_HEADER_BYTES + pcm_bytes {
                file.set_len(WAV_HEADER_BYTES + pcm_bytes)?;
            }
            write_wav_header(&mut file, pcm_bytes as u32)?;
            file.flush()?;
            drop(file);
            let final_path = self.segments_dir.join(final_name);
            fs::rename(&path, &final_path)?;

            let duration_ms = pcm_bytes / PCM_BYTES_PER_MS;
            let existing: Option<(String, i64)> = self
                .conn
                .query_row(
                    "SELECT id, start_unix_ms FROM segments WHERE file_name = ?1",
                    params![final_name],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            if let Some((id, start_ms)) = existing {
                let end_ms = start_ms.max(0) as u64 + duration_ms;
                self.conn.execute(
                    "UPDATE segments
                     SET end_unix_ms = ?2, pcm_bytes = ?3, duration_ms = ?4,
                         status = 'recovered', discontinuity = 1
                     WHERE id = ?1",
                    params![id, end_ms as i64, pcm_bytes as i64, duration_ms as i64],
                )?;
            } else {
                let start_ms = parse_start_ms_from_name(final_name).unwrap_or_else(unix_now_ms);
                let end_ms = start_ms.saturating_add(duration_ms);
                self.conn.execute(
                    "INSERT INTO segments (
                        id, session_id, start_unix_ms, end_unix_ms, sample_rate, channels,
                        pcm_bytes, duration_ms, speech_ms, peak_rms, avg_rms, file_name,
                        status, discontinuity, device_name, created_unix_ms
                     ) VALUES (?1, 'recovered', ?2, ?3, ?4, ?5, ?6, ?7, 0, 0.0, 0.0, ?8,
                               'recovered', 1, '', ?9)",
                    params![
                        Uuid::new_v4().to_string(),
                        start_ms as i64,
                        end_ms as i64,
                        SAMPLE_RATE as i64,
                        CHANNELS as i64,
                        pcm_bytes as i64,
                        duration_ms as i64,
                        final_name,
                        start_ms as i64,
                    ],
                )?;
            }
        }
        // Clean up any orphaned 'recording' rows whose .wav.part vanished.
        self.conn
            .execute("DELETE FROM segments WHERE status = 'recording'", [])?;
        Ok(())
    }
}

fn init_schema(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS meta (
            key TEXT PRIMARY KEY,
            value TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS segments (
            id TEXT PRIMARY KEY,
            session_id TEXT NOT NULL,
            start_unix_ms INTEGER NOT NULL,
            end_unix_ms INTEGER NOT NULL,
            sample_rate INTEGER NOT NULL,
            channels INTEGER NOT NULL,
            pcm_bytes INTEGER NOT NULL,
            duration_ms INTEGER NOT NULL,
            speech_ms INTEGER NOT NULL,
            peak_rms REAL NOT NULL,
            avg_rms REAL NOT NULL,
            file_name TEXT NOT NULL,
            status TEXT NOT NULL,
            discontinuity INTEGER NOT NULL,
            device_name TEXT NOT NULL,
            created_unix_ms INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_segments_range ON segments(start_unix_ms, end_unix_ms);
        CREATE INDEX IF NOT EXISTS idx_segments_status_end ON segments(status, end_unix_ms);
        CREATE TABLE IF NOT EXISTS spans (
            id TEXT PRIMARY KEY,
            kind TEXT NOT NULL,
            start_unix_ms INTEGER NOT NULL,
            end_unix_ms INTEGER NOT NULL,
            recording_id TEXT,
            app_bundle_id TEXT,
            app_name TEXT,
            window_title TEXT,
            transcript TEXT NOT NULL,
            status TEXT NOT NULL,
            metadata_json TEXT NOT NULL,
            created_unix_ms INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_spans_range ON spans(start_unix_ms, end_unix_ms);
        CREATE TABLE IF NOT EXISTS events (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            unix_ms INTEGER NOT NULL,
            kind TEXT NOT NULL,
            detail_json TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_events_time ON events(unix_ms);",
    )?;
    let existing: Option<String> = conn
        .query_row(
            "SELECT value FROM meta WHERE key = 'schema_version'",
            [],
            |r| r.get(0),
        )
        .optional()?;
    match existing.as_deref() {
        None => {
            conn.execute(
                "INSERT INTO meta (key, value) VALUES ('schema_version', ?1)",
                params![SCHEMA_VERSION.to_string()],
            )?;
        }
        Some(version) if version == SCHEMA_VERSION.to_string() => {}
        Some(other) => bail!("unsupported always-on timeline schema version: {other}"),
    }
    Ok(())
}

fn row_to_segment(row: &rusqlite::Row<'_>) -> rusqlite::Result<TimelineSegment> {
    Ok(TimelineSegment {
        id: row.get(0)?,
        session_id: row.get(1)?,
        start_unix_ms: row.get::<_, i64>(2)?.max(0) as u64,
        end_unix_ms: row.get::<_, i64>(3)?.max(0) as u64,
        sample_rate: row.get::<_, i64>(4)?.max(0) as u32,
        channels: row.get::<_, i64>(5)?.max(0) as u16,
        pcm_bytes: row.get::<_, i64>(6)?.max(0) as u64,
        duration_ms: row.get::<_, i64>(7)?.max(0) as u64,
        speech_ms: row.get::<_, i64>(8)?.max(0) as u64,
        peak_rms: row.get(9)?,
        avg_rms: row.get(10)?,
        file_name: row.get(11)?,
        status: row.get(12)?,
        discontinuity: row.get::<_, i64>(13)? != 0,
        device_name: row.get(14)?,
        created_unix_ms: row.get::<_, i64>(15)?.max(0) as u64,
    })
}

fn parse_start_ms_from_name(file_name: &str) -> Option<u64> {
    file_name
        .strip_prefix("seg_")?
        .split('_')
        .next()?
        .parse()
        .ok()
}

pub fn write_wav_header(file: &mut File, pcm_bytes: u32) -> Result<()> {
    let mut header = [0u8; 44];
    let byte_rate = SAMPLE_RATE * u32::from(CHANNELS) * 2;
    let block_align = CHANNELS * 2;
    header[0..4].copy_from_slice(b"RIFF");
    header[4..8].copy_from_slice(&(36u32.saturating_add(pcm_bytes)).to_le_bytes());
    header[8..12].copy_from_slice(b"WAVE");
    header[12..16].copy_from_slice(b"fmt ");
    header[16..20].copy_from_slice(&16u32.to_le_bytes());
    header[20..22].copy_from_slice(&1u16.to_le_bytes());
    header[22..24].copy_from_slice(&CHANNELS.to_le_bytes());
    header[24..28].copy_from_slice(&SAMPLE_RATE.to_le_bytes());
    header[28..32].copy_from_slice(&byte_rate.to_le_bytes());
    header[32..34].copy_from_slice(&block_align.to_le_bytes());
    header[34..36].copy_from_slice(&16u16.to_le_bytes());
    header[36..40].copy_from_slice(b"data");
    header[40..44].copy_from_slice(&pcm_bytes.to_le_bytes());
    file.seek(SeekFrom::Start(0))?;
    file.write_all(&header)?;
    Ok(())
}

pub fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synthetic_ramp(total_ms: u64, start_sample: i16) -> Vec<u8> {
        let samples = (total_ms * 16) as usize;
        let mut out = Vec::with_capacity(samples * 2);
        for i in 0..samples {
            let sample = start_sample.wrapping_add(i as i16);
            out.extend_from_slice(&sample.to_le_bytes());
        }
        out
    }

    #[test]
    fn rollover_and_cross_segment_slicing_are_bit_exact_including_live_segment() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut store = AlwaysOnStore::open(dir.path())?;
        let base_ms = 1_700_000_000_000u64;
        // Target 1s per segment -> push 2.5s of deterministic ramp samples.
        let full = synthetic_ramp(2_500, 100);
        let mut offset = 0usize;
        let mut sealed_count = 0usize;
        for chunk_idx in 0..25u64 {
            let slice = &full[offset..offset + 3_200]; // 100 ms each
            offset += 3_200;
            let outcome = store.append_pcm(
                "sess-1",
                base_ms + chunk_idx * 100,
                slice,
                0.05,
                "Synthetic Mic",
                32_000,
            )?;
            if outcome.sealed.is_some() {
                sealed_count += 1;
            }
        }
        assert_eq!(sealed_count, 2);
        // Active 3rd segment has 500ms unsealed on disk (.wav.part).
        assert_eq!(store.active_segment_duration_ms(), 500);

        // Extract [500ms .. 2300ms], spanning sealed seg 1, sealed seg 2, AND active seg 3!
        let extracted = store.extract_pcm_range(base_ms + 500, base_ms + 2_300)?;
        assert_eq!(extracted.covered_ms, 1_800);
        assert_eq!(extracted.missing_gap_ms, 0);
        assert_eq!(extracted.segment_ids.len(), 3);
        let expected_start = (500 * PCM_BYTES_PER_MS) as usize;
        let expected_end = (2_300 * PCM_BYTES_PER_MS) as usize;
        assert_eq!(extracted.pcm, full[expected_start..expected_end]);
        Ok(())
    }

    #[test]
    fn crash_recovery_repairs_partial_wav_and_odd_trailing_byte() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let base_ms = 1_700_000_100_000u64;
        {
            let mut store = AlwaysOnStore::open(dir.path())?;
            let pcm = synthetic_ramp(400, 1);
            store.append_pcm("sess-crash", base_ms, &pcm, 0.03, "Sim", 64_000)?;
            store.flush_active()?;
            // Append an unaligned odd trailing byte to simulate mid-write crash.
            let part_path = store.active.as_ref().unwrap().part_path.clone();
            let mut f = OpenOptions::new().append(true).open(&part_path)?;
            f.write_all(&[0x7f])?;
            // Drop store without sealing!
        }

        let mut recovered = AlwaysOnStore::open(dir.path())?;
        let segments = recovered.list_segments(None, None, 10)?;
        assert_eq!(segments.len(), 1);
        assert_eq!(segments[0].status, "recovered");
        assert!(segments[0].discontinuity);
        assert_eq!(segments[0].pcm_bytes, 400 * PCM_BYTES_PER_MS);

        let wav_path = dir.path().join("segments").join(&segments[0].file_name);
        let reader = hound::WavReader::open(&wav_path)?;
        assert_eq!(reader.spec().sample_rate, 16_000);
        assert_eq!(reader.len(), 400 * 16);
        Ok(())
    }

    #[test]
    fn retention_prunes_by_ttl_and_size_while_protecting_pinned_and_active() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut store = AlwaysOnStore::open(dir.path())?;
        let base_ms = 1_700_000_000_000u64;
        let one_sec = synthetic_ramp(1_000, 0);
        // Write 5 sealed 1-second segments (each ~32,044 bytes) at hour offsets 0..5.
        for i in 0..5u64 {
            let t = base_ms + i * 3_600_000;
            store.append_pcm("s", t, &one_sec, 0.02, "Sim", 32_000)?;
        }
        // Plus one active 500ms segment.
        store.append_pcm(
            "s",
            base_ms + 5 * 3_600_000,
            &synthetic_ramp(500, 0),
            0.02,
            "Sim",
            32_000,
        )?;
        assert_eq!(store.storage_summary()?.segment_count, 6);

        // Pin segment 0 so even though it's expired by TTL (retention=3h), it survives!
        // Cutoff = +5h + 10s - 3h = +2h + 10s -> segments 1 (+1h+1s) and 2 (+2h+1s) expire.
        let report = store.prune_retention(
            base_ms + 5 * 3_600_000 + 10_000,
            RetentionPolicy {
                retention_hours: 3,
                max_storage_mb: 1024,
                segment_seconds: 1,
            },
            Some((base_ms, base_ms + 500)),
        )?;
        assert_eq!(report.deleted_segments, 2);
        let remaining = store.list_segments(None, None, 20)?;
        assert!(remaining.iter().any(|s| s.start_unix_ms == base_ms));
        assert!(remaining.iter().any(|s| s.status == "recording"));

        // Now enforce tight storage cap (0 MB) -> prunes remaining unpinned sealed segments,
        // while still protecting the pinned segment 0 and active recording segment!
        let cap_report = store.prune_retention(
            base_ms + 5 * 3_600_000 + 10_000,
            RetentionPolicy {
                retention_hours: 168,
                max_storage_mb: 0,
                segment_seconds: 1,
            },
            Some((base_ms, base_ms + 500)),
        )?;
        assert_eq!(cap_report.deleted_segments, 2);
        let final_remaining = store.list_segments(None, None, 20)?;
        assert_eq!(final_remaining.len(), 2);
        assert!(final_remaining.iter().any(|s| s.start_unix_ms == base_ms));
        assert!(final_remaining.iter().any(|s| s.status == "recording"));
        Ok(())
    }
}

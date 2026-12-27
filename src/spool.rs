//! Tmpfs-backed bounded ring spool for resumable `/ws/raw` telemetry replay.
//!
//! Writes rotated NDJSON segment files under `/tmp/nocturne-raw-spool` (RAM `tmpfs`
//! on Pod 4 -> zero eMMC writes) so recent raw telemetry survives both Wi-Fi
//! dropouts and `systemctl restart nocturne` daemon restarts.
//!
//! SPDX-License-Identifier: GPL-3.0-only

use std::collections::VecDeque;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde::Deserialize;
use tokio::sync::broadcast;

use crate::state::RawSensorEvent;

/// Maximum on-tmpfs spool footprint (64 MiB ≈ 2-3 hours of full 100 Hz piezo + 50 Hz LPS + cap).
pub const DEFAULT_MAX_BYTES: u64 = 64 * 1024 * 1024;
/// Target size per rotated segment file (512 KiB -> ~128 segments max).
pub const DEFAULT_SEGMENT_BYTES: u64 = 512 * 1024;

pub fn default_spool_dir() -> PathBuf {
    if let Some(v) = std::env::var_os("NOCTURNE_RAW_SPOOL_DIR") {
        if !v.is_empty() {
            return PathBuf::from(v);
        }
    }
    std::env::temp_dir().join("nocturne-raw-spool")
}

#[derive(Deserialize)]
struct TsOnly {
    ts: i64,
}

/// Fast JSON timestamp extractor that skips unknown fields without allocating.
/// Returns `None` for truncated or malformed lines.
pub fn extract_json_ts(line: &str) -> Option<i64> {
    serde_json::from_str::<TsOnly>(line).ok().map(|v| v.ts)
}

fn parse_segment_filename(name: &str) -> Option<(i64, u32)> {
    let stem = name.strip_prefix("seg-")?.strip_suffix(".jsonl")?;
    let (ts_str, seq_str) = stem.split_once('-')?;
    let start_ts = ts_str.parse::<i64>().ok()?;
    let seq = seq_str.parse::<u32>().ok()?;
    Some((start_ts, seq))
}

fn segment_filename(start_ts: i64, seq: u32) -> String {
    format!("seg-{:016}-{:04}.jsonl", start_ts.max(0), seq)
}

/// Inspect the tail of a recovered segment file to find its highest valid event `"ts"`.
/// Falls back to `i64::MAX` if no valid JSON line sits in the tail window so replay never
/// falsely skips a segment.
fn scan_segment_max_ts(path: &Path, start_ts: i64) -> i64 {
    let Ok(mut f) = File::open(path) else {
        return i64::MAX;
    };
    let Ok(len) = f.metadata().map(|m| m.len()) else {
        return i64::MAX;
    };
    if len == 0 {
        return start_ts;
    }
    const TAIL_WINDOW: u64 = 64 * 1024;
    let seek_to = len.saturating_sub(TAIL_WINDOW);
    if seek_to > 0 && f.seek(SeekFrom::Start(seek_to)).is_err() {
        return i64::MAX;
    }
    let mut buf = Vec::with_capacity((len - seek_to) as usize);
    if f.read_to_end(&mut buf).is_err() {
        return i64::MAX;
    }
    let text = String::from_utf8_lossy(&buf);
    let mut best: Option<i64> = None;
    // If we sought into the middle of a file, skip the potentially partial first line.
    let mut lines = text.lines();
    if seek_to > 0 {
        let _ = lines.next();
    }
    for line in lines {
        if let Some(ts) = extract_json_ts(line) {
            best = Some(best.map_or(ts, |b| b.max(ts)));
        }
    }
    best.map_or(i64::MAX, |b| b.max(start_ts))
}

#[derive(Debug, Clone)]
struct SegmentMeta {
    path: PathBuf,
    start_ts: i64,
    seq: u32,
    max_ts: i64,
    bytes: u64,
}

struct ActiveSegment {
    meta: SegmentMeta,
    file: File,
}

struct SpoolInner {
    dir: PathBuf,
    max_bytes: u64,
    segment_bytes: u64,
    dir_created: bool,
    closed: VecDeque<SegmentMeta>,
    active: Option<ActiveSegment>,
    closed_bytes: u64,
    last_start_ts: Option<i64>,
    last_seq: u32,
}

impl SpoolInner {
    fn total_bytes(&self) -> u64 {
        self.closed_bytes + self.active.as_ref().map_or(0, |a| a.meta.bytes)
    }

    fn evict_if_needed(&mut self) {
        while self.total_bytes() > self.max_bytes {
            let Some(oldest) = self.closed.pop_front() else {
                break;
            };
            self.closed_bytes = self.closed_bytes.saturating_sub(oldest.bytes);
            let _ = fs::remove_file(&oldest.path);
        }
    }
}

/// Process-external RAM-ring spool backed by rotated NDJSON files on tmpfs.
#[derive(Clone)]
pub struct RawSpool {
    inner: Arc<Mutex<SpoolInner>>,
}

impl RawSpool {
    /// Open or attach to an existing spool directory. Existing `seg-*.jsonl` files
    /// from prior daemon runs are indexed immediately so `?since_ts` replay works
    /// seamlessly across `systemctl restart nocturne`. Does not create `dir` until
    /// the first event is written.
    pub fn open(dir: PathBuf, max_bytes: u64, segment_bytes: u64) -> Self {
        let max_bytes = max_bytes.max(1024);
        let segment_bytes = segment_bytes.clamp(128, max_bytes);

        let mut recovered: Vec<SegmentMeta> = Vec::new();
        let dir_created = dir.is_dir();
        if dir_created {
            if let Ok(entries) = fs::read_dir(&dir) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                        continue;
                    };
                    let Some((start_ts, seq)) = parse_segment_filename(name) else {
                        continue;
                    };
                    let Ok(meta) = entry.metadata() else {
                        continue;
                    };
                    if !meta.is_file() {
                        continue;
                    }
                    let bytes = meta.len();
                    if bytes == 0 {
                        let _ = fs::remove_file(&path);
                        continue;
                    }
                    let max_ts = scan_segment_max_ts(&path, start_ts);
                    recovered.push(SegmentMeta {
                        path,
                        start_ts,
                        seq,
                        max_ts,
                        bytes,
                    });
                }
            }
        }

        recovered.sort_by_key(|m| (m.start_ts, m.seq));
        let closed_bytes: u64 = recovered.iter().map(|m| m.bytes).sum();
        let (last_start_ts, last_seq) = recovered
            .last()
            .map(|m| (Some(m.start_ts), m.seq))
            .unwrap_or((None, 0));

        let mut inner = SpoolInner {
            dir,
            max_bytes,
            segment_bytes,
            dir_created,
            closed: VecDeque::from(recovered),
            active: None,
            closed_bytes,
            last_start_ts,
            last_seq,
        };
        inner.evict_if_needed();

        Self {
            inner: Arc::new(Mutex::new(inner)),
        }
    }

    pub fn open_default() -> Self {
        Self::open(default_spool_dir(), DEFAULT_MAX_BYTES, DEFAULT_SEGMENT_BYTES)
    }

    pub fn dir(&self) -> PathBuf {
        self.inner.lock().unwrap().dir.clone()
    }

    /// Append one pre-serialized JSON line directly to the kernel tmpfs file.
    /// Writing directly (no userspace BufWriter delay) guarantees zero frame loss
    /// even on sudden `SIGTERM` / `SIGKILL` daemon restarts.
    pub fn append_json(&self, ts_ms: i64, json_line: &str) -> std::io::Result<()> {
        let mut g = self.inner.lock().unwrap();
        if !g.dir_created {
            fs::create_dir_all(&g.dir)?;
            g.dir_created = true;
        }

        let need_rotate = match &g.active {
            None => true,
            Some(act) => act.meta.bytes >= g.segment_bytes,
        };
        if need_rotate {
            if let Some(old) = g.active.take() {
                g.closed_bytes += old.meta.bytes;
                g.closed.push_back(old.meta);
            }
            let start_ts = ts_ms.max(0);
            let seq = if g.last_start_ts == Some(start_ts) {
                g.last_seq.saturating_add(1)
            } else {
                0
            };
            g.last_start_ts = Some(start_ts);
            g.last_seq = seq;

            let path = g.dir.join(segment_filename(start_ts, seq));
            let file = OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&path)?;
            g.active = Some(ActiveSegment {
                meta: SegmentMeta {
                    path,
                    start_ts,
                    seq,
                    max_ts: start_ts,
                    bytes: 0,
                },
                file,
            });
        }

        let mut payload = Vec::with_capacity(json_line.len() + 1);
        payload.extend_from_slice(json_line.as_bytes());
        payload.push(b'\n');

        let act = g.active.as_mut().expect("active segment initialized");
        act.file.write_all(&payload)?;
        act.meta.bytes += payload.len() as u64;
        if ts_ms > act.meta.max_ts {
            act.meta.max_ts = ts_ms;
        }

        g.evict_if_needed();
        Ok(())
    }

    /// Return `(oldest_start_ts, newest_max_ts)` currently retained in the spool.
    pub fn bounds(&self) -> (Option<i64>, Option<i64>) {
        let g = self.inner.lock().unwrap();
        let oldest = g
            .closed
            .front()
            .map(|m| m.start_ts)
            .or_else(|| g.active.as_ref().map(|a| a.meta.start_ts));
        let newest = g
            .active
            .as_ref()
            .map(|a| a.meta.max_ts)
            .or_else(|| g.closed.back().map(|m| m.max_ts))
            .filter(|&ts| ts != i64::MAX);
        (oldest, newest)
    }

    /// Return `(segment_count, total_bytes)`.
    pub fn stats(&self) -> (usize, u64) {
        let g = self.inner.lock().unwrap();
        let count = g.closed.len() + usize::from(g.active.is_some());
        (count, g.total_bytes())
    }

    /// Snapshot ordered segment paths that can contain events strictly newer than `since_ts`.
    pub fn segments_since(&self, since_ts: i64) -> Vec<PathBuf> {
        let g = self.inner.lock().unwrap();
        let mut out = Vec::new();
        for seg in &g.closed {
            if seg.max_ts > since_ts {
                out.push(seg.path.clone());
            }
        }
        if let Some(act) = &g.active {
            if act.meta.max_ts > since_ts {
                out.push(act.meta.path.clone());
            }
        }
        out
    }
}

/// Read all valid JSON lines from a single segment file with `ts > since_ts`.
/// Missing segments (evicted concurrently by the ring) return an empty vector.
pub fn read_segment_since(path: &Path, since_ts: i64) -> Vec<(i64, String)> {
    let file = match File::open(path) {
        Ok(f) => f,
        Err(_) => return Vec::new(),
    };
    let reader = BufReader::new(file);
    let mut out = Vec::new();
    for line in reader.lines() {
        let Ok(line) = line else {
            break;
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(ts) = extract_json_ts(trimmed) {
            if ts > since_ts {
                out.push((ts, trimmed.to_owned()));
            }
        }
    }
    out
}

/// Spawn the background task that continuously mirrors `raw_tx` events into the
/// tmpfs ring spool, keeping `raw_tx.receiver_count() >= 1` even when no remote
/// WebSocket recorder is connected.
pub fn spawn_writer(spool: RawSpool, mut rx: broadcast::Receiver<RawSensorEvent>) {
    let (seg_count, bytes) = spool.stats();
    tracing::info!(
        dir = %spool.dir().display(),
        recovered_segments = seg_count,
        recovered_bytes = bytes,
        "Raw telemetry tmpfs ring spool active"
    );
    tokio::spawn(async move {
        let mut err_logged = false;
        loop {
            match rx.recv().await {
                Ok(ev) => {
                    let ts = ev.ts();
                    if let Ok(line) = serde_json::to_string(&ev) {
                        if let Err(e) = spool.append_json(ts, &line) {
                            if !err_logged {
                                tracing::warn!(error = %e, "Failed to write raw telemetry spool");
                                err_logged = true;
                            }
                        } else {
                            err_logged = false;
                        }
                    }
                }
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    tracing::warn!(skipped, "Raw telemetry spool writer lagged broadcast channel");
                }
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_spool_dir(label: &str) -> PathBuf {
        let id = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "nocturne-spool-test-{}-{}-{}",
            label,
            std::process::id(),
            id
        ));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    fn make_event_line(ts: i64, seq: usize) -> String {
        format!(r#"{{"t":"tap","ts":{ts},"side":"left","count":{seq}}}"#)
    }

    #[test]
    fn rotates_evicts_and_replays_across_restart() {
        let dir = temp_spool_dir("restart");
        {
            let spool = RawSpool::open(dir.clone(), 1600, 300);
            for i in 0..40 {
                let ts = 1_700_000_000_000 + (i as i64) * 1000;
                spool.append_json(ts, &make_event_line(ts, i)).unwrap();
            }
            let (segs, bytes) = spool.stats();
            assert!(segs >= 2, "expected rotation into multiple segments, got {segs}");
            assert!(
                bytes <= 1600 + 300,
                "ring should respect max_bytes + 1 active segment, got {bytes}"
            );
        }

        // Simulate full daemon restart: open a brand-new RawSpool on the same tmpfs directory.
        let restarted = RawSpool::open(dir.clone(), 1600, 300);
        let (oldest, newest) = restarted.bounds();
        assert!(oldest.is_some());
        assert_eq!(newest, Some(1_700_000_039_000));

        // Append more events after restart; must not corrupt or collide with prior segments.
        for i in 40..45 {
            let ts = 1_700_000_000_000 + (i as i64) * 1000;
            restarted.append_json(ts, &make_event_line(ts, i)).unwrap();
        }

        let since = 1_700_000_035_000;
        let segs = restarted.segments_since(since);
        let mut replayed = Vec::new();
        for seg in segs {
            replayed.extend(read_segment_since(&seg, since));
        }
        let got_ts: Vec<i64> = replayed.iter().map(|(ts, _)| *ts).collect();
        let expected: Vec<i64> = (36..45).map(|i| 1_700_000_000_000 + i * 1000).collect();
        assert_eq!(got_ts, expected);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn skips_truncated_trailing_line_from_prior_crash() {
        let dir = temp_spool_dir("crash");
        fs::create_dir_all(&dir).unwrap();
        let seg_path = dir.join(segment_filename(1_700_000_000_000, 0));
        let body = format!(
            "{}\n{}\n{{\"t\":\"tap\",\"ts\":1700000002",
            make_event_line(1_700_000_000_000, 1),
            make_event_line(1_700_000_001_000, 2),
        );
        fs::write(&seg_path, body).unwrap();

        let spool = RawSpool::open(dir.clone(), 4096, 512);
        spool
            .append_json(1_700_000_003_000, &make_event_line(1_700_000_003_000, 3))
            .unwrap();

        let mut got = Vec::new();
        for seg in spool.segments_since(1_700_000_000_000) {
            got.extend(read_segment_since(&seg, 1_700_000_000_000));
        }
        let got_ts: Vec<i64> = got.iter().map(|(ts, _)| *ts).collect();
        assert_eq!(got_ts, vec![1_700_000_001_000, 1_700_000_003_000]);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn handles_same_millisecond_rotation_without_collision() {
        let dir = temp_spool_dir("samems");
        let spool = RawSpool::open(dir.clone(), 8192, 128);
        let ts = 1_700_000_050_000;
        for i in 0..10 {
            spool.append_json(ts, &make_event_line(ts, i)).unwrap();
        }
        let mut got = Vec::new();
        for seg in spool.segments_since(ts - 1) {
            got.extend(read_segment_since(&seg, ts - 1));
        }
        assert_eq!(got.len(), 10);

        let _ = fs::remove_dir_all(&dir);
    }
}

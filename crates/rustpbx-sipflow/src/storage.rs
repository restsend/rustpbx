use crate::config::SipFlowSubdirs;
use crate::flusher::{FlushCommand, FlushMeta};
use crate::protocol::{MsgType, Packet};
use crate::rtp_stats::{MediaStatsAccumulator, parse_rtp_stats_header};
use crate::shard::{RouterState, bucket_query_dirs, detect_bucket_layout};
use crate::sqlite_metrics;
use crate::{SipFlowItem, SipFlowMediaStats, SipFlowMsgType};
use anyhow::Result;
use bytes::{BufMut, Bytes};
use chrono::{DateTime, Datelike, Local, Timelike};
use futures::TryStreamExt;
use sqlx::SqliteConnection;
use std::io::{Read, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;
use tokio::fs::{File, OpenOptions};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio::sync::mpsc;

const ZSTD_MAGIC: [u8; 4] = [0x28, 0xB5, 0x2F, 0xFD];
const GZIP_MAGIC: [u8; 2] = [0x1F, 0x8B];
const RAW_RECORD_HEADER_LEN: u64 = 10;
const RAW_READ_THROUGH_GAP: u64 = 64 * 1024;

/// In-memory buffer for raw-record appends. Packets are appended here and
/// written to the raw file in bulk once this threshold is crossed (or on
/// rotate/flush), eliminating the per-packet blocking-pool round-trip.
const RAW_WRITE_BUF_SIZE: usize = 64 * 1024;

const QUALITY_MAX_PACKETS: usize = 250_000;
const QUALITY_MAX_BYTES: usize = 64 * 1024 * 1024;
const QUALITY_MAX_PACKET_BYTES: usize = 65_536;
pub const QUALITY_MAX_POINTS: usize = 6_000;
pub const QUALITY_MAX_BUCKETS: u64 = 600;
pub const QUALITY_MAX_WINDOW_MS: u64 = 3_600_000;

pub fn validate_quality_window(
    start: DateTime<Local>,
    end: DateTime<Local>,
    bucket_ms: u64,
) -> Result<()> {
    let window_ms = end.signed_duration_since(start).num_milliseconds();
    anyhow::ensure!(
        start.timestamp_micros() >= 0 && window_ms > 0,
        "media quality requires a positive time window"
    );
    anyhow::ensure!(
        bucket_ms >= 1_000 && window_ms as u64 <= QUALITY_MAX_WINDOW_MS,
        "media quality window or bucket size exceeds limit"
    );
    anyhow::ensure!(
        (window_ms as u64).div_ceil(bucket_ms) <= QUALITY_MAX_BUCKETS,
        "media quality bucket count exceeds limit"
    );
    Ok(())
}

pub struct StorageManager {
    base_path: PathBuf,
    current_hour: (i32, u32, u32, u32), // Year, Month, Day, Hour
    raw_file: Option<File>,
    /// Path backing `raw_file`. Lets `rotate` detect a same-bucket re-open and
    /// keep the existing descriptor (and its flock) instead of re-acquiring a
    /// conflicting exclusive lock on the same file.
    raw_path: Option<PathBuf>,
    current_offset: u64,
    /// Whether the raw file cursor is known to equal `current_offset`.
    ///
    /// True after a successful write or a `rotate()` seek; set to false when a
    /// write fails (a partial write leaves the cursor ahead of `current_offset`),
    /// forcing the next write to re-seek before appending.
    pos_known: bool,
    /// Buffered raw records awaiting a bulk file write.
    write_buf: Vec<u8>,
    subdirs: SipFlowSubdirs,
    /// When false (default), queries only scan buckets overlapping the
    /// requested window (± one bucket). When true, the query path walks the
    /// entire tree like diagnostics do — needed to find replayed or
    /// mis-bucketed data (e.g. a bucket dir written by a `subdirs = none`
    /// writer rooted elsewhere).
    scan_out_of_range: bool,
    flusher_tx: Option<mpsc::Sender<FlushCommand>>,
    dropped: Arc<AtomicU64>,
    /// Shard this writer belongs to (0..shard_count). Used to pick the
    /// `shard-{i}` subdir when the active bucket is sharded.
    shard_index: usize,
    /// Configured shard count. `<= 1` forces the legacy single-file layout.
    shard_count: usize,
    /// Shared write-routing state; updated on rotate, read by `record()`.
    router: Option<Arc<RouterState>>,
}

pub struct ProcessedPacket {
    pub msg_type: MsgType,
    pub callid: Option<String>,
    pub src: String,
    pub dst: String,
    pub leg: Option<i32>, // 0=LegA, 1=LegB for RTP, None for SIP
    pub timestamp: u64,
    pub payload: Bytes,
    pub orig_size: usize,
    pub comp_size: usize,
}

#[derive(sqlx::FromRow)]
struct MediaPacketRow {
    leg: i32,
    src: String,
    timestamp: i64,
    offset: i64,
    size: i64,
}

pub(crate) struct StoredMediaPacket {
    pub leg: i32,
    pub src: String,
    pub timestamp: u64,
    pub payload: Vec<u8>,
}

#[derive(sqlx::FromRow)]
struct SipPacketRow {
    src: String,
    dst: String,
    timestamp: i64,
    offset: i64,
    size: i64,
}

#[derive(sqlx::FromRow)]
pub(crate) struct MediaSourceRow {
    pub leg: i32,
    pub src: String,
}

/// Minimum payload size worth gzip-compressing.
pub const COMPRESS_MIN_SIZE: usize = 96;

/// Default gzip compression level for stored payloads.
pub const DEFAULT_COMPRESS_LEVEL: u32 = 6;

/// Gzip-compress `payload` at `level` (clamped to 0-9) when it is large
/// enough and not already compressed (idempotent: gzip/zstd payloads pass
/// through unchanged).
///
/// Callers may invoke this early — e.g. on receiver threads to spread
/// compression across cores — and `process_packet` will not re-compress.
pub fn maybe_compress_payload(payload: Bytes, level: u32) -> Bytes {
    if payload.len() < COMPRESS_MIN_SIZE
        || payload.starts_with(&GZIP_MAGIC)
        || payload.starts_with(&ZSTD_MAGIC)
    {
        return payload;
    }
    let mut encoder =
        flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::new(level.min(9)));
    if encoder.write_all(&payload).is_ok()
        && let Ok(data) = encoder.finish()
    {
        return data.into();
    }
    payload
}

pub fn process_packet(packet: Packet) -> ProcessedPacket {
    process_packet_with(packet, Some(DEFAULT_COMPRESS_LEVEL))
}

/// Like [`process_packet_with`], but takes pre-formatted `"ip:port"` address
/// strings instead of a [`Packet`]. Use this on paths that already hold the
/// address strings (e.g. [`SipFlowItem`]-based recording) to avoid the
/// `String → IpAddr → String` round-trip.
#[allow(clippy::too_many_arguments)]
pub fn process_packet_with_addr(
    msg_type: MsgType,
    src_addr: String,
    dst_addr: String,
    timestamp: u64,
    call_id: Option<String>,
    leg: Option<i32>,
    payload: Bytes,
    compress: Option<u32>,
) -> ProcessedPacket {
    let mut callid = call_id;
    if matches!(msg_type, MsgType::Sip) && callid.is_none() {
        callid = extract_callid(&payload);
    }

    let orig_size = payload.len();
    let payload = match (compress, msg_type) {
        (Some(level), MsgType::Sip) => maybe_compress_payload(payload, level),
        // RTP: 包小压缩比极低，跳过以节省 CPU
        _ => payload,
    };
    let comp_size = payload.len();

    ProcessedPacket {
        msg_type,
        callid,
        src: src_addr,
        dst: dst_addr,
        leg,
        timestamp,
        payload,
        orig_size,
        comp_size,
    }
}

/// Like [`process_packet`], with explicit compression control:
/// `Some(level)` gzip-compresses large payloads at that level, `None`
/// stores payloads uncompressed. Both forms are always readable — the read
/// path auto-detects compression from magic bytes.
pub fn process_packet_with(packet: Packet, compress: Option<u32>) -> ProcessedPacket {
    let Packet {
        msg_type,
        src,
        dst,
        timestamp,
        call_id,
        leg,
        payload,
        ..
    } = packet;
    let src_addr = format!("{}:{}", src.0, src.1);
    let dst_addr = format!("{}:{}", dst.0, dst.1);
    process_packet_with_addr(
        msg_type, src_addr, dst_addr, timestamp, call_id, leg, payload, compress,
    )
}

async fn seek_or_read_through(
    raw_file: &mut File,
    current_pos: &mut Option<u64>,
    target_pos: u64,
) -> std::io::Result<()> {
    if let Some(pos) = *current_pos
        && pos <= target_pos
        && target_pos - pos <= RAW_READ_THROUGH_GAP
    {
        let mut remaining = target_pos - pos;
        let mut discard = [0u8; 8192];
        while remaining > 0 {
            let len = remaining.min(discard.len() as u64) as usize;
            raw_file.read_exact(&mut discard[..len]).await?;
            remaining -= len as u64;
        }
        *current_pos = Some(target_pos);
        return Ok(());
    }

    raw_file.seek(SeekFrom::Start(target_pos)).await?;
    *current_pos = Some(target_pos);
    Ok(())
}

async fn read_raw_payload(
    raw_file: &mut File,
    current_pos: &mut Option<u64>,
    offset: u64,
    size: usize,
) -> std::io::Result<Vec<u8>> {
    read_raw_payload_limited(raw_file, current_pos, offset, size, None).await
}

async fn read_raw_payload_limited(
    raw_file: &mut File,
    current_pos: &mut Option<u64>,
    offset: u64,
    size: usize,
    limit: Option<usize>,
) -> std::io::Result<Vec<u8>> {
    let payload_offset = offset + RAW_RECORD_HEADER_LEN;
    seek_or_read_through(raw_file, current_pos, payload_offset).await?;

    let mut buf = vec![0u8; size];
    raw_file.read_exact(&mut buf).await?;
    *current_pos = Some(payload_offset + size as u64);

    if buf.starts_with(&ZSTD_MAGIC) {
        let decoder = ruzstd::decoding::StreamingDecoder::new(&buf[..])
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string()))?;
        let mut result = Vec::new();
        let mut bounded = decoder.take(limit.map(|size| size as u64 + 1).unwrap_or(u64::MAX));
        bounded.read_to_end(&mut result)?;
        if limit.is_some_and(|limit| result.len() > limit) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "media packet exceeds limit",
            ));
        }
        Ok(result)
    } else if buf.starts_with(&GZIP_MAGIC) {
        let decoder = flate2::read::GzDecoder::new(&buf[..]);
        let mut result = Vec::new();
        let mut bounded = decoder.take(limit.map(|size| size as u64 + 1).unwrap_or(u64::MAX));
        bounded.read_to_end(&mut result)?;
        if limit.is_some_and(|limit| result.len() > limit) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "media packet exceeds limit",
            ));
        }
        Ok(result)
    } else {
        Ok(buf)
    }
}

impl StorageManager {
    fn datetime_to_storage_ts(dt: DateTime<Local>) -> i64 {
        dt.timestamp_micros()
    }

    pub(crate) fn new(
        base_path: &Path,
        subdirs: SipFlowSubdirs,
        flusher_tx: Option<mpsc::Sender<FlushCommand>>,
        dropped: Option<Arc<AtomicU64>>,
        shard_index: usize,
        shard_count: usize,
        router: Option<Arc<RouterState>>,
    ) -> Self {
        Self {
            base_path: base_path.to_path_buf(),
            current_hour: (0, 0, 0, 0),
            raw_file: None,
            raw_path: None,
            current_offset: 0,
            pos_known: true,
            write_buf: Vec::with_capacity(RAW_WRITE_BUF_SIZE),
            subdirs,
            scan_out_of_range: false,
            flusher_tx,
            dropped: dropped.unwrap_or_default(),
            shard_index,
            shard_count,
            router,
        }
    }

    pub async fn write_processed(&mut self, processed: ProcessedPacket) -> Result<()> {
        let dt = Local::now();
        let h = (dt.year(), dt.month(), dt.day(), dt.hour());

        if self.raw_file.is_none() || self.current_hour != h {
            self.rotate(dt).await?;
            self.current_hour = h;
        }

        let offset = self.current_offset;

        // Append header + payload to the in-memory buffer; the actual file
        // write happens in bulk once the buffer crosses a threshold (or on
        // rotate/flush). This avoids a blocking-pool round-trip per packet.
        let mut header = [0u8; RAW_RECORD_HEADER_LEN as usize];
        {
            let mut header_buf = &mut header[..];
            header_buf.put_u16(0x5346);
            header_buf.put_u32(processed.orig_size as u32);
            header_buf.put_u32(processed.comp_size as u32);
        }
        self.write_buf.extend_from_slice(&header);
        self.write_buf.extend_from_slice(&processed.payload);
        self.current_offset += RAW_RECORD_HEADER_LEN as u64 + processed.comp_size as u64;

        if self.write_buf.len() >= RAW_WRITE_BUF_SIZE {
            self.flush_raw_buf().await?;
        }

        if let Some(ref tx) = self.flusher_tx {
            let meta = FlushMeta {
                msg_type: processed.msg_type,
                callid: processed.callid,
                src: processed.src,
                dst: processed.dst,
                leg: processed.leg,
                timestamp: processed.timestamp,
                offset,
                size: processed.comp_size,
            };
            // Bounded channel: awaiting parks this worker until the flusher
            // drains, so the flusher's backlog stays capped (backpressure).
            if tx.send(FlushCommand::Meta(meta)).await.is_err() {
                self.dropped.fetch_add(1, Ordering::Relaxed);
            }
        }

        Ok(())
    }

    /// Write the buffered raw records to the file, advancing the cursor to
    /// `current_offset`. Callers must invoke this before any DB flush that
    /// references the buffered offsets (rotate / check_flush / force_flush)
    /// so on-disk raw data stays ahead of its index.
    async fn flush_raw_buf(&mut self) -> Result<()> {
        if self.write_buf.is_empty() {
            return Ok(());
        }
        let Some(file) = self.raw_file.as_mut() else {
            return Ok(());
        };
        let offset = self
            .current_offset
            .saturating_sub(self.write_buf.len() as u64);
        let write_start = Instant::now();
        let batch_bytes = self.write_buf.len();
        if !self.pos_known {
            file.seek(SeekFrom::Start(offset)).await?;
        }
        if let Err(e) = file.write_all(&self.write_buf).await {
            self.pos_known = false;
            return Err(e.into());
        }
        self.pos_known = true;
        self.write_buf.clear();
        metrics::counter!("sipflow_raw_flush_total", "component" => "sipflow").increment(1);
        metrics::histogram!("sipflow_raw_flush_bytes", "component" => "sipflow")
            .record(batch_bytes as f64);
        metrics::histogram!("sipflow_raw_write_seconds", "component" => "sipflow")
            .record(write_start.elapsed().as_secs_f64());
        Ok(())
    }

    /// Number of items dropped due to flusher channel being closed.
    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    pub async fn check_flush(&mut self) -> Result<()> {
        self.flush_raw_buf().await?;
        if let Some(ref tx) = self.flusher_tx {
            let _ = tx
                .send(FlushCommand::Flush {
                    enqueued_at: Instant::now(),
                })
                .await;
        }
        Ok(())
    }

    /// Force-flush all pending items and wait for completion.
    pub async fn force_flush(&mut self) -> Result<()> {
        self.flush_raw_buf().await?;
        if let Some(ref tx) = self.flusher_tx {
            let (done_tx, done_rx) = tokio::sync::oneshot::channel();
            if tx
                .send(FlushCommand::FlushSync {
                    done: done_tx,
                    enqueued_at: Instant::now(),
                })
                .await
                .is_ok()
            {
                let _ = done_rx.await;
            }
        }
        Ok(())
    }

    async fn rotate(&mut self, dt: DateTime<Local>) -> Result<()> {
        // Persist buffered records to the current raw file before switching,
        // so their offsets remain valid in the DB index.
        self.flush_raw_buf().await?;

        let subdir = crate::shard::bucket_subdir(&self.subdirs, dt);
        let bucket_dir = self.base_path.join(&subdir);
        tokio::fs::create_dir_all(&bucket_dir).await?;

        // Directory state is the source of truth for the bucket layout (shared
        // via the router): new/empty dir → Multi, has shard-* → Multi,
        // legacy files with no shard-* → Single. The router caches it and
        // publishes the mode used by record() routing.
        let layout = match &self.router {
            Some(router) => router.current_layout(&subdir, &bucket_dir),
            None if self.shard_count <= 1 => crate::shard::BucketLayout::Single,
            None => detect_bucket_layout(&bucket_dir),
        };

        let write_dir = match layout {
            crate::shard::BucketLayout::Multi => {
                // Worker 0 materialises all shard dirs so readers see a complete
                // multi bucket; other workers ensure their own exists.
                if self.shard_index == 0 {
                    for i in 0..self.shard_count {
                        tokio::fs::create_dir_all(&bucket_dir.join(format!("shard-{i}"))).await?;
                    }
                } else {
                    tokio::fs::create_dir_all(
                        &bucket_dir.join(format!("shard-{}", self.shard_index)),
                    )
                    .await?;
                }
                bucket_dir.join(format!("shard-{}", self.shard_index))
            }
            crate::shard::BucketLayout::Single => bucket_dir,
        };

        let db_path = write_dir.join("sipflow.db");
        let raw_path = write_dir.join("data.raw");

        // Same bucket as the currently open file → keep the existing descriptor
        // and its advisory lock. Re-opening the same path and calling
        // flock(LOCK_EX) while our own previous descriptor still holds the lock
        // fails (flock is per open-file-description), which produced the
        // "data.raw is locked by another process — offset tracking may be
        // unreliable" error on every bucket-boundary rotation.
        if self.raw_path.as_deref() == Some(raw_path.as_path()) {
            return Ok(());
        }
        // Bucket path changed: release the previous descriptor (and its lock)
        // BEFORE acquiring the new one so the two locks never self-conflict.
        self.raw_file = None;

        let mut file = OpenOptions::new()
            .create(true)
            .write(true)
            .open(&raw_path)
            .await?;

        // Advisory exclusive lock to prevent multi-process write corruption.
        // Acquire BEFORE reading the file size so the initial offset is accurate.
        //
        // BLOCKING flock (with a bounded wait), not LOCK_NB-continue: during a
        // rolling handover the predecessor process still holds this lock while
        // the successor starts writing the same shard. With LOCK_NB the
        // successor used to log an error and keep writing with its own
        // in-memory offset — the two processes overwrote each other's records
        // (field 2026-12-09 shard-3: 21 corrupted records, 100% inside the
        // 18:21:47–18:24:41 handover window, surfacing as mojibake rows in the
        // exported sipflow jsonl). Blocking here just queues the successor's
        // flushes behind the predecessor's drain; queries are unaffected (they
        // use read-only connections).
        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            let fd = file.as_raw_fd();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
            let mut warned = false;
            loop {
                let ret = unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) };
                if ret == 0 {
                    if warned {
                        tracing::info!(
                            path = %raw_path.display(),
                            wait_secs = 120 - deadline.elapsed().as_secs().max(0),
                            "data.raw lock acquired after waiting for the previous writer"
                        );
                    }
                    break;
                }
                if std::time::Instant::now() >= deadline {
                    // Two minutes without the predecessor releasing: refuse to
                    // write with an untracked offset (silent corruption is
                    // worse than buffered data waiting for the next rotation).
                    return Err(anyhow::anyhow!(
                        "data.raw {} stayed locked by another process for 120s — refusing untracked writes",
                        raw_path.display()
                    ));
                }
                if !warned {
                    warned = true;
                    tracing::warn!(
                        path = %raw_path.display(),
                        pid = std::process::id(),
                        "data.raw locked by another process (rolling handover?) — blocking until released"
                    );
                }
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            }
        }

        // Read the current file length only ONCE here; after this,
        // write_processed tracks the offset in-memory.
        self.current_offset = file.metadata().await?.len();
        // Seek to end so subsequent writes go to the correct position.
        file.seek(SeekFrom::Start(self.current_offset)).await?;
        self.pos_known = true;

        self.raw_file = Some(file);
        self.raw_path = Some(raw_path);

        if let Some(ref tx) = self.flusher_tx {
            let _ = tx.send(FlushCommand::Rotate { db_path }).await;
        }

        Ok(())
    }

    /// Apply read-optimisation PRAGMAs to a query connection.
    async fn configure_read_conn(conn: &mut SqliteConnection) {
        for pragma in [
            "PRAGMA mmap_size=268435456",
            "PRAGMA cache_size=-64000",
            "PRAGMA busy_timeout=5000",
            "PRAGMA query_only=1",
        ] {
            let start = Instant::now();
            match sqlx::query(pragma).execute(&mut *conn).await {
                Ok(_) => sqlite_metrics::record_statement("pragma", 0, 0, start.elapsed()),
                Err(e) => {
                    sqlite_metrics::record_error("pragma", &e);
                    tracing::debug!("read-conn pragma failed: {pragma}: {e}");
                }
            }
        }
    }

    pub async fn query_flow(
        &mut self,
        callid: &str,
        start_dt: DateTime<Local>,
        end_dt: DateTime<Local>,
    ) -> Result<Vec<SipFlowItem>> {
        let mut results = Vec::new();
        let start_ts = Self::datetime_to_storage_ts(start_dt);
        let end_ts = Self::datetime_to_storage_ts(end_dt);
        let folders = self.get_folders_in_range(start_dt, end_dt);

        for dir in folders {
            for sub in bucket_query_dirs(&dir) {
                let db_path = sub.join("sipflow.db");
                let raw_path = sub.join("data.raw");

                if !tokio::fs::try_exists(&db_path).await.unwrap_or(false)
                    || !tokio::fs::try_exists(&raw_path).await.unwrap_or(false)
                {
                    continue;
                }

                let (mut conn, _conn_guard) = sqlite_metrics::connect_read(&db_path).await?;
                Self::configure_read_conn(&mut conn).await;
                let mut raw_file = File::open(raw_path).await?;
                let mut current_pos = None;

                // Query using JOIN with call_meta
                let q_start = Instant::now();
                let rows = sqlx::query_as::<_, SipPacketRow>(
                    "SELECT s.src AS src,
                            s.dst AS dst,
                            s.timestamp AS timestamp,
                            s.offset AS offset,
                            s.size AS size
                     FROM sip_msgs s
                     JOIN call_meta c ON s.call_id = c.id
                      WHERE c.callid = ?
                      AND s.timestamp >= ?
                      AND s.timestamp <= ?
                     ORDER BY s.offset ASC",
                )
                .bind(callid)
                .bind(start_ts)
                .bind(end_ts)
                .fetch_all(&mut conn)
                .await
                .inspect(|rows| sqlite_metrics::record_select(rows.len(), q_start.elapsed()))
                .map_err(|e| {
                    sqlite_metrics::record_error("select", &e);
                    e
                })?;

                for row in rows {
                    let offset = u64::try_from(row.offset)?;
                    let size = usize::try_from(row.size)?;
                    let raw_msg =
                        read_raw_payload(&mut raw_file, &mut current_pos, offset, size).await?;

                    results.push(SipFlowItem {
                        src_addr: row.src,
                        dst_addr: row.dst,
                        timestamp: row.timestamp as u64,
                        payload: Bytes::from(raw_msg),
                        msg_type: SipFlowMsgType::Sip,
                        seq: 0,
                        leg: None,
                    });
                }
            }
        }
        results.sort_by_key(|r| r.timestamp);
        Ok(results)
    }

    pub async fn query_flow_in_range(
        &mut self,
        start_dt: DateTime<Local>,
        end_dt: DateTime<Local>,
    ) -> Result<Vec<SipFlowItem>> {
        let mut results = Vec::new();
        let start_ts = Self::datetime_to_storage_ts(start_dt);
        let end_ts = Self::datetime_to_storage_ts(end_dt);
        let folders = self.get_folders_in_range(start_dt, end_dt);

        for dir in folders {
            for sub in bucket_query_dirs(&dir) {
                let db_path = sub.join("sipflow.db");
                let raw_path = sub.join("data.raw");

                if !tokio::fs::try_exists(&db_path).await.unwrap_or(false)
                    || !tokio::fs::try_exists(&raw_path).await.unwrap_or(false)
                {
                    continue;
                }

                let (mut conn, _conn_guard) = sqlite_metrics::connect_read(&db_path).await?;
                Self::configure_read_conn(&mut conn).await;
                let mut raw_file = File::open(raw_path).await?;
                let mut current_pos = None;

                let q_start = Instant::now();
                let rows = sqlx::query_as::<_, SipPacketRow>(
                    "SELECT s.src AS src,
                            s.dst AS dst,
                            s.timestamp AS timestamp,
                            s.offset AS offset,
                            s.size AS size
                     FROM sip_msgs s
                      WHERE s.timestamp >= ?
                      AND s.timestamp <= ?
                     ORDER BY s.offset ASC",
                )
                .bind(start_ts)
                .bind(end_ts)
                .fetch_all(&mut conn)
                .await
                .inspect(|rows| sqlite_metrics::record_select(rows.len(), q_start.elapsed()))
                .map_err(|e| {
                    sqlite_metrics::record_error("select", &e);
                    e
                })?;

                for row in rows {
                    let offset = u64::try_from(row.offset)?;
                    let size = usize::try_from(row.size)?;
                    let raw_msg =
                        read_raw_payload(&mut raw_file, &mut current_pos, offset, size).await?;

                    results.push(SipFlowItem {
                        src_addr: row.src,
                        dst_addr: row.dst,
                        timestamp: row.timestamp as u64,
                        payload: Bytes::from(raw_msg),
                        msg_type: SipFlowMsgType::Sip,
                        seq: 0,
                        leg: None,
                    });
                }
            }
        }

        results.sort_by_key(|r| r.timestamp);
        Ok(results)
    }

    pub async fn query_media_stats(
        &mut self,
        callid: &str,
        start_dt: DateTime<Local>,
        end_dt: DateTime<Local>,
    ) -> Result<Vec<SipFlowMediaStats>> {
        let mut results = std::collections::HashMap::new();
        for packet in self.query_media_packets(callid, start_dt, end_dt).await? {
            let header = parse_rtp_stats_header(&packet.payload);
            let key = (packet.leg, packet.src.clone(), header.map(|h| h.ssrc));
            results
                .entry(key)
                .or_insert_with(|| {
                    MediaStatsAccumulator::new(packet.leg, packet.src, header.map(|h| h.ssrc))
                })
                .observe(packet.timestamp as u64, header);
        }

        Ok(results
            .into_iter()
            .map(|(_, accumulator)| accumulator.into_stats())
            .collect())
    }

    pub async fn query_media_quality(
        &mut self,
        callid: &str,
        start_dt: DateTime<Local>,
        end_dt: DateTime<Local>,
        bucket_ms: u64,
        max_bytes: usize,
        max_packets: usize,
    ) -> Result<Vec<crate::SipFlowQualityPoint>> {
        validate_quality_window(start_dt, end_dt, bucket_ms)?;
        let mut packets = self
            .query_media_packets_limited(
                callid,
                start_dt,
                end_dt,
                Some((
                    max_bytes.min(QUALITY_MAX_BYTES),
                    max_packets.min(QUALITY_MAX_PACKETS),
                )),
            )
            .await?;
        packets.sort_by_key(|packet| packet.timestamp);
        let start_micros = start_dt.timestamp_micros() as u64;
        let bucket_micros = bucket_ms
            .checked_mul(1_000)
            .ok_or_else(|| anyhow::anyhow!("media quality bucket size overflow"))?;
        let mut streams = std::collections::HashMap::new();
        let mut points: Vec<crate::SipFlowQualityPoint> = Vec::new();
        for packet in packets {
            if packet.timestamp >= end_dt.timestamp_micros() as u64 {
                continue;
            }
            // Invalid/non-RTP records cannot establish packet loss or jitter.
            let header = parse_rtp_stats_header(&packet.payload)
                .ok_or_else(|| anyhow::anyhow!("invalid captured RTP header"))?;
            let bucket_start =
                start_micros + (packet.timestamp - start_micros) / bucket_micros * bucket_micros;
            let key = (packet.leg, packet.src.clone(), header.ssrc);
            let (accumulator, index) = streams.entry(key).or_insert_with(|| {
                (
                    MediaStatsAccumulator::new(packet.leg, packet.src.clone(), Some(header.ssrc)),
                    None::<usize>,
                )
            });
            // RTP sequence numbers span payload-type changes (e.g. DTMF).
            // Keep sequence context while restarting jitter at a clock change.
            if accumulator
                .payload_type
                .is_some_and(|pt| pt != header.payload_type)
            {
                accumulator.payload_type = None;
                accumulator.clock_rate = None;
                accumulator.prev_arrival_micros = None;
                accumulator.prev_rtp_timestamp = None;
                accumulator.jitter_rtp_units = 0.0;
                accumulator.jitter_samples = 0;
            }
            accumulator.observe(packet.timestamp, Some(header));
            let index = match *index {
                Some(index)
                    if points[index].bucket_start_micros == bucket_start
                        && points[index].payload_type == header.payload_type =>
                {
                    index
                }
                _ => {
                    anyhow::ensure!(
                        points.len() < QUALITY_MAX_POINTS,
                        "media quality point limit exceeded"
                    );
                    let peer_addr = packet
                        .src
                        .parse::<std::net::SocketAddr>()
                        .ok()
                        .map(|_| packet.src.clone());
                    points.push(crate::SipFlowQualityPoint {
                        timestamp_micros: packet.timestamp,
                        bucket_start_micros: bucket_start,
                        leg: packet.leg,
                        src: if packet.leg == 0 {
                            peer_addr.clone().unwrap_or_default()
                        } else {
                            String::new()
                        },
                        dst: if packet.leg == 1 {
                            peer_addr.clone().unwrap_or_default()
                        } else {
                            String::new()
                        },
                        peer_addr,
                        ssrc: header.ssrc,
                        payload_type: header.payload_type,
                        clock_rate: match header.payload_type {
                            0 | 8 | 9 | 18 => Some(8000),
                            _ => None,
                        },
                        rtp_timestamp: header.rtp_timestamp,
                        packet_count: 0,
                        packet_bytes: 0,
                        cumulative_packets: 0,
                        confirmed_lost_packets: 0,
                        pending_missing: 0,
                        jitter_ms: None,
                    });
                    *index = Some(points.len() - 1);
                    points.len() - 1
                }
            };
            let point = &mut points[index];
            point.timestamp_micros = packet.timestamp;
            point.rtp_timestamp = header.rtp_timestamp;
            point.packet_count += 1;
            point.packet_bytes += packet.payload.len();
            point.cumulative_packets = accumulator.packet_count;
            point.confirmed_lost_packets = accumulator.lost_packets;
            point.pending_missing = accumulator.pending_missing_sequences.len();
            // Dynamic payload types need negotiated SDP clocks; do not expose the
            // aggregate accumulator's historical default as a measured clock.
            point.jitter_ms = match (header.payload_type, accumulator.jitter_samples) {
                (0 | 8 | 9 | 18, samples) if samples > 0 => {
                    Some(accumulator.jitter_rtp_units * 1000.0 / 8000.0)
                }
                _ => None,
            };
        }
        points.sort_by_key(|point| point.timestamp_micros);
        Ok(points)
    }

    pub(crate) async fn query_media_sources(
        &mut self,
        callid: &str,
        start_dt: DateTime<Local>,
        end_dt: DateTime<Local>,
    ) -> Result<Vec<MediaSourceRow>> {
        let mut results = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let start_ts = Self::datetime_to_storage_ts(start_dt);
        let end_ts = Self::datetime_to_storage_ts(end_dt);
        let folders = self.get_folders_in_range(start_dt, end_dt);

        for dir in folders {
            for sub in bucket_query_dirs(&dir) {
                let db_path = sub.join("sipflow.db");

                if !tokio::fs::try_exists(&db_path).await.unwrap_or(false) {
                    continue;
                }

                let (mut conn, _conn_guard) = sqlite_metrics::connect_read(&db_path).await?;
                Self::configure_read_conn(&mut conn).await;

                let q_start = Instant::now();
                let mut rows = sqlx::query_as::<_, MediaSourceRow>(
                    "SELECT m.leg AS leg,
                            m.src AS src
                     FROM media_msgs m
                     JOIN call_meta c ON m.call_id = c.id
                     WHERE c.callid = ?
                     AND m.timestamp >= ?
                     AND m.timestamp <= ?
                     ORDER BY m.timestamp ASC, m.id ASC",
                )
                .bind(callid)
                .bind(start_ts)
                .bind(end_ts)
                .fetch(&mut conn);

                let mut n_rows = 0usize;
                while let Some(row) = rows
                    .try_next()
                    .await
                    .inspect_err(|e| sqlite_metrics::record_error("select", e))?
                {
                    n_rows += 1;
                    if seen.insert((row.leg, row.src.clone())) {
                        results.push(row);
                    }
                }
                sqlite_metrics::record_select(n_rows, q_start.elapsed());
            }
        }

        Ok(results)
    }

    pub(crate) async fn query_media_packets(
        &mut self,
        callid: &str,
        start_dt: DateTime<Local>,
        end_dt: DateTime<Local>,
    ) -> Result<Vec<StoredMediaPacket>> {
        self.query_media_packets_limited(callid, start_dt, end_dt, None)
            .await
    }

    async fn query_media_packets_limited(
        &mut self,
        callid: &str,
        start_dt: DateTime<Local>,
        end_dt: DateTime<Local>,
        limits: Option<(usize, usize)>,
    ) -> Result<Vec<StoredMediaPacket>> {
        let bounded = limits.is_some();
        let (max_bytes, max_packets) = limits.unwrap_or((usize::MAX, QUALITY_MAX_PACKETS));
        let mut results = Vec::new();
        let mut total_bytes = 0usize;
        let start_ts = Self::datetime_to_storage_ts(start_dt);
        let end_ts = Self::datetime_to_storage_ts(end_dt) - i64::from(bounded);
        let folders = self.get_folders_in_range(start_dt, end_dt);

        for dir in folders {
            for sub in bucket_query_dirs(&dir) {
                let db_path = sub.join("sipflow.db");
                let raw_path = sub.join("data.raw");

                if !tokio::fs::try_exists(&db_path).await.unwrap_or(false)
                    || !tokio::fs::try_exists(&raw_path).await.unwrap_or(false)
                {
                    continue;
                }

                let (mut conn, _conn_guard) = sqlite_metrics::connect_read(&db_path).await?;
                Self::configure_read_conn(&mut conn).await;
                let mut raw_file = File::open(&raw_path).await?;
                let mut current_pos = None;

                let q_start = Instant::now();
                let rows = sqlx::query_as::<_, MediaPacketRow>(
                    "SELECT s.leg AS leg,
                            s.src AS src,
                            s.timestamp AS timestamp,
                            s.offset AS offset,
                            s.size AS size
                     FROM media_msgs s
                      JOIN call_meta c ON s.call_id = c.id
                      WHERE c.callid = ?
                      AND s.timestamp >= ?
                      AND s.timestamp <= ?
                      ORDER BY s.offset ASC LIMIT ?",
                )
                .bind(callid)
                .bind(start_ts)
                .bind(end_ts)
                .bind(if bounded {
                    (max_packets - results.len() + 1) as i64
                } else {
                    -1
                })
                .fetch_all(&mut conn)
                .await
                .inspect(|rows| sqlite_metrics::record_select(rows.len(), q_start.elapsed()))
                .map_err(|e| {
                    sqlite_metrics::record_error("select", &e);
                    e
                })?;

                if bounded {
                    anyhow::ensure!(
                        results.len() + rows.len() <= max_packets,
                        "media quality packet limit exceeded"
                    );
                }
                if !rows.is_empty() {
                    tracing::info!(
                        "query_media_packets: callid={} dir={} db_path={} rows={} ts=[{},{}]",
                        callid,
                        sub.display(),
                        db_path.display(),
                        rows.len(),
                        start_ts,
                        end_ts,
                    );
                }

                for row in rows {
                    let offset = match u64::try_from(row.offset) {
                        Ok(o) => o,
                        Err(e) => {
                            if bounded {
                                return Err(e.into());
                            }
                            tracing::debug!("skip bad media packet: offset overflow: {e}");
                            current_pos = None;
                            continue;
                        }
                    };
                    let size = match usize::try_from(row.size) {
                        Ok(s) => s,
                        Err(e) => {
                            if bounded {
                                return Err(e.into());
                            }
                            tracing::debug!(
                                "skip bad media packet: size overflow: {e} offset={offset}"
                            );
                            current_pos = None;
                            continue;
                        }
                    };
                    if bounded {
                        anyhow::ensure!(
                            size <= QUALITY_MAX_PACKET_BYTES,
                            "media quality packet size exceeds limit"
                        );
                    }
                    match read_raw_payload_limited(
                        &mut raw_file,
                        &mut current_pos,
                        offset,
                        size,
                        bounded.then_some(QUALITY_MAX_PACKET_BYTES),
                    )
                    .await
                    {
                        Ok(payload) => {
                            total_bytes += payload.len();
                            anyhow::ensure!(
                                !bounded || total_bytes <= max_bytes,
                                "media quality byte limit exceeded"
                            );
                            results.push(StoredMediaPacket {
                                leg: row.leg,
                                src: row.src,
                                timestamp: row.timestamp as u64,
                                payload,
                            });
                        }
                        Err(e) => {
                            if bounded {
                                return Err(e.into());
                            }
                            tracing::debug!(callid, offset, size, "skip bad media packet: {e}");
                            current_pos = None;
                        }
                    }
                }
            }
        }

        Ok(results)
    }

    pub async fn query_media(
        &mut self,
        callid: &str,
        start_dt: DateTime<Local>,
        end_dt: DateTime<Local>,
    ) -> Result<Vec<(i32, u64, Vec<u8>)>> {
        Ok(self
            .query_media_packets(callid, start_dt, end_dt)
            .await?
            .into_iter()
            .map(|packet| (packet.leg, packet.timestamp, packet.payload))
            .collect())
    }

    /// Opt in to the legacy whole-tree scan on the query path.
    pub fn with_scan_out_of_range(mut self, enabled: bool) -> Self {
        self.scan_out_of_range = enabled;
        self
    }

    fn get_folders_in_range(&self, start: DateTime<Local>, end: DateTime<Local>) -> Vec<PathBuf> {
        if self.scan_out_of_range {
            discover_data_dirs(&self.base_path, &self.subdirs, start, end)
        } else {
            discover_data_dirs_in_range(&self.base_path, &self.subdirs, start, end)
        }
    }
}

fn parse_day_dir_name(name: &str) -> Option<chrono::NaiveDate> {
    if name.len() != 8 || !name.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    chrono::NaiveDate::parse_from_str(name, "%Y%m%d").ok()
}

fn parse_hour_dir_name(name: &str) -> Option<u32> {
    if name.len() != 2 || !name.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    name.parse::<u32>().ok().filter(|h| *h < 24)
}

/// Discover on-disk data directories that may contain packets for
/// `[start, end]`.
///
/// Unlike a purely computed date-range enumeration, this scans the actual
/// directory tree. A bucket directory named for one day may contain data
/// spanning several days (e.g. replayed traffic, delayed packets, or a
/// changed `subdirs` layout), so directories outside the requested range are
/// also returned — placed after the in-range ones. Every query filters rows
/// by timestamp anyway, so scanning extra directories is safe.
///
/// Both daily (`YYYYMMDD`) and hourly (`YYYYMMDD/HH`) layouts are always
/// discovered regardless of the configured `subdirs`, and the base directory
/// itself is included last so data written with `subdirs = none` (or before a
/// layout change) remains queryable.
/// Buckets that can physically contain packets for `[start, end]`.
///
/// Ingest buckets by wall-clock capture time (the writer rotates hourly or
/// daily on its own clock, and flush lag is bounded by the flush interval),
/// so only buckets overlapping the query window — widened by one bucket on
/// each side to absorb clock skew between writer and querier — need to be
/// scanned. Per-query read IO stays constant instead of growing linearly
/// with retention; `discover_data_dirs` (which additionally walks
/// out-of-range buckets so replayed or mis-bucketed traffic stays findable)
/// remains available for diagnostics.
///
/// Only the configured layout is enumerated, and the legacy base directory
/// itself is included last so data written with `subdirs = none` remains
/// queryable.
pub(crate) fn discover_data_dirs_in_range(
    base: &Path,
    subdirs: &SipFlowSubdirs,
    start: DateTime<Local>,
    end: DateTime<Local>,
) -> Vec<PathBuf> {
    if matches!(subdirs, SipFlowSubdirs::None) {
        return vec![base.to_path_buf()];
    }

    let start = start - chrono::Duration::hours(1);
    let end = end + chrono::Duration::hours(1);
    let start_day = start.date_naive();
    let end_day = end.date_naive();

    let mut out = Vec::new();
    let mut day = start_day;
    while day <= end_day {
        let day_path = base.join(day.format("%Y%m%d").to_string());
        if matches!(subdirs, SipFlowSubdirs::Hourly) {
            let h0 = if day == start_day { start.hour() } else { 0 };
            let h1 = if day == end_day { end.hour() } else { 23 };
            for hour in h0..=h1 {
                let hour_path = day_path.join(format!("{hour:02}"));
                if hour_path.is_dir() {
                    out.push(hour_path);
                }
            }
        } else if day_path.is_dir() {
            out.push(day_path);
        }
        day += chrono::Duration::days(1);
    }

    out.push(base.to_path_buf());
    out
}

pub(crate) fn discover_data_dirs(
    base: &Path,
    subdirs: &SipFlowSubdirs,
    start: DateTime<Local>,
    end: DateTime<Local>,
) -> Vec<PathBuf> {
    if matches!(subdirs, SipFlowSubdirs::None) {
        return vec![base.to_path_buf()];
    }

    let start_day = start.date_naive();
    let end_day = end.date_naive();
    let start_hour = start.hour();
    let end_hour = end.hour();

    let day_in_range = |d: chrono::NaiveDate| d >= start_day && d <= end_day;
    let hour_in_range = |d: chrono::NaiveDate, h: u32| {
        if d < start_day || d > end_day {
            return false;
        }
        if d == start_day && h < start_hour {
            return false;
        }
        if d == end_day && h > end_hour {
            return false;
        }
        true
    };

    let mut in_range = Vec::new();
    let mut out_of_range = Vec::new();

    let mut days: Vec<(chrono::NaiveDate, PathBuf)> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(base) {
        for entry in rd.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if let Some(date) = parse_day_dir_name(name) {
                days.push((date, path));
            }
        }
    }
    days.sort_by_key(|(d, _)| *d);

    for (date, day_path) in days {
        if day_in_range(date) {
            in_range.push(day_path.clone());
        } else {
            out_of_range.push(day_path.clone());
        }

        let mut hours: Vec<(u32, PathBuf)> = Vec::new();
        if let Ok(rd) = std::fs::read_dir(&day_path) {
            for entry in rd.flatten() {
                let path = entry.path();
                if !path.is_dir() {
                    continue;
                }
                let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                if let Some(hour) = parse_hour_dir_name(name) {
                    hours.push((hour, path));
                }
            }
        }
        hours.sort_by_key(|(h, _)| *h);
        for (hour, hour_path) in hours {
            if hour_in_range(date, hour) {
                in_range.push(hour_path);
            } else {
                out_of_range.push(hour_path);
            }
        }
    }

    in_range.extend(out_of_range);
    in_range.push(base.to_path_buf());
    in_range
}

pub fn extract_callid(payload: &[u8]) -> Option<String> {
    let s = String::from_utf8_lossy(payload);
    for line in s.lines() {
        if line.to_lowercase().starts_with("call-id:") {
            return Some(line[8..].trim().to_string());
        } else if line.to_lowercase().starts_with("i:") {
            // compact form
            return Some(line[2..].trim().to_string());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::flusher::SipFlowFlusher;
    use crate::shard::MODE_MULTI;
    use chrono::TimeZone;
    use std::net::IpAddr;

    fn local_dt_from_micros(ts_micros: i64) -> DateTime<Local> {
        Local
            .timestamp_micros(ts_micros)
            .single()
            .expect("valid local datetime")
    }

    async fn new_test_storage(base_path: &Path) -> (StorageManager, SipFlowFlusher) {
        let flusher = SipFlowFlusher::new(1000, 3600, 128, 0);
        let storage = StorageManager::new(
            base_path,
            SipFlowSubdirs::None,
            Some(flusher.sender()),
            Some(flusher.dropped_count()),
            0,
            1,
            None,
        );
        (storage, flusher)
    }

    /// Regression: rotating within the same bucket must NOT re-open `data.raw`.
    /// The previous descriptor still holds `flock(LOCK_EX)`, so a second
    /// `LOCK_EX` on the same path cannot be acquired (flock is per
    /// open-file-description) — the "data.raw is locked by another process"
    /// error seen every bucket boundary. Re-opening also reset offset tracking.
    #[cfg(unix)]
    #[tokio::test]
    async fn rotate_same_bucket_reuses_raw_fd() {
        use std::os::unix::io::AsRawFd;
        let dir = tempfile::tempdir().unwrap();
        let (mut storage, _flusher) = new_test_storage(dir.path()).await;

        storage
            .write_processed(make_sip_processed(1_000_000, "cid-1"))
            .await
            .unwrap();
        let fd_before = storage.raw_file.as_ref().unwrap().as_raw_fd();

        // Same wall-clock bucket → rotate must keep the existing fd/lock.
        storage.rotate(Local::now()).await.unwrap();
        let fd_after = storage.raw_file.as_ref().unwrap().as_raw_fd();

        assert_eq!(
            fd_before, fd_after,
            "same-bucket rotate re-opened data.raw (flock self-conflict)"
        );
    }

    async fn new_test_storage_sharded(
        base_path: &Path,
        shard_index: usize,
        shard_count: usize,
    ) -> (StorageManager, SipFlowFlusher) {
        let flusher = SipFlowFlusher::new(1000, 3600, 128, 0);
        let router = Arc::new(RouterState::new(MODE_MULTI, shard_count));
        let storage = StorageManager::new(
            base_path,
            SipFlowSubdirs::None,
            Some(flusher.sender()),
            Some(flusher.dropped_count()),
            shard_index,
            shard_count,
            Some(router),
        );
        (storage, flusher)
    }

    fn make_sip_processed(ts_micros: u64, call_id: &str) -> ProcessedPacket {
        let payload = format!(
            "INVITE sip:test@example.com SIP/2.0\r\nCall-ID: {}\r\n",
            call_id
        );
        process_packet(Packet {
            msg_type: MsgType::Sip,
            src: (IpAddr::from([127, 0, 0, 1]), 5060),
            dst: (IpAddr::from([127, 0, 0, 2]), 5060),
            timestamp: ts_micros,
            call_id: None,
            leg: None,
            payload: Bytes::from(payload),
            client_id: 0,
        })
    }

    fn make_rtp_processed(
        ts_micros: u64,
        call_id: &str,
        leg: i32,
        src: &str,
        payload: &[u8],
    ) -> ProcessedPacket {
        let mut packet = process_packet(Packet {
            msg_type: MsgType::Rtp,
            src: (IpAddr::from([127, 0, 0, 1]), 30000),
            dst: (IpAddr::from([127, 0, 0, 2]), 30002),
            timestamp: ts_micros,
            call_id: None,
            leg: None,
            payload: Bytes::from(payload.to_vec()),
            client_id: 0,
        });
        packet.callid = Some(call_id.to_string());
        packet.leg = Some(leg);
        packet.src = src.to_string();
        packet
    }

    #[test]
    fn test_extract_callid() {
        let msg = b"INVITE sip:test@example.com SIP/2.0\r\nCall-ID: inprocess-test-123\r\n";
        let callid = extract_callid(msg);
        assert_eq!(callid, Some("inprocess-test-123".to_string()));

        let msg2 = b"INVITE sip:test@example.com SIP/2.0\r\ni: compact-form-id\r\n";
        let callid2 = extract_callid(msg2);
        assert_eq!(callid2, Some("compact-form-id".to_string()));
    }

    #[test]
    fn test_process_packet_applies_rtp_metadata() {
        let rtp = Bytes::from_static(b"\x80\x00\x00\x2a\x00\x00\x00\xa0\x00\x00\x00\x01payload");

        let processed = process_packet(Packet {
            msg_type: MsgType::Rtp,
            src: (IpAddr::from([198, 51, 100, 10]), 5004),
            dst: (IpAddr::from([127, 0, 0, 1]), 0),
            timestamp: 123_456,
            call_id: Some("remote-call-1".to_string()),
            leg: Some(1),
            payload: rtp.clone(),
            client_id: 0,
        });

        assert_eq!(processed.callid, Some("remote-call-1".to_string()));
        assert_eq!(processed.leg, Some(1));
        assert_eq!(processed.src, "198.51.100.10:5004");
        assert_eq!(processed.payload, rtp);
        assert_eq!(processed.orig_size, rtp.len());
    }

    #[tokio::test]
    async fn test_rtp_metadata_writes_queryable_media() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (mut storage, _flusher) = new_test_storage(dir.path()).await;
        let timestamp = chrono::Utc::now().timestamp_micros() as u64;
        let rtp = Bytes::from_static(b"\x80\x00\x00\x2a\x00\x00\x00\xa0\x00\x00\x00\x01payload");

        let processed = process_packet(Packet {
            msg_type: MsgType::Rtp,
            src: (IpAddr::from([203, 0, 113, 10]), 6000),
            dst: (IpAddr::from([127, 0, 0, 1]), 0),
            timestamp,
            call_id: Some("remote-call-2".to_string()),
            leg: Some(0),
            payload: rtp.clone(),
            client_id: 0,
        });
        storage.write_processed(processed).await.expect("write RTP");
        storage.force_flush().await.expect("flush");

        let packets = storage
            .query_media(
                "remote-call-2",
                local_dt_from_micros(timestamp as i64 - 1),
                local_dt_from_micros(timestamp as i64 + 1),
            )
            .await
            .expect("query media");

        assert_eq!(packets.len(), 1);
        assert_eq!(packets[0].0, 0);
        assert_eq!(packets[0].1, timestamp);
        assert_eq!(packets[0].2, rtp.to_vec());
    }

    #[tokio::test]
    async fn test_query_flow_respects_time_range_inclusive() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (mut storage, _flusher) = new_test_storage(dir.path()).await;

        let call_id = "flow-range-test";
        let base = chrono::Utc::now().timestamp_micros();
        let t0 = (base + 1_000) as u64;
        let t1 = (base + 2_000) as u64;
        let t2 = (base + 3_000) as u64;

        storage
            .write_processed(make_sip_processed(t0, call_id))
            .await
            .expect("write t0");
        storage
            .write_processed(make_sip_processed(t1, call_id))
            .await
            .expect("write t1");
        storage
            .write_processed(make_sip_processed(t2, call_id))
            .await
            .expect("write t2");
        storage.force_flush().await.expect("flush");

        let items = storage
            .query_flow(
                call_id,
                local_dt_from_micros(t1 as i64),
                local_dt_from_micros(t1 as i64),
            )
            .await
            .expect("query flow");

        assert_eq!(items.len(), 1, "expected only one item in narrow range");
        assert_eq!(items[0].timestamp, t1);
    }

    #[tokio::test]
    async fn test_query_media_and_stats_filter_receive_timestamp_within_selected_folders() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (mut storage, _flusher) = new_test_storage(dir.path()).await;

        let call_id = "media-range-test";
        let base = chrono::Utc::now().timestamp_micros();
        let t0 = (base + 10_000) as u64;
        let t1 = (base + 20_000) as u64;
        let t2 = (base + 30_000) as u64;

        let p0 = b"rtp-payload-0";
        let p1 = b"rtp-payload-1";
        let p2 = b"rtp-payload-2";

        storage
            .write_processed(make_rtp_processed(t0, call_id, 0, "127.0.0.1:4000", p0))
            .await
            .expect("write t0");
        storage
            .write_processed(make_rtp_processed(t1, call_id, 0, "127.0.0.1:4000", p1))
            .await
            .expect("write t1");
        storage
            .write_processed(make_rtp_processed(t2, call_id, 0, "127.0.0.1:4000", p2))
            .await
            .expect("write t2");
        storage.force_flush().await.expect("flush");

        let start = local_dt_from_micros((t1 as i64) - 1);
        let end = local_dt_from_micros((t1 as i64) + 1);

        let packets = storage
            .query_media(call_id, start, end)
            .await
            .expect("query media");
        assert_eq!(
            packets.len(),
            1,
            "expected only media packets in the receive timestamp range"
        );
        assert_eq!(packets[0].1, t1);
        assert_eq!(packets[0].2, p1.to_vec(), "payload should match t1 packet");

        let stats = storage
            .query_media_stats(
                call_id,
                local_dt_from_micros((t1 as i64) - 1),
                local_dt_from_micros((t1 as i64) + 1),
            )
            .await
            .expect("query media stats");

        assert_eq!(stats.len(), 1, "expected one (leg,src) stats row");
        assert_eq!(stats[0].leg, 0);
        assert_eq!(
            stats[0].packet_count, 1,
            "expected only packets in the receive timestamp range"
        );

        let sources = storage
            .query_media_sources(call_id, start, end)
            .await
            .expect("query media sources");
        assert_eq!(sources.len(), 1, "expected one unique media source");
        assert_eq!(sources[0].leg, 0);
        assert_eq!(sources[0].src, "127.0.0.1:4000");
    }

    #[tokio::test]
    async fn test_query_media_quality_preserves_stream_context_across_buckets() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (mut storage, _flusher) = new_test_storage(dir.path()).await;
        let call_id = "quality-buckets";
        let base = chrono::Utc::now().timestamp_micros() as u64;
        for (offset, sequence, ssrc, payload_type) in [
            (10_000, 10u16, 1u32, 0u8),
            (1_010_000, 12, 1, 0),
            (1_020_000, 11, 1, 0),
            (2_010_000, 78, 1, 0),
            (2_020_000, 1, 2, 0),
            (2_025_000, 2, 2, 101),
            (2_030_000, 3, 2, 0),
            (2_040_000, 1, 3, 110),
        ] {
            let mut payload = vec![0x80, payload_type];
            payload.extend_from_slice(&sequence.to_be_bytes());
            payload.extend_from_slice(&(u32::from(sequence) * 160).to_be_bytes());
            payload.extend_from_slice(&ssrc.to_be_bytes());
            storage
                .write_processed(make_rtp_processed(
                    base + offset,
                    call_id,
                    0,
                    "127.0.0.1:4000",
                    &payload,
                ))
                .await
                .expect("write RTP");
        }
        storage.force_flush().await.expect("flush");
        let start = local_dt_from_micros(base as i64);
        let end = local_dt_from_micros(base as i64 + 3_000_000);
        let points = storage
            .query_media_quality(
                call_id,
                start,
                end,
                1000,
                QUALITY_MAX_BYTES,
                QUALITY_MAX_PACKETS,
            )
            .await
            .unwrap();
        let stream: Vec<_> = points.iter().filter(|point| point.ssrc == 1).collect();
        assert_eq!(stream.len(), 3);
        assert_eq!(stream[0].packet_count, 1);
        assert_eq!(stream[1].packet_count, 2);
        assert_eq!(
            stream[1].pending_missing, 0,
            "late packet clears cross-bucket gap"
        );
        assert_eq!(stream[1].confirmed_lost_packets, 0);
        assert!(
            stream[1].jitter_ms.is_some(),
            "jitter uses preceding bucket arrival"
        );
        assert_eq!(
            stream[2].confirmed_lost_packets, 1,
            "loss only after reorder window"
        );
        assert_eq!(stream[2].pending_missing, 64);
        let mixed_payload: Vec<_> = points.iter().filter(|point| point.ssrc == 2).collect();
        assert!(
            mixed_payload.iter().all(|point| point.pending_missing == 0),
            "captured telephone events sharing the SSRC are not missing audio packets"
        );
        assert!(
            points
                .iter()
                .find(|p| p.ssrc == 3)
                .unwrap()
                .jitter_ms
                .is_none(),
            "dynamic payload clock cannot be inferred without SDP"
        );
        assert!(
            storage
                .query_media_quality(
                    call_id,
                    start,
                    end,
                    0,
                    QUALITY_MAX_BYTES,
                    QUALITY_MAX_PACKETS
                )
                .await
                .is_err()
        );
        assert!(
            storage
                .query_media_quality(
                    call_id,
                    end,
                    start,
                    1000,
                    QUALITY_MAX_BYTES,
                    QUALITY_MAX_PACKETS
                )
                .await
                .is_err()
        );
        assert!(
            storage
                .query_media_quality(call_id, start, end, 1000, 1, QUALITY_MAX_PACKETS)
                .await
                .is_err()
        );
        assert_eq!(
            points.iter().map(|point| point.packet_bytes).sum::<usize>(),
            96
        );
    }

    #[tokio::test]
    async fn test_daily_dir_containing_other_days_data_is_still_queryable() {
        // A "daily" bucket directory may contain data whose timestamps
        // belong to other days (replayed traffic, delayed packets, moved
        // data). Queries must still find it.
        let dir = tempfile::tempdir().expect("tempdir");
        let base = dir.path();

        // Write today's data into a bucket named for a completely
        // different day, using a None-subdirs writer rooted at that bucket.
        let stale_bucket = base.join("20200101");
        std::fs::create_dir_all(&stale_bucket).expect("mkdir");
        let (mut writer, _flusher) = new_test_storage(&stale_bucket).await;

        let call_id = "cross-day-test";
        let ts = chrono::Utc::now().timestamp_micros() as u64;
        writer
            .write_processed(make_sip_processed(ts, call_id))
            .await
            .expect("write");
        writer.force_flush().await.expect("flush");

        // Query with Daily subdirs for today's range — the 20200101 bucket
        // is outside the computed range and only found with the opt-in
        // whole-tree scan (queries default to the scoped enumeration).
        let mut reader = StorageManager::new(base, SipFlowSubdirs::Daily, None, None, 0, 1, None)
            .with_scan_out_of_range(true);
        let items = reader
            .query_flow(
                call_id,
                local_dt_from_micros(ts as i64 - 1),
                local_dt_from_micros(ts as i64 + 1),
            )
            .await
            .expect("query flow");

        assert_eq!(items.len(), 1, "data in out-of-range day dir must be found");
        assert_eq!(items[0].timestamp, ts);
    }

    #[tokio::test]
    async fn test_daily_query_finds_legacy_data_in_base_dir() {
        // Data written with subdirs=None lives directly in the base dir;
        // after switching to Daily it must remain queryable.
        let dir = tempfile::tempdir().expect("tempdir");
        let base = dir.path();

        let (mut writer, _flusher) = new_test_storage(base).await;
        let call_id = "legacy-base-test";
        let ts = chrono::Utc::now().timestamp_micros() as u64;
        writer
            .write_processed(make_sip_processed(ts, call_id))
            .await
            .expect("write");
        writer.force_flush().await.expect("flush");

        let mut reader = StorageManager::new(base, SipFlowSubdirs::Daily, None, None, 0, 1, None);
        let items = reader
            .query_flow(
                call_id,
                local_dt_from_micros(ts as i64 - 1),
                local_dt_from_micros(ts as i64 + 1),
            )
            .await
            .expect("query flow");

        assert_eq!(items.len(), 1, "legacy base-dir data must be found");
    }

    #[test]
    fn test_discover_data_dirs_orders_in_range_first() {
        let dir = tempfile::tempdir().expect("tempdir");
        let base = dir.path();
        std::fs::create_dir_all(base.join("20200101")).unwrap();
        std::fs::create_dir_all(base.join("20200102/05")).unwrap();
        std::fs::create_dir_all(base.join("20200103")).unwrap();
        std::fs::create_dir_all(base.join("not-a-date")).unwrap();

        let start = Local.with_ymd_and_hms(2020, 1, 2, 0, 0, 0).unwrap();
        let end = Local.with_ymd_and_hms(2020, 1, 2, 23, 59, 59).unwrap();

        let dirs = discover_data_dirs(base, &SipFlowSubdirs::Daily, start, end);

        assert_eq!(dirs[0], base.join("20200102"));
        assert_eq!(dirs[1], base.join("20200102/05"));
        assert!(dirs.contains(&base.join("20200101")));
        assert!(dirs.contains(&base.join("20200103")));
        assert_eq!(dirs.last().unwrap(), &base.to_path_buf());
        assert!(!dirs.contains(&base.join("not-a-date")));
    }

    #[test]
    fn test_discover_data_dirs_in_range_scopes_to_window() {
        let dir = tempfile::tempdir().expect("tempdir");
        let base = dir.path();
        for p in [
            "20200101/22",
            "20200101/23",
            "20200102/00",
            "20200102/01",
            "20200102/05",
            "20200115/12", // far history — must never be scanned
        ] {
            std::fs::create_dir_all(base.join(p)).unwrap();
        }

        let start = Local.with_ymd_and_hms(2020, 1, 2, 0, 30, 0).unwrap();
        let end = Local.with_ymd_and_hms(2020, 1, 2, 0, 45, 0).unwrap();

        let dirs = discover_data_dirs_in_range(base, &SipFlowSubdirs::Hourly, start, end);

        // Window ± one hour of margin: 0101/23 (margin), 0102/00 (in range),
        // 0102/01 (margin), then the legacy base dir.
        assert_eq!(
            dirs,
            vec![
                base.join("20200101/23"),
                base.join("20200102/00"),
                base.join("20200102/01"),
                base.to_path_buf(),
            ]
        );
    }

    #[test]
    fn test_discover_data_dirs_in_range_daily() {
        let dir = tempfile::tempdir().expect("tempdir");
        let base = dir.path();
        for p in ["20200101", "20200102", "20200103"] {
            std::fs::create_dir_all(base.join(p)).unwrap();
        }

        let start = Local.with_ymd_and_hms(2020, 1, 2, 0, 0, 0).unwrap();
        let end = Local.with_ymd_and_hms(2020, 1, 2, 23, 59, 59).unwrap();

        let dirs = discover_data_dirs_in_range(base, &SipFlowSubdirs::Daily, start, end);

        assert_eq!(
            dirs,
            vec![
                base.join("20200101"),
                base.join("20200102"),
                base.join("20200103"),
                base.to_path_buf(),
            ]
        );
    }

    #[test]
    fn test_maybe_compress_payload_is_idempotent() {
        let original = Bytes::from(vec![b'a'; 500]);
        let once = maybe_compress_payload(original.clone(), DEFAULT_COMPRESS_LEVEL);
        assert!(once.starts_with(&GZIP_MAGIC), "large payload compressed");
        let twice = maybe_compress_payload(once.clone(), DEFAULT_COMPRESS_LEVEL);
        assert_eq!(once, twice, "already-compressed payload must pass through");

        let small = Bytes::from_static(b"tiny");
        assert_eq!(
            maybe_compress_payload(small.clone(), DEFAULT_COMPRESS_LEVEL),
            small
        );
    }

    #[tokio::test]
    async fn test_uncompressed_payload_roundtrips() {
        // With compression disabled the payload is stored as-is and the
        // read path must return it unchanged (magic-byte detection sees no
        // gzip/zstd header and passes the raw bytes through).
        let dir = tempfile::tempdir().expect("tempdir");
        let (mut storage, _flusher) = new_test_storage(dir.path()).await;

        let call_id = "no-compress-test";
        let ts = chrono::Utc::now().timestamp_micros() as u64;
        let sip_payload = format!(
            "INVITE sip:test@example.com SIP/2.0\r\nCall-ID: {}\r\nX-Pad: {}\r\n",
            call_id,
            "p".repeat(200)
        );

        let processed = process_packet_with(
            Packet {
                msg_type: MsgType::Sip,
                src: (IpAddr::from([127, 0, 0, 1]), 5060),
                dst: (IpAddr::from([127, 0, 0, 2]), 5060),
                timestamp: ts,
                call_id: None,
                leg: None,
                payload: Bytes::from(sip_payload.clone()),
                client_id: 0,
            },
            None,
        );
        assert_eq!(processed.callid, Some(call_id.to_string()));
        assert!(
            !processed.payload.starts_with(&GZIP_MAGIC),
            "payload must be stored uncompressed"
        );
        assert_eq!(processed.comp_size, processed.orig_size);

        storage.write_processed(processed).await.expect("write");
        storage.force_flush().await.expect("flush");

        let items = storage
            .query_flow(
                call_id,
                local_dt_from_micros(ts as i64 - 1),
                local_dt_from_micros(ts as i64 + 1),
            )
            .await
            .expect("query flow");

        assert_eq!(items.len(), 1);
        assert_eq!(items[0].payload, Bytes::from(sip_payload));
    }

    #[tokio::test]
    async fn test_precompressed_sip_payload_with_explicit_callid_roundtrips() {
        // Receiver threads may compress payloads before handing them to the
        // storage path; the Call-ID is extracted before compression and
        // passed explicitly. process_packet must not re-compress, and the
        // read path must return the original uncompressed payload.
        let dir = tempfile::tempdir().expect("tempdir");
        let (mut storage, _flusher) = new_test_storage(dir.path()).await;

        let call_id = "precompressed-test";
        let ts = chrono::Utc::now().timestamp_micros() as u64;
        let sip_payload = format!(
            "INVITE sip:test@example.com SIP/2.0\r\nCall-ID: {}\r\nX-Pad: {}\r\n",
            call_id,
            "p".repeat(200)
        );

        let compressed =
            maybe_compress_payload(Bytes::from(sip_payload.clone()), DEFAULT_COMPRESS_LEVEL);
        assert!(compressed.starts_with(&GZIP_MAGIC));

        let processed = process_packet(Packet {
            msg_type: MsgType::Sip,
            src: (IpAddr::from([127, 0, 0, 1]), 5060),
            dst: (IpAddr::from([127, 0, 0, 2]), 5060),
            timestamp: ts,
            call_id: Some(call_id.to_string()),
            leg: None,
            payload: compressed.clone(),
            client_id: 0,
        });
        assert_eq!(processed.callid, Some(call_id.to_string()));
        assert_eq!(
            processed.payload, compressed,
            "must not double-compress a pre-compressed payload"
        );

        storage.write_processed(processed).await.expect("write");
        storage.force_flush().await.expect("flush");

        let items = storage
            .query_flow(
                call_id,
                local_dt_from_micros(ts as i64 - 1),
                local_dt_from_micros(ts as i64 + 1),
            )
            .await
            .expect("query flow");

        assert_eq!(items.len(), 1);
        assert_eq!(
            items[0].payload,
            Bytes::from(sip_payload),
            "read path must return the original payload"
        );
    }

    /// Reproduction: `query_flow_in_range` loads ALL calls' SIP data in the time
    /// range, not just one call.  When `build_payload_maps` (called during WAV
    /// generation) uses this function, it loads every concurrent call's SIP
    /// messages into memory — a major contributor to OOM under crash.
    #[tokio::test]
    async fn repro_query_flow_in_range_loads_all_calls() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (mut storage, _flusher) = new_test_storage(dir.path()).await;

        let base = chrono::Utc::now().timestamp_micros() as u64;

        // Simulate 50 concurrent calls, each with 10 SIP messages.
        for i in 0..50u64 {
            let call_id = format!("call-{i}");
            for j in 0..10u64 {
                storage
                    .write_processed(make_sip_processed(base + i * 100 + j, &call_id))
                    .await
                    .expect("write sip");
            }
        }

        // Write 5 RTP packets for only ONE call.
        for j in 0..5u64 {
            storage
                .write_processed(make_rtp_processed(
                    base + j,
                    "call-0",
                    0,
                    "127.0.0.1:4000",
                    b"\x80\x00\x00\x01\x00\x00\x00\x01\x00\x00\x00\x01payload",
                ))
                .await
                .expect("write rtp");
        }
        storage.force_flush().await.expect("flush");

        let start = local_dt_from_micros(base as i64 - 1);
        let end = local_dt_from_micros(base as i64 + 10_000);

        // query_flow WITH call_id filter → only this call's SIP messages.
        let one_call = storage
            .query_flow("call-0", start, end)
            .await
            .expect("query_flow");
        assert_eq!(
            one_call.len(),
            10,
            "query_flow returns only call-0's 10 SIP msgs"
        );

        // query_flow_in_range WITHOUT call_id filter → ALL calls' SIP messages!
        let all_calls = storage
            .query_flow_in_range(start, end)
            .await
            .expect("query_flow_in_range");
        assert_eq!(
            all_calls.len(),
            500,
            "query_flow_in_range loads ALL 50 calls × 10 msgs = 500 items"
        );

        // ── The bug ──────────────────────────────────────────────
        // build_payload_maps only needs call-0's SIP messages (10 items)
        // to determine codecs, but query_flow_in_range loads 500 items
        // — 50× more data than necessary into memory.
        // With hundreds of concurrent calls this difference is enormous
        // and directly contributes to the OOM crashes observed in
        // production (~3 GB RSS → kernel kill).
        // ─────────────────────────────────────────────────────────
    }

    /// Regression: the batched multi-row INSERT flush path must round-trip
    /// everything. Writes > INSERT_CHUNK_ROWS (500) RTP packets plus mixed
    /// calls' SIP so the count-trigger (flush_count=1000) and multi-chunk
    /// inserts are exercised, then verifies all rows are queryable.
    #[tokio::test]
    async fn test_batched_flush_roundtrips_large_batch() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (mut storage, _flusher) = new_test_storage(dir.path()).await;

        let base = chrono::Utc::now().timestamp_micros() as u64;
        let n_rtp = 1_200usize;
        let n_sip = 30usize;

        let mut timestamps = Vec::with_capacity(n_rtp);
        for i in 0..n_rtp {
            let ts = base + i as u64 * 1000;
            timestamps.push(ts);
            let payload = format!("rtp-payload-{i:04}");
            storage
                .write_processed(make_rtp_processed(
                    ts,
                    "batch-call-0",
                    (i % 2) as i32,
                    "127.0.0.1:4000",
                    payload.as_bytes(),
                ))
                .await
                .expect("write rtp");
        }
        for i in 0..n_sip {
            storage
                .write_processed(make_sip_processed(
                    base + 10_000_000 + i as u64 * 1000,
                    &format!("batch-sip-call-{mod}", mod = i % 3),
                ))
                .await
                .expect("write sip");
        }

        storage.force_flush().await.expect("flush");

        let start = local_dt_from_micros(base as i64);
        let end = local_dt_from_micros(base as i64 + n_rtp as i64 * 1000);

        let media = storage
            .query_media("batch-call-0", start, end)
            .await
            .expect("query media");
        assert_eq!(media.len(), n_rtp, "all RTP packets must round-trip");
        for (i, (leg, ts, payload)) in media.iter().enumerate() {
            assert_eq!(*leg, (i % 2) as i32);
            assert_eq!(*ts, timestamps[i]);
            assert_eq!(
                payload,
                format!("rtp-payload-{i:04}").as_bytes(),
                "payload for packet {i} must match"
            );
        }

        let stats = storage
            .query_media_stats("batch-call-0", start, end)
            .await
            .expect("query media stats");
        let total: usize = stats.iter().map(|s| s.packet_count).sum();
        assert_eq!(total, n_rtp, "stats must account for every RTP packet");

        for k in 0..3usize {
            let flow = storage
                .query_flow(
                    &format!("batch-sip-call-{k}"),
                    local_dt_from_micros(base as i64 + 10_000_000),
                    local_dt_from_micros(base as i64 + 10_000_000 + n_sip as i64 * 1000),
                )
                .await
                .expect("query flow");
            assert_eq!(
                flow.len(),
                n_sip / 3,
                "each SIP message for call {k} must round-trip"
            );
        }
    }

    /// Regression guard for the seek-less write path: every offset the DB
    /// records must point at exactly the right bytes in `data.raw`.
    ///
    /// The writer relies on the invariant that the raw-file cursor tracks
    /// `current_offset` (only `write_processed` writes to the fd; a failed
    /// write forces a re-seek via `pos_known`). If that ever breaks — e.g. the
    /// historical wrong-offset bug this design replaced — the DB index would
    /// point at the wrong physical bytes. This test reads `data.raw` *directly*
    /// (not through the query path) and verifies byte-for-byte that the record
    /// at each recorded offset matches what was written, using distinct
    /// variable-length payloads so any drift aliases loudly.
    #[tokio::test]
    async fn test_db_offsets_match_physical_raw_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (mut storage, _flusher) = new_test_storage(dir.path()).await;

        let base = chrono::Utc::now().timestamp_micros() as u64;
        let n = 300usize;
        let mut expected: Vec<(i32, u64, Vec<u8>)> = Vec::with_capacity(n);
        for i in 0..n {
            let len = 40 + (i % 200);
            let payload: Vec<u8> = (0..len).map(|j| ((i * 31 + j * 7) & 0xff) as u8).collect();
            let ts = base + i as u64 * 1000;
            expected.push(((i % 2) as i32, ts, payload.clone()));
            storage
                .write_processed(make_rtp_processed(
                    ts,
                    "offset-check",
                    (i % 2) as i32,
                    "127.0.0.1:4000",
                    &payload,
                ))
                .await
                .expect("write rtp");
        }
        storage.force_flush().await.expect("flush");

        let db_path = dir.path().join("sipflow.db");
        let raw_path = dir.path().join("data.raw");
        let mut conn = <SqliteConnection as sqlx::Connection>::connect(&format!(
            "sqlite:{}",
            db_path.display()
        ))
        .await
        .expect("open sipflow.db");
        let rows = sqlx::query_as::<_, (i32, i64, i64, i64)>(
            "SELECT m.leg, m.timestamp, m.offset, m.size
             FROM media_msgs m
             JOIN call_meta c ON m.call_id = c.id
             WHERE c.callid = ?
             ORDER BY m.offset ASC",
        )
        .bind("offset-check")
        .fetch_all(&mut conn)
        .await
        .expect("query media_msgs");

        assert_eq!(rows.len(), n, "all rows must be flushed and indexed");

        let raw = std::fs::read(&raw_path).expect("read data.raw");
        let mut prev_end: i64 = 0;
        for (idx, (leg, ts, offset, size)) in rows.iter().enumerate() {
            let start = *offset as usize;
            let end = start + RAW_RECORD_HEADER_LEN as usize + *size as usize;
            assert_eq!(
                &raw[start..start + 2],
                &[0x53, 0x46],
                "record magic for packet {idx}"
            );
            assert_eq!(
                *offset as i64, prev_end,
                "record {idx} offset must be exactly contiguous (no gap/overlap)"
            );
            let payload = &raw[start + RAW_RECORD_HEADER_LEN as usize..end];
            let (eleg, ets, epayload) = &expected[idx];
            assert_eq!(*leg, *eleg, "leg for packet {idx}");
            assert_eq!(*ts as u64, *ets, "timestamp for packet {idx}");
            assert_eq!(
                payload,
                epayload.as_slice(),
                "physical payload bytes at recorded offset for packet {idx}"
            );
            prev_end = end as i64;
        }
        assert_eq!(
            prev_end as usize,
            raw.len(),
            "no trailing bytes in data.raw"
        );
    }

    /// Sharded writers must land in `shard-{i}` subdirs and remain queryable
    /// through a read-only StorageManager (which expands `shard-*` dirs).
    #[tokio::test]
    async fn test_sharded_storage_roundtrips() {
        let dir = tempfile::tempdir().expect("tempdir");
        let n_shards = 4usize;
        let mut storages = Vec::new();
        let mut _flushers = Vec::new();
        for i in 0..n_shards {
            let (storage, flusher) = new_test_storage_sharded(dir.path(), i, n_shards).await;
            storages.push(storage);
            _flushers.push(flusher);
        }

        let base = chrono::Utc::now().timestamp_micros() as u64;
        for i in 0..n_shards {
            let call_id = format!("shard-test-{i}");
            for r in 0..100u64 {
                let ts = base + (i as u64 * 100_000) + r * 1000;
                let payload = format!("payload-{i}-{r}");
                storages[i]
                    .write_processed(make_rtp_processed(
                        ts,
                        &call_id,
                        (r % 2) as i32,
                        "127.0.0.1:4000",
                        payload.as_bytes(),
                    ))
                    .await
                    .expect("write rtp");
            }
        }
        for s in storages.iter_mut() {
            s.force_flush().await.expect("flush");
        }

        let mut shard_dirs: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with("shard-"))
            .collect();
        shard_dirs.sort();
        assert_eq!(
            shard_dirs,
            vec![
                "shard-0".to_string(),
                "shard-1".to_string(),
                "shard-2".to_string(),
                "shard-3".to_string(),
            ],
            "all shard dirs must be materialised"
        );

        let mut reader =
            StorageManager::new(dir.path(), SipFlowSubdirs::None, None, None, 0, 1, None);
        for i in 0..n_shards {
            let call_id = format!("shard-test-{i}");
            let media = reader
                .query_media(
                    &call_id,
                    local_dt_from_micros(base as i64 - 1),
                    local_dt_from_micros(base as i64 + 1_000_000),
                )
                .await
                .expect("query media");
            assert_eq!(media.len(), 100, "shard {i} must round-trip all packets");
        }
    }

    /// A legacy single-file bucket must stay writeable single-threaded (no
    /// `shard-*` dirs created) even with `shard_count > 1`, matching the
    /// "old version directory stays single until the next rotation" rule.
    #[tokio::test]
    async fn test_legacy_bucket_stays_single() {
        let dir = tempfile::tempdir().expect("tempdir");
        // Simulate an old-version bucket: legacy files at the bucket root.
        std::fs::create_dir_all(dir.path()).unwrap();
        std::fs::write(dir.path().join("sipflow.db"), b"").unwrap();

        let (mut storage, _flusher) = new_test_storage_sharded(dir.path(), 0, 4).await;
        let base = chrono::Utc::now().timestamp_micros() as u64;
        let call_id = "legacy-call";
        for r in 0..20u64 {
            let ts = base + r * 1000;
            let payload = format!("legacy-{r}");
            storage
                .write_processed(make_rtp_processed(
                    ts,
                    call_id,
                    (r % 2) as i32,
                    "127.0.0.1:4000",
                    payload.as_bytes(),
                ))
                .await
                .expect("write rtp");
        }
        storage.force_flush().await.expect("flush");

        // No shard dirs must appear in the legacy bucket.
        let has_shards = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .any(|e| e.file_name().to_string_lossy().starts_with("shard-"));
        assert!(!has_shards, "legacy bucket must not be sharded");

        // Data lives at the bucket root and is queryable.
        assert!(dir.path().join("sipflow.db").exists());
        assert!(dir.path().join("data.raw").exists());
        let mut reader =
            StorageManager::new(dir.path(), SipFlowSubdirs::None, None, None, 0, 1, None);
        let media = reader
            .query_media(
                call_id,
                local_dt_from_micros(base as i64 - 1),
                local_dt_from_micros(base as i64 + 1_000_000),
            )
            .await
            .expect("query media");
        assert_eq!(media.len(), 20, "legacy single-file data must round-trip");
    }
    /// Regression (field 2026-12-09, shard-3): during a rolling handover the
    /// predecessor process held the data.raw flock while the successor opened
    /// the same shard, failed LOCK_NB, logged an error and **kept writing with
    /// its own in-memory offset** — 21 records corrupted, 100% inside the
    /// handover window, surfacing as unreadable rows in the exported jsonl.
    /// The successor must now BLOCK on the flock (bounded) and only write
    /// after the predecessor releases, so offsets never overlap.
    #[cfg(unix)]
    #[tokio::test]
    async fn second_storage_manager_blocks_on_flock_instead_of_overwriting() {
        let dir = tempfile::tempdir().expect("tempdir");
        let dir_path = dir.path().to_path_buf();
        let (mut predecessor, _flusher_a) = new_test_storage(&dir_path).await;

        // Predecessor writes a record and holds the fd (flock acquired on
        // first raw-file use).
        predecessor
            .write_processed(make_rtp_processed(
                1796821500808000,
                "pred",
                0,
                "127.0.0.1:4000",
                &[0xAB; 64],
            ))
            .await
            .expect("predecessor write");
        predecessor.force_flush().await.expect("flush");

        // Locate data.raw (subdir layout may nest by date).
        fn walk_data_raw(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
            if let Ok(rd) = std::fs::read_dir(dir) {
                for e in rd.flatten() {
                    let p = e.path();
                    if p.is_dir() {
                        walk_data_raw(&p, out);
                    } else if p.file_name().map(|f| f == "data.raw").unwrap_or(false) {
                        out.push(p);
                    }
                }
            }
        }
        let mut found: Vec<std::path::PathBuf> = Vec::new();
        walk_data_raw(&dir_path, &mut found);
        assert!(!found.is_empty(), "predecessor must have created data.raw");
        let raw_path = found.remove(0);
        let raw_len_before = std::fs::metadata(&raw_path).unwrap().len();

        // Successor opens the SAME shard while the predecessor still holds
        // the lock. Old behavior: LOCK_NB fails, log, keep writing with an
        // untracked offset (data corruption). New behavior: block until the
        // predecessor releases, then pick up the true file length.
        let successor = tokio::spawn(async move {
            let (mut successor, _flusher_b) = new_test_storage(&dir_path).await;
            successor
                .write_processed(make_rtp_processed(
                    1796821500808001,
                    "succ",
                    1,
                    "127.0.0.1:4001",
                    &[0xCD; 48],
                ))
                .await
                .expect("successor write must succeed after lock release");
            successor.force_flush().await.expect("flush");
        });

        // Give the successor a moment: it must be BLOCKED, not writing.
        tokio::time::sleep(std::time::Duration::from_millis(800)).await;
        // Predecessor releases (drop closes the fd → flock released).
        drop(predecessor);
        successor.await.expect("successor task must complete");

        // Invariants: successor bytes appended after predecessor bytes; both
        // payloads intact (the old bug overwrote the predecessor's region).
        let after = std::fs::metadata(&raw_path).unwrap().len();
        assert!(
            after > raw_len_before,
            "successor record must be appended after the predecessor's (len went {raw_len_before} -> {after})"
        );
        let bytes = std::fs::read(&raw_path).unwrap();
        assert!(
            bytes.windows(64).any(|w| w == [0xABu8; 64]),
            "predecessor payload must be intact"
        );
        assert!(
            bytes.windows(48).any(|w| w == [0xCDu8; 48]),
            "successor payload must be intact (not overwritten)"
        );
    }

}

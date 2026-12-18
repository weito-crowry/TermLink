//! Bounded, non-blocking chunk recording queue.
//!
//! Command relay must never block on recording. Producers hand chunk
//! records to a bounded queue with `try_send`; a worker thread writes
//! them to the per-execution chunk file. When the queue is full the
//! chunk is dropped on the recording side only, and a `Gap` record
//! is written so readers see the loss instead of a silent hole.
//! Per-run byte caps truncate recording the same way, with a
//! `Truncated` record. Write failures are counted and reported
//! through the handle, never propagated into command execution.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender, TrySendError};
use std::sync::Arc;
use std::thread::JoinHandle;

use crate::store::{ChunkRecord, DataStore};

#[derive(Debug, Clone, Copy)]
pub struct ChunkQueueConfig {
    /// Maximum queued records before producers start dropping.
    pub capacity: usize,
    /// Maximum recorded body bytes for this execution.
    /// `None` means no per-run cap (total cap is enforced by
    /// retention cleanup instead).
    pub per_run_cap_bytes: Option<u64>,
}

impl Default for ChunkQueueConfig {
    fn default() -> Self {
        ChunkQueueConfig {
            capacity: 1024,
            per_run_cap_bytes: None,
        }
    }
}

#[derive(Debug, Default)]
pub struct ChunkQueueStats {
    pub written_records: AtomicU64,
    pub dropped_records: AtomicU64,
    pub write_failures: AtomicU64,
    pub recorded_bytes: AtomicU64,
    pub total_bytes: AtomicU64,
}

enum Message {
    Record(ChunkRecord),
    Finish,
}

/// Producer handle. `offer` never blocks.
pub struct ChunkQueue {
    sender: Option<SyncSender<Message>>,
    worker: Option<JoinHandle<()>>,
    stats: Arc<ChunkQueueStats>,
    execution_id: String,
    next_seq: u64,
    pending_gap: Option<(u64, u64)>,
}

impl ChunkQueue {
    pub fn start(
        store: DataStore,
        execution_id: impl Into<String>,
        config: ChunkQueueConfig,
    ) -> Self {
        let execution_id = execution_id.into();
        let (sender, receiver) = sync_channel::<Message>(config.capacity.max(1));
        let stats = Arc::new(ChunkQueueStats::default());
        let worker_stats = Arc::clone(&stats);
        let worker = std::thread::spawn(move || {
            run_worker(store, receiver, config.per_run_cap_bytes, worker_stats);
        });
        ChunkQueue {
            sender: Some(sender),
            worker: Some(worker),
            stats,
            execution_id,
            next_seq: 0,
            pending_gap: None,
        }
    }

    pub fn stats(&self) -> &ChunkQueueStats {
        &self.stats
    }

    /// Offer one output chunk. Returns false when the chunk was
    /// dropped because the queue was full; the drop is recorded as
    /// a gap before the next accepted chunk.
    pub fn offer(&mut self, stream: &str, data: Vec<u8>) -> bool {
        let seq = self.next_seq;
        self.next_seq += 1;
        self.stats
            .total_bytes
            .fetch_add(data.len() as u64, Ordering::Relaxed);
        if let Some((from, to)) = self.pending_gap.take() {
            let gap = ChunkRecord::Gap {
                execution_id: self.execution_id.clone(),
                from_seq: from,
                to_seq: to,
                reason: "queue_overflow".into(),
            };
            if !self.try_send(gap) {
                self.pending_gap = Some((from, seq));
                self.stats.dropped_records.fetch_add(1, Ordering::Relaxed);
                return false;
            }
        }
        let record = ChunkRecord::Data {
            execution_id: self.execution_id.clone(),
            seq,
            stream: stream.to_string(),
            data,
        };
        if self.try_send(record) {
            true
        } else {
            self.pending_gap = Some((seq, seq));
            self.stats.dropped_records.fetch_add(1, Ordering::Relaxed);
            false
        }
    }

    fn try_send(&self, record: ChunkRecord) -> bool {
        match &self.sender {
            Some(sender) => match sender.try_send(Message::Record(record)) {
                Ok(()) => true,
                Err(TrySendError::Full(_)) | Err(TrySendError::Disconnected(_)) => false,
            },
            None => false,
        }
    }

    /// Flush any pending gap, stop the worker and wait for it.
    pub fn finish(mut self) -> Arc<ChunkQueueStats> {
        if let Some((from, to)) = self.pending_gap.take() {
            let gap = ChunkRecord::Gap {
                execution_id: self.execution_id.clone(),
                from_seq: from,
                to_seq: to,
                reason: "queue_overflow".into(),
            };
            if let Some(sender) = &self.sender {
                let _ = sender.send(Message::Record(gap));
            }
        }
        if let Some(sender) = self.sender.take() {
            let _ = sender.send(Message::Finish);
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        Arc::clone(&self.stats)
    }
}

fn run_worker(
    store: DataStore,
    receiver: Receiver<Message>,
    per_run_cap_bytes: Option<u64>,
    stats: Arc<ChunkQueueStats>,
) {
    let mut recorded: u64 = 0;
    let mut total: u64 = 0;
    let mut truncated_written = false;
    while let Ok(message) = receiver.recv() {
        match message {
            Message::Finish => break,
            Message::Record(record) => {
                if let ChunkRecord::Data { data, .. } = &record {
                    total += data.len() as u64;
                    if let Some(cap) = per_run_cap_bytes {
                        if recorded + data.len() as u64 > cap {
                            if !truncated_written {
                                let marker = ChunkRecord::Truncated {
                                    execution_id: record.execution_id().to_string(),
                                    saved_bytes: recorded,
                                    total_bytes: total,
                                };
                                write_record(&store, &marker, &stats);
                                truncated_written = true;
                            }
                            stats.dropped_records.fetch_add(1, Ordering::Relaxed);
                            continue;
                        }
                    }
                    recorded += data.len() as u64;
                    stats.recorded_bytes.store(recorded, Ordering::Relaxed);
                }
                write_record(&store, &record, &stats);
            }
        }
    }
}

fn write_record(store: &DataStore, record: &ChunkRecord, stats: &ChunkQueueStats) {
    match store.append_chunk(record) {
        Ok(()) => {
            stats.written_records.fetch_add(1, Ordering::Relaxed);
        }
        Err(_) => {
            stats.write_failures.fetch_add(1, Ordering::Relaxed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::AtomicUsize;

    static COUNTER: AtomicUsize = AtomicUsize::new(0);

    fn temp_store() -> (std::path::PathBuf, DataStore) {
        let unique = format!(
            "termlink-queue-test-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::SeqCst)
        );
        let root = std::env::temp_dir().join(unique);
        let _ = fs::remove_dir_all(&root);
        (root.clone(), DataStore::new(root, "writer"))
    }

    #[test]
    fn records_chunks_in_order() {
        let (root, store) = temp_store();
        let mut queue = ChunkQueue::start(store.clone(), "exec-1", ChunkQueueConfig::default());
        for index in 0..20 {
            assert!(queue.offer("stdout", format!("line {index}\n").into_bytes()));
        }
        let stats = queue.finish();
        assert_eq!(stats.write_failures.load(Ordering::Relaxed), 0);
        let records = store.read_chunks("exec-1").unwrap();
        assert_eq!(records.len(), 20);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn per_run_cap_truncates_with_marker() {
        let (root, store) = temp_store();
        let config = ChunkQueueConfig {
            capacity: 64,
            per_run_cap_bytes: Some(10),
        };
        let mut queue = ChunkQueue::start(store.clone(), "exec-2", config);
        for _ in 0..5 {
            queue.offer("stdout", vec![b'x'; 8]);
        }
        let stats = queue.finish();
        assert!(stats.dropped_records.load(Ordering::Relaxed) > 0);
        let records = store.read_chunks("exec-2").unwrap();
        assert!(records
            .iter()
            .any(|record| matches!(record, ChunkRecord::Truncated { .. })));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn overflow_drops_are_counted_not_blocking() {
        let (root, store) = temp_store();
        let config = ChunkQueueConfig {
            capacity: 1,
            per_run_cap_bytes: None,
        };
        let mut queue = ChunkQueue::start(store.clone(), "exec-3", config);
        // Flood far beyond capacity; offer must return promptly.
        for _ in 0..5000 {
            queue.offer("stdout", vec![b'y'; 4096]);
        }
        let stats = queue.finish();
        let written = stats.written_records.load(Ordering::Relaxed);
        let dropped = stats.dropped_records.load(Ordering::Relaxed);
        assert!(written > 0);
        assert!(written + dropped >= 5000 - 1);
        let _ = fs::remove_dir_all(&root);
    }
}

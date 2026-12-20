//! Shared bits of the serve backends' streaming read handles (FUSE, SMB, NFS,
//! SFTP).
//!
//! Each backend serves reads from a producer task that downloads into a pipe.
//! When that download fails mid-file the producer can only close the pipe, and
//! the reader would see a plain end-of-stream — indistinguishable from the end
//! of the file, so the client got a silently truncated file. Every reader
//! therefore checks the bytes it got against the file's size, and the
//! producer records why it stopped here so the resulting error says so.

use std::sync::{Arc, OnceLock};

/// How many times one read transparently restarts a download stream that
/// ended short of the file's end before failing with an I/O error.
pub const DEAD_STREAM_RESTARTS: u32 = 1;

/// Set (once) by a read stream's producer when its download fails.
pub type StreamFailure = Arc<OnceLock<String>>;

/// Describe a stream that ended at byte `pos` of a `size`-byte file.
pub fn ended_early(pos: u64, size: u64, failure: &StreamFailure) -> String {
    match failure.get() {
        Some(e) => format!("read stream failed at byte {pos} of {size}: {e}"),
        None => format!("read stream ended early at byte {pos} of {size}"),
    }
}

/// Test stand-in for a backend's download producers: each start streams
/// `data[start..cut]` into a pipe, taking `cut` from the queue given (the
/// full length once it runs out), and — if `cut` falls short of the end —
/// records a failure, as a real producer does when its download dies.
#[cfg(test)]
pub struct FakeDownloads {
    pub data: Arc<Vec<u8>>,
    cuts: std::sync::Mutex<std::collections::VecDeque<usize>>,
    /// Offset of every stream started, in order.
    pub starts: std::sync::Mutex<Vec<u64>>,
}

#[cfg(test)]
impl FakeDownloads {
    pub fn new(len: usize, cuts: &[usize]) -> Self {
        FakeDownloads {
            data: Arc::new((0..len).map(|i| (i * 7 % 251) as u8).collect()),
            cuts: std::sync::Mutex::new(cuts.iter().copied().collect()),
            starts: std::sync::Mutex::new(Vec::new()),
        }
    }

    pub fn start(
        &self,
        start: u64,
    ) -> (tokio::io::DuplexStream, tokio::task::JoinHandle<()>, StreamFailure) {
        use tokio::io::AsyncWriteExt;
        self.starts.lock().unwrap().push(start);
        let cut = self.cuts.lock().unwrap().pop_front().unwrap_or(self.data.len());
        let data = self.data.clone();
        let (mut writer, reader) = tokio::io::duplex(256 * 1024);
        let failed = StreamFailure::default();
        let failed_tx = failed.clone();
        let task = tokio::spawn(async move {
            let from = (start as usize).min(data.len());
            let to = cut.min(data.len()).max(from);
            let _ = writer.write_all(&data[from..to]).await;
            if to < data.len() {
                let _ = failed_tx.set("simulated network drop".to_string());
            }
            let _ = writer.shutdown().await;
        });
        (reader, task, failed)
    }
}

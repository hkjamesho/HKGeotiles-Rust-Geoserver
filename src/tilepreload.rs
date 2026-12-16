//! Bounded tile-read preloading plus HTTP entity validators.

use std::{path::Path, sync::Arc, time::UNIX_EPOCH};

use dashmap::DashSet;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, TryAcquireError};

pub struct TilePreloader {
    inflight: DashSet<String>,
    queue_slots: Arc<Semaphore>,
    workers: Arc<Semaphore>,
    worker_count: usize,
    queue_capacity: usize,
}

impl TilePreloader {
    pub fn new(concurrency: usize) -> Self {
        let concurrency = concurrency.max(1);
        let queue_capacity = concurrency * 8;
        Self {
            inflight: DashSet::new(),
            queue_slots: Arc::new(Semaphore::new(queue_capacity)),
            workers: Arc::new(Semaphore::new(concurrency)),
            worker_count: concurrency,
            queue_capacity,
        }
    }

    pub fn reserve(&self, key: &str) -> Result<OwnedSemaphorePermit, TryAcquireError> {
        if !self.inflight.insert(key.to_owned()) {
            return Err(TryAcquireError::NoPermits);
        }
        match self.queue_slots.clone().try_acquire_owned() {
            Ok(slot) => Ok(slot),
            Err(error) => {
                self.inflight.remove(key);
                Err(error)
            }
        }
    }

    pub async fn worker(&self) -> OwnedSemaphorePermit {
        self.workers
            .clone()
            .acquire_owned()
            .await
            .expect("semaphore open")
    }

    pub fn release(&self, key: &str) {
        self.inflight.remove(key);
    }

    pub fn stats(&self) -> (usize, usize, usize, usize) {
        let inflight = self.inflight.len();
        let active = inflight.min(self.worker_count);
        (
            self.worker_count,
            active,
            inflight.saturating_sub(active),
            self.queue_capacity,
        )
    }
}

pub fn preload_key(label: &str, z: u32, x: u32, y: u32, stamps: &[String]) -> String {
    let mut key = format!("{label}\n{z}/{x}/{y}\n");
    for stamp in stamps {
        key.push_str(stamp);
        key.push(';');
    }
    key
}

pub fn source_stamp(filename: &str, path: &Path) -> String {
    let (len, modified) = std::fs::metadata(path)
        .ok()
        .map(|meta| {
            let modified = meta
                .modified()
                .ok()
                .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                .map(|time| time.as_nanos())
                .unwrap_or(0);
            (meta.len(), modified)
        })
        .unwrap_or((0, 0));
    format!("{filename}:{len}:{modified}")
}

pub fn fnv1a64(data: &[u8]) -> u64 {
    let mut hash = 0xcbf29ce484222325u64;
    for byte in data {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

pub fn etag_for(data: &[u8]) -> String {
    format!("\"{:016x}\"", fnv1a64(data))
}

pub fn not_modified(headers: &axum::http::HeaderMap, etag: &str) -> bool {
    headers
        .get(axum::http::header::IF_NONE_MATCH)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            value.split(',').any(|part| {
                let part = part.trim();
                part == "*" || part == etag
            })
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preload_reservations_are_deduplicated() {
        let preloader = TilePreloader::new(4);
        let first = preloader.reserve("tile-1").unwrap();
        assert!(preloader.reserve("tile-1").is_err());
        assert_eq!(preloader.stats(), (4, 1, 0, 32));
        preloader.release("tile-1");
        drop(first);
    }

    #[test]
    fn etag_changes_with_bytes() {
        assert_ne!(etag_for(b"a"), etag_for(b"b"));
        assert_eq!(etag_for(b"a"), etag_for(b"a"));
    }
}

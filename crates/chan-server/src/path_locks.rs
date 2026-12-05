//! One lock per workspace path, between building an editor session and
//! writing the file on the disk path.
//!
//! An attach that builds a document or drawing session reads the disk (and
//! the path's recovery record) and then inserts the session; a classic write
//! that no session took streams its body and then renames it over the file.
//! Without a common lock the write can check the registries before the attach
//! inserts and rename after the attach read, so the write lands under a
//! session that never saw it and the reconciler folds it in as an outside
//! edit. Both take this path's lock: an attach from before its disk read
//! through its insert, a write from its registry re-check through its rename,
//! and the open-time loader of recovery records around each record it loads.
//!
//! The map holds an entry only while a holder or a waiter has the path's
//! mutex: the guard that lets go last removes the entry, so the map is
//! bounded by the paths in flight, never by the paths ever locked.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};

#[derive(Default)]
pub(crate) struct PathLocks {
    locks: Mutex<HashMap<String, Arc<AsyncMutex<()>>>>,
}

/// A held path lock. Dropping it lets the path go and, when nobody else
/// holds or waits for the path, removes its entry from the map.
pub(crate) struct PathGuard {
    locks: Arc<PathLocks>,
    path: String,
    guard: Option<OwnedMutexGuard<()>>,
}

impl PathLocks {
    fn entry(&self, path: &str) -> Arc<AsyncMutex<()>> {
        let mut locks = self.locks.lock().unwrap_or_else(|error| error.into_inner());
        Arc::clone(locks.entry(path.to_string()).or_default())
    }

    /// Wait for `path`'s lock without holding a worker.
    pub(crate) async fn lock(self: &Arc<Self>, path: &str) -> PathGuard {
        let guard = self.entry(path).lock_owned().await;
        PathGuard {
            locks: Arc::clone(self),
            path: path.to_string(),
            guard: Some(guard),
        }
    }

    /// Wait for `path`'s lock on a thread that may block: a blocking-pool
    /// thread, or a route already parked off the runtime's workers.
    pub(crate) fn lock_blocking(self: &Arc<Self>, path: &str) -> PathGuard {
        futures::executor::block_on(self.lock(path))
    }

    /// How many paths have a holder or a waiter now.
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.locks
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .len()
    }
}

impl Drop for PathGuard {
    fn drop(&mut self) {
        let mut locks = self
            .locks
            .locks
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        // Release under the map lock: a new holder clones the entry under the
        // same lock, so the count read below cannot move while it is read.
        drop(self.guard.take());
        if locks
            .get(&self.path)
            .is_some_and(|entry| Arc::strong_count(entry) == 1)
        {
            locks.remove(&self.path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_path_is_held_by_one_holder_and_its_entry_goes_with_the_last() {
        let locks = Arc::new(PathLocks::default());
        let first = locks.lock("a.md").await;
        let other = locks.lock("b.md").await;
        assert_eq!(locks.len(), 2);

        let waiter = {
            let locks = Arc::clone(&locks);
            tokio::spawn(async move { locks.lock("a.md").await })
        };
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        assert!(!waiter.is_finished(), "a held path admits no second holder");
        drop(first);
        let second = waiter.await.unwrap();
        assert_eq!(locks.len(), 2, "the waiter took the entry over");
        drop(second);
        drop(other);
        assert_eq!(locks.len(), 0, "no entry outlives its last holder");
    }
}

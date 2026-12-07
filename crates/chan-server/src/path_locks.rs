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
//! The map holds an entry only while a holder or a waiter has the path: each
//! one is counted in before it waits and counted out when its guard drops,
//! whether it got the lock or was dropped while it waited, and the last one
//! out removes the entry. The map is bounded by the paths in flight, never by
//! the paths ever locked.
//!
//! A session in the removed state takes no classic write and does not refuse
//! one, so a write recreating its file may be between its last look at the
//! sessions and its rename when the page types into that session. The push
//! that would give the removed session text the file lacks takes the path's
//! lock without waiting ([`PathLocks::try_lock`]), and is refused while a
//! write holds it: the path is never published as free while a session at it
//! holds unwritten text.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};

#[derive(Default)]
pub(crate) struct PathLocks {
    locks: Mutex<HashMap<String, Entry>>,
}

/// A path's mutex and how many holders and waiters it has.
struct Entry {
    mutex: Arc<AsyncMutex<()>>,
    users: usize,
}

/// A path lock, held or waited for. Dropping it lets the path go and, when
/// nobody else holds or waits for the path, removes its entry from the map.
pub(crate) struct PathGuard {
    locks: Arc<PathLocks>,
    path: String,
    guard: Option<OwnedMutexGuard<()>>,
}

impl PathLocks {
    fn map(&self) -> MutexGuard<'_, HashMap<String, Entry>> {
        self.locks.lock().unwrap_or_else(|error| error.into_inner())
    }

    /// Count a user of `path` in, before it waits: the returned guard counts
    /// it out however it ends.
    fn enter(self: &Arc<Self>, path: &str) -> (PathGuard, Arc<AsyncMutex<()>>) {
        let mutex = {
            let mut locks = self.map();
            let entry = locks.entry(path.to_string()).or_insert_with(|| Entry {
                mutex: Arc::default(),
                users: 0,
            });
            entry.users += 1;
            Arc::clone(&entry.mutex)
        };
        let guard = PathGuard {
            locks: Arc::clone(self),
            path: path.to_string(),
            guard: None,
        };
        (guard, mutex)
    }

    /// Wait for `path`'s lock without holding a worker.
    pub(crate) async fn lock(self: &Arc<Self>, path: &str) -> PathGuard {
        let (mut held, mutex) = self.enter(path);
        held.guard = Some(mutex.lock_owned().await);
        held
    }

    /// `path`'s lock if nobody holds it now, without waiting: for a step
    /// that runs under a session's state lock and cannot wait.
    pub(crate) fn try_lock(self: &Arc<Self>, path: &str) -> Option<PathGuard> {
        let (mut held, mutex) = self.enter(path);
        held.guard = Some(mutex.try_lock_owned().ok()?);
        Some(held)
    }

    /// How many paths have a holder or a waiter now.
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.map().len()
    }

    /// How many holders and waiters `path` has now.
    #[cfg(test)]
    pub(crate) fn users(&self, path: &str) -> usize {
        self.map().get(path).map_or(0, |entry| entry.users)
    }
}

impl Drop for PathGuard {
    fn drop(&mut self) {
        let mut locks = self.locks.map();
        drop(self.guard.take());
        if let Some(entry) = locks.get_mut(&self.path) {
            entry.users -= 1;
            if entry.users == 0 {
                locks.remove(&self.path);
            }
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

    /// A waiter that is dropped while it waits (a socket that went away, a
    /// request that was cancelled) lets the path's entry go as a holder
    /// does, also when the holder let go first and left the entry to it.
    #[tokio::test]
    async fn a_waiter_dropped_while_it_waits_leaves_no_entry() {
        let locks = Arc::new(PathLocks::default());
        let holder = locks.lock("a.md").await;
        let mut waiter = Box::pin(locks.lock("a.md"));
        assert!(
            futures::poll!(waiter.as_mut()).is_pending(),
            "a held path makes the second caller wait"
        );
        drop(holder);
        assert_eq!(locks.len(), 1, "the waiter still has the path");
        drop(waiter);
        assert_eq!(locks.len(), 0, "a cancelled waiter leaves no entry behind");
    }

    /// A lock taken without waiting is refused while another holds the
    /// path, and a refusal leaves no entry behind.
    #[tokio::test]
    async fn a_lock_taken_without_waiting_is_refused_while_the_path_is_held() {
        let locks = Arc::new(PathLocks::default());
        let holder = locks.lock("a.md").await;
        assert!(locks.try_lock("a.md").is_none(), "a held path is refused");
        drop(holder);
        assert_eq!(locks.len(), 0, "a refused try leaves no entry");
        let taken = locks.try_lock("a.md").expect("a free path is taken");
        assert!(locks.try_lock("a.md").is_none());
        drop(taken);
        assert_eq!(locks.len(), 0);
    }
}

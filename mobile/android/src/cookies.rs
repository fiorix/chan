//! Cookie request lifetime is independent of the waiting caller.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use chan_mobile::AccessGuard;
use tokio::sync::OwnedMutexGuard;

type CookieReply = mpsc::Receiver<Result<(), String>>;

pub(crate) struct CookieRequest {
    origin: String,
    access: Option<AccessGuard>,
    epoch: Option<u64>,
    cancelled: AtomicBool,
    // Removal is driven by the last native callback, never the caller's timeout.
    _writer: OwnedMutexGuard<()>,
    result: mpsc::SyncSender<Result<(), String>>,
}

impl CookieRequest {
    pub(crate) fn check(&self) -> Result<(), String> {
        if self.cancelled.load(Ordering::Acquire) {
            return Err("Session cookie request expired".into());
        }
        if let (Some(access), Some(epoch)) = (&self.access, self.epoch) {
            access.check_epoch(&self.origin, epoch)?;
        }
        Ok(())
    }
}

#[derive(Default)]
pub(crate) struct CookieRequests(Mutex<HashMap<i64, Arc<CookieRequest>>>);

impl CookieRequests {
    pub(crate) fn begin(
        &self,
        id: i64,
        origin: String,
        access: Option<AccessGuard>,
        writer: OwnedMutexGuard<()>,
    ) -> Result<(Arc<CookieRequest>, CookieReply), String> {
        let epoch = access.as_ref().map(AccessGuard::epoch).transpose()?;
        let (result, receive) = mpsc::sync_channel(1);
        let request = Arc::new(CookieRequest {
            origin,
            access,
            epoch,
            cancelled: AtomicBool::new(false),
            _writer: writer,
            result,
        });
        self.0
            .lock()
            .map_err(|_| "Android cookie state is unavailable")?
            .insert(id, Arc::clone(&request));
        Ok((request, receive))
    }

    pub(crate) fn current(&self, id: i64) -> bool {
        self.0.lock().is_ok_and(|requests| {
            requests
                .get(&id)
                .is_some_and(|request| request.check().is_ok())
        })
    }

    pub(crate) fn finish(&self, id: i64, result: Result<(), String>) {
        let request = match self.0.lock() {
            Ok(mut requests) => requests.remove(&id),
            Err(_) => return,
        };
        if let Some(request) = request {
            let result = result.and_then(|()| request.check());
            let _ = request.result.try_send(result);
        }
    }
}

impl CookieRequest {
    pub(crate) fn wait(&self, receive: CookieReply, timeout: Duration) -> Result<(), String> {
        let result = receive
            .recv_timeout(timeout)
            .map_err(|_| "Session cookie confirmation timed out".to_string());
        self.cancelled.store(true, Ordering::Release);
        result?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caller_timeout_keeps_writer_until_native_completion() {
        let requests = CookieRequests::default();
        let writer = Arc::new(tokio::sync::Mutex::new(()));
        let (request, receive) = requests
            .begin(
                1,
                "https://example.test".into(),
                None,
                Arc::clone(&writer).try_lock_owned().unwrap(),
            )
            .unwrap();
        assert!(requests.current(1));
        assert!(request.wait(receive, Duration::ZERO).is_err());
        drop(request);
        assert!(!requests.current(1));
        assert!(
            Arc::clone(&writer).try_lock_owned().is_err(),
            "timed-out native write still owns this origin"
        );
        requests.finish(1, Ok(()));
        assert!(Arc::clone(&writer).try_lock_owned().is_ok());
        assert!(!requests.current(1));
    }

    #[test]
    fn completion_is_once_and_does_not_release_another_request() {
        let requests = CookieRequests::default();
        let first = Arc::new(tokio::sync::Mutex::new(()));
        let second = Arc::new(tokio::sync::Mutex::new(()));
        let (request, receive) = requests
            .begin(
                1,
                "https://first.test".into(),
                None,
                first.try_lock_owned().unwrap(),
            )
            .unwrap();
        let (other, _) = requests
            .begin(
                2,
                "https://second.test".into(),
                None,
                Arc::clone(&second).try_lock_owned().unwrap(),
            )
            .unwrap();
        requests.finish(1, Err("native rejection".into()));
        requests.finish(1, Ok(()));
        assert_eq!(
            request.wait(receive, Duration::ZERO).unwrap_err(),
            "native rejection"
        );
        drop(other);
        assert!(requests.current(2));
        assert!(Arc::clone(&second).try_lock_owned().is_err());
        requests.finish(2, Ok(()));
        assert!(second.try_lock_owned().is_ok());
    }

    #[test]
    fn successful_callback_releases_writer_after_caller_returns() {
        let requests = CookieRequests::default();
        let writer = Arc::new(tokio::sync::Mutex::new(()));
        let (request, receive) = requests
            .begin(
                1,
                "https://example.test".into(),
                None,
                Arc::clone(&writer).try_lock_owned().unwrap(),
            )
            .unwrap();
        requests.finish(1, Ok(()));
        assert!(request.wait(receive, Duration::ZERO).is_ok());
        drop(request);
        assert!(writer.try_lock_owned().is_ok());
    }
}

//! One host lookup at a time. A deadline bounds waiting, not the OS call:
//! `getaddrinfo` cannot be cancelled, so a timed-out task stays owned until
//! it returns and no replacement lookup runs beside it.

use std::future::{pending, Future};
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use tokio::task::JoinHandle;

use crate::clock::Instant;
use crate::config::Endpoint;
use crate::noise::REKEY_TIMEOUT;

pub(crate) const RESOLVE_TIMEOUT: Duration = Duration::from_secs(10);
type LookupFuture = Pin<Box<dyn Future<Output = io::Result<Vec<SocketAddr>>> + Send>>;
pub(crate) type Lookup = Arc<dyn Fn(Endpoint) -> LookupFuture + Send + Sync>;

pub(crate) struct Resolver {
    name: Endpoint,
    lookup: Lookup,
    task: Option<JoinHandle<io::Result<Vec<SocketAddr>>>>,
    last_attempt: Option<Instant>,
    deadline: Option<tokio::time::Instant>,
}

impl Resolver {
    pub(crate) fn new(name: Endpoint) -> Self {
        Self::with_lookup(name, Arc::new(|name| Box::pin(resolve(name))))
    }

    pub(crate) fn with_lookup(name: Endpoint, lookup: Lookup) -> Self {
        Self {
            name,
            lookup,
            task: None,
            last_attempt: None,
            deadline: None,
        }
    }

    /// Start a lookup, unless one is outstanding or the last one started
    /// less than `REKEY_TIMEOUT` ago.
    pub(crate) fn start(&mut self) {
        if self.task.is_some()
            || self
                .last_attempt
                .is_some_and(|at| at.elapsed() < REKEY_TIMEOUT)
        {
            return;
        }
        self.spawn_lookup();
    }

    fn spawn_lookup(&mut self) {
        self.last_attempt = Some(Instant::now());
        self.deadline = Some(tokio::time::Instant::now() + RESOLVE_TIMEOUT);
        let lookup = self.lookup.clone();
        let name = self.name.clone();
        self.task = Some(tokio::spawn(lookup(name)));
    }

    /// Request a lookup for a refresh even when the last lookup is fresh.
    /// A name can move within the ordinary initiation freshness window.
    pub(crate) fn start_for_refresh(&mut self) {
        if self.task.is_none() {
            self.spawn_lookup();
        }
    }

    /// When the outstanding lookup stops being waited for; `None` without
    /// one, or once it has timed out.
    pub(crate) fn deadline(&self) -> Option<tokio::time::Instant> {
        self.deadline
    }

    /// The deadline passed: stop waiting, keep owning the lookup.
    pub(crate) fn timed_out(&mut self) {
        self.deadline = None;
    }

    /// A lookup outlived its deadline and still holds the OS call, so no
    /// other lookup can start until it returns.
    pub(crate) fn stalled(&self) -> bool {
        self.task.is_some() && self.deadline.is_none()
    }

    pub(crate) async fn completed(&mut self) -> io::Result<Vec<SocketAddr>> {
        let Some(task) = &mut self.task else {
            return pending().await;
        };
        let result = task.await;
        self.task = None;
        self.deadline = None;
        let addresses = result.unwrap_or_else(|e| Err(io::Error::other(e)))?;
        if addresses.is_empty() {
            return Err(io::Error::new(io::ErrorKind::NotFound, "no usable address"));
        }
        Ok(addresses)
    }
}

impl Drop for Resolver {
    fn drop(&mut self) {
        if let Some(task) = &self.task {
            task.abort();
        }
    }
}

pub(crate) async fn deadline(at: Option<tokio::time::Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => pending().await,
    }
}

async fn resolve(endpoint: Endpoint) -> io::Result<Vec<SocketAddr>> {
    Ok(
        tokio::net::lookup_host((endpoint.host.as_str(), endpoint.port))
            .await?
            .collect(),
    )
}

#[cfg(test)]
mod refresh_tests {
    use super::*;
    use tokio::sync::{mpsc, oneshot};

    #[tokio::test]
    async fn refresh_lookup_bypasses_freshness_but_never_overlaps() {
        let (queries, mut received) = mpsc::unbounded_channel::<oneshot::Sender<()>>();
        let lookup: Lookup = Arc::new(move |_| {
            let (done, wait) = oneshot::channel();
            queries.send(done).unwrap();
            Box::pin(async move {
                wait.await.unwrap();
                Ok(vec!["127.0.0.1:1234".parse().unwrap()])
            })
        });
        let mut resolver = Resolver::with_lookup(
            Endpoint {
                host: "peer.test".into(),
                port: 1234,
            },
            lookup,
        );
        resolver.start();
        received.recv().await.unwrap().send(()).unwrap();
        resolver.completed().await.unwrap();
        resolver.start();
        tokio::task::yield_now().await;
        assert!(
            received.try_recv().is_err(),
            "ordinary start keeps the throttle"
        );
        resolver.start_for_refresh();
        let in_flight = tokio::time::timeout(crate::testing::WAIT, received.recv())
            .await
            .unwrap()
            .unwrap();
        resolver.start_for_refresh();
        tokio::task::yield_now().await;
        assert!(
            received.try_recv().is_err(),
            "refresh reuses the in-flight lookup"
        );
        in_flight.send(()).unwrap();
        resolver.completed().await.unwrap();
        resolver.start();
        tokio::task::yield_now().await;
        assert!(
            received.try_recv().is_err(),
            "ordinary start remains throttled"
        );
    }
}

//! Devserver-side registry: what a tunnel is while it exists.
//!
//! A registration lives exactly as long as the foreground `cs tunnel` that
//! created it. The control-socket handler holds a [`Registration`]; its guard
//! drop is the single teardown path, so every way that handler can end (a
//! clean Ctrl-C, a killed client, a panic unwinding the task) closes the
//! tunnel the same way. Nothing here is persisted: a devserver restart takes
//! every tunnel with it, which is the same lifetime the terminals themselves
//! have.
//!
//! ## What is bounded, and what is not
//!
//! Live tunnels are capped where they are admitted: [`TunnelRegistry::admit`]
//! takes the caller's cap and admits a whole command's tunnels under one lock,
//! so two commands racing against the cap cannot interleave past it. The
//! registry holds no number of its own; the devserver captures the cap from
//! its configuration per tenant. The number of connections one tunnel carries
//! is not capped, and the bytes are unmetered. A busy tunnel therefore
//! competes with the session that opened it, which is worth knowing before
//! pushing bulk traffic through one:
//!
//! - On a gateway-attached devserver every data socket is one more yamux
//!   substream on the SAME h2 session that carries the terminal's own
//!   WebSocket, so tunnel traffic contends for that session's flow-control
//!   window directly against the terminal. The session admits 256 substreams
//!   and the devserver serves 128 concurrent inbound, so enough tunnel
//!   connections can also starve ordinary requests.
//! - On both ends the bridges run on the same tokio runtime as the rest of the
//!   process: the devserver's PTY and watcher work, and the desktop's window
//!   feeds and IPC.
//!
//! TODO: cap per-tunnel connections here, where a tunnel is admitted, and
//! account the bytes a tunnel moves.
//!
//! ## A dropped control socket is fatal, which the gateway path outgrows
//!
//! Losing the control socket of the app that answered fails the blocked
//! `cs tunnel` immediately (one that leaves before it answers leaves the
//! tunnel to the next app that dials). That matches a directly attached
//! desktop, where the socket drops only if the desktop really went away. It
//! does not match a gateway-attached one: those browser sessions expire
//! absolutely (an hour at most) and are revocable, and the proxy force-closes
//! bridged WebSockets on both, so a long-lived gateway tunnel dies mid-flight
//! through no fault of either end.
//!
//! TODO: hold a registration through a grace window instead of failing at
//! once, and let the desktop redial by tunnel id to resume it. That makes the
//! tunnel id a resumable credential, so it lands with the authority question
//! on the routes (see `require_owner_app` in chan-server), not before it.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use tokio::sync::{oneshot, watch};

use crate::spec::TunnelSpec;

/// What the desktop reported when it answered the trigger.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadyReport {
    /// The listener is up at this authority (already resolved, so a port-0
    /// request reads back as the port the OS picked).
    Ready { bound: String },
    /// The listener never came up.
    Failed { message: String },
}

#[derive(Debug)]
struct Entry {
    devserver_port: u16,
    /// Fires once, when the desktop's control socket sends its first frame.
    ready_tx: Option<oneshot::Sender<ReadyReport>>,
    /// Fires when the control socket that answered goes away, so a blocked
    /// `cs tunnel` learns its app died instead of hanging. One that leaves
    /// before its first frame leaves the tunnel to the next app that dials.
    gone_tx: Option<oneshot::Sender<()>>,
    /// Set when the registration is dropped: the control socket observes this
    /// and sends a `Close` frame before hanging up.
    close_tx: watch::Sender<Option<String>>,
    /// A control socket is currently attached. Guards against a second desktop
    /// racing onto the same tunnel id.
    control_attached: bool,
    /// The desktop answered `Ready`, so data sockets may now attach.
    live: bool,
    metrics: Option<chan_metrics::Guard<'static>>,
}

/// All tunnels a devserver process is currently serving.
#[derive(Debug, Default)]
pub struct TunnelRegistry {
    inner: Mutex<HashMap<String, Entry>>,
}

/// The control-socket handler's handle on one tunnel. Dropping it deregisters
/// the tunnel and signals any attached control socket to close.
#[derive(Debug)]
pub struct Registration {
    pub tunnel_id: String,
    /// Resolves when the desktop answers the trigger.
    pub ready: oneshot::Receiver<ReadyReport>,
    /// Resolves if the app that answered later disappears.
    pub desktop_gone: oneshot::Receiver<()>,
    registry: Arc<TunnelRegistry>,
}

impl Drop for Registration {
    fn drop(&mut self) {
        self.registry.deregister(&self.tunnel_id);
    }
}

/// A control socket's view of its tunnel: watch for the close signal, report
/// the desktop's first frame, and deregister on the way out.
#[derive(Debug)]
pub struct ControlAttach {
    pub tunnel_id: String,
    /// Yields `Some(reason)` when the foreground command ended.
    pub close: watch::Receiver<Option<String>>,
    registry: Arc<TunnelRegistry>,
    detached: bool,
}

impl ControlAttach {
    /// Record the desktop's first frame. Returns false when the tunnel is
    /// already gone or already answered.
    pub fn report(&self, report: ReadyReport) -> bool {
        self.registry.report(&self.tunnel_id, report)
    }

    /// Detach cleanly: the socket closed because the tunnel ended, so the
    /// blocked `cs` must NOT be told its desktop died.
    pub fn detach_quietly(mut self) {
        self.detached = true;
        self.registry.detach_control(&self.tunnel_id, false);
    }
}

impl Drop for ControlAttach {
    fn drop(&mut self) {
        if !self.detached {
            self.registry.detach_control(&self.tunnel_id, true);
        }
    }
}

/// Why a control or data socket could not attach. These are the refusals the
/// route turns into HTTP statuses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttachError {
    /// No such tunnel: never registered, its `cs tunnel` already ended, or
    /// the app that answered it has left.
    Unknown,
    /// A control socket is already attached to this tunnel.
    AlreadyAttached,
    /// A data socket arrived before the desktop reported a live listener.
    NotLive,
}

impl std::fmt::Display for AttachError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            AttachError::Unknown => "no such tunnel",
            AttachError::AlreadyAttached => "tunnel already has a control connection",
            AttachError::NotLive => "tunnel is not live",
        })
    }
}

/// Why a command's tunnels were not admitted: together with the tunnels
/// already live they would exceed the host's cap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CapExceeded {
    pub requested: usize,
    pub live: usize,
    pub max_live: usize,
}

impl std::fmt::Display for CapExceeded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "tunnel limit reached: {} requested, {} live, {} allowed",
            self.requested, self.live, self.max_live
        )
    }
}

impl std::error::Error for CapExceeded {}

impl TunnelRegistry {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Register `tunnel_id` for `spec` with no cap. The caller mints the id
    /// and must make it unguessable: it is the only thing naming this tunnel
    /// on the two WebSocket paths.
    pub fn register(
        self: &Arc<Self>,
        tunnel_id: impl Into<String>,
        spec: &TunnelSpec,
    ) -> Registration {
        let mut map = self.inner.lock().expect("tunnel registry poisoned");
        self.insert_locked(&mut map, tunnel_id.into(), spec)
    }

    /// Register every tunnel of one command, or none of them: with `live`
    /// tunnels already registered, the command is admitted only when
    /// `live + tunnels.len() <= max_live`, checked and applied under one lock
    /// so two commands racing against the cap cannot interleave past it. The
    /// returned guards are in the order given.
    pub fn admit(
        self: &Arc<Self>,
        max_live: usize,
        tunnels: Vec<(String, TunnelSpec)>,
    ) -> Result<Vec<Registration>, CapExceeded> {
        let mut map = self.inner.lock().expect("tunnel registry poisoned");
        let live = map.len();
        let requested = tunnels.len();
        if live.saturating_add(requested) > max_live {
            return Err(CapExceeded {
                requested,
                live,
                max_live,
            });
        }
        Ok(tunnels
            .into_iter()
            .map(|(tunnel_id, spec)| self.insert_locked(&mut map, tunnel_id, &spec))
            .collect())
    }

    fn insert_locked(
        self: &Arc<Self>,
        map: &mut HashMap<String, Entry>,
        tunnel_id: String,
        spec: &TunnelSpec,
    ) -> Registration {
        let (ready_tx, ready) = oneshot::channel();
        let (gone_tx, desktop_gone) = oneshot::channel();
        let (close_tx, _close_rx) = watch::channel(None);
        map.insert(
            tunnel_id.clone(),
            Entry {
                devserver_port: spec.devserver_port,
                ready_tx: Some(ready_tx),
                gone_tx: Some(gone_tx),
                close_tx,
                control_attached: false,
                live: false,
                metrics: None,
            },
        );
        Registration {
            tunnel_id,
            ready,
            desktop_gone,
            registry: self.clone(),
        }
    }

    /// Attach the one control socket a tunnel may have.
    pub fn attach_control(self: &Arc<Self>, tunnel_id: &str) -> Result<ControlAttach, AttachError> {
        let mut map = self.inner.lock().expect("tunnel registry poisoned");
        let entry = map.get_mut(tunnel_id).ok_or(AttachError::Unknown)?;
        if entry.control_attached {
            return Err(AttachError::AlreadyAttached);
        }
        // An app answered and has left: the tunnel is over, as `state` says.
        if entry.ready_tx.is_none() {
            return Err(AttachError::Unknown);
        }
        entry.control_attached = true;
        Ok(ControlAttach {
            tunnel_id: tunnel_id.to_string(),
            close: entry.close_tx.subscribe(),
            registry: self.clone(),
            detached: false,
        })
    }

    /// The port a data socket for this tunnel should dial on loopback. `Err`
    /// when the tunnel is unknown or has not reported a live listener, so a
    /// stale or forged id never causes a dial.
    pub fn dial_port(&self, tunnel_id: &str) -> Result<u16, AttachError> {
        let map = self.inner.lock().expect("tunnel registry poisoned");
        let entry = map.get(tunnel_id).ok_or(AttachError::Unknown)?;
        if !entry.live {
            return Err(AttachError::NotLive);
        }
        Ok(entry.devserver_port)
    }

    /// Where `tunnel_id` stands, as [`crate::wire::STATE_PATH`] answers it.
    pub fn state(&self, tunnel_id: &str) -> crate::wire::TunnelState {
        let map = self.inner.lock().expect("tunnel registry poisoned");
        match map.get(tunnel_id) {
            None => crate::wire::TunnelState::Ended,
            Some(entry) if entry.control_attached => crate::wire::TunnelState::Held,
            // A control socket reported its first frame and has left: no app
            // can answer any more, and the tunnel is on its way out.
            Some(entry) if entry.ready_tx.is_none() => crate::wire::TunnelState::Ended,
            Some(_) => crate::wire::TunnelState::Waiting,
        }
    }

    pub fn len(&self) -> usize {
        self.inner.lock().expect("tunnel registry poisoned").len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn report(&self, tunnel_id: &str, report: ReadyReport) -> bool {
        let mut map = self.inner.lock().expect("tunnel registry poisoned");
        let Some(entry) = map.get_mut(tunnel_id) else {
            return false;
        };
        let Some(tx) = entry.ready_tx.take() else {
            return false;
        };
        if matches!(report, ReadyReport::Ready { .. }) {
            entry.live = true;
            entry.metrics = Some(chan_metrics::REVERSE_LISTENERS.enter());
        }
        tx.send(report).is_ok()
    }

    fn detach_control(&self, tunnel_id: &str, notify_gone: bool) {
        let mut map = self.inner.lock().expect("tunnel registry poisoned");
        let Some(entry) = map.get_mut(tunnel_id) else {
            return;
        };
        entry.control_attached = false;
        entry.live = false;
        entry.metrics = None;
        if notify_gone && entry.ready_tx.is_none() {
            if let Some(tx) = entry.gone_tx.take() {
                let _ = tx.send(());
            }
        }
    }

    fn deregister(&self, tunnel_id: &str) {
        let entry = self
            .inner
            .lock()
            .expect("tunnel registry poisoned")
            .remove(tunnel_id);
        if let Some(entry) = entry {
            // Wake the control socket so it can send a Close frame. The
            // receiver may already be gone; that just means the desktop went
            // first.
            let _ = entry.close_tx.send(Some(
                crate::wire::TunnelEnd::ClientGone
                    .close_reason()
                    .to_string(),
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spec::{parse_spec, Proto};

    fn spec() -> TunnelSpec {
        parse_spec("8080:3000", Proto::Tcp).unwrap()
    }

    #[tokio::test]
    async fn a_tunnels_state_follows_its_registration_and_its_control_socket() {
        use crate::wire::TunnelState;
        let registry = TunnelRegistry::new();
        assert_eq!(registry.state("tun-1"), TunnelState::Ended);
        let registration = registry.register("tun-1", &spec());
        assert_eq!(registry.state("tun-1"), TunnelState::Waiting);
        let _attach = registry.attach_control("tun-1").unwrap();
        assert_eq!(registry.state("tun-1"), TunnelState::Held);
        drop(registration);
        assert_eq!(registry.state("tun-1"), TunnelState::Ended);

        // A control socket that leaves before its first frame leaves the
        // tunnel to the next app; one that has answered leaves it ended.
        let _registration = registry.register("tun-2", &spec());
        drop(registry.attach_control("tun-2").unwrap());
        assert_eq!(registry.state("tun-2"), TunnelState::Waiting);
        let attach = registry.attach_control("tun-2").unwrap();
        assert!(attach.report(ReadyReport::Ready {
            bound: "127.0.0.1:8080".into()
        }));
        assert_eq!(registry.state("tun-2"), TunnelState::Held);
        drop(attach);
        assert_eq!(registry.state("tun-2"), TunnelState::Ended);
    }

    #[tokio::test]
    async fn only_the_app_that_answered_ends_a_tunnel_by_leaving() {
        let registry = TunnelRegistry::new();
        let mut registration = registry.register("tun-2", &spec());
        drop(registry.attach_control("tun-2").unwrap());
        assert!(
            registration.desktop_gone.try_recv().is_err(),
            "a socket that never answered ended the tunnel"
        );
        let attach = registry.attach_control("tun-2").unwrap();
        assert!(attach.report(ReadyReport::Ready {
            bound: "127.0.0.1:8080".into()
        }));
        drop(attach);
        assert!(registration.desktop_gone.try_recv().is_ok());
        assert!(matches!(
            registry.attach_control("tun-2"),
            Err(AttachError::Unknown)
        ));
    }

    #[tokio::test]
    async fn a_ready_report_unblocks_the_waiter_and_opens_the_data_path() {
        let registry = TunnelRegistry::new();
        let mut reg = registry.register("tun-1", &spec());
        // Before the desktop answers, a data socket must not cause a dial.
        assert_eq!(registry.dial_port("tun-1"), Err(AttachError::NotLive));

        let attach = registry.attach_control("tun-1").unwrap();
        assert!(attach.report(ReadyReport::Ready {
            bound: "127.0.0.1:8080".into()
        }));
        assert_eq!(
            reg.ready.try_recv().unwrap(),
            ReadyReport::Ready {
                bound: "127.0.0.1:8080".into()
            }
        );
        assert_eq!(registry.dial_port("tun-1"), Ok(3000));
    }

    #[tokio::test]
    async fn a_failed_report_never_opens_the_data_path() {
        let registry = TunnelRegistry::new();
        let mut reg = registry.register("tun-2", &spec());
        let attach = registry.attach_control("tun-2").unwrap();
        assert!(attach.report(ReadyReport::Failed {
            message: "address already in use".into()
        }));
        assert!(matches!(
            reg.ready.try_recv().unwrap(),
            ReadyReport::Failed { .. }
        ));
        assert_eq!(registry.dial_port("tun-2"), Err(AttachError::NotLive));
    }

    #[tokio::test]
    async fn dropping_the_registration_closes_the_control_socket_and_forgets_the_tunnel() {
        let registry = TunnelRegistry::new();
        let reg = registry.register("tun-3", &spec());
        let mut attach = registry.attach_control("tun-3").unwrap();
        assert_eq!(registry.len(), 1);

        drop(reg);
        attach.close.changed().await.unwrap();
        assert_eq!(
            attach.close.borrow().clone(),
            Some("cs tunnel exited".to_string())
        );
        assert!(registry.is_empty());
        assert_eq!(registry.dial_port("tun-3"), Err(AttachError::Unknown));
    }

    #[tokio::test]
    async fn a_dropped_control_socket_tells_the_blocked_command_its_desktop_died() {
        let registry = TunnelRegistry::new();
        let mut reg = registry.register("tun-4", &spec());
        let attach = registry.attach_control("tun-4").unwrap();
        attach.report(ReadyReport::Ready {
            bound: "127.0.0.1:8080".into(),
        });
        drop(attach);

        reg.desktop_gone.try_recv().expect("desktop-gone fired");
        // The data path closes with it, and no app can dial back in.
        assert_eq!(registry.dial_port("tun-4"), Err(AttachError::NotLive));
    }

    #[tokio::test]
    async fn an_orderly_detach_does_not_report_the_desktop_as_dead() {
        let registry = TunnelRegistry::new();
        let mut reg = registry.register("tun-5", &spec());
        let attach = registry.attach_control("tun-5").unwrap();
        // Answered first, so a plain drop would report the app as gone.
        assert!(attach.report(ReadyReport::Ready {
            bound: "127.0.0.1:8080".into()
        }));
        attach.detach_quietly();
        assert!(reg.desktop_gone.try_recv().is_err());
    }

    #[test]
    fn only_one_control_socket_may_attach() {
        let registry = TunnelRegistry::new();
        let _reg = registry.register("tun-6", &spec());
        let _first = registry.attach_control("tun-6").unwrap();
        assert_eq!(
            registry.attach_control("tun-6").unwrap_err(),
            AttachError::AlreadyAttached
        );
    }

    #[test]
    fn an_unknown_tunnel_id_attaches_to_nothing() {
        let registry = TunnelRegistry::new();
        assert_eq!(
            registry.attach_control("tun-nope").unwrap_err(),
            AttachError::Unknown
        );
        assert_eq!(registry.dial_port("tun-nope"), Err(AttachError::Unknown));
    }

    /// Only a socket that never answered frees the slot; once an app has
    /// answered, its leaving ends the tunnel.
    #[test]
    fn a_detached_control_socket_frees_the_slot_for_a_reconnect() {
        let registry = TunnelRegistry::new();
        let _reg = registry.register("tun-7", &spec());
        let first = registry.attach_control("tun-7").unwrap();
        drop(first);
        assert!(registry.attach_control("tun-7").is_ok());
    }

    #[test]
    fn a_command_is_admitted_whole_or_not_at_all_under_the_cap() {
        let registry = TunnelRegistry::new();
        let group = |ids: &[&str]| -> Vec<(String, TunnelSpec)> {
            ids.iter().map(|id| (id.to_string(), spec())).collect()
        };
        let first = registry.admit(3, group(&["a", "b"])).expect("two of three");
        assert_eq!(first.len(), 2);
        assert_eq!(registry.len(), 2);

        // Two more would make four: refused whole, naming every count, and
        // nothing of the refused command is registered.
        let refused = registry.admit(3, group(&["c", "d"])).unwrap_err();
        assert_eq!(
            refused,
            CapExceeded {
                requested: 2,
                live: 2,
                max_live: 3,
            }
        );
        assert_eq!(registry.len(), 2);
        assert!(registry.attach_control("c").is_err());
        assert_eq!(
            refused.to_string(),
            "tunnel limit reached: 2 requested, 2 live, 3 allowed"
        );

        // One more fits exactly; the guards come back in the order given.
        let third = registry
            .admit(3, group(&["c"]))
            .expect("exactly at the cap");
        assert_eq!(third[0].tunnel_id, "c");
        assert_eq!(registry.len(), 3);

        // Ending the first command frees its two slots at once.
        drop(first);
        assert_eq!(registry.len(), 1);
        let again = registry.admit(3, group(&["e", "f"])).expect("slots freed");
        assert_eq!(again.len(), 2);
        assert_eq!(registry.len(), 3);

        // A cap of zero admits no tunnel; only a command of none fits it, and
        // only while nothing is live.
        assert!(registry.admit(0, group(&["g"])).is_err());
        assert!(registry.admit(0, Vec::new()).is_err());
        drop(third);
        drop(again);
        assert!(registry.admit(0, Vec::new()).unwrap().is_empty());
        assert!(registry.admit(0, group(&["g"])).is_err());
    }
}

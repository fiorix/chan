//! Live co-editing document sessions: the `/api/doc/ws` WebSocket route.
//!
//! One duplex socket per (editor mount, document) attachment, modeled on
//! the terminal route rather than the tenant-wide `/ws` broadcast: doc
//! traffic is keystroke-scale and per-path, and a lost or reordered frame
//! permanently desyncs a peer, so every attachment gets its own lossless
//! per-socket FIFO. chan-server is the central authority in the
//! `@codemirror/collab` update-log model: clients push `{version,
//! updates}`, the authority accepts a push only at a matching version
//! (a stale push rebases client-side and retries), and never transforms.
//!
//! Every accepted upgrade opens with a `hello` frame, sent before the
//! session is attached. The snapshot or the catch-up follows it, or the
//! `error` frame of a dial this route refuses.
//!
//! A version counts the updates of one session object, and a path gets a
//! new object whenever its session is built again: after the reaper dropped
//! a clean one, and after a restart. Every versioned frame therefore names
//! its object by `epoch`, an opaque id minted with the object and never
//! stored. A client names the id it holds beside the version it resumes
//! from and on each push, so a number is never read against an object that
//! did not issue it. The field is optional in both directions. A resume
//! that names none gets a snapshot, which a client of the previous release,
//! which names none, takes as it takes any; a push or a write that names
//! none is judged as the previous release judges it.
//!
//! The frame enums below ARE the wire contract the SPA's docSync layer
//! builds against; the serde tests in this module pin every tag, field
//! name, and shape. Change a pin only together with the client.

use std::sync::atomic::Ordering;
use std::sync::Arc;

use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::State;
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};

use crate::doc_sessions::changes::{ApplyError, UpdateJson};
use crate::doc_sessions::{AttachError, PushError, Resume};
use crate::extract::Query;
use crate::routes::files::FileRoot;
use crate::signal::now_unix_secs;
use crate::state::AppState;

/// Query parameters for `GET /api/doc/ws`.
#[derive(Debug, Deserialize)]
pub struct DocQuery {
    h: Option<String>,
    /// Workspace-relative POSIX path of the document to attach.
    path: String,
    /// The attaching window's `window_id`. Presence only: it labels this
    /// attachment's cursor via the session roster. Collab identity is the
    /// per-attachment `clientID` inside `push` frames, never `w` (two
    /// panes of one window may attach the same doc).
    w: String,
    /// Reconnect hint: the client's confirmed version. At or above the
    /// session's log base it earns an incremental `updates` catch-up;
    /// below the base or absent it earns a fresh `snapshot`.
    version: Option<u64>,
    /// The id of the session object `version` was read from. Another
    /// object's id earns a `snapshot` whatever the version; this object's
    /// id makes the incremental answer open with an `updates` frame, empty
    /// when the client is current. Read only beside `version`.
    #[serde(default)]
    epoch: Option<String>,
    /// The file root the dial names. A session serves the workspace root
    /// alone, as `names_another_root` says.
    #[serde(default)]
    root: Option<FileRoot>,
    /// A draft's lifetime id. Carrying one names the draft root.
    #[serde(default)]
    draft_id: Option<String>,
}

/// Whether a tag names a file root other than the workspace's: a root that
/// is not `workspace`, or a draft's id with or without a root. The session
/// registries are keyed by a bare path and a draft's path can spell a user
/// file's, so a caller that names another root is refused before a registry
/// is asked for the path.
pub(crate) fn names_another_root(root: Option<FileRoot>, draft_id: Option<&str>) -> bool {
    draft_id.is_some() || !matches!(root, None | Some(FileRoot::Workspace))
}

/// The sentence of the error frame a dial hears when it names another file
/// root.
const WORKSPACE_FILES_ONLY: &str = "document sessions serve workspace files only: \
     a draft is read and written through /api/fs with root=draft";

#[derive(Debug, Deserialize)]
#[serde(tag = "type")]
enum ClientFrame {
    /// Submit local updates on top of `version` (the client's confirmed
    /// version). Accepted only when it matches the authority's current
    /// version. ONE push in flight per client at a time. Update entries
    /// are `{clientID, changes}` (`doc_sessions::changes::UpdateJson`,
    /// which tolerates and drops a client `effects` field): the
    /// ChangeSet section grammar is enforced by that type's serde, so a
    /// malformed `changes` fails the frame decode and the error+close
    /// path fires before the session is ever touched. `epoch` names the
    /// session object the client believes it pushes into: another
    /// object's id is refused with the `wrong-epoch` error and nothing is
    /// applied.
    #[serde(rename = "push")]
    Push {
        version: u64,
        #[serde(default)]
        epoch: Option<String>,
        updates: Vec<UpdateJson>,
    },
    /// Explicit catch-up request from `version`. `epoch` is read as on a
    /// resume: another object's id is answered with a snapshot.
    #[serde(rename = "pull")]
    Pull {
        version: u64,
        #[serde(default)]
        epoch: Option<String>,
    },
    /// Local selection moved. UTF-16 doc offsets, client-throttled; the
    /// server clamps, stamps the current version, and fans to the other
    /// attachments without rebasing.
    #[serde(rename = "cursor")]
    Cursor { anchor: u64, head: u64 },
}

/// A peer cursor as other attachments see it. `id` is the server attach
/// id, NOT the window id (two panes of one window may attach the same
/// doc); `w` is the owning window, resolved to a display name through the
/// session roster; `version` is the doc version the offsets were stamped
/// against.
#[derive(Debug, Serialize)]
pub(crate) struct PeerCursor {
    pub(crate) id: u64,
    pub(crate) w: String,
    pub(crate) anchor: u64,
    pub(crate) head: u64,
    pub(crate) version: u64,
}

#[derive(Debug, Serialize)]
#[serde(tag = "type")]
pub(crate) enum ServerFrame {
    /// The first message of every accepted upgrade, sent before the
    /// session is attached. The page counts any frame it can parse as its
    /// socket's first and stops its attach timer there, so a snapshot that
    /// takes long to build or to send is not read as a dial that failed.
    /// The frame carries nothing else.
    #[serde(rename = "hello")]
    Hello,
    /// Full document state: answers an attach without a usable
    /// `?version=`, and any hard resync. `mtime_ns` is the
    /// flushed-to-disk CAS token as a decimal string (the `/api/fs`
    /// convention: nanosecond epoch timestamps overflow JS number
    /// precision), null when the disk state is unknown. `size` is the
    /// saved file size paired with that token, omitted when unknown.
    /// `conflicted` mirrors the retained disk-conflict state so a fresh attach can
    /// surface the resolve UI immediately. `epoch` names the session
    /// object `version` counts in, here and on the three frames below.
    #[serde(rename = "snapshot")]
    Snapshot {
        path: String,
        version: u64,
        epoch: String,
        doc: String,
        dirty: bool,
        conflicted: bool,
        /// While `conflicted`, the disk side of the conflict the session
        /// holds: the file's time as a decimal string, or null where that
        /// side is a gone file. Absent otherwise. As a read's field of the
        /// same name; an overwrite names it back as `disk_mtime_ns`.
        #[serde(skip_serializing_if = "Option::is_none")]
        conflict_disk_mtime_ns: Option<Option<String>>,
        /// While `conflicted`, the name of that disk side: an opaque string
        /// that moves whenever the side's bytes or its time do. Absent
        /// otherwise. As a read's field of the same name; an overwrite names
        /// it back as `disk_side`.
        #[serde(skip_serializing_if = "Option::is_none")]
        conflict_disk_side: Option<String>,
        mtime_ns: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        size: Option<u64>,
        cursors: Vec<PeerCursor>,
    },
    /// Committed updates, broadcast to every attachment INCLUDING the
    /// sender: the own-clientID echo is the sender's confirmation
    /// (standard `@codemirror/collab` pattern). `version` is the base the
    /// first update applies to; each socket sees strictly increasing,
    /// gapless versions. A resume that named this object's id is answered
    /// with one of these first, with no update in it when the client is
    /// current: it is the frame that says which object answers.
    #[serde(rename = "updates")]
    Updates {
        version: u64,
        epoch: String,
        updates: Vec<UpdateJson>,
    },
    /// The in-flight push committed; `version` is the authority version
    /// after the commit.
    #[serde(rename = "push-ok")]
    PushOk { version: u64, epoch: String },
    /// The in-flight push's base version did not match; `version` is the
    /// authority's current version. The missed `updates` frames are
    /// already in flight on this same socket: rebase through them and
    /// re-push.
    #[serde(rename = "push-stale")]
    PushStale { version: u64, epoch: String },
    /// A peer's cursor moved. Same fields as a `snapshot.cursors` entry.
    #[serde(rename = "cursor")]
    Cursor {
        id: u64,
        w: String,
        anchor: u64,
        head: u64,
        version: u64,
    },
    /// A peer detached; drop its cursor.
    #[serde(rename = "cursor-gone")]
    CursorGone { id: u64 },
    /// The authority flushed to disk (`dirty: false` plus the fresh
    /// `mtime_ns` token and saved file `size`) or repeatedly failed to
    /// (an `error` message; the session stays live and the content is safe
    /// in memory and in every client). Clients stamp `savedMtimeNs` from
    /// `mtime_ns`: that token keeps the classic autosave CAS correct after
    /// a degradation.
    #[serde(rename = "flush")]
    Flush {
        dirty: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        mtime_ns: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        size: Option<u64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    /// The session entered (`active: true`) or left (`active: false`)
    /// retained disk-conflict state: an external disk write and live
    /// edits diverged irreconcilably, the authority paused flushing,
    /// and both sides are held for explicit resolution through
    /// `/api/session-conflicts/resolve`. A retained-side refresh (the
    /// disk moved again mid-conflict, its bytes or its time alone)
    /// re-announces with `active: true`. `disk_mtime_ns` is the retained
    /// disk token, same encoding as `mtime_ns` elsewhere: the time an
    /// overwrite names. `disk_side`, on an `active: true` frame alone, is
    /// the retained side's name, which an overwrite names back: an opaque
    /// string that moves whenever the side's bytes or its time do, so it
    /// tells apart two sides at one time.
    #[serde(rename = "conflict")]
    Conflict {
        active: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        disk_mtime_ns: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        disk_side: Option<String>,
    },
    /// The file vanished on disk. The client routes into its
    /// missing-file machinery; the server keeps the session but stops
    /// flushing and takes no push until a file is back at the path (a
    /// deliberate delete is never resurrected).
    #[serde(rename = "removed")]
    Removed,
    /// Protocol error (malformed frame, bad changeset, oversized doc, a
    /// push that names another session object, a push into a session whose
    /// file is gone or that a move of its file holds), followed by the server
    /// closing this attachment: a garbled frame means a desynced peer, so
    /// this route errors loudly, unlike `/ws`'s silent drop. A push the
    /// session refuses with one of these is applied in no part.
    #[serde(rename = "error")]
    Error {
        message: String,
        reason: &'static str,
    },
    /// Registry-initiated teardown (storage reset, shutdown).
    #[serde(rename = "closed")]
    Closed { reason: &'static str },
}

pub async fn api_doc_ws(
    State(state): State<Arc<AppState>>,
    Query(query): Query<DocQuery>,
    ws: WebSocketUpgrade,
) -> Response {
    // A missing workspace (e.g. a dial racing a storage reset's cell
    // swap) still upgrades and answers an error FRAME before closing,
    // symmetric with attach failures: the frame's reason tells the page
    // that a redial can succeed.
    let workspace = state.try_workspace();
    let clients = state.client_sessions.clone();
    let holder = query.h.clone();
    let window = query.w.clone();
    ws.on_upgrade(move |socket| {
        crate::client_connections::serve(
            socket,
            clients,
            holder,
            window,
            "document",
            move |mut socket, client| async move {
                let _client = client;
                // The hello is the first frame of every accepted upgrade: nothing
                // that can take time or fail runs between the upgrade and it. The
                // look for the workspace ran before the upgrade and its answer is
                // read after the hello. A peer that is already gone gets no
                // session.
                if !send_hello(&mut socket).await {
                    return;
                }
                // Ahead of the workspace's answer: a tenant with no workspace
                // tells a dial to come back, and no redial of this one can attach.
                // The reason is the one a page stops redialing on.
                if names_another_root(query.root, query.draft_id.as_deref()) {
                    error_close(&mut socket, WORKSPACE_FILES_ONLY, "attach-failed").await;
                    return;
                }
                match workspace {
                    Ok(workspace) => doc_ws(socket, state, workspace, query).await,
                    Err(e) => error_close(&mut socket, &e.to_string(), "no-workspace").await,
                }
            },
        )
    })
    .into_response()
}

async fn doc_ws(
    mut socket: WebSocket,
    state: Arc<AppState>,
    workspace: Arc<chan_workspace::Workspace>,
    query: DocQuery,
) {
    state
        .last_activity
        .store(now_unix_secs(), Ordering::Relaxed);
    // An id is read only beside a version: without one the attach is a
    // first attach and gets a snapshot whatever it names.
    let resume = query.version.map(|version| Resume {
        version,
        epoch: query.epoch.as_deref(),
    });
    let mut handle = match state
        .doc_sessions
        .attach(&workspace, &query.path, &query.w, resume)
        .await
    {
        Ok(handle) => handle,
        Err(e) => {
            // The error FRAME must precede the close: its reason is
            // what stops the page from redialing a path that cannot
            // attach.
            let reason = match e {
                AttachError::RecordTooLarge => "doc-too-large",
                _ => "attach-failed",
            };
            error_close(&mut socket, &e.to_string(), reason).await;
            return;
        }
    };
    // The socket holds no workspace past its attach: an open tab must not
    // keep a storage reset or a metadata import from draining it. Nothing
    // the socket does from here reads the workspace.
    drop(workspace);
    let mut frames = handle.take_frames();
    let mut shutdown_rx = state.shutdown_rx.clone();
    // Counted until the socket ends, so an exit waits for it to tell its
    // page what became of its text.
    let _telling = state.tenant_stop.telling();
    let mut tasks_ended = state.tenant_stop.tasks_ended();
    // Set once the tenant is told to shut down. The socket then stops
    // reading and forwards its session's frames until the close's last one
    // has gone out, the outbox ending after it, and only then closes: the
    // page hears whether its text is kept, or lost on the server, before its
    // transport ends. It waits for that close until this instant, or until
    // the tenant's tasks have ended without it.
    let mut shutting_down: Option<tokio::time::Instant> = None;

    loop {
        tokio::select! {
            biased;
            changed = shutdown_rx.changed(), if shutting_down.is_none() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    shutting_down = Some(
                        tokio::time::Instant::now() + super::editor_socket_shutdown_grace(&state),
                    );
                }
            }
            msg = socket.recv(), if shutting_down.is_none() => {
                let Some(msg) = msg else { break };
                match msg {
                    Ok(Message::Text(text)) => match serde_json::from_str::<ClientFrame>(&text) {
                        Ok(ClientFrame::Push { version, epoch, updates }) => {
                            state.last_activity.store(now_unix_secs(), Ordering::Relaxed);
                            // A stale base is not an error: the session
                            // already answered `push-stale` on the outbox.
                            if let Err(e) = handle.push(version, epoch.as_deref(), updates) {
                                error_close(&mut socket, &e.to_string(), push_error_reason(&e))
                                    .await;
                                break;
                            }
                        }
                        Ok(ClientFrame::Pull { version, epoch }) => {
                            handle.pull(version, epoch.as_deref());
                        }
                        Ok(ClientFrame::Cursor { anchor, head }) => {
                            state.last_activity.store(now_unix_secs(), Ordering::Relaxed);
                            handle.cursor(anchor, head);
                        }
                        Err(e) => {
                            // A frame this route cannot parse means a
                            // desynced or drifted peer: per the contract,
                            // error loudly and close, never a silent drop.
                            error_close(
                                &mut socket,
                                &format!("invalid doc frame: {e}"),
                                "malformed-frame",
                            )
                            .await;
                            break;
                        }
                    },
                    // The contract is JSON text frames only; binary is a
                    // drifted peer, same loud path as malformed JSON.
                    Ok(Message::Binary(_)) => {
                        error_close(
                            &mut socket,
                            "binary frames are not in the doc contract",
                            "malformed-frame",
                        )
                        .await;
                        break;
                    }
                    Ok(Message::Close(_)) => {
                        super::flush_client_close(&mut socket).await;
                        break;
                    }
                    Ok(Message::Ping(_)) | Ok(Message::Pong(_)) => {}
                    Err(_) => break,
                }
            }
            frame = frames.recv() => {
                match frame {
                    // Frames are pre-serialized under the session state
                    // lock; forward verbatim so per-socket order stays
                    // version-consistent.
                    Some(raw) => {
                        if socket.send(Message::text(raw)).await.is_err() {
                            break;
                        }
                    }
                    // Outbox senders gone: registry teardown (`closed`
                    // was the final frame, but for the process's exit) or
                    // this attach was evicted.
                    None => {
                        super::at_editor_socket_end(&state).await;
                        let stopping = shutting_down.is_some() || *shutdown_rx.borrow();
                        let close = super::editor_close_frame(&state, stopping, "doc session closed");
                        let _ = socket.send(Message::Close(Some(close))).await;
                        break;
                    }
                }
            }
            () = super::editor_close_unanswered(shutting_down, &mut tasks_ended),
                if shutting_down.is_some() =>
            {
                // The close's frames did not come: the page hears what the
                // session shows of its text, then, at a close for good,
                // that its live editing ended, as the close would have said;
                // at the process's exit the socket closes as the server goes.
                let stop = state.tenant_stop.kind();
                if let Some(frame) = handle.unconfirmed_at_shutdown(stop) {
                    let _ = socket.send(Message::text(frame)).await;
                }
                if stop == chan_library::StopKind::Close {
                    let closed = serde_json::to_string(&ServerFrame::Closed { reason: "shutdown" })
                        .unwrap_or_else(|_| r#"{"type":"closed","reason":"shutdown"}"#.to_string());
                    let _ = socket.send(Message::text(closed)).await;
                }
                let close = super::editor_close_frame(&state, true, "doc session closed");
                let _ = socket.send(Message::Close(Some(close))).await;
                break;
            }
        }
    }
    // Dropping `handle` detaches: cursor-gone fan; a 1->0 transition
    // stamps the detach grace and requests a prompt flush.
}

/// Map a rejected push onto the contract's `error.reason` values.
fn push_error_reason(e: &PushError) -> &'static str {
    match e {
        PushError::ReservedClientId(_) => "reserved-client-id",
        PushError::Apply(ApplyError::DocTooLarge { .. }) => "doc-too-large",
        PushError::Apply(_) => "bad-changeset",
        PushError::Closed => "session-closed",
        PushError::WrongEpoch => "wrong-epoch",
        PushError::Resetting => "resetting",
        PushError::Removed => "removed",
        PushError::Moving => "moving",
    }
}

/// Send the opening `hello`. False when the peer is already gone.
async fn send_hello(socket: &mut WebSocket) -> bool {
    let frame = serde_json::to_string(&ServerFrame::Hello)
        .unwrap_or_else(|_| r#"{"type":"hello"}"#.to_string());
    socket.send(Message::text(frame)).await.is_ok()
}

/// The contract's loud goodbye: an `error` frame naming the reason,
/// then a policy-violation close. Send failures are ignored (the peer
/// may already be gone); dropping the attach handle afterwards is what
/// actually detaches.
async fn error_close(socket: &mut WebSocket, message: &str, reason: &'static str) {
    let frame = ServerFrame::Error {
        message: message.to_string(),
        reason,
    };
    let _ = socket
        .send(Message::text(serde_json::to_string(&frame).unwrap_or_else(
            |e| format!(r#"{{"type":"error","message":"serialize failed: {e}"}}"#),
        )))
        .await;
    let _ = socket
        .send(Message::Close(Some(CloseFrame {
            code: 1008,
            reason: reason.into(),
        })))
        .await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::doc_sessions::changes::{apply_all, replace_diff, utf16_len};
    use crate::doc_sessions::{flush_session, DocAttachHandle, DocRegistry};
    use crate::self_writes::SelfWrites;
    use chan_workspace::{WatchEvent, WatchKind, Workspace};
    use serde_json::Value;
    use tempfile::TempDir;
    use tokio::sync::mpsc;

    fn enc(frame: &ServerFrame) -> String {
        serde_json::to_string(frame).expect("serialize server frame")
    }

    fn fixture(files: &[(&str, &str)]) -> (TempDir, TempDir, Arc<Workspace>, Arc<DocRegistry>) {
        let cfg = TempDir::new().expect("temp config");
        let root = TempDir::new().expect("temp workspace");
        for (path, content) in files {
            let abs = root.path().join(path);
            if let Some(parent) = abs.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(abs, content).unwrap();
        }
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        (cfg, root, workspace, Arc::new(DocRegistry::new()))
    }

    /// A scripted collab client over the same attach-handle surface the
    /// ws pump drives. Frames are enqueued synchronously inside the
    /// `attach`/`push` calls, so a drain right after a call observes
    /// exactly what a socket would; the fold mirrors what the SPA does
    /// through `receiveUpdates`.
    struct FakeClient {
        handle: DocAttachHandle,
        frames: mpsc::UnboundedReceiver<String>,
        id: &'static str,
        doc: String,
        len16: u64,
        version: u64,
    }

    impl FakeClient {
        /// `resume`: `Some((version, text))` models a `?version=`
        /// reconnect of a client whose confirmed state is `text`, naming the
        /// session object that holds the path, as a client that confirmed
        /// that version with it does.
        async fn attach(
            registry: &Arc<DocRegistry>,
            workspace: &Arc<Workspace>,
            path: &str,
            w: &str,
            id: &'static str,
            resume: Option<(u64, &str)>,
        ) -> Self {
            let epoch = registry
                .get(path)
                .map(|session| session.epoch().to_string());
            let mut handle = registry
                .attach(
                    workspace,
                    path,
                    w,
                    resume.map(|(version, _)| Resume {
                        version,
                        epoch: epoch.as_deref(),
                    }),
                )
                .await
                .expect("attach");
            let frames = handle.take_frames();
            let (version, doc) = match resume {
                Some((v, text)) => (v, text.to_string()),
                None => (0, String::new()),
            };
            let len16 = utf16_len(&doc);
            FakeClient {
                handle,
                frames,
                id,
                doc,
                len16,
                version,
            }
        }

        /// Drain every queued frame, folding `snapshot`/`updates` into
        /// the local doc; returns the raw frames for shape asserts.
        fn drain(&mut self) -> Vec<Value> {
            let mut out = Vec::new();
            while let Ok(raw) = self.frames.try_recv() {
                let v: Value = serde_json::from_str(&raw).expect("frame json");
                match v["type"].as_str().expect("frame type") {
                    "snapshot" => {
                        self.doc = v["doc"].as_str().unwrap().to_string();
                        self.len16 = utf16_len(&self.doc);
                        self.version = v["version"].as_u64().unwrap();
                    }
                    "updates" => {
                        // Strict per-socket order: every broadcast's base
                        // version matches this client's confirmed version,
                        // gaplessly.
                        assert_eq!(
                            v["version"].as_u64().unwrap(),
                            self.version,
                            "updates base must match the confirmed version"
                        );
                        let updates: Vec<UpdateJson> =
                            serde_json::from_value(v["updates"].clone()).unwrap();
                        self.version += updates.len() as u64;
                        let applied = apply_all(&self.doc, self.len16, &updates).expect("apply");
                        self.doc = applied.text;
                        self.len16 = applied.len16;
                    }
                    _ => {}
                }
                out.push(v);
            }
            out
        }

        /// Compose the whole-doc edit confirmed -> `target` and push it
        /// at the confirmed version: what a client whose latest intent
        /// is `target` does, both first-try and after a stale rebase.
        fn push_to(&mut self, target: &str) -> Result<(), PushError> {
            let changes = replace_diff(&self.doc, target);
            self.handle.push(
                self.version,
                None,
                vec![UpdateJson {
                    client_id: self.id.to_string(),
                    changes,
                }],
            )
        }
    }

    fn types(frames: &[Value]) -> Vec<&str> {
        frames.iter().map(|v| v["type"].as_str().unwrap()).collect()
    }

    #[tokio::test]
    async fn two_fake_clients_converge_through_a_stale_collision() {
        let (_cfg, _root, workspace, registry) = fixture(&[("notes/a.md", "base\n")]);
        let mut a = FakeClient::attach(
            &registry,
            &workspace,
            "notes/a.md",
            "win-a",
            "client-a",
            None,
        )
        .await;
        let mut b = FakeClient::attach(
            &registry,
            &workspace,
            "notes/a.md",
            "win-b",
            "client-b",
            None,
        )
        .await;
        assert_eq!(types(&a.drain()), ["snapshot"]);
        assert_eq!(types(&b.drain()), ["snapshot"]);
        assert_eq!(a.doc, "base\n");

        // A lands first; B composes against the same base version, a
        // deliberate stale collision. Multibyte content on A's side
        // exercises the UTF-16 path through the whole stack.
        a.push_to("base\nalpha é🙂\n").unwrap();
        b.push_to("Base\n").unwrap();

        // Sender confirmation order: own echo, then push-ok.
        assert_eq!(types(&a.drain()), ["updates", "push-ok"]);
        // The collider: the missed broadcast is already in flight on the
        // same socket, then the stale verdict naming the current version.
        let fb = b.drain();
        assert_eq!(types(&fb), ["updates", "push-stale"]);
        assert_eq!(fb[1]["version"].as_u64(), Some(1));
        assert_eq!(b.doc, "base\nalpha é🙂\n");

        // Rebase: recompose the intent on the caught-up text, re-push.
        b.push_to("Base\nalpha é🙂\n").unwrap();
        assert_eq!(types(&b.drain()), ["updates", "push-ok"]);
        assert_eq!(types(&a.drain()), ["updates"]);

        assert_eq!(a.doc, b.doc);
        assert_eq!(a.version, b.version);
        assert_eq!(a.doc, "Base\nalpha é🙂\n");
        let (authority, _) = a.handle.session().authority_view();
        assert_eq!(authority, a.doc, "clients and authority converge");
    }

    #[tokio::test]
    async fn current_version_resume_gets_flush_state_promptly() {
        // The SPA counts a dial FAILED when no frame arrives inside its
        // attach timeout, INCLUDING a `?version=` resume with nothing to
        // catch up on. An accepted attach must never be silent: the
        // nothing-to-send path answers with at least the flush-state
        // frame, or healthy sockets would cycle every timeout.
        let (_cfg, _root, workspace, registry) = fixture(&[("a.md", "hi")]);
        let mut a =
            FakeClient::attach(&registry, &workspace, "a.md", "win-a", "client-a", None).await;
        a.drain();
        a.push_to("hi there").unwrap();
        a.drain();
        assert_eq!(a.version, 1);

        // Fully-current resume: no snapshot (delta path), no updates to
        // send, but never zero frames.
        let mut b = FakeClient::attach(
            &registry,
            &workspace,
            "a.md",
            "win-b",
            "client-b",
            Some((1, "hi there")),
        )
        .await;
        let fb = b.drain();
        assert!(!fb.is_empty(), "an accepted attach must answer promptly");
        let t = types(&fb);
        assert!(t.contains(&"flush"), "flush state is the minimum: {t:?}");
        assert!(
            !t.contains(&"snapshot"),
            "resume takes the delta path: {t:?}"
        );

        // Behind-by-one resume: incremental catch-up plus flush state,
        // still no snapshot; the fold lands on the current text.
        let mut c = FakeClient::attach(
            &registry,
            &workspace,
            "a.md",
            "win-c",
            "client-c",
            Some((0, "hi")),
        )
        .await;
        let fc = c.drain();
        let t = types(&fc);
        assert!(t.contains(&"updates") && t.contains(&"flush"), "{t:?}");
        assert!(!t.contains(&"snapshot"), "{t:?}");
        assert_eq!(c.doc, "hi there");
        assert_eq!(c.version, 1);
    }

    #[tokio::test]
    async fn reserved_client_id_push_rejects_with_the_pinned_reason() {
        let (_cfg, _root, workspace, registry) = fixture(&[("a.md", "hi")]);
        let mut a =
            FakeClient::attach(&registry, &workspace, "a.md", "win-a", "client-a", None).await;
        a.drain();
        let changes = replace_diff("hi", "hi!");
        let err = a
            .handle
            .push(
                0,
                None,
                vec![UpdateJson {
                    client_id: "$disk".into(),
                    changes,
                }],
            )
            .unwrap_err();
        assert!(matches!(err, PushError::ReservedClientId(_)), "{err:?}");
        assert_eq!(push_error_reason(&err), "reserved-client-id");
    }

    #[tokio::test]
    async fn close_all_fans_closed_then_drops_the_outbox() {
        // Storage-reset teardown as the pump sees it: `closed` is the
        // final frame on the outbox, then the channel disconnects,
        // which is the pump's break-and-close path.
        let (_cfg, _root, workspace, registry) = fixture(&[("a.md", "hi")]);
        let mut a =
            FakeClient::attach(&registry, &workspace, "a.md", "win-a", "client-a", None).await;
        a.drain();
        registry
            .close_all("reset", Some(&workspace), &SelfWrites::new())
            .await;
        let frames = a.drain();
        let t = types(&frames);
        assert_eq!(t.last(), Some(&"closed"));
        assert_eq!(frames.last().unwrap()["reason"].as_str(), Some("reset"));
        assert!(matches!(
            a.frames.try_recv(),
            Err(mpsc::error::TryRecvError::Disconnected)
        ));
    }

    #[tokio::test]
    async fn reconcile_merges_external_write_and_ignores_own_flush_echo() {
        let (_cfg, root, workspace, registry) = fixture(&[("a.md", "one\n")]);
        let self_writes = SelfWrites::new();
        let mut a =
            FakeClient::attach(&registry, &workspace, "a.md", "win-a", "client-a", None).await;
        a.drain();
        let session = a.handle.session().clone();

        // Own-flush echo: push an edit, flush it, then feed the
        // resulting watcher event back in. The disk token matches the
        // session token, so nothing fans.
        a.push_to("two\n").unwrap();
        a.drain();
        flush_session(&session, &workspace, &self_writes).await;
        a.drain();
        registry
            .reconcile_event(
                &workspace,
                WatchEvent::file(
                    WatchKind::Modified,
                    "a.md",
                    chan_workspace::WorkspaceGeneration::default(),
                ),
            )
            .await;
        assert!(a.drain().is_empty(), "own flush echo must not fan");

        // External write: merged in as a `$disk` update, token adopted,
        // client text converges on the disk content with NO banner path.
        std::fs::write(root.path().join("a.md"), "two\nagent line\n").unwrap();
        registry
            .reconcile_event(
                &workspace,
                WatchEvent::file(
                    WatchKind::Modified,
                    "a.md",
                    chan_workspace::WorkspaceGeneration::default(),
                ),
            )
            .await;
        let frames = a.drain();
        let updates: Vec<&Value> = frames.iter().filter(|f| f["type"] == "updates").collect();
        assert_eq!(updates.len(), 1, "{frames:?}");
        assert_eq!(updates[0]["updates"][0]["clientID"], "$disk");
        assert_eq!(a.doc, "two\nagent line\n");
        assert_eq!(session.authority_view().0, "two\nagent line\n");
    }

    #[tokio::test]
    async fn reconcile_removed_stops_flush_and_takes_no_edit() {
        let (_cfg, root, workspace, registry) = fixture(&[("a.md", "one\n")]);
        let self_writes = SelfWrites::new();
        let mut a =
            FakeClient::attach(&registry, &workspace, "a.md", "win-a", "client-a", None).await;
        a.drain();
        let session = a.handle.session().clone();

        // Delete the file while the session is clean. Dirty deletion
        // is a conflict and is covered in doc_sessions.
        std::fs::remove_file(root.path().join("a.md")).unwrap();
        registry
            .reconcile_event(
                &workspace,
                WatchEvent::file(
                    WatchKind::Removed,
                    "a.md",
                    chan_workspace::WorkspaceGeneration::default(),
                ),
            )
            .await;
        // Absence corroborates across two observations before the
        // removal fans.
        session.test_backdate_pending_removal();
        registry.reconcile_pending(&workspace).await;
        let frames = a.drain();
        assert!(types(&frames).contains(&"removed"), "{frames:?}");
        assert_eq!(session.token(), None);

        // Removed stopped the debounce clock: a flush pass must NOT
        // resurrect a deliberate delete.
        flush_session(&session, &workspace, &self_writes).await;
        assert!(
            !root.path().join("a.md").exists(),
            "delete must not be resurrected"
        );

        // Nor does the next client edit: the removed session refuses it by
        // name, and no flush writes the file again.
        let err = a.push_to("three\n").unwrap_err();
        assert!(matches!(err, PushError::Removed), "{err:?}");
        assert_eq!(push_error_reason(&err), "removed");
        flush_session(&session, &workspace, &self_writes).await;
        assert!(
            !root.path().join("a.md").exists(),
            "an edit does not bring the file back"
        );
        assert!(session.is_removed());
    }

    // ---- client -> server ----------------------------------------------

    #[test]
    fn client_push_decodes_the_pinned_shape() {
        // { type: "push", version, updates: [{clientID, changes}] }. The
        // `clientID` casing is CodeMirror's `Update.clientID`; a Rust-side
        // rename would break every SPA push with a green build, so pin the
        // decode.
        let frame: ClientFrame = serde_json::from_str(
            r#"{"type":"push","version":7,"updates":[
                {"clientID":"a-1","changes":[1,[0,"x"],3]},
                {"clientID":"a-1","changes":[[5]]}
            ]}"#,
        )
        .unwrap();
        match frame {
            ClientFrame::Push {
                version,
                epoch,
                updates,
            } => {
                assert_eq!(version, 7);
                assert_eq!(epoch, None, "a push that names no object decodes");
                assert_eq!(updates.len(), 2);
                assert_eq!(updates[0].client_id, "a-1");
                assert_eq!(
                    serde_json::to_value(&updates[0].changes).unwrap(),
                    serde_json::json!([1, [0, "x"], 3])
                );
                assert_eq!(
                    serde_json::to_value(&updates[1].changes).unwrap(),
                    serde_json::json!([[5]])
                );
            }
            other => panic!("expected Push, got {other:?}"),
        }
    }

    #[test]
    fn client_push_rejects_malformed_changes_grammar() {
        // `changes` deserializes through the ChangeSetJson grammar
        // (doc_sessions::changes), so a section that is not a bare
        // retain, `[del]`, or `[del, lines...]` fails the WHOLE frame
        // decode: the route answers `error` + close without the session
        // ever seeing the push.
        for bad in [
            r#"{"type":"push","version":0,"updates":[{"clientID":"a","changes":[true]}]}"#,
            r#"{"type":"push","version":0,"updates":[{"clientID":"a","changes":[["x"]]}]}"#,
            r#"{"type":"push","version":0,"updates":[{"clientID":"a","changes":[[1,2]]}]}"#,
            r#"{"type":"push","version":0,"updates":[{"clientID":"a","changes":{"del":1}}]}"#,
            r#"{"type":"push","version":0,"updates":[{"clientID":"a","changes":[-1]}]}"#,
        ] {
            assert!(
                serde_json::from_str::<ClientFrame>(bad).is_err(),
                "must reject: {bad}"
            );
        }
    }

    #[test]
    fn client_push_requires_the_client_id_casing() {
        // snake_case / lowercase spellings are NOT the contract; reject
        // them so a drifted client fails loudly instead of pushing
        // anonymous updates.
        for bad in [
            r#"{"type":"push","version":0,"updates":[{"client_id":"a","changes":[]}]}"#,
            r#"{"type":"push","version":0,"updates":[{"clientid":"a","changes":[]}]}"#,
        ] {
            assert!(
                serde_json::from_str::<ClientFrame>(bad).is_err(),
                "must reject: {bad}"
            );
        }
    }

    #[test]
    fn client_push_tolerates_and_drops_effects() {
        // CM's `Update.toJSON()` may carry `effects`; the contract
        // tolerates the field on input and never rebroadcasts it.
        let frame: ClientFrame = serde_json::from_str(
            r#"{"type":"push","version":1,"updates":[{"clientID":"a","changes":[[0,"hi"]],"effects":["e"]}]}"#,
        )
        .unwrap();
        let ClientFrame::Push {
            version, updates, ..
        } = frame
        else {
            panic!("expected Push");
        };
        let echo = enc(&ServerFrame::Updates {
            version,
            epoch: "e".into(),
            updates,
        });
        assert!(!echo.contains("effects"), "echo must drop effects: {echo}");
    }

    #[test]
    fn client_pull_and_cursor_decode() {
        let pull: ClientFrame = serde_json::from_str(r#"{"type":"pull","version":42}"#).unwrap();
        match pull {
            ClientFrame::Pull { version, epoch } => {
                assert_eq!(version, 42);
                assert_eq!(epoch, None, "a pull that names no object decodes");
            }
            other => panic!("expected Pull, got {other:?}"),
        }
        let cursor: ClientFrame =
            serde_json::from_str(r#"{"type":"cursor","anchor":3,"head":9}"#).unwrap();
        match cursor {
            ClientFrame::Cursor { anchor, head } => {
                assert_eq!(anchor, 3);
                assert_eq!(head, 9);
            }
            other => panic!("expected Cursor, got {other:?}"),
        }
    }

    #[test]
    fn epoch_decodes_on_a_push_a_pull_and_a_resume() {
        let push: ClientFrame = serde_json::from_str(
            r#"{"type":"push","version":7,"epoch":"e","updates":[{"clientID":"a","changes":[[0,"x"]]}]}"#,
        )
        .unwrap();
        match push {
            ClientFrame::Push { version, epoch, .. } => {
                assert_eq!(version, 7);
                assert_eq!(epoch.as_deref(), Some("e"));
            }
            other => panic!("expected Push, got {other:?}"),
        }
        let pull: ClientFrame =
            serde_json::from_str(r#"{"type":"pull","version":42,"epoch":"e"}"#).unwrap();
        match pull {
            ClientFrame::Pull { version, epoch } => {
                assert_eq!(version, 42);
                assert_eq!(epoch.as_deref(), Some("e"));
            }
            other => panic!("expected Pull, got {other:?}"),
        }
        let q: DocQuery =
            serde_json::from_str(r#"{"path":"a","w":"win-1","version":12,"epoch":"e"}"#).unwrap();
        assert_eq!(q.version, Some(12));
        assert_eq!(q.epoch.as_deref(), Some("e"));
        let q: DocQuery = serde_json::from_str(r#"{"path":"a","w":"win-1","version":12}"#).unwrap();
        assert_eq!(q.epoch, None, "a resume that names no object decodes");
        // The reason a refused push names on the wire.
        assert_eq!(push_error_reason(&PushError::WrongEpoch), "wrong-epoch");
        assert_eq!(push_error_reason(&PushError::Resetting), "resetting");
        assert_eq!(push_error_reason(&PushError::Removed), "removed");
        assert_eq!(push_error_reason(&PushError::Moving), "moving");
    }

    #[test]
    fn client_unknown_or_malformed_frames_reject() {
        // Unknown tags and missing fields are protocol errors (the route
        // answers `error` + close, never a silent drop), so the decode
        // itself must fail.
        for bad in [
            r#"{"type":"nope"}"#,
            r#"{"version":1}"#,
            r#"{"type":"push","updates":[]}"#,
            r#"{"type":"pull"}"#,
            r#"{"type":"cursor","anchor":1}"#,
        ] {
            assert!(
                serde_json::from_str::<ClientFrame>(bad).is_err(),
                "must reject: {bad}"
            );
        }
    }

    // ---- server -> client ----------------------------------------------

    #[test]
    fn server_snapshot_pins_the_wire_shape() {
        let full = ServerFrame::Snapshot {
            path: "notes/a.md".into(),
            version: 3,
            epoch: "0123456789abcdef0123456789abcdef".into(),
            doc: "hi".into(),
            dirty: false,
            conflicted: false,
            conflict_disk_mtime_ns: None,
            conflict_disk_side: None,
            mtime_ns: Some("1751234567890123456".into()),
            size: None,
            cursors: vec![PeerCursor {
                id: 7,
                w: "win-1".into(),
                anchor: 2,
                head: 5,
                version: 3,
            }],
        };
        assert_eq!(
            enc(&full),
            r#"{"type":"snapshot","path":"notes/a.md","version":3,"epoch":"0123456789abcdef0123456789abcdef","doc":"hi","dirty":false,"conflicted":false,"mtime_ns":"1751234567890123456","cursors":[{"id":7,"w":"win-1","anchor":2,"head":5,"version":3}]}"#
        );
        // Disk state unknown (e.g. after `removed`): mtime_ns is null, not
        // omitted; the client stamps savedMtimeNs unconditionally.
        let unknown = ServerFrame::Snapshot {
            path: "a".into(),
            version: 0,
            epoch: "e".into(),
            doc: String::new(),
            dirty: true,
            conflicted: true,
            conflict_disk_mtime_ns: None,
            conflict_disk_side: None,
            mtime_ns: None,
            size: None,
            cursors: vec![],
        };
        assert_eq!(
            enc(&unknown),
            r#"{"type":"snapshot","path":"a","version":0,"epoch":"e","doc":"","dirty":true,"conflicted":true,"mtime_ns":null,"cursors":[]}"#
        );
        // A conflicted session names its conflict's disk side: a file time,
        // or null for a gone file, and the side's name.
        for (side, named) in [
            (
                Some("1751234567890123999".to_string()),
                r#""1751234567890123999""#,
            ),
            (None, "null"),
        ] {
            let conflicted = ServerFrame::Snapshot {
                path: "a".into(),
                version: 1,
                epoch: "e".into(),
                doc: "mine".into(),
                dirty: true,
                conflicted: true,
                conflict_disk_mtime_ns: Some(side),
                conflict_disk_side: Some("0123456789abcdef".into()),
                mtime_ns: Some("1751234567890123456".into()),
                size: Some(4),
                cursors: vec![],
            };
            assert_eq!(
                enc(&conflicted),
                format!(
                    r#"{{"type":"snapshot","path":"a","version":1,"epoch":"e","doc":"mine","dirty":true,"conflicted":true,"conflict_disk_mtime_ns":{named},"conflict_disk_side":"0123456789abcdef","mtime_ns":"1751234567890123456","size":4,"cursors":[]}}"#
                )
            );
        }
    }

    #[test]
    fn server_conflict_pins_the_wire_shape() {
        let active = ServerFrame::Conflict {
            active: true,
            disk_mtime_ns: Some("1751234567890123456".into()),
            disk_side: Some("0123456789abcdef".into()),
        };
        assert_eq!(
            enc(&active),
            r#"{"type":"conflict","active":true,"disk_mtime_ns":"1751234567890123456","disk_side":"0123456789abcdef"}"#
        );
        // A conflict over a gone file names the side's name and no time.
        let gone = ServerFrame::Conflict {
            active: true,
            disk_mtime_ns: None,
            disk_side: Some("0123456789abcdef".into()),
        };
        assert_eq!(
            enc(&gone),
            r#"{"type":"conflict","active":true,"disk_side":"0123456789abcdef"}"#
        );
        // A conflict's end names no side.
        let inactive = ServerFrame::Conflict {
            active: false,
            disk_mtime_ns: None,
            disk_side: None,
        };
        assert_eq!(enc(&inactive), r#"{"type":"conflict","active":false}"#);
    }

    #[test]
    fn server_updates_and_push_acks_pin_the_wire_shape() {
        // Round-trip through UpdateJson: the broadcast serialization must
        // stay byte-identical to the client's `ChangeSet.toJSON()` form.
        let entry: UpdateJson =
            serde_json::from_value(serde_json::json!({"clientID":"$disk","changes":[2,[1,"z"]]}))
                .unwrap();
        let updates = ServerFrame::Updates {
            version: 4,
            epoch: "e".into(),
            updates: vec![entry],
        };
        assert_eq!(
            enc(&updates),
            r#"{"type":"updates","version":4,"epoch":"e","updates":[{"clientID":"$disk","changes":[2,[1,"z"]]}]}"#
        );
        // The opening frame of a resume that named the object and is
        // current: the same frame with no update in it.
        assert_eq!(
            enc(&ServerFrame::Updates {
                version: 4,
                epoch: "e".into(),
                updates: vec![],
            }),
            r#"{"type":"updates","version":4,"epoch":"e","updates":[]}"#
        );
        assert_eq!(
            enc(&ServerFrame::PushOk {
                version: 5,
                epoch: "e".into(),
            }),
            r#"{"type":"push-ok","version":5,"epoch":"e"}"#
        );
        assert_eq!(
            enc(&ServerFrame::PushStale {
                version: 9,
                epoch: "e".into(),
            }),
            r#"{"type":"push-stale","version":9,"epoch":"e"}"#
        );
    }

    #[test]
    fn server_cursor_frames_pin_the_wire_shape() {
        let moved = ServerFrame::Cursor {
            id: 7,
            w: "win-1".into(),
            anchor: 10,
            head: 10,
            version: 6,
        };
        assert_eq!(
            enc(&moved),
            r#"{"type":"cursor","id":7,"w":"win-1","anchor":10,"head":10,"version":6}"#
        );
        assert_eq!(
            enc(&ServerFrame::CursorGone { id: 7 }),
            r#"{"type":"cursor-gone","id":7}"#
        );
    }

    #[test]
    fn server_flush_pins_success_and_failure_shapes() {
        let clean = ServerFrame::Flush {
            dirty: false,
            mtime_ns: Some("1751234567890123456".into()),
            size: Some(3),
            error: None,
        };
        assert_eq!(
            enc(&clean),
            r#"{"type":"flush","dirty":false,"mtime_ns":"1751234567890123456","size":3}"#
        );
        let failed = ServerFrame::Flush {
            dirty: true,
            mtime_ns: None,
            size: None,
            error: Some("write failed".into()),
        };
        assert_eq!(
            enc(&failed),
            r#"{"type":"flush","dirty":true,"error":"write failed"}"#
        );
    }

    #[test]
    fn server_lifecycle_frames_pin_the_wire_shape() {
        assert_eq!(enc(&ServerFrame::Hello), r#"{"type":"hello"}"#);
        assert_eq!(enc(&ServerFrame::Removed), r#"{"type":"removed"}"#);
        assert_eq!(
            enc(&ServerFrame::Error {
                message: "bad changeset".into(),
                reason: "bad-changeset",
            }),
            r#"{"type":"error","message":"bad changeset","reason":"bad-changeset"}"#
        );
        assert_eq!(
            enc(&ServerFrame::Closed { reason: "reset" }),
            r#"{"type":"closed","reason":"reset"}"#
        );
    }

    #[test]
    fn doc_query_decodes_path_w_and_optional_version() {
        // Axum's Query extractor deserializes through serde exactly like
        // this; pin the parameter names the SPA puts in the URL.
        let q: DocQuery =
            serde_json::from_str(r#"{"path":"notes/a.md","w":"win-1","version":12}"#).unwrap();
        assert_eq!(q.path, "notes/a.md");
        assert_eq!(q.w, "win-1");
        assert_eq!(q.version, Some(12));
        let q: DocQuery = serde_json::from_str(r#"{"path":"a","w":"win-1"}"#).unwrap();
        assert_eq!(q.version, None);
        // Both path and w are required; a client that omits either never
        // gets a socket.
        assert!(serde_json::from_str::<DocQuery>(r#"{"path":"a"}"#).is_err());
        assert!(serde_json::from_str::<DocQuery>(r#"{"w":"win-1"}"#).is_err());
    }

    // ---- the opening frame, over a real route -----------------------------

    type Client = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;

    const HELLO: &str = r#"{"type":"hello"}"#;

    /// The page's attach window: how long it waits for a socket's first
    /// frame before it counts the dial as failed.
    const ATTACH_WINDOW: std::time::Duration = std::time::Duration::from_secs(5);

    /// A tenant's state over one workspace holding one note.
    fn note_state() -> (TempDir, TempDir, Arc<AppState>) {
        let cfg = TempDir::new().expect("temp config");
        let root = TempDir::new().expect("temp workspace");
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        workspace.write_text("a.md", "one note\n").unwrap();
        let state = Arc::new(crate::state::test_support::workspace_app_state(
            lib,
            root.path().to_path_buf(),
            workspace,
        ));
        (cfg, root, state)
    }

    /// Serve the doc route over `state` on a loopback port.
    async fn serve(state: Arc<AppState>) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
        let app = axum::Router::new()
            .route("/api/doc/ws", axum::routing::get(api_doc_ws))
            .with_state(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (address, server)
    }

    async fn dial(address: std::net::SocketAddr, path: &str) -> Client {
        let (client, _) = tokio_tungstenite::connect_async(format!(
            "ws://{address}/api/doc/ws?path={path}&w=win-1"
        ))
        .await
        .expect("dial the doc route");
        client
    }

    /// The next text frame within `window`, or `None` when the socket stays
    /// silent for all of it.
    async fn text_within(client: &mut Client, window: std::time::Duration) -> Option<String> {
        use futures::StreamExt;
        let message = tokio::time::timeout(window, client.next()).await.ok()?;
        match message {
            Some(Ok(tokio_tungstenite::tungstenite::Message::Text(text))) => Some(text.to_string()),
            other => panic!("expected a text frame, got {other:?}"),
        }
    }

    /// One dial read to its close: the text frames in order, then the close
    /// frame's code and reason.
    async fn whole_exchange(
        address: std::net::SocketAddr,
        path: &str,
    ) -> (Vec<String>, Option<(u16, String)>) {
        use futures::StreamExt;
        use tokio_tungstenite::tungstenite::Message as Sent;
        let mut client = dial(address, path).await;
        let mut texts = Vec::new();
        loop {
            let message = tokio::time::timeout(std::time::Duration::from_secs(30), client.next())
                .await
                .expect("the socket ends within the deadline");
            match message {
                Some(Ok(Sent::Text(text))) => texts.push(text.to_string()),
                Some(Ok(Sent::Close(frame))) => {
                    let close = frame.map(|f| (u16::from(f.code), f.reason.to_string()));
                    return (texts, close);
                }
                Some(Ok(_)) => {}
                Some(Err(_)) | None => return (texts, None),
            }
        }
    }

    /// The exchange of a dial the route refuses: its error frame last, then
    /// the policy close, both naming `reason`, and before them the hello.
    fn assert_hello_then_refusal(
        texts: &[String],
        close: Option<(u16, String)>,
        reason: &'static str,
    ) {
        let last: Value =
            serde_json::from_str(texts.last().expect("an error frame before the close"))
                .expect("server frames are JSON");
        assert_eq!(last["type"], "error", "{texts:?}");
        assert_eq!(last["reason"], reason, "{texts:?}");
        assert_eq!(close, Some((1008, reason.to_string())), "{texts:?}");
        assert_eq!(
            texts.first().map(String::as_str),
            Some(HELLO),
            "the hello precedes the error frame: {texts:?}"
        );
        assert_eq!(texts.len(), 2, "the hello and the error frame alone");
    }

    #[test]
    fn hello_is_the_first_message_while_the_snapshot_is_not_built_yet() {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap()
            .block_on(async {
                use futures::StreamExt;
                let (_cfg, _root, state) = note_state();
                let (address, server) = serve(state).await;
                // A first attach reads the note on the blocking pool. Hold
                // the pool's one thread, so the snapshot cannot be built
                // until the test lets go.
                let (started_tx, started_rx) = tokio::sync::oneshot::channel();
                let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
                let blocker = tokio::task::spawn_blocking(move || {
                    started_tx.send(()).unwrap();
                    // Ends too when a failed assertion drops the sender.
                    let _ = release_rx.recv_timeout(std::time::Duration::from_secs(60));
                });
                started_rx.await.unwrap();

                let mut client = dial(address, "a.md").await;
                assert_eq!(
                    text_within(&mut client, ATTACH_WINDOW).await.as_deref(),
                    Some(HELLO),
                    "the first message arrives inside the page's attach window \
                     while the attach still waits"
                );
                let early =
                    tokio::time::timeout(std::time::Duration::from_millis(200), client.next())
                        .await;
                assert!(
                    early.is_err(),
                    "a second message arrived with the blocking pool held, so this \
                     test does not hold the attach: {early:?}"
                );

                release_tx.send(()).unwrap();
                blocker.await.unwrap();
                let second: Value = serde_json::from_str(
                    &text_within(&mut client, std::time::Duration::from_secs(30))
                        .await
                        .expect("the snapshot once the pool is free"),
                )
                .expect("server frames are JSON");
                assert_eq!(second["type"], "snapshot", "{second}");
                assert_eq!(second["doc"], "one note\n", "{second}");
                server.abort();
            });
    }

    #[tokio::test]
    async fn a_missing_workspace_hears_hello_then_its_error_frame_and_the_close() {
        let (address, server) = serve(crate::state::test_support::make_test_state(false)).await;
        let (texts, close) = whole_exchange(address, "a.md").await;
        assert_hello_then_refusal(&texts, close, "no-workspace");
        server.abort();
    }

    /// A document whose recovery record could not be written is refused
    /// live editing with the reason a page stops for good on.
    #[tokio::test]
    async fn a_document_whose_record_cannot_fit_hears_doc_too_large() {
        let (_cfg, root, state) = note_state();
        std::fs::write(root.path().join("big.md"), "\u{1}".repeat(5 * 1024 * 1024)).unwrap();
        let (address, server) = serve(state).await;
        let (texts, close) = whole_exchange(address, "big.md").await;
        assert_hello_then_refusal(&texts, close, "doc-too-large");
        server.abort();
    }

    #[tokio::test]
    async fn a_failed_attach_hears_hello_then_its_error_frame_and_the_close() {
        let (_cfg, _root, state) = note_state();
        let (address, server) = serve(state).await;
        let (texts, close) = whole_exchange(address, "missing.md").await;
        assert_hello_then_refusal(&texts, close, "attach-failed");
        server.abort();
    }

    // ---- a dial that names a file root ------------------------------------

    /// The path a draft's primary file has in its own root. A user file can
    /// have the same spelling in the workspace root.
    const DRAFT_SPELLING: &str = "untitled/draft.md";

    /// What the error frame says to a dial that names another root.
    const WORKSPACE_FILES_ONLY: &str = "document sessions serve workspace files only: \
         a draft is read and written through /api/fs with root=draft";

    /// A tenant's state over one workspace that holds, when `user_text` is
    /// given, a user file at [`DRAFT_SPELLING`].
    fn draft_spelling_state(user_text: Option<&str>) -> (TempDir, TempDir, Arc<AppState>) {
        let cfg = TempDir::new().expect("temp config");
        let root = TempDir::new().expect("temp workspace");
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        if let Some(text) = user_text {
            std::fs::create_dir_all(root.path().join("untitled")).unwrap();
            workspace.write_text(DRAFT_SPELLING, text).unwrap();
        }
        let state = Arc::new(crate::state::test_support::workspace_app_state(
            lib,
            root.path().to_path_buf(),
            workspace,
        ));
        (cfg, root, state)
    }

    async fn dial_query(address: std::net::SocketAddr, query: &str) -> Client {
        let (client, _) =
            tokio_tungstenite::connect_async(format!("ws://{address}/api/doc/ws?{query}"))
                .await
                .expect("dial the doc route");
        client
    }

    /// One dial the route refuses for the root it names: the hello, the
    /// error frame with the permanent reason and [`WORKSPACE_FILES_ONLY`],
    /// then the policy close. The frame after the hello is read before any
    /// close is waited for, so a dial the route attached fails here on the
    /// snapshot it was sent.
    async fn assert_root_refusal(address: std::net::SocketAddr, query: &str) {
        use futures::StreamExt;
        use tokio_tungstenite::tungstenite::Message as Sent;
        let mut client = dial_query(address, query).await;
        assert_eq!(
            text_within(&mut client, ATTACH_WINDOW).await.as_deref(),
            Some(HELLO),
            "`{query}`: the hello comes first"
        );
        let second: Value = serde_json::from_str(
            &text_within(&mut client, std::time::Duration::from_secs(30))
                .await
                .expect("a frame after the hello"),
        )
        .expect("server frames are JSON");
        assert_eq!(
            second["type"], "error",
            "a dial with `{query}` was not refused: {second}"
        );
        assert_eq!(second["reason"], "attach-failed", "`{query}`: {second}");
        assert_eq!(
            second["message"], WORKSPACE_FILES_ONLY,
            "`{query}`: {second}"
        );
        let close = tokio::time::timeout(std::time::Duration::from_secs(30), client.next())
            .await
            .expect("the close within the deadline");
        match close {
            Some(Ok(Sent::Close(Some(frame)))) => {
                assert_eq!(u16::from(frame.code), 1008, "`{query}`");
                assert_eq!(frame.reason.to_string(), "attach-failed", "`{query}`");
            }
            other => panic!("`{query}`: expected the policy close, got {other:?}"),
        }
    }

    /// A draft's path can spell a user file's. A dial that names the draft
    /// root is not attached to that user file: it is refused, no session is
    /// made for the path, and the file is as it was.
    #[tokio::test]
    async fn a_dial_naming_the_draft_root_is_refused_beside_a_user_file_of_its_spelling() {
        let (_cfg, root, state) = draft_spelling_state(Some("user text\n"));
        let (address, server) = serve(state.clone()).await;
        assert_root_refusal(
            address,
            "path=untitled/draft.md&w=win-1&root=draft&draft_id=d1",
        )
        .await;
        assert!(
            state.doc_sessions.get(DRAFT_SPELLING).is_none(),
            "the refused dial left a session on the user file"
        );
        assert_eq!(
            std::fs::read_to_string(root.path().join(DRAFT_SPELLING)).unwrap(),
            "user text\n"
        );
        server.abort();
    }

    /// Every shape that names another root is refused alike: the draft root
    /// with no id, an id with no root, and the transfer-only root.
    #[tokio::test]
    async fn a_draft_id_alone_and_the_filesystem_root_are_refused_as_the_draft_root_is() {
        let (_cfg, _root, state) = draft_spelling_state(Some("user text\n"));
        let (address, server) = serve(state.clone()).await;
        for tag in ["root=draft", "draft_id=d1", "root=filesystem"] {
            assert_root_refusal(address, &format!("path=untitled/draft.md&w=win-1&{tag}")).await;
            assert!(
                state.doc_sessions.get(DRAFT_SPELLING).is_none(),
                "`{tag}`: the refused dial left a session on the user file"
            );
        }
        server.abort();
    }

    /// The refusal is of the root, not of a missing file: where no user file
    /// has the draft's spelling the dial hears the same sentence.
    #[tokio::test]
    async fn a_dial_naming_the_draft_root_is_refused_where_no_user_file_has_its_spelling() {
        let (_cfg, _root, state) = draft_spelling_state(None);
        let (address, server) = serve(state).await;
        assert_root_refusal(
            address,
            "path=untitled/draft.md&w=win-1&root=draft&draft_id=d1",
        )
        .await;
        server.abort();
    }

    /// A tenant with no workspace tells a dial to come back. A dial that
    /// names the draft root is told the permanent reason there too: no
    /// redial of it can attach.
    #[tokio::test]
    async fn a_dial_naming_the_draft_root_hears_the_permanent_reason_with_no_workspace() {
        let (address, server) = serve(crate::state::test_support::make_test_state(false)).await;
        assert_root_refusal(
            address,
            "path=untitled/draft.md&w=win-1&root=draft&draft_id=d1",
        )
        .await;
        server.abort();
    }

    /// A root the server does not know is a request error: the handshake is
    /// refused before any upgrade.
    #[tokio::test]
    async fn a_dial_naming_an_unknown_root_fails_the_handshake() {
        let (_cfg, _root, state) = draft_spelling_state(Some("user text\n"));
        let (address, server) = serve(state).await;
        let dial = tokio_tungstenite::connect_async(format!(
            "ws://{address}/api/doc/ws?path=untitled/draft.md&w=win-1&root=elsewhere"
        ))
        .await;
        match dial {
            Err(tokio_tungstenite::tungstenite::Error::Http(response)) => {
                assert_eq!(response.status().as_u16(), 400);
            }
            Ok(_) => panic!("a dial naming an unknown root upgraded"),
            Err(other) => panic!("expected the handshake refused with a status, got {other:?}"),
        }
        server.abort();
    }

    /// Naming the workspace root is the untagged dial said aloud.
    #[tokio::test]
    async fn a_dial_naming_the_workspace_root_attaches_as_an_untagged_one() {
        let (_cfg, _root, state) = draft_spelling_state(Some("user text\n"));
        let (address, server) = serve(state).await;
        let mut client = dial_query(address, "path=untitled/draft.md&w=win-1&root=workspace").await;
        assert_eq!(
            text_within(&mut client, ATTACH_WINDOW).await.as_deref(),
            Some(HELLO)
        );
        let second: Value = serde_json::from_str(
            &text_within(&mut client, std::time::Duration::from_secs(30))
                .await
                .expect("the snapshot after the hello"),
        )
        .expect("server frames are JSON");
        assert_eq!(second["type"], "snapshot", "{second}");
        assert_eq!(second["doc"], "user text\n", "{second}");
        server.abort();
    }

    // ---- the session object's id, over a real route -----------------------

    /// An id no session object has: the form is right, the bits are not.
    const ANOTHER_EPOCH: &str = "00000000000000000000000000000000";

    /// The edit that appends `x` to the note of [`note_state`].
    const APPEND_X: &str = r#"[{"clientID":"c1","changes":[9,[0,"x"]]}]"#;

    async fn next_frame(client: &mut Client) -> Value {
        let text = text_within(client, std::time::Duration::from_secs(30))
            .await
            .expect("a server frame within the deadline");
        serde_json::from_str(&text).expect("server frames are JSON")
    }

    /// The next `count` frames as their wire text.
    async fn next_texts(client: &mut Client, count: usize) -> Vec<String> {
        let mut texts = Vec::with_capacity(count);
        for _ in 0..count {
            texts.push(
                text_within(client, std::time::Duration::from_secs(30))
                    .await
                    .expect("a server frame within the deadline"),
            );
        }
        texts
    }

    async fn assert_silent(client: &mut Client, what: &str) {
        let extra = text_within(client, std::time::Duration::from_millis(200)).await;
        assert_eq!(extra, None, "{what}");
    }

    async fn send_text(client: &mut Client, frame: String) {
        use futures::SinkExt;
        client
            .send(tokio_tungstenite::tungstenite::Message::text(frame))
            .await
            .expect("send a client frame");
    }

    /// A first attach of the note: the socket after its hello and snapshot,
    /// and the snapshot.
    async fn attach_note(address: std::net::SocketAddr) -> (Client, Value) {
        let mut client = dial_query(address, "path=a.md&w=win-1").await;
        assert_eq!(next_texts(&mut client, 1).await, [HELLO]);
        let snapshot = next_frame(&mut client).await;
        assert_eq!(snapshot["type"], "snapshot", "{snapshot}");
        (client, snapshot)
    }

    /// The id a frame names its session object by.
    fn epoch_of(frame: &Value) -> String {
        frame["epoch"]
            .as_str()
            .unwrap_or_else(|| panic!("the frame names no session object: {frame}"))
            .to_string()
    }

    /// The tail of a resume's incremental answer for a session that holds
    /// one unflushed update and no conflict.
    fn resumed_tail(token: &Value, size: &Value) -> [String; 2] {
        [
            r#"{"type":"conflict","active":false}"#.to_string(),
            format!(r#"{{"type":"flush","dirty":true,"mtime_ns":{token},"size":{size}}}"#),
        ]
    }

    #[tokio::test]
    async fn epoch_names_the_session_object_on_every_versioned_frame() {
        let (_cfg, _root, state) = note_state();
        let (address, server) = serve(state).await;
        let (mut client, snapshot) = attach_note(address).await;
        let epoch = epoch_of(&snapshot);
        assert_eq!(epoch.len(), 32, "128 bits as hex: {epoch}");
        assert!(
            epoch
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
            "lowercase hex: {epoch}"
        );

        send_text(
            &mut client,
            format!(r#"{{"type":"push","version":0,"updates":{APPEND_X}}}"#),
        )
        .await;
        assert_eq!(
            next_texts(&mut client, 2).await,
            [
                format!(
                    r#"{{"type":"updates","version":0,"epoch":"{epoch}","updates":{APPEND_X}}}"#
                ),
                format!(r#"{{"type":"push-ok","version":1,"epoch":"{epoch}"}}"#),
            ]
        );

        // The same base again is stale now.
        send_text(
            &mut client,
            format!(r#"{{"type":"push","version":0,"updates":{APPEND_X}}}"#),
        )
        .await;
        assert_eq!(
            next_texts(&mut client, 1).await,
            [format!(
                r#"{{"type":"push-stale","version":1,"epoch":"{epoch}"}}"#
            )]
        );
        server.abort();
    }

    #[tokio::test]
    async fn epoch_resume_naming_the_object_opens_with_an_updates_frame() {
        let (_cfg, _root, state) = note_state();
        let (address, server) = serve(state).await;
        let (mut first, snapshot) = attach_note(address).await;
        let epoch = epoch_of(&snapshot);
        send_text(
            &mut first,
            format!(r#"{{"type":"push","version":0,"epoch":"{epoch}","updates":{APPEND_X}}}"#),
        )
        .await;
        let echo = next_texts(&mut first, 2).await;
        assert!(
            echo[1].starts_with(r#"{"type":"push-ok","version":1"#),
            "{echo:?}"
        );
        let token = Value::from(state_token(address).await);
        let size = Value::from(9);

        // Current: the opening frame is empty and still says which object
        // answers.
        let mut current = dial_query(
            address,
            &format!("path=a.md&w=win-2&version=1&epoch={epoch}"),
        )
        .await;
        let mut expected = vec![
            HELLO.to_string(),
            format!(r#"{{"type":"updates","version":1,"epoch":"{epoch}","updates":[]}}"#),
        ];
        expected.extend(resumed_tail(&token, &size));
        assert_eq!(next_texts(&mut current, 4).await, expected);
        assert_silent(&mut current, "a resume's answer ends with the flush frame").await;

        // Behind by one: the opening frame carries what was missed.
        let mut behind = dial_query(
            address,
            &format!("path=a.md&w=win-3&version=0&epoch={epoch}"),
        )
        .await;
        let mut expected = vec![
            HELLO.to_string(),
            format!(r#"{{"type":"updates","version":0,"epoch":"{epoch}","updates":{APPEND_X}}}"#),
        ];
        expected.extend(resumed_tail(&token, &size));
        assert_eq!(next_texts(&mut behind, 4).await, expected);
        server.abort();
    }

    /// The session's disk token as its snapshot spells it: a decimal string.
    /// Read from a fresh attach, which leaves every other socket's stream
    /// untouched.
    async fn state_token(address: std::net::SocketAddr) -> String {
        let mut probe = dial_query(address, "path=a.md&w=win-probe").await;
        assert_eq!(next_texts(&mut probe, 1).await, [HELLO]);
        let snapshot = next_frame(&mut probe).await;
        snapshot["mtime_ns"]
            .as_str()
            .expect("a seeded session has a disk token")
            .to_string()
    }

    #[tokio::test]
    async fn epoch_resume_naming_another_object_gets_a_snapshot() {
        let (_cfg, _root, state) = note_state();
        let (address, server) = serve(state).await;
        let (mut first, _) = attach_note(address).await;
        send_text(
            &mut first,
            format!(r#"{{"type":"push","version":0,"updates":{APPEND_X}}}"#),
        )
        .await;
        next_texts(&mut first, 2).await;

        // The version is inside the log, where a resume that names no object
        // is answered incrementally.
        let mut other = dial_query(
            address,
            &format!("path=a.md&w=win-2&version=1&epoch={ANOTHER_EPOCH}"),
        )
        .await;
        assert_eq!(next_texts(&mut other, 1).await, [HELLO]);
        let answer = next_frame(&mut other).await;
        assert_eq!(answer["type"], "snapshot", "{answer}");
        assert_eq!(answer["version"], 1, "{answer}");
        assert_eq!(answer["doc"], "one note\nx", "{answer}");
        assert_ne!(epoch_of(&answer), ANOTHER_EPOCH, "{answer}");
        assert_silent(&mut other, "a snapshot answer is the snapshot alone").await;
        server.abort();
    }

    /// A resume that names a version and no object gets a snapshot wherever
    /// its version is: a version read from another object, as one from
    /// before a restart is, can sit inside this object's log and name text
    /// this object never held.
    #[tokio::test]
    async fn epoch_resume_naming_no_object_gets_a_snapshot() {
        let (_cfg, _root, state) = note_state();
        let (address, server) = serve(state).await;
        let (mut first, snapshot) = attach_note(address).await;
        send_text(
            &mut first,
            format!(r#"{{"type":"push","version":0,"updates":{APPEND_X}}}"#),
        )
        .await;
        next_texts(&mut first, 2).await;
        let epoch = epoch_of(&snapshot);

        for (w, version) in [("win-2", 1), ("win-3", 0), ("win-4", 7)] {
            let mut resumed =
                dial_query(address, &format!("path=a.md&w={w}&version={version}")).await;
            assert_eq!(next_texts(&mut resumed, 1).await, [HELLO]);
            let answer = next_frame(&mut resumed).await;
            assert_eq!(
                (
                    answer["type"].as_str(),
                    answer["version"].as_u64(),
                    answer["doc"].as_str()
                ),
                (Some("snapshot"), Some(1), Some("one note\nx")),
                "a resume at version {version} that names no object: {answer}"
            );
            assert_eq!(epoch_of(&answer), epoch, "{answer}");
            assert_silent(&mut resumed, "a snapshot answer is the snapshot alone").await;
        }
        server.abort();
    }

    /// A page of the previous release, open across a restart, resumes at the
    /// version it confirmed with the old object, naming no object, while the
    /// file changed under the restart: the new object, at version 0 too,
    /// answers with a snapshot of the file's text, never with an empty
    /// catch-up that leaves the page on text the file no longer holds.
    #[tokio::test]
    async fn a_resume_naming_no_object_after_a_restart_gets_the_files_text() {
        let (_cfg, _root, state) = note_state();
        state
            .try_workspace()
            .unwrap()
            .write_text("a.md", "two note\n")
            .unwrap();
        let (address, server) = serve(state).await;
        let mut resumed = dial_query(address, "path=a.md&w=win-1&version=0").await;
        assert_eq!(next_texts(&mut resumed, 1).await, [HELLO]);
        let answer = next_frame(&mut resumed).await;
        assert_eq!(
            (answer["type"].as_str(), answer["doc"].as_str()),
            (Some("snapshot"), Some("two note\n")),
            "the answer to a resume that names no object after a restart: {answer}"
        );
        server.abort();
    }

    #[tokio::test]
    async fn epoch_push_naming_another_object_is_refused_and_applies_nothing() {
        use futures::StreamExt;
        use tokio_tungstenite::tungstenite::Message as Sent;

        let (_cfg, _root, state) = note_state();
        let (address, server) = serve(state.clone()).await;
        let (mut writer, _) = attach_note(address).await;
        let (mut peer, _) = attach_note(address).await;

        send_text(
            &mut writer,
            format!(
                r#"{{"type":"push","version":0,"epoch":"{ANOTHER_EPOCH}","updates":{APPEND_X}}}"#
            ),
        )
        .await;
        let refusal = next_frame(&mut writer).await;
        assert_eq!(refusal["type"], "error", "{refusal}");
        assert_eq!(refusal["reason"], "wrong-epoch", "{refusal}");
        let close = tokio::time::timeout(std::time::Duration::from_secs(30), writer.next())
            .await
            .expect("the close within the deadline");
        match close {
            Some(Ok(Sent::Close(Some(frame)))) => {
                assert_eq!(u16::from(frame.code), 1008);
                assert_eq!(frame.reason.to_string(), "wrong-epoch");
            }
            other => panic!("expected the policy close, got {other:?}"),
        }

        let session = state.doc_sessions.get("a.md").expect("the session lives");
        assert_eq!(session.authority_view().0, "one note\n");
        assert_eq!(session.http_read_view().authority_version, 0);
        // The other attachment hears of the writer leaving and of no update.
        let heard = text_within(&mut peer, std::time::Duration::from_millis(300)).await;
        assert!(
            heard
                .as_deref()
                .is_none_or(|text| !text.contains("\"updates\"")),
            "a refused push was fanned: {heard:?}"
        );
        server.abort();
    }

    #[tokio::test]
    async fn epoch_push_naming_the_object_is_applied() {
        let (_cfg, _root, state) = note_state();
        let (address, server) = serve(state.clone()).await;
        let (mut writer, snapshot) = attach_note(address).await;
        let epoch = epoch_of(&snapshot);
        send_text(
            &mut writer,
            format!(r#"{{"type":"push","version":0,"epoch":"{epoch}","updates":{APPEND_X}}}"#),
        )
        .await;
        let answer = next_texts(&mut writer, 2).await;
        assert_eq!(
            answer[1],
            format!(r#"{{"type":"push-ok","version":1,"epoch":"{epoch}"}}"#)
        );
        let session = state.doc_sessions.get("a.md").expect("the session lives");
        assert_eq!(session.authority_view().0, "one note\nx");
        server.abort();
    }

    #[tokio::test]
    async fn epoch_pull_takes_the_same_field_as_a_resume() {
        let (_cfg, _root, state) = note_state();
        let (address, server) = serve(state).await;
        let (mut client, snapshot) = attach_note(address).await;
        let epoch = epoch_of(&snapshot);
        send_text(
            &mut client,
            format!(r#"{{"type":"push","version":0,"updates":{APPEND_X}}}"#),
        )
        .await;
        next_texts(&mut client, 2).await;
        let caught_up =
            format!(r#"{{"type":"updates","version":0,"epoch":"{epoch}","updates":{APPEND_X}}}"#);

        // Naming no object: inside the log, the missed updates.
        send_text(&mut client, r#"{"type":"pull","version":0}"#.to_string()).await;
        assert_eq!(next_texts(&mut client, 1).await, [caught_up.as_str()]);

        // Naming this object: the same answer.
        send_text(
            &mut client,
            format!(r#"{{"type":"pull","version":0,"epoch":"{epoch}"}}"#),
        )
        .await;
        assert_eq!(next_texts(&mut client, 1).await, [caught_up.as_str()]);

        // Naming another object: a snapshot, whatever the version.
        send_text(
            &mut client,
            format!(r#"{{"type":"pull","version":0,"epoch":"{ANOTHER_EPOCH}"}}"#),
        )
        .await;
        let answer = next_frame(&mut client).await;
        assert_eq!(answer["type"], "snapshot", "{answer}");
        assert_eq!(answer["epoch"], epoch.as_str(), "{answer}");

        // At the current version a pull of this object has nothing to say.
        send_text(
            &mut client,
            format!(r#"{{"type":"pull","version":1,"epoch":"{epoch}"}}"#),
        )
        .await;
        assert_silent(&mut client, "a pull at the current version answers nothing").await;
        server.abort();
    }

    // ---- a push into a session in the removed state, over a real route ----

    /// Delete the note behind its session's back and let the session hear of
    /// it as the watcher's corroborated absence tells it: the session turns
    /// removed and fans `removed` to every socket attached.
    async fn remove_the_note(
        state: &Arc<AppState>,
        root: &std::path::Path,
    ) -> Arc<crate::doc_sessions::DocSession> {
        let workspace = state.try_workspace().unwrap();
        let session = state.doc_sessions.get("a.md").expect("the session lives");
        std::fs::remove_file(root.join("a.md")).unwrap();
        let removed = WatchEvent::file(
            WatchKind::Removed,
            "a.md",
            chan_workspace::WorkspaceGeneration::default(),
        );
        state
            .doc_sessions
            .reconcile_event(&workspace, removed)
            .await;
        session.test_backdate_pending_removal();
        state.doc_sessions.reconcile_pending(&workspace).await;
        assert!(session.is_removed(), "fixture: the session is removed");
        session
    }

    /// The answer to the push a socket just sent: the frames before it, the
    /// first frame that answers a push (`push-ok`, `push-stale` or `error`),
    /// and after an `error` the close that follows it, by code and reason.
    async fn answer_to_push(client: &mut Client) -> (Vec<Value>, Value, Option<(u16, String)>) {
        use futures::StreamExt;
        use tokio_tungstenite::tungstenite::Message as Sent;
        let mut before = Vec::new();
        let answer = loop {
            let frame = next_frame(client).await;
            if matches!(
                frame["type"].as_str(),
                Some("push-ok" | "push-stale" | "error")
            ) {
                break frame;
            }
            before.push(frame);
        };
        if answer["type"] != "error" {
            return (before, answer, None);
        }
        let close = tokio::time::timeout(std::time::Duration::from_secs(30), client.next())
            .await
            .expect("the close within the deadline");
        match close {
            Some(Ok(Sent::Close(Some(frame)))) => {
                let close = Some((u16::from(frame.code), frame.reason.to_string()));
                (before, answer, close)
            }
            other => panic!("expected the policy close, got {other:?}"),
        }
    }

    /// The frames a socket hears until it is silent for 300 ms.
    async fn frames_until_quiet(client: &mut Client) -> Vec<Value> {
        let mut heard = Vec::new();
        while let Some(text) = text_within(client, std::time::Duration::from_millis(300)).await {
            heard.push(serde_json::from_str(&text).expect("server frames are JSON"));
        }
        heard
    }

    /// What the note's session holds once a flush has run: whether it is
    /// removed, its text, its version and its file time, and whether a file
    /// is at the path.
    async fn after_a_flush(
        state: &Arc<AppState>,
        root: &std::path::Path,
        session: &Arc<crate::doc_sessions::DocSession>,
    ) -> (bool, String, u64, Option<i64>, bool) {
        let workspace = state.try_workspace().unwrap();
        flush_session(session, &workspace, &SelfWrites::new()).await;
        let view = session.http_read_view();
        (
            session.is_removed(),
            view.content,
            view.authority_version,
            view.disk_mtime_ns,
            root.join("a.md").exists(),
        )
    }

    /// A page whose socket went down while it typed dials again, resuming at
    /// the version it confirmed with the object that issued it, and sends
    /// the edits it holds once the resumed answer opens: before it reads the
    /// `removed` that answer ends with, for another program deleted the file
    /// meanwhile. The session in the removed state refuses the push by that
    /// name and takes none of it: it stays removed with the text it let go
    /// and its version, nothing is written, and no file comes back.
    #[tokio::test]
    async fn a_resume_whose_edits_meet_a_removed_session_is_refused_as_removed() {
        let (_cfg, root, state) = note_state();
        let (address, server) = serve(state.clone()).await;
        let (first, snapshot) = attach_note(address).await;
        let epoch = epoch_of(&snapshot);
        // The socket goes down; the page keeps the edits typed meanwhile.
        drop(first);
        let session = remove_the_note(&state, root.path()).await;

        let mut page = dial_query(
            address,
            &format!("path=a.md&w=win-1&version=0&epoch={epoch}"),
        )
        .await;
        assert_eq!(next_texts(&mut page, 1).await, [HELLO]);
        let opening = next_frame(&mut page).await;
        assert_eq!(
            opening["type"], "updates",
            "fixture: the resume is answered from the log: {opening}"
        );
        send_text(
            &mut page,
            format!(r#"{{"type":"push","version":0,"epoch":"{epoch}","updates":{APPEND_X}}}"#),
        )
        .await;
        let (_, answer, close) = answer_to_push(&mut page).await;
        assert_eq!(
            (
                answer["type"].as_str(),
                answer["reason"].as_str(),
                close,
                after_a_flush(&state, root.path(), &session).await,
            ),
            (
                Some("error"),
                Some("removed"),
                Some((1008, "removed".to_string())),
                (true, "one note\n".to_string(), 0, None, false),
            ),
            "(the answer, its reason, the close, and after a flush (removed, text, version, \
             file time, a file at the path)): {answer}"
        );
        server.abort();
    }

    /// A page types as another program deletes its file, and its push leaves
    /// before it reads the `removed` the session fanned: at the version it
    /// holds, and at a base another page's edit made stale before the
    /// removal. Each push is refused by that name whatever version it names,
    /// never answered as stale, applied in no part and fanned to no other
    /// page, and the session stays removed: nothing is written, and no file
    /// comes back.
    #[tokio::test]
    async fn a_push_into_a_removed_session_is_refused_as_removed() {
        let mut outcomes = Vec::new();
        for stale in [false, true] {
            let (_cfg, root, state) = note_state();
            let (address, server) = serve(state.clone()).await;
            let (mut page, snapshot) = attach_note(address).await;
            let (mut peer, _) = attach_note(address).await;
            let epoch = epoch_of(&snapshot);
            if stale {
                // The peer's edit lands and is written before the removal,
                // and the page pushes at the base it held before that edit.
                send_text(
                    &mut peer,
                    format!(
                        r#"{{"type":"push","version":0,"epoch":"{epoch}","updates":{APPEND_X}}}"#
                    ),
                )
                .await;
                let (_, answer, _) = answer_to_push(&mut peer).await;
                assert_eq!(answer["type"], "push-ok", "fixture: {answer}");
                let session = state.doc_sessions.get("a.md").expect("the session lives");
                let workspace = state.try_workspace().unwrap();
                assert!(
                    flush_session(&session, &workspace, &SelfWrites::new()).await,
                    "fixture: the peer's edit is written"
                );
                frames_until_quiet(&mut page).await;
                frames_until_quiet(&mut peer).await;
            }
            let session = remove_the_note(&state, root.path()).await;

            send_text(
                &mut page,
                format!(r#"{{"type":"push","version":0,"epoch":"{epoch}","updates":{APPEND_X}}}"#),
            )
            .await;
            let (before, answer, close) = answer_to_push(&mut page).await;
            let heard = frames_until_quiet(&mut peer).await;
            let owned = |frames: &[Value]| -> Vec<String> {
                types(frames).into_iter().map(str::to_string).collect()
            };
            outcomes.push((
                stale,
                owned(&before),
                answer["type"].as_str().map(str::to_string),
                answer["reason"].as_str().map(str::to_string),
                close,
                owned(&heard),
                after_a_flush(&state, root.path(), &session).await,
            ));
            server.abort();
        }
        let refused = |stale: bool, text: &str, version: u64| {
            (
                stale,
                vec!["removed".to_string()],
                Some("error".to_string()),
                Some("removed".to_string()),
                Some((1008, "removed".to_string())),
                vec!["removed".to_string()],
                (true, text.to_string(), version, None, false),
            )
        };
        assert_eq!(
            outcomes,
            [
                refused(false, "one note\n", 0),
                refused(true, "one note\nx", 1)
            ],
            "(a stale base, what the page heard before the answer, the answer, its reason, \
             the close, what the other page heard, and after a flush (removed, text, \
             version, file time, a file at the path))"
        );
    }

    // ---- a push while a move holds the file, over a real route ------------

    /// A move of `from` to `to` through the tenant's router: its status.
    async fn post_move(state: Arc<AppState>, from: &str, to: &str) -> axum::http::StatusCode {
        use tower::ServiceExt;
        let body = serde_json::json!({ "from": from, "to": to }).to_string();
        crate::router(state)
            .oneshot(
                axum::http::Request::post("/api/move")
                    .header(axum::http::header::CONTENT_TYPE, "application/json")
                    .body(axum::body::Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap()
            .status()
    }

    /// Whether `count` holders reach the lock of `path` within ten seconds:
    /// a dial that waits for a move counts beside the move.
    async fn path_lock_users_reach(state: &AppState, path: &str, count: usize) -> bool {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while state.doc_sessions.path_locks().users(path) < count {
            if std::time::Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        true
    }

    /// A page with no move of its own pushes while another page's move holds
    /// the file, between the move's write and its settle: the push is
    /// refused `moving`, a reason the page dials again on, and none of it is
    /// taken. The page's dial waits for the move and meets the session as
    /// the move left it. Where the rename failed (another file has the name),
    /// that is the session at the path as it was, which takes the page's
    /// edit once; where it went through, a removed session, which refuses it
    /// `removed`, and the moved file lacks it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_push_while_a_move_holds_the_file_is_refused_moving_and_the_redial_meets_the_moves_end(
    ) {
        let mut outcomes = Vec::new();
        for rename_fails in [true, false] {
            let (_cfg, root, state) = note_state();
            let workspace = state.try_workspace().unwrap();
            if rename_fails {
                workspace.write_text("b.md", "taken\n").unwrap();
            }
            let (address, server) = serve(state.clone()).await;
            let (mut page, snapshot) = attach_note(address).await;
            let epoch = epoch_of(&snapshot);
            let push =
                format!(r#"{{"type":"push","version":0,"epoch":"{epoch}","updates":{APPEND_X}}}"#);

            let held = crate::routes::files::move_rename_hold::hold(workspace.root(), "a.md");
            let moving = tokio::spawn(post_move(state.clone(), "a.md", "b.md"));
            assert!(held.entered(), "fixture: the move reaches its seam");
            send_text(&mut page, push.clone()).await;
            let (_, refusal, refusal_close) = answer_to_push(&mut page).await;
            let mut redial = dial_query(
                address,
                &format!("path=a.md&w=win-1&version=0&epoch={epoch}"),
            )
            .await;
            assert_eq!(next_texts(&mut redial, 1).await, [HELLO]);
            let waited = path_lock_users_reach(&state, "a.md", 2).await;
            let answered_while_held =
                text_within(&mut redial, std::time::Duration::from_millis(200)).await;
            assert!(held.release_and_end(), "fixture: the move lets go");
            let moved = tokio::time::timeout(std::time::Duration::from_secs(10), moving)
                .await
                .expect("the move is answered once its seam lets go")
                .unwrap();
            let opening = frames_until_quiet(&mut redial).await;
            send_text(&mut redial, push).await;
            let (_, answer, answer_close) = answer_to_push(&mut redial).await;
            let session = state.doc_sessions.get("a.md").expect("the session lives");
            flush_session(&session, &workspace, &SelfWrites::new()).await;
            let read = |path: &str| std::fs::read_to_string(root.path().join(path)).ok();
            outcomes.push((
                rename_fails,
                refusal,
                refusal_close,
                waited,
                answered_while_held,
                moved,
                types(&opening)
                    .into_iter()
                    .map(str::to_string)
                    .collect::<Vec<_>>(),
                answer["type"].as_str().map(str::to_string),
                answer["reason"].as_str().map(str::to_string),
                answer_close,
                read("a.md"),
                read("b.md"),
            ));
            server.abort();
        }
        let refusal = serde_json::json!({
            "type": "error",
            "message": "the file is being moved; the edit was not applied and is sent again later",
            "reason": "moving",
        });
        let moving_close = Some((1008, "moving".to_string()));
        let opening = |removed: bool| {
            let mut types = vec!["updates", "conflict", "flush"];
            if removed {
                types.push("removed");
            }
            types.into_iter().map(str::to_string).collect::<Vec<_>>()
        };
        assert_eq!(
            outcomes,
            [
                (
                    true,
                    refusal.clone(),
                    moving_close.clone(),
                    true,
                    None,
                    axum::http::StatusCode::CONFLICT,
                    opening(false),
                    Some("push-ok".to_string()),
                    None,
                    None,
                    Some("one note\nx".to_string()),
                    Some("taken\n".to_string()),
                ),
                (
                    false,
                    refusal,
                    moving_close,
                    true,
                    None,
                    axum::http::StatusCode::OK,
                    opening(true),
                    Some("error".to_string()),
                    Some("removed".to_string()),
                    Some((1008, "removed".to_string())),
                    None,
                    Some("one note\n".to_string()),
                ),
            ],
            "(the rename fails, the answer to the push during the move, its close, the \
             redial waited on the path's lock, a frame it heard while the move held, the \
             move, the redial's opening, the answer to its push, its reason, its close, \
             a.md and b.md after a flush)"
        );
    }

    #[test]
    fn recovery_persistence_stays_off_ack_path_and_never_rejects_mutation() {
        let doc = include_str!("doc.rs");
        let scene = include_str!("scene.rs");
        let files = include_str!("files.rs");
        let ack_path_write = ["persist", "recovery"].join("_");
        assert!(!doc.contains("\"recovery-write\""));
        assert!(!scene.contains("\"recovery-write\""));
        assert!(!doc.contains(&ack_path_write));
        assert!(!scene.contains(&ack_path_write));
        assert!(!files.contains("persist document conflict resolution"));
        assert!(!files.contains("persist scene conflict resolution"));
    }
}

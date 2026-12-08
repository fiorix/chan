//! Live Excalidraw scene sessions: the `/api/scene/ws` WebSocket
//! route.
//!
//! One duplex socket per (canvas mount, scene) attachment, modeled on
//! the doc route: scene traffic is per-path and a lost frame would
//! silently diverge a peer, so every attachment gets its own lossless
//! per-socket FIFO. chan-server is the central authority in an
//! element-level last-writer-wins model: clients push `{elements,
//! appState?, files?}`, the authority merges each element by
//! Excalidraw's version/versionNonce rule and fans the accepted values
//! to the other attachments. There is no version gate, no rebase, and
//! no incremental catch-up: every (re)attach gets a full snapshot,
//! tombstones included.
//!
//! Every accepted upgrade opens with a `hello` frame, sent before the
//! session is attached. The snapshot follows it, or the `error` frame of
//! a dial this route refuses.
//!
//! The frame enums below ARE the wire contract the SPA's sceneSync
//! layer builds against; the serde tests in this module pin every tag,
//! field name, and shape. Change a pin only together with the client.

use std::sync::atomic::Ordering;
use std::sync::Arc;

use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::State;
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::extract::Query;
use crate::routes::doc::names_another_root;
use crate::routes::files::FileRoot;
use crate::scene_sessions::scene::SceneError;
use crate::scene_sessions::{AttachError, PushError};
use crate::signal::now_unix_secs;
use crate::state::AppState;

/// Query parameters for `GET /api/scene/ws`.
#[derive(Debug, Deserialize)]
pub struct SceneQuery {
    h: Option<String>,
    /// Workspace-relative POSIX path of the scene to attach.
    path: String,
    /// The attaching window's `window_id`. Presence only: it labels
    /// this attachment's cursor via the session roster (two panes of
    /// one window may attach the same scene).
    w: String,
    /// The file root the dial names. A session serves the workspace root
    /// alone, as `names_another_root` says.
    #[serde(default)]
    root: Option<FileRoot>,
    /// A draft's lifetime id. Carrying one names the draft root.
    #[serde(default)]
    draft_id: Option<String>,
}

/// The sentence of the error frame a dial hears when it names another file
/// root.
const WORKSPACE_FILES_ONLY: &str = "scene sessions serve workspace files only: \
     a draft is read and written through /api/fs with root=draft";

#[derive(Debug, Deserialize)]
#[serde(tag = "type")]
enum ClientFrame {
    /// Submit locally-changed elements (and optionally the whole
    /// appState object and newly-added file entries). Elements always
    /// merge through the authority's LWW rule; a push is never stale.
    /// `elements` is required (an appState-only push sends `[]`).
    #[serde(rename = "push")]
    Push {
        elements: Vec<Value>,
        #[serde(default, rename = "appState")]
        app_state: Option<Value>,
        #[serde(default)]
        files: Option<Value>,
    },
    /// Local pointer moved. Canvas coordinates, client-throttled; the
    /// server stores the latest and fans to the other attachments.
    #[serde(rename = "cursor")]
    Cursor {
        x: f64,
        y: f64,
        #[serde(default)]
        tool: Option<String>,
        #[serde(default)]
        selected: Option<Vec<String>>,
    },
}

/// A peer cursor as other attachments see it. `id` is the server
/// attach id, NOT the window id; `w` is the owning window, resolved to
/// a display name through the session roster.
#[derive(Debug, Serialize)]
pub(crate) struct PeerSceneCursor {
    pub(crate) id: u64,
    pub(crate) w: String,
    pub(crate) x: f64,
    pub(crate) y: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) tool: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) selected: Option<Vec<String>>,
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
    /// Full scene state: answers every attach and any hard resync.
    /// `elements` includes tombstones so a stale local element cannot
    /// win reconciliation against a delete. `mtime_ns` is the
    /// flushed-to-disk CAS token as a decimal string (the `/api/fs`
    /// convention), null when the disk state is unknown. `size` is the
    /// saved file size paired with that token, omitted when unknown.
    /// `conflicted` mirrors the retained disk-conflict state so a fresh attach can
    /// surface the resolve UI immediately.
    #[serde(rename = "snapshot")]
    Snapshot {
        path: String,
        version: u64,
        elements: Vec<Value>,
        #[serde(rename = "appState")]
        app_state: Value,
        files: Value,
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
        cursors: Vec<PeerSceneCursor>,
    },
    /// One accepted mutation's values, fanned to the OTHER attachments
    /// (the sender's confirmation is its `push-ok`; there is no
    /// own-echo). `appState` and `files` appear only when the mutation
    /// carried them; `version` is the session version after the
    /// commit.
    #[serde(rename = "update")]
    Update {
        version: u64,
        elements: Vec<Value>,
        #[serde(rename = "appState", skip_serializing_if = "Option::is_none")]
        app_state: Option<Value>,
        #[serde(skip_serializing_if = "Option::is_none")]
        files: Option<Value>,
    },
    /// The in-flight push merged; `version` is the session version
    /// after the merge (unchanged when every pushed element lost the
    /// merge). `changed` says whether the push changed the authority's
    /// scene: when it did, the authority is dirty until its next `flush`
    /// frame; when it did not, the push left nothing to write.
    #[serde(rename = "push-ok")]
    PushOk { version: u64, changed: bool },
    /// A peer's pointer moved. Same fields as a `snapshot.cursors`
    /// entry.
    #[serde(rename = "cursor")]
    Cursor {
        id: u64,
        w: String,
        x: f64,
        y: f64,
        #[serde(skip_serializing_if = "Option::is_none")]
        tool: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        selected: Option<Vec<String>>,
    },
    /// A peer detached; drop its cursor.
    #[serde(rename = "cursor-gone")]
    CursorGone { id: u64 },
    /// The authority flushed to disk (`dirty: false` plus the fresh
    /// `mtime_ns` token and saved file `size`) or repeatedly failed to
    /// (an `error` message; the session stays live and the content is safe
    /// in memory and in every client). Clients stamp `savedMtimeNs` from
    /// `mtime_ns`.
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
    /// The disk side of the conflict the session holds changed: another
    /// program wrote the file again, rewrote its bytes at another time,
    /// removed it or created it, and the conflict now holds the file as it
    /// is. `active` is always true, the shape of the document socket's
    /// frame. `disk_mtime_ns` is the file's time as the conflict holds it,
    /// same encoding as `mtime_ns` elsewhere, absent for a gone file: the
    /// time an overwrite names. `disk_side` is the side's name, which an
    /// overwrite names back: an opaque string that moves whenever the side's
    /// bytes or its time do, so it tells apart two sides at one time. A
    /// conflict's start and end are not told by this frame: a snapshot's
    /// `conflicted` and a resolution's frames and answer tell them.
    #[serde(rename = "conflict")]
    Conflict {
        active: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        disk_mtime_ns: Option<String>,
        disk_side: String,
    },
    /// The file vanished on disk. The client routes into its
    /// missing-file machinery; the server keeps the session but stops
    /// flushing and takes no push until a file is back at the path.
    #[serde(rename = "removed")]
    Removed,
    /// Protocol error (malformed frame, bad element payload, oversized
    /// scene, a push into a session whose file is gone or that a move of its
    /// file holds), followed by the server closing this attachment.
    #[serde(rename = "error")]
    Error {
        message: String,
        reason: &'static str,
    },
    /// Registry-initiated teardown (storage reset, metadata import,
    /// shutdown).
    #[serde(rename = "closed")]
    Closed { reason: &'static str },
}

/// Largest client message the scene socket reads; tungstenite refuses a
/// longer one at its frame header, before buffering it. The scene budget
/// decides everything under it: new scenes may reach `TEXT_WRITE_LIMIT`
/// (2 MiB) and a legacy scene its own larger size, and a push carries only
/// changed elements and newly added files. Eight times the new-scene budget
/// leaves room for any push that budget can accept on an ordinary scene;
/// only a legacy scene over 16 MiB rewritten in one push meets the cap.
const SCENE_WS_MESSAGE_LIMIT: usize = 16 * 1024 * 1024;

pub async fn api_scene_ws(
    State(state): State<Arc<AppState>>,
    Query(query): Query<SceneQuery>,
    ws: WebSocketUpgrade,
) -> Response {
    // A missing workspace still upgrades and answers an error FRAME
    // before closing, symmetric with attach failures: the frame's reason
    // tells the page that a redial can succeed.
    let workspace = state.try_workspace();
    let clients = state.client_sessions.clone();
    let holder = query.h.clone();
    let window = query.w.clone();
    ws.max_message_size(SCENE_WS_MESSAGE_LIMIT)
        .max_frame_size(SCENE_WS_MESSAGE_LIMIT)
        .on_upgrade(move |socket| {
            crate::client_connections::serve(
                socket,
                clients,
                holder,
                window,
                "scene",
                move |mut socket, client| async move {
                    let _client = client;
                    // The hello is the first frame of every accepted upgrade:
                    // nothing that can take time or fail runs between the upgrade
                    // and it. The look for the workspace ran before the upgrade
                    // and its answer is read after the hello. A peer that is
                    // already gone gets no session.
                    if !send_hello(&mut socket).await {
                        return;
                    }
                    // Ahead of the workspace's answer: a tenant with no workspace
                    // tells a dial to come back, and no redial of this one can
                    // attach. The reason is the one a page stops redialing on.
                    if names_another_root(query.root, query.draft_id.as_deref()) {
                        error_close(&mut socket, WORKSPACE_FILES_ONLY, "attach-failed").await;
                        return;
                    }
                    match workspace {
                        Ok(workspace) => scene_ws(socket, state, workspace, query).await,
                        Err(e) => error_close(&mut socket, &e.to_string(), "no-workspace").await,
                    }
                },
            )
        })
        .into_response()
}

async fn scene_ws(
    mut socket: WebSocket,
    state: Arc<AppState>,
    workspace: Arc<chan_workspace::Workspace>,
    query: SceneQuery,
) {
    state
        .last_activity
        .store(now_unix_secs(), Ordering::Relaxed);
    let mut handle = match state
        .scene_sessions
        .attach(&workspace, &query.path, &query.w)
        .await
    {
        Ok(handle) => handle,
        Err(e) => {
            // The error FRAME must precede the close: its reason is
            // what stops the page from redialing a path that cannot
            // attach, and names a drawing whose record cannot fit as the
            // doc route names such a document.
            let reason = match e {
                AttachError::RecordTooLarge => "doc-too-large",
                _ => "attach-failed",
            };
            error_close(&mut socket, &e.to_string(), reason).await;
            return;
        }
    };
    // The socket holds no workspace past its attach: an open canvas must
    // not keep a storage reset or a metadata import from draining it.
    // Nothing the socket does from here reads the workspace.
    drop(workspace);
    let mut frames = handle.take_frames();
    let mut shutdown_rx = state.shutdown_rx.clone();
    // Counted until the socket ends, as a document socket is.
    let _telling = state.tenant_stop.telling();
    let mut tasks_ended = state.tenant_stop.tasks_ended();
    // Set once the tenant is told to shut down. The socket then stops
    // reading and forwards its session's frames until the close's last one
    // has gone out, and only then closes: the page hears whether its drawing
    // is kept, or lost on the server, before its transport ends. It waits
    // for that close until this instant, or until the tenant's tasks have
    // ended without it.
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
                        Ok(ClientFrame::Push { elements, app_state, files }) => {
                            state.last_activity.store(now_unix_secs(), Ordering::Relaxed);
                            if let Err(e) = handle.push(elements, app_state, files) {
                                error_close(&mut socket, &e.to_string(), push_error_reason(&e))
                                    .await;
                                break;
                            }
                        }
                        Ok(ClientFrame::Cursor { x, y, tool, selected }) => {
                            state.last_activity.store(now_unix_secs(), Ordering::Relaxed);
                            handle.cursor(x, y, tool, selected);
                        }
                        Err(e) => {
                            // A frame this route cannot parse means a
                            // desynced or drifted peer: per the contract,
                            // error loudly and close, never a silent drop.
                            error_close(
                                &mut socket,
                                &format!("invalid scene frame: {e}"),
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
                            "binary frames are not in the scene contract",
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
                    Err(e) => {
                        // The client's own limit error, told by name: it is
                        // permanent for this scene, and a bare drop would read
                        // as a network blip the client reconnects and resends
                        // into.
                        if exceeds_message_limit(e) {
                            error_close(
                                &mut socket,
                                &format!(
                                    "scene message exceeds the {SCENE_WS_MESSAGE_LIMIT}-byte limit"
                                ),
                                "doc-too-large",
                            )
                            .await;
                        }
                        break;
                    }
                }
            }
            frame = frames.recv() => {
                match frame {
                    // Frames are pre-serialized under the session state
                    // lock; forward verbatim so per-socket order stays
                    // consistent.
                    Some(raw) => {
                        if socket.send(Message::text(raw)).await.is_err() {
                            break;
                        }
                    }
                    // Outbox senders gone: registry teardown (`closed`
                    // was the final frame, but for the process's exit
                    // over a drawing its close kept) or this attach was
                    // evicted.
                    None => {
                        let stopping = (shutting_down.is_some() || *shutdown_rx.borrow())
                            && !handle.told_closed();
                        let close =
                            super::editor_close_frame(&state, stopping, "scene session closed");
                        let _ = socket.send(Message::Close(Some(close))).await;
                        break;
                    }
                }
            }
            () = super::editor_close_unanswered(shutting_down, &mut tasks_ended),
                if shutting_down.is_some() =>
            {
                // The close's frames did not come, as for a document socket.
                // A drawing whose outcome is not known stops its board at an
                // exit too: it carries no object id, so a board that dialled
                // again would take the restarted server's scene as current.
                let stop = state.tenant_stop.kind();
                let unconfirmed = handle.unconfirmed_at_shutdown(stop);
                let stops = stop == chan_library::StopKind::Close || unconfirmed.is_some();
                if let Some(frame) = unconfirmed {
                    let _ = socket.send(Message::text(frame)).await;
                }
                if stops {
                    let closed = serde_json::to_string(&ServerFrame::Closed { reason: "shutdown" })
                        .unwrap_or_else(|_| r#"{"type":"closed","reason":"shutdown"}"#.to_string());
                    let _ = socket.send(Message::text(closed)).await;
                }
                let close = super::editor_close_frame(&state, !stops, "scene session closed");
                let _ = socket.send(Message::Close(Some(close))).await;
                break;
            }
        }
    }
    // Dropping `handle` detaches: cursor-gone fan; a 1->0 transition
    // stamps the detach grace and requests a prompt flush.
}

/// Whether a read failed because the peer's message or frame passed the
/// socket's size limit, as opposed to a transport or protocol failure.
fn exceeds_message_limit(error: axum::Error) -> bool {
    use tokio_tungstenite::tungstenite::Error;
    error
        .into_inner()
        .downcast_ref::<Error>()
        .is_some_and(|error| matches!(error, Error::Capacity(_)))
}

/// Map a rejected push onto the contract's `error.reason` values.
/// `doc-too-large` matches the doc route's permanent-degrade reason so
/// the client treats both sync flavors' capacity errors identically.
fn push_error_reason(e: &PushError) -> &'static str {
    match e {
        PushError::Scene(SceneError::TooLarge { .. }) => "doc-too-large",
        PushError::Scene(SceneError::Invalid(_)) => "bad-scene",
        PushError::Closed => "session-closed",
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
    use crate::scene_sessions::SceneRegistry;
    use serde_json::json;
    use tempfile::TempDir;

    fn enc(frame: &ServerFrame) -> String {
        serde_json::to_string(frame).expect("serialize server frame")
    }

    // ---- client -> server ----------------------------------------------

    #[test]
    fn client_push_decodes_the_pinned_shape() {
        let frame: ClientFrame = serde_json::from_str(
            r#"{"type":"push","elements":[{"id":"x","version":2,"versionNonce":7}],
                "appState":{"gridSize":20},"files":{"f1":{"dataURL":"data:x"}}}"#,
        )
        .unwrap();
        match frame {
            ClientFrame::Push {
                elements,
                app_state,
                files,
            } => {
                assert_eq!(elements.len(), 1);
                assert_eq!(elements[0]["id"], "x");
                assert_eq!(app_state, Some(json!({"gridSize": 20})));
                assert_eq!(files, Some(json!({"f1": {"dataURL": "data:x"}})));
            }
            other => panic!("expected Push, got {other:?}"),
        }

        // appState and files are optional; elements is not (an
        // appState-only push sends []).
        let frame: ClientFrame = serde_json::from_str(r#"{"type":"push","elements":[]}"#).unwrap();
        let ClientFrame::Push {
            elements,
            app_state,
            files,
        } = frame
        else {
            panic!("expected Push");
        };
        assert!(elements.is_empty());
        assert!(app_state.is_none());
        assert!(files.is_none());
        assert!(
            serde_json::from_str::<ClientFrame>(r#"{"type":"push"}"#).is_err(),
            "elements is required"
        );
    }

    #[test]
    fn client_cursor_decodes_with_optional_tool_and_selection() {
        let frame: ClientFrame = serde_json::from_str(
            r#"{"type":"cursor","x":10.5,"y":-3,"tool":"freedraw","selected":["a","b"]}"#,
        )
        .unwrap();
        match frame {
            ClientFrame::Cursor {
                x,
                y,
                tool,
                selected,
            } => {
                assert_eq!(x, 10.5);
                assert_eq!(y, -3.0);
                assert_eq!(tool.as_deref(), Some("freedraw"));
                assert_eq!(selected, Some(vec!["a".to_string(), "b".to_string()]));
            }
            other => panic!("expected Cursor, got {other:?}"),
        }
        let frame: ClientFrame = serde_json::from_str(r#"{"type":"cursor","x":0,"y":0}"#).unwrap();
        let ClientFrame::Cursor { tool, selected, .. } = frame else {
            panic!("expected Cursor");
        };
        assert!(tool.is_none());
        assert!(selected.is_none());
    }

    #[test]
    fn client_unknown_or_malformed_frames_reject() {
        // Unknown tags and missing fields are protocol errors (the
        // route answers `error` + close, never a silent drop), so the
        // decode itself must fail.
        for bad in [
            r#"{"type":"nope"}"#,
            r#"{"elements":[]}"#,
            r#"{"type":"pull","version":1}"#,
            r#"{"type":"cursor","x":1}"#,
            r#"{"type":"cursor","x":"a","y":2}"#,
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
            path: "boards/b.excalidraw".into(),
            version: 3,
            elements: vec![json!({"id":"x","version":1,"versionNonce":2,"isDeleted":false})],
            app_state: json!({"gridSize": 20}),
            files: json!({"f1": {"dataURL": "data:x"}}),
            dirty: false,
            conflicted: false,
            conflict_disk_mtime_ns: None,
            conflict_disk_side: None,
            mtime_ns: Some("1751234567890123456".into()),
            size: None,
            cursors: vec![PeerSceneCursor {
                id: 7,
                w: "win-1".into(),
                x: 4.5,
                y: 6.0,
                tool: None,
                selected: None,
            }],
        };
        assert_eq!(
            enc(&full),
            r#"{"type":"snapshot","path":"boards/b.excalidraw","version":3,"elements":[{"id":"x","isDeleted":false,"version":1,"versionNonce":2}],"appState":{"gridSize":20},"files":{"f1":{"dataURL":"data:x"}},"dirty":false,"conflicted":false,"mtime_ns":"1751234567890123456","cursors":[{"id":7,"w":"win-1","x":4.5,"y":6.0}]}"#
        );
        // Disk state unknown (e.g. after `removed`): mtime_ns is null,
        // not omitted; the client stamps savedMtimeNs unconditionally.
        let unknown = ServerFrame::Snapshot {
            path: "b".into(),
            version: 0,
            elements: vec![],
            app_state: json!({}),
            files: json!({}),
            dirty: true,
            conflicted: false,
            conflict_disk_mtime_ns: None,
            conflict_disk_side: None,
            mtime_ns: None,
            size: None,
            cursors: vec![],
        };
        assert_eq!(
            enc(&unknown),
            r#"{"type":"snapshot","path":"b","version":0,"elements":[],"appState":{},"files":{},"dirty":true,"conflicted":false,"mtime_ns":null,"cursors":[]}"#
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
                path: "b".into(),
                version: 1,
                elements: vec![],
                app_state: json!({}),
                files: json!({}),
                dirty: true,
                conflicted: true,
                conflict_disk_mtime_ns: Some(side),
                conflict_disk_side: Some("0123456789abcdef".into()),
                mtime_ns: Some("1751234567890123456".into()),
                size: None,
                cursors: vec![],
            };
            assert_eq!(
                enc(&conflicted),
                format!(
                    r#"{{"type":"snapshot","path":"b","version":1,"elements":[],"appState":{{}},"files":{{}},"dirty":true,"conflicted":true,"conflict_disk_mtime_ns":{named},"conflict_disk_side":"0123456789abcdef","mtime_ns":"1751234567890123456","cursors":[]}}"#
                )
            );
        }
    }

    #[test]
    fn server_update_and_push_ok_pin_the_wire_shape() {
        let update = ServerFrame::Update {
            version: 4,
            elements: vec![json!({"id":"x","version":6,"versionNonce":9,"isDeleted":false})],
            app_state: None,
            files: None,
        };
        assert_eq!(
            enc(&update),
            r#"{"type":"update","version":4,"elements":[{"id":"x","isDeleted":false,"version":6,"versionNonce":9}]}"#
        );
        let full = ServerFrame::Update {
            version: 5,
            elements: vec![],
            app_state: Some(json!({"viewBackgroundColor": "#fff"})),
            files: Some(json!({"f2": {"dataURL": "data:y"}})),
        };
        assert_eq!(
            enc(&full),
            r##"{"type":"update","version":5,"elements":[],"appState":{"viewBackgroundColor":"#fff"},"files":{"f2":{"dataURL":"data:y"}}}"##
        );
        assert_eq!(
            enc(&ServerFrame::PushOk {
                version: 5,
                changed: true
            }),
            r#"{"type":"push-ok","version":5,"changed":true}"#
        );
        assert_eq!(
            enc(&ServerFrame::PushOk {
                version: 5,
                changed: false
            }),
            r#"{"type":"push-ok","version":5,"changed":false}"#
        );
    }

    #[test]
    fn server_cursor_frames_pin_the_wire_shape() {
        let moved = ServerFrame::Cursor {
            id: 7,
            w: "win-1".into(),
            x: 10.0,
            y: 20.25,
            tool: Some("selection".into()),
            selected: Some(vec!["x".into()]),
        };
        assert_eq!(
            enc(&moved),
            r#"{"type":"cursor","id":7,"w":"win-1","x":10.0,"y":20.25,"tool":"selection","selected":["x"]}"#
        );
        let bare = ServerFrame::Cursor {
            id: 7,
            w: "win-1".into(),
            x: 0.0,
            y: 0.0,
            tool: None,
            selected: None,
        };
        assert_eq!(
            enc(&bare),
            r#"{"type":"cursor","id":7,"w":"win-1","x":0.0,"y":0.0}"#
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
    fn server_conflict_pins_the_wire_shape() {
        let present = ServerFrame::Conflict {
            active: true,
            disk_mtime_ns: Some("1751234567890123456".into()),
            disk_side: "0123456789abcdef".into(),
        };
        assert_eq!(
            enc(&present),
            r#"{"type":"conflict","active":true,"disk_mtime_ns":"1751234567890123456","disk_side":"0123456789abcdef"}"#
        );
        // A conflict over a gone file names no time, and the side's name.
        let gone = ServerFrame::Conflict {
            active: true,
            disk_mtime_ns: None,
            disk_side: "0123456789abcdef".into(),
        };
        assert_eq!(
            enc(&gone),
            r#"{"type":"conflict","active":true,"disk_side":"0123456789abcdef"}"#
        );
    }

    #[test]
    fn server_lifecycle_frames_pin_the_wire_shape() {
        assert_eq!(enc(&ServerFrame::Hello), r#"{"type":"hello"}"#);
        assert_eq!(enc(&ServerFrame::Removed), r#"{"type":"removed"}"#);
        assert_eq!(
            enc(&ServerFrame::Error {
                message: "bad element".into(),
                reason: "bad-scene",
            }),
            r#"{"type":"error","message":"bad element","reason":"bad-scene"}"#
        );
        assert_eq!(
            enc(&ServerFrame::Closed { reason: "reset" }),
            r#"{"type":"closed","reason":"reset"}"#
        );
    }

    #[test]
    fn scene_query_decodes_path_and_w() {
        // Axum's Query extractor deserializes through serde exactly
        // like this; pin the parameter names the SPA puts in the URL.
        let q: SceneQuery =
            serde_json::from_str(r#"{"path":"boards/b.excalidraw","w":"win-1"}"#).unwrap();
        assert_eq!(q.path, "boards/b.excalidraw");
        assert_eq!(q.w, "win-1");
        assert!(serde_json::from_str::<SceneQuery>(r#"{"path":"a"}"#).is_err());
        assert!(serde_json::from_str::<SceneQuery>(r#"{"w":"win-1"}"#).is_err());
    }

    #[test]
    fn push_error_reasons_are_pinned() {
        assert_eq!(
            push_error_reason(&PushError::Scene(SceneError::TooLarge {
                bytes: 3,
                limit: 2
            })),
            "doc-too-large"
        );
        assert_eq!(
            push_error_reason(&PushError::Scene(SceneError::Invalid("x"))),
            "bad-scene"
        );
        assert_eq!(push_error_reason(&PushError::Closed), "session-closed");
        assert_eq!(push_error_reason(&PushError::Resetting), "resetting");
        assert_eq!(push_error_reason(&PushError::Removed), "removed");
        assert_eq!(push_error_reason(&PushError::Moving), "moving");
    }

    // ---- the socket's message limit, over a real route --------------------

    type Client = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;

    /// A tenant's state over one workspace holding an empty board.
    fn board_state() -> (TempDir, TempDir, Arc<AppState>) {
        let cfg = TempDir::new().expect("temp config");
        let root = TempDir::new().expect("temp workspace");
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        workspace
            .write_text(
                "b.excalidraw",
                r#"{"type":"excalidraw","version":2,"source":"t","elements":[],"appState":{},"files":{}}"#,
            )
            .unwrap();
        let state = Arc::new(crate::state::test_support::workspace_app_state(
            lib,
            root.path().to_path_buf(),
            workspace,
        ));
        (cfg, root, state)
    }

    /// Serve the scene route over `state` on a loopback port.
    async fn serve(state: Arc<AppState>) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
        let app = axum::Router::new()
            .route("/api/scene/ws", axum::routing::get(api_scene_ws))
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
            "ws://{address}/api/scene/ws?path={path}&w=win-1"
        ))
        .await
        .expect("dial the scene route");
        client
    }

    /// Serve the scene route over one workspace holding an empty board and
    /// attach a client to it, past its hello and its opening snapshot.
    async fn attached_client() -> (TempDir, TempDir, Client, tokio::task::JoinHandle<()>) {
        let (cfg, root, state) = board_state();
        let (address, server) = serve(state).await;
        let mut client = dial(address, "b.excalidraw").await;
        let hello = next_frame(&mut client).await;
        assert_eq!(hello["type"], "hello", "{hello}");
        let snapshot = next_frame(&mut client).await;
        assert_eq!(snapshot["type"], "snapshot", "{snapshot}");
        (cfg, root, client, server)
    }

    async fn next_frame(client: &mut Client) -> Value {
        use futures::StreamExt;
        loop {
            let message = tokio::time::timeout(std::time::Duration::from_secs(30), client.next())
                .await
                .expect("a frame within the deadline")
                .expect("socket open")
                .expect("frame read");
            if let tokio_tungstenite::tungstenite::Message::Text(text) = message {
                return serde_json::from_str(&text).expect("server frames are JSON");
            }
        }
    }

    async fn error_after_sending(bytes: usize) -> Value {
        use futures::{SinkExt, StreamExt};
        let (_cfg, _root, client, server) = attached_client().await;
        let (mut sink, mut stream) = client.split();
        // Send from its own task, as a page does, so the refusal can be read
        // while the upload is still in flight. The send itself may fail when
        // the server stops reading mid-message; the frame is the verdict.
        // Not JSON, so a message the socket reads in full is a malformed
        // frame and one it refuses at the transport is the size error.
        let upload = tokio::spawn(async move {
            let _ = sink
                .send(tokio_tungstenite::tungstenite::Message::text(
                    "x".repeat(bytes),
                ))
                .await;
        });
        let frame = loop {
            let message = tokio::time::timeout(std::time::Duration::from_secs(30), stream.next())
                .await
                .expect("a frame within the deadline")
                .expect("an error frame before the socket ends");
            let Ok(tokio_tungstenite::tungstenite::Message::Text(text)) = message else {
                panic!("expected an error frame, got {message:?}");
            };
            let frame: Value = serde_json::from_str(&text).expect("server frames are JSON");
            if frame["type"] == "error" {
                break frame;
            }
        };
        upload.abort();
        server.abort();
        frame
    }

    #[tokio::test]
    async fn a_message_at_the_limit_is_read_in_full() {
        let frame = error_after_sending(SCENE_WS_MESSAGE_LIMIT).await;
        assert_eq!(frame["reason"], "malformed-frame", "{frame}");
    }

    #[tokio::test]
    async fn a_message_past_the_limit_is_refused_by_name_before_parsing() {
        let frame = error_after_sending(SCENE_WS_MESSAGE_LIMIT + 1).await;
        assert_eq!(frame["reason"], "doc-too-large", "{frame}");
        assert!(
            frame["message"]
                .as_str()
                .is_some_and(|m| m.contains(&SCENE_WS_MESSAGE_LIMIT.to_string())),
            "the refusal names the limit: {frame}"
        );
    }

    // ---- the opening frame, over a real route -----------------------------

    const HELLO: &str = r#"{"type":"hello"}"#;

    /// The page's attach window: how long it waits for a socket's first
    /// frame before it counts the dial as failed.
    const ATTACH_WINDOW: std::time::Duration = std::time::Duration::from_secs(5);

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
                let (_cfg, _root, state) = board_state();
                let (address, server) = serve(state).await;
                // A first attach reads the board on the blocking pool. Hold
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

                let mut client = dial(address, "b.excalidraw").await;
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
                let second = next_frame(&mut client).await;
                assert_eq!(second["type"], "snapshot", "{second}");
                server.abort();
            });
    }

    #[tokio::test]
    async fn a_missing_workspace_hears_hello_then_its_error_frame_and_the_close() {
        let (address, server) = serve(crate::state::test_support::make_test_state(false)).await;
        let (texts, close) = whole_exchange(address, "b.excalidraw").await;
        assert_hello_then_refusal(&texts, close, "no-workspace");
        server.abort();
    }

    #[tokio::test]
    async fn a_failed_attach_hears_hello_then_its_error_frame_and_the_close() {
        let (_cfg, _root, state) = board_state();
        let (address, server) = serve(state).await;
        let (texts, close) = whole_exchange(address, "missing.excalidraw").await;
        assert_hello_then_refusal(&texts, close, "attach-failed");
        server.abort();
    }

    /// A drawing whose recovery record could not be written is refused live
    /// editing with the reason a page stops for good on, as a document is:
    /// seven million backslashes in a text element take two bytes each in
    /// the file and four in each of the record's two copies, past the
    /// reader's 50 MiB limit.
    #[tokio::test]
    async fn a_drawing_whose_record_cannot_fit_hears_doc_too_large() {
        let (_cfg, root, state) = board_state();
        let text = "\\".repeat(7 * 1024 * 1024);
        let big = serde_json::json!({
            "type": "excalidraw", "version": 2, "source": "t",
            "elements": [{"id": "t", "type": "text", "version": 1, "versionNonce": 1,
                          "index": "a1", "isDeleted": false, "text": text}],
            "appState": {}, "files": {},
        })
        .to_string();
        std::fs::write(root.path().join("big.excalidraw"), big).unwrap();
        let (address, server) = serve(state).await;
        let (texts, close) = whole_exchange(address, "big.excalidraw").await;
        assert_hello_then_refusal(&texts, close, "doc-too-large");
        server.abort();
    }

    // ---- a push into a session in the removed state, over a real route ----

    /// The answer to the push a board just sent, the first frame that answers
    /// a push (`push-ok` or `error`), and after an `error` the close that
    /// follows it, by code and reason.
    async fn answer_to_push(client: &mut Client) -> (Value, Option<(u16, String)>) {
        use futures::StreamExt;
        use tokio_tungstenite::tungstenite::Message as Sent;
        let answer = loop {
            let frame = next_frame(client).await;
            if matches!(frame["type"].as_str(), Some("push-ok" | "error")) {
                break frame;
            }
        };
        if answer["type"] != "error" {
            return (answer, None);
        }
        let close = tokio::time::timeout(std::time::Duration::from_secs(30), client.next())
            .await
            .expect("the close within the deadline");
        match close {
            Some(Ok(Sent::Close(Some(frame)))) => (
                answer,
                Some((u16::from(frame.code), frame.reason.to_string())),
            ),
            other => panic!("expected the policy close, got {other:?}"),
        }
    }

    /// A board pushes into a drawing session in the removed state: one
    /// attached as another program deletes its file, which pushes before it
    /// reads the `removed` the session fanned, and one that dials after the
    /// file went and pushes what it holds at its snapshot, before it reads
    /// the `removed` that follows. Each push is refused by that name and
    /// taken in no part, and the session stays removed with its scene and
    /// version: nothing is written, and no file comes back.
    #[tokio::test]
    async fn a_drawing_push_into_a_removed_session_is_refused_as_removed() {
        use chan_workspace::{WatchEvent, WatchKind};
        use futures::SinkExt;
        let mut outcomes = Vec::new();
        for dials_after_the_removal in [false, true] {
            let (_cfg, root, state) = board_state();
            let (address, server) = serve(state.clone()).await;
            let mut first = dial(address, "b.excalidraw").await;
            assert_eq!(next_frame(&mut first).await["type"], "hello");
            assert_eq!(next_frame(&mut first).await["type"], "snapshot");
            let workspace = state.try_workspace().unwrap();
            let session = state
                .scene_sessions
                .get("b.excalidraw")
                .expect("the session lives");
            let (scene, version) = (
                session.authority_view().0,
                session.http_read_view().authority_version,
            );
            std::fs::remove_file(root.path().join("b.excalidraw")).unwrap();
            let removed = WatchEvent::file(
                WatchKind::Removed,
                "b.excalidraw",
                chan_workspace::WorkspaceGeneration::default(),
            );
            state
                .scene_sessions
                .reconcile_event(&workspace, removed)
                .await;
            session.test_backdate_pending_removal();
            state.scene_sessions.reconcile_pending(&workspace).await;
            assert!(session.is_removed(), "fixture: the session is removed");
            let (mut board, _first) = if dials_after_the_removal {
                let mut board = dial(address, "b.excalidraw").await;
                assert_eq!(next_frame(&mut board).await["type"], "hello");
                let snapshot = next_frame(&mut board).await;
                assert!(
                    snapshot["type"] == "snapshot" && snapshot["mtime_ns"].is_null(),
                    "fixture: a snapshot that names no file: {snapshot}"
                );
                (board, Some(first))
            } else {
                (first, None)
            };

            board
                .send(tokio_tungstenite::tungstenite::Message::text(
                    json!({
                        "type": "push",
                        "elements": [{"id": "typed", "type": "rectangle", "version": 1,
                                      "versionNonce": 1, "index": "a1", "isDeleted": false}],
                    })
                    .to_string(),
                ))
                .await
                .expect("send the push");
            let (answer, close) = answer_to_push(&mut board).await;
            crate::scene_sessions::flush_session(
                &session,
                &workspace,
                &crate::self_writes::SelfWrites::new(),
            )
            .await;
            let view = session.http_read_view();
            outcomes.push((
                dials_after_the_removal,
                answer["type"].as_str().map(str::to_string),
                answer["reason"].as_str().map(str::to_string),
                close,
                session.is_removed(),
                session.authority_view().0 == scene,
                view.authority_version == version,
                view.disk_mtime_ns,
                root.path().join("b.excalidraw").exists(),
            ));
            server.abort();
        }
        let refused = |dials_after_the_removal| {
            (
                dials_after_the_removal,
                Some("error".to_string()),
                Some("removed".to_string()),
                Some((1008, "removed".to_string())),
                true,
                true,
                true,
                None,
                false,
            )
        };
        assert_eq!(
            outcomes,
            [refused(false), refused(true)],
            "(dials after the removal, the answer, its reason, the close, and after a flush \
             (removed, the scene as it was, the version as it was, file time, a file at the \
             path))"
        );
    }

    // ---- a push while a move holds the file, over a real route ------------

    /// A move of `from` to `to` through the tenant's router: its status.
    async fn post_move(state: Arc<AppState>, from: &str, to: &str) -> axum::http::StatusCode {
        use tower::ServiceExt;
        let body = json!({ "from": from, "to": to }).to_string();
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
    /// a dial that waits for a move counts beside the move. Both registries
    /// take the tenant's one set of path locks.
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

    /// The types of the frames a socket hears until it is silent for 300 ms.
    async fn types_until_quiet(client: &mut Client) -> Vec<String> {
        let mut heard = Vec::new();
        while let Some(text) = text_within(client, std::time::Duration::from_millis(300)).await {
            let frame: Value = serde_json::from_str(&text).expect("server frames are JSON");
            heard.push(frame["type"].as_str().unwrap_or_default().to_string());
        }
        heard
    }

    /// A board with no move of its own pushes while another page's move
    /// holds the drawing, between the move's write and its settle: the push
    /// is refused `moving`, a reason the board dials again on, and none of
    /// it is taken. The board's dial waits for the move and meets the
    /// session as the move left it. Where the rename failed (another file has
    /// the name), that is the session at the path as it was, which takes the
    /// board's element; where it went through, a removed session, which
    /// refuses it `removed`, and the moved file lacks it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_drawing_push_while_a_move_holds_the_file_is_refused_moving_and_the_redial_meets_the_moves_end(
    ) {
        use futures::SinkExt;
        let push = json!({
            "type": "push",
            "elements": [{"id": "typed", "type": "rectangle", "version": 1,
                          "versionNonce": 1, "index": "a1", "isDeleted": false}],
        })
        .to_string();
        let mut outcomes = Vec::new();
        for rename_fails in [true, false] {
            let (_cfg, root, state) = board_state();
            let workspace = state.try_workspace().unwrap();
            if rename_fails {
                workspace
                    .write_text(
                        "c.excalidraw",
                        r#"{"type":"excalidraw","version":2,"source":"taken","elements":[],"appState":{},"files":{}}"#,
                    )
                    .unwrap();
            }
            let (address, server) = serve(state.clone()).await;
            let mut board = dial(address, "b.excalidraw").await;
            assert_eq!(next_frame(&mut board).await["type"], "hello");
            assert_eq!(next_frame(&mut board).await["type"], "snapshot");

            let held =
                crate::routes::files::move_rename_hold::hold(workspace.root(), "b.excalidraw");
            let moving = tokio::spawn(post_move(state.clone(), "b.excalidraw", "c.excalidraw"));
            assert!(held.entered(), "fixture: the move reaches its seam");
            board
                .send(tokio_tungstenite::tungstenite::Message::text(push.clone()))
                .await
                .expect("send the push");
            let (refusal, refusal_close) = answer_to_push(&mut board).await;
            let mut redial = dial(address, "b.excalidraw").await;
            assert_eq!(next_frame(&mut redial).await["type"], "hello");
            let waited = path_lock_users_reach(&state, "b.excalidraw", 2).await;
            let answered_while_held =
                text_within(&mut redial, std::time::Duration::from_millis(200)).await;
            assert!(held.release_and_end(), "fixture: the move lets go");
            let moved = tokio::time::timeout(std::time::Duration::from_secs(10), moving)
                .await
                .expect("the move is answered once its seam lets go")
                .unwrap();
            let opening = types_until_quiet(&mut redial).await;
            redial
                .send(tokio_tungstenite::tungstenite::Message::text(push.clone()))
                .await
                .expect("send the push again");
            let (answer, answer_close) = answer_to_push(&mut redial).await;
            let session = state
                .scene_sessions
                .get("b.excalidraw")
                .expect("the session lives");
            crate::scene_sessions::flush_session(
                &session,
                &workspace,
                &crate::self_writes::SelfWrites::new(),
            )
            .await;
            let holds_typed = |path: &str| {
                std::fs::read_to_string(root.path().join(path))
                    .ok()
                    .map(|file| file.contains("\"typed\""))
            };
            outcomes.push((
                rename_fails,
                refusal,
                refusal_close,
                waited,
                answered_while_held,
                moved,
                opening,
                answer["type"].as_str().map(str::to_string),
                answer["reason"].as_str().map(str::to_string),
                answer_close,
                holds_typed("b.excalidraw"),
                holds_typed("c.excalidraw"),
            ));
            server.abort();
        }
        let refusal = json!({
            "type": "error",
            "message": "the file is being moved; the edit was not applied and is sent again later",
            "reason": "moving",
        });
        let moving_close = Some((1008, "moving".to_string()));
        let owned = |types: &[&str]| types.iter().map(|t| t.to_string()).collect::<Vec<_>>();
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
                    owned(&["snapshot"]),
                    Some("push-ok".to_string()),
                    None,
                    None,
                    Some(true),
                    Some(false),
                ),
                (
                    false,
                    refusal,
                    moving_close,
                    true,
                    None,
                    axum::http::StatusCode::OK,
                    owned(&["snapshot", "removed"]),
                    Some("error".to_string()),
                    Some("removed".to_string()),
                    Some((1008, "removed".to_string())),
                    None,
                    Some(false),
                ),
            ],
            "(the rename fails, the answer to the push during the move, its close, the \
             redial waited on the path's lock, a frame it heard while the move held, the \
             move, the redial's opening, the answer to its push, its reason, its close, \
             whether b.excalidraw and c.excalidraw hold the element after a flush)"
        );
    }

    // ---- a reload of a conflict, over a real route --------------------------

    /// The frames a socket hears until it is silent for 300 ms.
    async fn frames_until_quiet(client: &mut Client) -> Vec<Value> {
        let mut heard = Vec::new();
        while let Some(text) = text_within(client, std::time::Duration::from_millis(300)).await {
            heard.push(serde_json::from_str(&text).expect("server frames are JSON"));
        }
        heard
    }

    /// What a drawing page reads of its session from the frames it hears
    /// after its opening `snapshot`, folded as the page folds them: whether
    /// the server holds a scene its file lacks, and the file time the page
    /// keeps as its token. A `push-ok` that changed the scene and an `update`
    /// leave the server dirty until a `flush` or a `snapshot` says otherwise;
    /// a `flush` names the file's time where it has one, a `snapshot` always.
    fn page_read(opening: &Value, heard: &[Value]) -> (bool, Option<String>) {
        let token = |frame: &Value| frame["mtime_ns"].as_str().map(str::to_string);
        let mut read = (opening["dirty"] == true, token(opening));
        for frame in heard {
            match frame["type"].as_str() {
                Some("push-ok") if frame["changed"] == true => read.0 = true,
                Some("update") => read.0 = true,
                Some("flush") if frame.get("error").is_some() => read.0 |= frame["dirty"] == true,
                Some("flush") => {
                    read.0 = frame["dirty"] == true;
                    if frame.get("mtime_ns").is_some() {
                        read.1 = token(frame);
                    }
                }
                Some("snapshot") => read = (frame["dirty"] == true, token(frame)),
                _ => {}
            }
        }
        read
    }

    /// One of two pages attached to a drawing holds an edit the file lacks
    /// when another program writes the file, and the session holds the
    /// conflict. That page reloads from disk, which changes the scene: every
    /// page, the one that asked included, hears the disk's scene in an
    /// `update` and then a `flush` that says the session is clean at the
    /// file's time, so each reads the board as written, with nothing
    /// unwritten on the server and the file's time as its token, as a
    /// document's reload leaves its pages. The file keeps what the other
    /// program wrote.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_drawings_reload_that_changes_the_scene_leaves_every_page_reading_it_as_written() {
        use futures::SinkExt;
        use tower::ServiceExt;
        let (_cfg, root, state) = board_state();
        let workspace = state.try_workspace().unwrap();
        let (address, server) = serve(state.clone()).await;
        let mut pages = Vec::new();
        for window in ["win-1", "win-2"] {
            let mut page = dial_query(address, &format!("path=b.excalidraw&w={window}")).await;
            assert_eq!(next_frame(&mut page).await["type"], "hello");
            let opening = next_frame(&mut page).await;
            assert_eq!(opening["type"], "snapshot", "{opening}");
            pages.push((page, opening, Vec::new()));
        }

        // The page that asks has an edit the file lacks.
        let push = json!({
            "type": "push",
            "elements": [{"id": "mine", "type": "rectangle", "version": 1,
                          "versionNonce": 1, "index": "a1", "isDeleted": false}],
        })
        .to_string();
        pages[0]
            .0
            .send(tokio_tungstenite::tungstenite::Message::text(push))
            .await
            .expect("send the push");
        for (page, _, heard) in &mut pages {
            heard.extend(frames_until_quiet(page).await);
        }
        let pushed = pages[0].2.first().cloned().unwrap_or_default();
        assert_eq!(pushed["type"], "push-ok", "fixture: the edit is taken");
        let shown_version = pushed["version"].as_u64().expect("a version");

        // Another program writes the file meanwhile, at a time no write of the
        // test had, and the session holds the conflict.
        let disk = json!({
            "type": "excalidraw",
            "version": 2,
            "source": "another program",
            "elements": [{"id": "theirs", "type": "rectangle", "version": 1,
                          "versionNonce": 2, "index": "a2", "isDeleted": false}],
            "appState": {},
            "files": {},
        })
        .to_string();
        workspace.write_text("b.excalidraw", &disk).unwrap();
        let file_time = 1_700_000_000_000_000_123_i64;
        std::fs::File::options()
            .write(true)
            .open(root.path().join("b.excalidraw"))
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + std::time::Duration::new(1_700_000_000, 123))
            .unwrap();
        let stat = workspace.stat("b.excalidraw").unwrap();
        assert_eq!(stat.mtime_ns, Some(file_time), "fixture: the file's time");
        let session = state
            .scene_sessions
            .get("b.excalidraw")
            .expect("the session lives");
        session.test_force_conflict(disk.clone(), &stat);
        assert!(
            pages
                .iter()
                .all(|(_, opening, heard)| page_read(opening, heard).0),
            "fixture: every page reads the server dirty before the reload"
        );

        let body = json!({
            "path": "b.excalidraw",
            "action": "reload",
            "authority_version": shown_version,
        })
        .to_string();
        let answer = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            crate::router(state.clone()).oneshot(
                axum::http::Request::post("/api/session-conflicts/resolve")
                    .header(axum::http::header::CONTENT_TYPE, "application/json")
                    .body(axum::body::Body::from(body))
                    .unwrap(),
            ),
        )
        .await
        .expect("the reload is answered within the deadline")
        .unwrap();
        let status = answer.status();
        let answer: Value = serde_json::from_slice(
            &axum::body::to_bytes(answer.into_body(), usize::MAX)
                .await
                .unwrap(),
        )
        .expect("the answer is JSON");

        let file_token = Some(file_time.to_string());
        let mut outcomes = Vec::new();
        for (mut page, opening, mut heard) in pages {
            let after = frames_until_quiet(&mut page).await;
            let types: Vec<String> = after
                .iter()
                .map(|frame| frame["type"].as_str().unwrap_or_default().to_string())
                .collect();
            let update_has_theirs = after.first().is_some_and(|frame| {
                frame["type"] == "update"
                    && frame["elements"]
                        .as_array()
                        .is_some_and(|all| all.iter().any(|e| e["id"] == "theirs"))
            });
            let flush = after.iter().find(|frame| frame["type"] == "flush").cloned();
            heard.extend(after);
            outcomes.push((types, update_has_theirs, flush, page_read(&opening, &heard)));
        }
        server.abort();
        let flush = json!({
            "type": "flush",
            "dirty": false,
            "mtime_ns": file_time.to_string(),
            "size": disk.len(),
        });
        let every_page = (
            vec!["update".to_string(), "flush".to_string()],
            true,
            Some(flush),
            (false, file_token.clone()),
        );
        assert_eq!(
            (
                status,
                answer["disk_conflicted"].clone(),
                answer["mtime_ns"].clone(),
                outcomes,
                std::fs::read_to_string(root.path().join("b.excalidraw")).unwrap() == disk,
            ),
            (
                axum::http::StatusCode::OK,
                json!(false),
                json!(file_time.to_string()),
                vec![every_page.clone(), every_page],
                true,
            ),
            "(the reload's status, its answer's disk_conflicted and mtime_ns, then for the \
             page that asked and the other: the frames it heard after the reload, whether \
             the first is an update with the disk's element, its flush frame (naming the \
             file's time and size), and what it \
             reads (the server dirty, its file token); whether the file holds what the other \
             program wrote)"
        );
    }

    // ---- a dial that names a file root ------------------------------------

    /// The path a draft drawing's primary file has in its own root. A user
    /// file can have the same spelling in the workspace root.
    const DRAFT_SPELLING: &str = "untitled-1/untitled-1.excalidraw";

    /// What the error frame says to a dial that names another root.
    const WORKSPACE_FILES_ONLY: &str = "scene sessions serve workspace files only: \
         a draft is read and written through /api/fs with root=draft";

    /// A tenant's state over one workspace that holds, when `user_board` is
    /// set, an empty board in a user file at [`DRAFT_SPELLING`].
    fn draft_spelling_state(user_board: bool) -> (TempDir, TempDir, Arc<AppState>) {
        let cfg = TempDir::new().expect("temp config");
        let root = TempDir::new().expect("temp workspace");
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        if user_board {
            std::fs::create_dir_all(root.path().join("untitled-1")).unwrap();
            workspace
                .write_text(
                    DRAFT_SPELLING,
                    r#"{"type":"excalidraw","version":2,"source":"t","elements":[],"appState":{},"files":{}}"#,
                )
                .unwrap();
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
            tokio_tungstenite::connect_async(format!("ws://{address}/api/scene/ws?{query}"))
                .await
                .expect("dial the scene route");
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
        let second = next_frame(&mut client).await;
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

    /// A draft drawing's path can spell a user file's. A dial that names
    /// the draft root is not attached to that user file: it is refused, no
    /// session is made for the path, and the file is as it was.
    #[tokio::test]
    async fn a_dial_naming_the_draft_root_is_refused_beside_a_user_file_of_its_spelling() {
        let (_cfg, root, state) = draft_spelling_state(true);
        let before = std::fs::read(root.path().join(DRAFT_SPELLING)).unwrap();
        let (address, server) = serve(state.clone()).await;
        assert_root_refusal(
            address,
            "path=untitled-1/untitled-1.excalidraw&w=win-1&root=draft&draft_id=d1",
        )
        .await;
        assert!(
            state.scene_sessions.get(DRAFT_SPELLING).is_none(),
            "the refused dial left a session on the user file"
        );
        assert_eq!(
            std::fs::read(root.path().join(DRAFT_SPELLING)).unwrap(),
            before
        );
        server.abort();
    }

    /// Every shape that names another root is refused alike: the draft root
    /// with no id, an id with no root, and the transfer-only root.
    #[tokio::test]
    async fn a_draft_id_alone_and_the_filesystem_root_are_refused_as_the_draft_root_is() {
        let (_cfg, _root, state) = draft_spelling_state(true);
        let (address, server) = serve(state.clone()).await;
        for tag in ["root=draft", "draft_id=d1", "root=filesystem"] {
            assert_root_refusal(
                address,
                &format!("path=untitled-1/untitled-1.excalidraw&w=win-1&{tag}"),
            )
            .await;
            assert!(
                state.scene_sessions.get(DRAFT_SPELLING).is_none(),
                "`{tag}`: the refused dial left a session on the user file"
            );
        }
        server.abort();
    }

    /// The refusal is of the root, not of a missing file: where no user file
    /// has the draft's spelling the dial hears the same sentence.
    #[tokio::test]
    async fn a_dial_naming_the_draft_root_is_refused_where_no_user_file_has_its_spelling() {
        let (_cfg, _root, state) = draft_spelling_state(false);
        let (address, server) = serve(state).await;
        assert_root_refusal(
            address,
            "path=untitled-1/untitled-1.excalidraw&w=win-1&root=draft&draft_id=d1",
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
            "path=untitled-1/untitled-1.excalidraw&w=win-1&root=draft&draft_id=d1",
        )
        .await;
        server.abort();
    }

    /// A root the server does not know is a request error: the handshake is
    /// refused before any upgrade.
    #[tokio::test]
    async fn a_dial_naming_an_unknown_root_fails_the_handshake() {
        let (_cfg, _root, state) = draft_spelling_state(true);
        let (address, server) = serve(state).await;
        let dial = tokio_tungstenite::connect_async(format!(
            "ws://{address}/api/scene/ws?path=untitled-1/untitled-1.excalidraw&w=win-1&root=elsewhere"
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
        let (_cfg, _root, state) = draft_spelling_state(true);
        let (address, server) = serve(state).await;
        let mut client = dial_query(
            address,
            "path=untitled-1/untitled-1.excalidraw&w=win-1&root=workspace",
        )
        .await;
        let hello = next_frame(&mut client).await;
        assert_eq!(hello["type"], "hello", "{hello}");
        let second = next_frame(&mut client).await;
        assert_eq!(second["type"], "snapshot", "{second}");
        server.abort();
    }

    // ---- two scripted clients over the attach-handle surface ------------

    fn fixture(files: &[(&str, &str)]) -> (TempDir, TempDir, Arc<chan_workspace::Workspace>) {
        let cfg = TempDir::new().expect("temp config");
        let root = TempDir::new().expect("temp workspace");
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        for (path, content) in files {
            workspace.write_text(path, content).unwrap();
        }
        (cfg, root, workspace)
    }

    #[tokio::test]
    async fn two_clients_converge_and_lww_losers_stay_silent() {
        let (_cfg, _root, workspace) = fixture(&[(
            "b.excalidraw",
            r#"{"type":"excalidraw","version":2,"source":"t","elements":[],"appState":{},"files":{}}"#,
        )]);
        let registry = Arc::new(SceneRegistry::new());
        let mut a = registry
            .attach(&workspace, "b.excalidraw", "win-a")
            .await
            .unwrap();
        let mut b = registry
            .attach(&workspace, "b.excalidraw", "win-b")
            .await
            .unwrap();
        let mut rxa = a.take_frames();
        let mut rxb = b.take_frames();
        // Both start from the snapshot.
        assert!(rxa.try_recv().unwrap().contains("\"snapshot\""));
        assert!(rxb.try_recv().unwrap().contains("\"snapshot\""));

        // A draws; B hears the update; A only gets the ack.
        a.push(
            vec![json!({"id":"r1","version":1,"versionNonce":10,"index":"a1"})],
            None,
            None,
        )
        .unwrap();
        assert!(rxa.try_recv().unwrap().contains("push-ok"));
        assert!(rxa.try_recv().is_err(), "no own echo");
        let update: serde_json::Value = serde_json::from_str(&rxb.try_recv().unwrap()).unwrap();
        assert_eq!(update["type"], "update");
        assert_eq!(update["elements"][0]["id"], "r1");

        // B answers with a concurrent lower-versioned edit of the same
        // element: the authority discards it, acks B, fans nothing.
        b.push(
            vec![json!({"id":"r1","version":1,"versionNonce":11,"index":"a1"})],
            None,
            None,
        )
        .unwrap();
        assert!(rxb.try_recv().unwrap().contains("push-ok"));
        assert!(rxa.try_recv().is_err(), "loser never fans");

        // B catches up through its own next win.
        b.push(
            vec![json!({"id":"r1","version":2,"versionNonce":3,"index":"a1","angle":45})],
            None,
            None,
        )
        .unwrap();
        let a_update: serde_json::Value = serde_json::from_str(&rxa.try_recv().unwrap()).unwrap();
        assert_eq!(a_update["elements"][0]["angle"], 45);

        let (text_a, _) = a.session().authority_view();
        let (text_b, _) = b.session().authority_view();
        assert_eq!(text_a, text_b, "one authority");
        assert!(text_a.contains("\"angle\": 45"));
    }
}

//! Byte-level pins of what `cs` prints for the commands that answer with a
//! JSON record from the control socket. `--json` is the server's bytes
//! verbatim plus a newline; `--json --pretty` re-indents through a
//! `serde_json::Value`, whose keys are sorted because serde_json is built
//! without `preserve_order`; the default is the markdown rendering, which
//! ends its own output. `cs search` parses the reply into the typed result
//! before printing, so its pretty form keeps the struct's field order, and
//! it exits non-zero after printing when the result carries structured
//! errors.
//!
//! Each case runs the `cs` binary (the chan binary invoked as `cs`, as in
//! cs_alias.rs) against a one-shot fake control server on a temp Unix
//! socket that answers one fixed control response line. The reply payloads
//! keep their keys out of alphabetical order on purpose, so the three paths
//! are told apart by the expected strings alone. Unix-only: the control
//! socket is a named pipe on Windows.

#![cfg(unix)]

use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use chan_shell::{ControlRequest, ControlResponse, PaneOp};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;
use tokio::process::Command;
use tokio::time::timeout;

// The library compiles its test harness for its own tests alone, so the
// file of it that scrubs a child's environment is mounted here by path.
#[path = "../src/test_env/child_env.rs"]
mod child_env;

/// Every wait in a case: the fake server's accept and reads, and the `cs`
/// exit. Generous for a loaded CI box; a hang fails the test instead of
/// stalling the run.
const BUDGET: Duration = Duration::from_secs(30);

/// One command under test: how to invoke it, what the fake server answers,
/// and the exact bytes each output mode must print.
struct Case {
    name: &'static str,
    args: &'static [&'static str],
    /// The reply's name in the `--json --pretty` parse error.
    noun: &'static str,
    /// Environment the command reads before it sends, beyond the socket.
    env: &'static [(&'static str, &'static str)],
    /// The `Ok.message` payload the fake server answers with.
    reply: &'static str,
    /// The `--json --pretty` bytes.
    pretty: &'static str,
    /// The default (markdown) bytes.
    markdown: &'static str,
    /// The request the command must have sent to get that reply.
    request: fn(&ControlRequest) -> bool,
}

fn cases() -> Vec<Case> {
    vec![
        Case {
            name: "window list",
            args: &["window", "list"],
            noun: "window list",
            env: &[],
            reply: r#"[{"window_id":"w-1","title":"Notes","kind":"workspace","library_id":"lib-1","ordinal":2,"connected":true}]"#,
            pretty: r#"[
  {
    "connected": true,
    "kind": "workspace",
    "library_id": "lib-1",
    "ordinal": 2,
    "title": "Notes",
    "window_id": "w-1"
  }
]
"#,
            markdown: "| window | library | kind | title | # | status |\n\
                       | --- | --- | --- | --- | --- | --- |\n\
                       | w-1 | lib-1 | workspace | Notes | 2 | connected |\n",
            request: |request| matches!(request, ControlRequest::WindowList),
        },
        Case {
            name: "session list",
            args: &["session", "list"],
            noun: "session list",
            env: &[],
            reply: r#"[{"id":"c-1","status":"live","name":"home","connections":[{"window_id":"w-1","terminal_id":"t-1"}]}]"#,
            pretty: r#"[
  {
    "connections": [
      {
        "terminal_id": "t-1",
        "window_id": "w-1"
      }
    ],
    "id": "c-1",
    "name": "home",
    "status": "live"
  }
]
"#,
            markdown: "| session | name | status | windows | terminals |\n\
                       | --- | --- | --- | --- | --- |\n\
                       | c-1 | home | live | 1 | 1 |\n",
            request: |request| matches!(request, ControlRequest::SessionList),
        },
        Case {
            name: "session info",
            args: &["session", "info", "c-1"],
            noun: "session info",
            env: &[],
            reply: r#"{"id":"c-1","holder":"laptop","name":"home","status":"live","connected_at":1,"last_seen":2,"connections":[]}"#,
            pretty: r#"{
  "connected_at": 1,
  "connections": [],
  "holder": "laptop",
  "id": "c-1",
  "last_seen": 2,
  "name": "home",
  "status": "live"
}
"#,
            markdown: "| field | value |\n\
                       | --- | --- |\n\
                       | id | c-1 |\n\
                       | holder | laptop |\n\
                       | name | home |\n\
                       | status | live |\n\
                       | connected_at | 1 |\n\
                       | last_seen | 2 |\n\
                       \n\
                       | window | kind | tenant | transport | terminal | grid |\n\
                       | --- | --- | --- | --- | --- | --- |\n",
            request: |request| matches!(request, ControlRequest::SessionInfo { id } if id == "c-1"),
        },
        Case {
            name: "session self standalone",
            args: &["session", "self"],
            noun: "session self",
            env: &[("CHAN_WINDOW_ID", "w-1")],
            reply: r#"{"id":"c-1","holder":"laptop","name":"home","status":"live","connected_at":1,"last_seen":2,"connections":[],"participant":null,"tenant":"terminal"}"#,
            pretty: r#"{
  "connected_at": 1,
  "connections": [],
  "holder": "laptop",
  "id": "c-1",
  "last_seen": 2,
  "name": "home",
  "participant": null,
  "status": "live",
  "tenant": "terminal"
}
"#,
            markdown: "| field | value |\n| --- | --- |\n| id | c-1 |\n| holder | laptop |\n| name | home |\n| status | live |\n| connected_at | 1 |\n| last_seen | 2 |\n\n| window | kind | tenant | transport | terminal | grid |\n| --- | --- | --- | --- | --- | --- |\n\nThis standalone terminal window has no participant.\n",
            request: |request| matches!(request, ControlRequest::SessionSelf { window_id, name: None, reset: false, .. } if window_id == "w-1"),
        },
        Case {
            name: "session self workspace",
            args: &["session", "self"],
            noun: "session self",
            env: &[("CHAN_WINDOW_ID", "w-1")],
            reply: r#"{"id":"c-1","holder":"laptop","name":"home","status":"live","connected_at":1,"last_seen":2,"connections":[],"tenant":"workspace","participant":{"window_id":"w-1","name":"Ada","role":"follower","status":"live","is_leader":true,"identity":"Ada <ada@example.test>"}}"#,
            pretty: r#"{
  "connected_at": 1,
  "connections": [],
  "holder": "laptop",
  "id": "c-1",
  "last_seen": 2,
  "name": "home",
  "participant": {
    "identity": "Ada <ada@example.test>",
    "is_leader": true,
    "name": "Ada",
    "role": "follower",
    "status": "live",
    "window_id": "w-1"
  },
  "status": "live",
  "tenant": "workspace"
}
"#,
            markdown: "| field | value |\n| --- | --- |\n| id | c-1 |\n| holder | laptop |\n| name | home |\n| status | live |\n| connected_at | 1 |\n| last_seen | 2 |\n\n| window | kind | tenant | transport | terminal | grid |\n| --- | --- | --- | --- | --- | --- |\n\n| participant | value |\n| --- | --- |\n| window_id | w-1 |\n| name | Ada |\n| origin | gateway |\n| status | live |\n| is_leader | true |\n| identity | Ada <ada@example.test> |\n",
            request: |request| matches!(request, ControlRequest::SessionSelf { window_id, name: None, reset: false, .. } if window_id == "w-1"),
        },
        Case {
            name: "session self workspace absent",
            args: &["session", "self"],
            noun: "session self",
            env: &[("CHAN_WINDOW_ID", "w-1")],
            reply: r#"{"id":"c-1","holder":"laptop","name":"home","status":"live","connected_at":1,"last_seen":2,"connections":[],"participant":null,"tenant":"workspace"}"#,
            pretty: r#"{
  "connected_at": 1,
  "connections": [],
  "holder": "laptop",
  "id": "c-1",
  "last_seen": 2,
  "name": "home",
  "participant": null,
  "status": "live",
  "tenant": "workspace"
}
"#,
            markdown: "| field | value |\n| --- | --- |\n| id | c-1 |\n| holder | laptop |\n| name | home |\n| status | live |\n| connected_at | 1 |\n| last_seen | 2 |\n\n| window | kind | tenant | transport | terminal | grid |\n| --- | --- | --- | --- | --- | --- |\n\nThis workspace window has no joined participant.\n",
            request: |request| matches!(request, ControlRequest::SessionSelf { window_id, name: None, reset: false, .. } if window_id == "w-1"),
        },
        Case {
            name: "pane",
            args: &["pane"],
            noun: "pane reply",
            env: &[("CHAN_WINDOW_ID", "w-1")],
            reply: r#"{"panes":[{"id":"p-1","activeSide":"b","sides":{"b":{"activeTabId":"t-2","tabs":[{"id":"t-2","title":"Notes","kind":"editor","dirty":true}]},"a":{"tabs":[]}}}],"activePaneId":"p-1"}"#,
            pretty: r#"{
  "activePaneId": "p-1",
  "panes": [
    {
      "activeSide": "b",
      "id": "p-1",
      "sides": {
        "a": {
          "tabs": []
        },
        "b": {
          "activeTabId": "t-2",
          "tabs": [
            {
              "dirty": true,
              "id": "t-2",
              "kind": "editor",
              "title": "Notes"
            }
          ]
        }
      }
    }
  ]
}
"#,
            markdown: "## pane p-1 (active, side B)\n\
                       \n\
                       | side | tab | kind | title | flags |\n\
                       | --- | --- | --- | --- | --- |\n\
                       | A | (empty) | | | |\n\
                       | B | t-2* | editor | Notes | dirty |\n\
                       \n",
            request: |request| {
                matches!(
                    request,
                    ControlRequest::PaneQuery {
                        window_id: Some(window_id),
                        tab_name: None,
                    } if window_id == "w-1"
                )
            },
        },
        Case {
            name: "terminal list",
            args: &["terminal", "list"],
            noun: "terminal list",
            env: &[],
            reply: r#"{"groups":{"team":[{"name":"@@A","spawn_name":"@@A","agent":"claude","session_id":"s-1","window":"w-1","pane":"p-1","side":"a","tab":"t-1","window_kind":"workspace","window_status":"connected","program_status":{"revision":2,"records":[{"source":"program","id":null,"state":"blocked","kind":"permission","progress":40,"app":null,"title":null,"msg":"review | <text>","seen":false,"update_order":2}]},"queue_depth":3,"cwd":"/work"}]}}"#,
            pretty: r#"{
  "groups": {
    "team": [
      {
        "agent": "claude",
        "cwd": "/work",
        "name": "@@A",
        "pane": "p-1",
        "program_status": {
          "records": [
            {
              "app": null,
              "id": null,
              "kind": "permission",
              "msg": "review | <text>",
              "progress": 40,
              "seen": false,
              "source": "program",
              "state": "blocked",
              "title": null,
              "update_order": 2
            }
          ],
          "revision": 2
        },
        "queue_depth": 3,
        "session_id": "s-1",
        "side": "a",
        "spawn_name": "@@A",
        "tab": "t-1",
        "window": "w-1",
        "window_kind": "workspace",
        "window_status": "connected"
      }
    ]
  }
}
"#,
            markdown: "## team\n\
                       \n\
                       | name | spawn | agent | session | window | pane | side | tab | kind | status | program | queue | cwd |\n\
                       | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |\n\
                       | @@A | @@A | claude | s-1 | w-1 | p-1 | a | t-1 | workspace | connected | blocked/permission 40% | 3 | /work |\n\
                       \n",
            request: |request| matches!(request, ControlRequest::TermList),
        },
        Case {
            name: "search",
            args: &["search", "hello"],
            noun: "workspace search",
            env: &[],
            // Scrambled at every level: the typed parse restores the struct's
            // field order, which is neither this order nor alphabetical.
            reply: r#"{"search":{"mode":"bm25","ready":true,"requested":true},"errors":[],"workspace":{"display_name":"Work","root":"/work","metadata_key":"k-1"},"content_hits":[{"score":1.5,"snippet":"a <b>hit</b>\nhere","start_line":4,"heading":"Intro","chunk_id":"c-1","path":"notes/a.md"}],"readiness":{"generation":3,"state":"ready"},"entity_matches":[],"nodes":[],"relationships":[],"traversal":{"profiles":[],"spine_forced":false,"relationship_kinds":[],"direction":"auto","depth":0},"truncation":{"frontier_stopped":false,"graph_edges_observed":0,"graph_edges":false,"graph_nodes_observed":0,"graph_nodes":false,"entity_matches_observed":0,"entity_matches":false,"content_hits_observed":1,"content_hits":false},"warnings":[]}"#,
            pretty: r#"{
  "workspace": {
    "root": "/work",
    "metadata_key": "k-1",
    "display_name": "Work"
  },
  "readiness": {
    "state": "ready",
    "generation": 3
  },
  "search": {
    "requested": true,
    "ready": true,
    "mode": "bm25"
  },
  "content_hits": [
    {
      "path": "notes/a.md",
      "chunk_id": "c-1",
      "heading": "Intro",
      "start_line": 4,
      "snippet": "a <b>hit</b>\nhere",
      "score": 1.5
    }
  ],
  "entity_matches": [],
  "nodes": [],
  "relationships": [],
  "traversal": {
    "depth": 0,
    "direction": "auto",
    "relationship_kinds": [],
    "spine_forced": false,
    "profiles": []
  },
  "truncation": {
    "content_hits": false,
    "content_hits_observed": 1,
    "entity_matches": false,
    "entity_matches_observed": 0,
    "graph_nodes": false,
    "graph_nodes_observed": 0,
    "graph_edges": false,
    "graph_edges_observed": 0,
    "frontier_stopped": false
  },
  "warnings": [],
  "errors": []
}
"#,
            markdown: "## Content\n\
                       \n\
                       - notes/a.md:4 - Intro\n\
                       \x20 a **hit** here\n\
                       \n",
            request: |request| {
                matches!(
                    request,
                    ControlRequest::WorkspaceSearch { request }
                        if request.query.as_deref() == Some("hello")
                )
            },
        },
    ]
}

/// A `cs search` reply that carries a structured error: every mode still
/// prints it, and the command exits non-zero afterwards.
fn search_with_errors() -> Case {
    Case {
        name: "search with errors",
        args: &["search", "hello"],
        noun: "workspace search",
        env: &[],
        reply: r#"{"errors":[{"message":"index is rebuilding","code":"index_not_ready"}],"search":{"mode":"not_run","ready":false,"requested":true},"workspace":{"display_name":"Work","root":"/work","metadata_key":"k-1"},"content_hits":[],"readiness":{"generation":3,"state":"ready"},"entity_matches":[],"nodes":[],"relationships":[],"traversal":{"profiles":[],"spine_forced":false,"relationship_kinds":[],"direction":"auto","depth":0},"truncation":{"frontier_stopped":false,"graph_edges_observed":0,"graph_edges":false,"graph_nodes_observed":0,"graph_nodes":false,"entity_matches_observed":0,"entity_matches":false,"content_hits_observed":0,"content_hits":false},"warnings":[]}"#,
        pretty: r#"{
  "workspace": {
    "root": "/work",
    "metadata_key": "k-1",
    "display_name": "Work"
  },
  "readiness": {
    "state": "ready",
    "generation": 3
  },
  "search": {
    "requested": true,
    "ready": false,
    "mode": "not_run"
  },
  "content_hits": [],
  "entity_matches": [],
  "nodes": [],
  "relationships": [],
  "traversal": {
    "depth": 0,
    "direction": "auto",
    "relationship_kinds": [],
    "spine_forced": false,
    "profiles": []
  },
  "truncation": {
    "content_hits": false,
    "content_hits_observed": 0,
    "entity_matches": false,
    "entity_matches_observed": 0,
    "graph_nodes": false,
    "graph_nodes_observed": 0,
    "graph_edges": false,
    "graph_edges_observed": 0,
    "frontier_stopped": false
  },
  "warnings": [],
  "errors": [
    {
      "code": "index_not_ready",
      "message": "index is rebuilding"
    }
  ]
}
"#,
        markdown: "## Errors\n\
                   \n\
                   - index is rebuilding\n\
                   \n",
        request: |request| {
            matches!(
                request,
                ControlRequest::WorkspaceSearch { request }
                    if request.query.as_deref() == Some("hello")
            )
        },
    }
}

/// The three output modes, as the flags appended to a case's arguments.
const MODES: [(&str, &[&str]); 3] = [
    ("--json", &["--json"]),
    ("--json --pretty", &["--json", "--pretty"]),
    ("markdown", &[]),
];

/// What one `cs` run produced: its process output and the request line it
/// sent, decoded.
struct Run {
    output: std::process::Output,
    request: ControlRequest,
    request_json: serde_json::Value,
}

/// When the fake server answers, relative to the client's half-close. A real
/// control server reads the request line, dispatches, writes its reply and
/// closes without waiting for the client's EOF.
#[derive(Clone, Copy)]
enum Answer {
    /// Only after `cs` has half-closed its write side, so the fake's close
    /// can never land before the client's shutdown and the byte-level cases
    /// are deterministic on every platform.
    AfterClientEof,
    /// While the client's write side is still open. Blocking requests use
    /// that open half as their cancellation signal, so the fake must answer
    /// before waiting for EOF.
    WhileClientOpen,
    /// Straight after the request line, closing without reading to the
    /// client's EOF: the real server's order. It races the client's
    /// shutdown, which macOS refuses with ENOTCONN when the close lands
    /// first.
    AtOnce,
}

/// Run `cs <args> <mode flags>` against a one-shot fake control server that
/// answers `reply` as one `Ok` line, timed by `answer`. The socket lives
/// under a private temp directory with a short name, inside the Unix socket
/// path limit on macOS.
async fn run_cs(case: &Case, reply: &str, mode: &[&str], answer: Answer) -> Run {
    run_cs_response(
        case,
        ControlResponse::Ok {
            message: reply.to_string(),
        },
        mode,
        answer,
    )
    .await
}

/// Run the same CLI against a typed response, including timeout and refusal.
async fn run_cs_response(
    case: &Case,
    reply: ControlResponse,
    mode: &[&str],
    answer: Answer,
) -> Run {
    let dir = tempfile::Builder::new()
        .prefix("cs-out-")
        .tempdir()
        .unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let socket: PathBuf = dir.path().join("control.sock");
    let _ = std::fs::remove_file(&socket);
    let listener = UnixListener::bind(&socket).expect("bind fake control socket");
    let mut line = serde_json::to_string(&reply).expect("encode reply");
    line.push('\n');
    let server = tokio::spawn(async move {
        let (conn, _) = timeout(BUDGET, listener.accept())
            .await
            .expect("cs connects within the budget")
            .expect("accept");
        let (read, mut write) = conn.into_split();
        let mut reader = BufReader::new(read);
        let mut request = String::new();
        timeout(BUDGET, reader.read_line(&mut request))
            .await
            .expect("cs sends its request within the budget")
            .expect("read request line");
        match answer {
            // `cs` half-closes its write side right after the request line
            // and only then reads the reply. Waiting for that EOF keeps this
            // task's exit, which closes the socket, behind the client's
            // shutdown.
            Answer::AfterClientEof => {
                let mut trailing = Vec::new();
                timeout(BUDGET, reader.read_to_end(&mut trailing))
                    .await
                    .expect("cs half-closes its write side within the budget")
                    .expect("read to the client's EOF");
                assert!(
                    trailing.is_empty(),
                    "cs sent bytes after its request line: {trailing:?}"
                );
            }
            Answer::WhileClientOpen => {
                let mut trailing = [0u8; 1];
                let read = timeout(Duration::from_secs(1), reader.read(&mut trailing)).await;
                assert!(
                    read.is_err(),
                    "cs closed its write side before the blocking request received its reply"
                );
            }
            Answer::AtOnce => {}
        }
        // A `cs` that failed between its request and its read may already
        // be gone, and then the write breaks the pipe. Let that show as
        // `cs`'s own stderr through the exit assertions, not as a panic in
        // this task.
        let _ = write.write_all(line.as_bytes()).await;
        request
    });

    // `cs -> chan` in a fresh tempdir, so the binary parses argv as cs.
    let dir = tempfile::tempdir().expect("tempdir");
    let cs = dir.path().join("cs");
    symlink(env!("CARGO_BIN_EXE_chan"), &cs).expect("symlink cs -> chan");
    let mut cmd = Command::new(&cs);
    // Pin the child's stderr bytes; anyhow adds backtraces under either variable.
    cmd.env_clear()
        .envs(child_env::scrubbed_process_env())
        .env_remove("RUST_BACKTRACE")
        .env_remove("RUST_LIB_BACKTRACE")
        .env("CHAN_CONTROL_SOCKET", &socket)
        .envs(case.env.iter().copied())
        .args(case.args)
        .args(mode)
        .stdin(Stdio::null())
        .kill_on_drop(true);
    let output = timeout(BUDGET, cmd.output())
        .await
        .expect("cs exits within the budget")
        .expect("run cs");
    let request = timeout(BUDGET, server)
        .await
        .expect("fake server finishes within the budget")
        .expect("fake server task");
    let _ = std::fs::remove_file(&socket);
    let request_json: serde_json::Value =
        serde_json::from_str(request.trim_end()).expect("cs sent request JSON");
    let request: ControlRequest =
        serde_json::from_value(request_json.clone()).expect("cs sent a control request");
    Run {
        output,
        request,
        request_json,
    }
}

/// The exact stdout of a successful run, with the request checked first so
/// a wrong environment shows up as the request it produced, not as output.
async fn stdout_of(case: &Case, mode: &[&str]) -> String {
    let run = run_cs(case, case.reply, mode, Answer::AfterClientEof).await;
    assert!(
        (case.request)(&run.request),
        "{}: unexpected request {:?}",
        case.name,
        run.request
    );
    assert!(
        run.output.status.success(),
        "{} {mode:?}: exit {:?}, stderr: {}",
        case.name,
        run.output.status,
        String::from_utf8_lossy(&run.output.stderr)
    );
    String::from_utf8(run.output.stdout).expect("utf-8 stdout")
}

#[tokio::test]
async fn window_new_reports_success_timeout_and_refusal_on_the_right_streams() {
    let case = Case {
        name: "window new",
        args: &["window", "new"],
        noun: "window new",
        env: &[],
        reply: "",
        pretty: "",
        markdown: "",
        request: |request| matches!(request, ControlRequest::WindowNew { .. }),
    };
    let timeout_message =
        "timed out waiting for window \"w-never-shown\" to connect after 10 seconds";
    for (reply, code, stdout, stderr) in [
        (
            ControlResponse::Ok {
                message: "w-new".into(),
            },
            0,
            "w-new\n",
            String::new(),
        ),
        (
            ControlResponse::Timeout {
                message: timeout_message.into(),
            },
            124,
            "",
            format!("{timeout_message}\n"),
        ),
        (
            ControlResponse::Error {
                message: "desktop mint refused".into(),
            },
            1,
            "",
            "Error: desktop mint refused\n".into(),
        ),
    ] {
        let run = run_cs_response(&case, reply, &[], Answer::AfterClientEof).await;
        assert!((case.request)(&run.request), "{:?}", run.request);
        assert_eq!(
            run.output.status.code(),
            Some(code),
            "stderr: {}",
            String::from_utf8_lossy(&run.output.stderr)
        );
        assert_eq!(run.output.stdout, stdout.as_bytes());
        assert_eq!(run.output.stderr, stderr.as_bytes());
    }

    // Only `new` owns the connection wait and its dedicated timeout exit.
    let case = Case {
        name: "window hide",
        args: &["window", "hide", "w-existing"],
        request: |request| matches!(request, ControlRequest::WindowHide { id } if id == "w-existing"),
        ..case
    };
    let run = run_cs_response(
        &case,
        ControlResponse::Timeout {
            message: "window operation timed out".into(),
        },
        &[],
        Answer::AfterClientEof,
    )
    .await;
    assert!((case.request)(&run.request), "{:?}", run.request);
    assert_eq!(run.output.status.code(), Some(1));
    assert!(run.output.stdout.is_empty());
    assert_eq!(run.output.stderr, b"Error: window operation timed out\n");
}

#[tokio::test]
async fn creator_focus_flags_reach_the_control_socket() {
    let mut failures = Vec::new();
    for (args, focused) in [
        (&["terminal", "new"][..], false),
        (&["terminal", "new", "--focus"][..], true),
        (&["pane", "new", "right"][..], false),
        (&["pane", "new", "right", "--focus"][..], true),
        (&["pane", "split", "right"][..], false),
        (&["pane", "split", "right", "--focus"][..], true),
        (&["open", "notes.md"][..], false),
        (&["open", "notes.md", "--focus"][..], true),
        (&["open", "chan://graph"][..], false),
        (&["open", "chan://graph", "--focus"][..], true),
        (&["graph"][..], false),
        (&["graph", "--focus"][..], true),
        (&["dashboard"][..], false),
        (&["dashboard", "--focus"][..], true),
        (&["terminal", "team", "new", "agents", "--stdin"][..], false),
        (
            &["terminal", "team", "new", "agents", "--stdin", "--focus"][..],
            true,
        ),
        (&["terminal", "team", "load", "agents"][..], false),
        (&["terminal", "team", "load", "agents", "--focus"][..], true),
        (&["window", "new"][..], false),
        (&["window", "new", "--focus"][..], true),
    ] {
        let case = Case {
            name: "creator focus",
            args,
            noun: "creator focus",
            env: &[("CHAN_WINDOW_ID", "w-caller")],
            reply: "",
            pretty: "",
            markdown: "",
            request: |_| true,
        };
        let run = run_cs_response(
            &case,
            ControlResponse::Ok {
                message: "w-created".into(),
            },
            &[],
            Answer::AfterClientEof,
        )
        .await;
        let actual = match run.request {
            ControlRequest::OpenTermNew { focus, .. }
            | ControlRequest::WindowNew { focus }
            | ControlRequest::OpenPath { focus, .. }
            | ControlRequest::OpenGraphLink { focus, .. }
            | ControlRequest::OpenGraph { focus, .. }
            | ControlRequest::OpenDashboard { focus, .. }
            | ControlRequest::TerminalTeam { focus, .. }
            | ControlRequest::PaneExec {
                op: PaneOp::Split { focus, .. },
                ..
            } => focus,
            other => panic!("{args:?}: unexpected request {other:?}"),
        };
        if actual != focused {
            failures.push(format!("{args:?}: focus={actual}, expected {focused}"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[tokio::test]
async fn json_prints_the_reply_verbatim_plus_a_newline() {
    for case in cases() {
        let expected = format!("{}\n", case.reply);
        assert_eq!(
            stdout_of(&case, &["--json"]).await,
            expected,
            "{}",
            case.name
        );
    }
}

#[tokio::test]
async fn json_pretty_sorts_keys_except_the_typed_search_result() {
    for case in cases() {
        assert_eq!(
            stdout_of(&case, &["--json", "--pretty"]).await,
            case.pretty,
            "{}",
            case.name
        );
    }
}

#[tokio::test]
async fn markdown_is_the_renderer_output_without_an_extra_newline() {
    for case in cases() {
        assert_eq!(stdout_of(&case, &[]).await, case.markdown, "{}", case.name);
    }
}

#[tokio::test]
async fn session_naming_confirmations_include_each_affected_record() {
    for (tenant, expected) in [
        (
            "session self standalone",
            "session c-1 named home; this standalone terminal window has no participant\n",
        ),
        (
            "session self workspace",
            "session c-1 named home; participant w-1 named Ada\n",
        ),
        (
            "session self workspace absent",
            "session c-1 named home; this workspace window has no joined participant\n",
        ),
    ] {
        for reset in [false, true] {
            let mut case = cases()
                .into_iter()
                .find(|case| case.name == tenant)
                .unwrap();
            case.args = if reset {
                &["session", "self", "--reset"]
            } else {
                &["session", "self", "--name", "Alice"]
            };
            let run = run_cs(&case, case.reply, &[], Answer::AfterClientEof).await;
            assert!(run.output.status.success(), "{:?}", run.output);
            let ControlRequest::SessionSelf {
                window_id,
                name,
                reset: requested_reset,
                ..
            } = run.request
            else {
                panic!("unexpected request")
            };
            assert_eq!(window_id, "w-1");
            assert_eq!(requested_reset, reset);
            assert_eq!(name.as_deref(), if reset { None } else { Some("Alice") });
            assert_eq!(String::from_utf8(run.output.stdout).unwrap(), expected);
        }
    }
}

#[tokio::test]
async fn search_prints_then_fails_when_the_result_carries_errors() {
    let case = search_with_errors();
    for (label, mode) in MODES {
        let run = run_cs(&case, case.reply, mode, Answer::AfterClientEof).await;
        assert!((case.request)(&run.request), "{label}: {:?}", run.request);
        let expected = match label {
            "--json" => format!("{}\n", case.reply),
            "--json --pretty" => case.pretty.to_string(),
            _ => case.markdown.to_string(),
        };
        assert_eq!(
            String::from_utf8(run.output.stdout).expect("utf-8 stdout"),
            expected,
            "{label}"
        );
        assert!(
            !run.output.status.success(),
            "{label}: a result with errors must exit non-zero"
        );
        let stderr = String::from_utf8_lossy(&run.output.stderr);
        assert!(
            stderr.contains("workspace search completed with structured errors"),
            "{label}: stderr: {stderr}"
        );
    }
}

/// The real server dispatches the request, then replies and closes without
/// waiting for `cs` to half-close. When that close arrives first, macOS
/// answers the client's shutdown with ENOTCONN, and `cs` must still print the
/// reply it already has. Which side wins is a scheduling race, so one command
/// runs several times to make a regression likely to show; the fake answers
/// every command alike, and `window list` needs no environment beyond the
/// socket. On Linux the shutdown never fails either way.
#[tokio::test]
async fn a_server_that_answers_and_closes_at_once_still_gets_its_reply_printed() {
    let case = cases()
        .into_iter()
        .find(|case| case.name == "window list")
        .expect("the window list case");
    let expected = format!("{}\n", case.reply);
    for round in 0..16 {
        let run = run_cs(&case, case.reply, &["--json"], Answer::AtOnce).await;
        assert!(
            (case.request)(&run.request),
            "round {round}: unexpected request {:?}",
            run.request
        );
        assert!(
            run.output.status.success(),
            "round {round}: exit {:?}, stderr: {}",
            run.output.status,
            String::from_utf8_lossy(&run.output.stderr)
        );
        assert_eq!(
            String::from_utf8(run.output.stdout).expect("utf-8 stdout"),
            expected,
            "round {round}"
        );
    }
}

#[tokio::test]
async fn survey_and_handover_opt_in_to_client_eof_cancellation() {
    let survey = Case {
        name: "terminal survey",
        args: &[
            "terminal",
            "survey",
            "--tab-name",
            "@@T",
            "--option",
            "yes",
            "question",
        ],
        noun: "survey",
        env: &[],
        reply: "yes",
        pretty: "",
        markdown: "",
        request: |_| true,
    };
    let handover = Case {
        name: "session handover",
        args: &["session", "handover"],
        noun: "handover",
        env: &[("CHAN_WINDOW_ID", "follower")],
        reply: "handover rejected",
        pretty: "",
        markdown: "",
        request: |_| true,
    };
    for case in [&survey, &handover] {
        let run = run_cs(case, case.reply, &[], Answer::WhileClientOpen).await;
        assert!(
            run.output.status.success(),
            "{}: exit {:?}, stderr: {}",
            case.name,
            run.output.status,
            String::from_utf8_lossy(&run.output.stderr)
        );
        assert_eq!(
            run.request_json.get("cancel_on_eof"),
            Some(&serde_json::Value::Bool(true)),
            "{} request did not opt in: {}",
            case.name,
            run.request_json
        );
    }

    let window_list = cases()
        .into_iter()
        .find(|case| case.name == "window list")
        .expect("window list case");
    let run = run_cs(
        &window_list,
        window_list.reply,
        &["--json"],
        Answer::AfterClientEof,
    )
    .await;
    assert!(run.request_json.get("cancel_on_eof").is_none());

    let answers = [
        Case {
            name: "session handover --accept",
            args: &["session", "handover", "--accept"],
            noun: "handover",
            env: &[("CHAN_WINDOW_ID", "leader")],
            reply: "handover answered",
            pretty: "",
            markdown: "",
            request: |_| true,
        },
        Case {
            name: "session handover --reject",
            args: &["session", "handover", "--reject"],
            noun: "handover",
            env: &[("CHAN_WINDOW_ID", "leader")],
            reply: "handover answered",
            pretty: "",
            markdown: "",
            request: |_| true,
        },
    ];
    for answer in answers {
        let run = run_cs(&answer, answer.reply, &[], Answer::AfterClientEof).await;
        assert!(
            run.request_json.get("cancel_on_eof").is_none(),
            "{}: {}",
            answer.name,
            run.request_json
        );
    }
}

#[tokio::test]
async fn owned_requests_carry_the_callers_session_identity() {
    for args in [
        &[
            "terminal",
            "survey",
            "--tab-name",
            "@@T",
            "--option",
            "yes",
            "question",
        ][..],
        &["export", "notes.md", "--format", "pdf"][..],
        &["tunnel", "8080:3000"][..],
    ] {
        for id in ["caller-session", ""] {
            let case = Case {
                name: "owned request",
                args,
                noun: "owned request",
                env: if id.is_empty() {
                    &[("CHAN_WINDOW_ID", "w-1")]
                } else {
                    &[
                        ("CHAN_WINDOW_ID", "w-1"),
                        ("CHAN_SESSION_ID", "caller-session"),
                    ]
                },
                reply: "ok",
                pretty: "",
                markdown: "",
                request: |_| true,
            };
            let run = run_cs(&case, case.reply, &[], Answer::AtOnce).await;
            assert_eq!(
                run.request_json.get("session_id").and_then(|v| v.as_str()),
                (!id.is_empty()).then_some("caller-session"),
                "caller identity: {:?}",
                args
            );
        }
    }
}

/// A reply that is not JSON: plain `--json` still prints it verbatim and
/// exits zero, since nothing parses it; `--json --pretty` fails naming the
/// reply. `cs search` parses before printing, so it fails in both modes.
#[tokio::test]
async fn json_pretty_names_the_reply_it_could_not_parse() {
    for case in cases() {
        let plain = run_cs(&case, "not json", &["--json"], Answer::AfterClientEof).await;
        let pretty = run_cs(
            &case,
            "not json",
            &["--json", "--pretty"],
            Answer::AfterClientEof,
        )
        .await;
        let parse_error = format!("parsing {} JSON", case.noun);
        if case.name == "search" {
            for (label, run) in [("--json", &plain), ("--json --pretty", &pretty)] {
                assert!(!run.output.status.success(), "{}: {label}", case.name);
                let stderr = String::from_utf8_lossy(&run.output.stderr);
                assert!(
                    stderr.contains(&parse_error),
                    "{}: {label}: {stderr}",
                    case.name
                );
            }
            continue;
        }
        assert!(plain.output.status.success(), "{}: --json", case.name);
        assert_eq!(
            String::from_utf8_lossy(&plain.output.stdout),
            "not json\n",
            "{}: --json",
            case.name
        );
        assert!(
            !pretty.output.status.success(),
            "{}: --json --pretty",
            case.name
        );
        let stderr = String::from_utf8_lossy(&pretty.output.stderr);
        assert!(
            stderr.contains(&parse_error),
            "{}: --json --pretty: {stderr}",
            case.name
        );
    }
}

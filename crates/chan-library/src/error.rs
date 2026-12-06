//! The library-wide error type.
//!
//! `Error` is returned by the host lifecycle (`WorkspaceHost::open_*`/`close_*`)
//! and the tenant builder. The variants are generic (workspace / io / config /
//! bad-request / shutting-down) with no HTTP coupling; `chan-server` maps them
//! onto HTTP responses with its own `err_*` helpers and re-exports this type.

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("chan-workspace: {0}")]
    Core(#[from] chan_workspace::ChanError),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("config: {0}")]
    Config(String),
    #[error("{0}")]
    BadRequest(String),
    /// The devserver is stopping or the host's last shutdown sweep has begun.
    /// The message names what was not mounted.
    #[error("{0}")]
    ShuttingDown(String),
    /// A removal or a turn-off of a mounted workspace refused before it
    /// closed anything: the text of `paths` reached neither its file nor its
    /// editor recovery record, and every session that holds it is still
    /// open.
    #[error(
        "unsaved text: {} reached neither its file nor a recovery copy, whose writes \
         failed; the workspace was not closed: fix what stops the writes (the permissions \
         of the folder or of the chan home, a full disk) and try again. A forced close, or a \
         forget that discards unsaved text, goes ahead and loses that text",
        .paths.join(", ")
    )]
    UnwrittenText { paths: Vec<String> },
    /// A removal's or a turn-off's hold on a mounted workspace's editors did
    /// not answer within its bound, as on a root that stopped answering: the
    /// close closed nothing, and the editors stay frozen, pushes refused and
    /// pages keeping their text, until the hold's writes end. The words end
    /// in [`WORKSPACE_STILL_RELEASING`](crate::WORKSPACE_STILL_RELEASING), so
    /// a reader of either answer reads it as a retry.
    #[error(
        "the editors are still writing to a disk that has not answered, so nothing was \
         closed and editing resumes when it answers; workspace is still releasing; retry"
    )]
    EditorsStillWriting,
}

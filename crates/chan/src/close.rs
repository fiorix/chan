use std::fmt;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use chan_workspace::{ChanError, KnownWorkspace, Library, UnsavedText};
use serde::Deserialize;

use crate::control::control_socket_for_pid;
use crate::registry::{library, same_path};
use crate::remote::{cmd_workspace_close_remote, cmd_workspace_forget_remote};
use crate::Personality;

/// Exit status of a `chan workspace forget` whose server answered that the
/// workspace is still releasing: nothing was forgotten, because the server
/// has not let go of the workspace. `EX_TEMPFAIL` of `sysexits.h`, which
/// separates it from a refusal or a failure (exit 1).
const STILL_RELEASING_EXIT: i32 = 75;

/// A `chan workspace forget` whose server answered that the workspace is
/// still releasing. Carried as an `anyhow` error to the dispatch edge, which
/// prints it and exits [`STILL_RELEASING_EXIT`].
#[derive(Debug)]
struct ForgetStillReleasing {
    path: PathBuf,
    /// The server's answer, as it worded it.
    answer: String,
}

impl fmt::Display for ForgetStillReleasing {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} is still registered: its server answered \"{}\"",
            self.path.display(),
            self.answer
        )
    }
}

impl std::error::Error for ForgetStillReleasing {}

/// A close whose reachable host is still releasing its mounted workspace.
/// Keep the host's exact answer for the CLI's temporary-failure report.
#[derive(Debug)]
struct CloseStillReleasing(String);

impl fmt::Display for CloseStillReleasing {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for CloseStillReleasing {}

/// Forget `path` from the registry: drop the registry key and the whole
/// `~/.chan/workspaces/<key>/` metadata dir (trash included), leaving the
/// filesystem contents untouched. Reached through `chan workspace forget`.
/// The caller is responsible for tearing down any running serve first;
/// neither unregister method does so. A selected row is removed by the root
/// it stores, regardless of where that path resolves now.
///
/// The unregister refuses, having changed nothing, while the workspace's
/// editor recovery store holds a record (text that may be in no file),
/// unless `unsaved` discards that text; the refusal names the store, what it
/// holds and the discard flag. The metadata dir goes after the unregister has
/// let the writer lock go, so this never deletes a file under the recovery
/// store ([`remove_metadata_dir`]): a record written since stays, with the
/// row already gone, and is named.
fn remove_from_registry(
    lib: &Library,
    path: &Path,
    row: Option<&KnownWorkspace>,
    unsaved: UnsavedText,
) -> Result<()> {
    // Capture the metadata paths before `unregister_workspace` drops the
    // registry key (after which the path no longer resolves to it).
    let metadata = row
        .map(|row| lib.workspace_paths_for_row(row))
        .or_else(|| lib.workspace_paths_for(path));
    // chan-server owns the records' format: it sweeps, under the writer
    // lock, the records an older release left that hold nothing a file
    // lacks, before the guard looks.
    let settle = &chan_server::settle_recovery_records;
    let removed = match row {
        Some(row) => lib.unregister_workspace_row(&row.root_path, &row.root_path, unsaved, settle),
        None => lib.unregister_workspace(path, unsaved, settle),
    };
    let removed = match removed {
        Err(error @ ChanError::UnsavedRecoveryText { .. }) => {
            anyhow::bail!("{}", unsaved_refusal(path, error))
        }
        removed => removed.with_context(|| format!("unregistering {}", path.display()))?,
    };
    if removed {
        // `reset_workspace(Everything)` deliberately preserves the trash +
        // lock dirs (other callers rely on that). Forgetting a workspace means
        // "forget everything", so drop the whole metadata dir -- trash
        // included -- leaving no `~/.chan/workspaces/<key>/` behind.
        println!("unregistered: {}", path.display());
        if let Some(metadata) = metadata {
            #[cfg(test)]
            before_metadata_removal();
            if !remove_metadata_dir(&metadata.root, &metadata.editor_sessions) {
                eprintln!(
                    "chan: kept {}: editor recovery records were written there after the \
                     forget checked it",
                    metadata.editor_sessions.display()
                );
            }
        }
    } else {
        println!("(not registered: {})", path.display());
    }
    Ok(())
}

/// Remove a forgotten workspace's metadata dir `root`, leaving every file
/// under its editor recovery store `store`, and say whether the store is
/// gone. The unregister wiped the store under the writer lock, past the
/// guard that refuses over a record; a record there now was written since,
/// under no lock, and is text that may be in no file. So every other entry
/// of `root` is removed whole, and under `store` only directories, bottom
/// up, each once it is empty ([`remove_empty_dirs`]): a record keeps the
/// directories that hold it, `store` and `root`.
fn remove_metadata_dir(root: &Path, store: &Path) -> bool {
    if let Ok(entries) = std::fs::read_dir(root) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path == store {
                continue;
            }
            let _ = if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                std::fs::remove_dir_all(&path)
            } else {
                std::fs::remove_file(&path)
            };
        }
    }
    remove_empty_dirs(store);
    let _ = std::fs::remove_dir(root);
    std::fs::symlink_metadata(store).is_err()
}

/// Remove `dir` and the directories under it, bottom up, each with a
/// removal that fails on a directory that is not empty, so no file, and no
/// directory that holds one, is removed. A symlink is not followed.
fn remove_empty_dirs(dir: &Path) {
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                remove_empty_dirs(&entry.path());
            }
        }
    }
    let _ = std::fs::remove_dir(dir);
}

#[cfg(test)]
thread_local! {
    /// Run once, on this thread, by the next forget between its unregister
    /// and its removal of the metadata dir: a test's stand-in for a process
    /// that writes a recovery record in that window.
    static BEFORE_METADATA_REMOVAL: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn before_metadata_removal() {
    if let Some(hook) = BEFORE_METADATA_REMOVAL.with(|hook| hook.borrow_mut().take()) {
        hook();
    }
}

/// What a forget the guard over the editor recovery store and the drafts
/// refused prints: the guard's words (the store and the drafts, what they
/// hold or could not read), what keeps or clears each, and the discard, as
/// a host that refused the forget words them.
fn unsaved_refusal(path: &Path, error: ChanError) -> String {
    let words = chan_server::removal_refusal_sentence(&chan_server::Error::Core(error), path)
        .unwrap_or_default();
    format!("refusing to forget {}: {words}", path.display())
}

/// A typed path names its exact stored row when every `..` pops a plain directory.
/// Other paths use the resolved lookup.
fn stored_row_named_by(lib: &Library, path: &Path) -> Result<Option<KnownWorkspace>> {
    let given = chan_workspace::paths::strip_verbatim_prefix(path);
    let absolute = if given.is_absolute() {
        given
    } else {
        std::env::current_dir()?.join(given)
    };
    let mut given = PathBuf::new();
    for component in chan_workspace::paths::strip_verbatim_prefix(&absolute).components() {
        match component {
            Component::ParentDir => {
                if !matches!(std::fs::symlink_metadata(&given), Ok(meta) if meta.file_type().is_dir())
                {
                    return Ok(None);
                }
                given.pop();
            }
            Component::CurDir => {}
            other => given.push(other.as_os_str()),
        }
    }
    Ok(lib
        .list_workspaces()
        .into_iter()
        .find(|row| row.root_path == given))
}

/// `chan close {path}`: tear down a running server holding `path`, releasing
/// its writer lock. "Not currently served" is a success, since the goal is
/// "this workspace is not served"; it reports closed only once the writer
/// lock is free, and a lock still held is a failure naming its holder. A
/// reachable host's still-releasing answer is a temporary failure. With
/// `remove`, it then also forgets the workspace from the registry (`chan
/// workspace forget`), unless the holder refused the teardown over live
/// terminals, kept the lock, or a discovered devserver cannot complete the
/// removal. `unsaved` decides the workspace's editor recovery records on
/// every removal the forget asks for, the host's and its own.
async fn cmd_close(
    path: PathBuf,
    remove: bool,
    unsaved: UnsavedText,
    personality: Personality,
) -> Result<()> {
    let lib = library()?;
    let row = if remove {
        stored_row_named_by(&lib, &path)?
    } else {
        None
    };
    // Pass `remove` through so a host (devserver/desktop) that serves this
    // workspace also unregisters it from its own library + overlay; the local
    // `remove_from_registry` below then handles the caller's config.toml +
    // metadata (and the not-served / standalone cases the host can't).
    match unserve_running(&lib, &path, remove, unsaved, personality, row.as_ref()).await {
        Ok(UnserveOutcome::Unserved) => println!("closed: {}", path.display()),
        Ok(UnserveOutcome::NotServed) => println!("(not served: {})", path.display()),
        Ok(UnserveOutcome::Refused { active_terminals }) => {
            anyhow::bail!(
                "refusing to close {}: {active_terminals} live terminal(s)",
                path.display()
            );
        }
        Ok(UnserveOutcome::RemovalStillReleasing { answer }) => {
            return Err(ForgetStillReleasing { path, answer }.into());
        }
        Ok(UnserveOutcome::CloseStillReleasing { answer }) => {
            return Err(CloseStillReleasing(answer).into());
        }
        Ok(UnserveOutcome::DevserverFailure { reason }) => anyhow::bail!("{reason}"),
        // The host refused over unsaved text, and its own words say what
        // keeps or clears that text: the close or the forget stops here,
        // with nothing of its own to remove.
        Ok(UnserveOutcome::UnsavedText { answer }) => {
            anyhow::bail!("{}", unsaved_text_refusal(&path, remove, &answer))
        }
        Ok(UnserveOutcome::DesktopUnanswered) => {
            anyhow::bail!(
                "chan-desktop took the {} of {} and did not answer: it may still be closing \
                 it; look at the desktop, then try again",
                if remove { "forget" } else { "close" },
                path.display()
            )
        }
        Ok(UnserveOutcome::Unreachable { pid }) => {
            anyhow::bail!(
                "refusing to report {} closed: {} holds its writer lock and answered on no control socket",
                path.display(),
                lock_holder_name(pid)
            );
        }
        Ok(UnserveOutcome::StillHeld { pid }) => {
            anyhow::bail!(
                "refusing to report {} closed: {} still holds its writer lock {}s after the close was sent",
                path.display(),
                lock_holder_name(pid),
                LOCK_HOLDER_BOUND.as_secs()
            );
        }
        // A failed teardown whose holder has let go of the workspace is still
        // "best effort": report it with what the server answered, then (on
        // forget) drop the registry entry anyway.
        Err(e) => eprintln!(
            "chan: could not reach the server for {} ({e:#}); treating as closed.",
            path.display()
        ),
    }
    if remove {
        remove_from_registry(&lib, &path, row.as_ref(), unsaved)?;
    }
    Ok(())
}

enum UnserveOutcome {
    /// A live holder was reached and told to unserve; its flock released.
    Unserved,
    /// No lock holder or matching devserver can be reached for this workspace.
    NotServed,
    /// A live holder refused teardown because live terminals would be killed.
    Refused { active_terminals: usize },
    /// A live host asked to remove the workspace answered that an earlier
    /// call of its own on the root has not let go: it removed nothing and
    /// still holds the workspace in its library. Carries its answer.
    RemovalStillReleasing { answer: String },
    /// A live host answered that a close has not finished releasing this root.
    CloseStillReleasing { answer: String },
    /// A discovered devserver for this library could not complete removal,
    /// or a reached holder answered an error and kept the writer lock.
    DevserverFailure { reason: String },
    /// A host asked to close or remove the workspace refused over unsaved
    /// text: its editors hold text no file or record does, or its recovery
    /// store or drafts hold text the removal would wipe. Carries its answer.
    UnsavedText { answer: String },
    /// The desktop took the close and gave no answer: it may still be
    /// closing or removing the workspace, so nothing else is asked.
    DesktopUnanswered,
    /// The writer lock stayed held through [`LOCK_HOLDER_BOUND`] with no
    /// control socket of its recorded holder answering, or with no holder
    /// record to read: the workspace is held, and nothing was asked to let go.
    Unreachable { pid: Option<u32> },
    /// A desktop or the lock's holder accepted the close, and the writer lock
    /// was still held at [`LOCK_HOLDER_BOUND`]: the workspace is not closed.
    /// Names the holder the lock's record gives, else the pid that was asked.
    StillHeld { pid: Option<u32> },
}

/// How a close failure names the writer lock's holder.
fn lock_holder_name(pid: Option<u32>) -> String {
    pid.map_or_else(|| "another process".to_string(), |pid| format!("pid {pid}"))
}

/// What a close or a forget of `path` says when a host refused it over
/// unsaved text, its `answer` naming what the host was doing to which path:
/// the path once, then the host's words.
fn unsaved_text_refusal(path: &Path, remove: bool, answer: &str) -> String {
    format!(
        "refusing to {} {}: {}",
        if remove { "forget" } else { "close" },
        path.display(),
        chan_server::unsaved_text_words(answer)
    )
}

/// How long a close waits for a held writer lock's holder to answer on a
/// control socket, and for the lock to be released after the holder was asked.
const LOCK_HOLDER_BOUND: Duration = Duration::from_secs(5);

/// Pause between looks for a held writer lock's holder. Each look asks every
/// stable control socket it finds who it is.
const LOCK_HOLDER_POLL: Duration = Duration::from_millis(200);

/// Who holds a workspace's writer lock, as a close finds it.
enum LockHolder {
    /// The lock is free, including under a record a holder that is gone left.
    Free,
    /// The recorded holder's control socket.
    Reachable { pid: u32, socket: PathBuf },
    /// The lock stayed held through [`LOCK_HOLDER_BOUND`] with no control
    /// socket of the recorded holder found.
    Unreachable { pid: Option<u32> },
}

/// Find the holder of the writer lock at `lock_dir`. A held lock whose holder
/// has no control socket yet, or no record yet, is looked at again until
/// [`LOCK_HOLDER_BOUND`]: an acquirer publishes its record just after it
/// locks and a server binds its control sockets as it starts, and a socket
/// may miss one identity probe while its process is busy.
async fn find_lock_holder(lock_dir: &Path) -> LockHolder {
    let deadline = Instant::now() + LOCK_HOLDER_BOUND;
    loop {
        let record = chan_workspace::lock::read_lock_record(lock_dir);
        if let Some(record) = &record {
            if let Some(socket) = control_socket_for_pid(record.pid).await {
                return LockHolder::Reachable {
                    pid: record.pid,
                    socket,
                };
            }
        }
        if chan_workspace::lock::is_free(lock_dir) {
            return LockHolder::Free;
        }
        if Instant::now() >= deadline {
            return LockHolder::Unreachable {
                pid: record.map(|record| record.pid),
            };
        }
        tokio::time::sleep(LOCK_HOLDER_POLL).await;
    }
}

#[derive(Debug, PartialEq, Eq)]
enum LibraryDevserverMatch {
    None,
    One(usize),
    Ambiguous,
}

fn matching_devserver<'a>(
    library_root: &Path,
    roots: impl Iterator<Item = &'a Path>,
) -> LibraryDevserverMatch {
    let mut selected = None;
    for (index, root) in roots.enumerate() {
        if same_path(root, library_root) {
            if selected.is_some() {
                return LibraryDevserverMatch::Ambiguous;
            }
            selected = Some(index);
        }
    }
    selected.map_or(LibraryDevserverMatch::None, LibraryDevserverMatch::One)
}

/// Ask the one discovered devserver for this library to remove an off row.
/// A discovered host must answer before the caller changes the registry on disk.
async fn forget_on_library_devserver(
    lib: &Library,
    requested: &Path,
    lock_dir: &Path,
    unsaved: UnsavedText,
) -> UnserveOutcome {
    let library_root = lib
        .config_path()
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(chan_workspace::paths::config_dir);
    let instances = chan_server::devserver_handoff::discover_devservers().await;
    let selected = matching_devserver(
        &library_root,
        instances
            .iter()
            .map(|instance| instance.library_root.as_path()),
    );
    let instance = match selected {
        LibraryDevserverMatch::None => return UnserveOutcome::NotServed,
        LibraryDevserverMatch::One(index) => &instances[index],
        LibraryDevserverMatch::Ambiguous => {
            let matches = instances
                .iter()
                .filter(|instance| same_path(&instance.library_root, &library_root))
                .map(|instance| {
                    format!(
                        "pid {} port {} library {}",
                        instance.pid,
                        instance.port,
                        instance.library_root.display()
                    )
                })
                .collect::<Vec<_>>()
                .join("; ");
            return UnserveOutcome::DevserverFailure {
                reason: format!(
                    "refusing to forget {}: multiple matching devservers ({matches})",
                    requested.display()
                ),
            };
        }
    };
    let host = format!(
        "devserver pid {} port {} library {}",
        instance.pid,
        instance.port,
        instance.library_root.display()
    );
    let Some(socket) = control_socket_for_pid(instance.pid).await else {
        return UnserveOutcome::DevserverFailure {
            reason: format!(
                "refusing to forget {}: {host} has no reachable control socket",
                requested.display()
            ),
        };
    };
    let answer = chan_shell::send_control_request(
        &socket,
        chan_shell::ControlRequest::Close {
            path: requested.to_path_buf(),
            remove: true,
            discard_unsaved: unsaved == UnsavedText::Discard,
        },
    )
    .await;
    match answer {
        Ok(_) => released_or_still_held(lock_dir, None),
        Err(error) => {
            let message = error.to_string();
            if let Some(active_terminals) = parse_live_terminals_refusal(&message) {
                return UnserveOutcome::Refused { active_terminals };
            }
            if answers_still_releasing(&message) {
                return UnserveOutcome::RemovalStillReleasing { answer: message };
            }
            if chan_server::answers_unsaved_text(&message) {
                return UnserveOutcome::UnsavedText { answer: message };
            }
            UnserveOutcome::DevserverFailure {
                reason: format!(
                    "could not confirm forgetting {}: {host}: {error:#}; run the command again to see whether the workspace is still registered",
                    requested.display()
                ),
            }
        }
    }
}

#[derive(Deserialize)]
struct LiveTerminalsBody {
    active_terminals: usize,
}

/// The live-terminal count of a host's close refusal: a JSON object with a
/// non-negative integer `active_terminals`. The count alone is read, because
/// the host may be another build that words the fields beside it differently,
/// and a refusal that is not read is taken for a server that could not be
/// reached and the workspace for closed.
fn parse_live_terminals_refusal(message: &str) -> Option<usize> {
    // serde reads a struct from a JSON array by position as well as from an
    // object, and only an object is a refusal.
    let object: serde_json::Map<String, serde_json::Value> = serde_json::from_str(message).ok()?;
    let body: LiveTerminalsBody = serde_json::from_value(object.into()).ok()?;
    Some(body.active_terminals)
}

/// Whether a server's close or removal answer says that the workspace is still
/// releasing. The answer ends with [`chan_server::WORKSPACE_STILL_RELEASING`];
/// the path and action before it are the server's own rendering.
fn answers_still_releasing(message: &str) -> bool {
    message.ends_with(chan_server::WORKSPACE_STILL_RELEASING)
}

/// Shared by `chan close` and `chan workspace forget`. Tries the desktop
/// handoff, then discovers the holder from the `writer.lock` record and asks
/// it over its control socket to tear down. A desktop that does not serve the
/// workspace sends the close on to that holder, as with no desktop running.
/// When a forget has a stored row but no reachable lock-record holder and a
/// free writer lock, it asks the discovered devserver for that library. A
/// close is `Unserved` only once the writer lock is free; a lock still held
/// at [`LOCK_HOLDER_BOUND`] after the close was accepted is `StillHeld`.
///
/// With `remove`, a HOST (devserver / desktop) also UNREGISTERS the workspace
/// from its library + overlay, so the removal is reflected in the host's own
/// registry -- not just the caller's local `config.toml`. This is what keeps a
/// devserver-served workspace from lingering in the launcher (and surviving a
/// restart) after `chan workspace forget`.
async fn unserve_running(
    lib: &Library,
    path: &Path,
    remove: bool,
    unsaved: UnsavedText,
    personality: Personality,
    row: Option<&KnownWorkspace>,
) -> Result<UnserveOutcome> {
    let discard_unsaved = remove && unsaved == UnsavedText::Discard;
    // A stored root names its own row on a forget. Other paths and every
    // close use the canonical request name the hosts read.
    let requested = row
        .map(|row| row.root_path.clone())
        .unwrap_or_else(|| chan_workspace::paths::canonicalize_normalized(path));
    // Failed resolution can leave `..` in the request. The desktop matches
    // stored roots lexically, so let the resolved lookup below answer it.
    let unresolved_forget_parent = remove
        && row.is_none()
        && requested
            .components()
            .any(|component| component == Component::ParentDir);

    // Desktop close handoff, mirroring the `chan serve` handoff. A running
    // same-user chan-desktop owns the workspace flock AND its own library +
    // overlay; the per-pid control socket reaches the embedded host (the window
    // closes) but never updates the desktop's runtime map, so the launcher shows
    // the workspace stale-on and a restart resurrects it. The well-known handoff
    // socket sidesteps that and the pid-discovery miss (a GUI desktop whose
    // runtime socket directory differs from the terminal's). Gated like the
    // open handoff: only the Desktop personality or the forced shim hands off,
    // never a plain standalone binary; `CHAN_NO_DESKTOP_HANDOFF` opts out.
    // A still-releasing answer stops here; a desktop that does not serve the
    // workspace and other desktop errors fall through to the control-socket
    // and devserver paths below.
    let want_desktop_handoff = (personality == Personality::Desktop
        || chan_server::handoff::handoff_forced())
        && !chan_server::handoff::handoff_opt_out()
        && !unresolved_forget_parent;
    if want_desktop_handoff {
        use chan_server::handoff::Outcome;
        match chan_server::handoff::try_close_workspace(&requested, remove, discard_unsaved).await {
            Outcome::HandedOff => {
                // The desktop releases its flock during teardown; wait it out so a
                // `chan serve` racing right behind doesn't see a transient
                // WorkspaceLocked, and so a lock someone else holds is not
                // reported closed. Only the locally-registered case resolves a
                // lock dir to wait on.
                let Some(paths) = row
                    .map(|row| lib.workspace_paths_for_row(row))
                    .or_else(|| lib.workspace_paths_for(path))
                else {
                    return Ok(UnserveOutcome::Unserved);
                };
                return Ok(released_or_still_held(&paths.lock, None));
            }
            Outcome::CloseRefused { active_terminals } => {
                return Ok(UnserveOutcome::Refused { active_terminals });
            }
            Outcome::DesktopError { message } if answers_still_releasing(&message) => {
                return Ok(if remove {
                    UnserveOutcome::RemovalStillReleasing { answer: message }
                } else {
                    UnserveOutcome::CloseStillReleasing { answer: message }
                });
            }
            Outcome::DesktopError { message } if chan_server::answers_unsaved_text(&message) => {
                return Ok(UnserveOutcome::UnsavedText { answer: message });
            }
            Outcome::CloseUnanswered => return Ok(UnserveOutcome::DesktopUnanswered),
            // No desktop closed this workspace, so whoever holds its writer
            // lock, a standalone `chan serve` among them, is asked below.
            Outcome::NotServed
            | Outcome::NoDesktop
            | Outcome::VersionSkew { .. }
            | Outcome::DesktopError { .. } => {}
        }
    }

    let Some(paths) = row
        .map(|row| lib.workspace_paths_for_row(row))
        .or_else(|| lib.workspace_paths_for(path))
    else {
        return Ok(UnserveOutcome::NotServed); // no row => no devserver removal
    };
    // A free lock reads not served: no holder, or a stale record whose holder
    // is gone. Only a free lock permits asking the devserver to remove the row.
    // A lock still held with no holder reached is not reported closed.
    let (pid, socket) = match find_lock_holder(&paths.lock).await {
        LockHolder::Reachable { pid, socket } => (pid, socket),
        LockHolder::Free => {
            return Ok(if remove && row.is_some() {
                forget_on_library_devserver(lib, &requested, &paths.lock, unsaved).await
            } else {
                UnserveOutcome::NotServed
            });
        }
        LockHolder::Unreachable { pid } => return Ok(UnserveOutcome::Unreachable { pid }),
    };
    match chan_shell::send_control_request(
        &socket,
        chan_shell::ControlRequest::Close {
            path: requested,
            remove,
            discard_unsaved,
        },
    )
    .await
    {
        Ok(_) => {}
        Err(e) => {
            let message = e.to_string();
            if let Some(active_terminals) = parse_live_terminals_refusal(&message) {
                return Ok(UnserveOutcome::Refused { active_terminals });
            }
            if answers_still_releasing(&message) {
                return Ok(if remove {
                    UnserveOutcome::RemovalStillReleasing { answer: message }
                } else {
                    UnserveOutcome::CloseStillReleasing { answer: message }
                });
            }
            if chan_server::answers_unsaved_text(&message) {
                return Ok(UnserveOutcome::UnsavedText { answer: message });
            }
            // A holder that answered an error and still holds the workspace
            // has not let it go, so the close is not reported done.
            if !wait_for_lock_release(&paths.lock) {
                return Ok(UnserveOutcome::DevserverFailure {
                    reason: format!(
                        "could not close {}: pid {pid} still holds its writer lock and answered: {message}",
                        path.display()
                    ),
                });
            }
            return Err(e).with_context(|| format!("asking the server (pid {pid}) to tear down"));
        }
    }
    Ok(released_or_still_held(&paths.lock, Some(pid)))
}

/// The answer of a close that was accepted: `Unserved` once the writer lock at
/// `lock_dir` is free within [`LOCK_HOLDER_BOUND`], else `StillHeld` naming
/// the holder its record gives, or `asked` when there is no record.
fn released_or_still_held(lock_dir: &Path, asked: Option<u32>) -> UnserveOutcome {
    if wait_for_lock_release(lock_dir) {
        return UnserveOutcome::Unserved;
    }
    UnserveOutcome::StillHeld {
        pid: chan_workspace::lock::read_lock_record(lock_dir)
            .map(|record| record.pid)
            .or(asked),
    }
}

/// Block (bounded by [`LOCK_HOLDER_BOUND`]) until the writer lock for
/// `lock_dir` is free after a serve was asked to unserve, and say whether it
/// is. The server drops the flock asynchronously during graceful shutdown, so
/// a `chan serve` racing right behind would otherwise see a transient
/// `WorkspaceLocked`.
fn wait_for_lock_release(lock_dir: &Path) -> bool {
    let deadline = Instant::now() + LOCK_HOLDER_BOUND;
    while !chan_workspace::lock::is_free(lock_dir) {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    true
}

/// `chan close` / `chan workspace close` / `chan workspace forget`: the
/// remote arm when `--on` is given, else the local teardown. A local close or
/// forget answered still releasing ends the process here with
/// [`STILL_RELEASING_EXIT`].
pub(super) async fn cmd_close_cli(
    path: PathBuf,
    on: Option<String>,
    remove: bool,
    unsaved: UnsavedText,
    personality: Personality,
) -> Result<()> {
    match on {
        Some(target) => {
            let path = path.to_string_lossy().into_owned();
            if remove {
                cmd_workspace_forget_remote(&path, &target).await
            } else {
                cmd_workspace_close_remote(&path, &target).await
            }
        }
        None => match cmd_close(path, remove, unsaved, personality).await {
            Err(err) if err.is::<ForgetStillReleasing>() || err.is::<CloseStillReleasing>() => {
                eprintln!("chan: {err}");
                std::process::exit(STILL_RELEASING_EXIT);
            }
            outcome => outcome,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A host's refusal over unsaved text names what it was doing to which
    /// path; the CLI's words name the path once, then the host's, for a
    /// forget and a close alike.
    #[test]
    fn a_refusal_over_unsaved_text_names_the_path_once() {
        let path = Path::new("/srv/notes");
        let answer = "removing /srv/notes: unsaved text: a.md reached neither its file nor \
             a recovery copy";
        assert_eq!(
            unsaved_text_refusal(path, true, answer),
            "refusing to forget /srv/notes: unsaved text: a.md reached neither its file nor \
             a recovery copy"
        );
        let answer = "closing embedded workspace /srv/notes: unsaved text: a.md reached \
             neither its file nor a recovery copy";
        assert_eq!(
            unsaved_text_refusal(path, false, answer),
            "refusing to close /srv/notes: unsaved text: a.md reached neither its file nor a \
             recovery copy"
        );
    }

    #[test]
    fn forget_selects_exactly_one_devserver_for_its_library() {
        let own = Path::new("unregistered-library-own");
        let other = Path::new("unregistered-library-other");
        assert_eq!(
            matching_devserver(own, [other].into_iter()),
            LibraryDevserverMatch::None
        );
        assert_eq!(
            matching_devserver(own, [other, own].into_iter()),
            LibraryDevserverMatch::One(1)
        );
        assert_eq!(
            matching_devserver(own, [own, own].into_iter()),
            LibraryDevserverMatch::Ambiguous
        );
    }

    /// A host's close refusal is read by its live-terminal count, whatever
    /// the host puts beside it, so a host of another build is still read as
    /// a refusal. A message that is not a JSON object with a count is some
    /// other failure.
    #[test]
    fn a_close_refusal_is_read_by_its_count() {
        let rows: [(&str, Option<usize>); 8] = [
            (
                r#"{"error":"live_terminals","active_terminals":2}"#,
                Some(2),
            ),
            (
                r#"{"error":"workspace has 2 live terminal session(s)","code":"live_terminals","active_terminals":2}"#,
                Some(2),
            ),
            (r#"{"active_terminals":2}"#, Some(2)),
            ("no workspace mounted for /srv/notes", None),
            (r#"{"error":"live_terminals"}"#, None),
            (r#"{"active_terminals":"2"}"#, None),
            (r#"{"active_terminals":-1}"#, None),
            ("[2]", None),
        ];
        let misread: Vec<_> = rows
            .iter()
            .filter_map(|&(message, want)| {
                let read = parse_live_terminals_refusal(message);
                (read != want).then_some((message, read))
            })
            .collect();
        assert!(
            misread.is_empty(),
            "messages read as another count than the table's: {misread:#?}"
        );
    }

    /// A removal's answer is read as still releasing by the words it closes
    /// with, whatever path the server put before them.
    #[test]
    fn a_still_releasing_answer_is_read_by_its_closing_words() {
        let rows: [(&str, bool); 6] = [
            (
                "removing /srv/notes: workspace is still releasing; retry",
                true,
            ),
            (
                r"removing C:\notes: workspace is still releasing; retry",
                true,
            ),
            ("workspace is still releasing; retry", true),
            ("removing /srv/notes: workspace is locked", false),
            ("no workspace registered for /srv/notes", false),
            (
                "removing /srv/workspace is still releasing; retry/notes: gone",
                false,
            ),
        ];
        let misread: Vec<_> = rows
            .iter()
            .filter(|&&(message, want)| answers_still_releasing(message) != want)
            .collect();
        assert!(
            misread.is_empty(),
            "answers read the other way than the table's: {misread:#?}"
        );
    }

    /// A forget the CLI makes itself, with no server holding the workspace
    /// (or after a standalone serve of it exited), wipes the editor's
    /// recovery store, so while the store holds a record it refuses and
    /// changes nothing: the row, the record and the metadata stay.
    #[test]
    fn an_offline_forget_refuses_while_the_recovery_store_holds_a_record() {
        let cfg = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let paths = lib.workspace_paths_for(root.path()).unwrap();
        let record = paths.editor_sessions.join("v1/documents/a.md.json");
        std::fs::create_dir_all(record.parent().unwrap()).unwrap();
        std::fs::write(&record, b"recovery record").unwrap();

        let refused = remove_from_registry(&lib, root.path(), None, UnsavedText::Refuse)
            .expect_err("the offline forget over a record")
            .to_string();
        assert!(
            refused.contains(paths.editor_sessions.to_str().unwrap())
                && refused.contains("v1/documents/a.md.json")
                && refused.contains("--discard-unsaved"),
            "{refused}"
        );
        assert!(record.is_file(), "the refused forget wiped the record");
        assert!(paths.root.is_dir(), "the refused forget wiped the metadata");
        assert_eq!(lib.list_workspaces().len(), 1);

        // The person accepts losing that text.
        remove_from_registry(&lib, root.path(), None, UnsavedText::Discard).unwrap();
        assert!(lib.list_workspaces().is_empty());
        assert!(
            !paths.root.exists(),
            "the forget that discards kept the metadata"
        );
    }

    /// Records an older release left settled hold no text a file lacks: a
    /// clean record and a skipped marker do not refuse the CLI's own forget,
    /// which sweeps them before its guard looks.
    #[test]
    fn an_offline_forget_goes_ahead_over_records_an_older_release_left_settled() {
        // The editor's 64-bit FNV-1a, the hash a record's baseline carries.
        fn content_hash(text: &str) -> u64 {
            text.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
                (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
            })
        }
        let cfg = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let paths = lib.workspace_paths_for(root.path()).unwrap();
        let documents = paths.editor_sessions.join("v1/documents");
        std::fs::create_dir_all(&documents).unwrap();
        let clean = serde_json::json!({
            "format": 1,
            "kind": "document",
            "path": "a.md",
            "authority": "hello",
            "authority_version": 1,
            "write_budget": 1024,
            "flushed_mtime_ns": null,
            "baseline": {
                "content": "hello",
                "content_hash": content_hash("hello"),
                "mtime_ns": null,
                "authority_version": 1
            },
            "lifecycle": { "state": "clean" }
        });
        std::fs::write(
            documents.join("a.md.json"),
            serde_json::to_vec(&clean).unwrap(),
        )
        .unwrap();
        std::fs::write(
            documents.join("b.md.json"),
            br#"{"format":1,"kind":"document","path":"b.md","skipped":true}"#,
        )
        .unwrap();

        let forgot = remove_from_registry(&lib, root.path(), None, UnsavedText::Refuse);
        assert!(forgot.is_ok(), "{forgot:?}");
        assert!(lib.list_workspaces().is_empty());
        assert!(!paths.root.exists(), "the forget kept the metadata");
    }

    /// A record that reaches the recovery store after the forget's
    /// unregister passed its guard, when no writer lock is held any more,
    /// is kept: the CLI removes every other entry of the metadata dir, and
    /// under the store only directories, each once it is empty, so the
    /// record stays with the directories that hold it, and so does the
    /// metadata dir.
    #[test]
    fn a_record_written_after_the_forgets_guard_is_kept() {
        let cfg = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let paths = lib.workspace_paths_for(root.path()).unwrap();
        let trashed = paths.trash.join("entry/meta.json");
        std::fs::create_dir_all(trashed.parent().unwrap()).unwrap();
        std::fs::write(&trashed, b"{}").unwrap();
        let record = paths.editor_sessions.join("v1/documents/a.md.json");
        let empty = paths.editor_sessions.join("v1/scenes");
        {
            let (record, empty) = (record.clone(), empty.clone());
            BEFORE_METADATA_REMOVAL.with(|hook| {
                *hook.borrow_mut() = Some(Box::new(move || {
                    std::fs::create_dir_all(record.parent().unwrap()).unwrap();
                    std::fs::write(&record, b"late record").unwrap();
                    std::fs::create_dir_all(&empty).unwrap();
                }))
            });
        }

        let forgot = remove_from_registry(&lib, root.path(), None, UnsavedText::Refuse);
        assert!(forgot.is_ok(), "{forgot:?}");
        assert!(lib.list_workspaces().is_empty());
        assert_eq!(
            std::fs::read(&record).ok().as_deref(),
            Some(&b"late record"[..]),
            "the forget deleted a record written after its guard"
        );
        assert!(!trashed.exists(), "the forget kept the trash");
        assert!(
            !empty.exists(),
            "the forget kept an empty directory of the store"
        );
    }

    /// What the forget prints holds the server's answer as it worded it.
    #[test]
    fn a_forget_still_releasing_prints_the_servers_answer() {
        let refusal = ForgetStillReleasing {
            path: PathBuf::from("/srv/notes"),
            answer: "removing /srv/notes: workspace is still releasing; retry".into(),
        };
        assert_eq!(
            refusal.to_string(),
            "/srv/notes is still registered: its server answered \"removing \
             /srv/notes: workspace is still releasing; retry\""
        );
    }
}

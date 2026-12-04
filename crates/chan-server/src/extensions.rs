//! Process-wide local extension discovery and supervision.
//!
//! One `<chan-home>/extensions/<id>.toml` file declares one subprocess. The
//! first workspace tenant starts every valid declaration concurrently and
//! waits for a marker-delimited JSON handshake. Successful extensions stay
//! alive until the owning chan process shuts down; failures are logged and do
//! not prevent the workspace from opening.

use std::ffi::OsString;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{bail, Context};
use futures::future::join_all;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, BufReader};
use tokio::process::{Child, ChildStdout, Command};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::timeout;
use url::{Host, Url};

/// Prefix for the extension's stdout handshake line. The suffix is one JSON
/// object with `url` and `token` string fields.
pub const EXTENSION_HANDSHAKE_MARKER: &str = "CHAN_EXTENSION_V1=";

/// Capability-scoped reverse-proxy namespace mounted inside every workspace
/// tenant. The browser sees only this path; the extension's loopback address
/// and bearer remain process-private.
pub(crate) const EXTENSION_PROXY_PREFIX: &str = "/_chan/extensions";

const CONFIG_LIMIT_BYTES: u64 = 64 * 1024;
const HANDSHAKE_LINE_LIMIT_BYTES: usize = 8 * 1024;
const HANDSHAKE_LINE_LIMIT: usize = 32;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
/// Only the unix `terminate_child` waits out a grace period; the windows
/// path kills outright.
#[cfg(unix)]
const CHILD_SHUTDOWN_GRACE: Duration = Duration::from_secs(2);
const SUPERVISOR_SHUTDOWN_GRACE: Duration = Duration::from_secs(3);

#[derive(Clone)]
pub(crate) struct ExtensionTenantContext {
    pub scope: String,
    pub shutdown_rx: watch::Receiver<bool>,
}

#[cfg(unix)]
type ExtensionProcessGroup = rustix::process::Pid;
#[cfg(not(unix))]
type ExtensionProcessGroup = ();

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct ExtensionView {
    pub id: String,
    pub name: String,
    pub entry_path: String,
    pub capabilities: Vec<ExtensionCapability>,
    pub singleton: bool,
    /// True until the supervisor observes exit or stops the child.
    pub running: bool,
    pub commands: Vec<ExtensionCommand>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum ExtensionCapability {
    SessionContext,
    Presentation,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ExtensionCommand {
    pub id: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub keywords: Vec<String>,
}

#[derive(Clone, Debug)]
pub(crate) struct ExtensionEntry {
    id: String,
    name: String,
    upstream: Url,
    token: String,
    capability: String,
    capabilities: Vec<ExtensionCapability>,
    singleton: bool,
    running: Arc<AtomicBool>,
    commands: Vec<ExtensionCommand>,
}

impl ExtensionEntry {
    fn view(&self) -> ExtensionView {
        ExtensionView {
            id: self.id.clone(),
            name: self.name.clone(),
            entry_path: self
                .public_path_for(&self.upstream)
                .expect("an extension entry always shares its own upstream origin"),
            capabilities: self.capabilities.clone(),
            singleton: self.singleton,
            running: self.running(),
            commands: self.commands.clone(),
        }
    }

    /// Whether the extension's process is running: false once its
    /// supervisor has seen the process exit, or has stopped it.
    pub(crate) fn running(&self) -> bool {
        self.running.load(Ordering::Relaxed)
    }

    pub(crate) fn public_path_for(&self, upstream: &Url) -> Option<String> {
        if upstream.origin() != self.upstream.origin() {
            return None;
        }
        let mut path = format!(
            "{EXTENSION_PROXY_PREFIX}/{}/{}{}",
            self.id,
            self.capability,
            upstream.path()
        );
        if let Some(query) = upstream.query() {
            path.push('?');
            path.push_str(query);
        }
        if let Some(fragment) = upstream.fragment() {
            path.push('#');
            path.push_str(fragment);
        }
        Some(path)
    }

    pub(crate) fn upstream_url(&self, path: &str, query: Option<&str>) -> Url {
        let mut upstream = self.upstream.clone();
        let rooted;
        let path = if path.starts_with('/') {
            path
        } else {
            // Axum currently retains the wildcard's leading slash. Keep the
            // fallback explicit so a router upgrade cannot accidentally retain
            // the handshake entry path.
            rooted = format!("/{path}");
            &rooted
        };
        upstream.set_path(path);
        upstream.set_query(None);
        upstream.set_fragment(None);
        {
            let mut pairs = upstream.query_pairs_mut();
            if let Some(query) = query {
                pairs.extend_pairs(
                    url::form_urlencoded::parse(query.as_bytes()).filter(|(key, _)| key != "t"),
                );
            }
            pairs.append_pair("t", &self.token);
        }
        upstream
    }

    #[cfg(test)]
    pub(crate) fn for_test(
        id: &str,
        name: &str,
        upstream: &str,
        token: &str,
        capability: &str,
    ) -> Self {
        Self {
            id: id.to_string(),
            name: name.to_string(),
            upstream: Url::parse(upstream).expect("test upstream URL"),
            token: token.to_string(),
            capability: capability.to_string(),
            capabilities: Vec::new(),
            singleton: false,
            running: Arc::new(AtomicBool::new(true)),
            commands: Vec::new(),
        }
    }

    /// This entry as its supervisor leaves it once the process has exited.
    #[cfg(test)]
    pub(crate) fn exited_for_test(self) -> Self {
        self.running.store(false, Ordering::Relaxed);
        self
    }
}

#[derive(Debug, Default)]
pub(crate) struct ExtensionCatalog {
    entries: Vec<ExtensionEntry>,
}

impl ExtensionCatalog {
    pub fn views(&self) -> Vec<ExtensionView> {
        self.entries.iter().map(ExtensionEntry::view).collect()
    }

    pub(crate) fn find(&self, id: &str, capability: &str) -> Option<&ExtensionEntry> {
        self.entries
            .iter()
            .find(|entry| entry.id == id && entry.capability == capability)
    }

    fn empty() -> Arc<Self> {
        Arc::new(Self::default())
    }

    #[cfg(test)]
    pub(crate) fn for_test(entries: Vec<ExtensionEntry>) -> Arc<Self> {
        Arc::new(Self { entries })
    }
}

/// Owns every extension supervisor for one chan process.
///
/// The route builder receives only the catalog and its shared running flags.
/// Keeping process handles here makes shutdown ownership explicit and prevents
/// a per-tenant mount from spawning another copy of each extension.
pub struct ExtensionRuntime {
    catalog: Arc<ExtensionCatalog>,
    shutdown_tx: watch::Sender<bool>,
    supervisors: Mutex<Vec<JoinHandle<()>>>,
}

impl ExtensionRuntime {
    /// Discover and start extensions under the active chan home. Every
    /// declaration is opt-in local code execution; individual failures warn
    /// and disappear from the returned catalog instead of failing server boot.
    pub async fn start() -> Self {
        Self::start_in(&chan_workspace::paths::config_dir().join("extensions")).await
    }

    async fn start_in(dir: &Path) -> Self {
        let declarations = load_declarations(dir);
        let attempts = join_all(declarations.into_iter().map(start_extension)).await;
        let (shutdown_tx, _) = watch::channel(false);
        let mut entries = Vec::new();
        let mut supervisors = Vec::new();

        for attempt in attempts {
            match attempt {
                Ok(started) => {
                    entries.push(started.entry.clone());
                    supervisors.push(tokio::spawn(supervise_extension(
                        started,
                        shutdown_tx.subscribe(),
                    )));
                }
                Err(error) => {
                    // The alternate form renders the whole context chain. The
                    // outermost context alone says which step failed ("reading
                    // handshake") but never why, and this line is all an
                    // operator gets for an extension that never appears.
                    tracing::warn!(error = %format_args!("{error:#}"), "extension ignored");
                }
            }
        }

        Self {
            catalog: Arc::new(ExtensionCatalog { entries }),
            shutdown_tx,
            supervisors: Mutex::new(supervisors),
        }
    }

    pub(crate) fn catalog(&self) -> Arc<ExtensionCatalog> {
        self.catalog.clone()
    }

    /// Stop every child process and give all supervisors one shared grace to
    /// reap them. Abort supervisors still pending at the deadline without
    /// extending the wait. Safe to call more than once; the first caller takes
    /// the join handles.
    pub async fn shutdown(&self) {
        let _ = self.shutdown_tx.send(true);
        let mut supervisors = {
            let mut guard = self
                .supervisors
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            std::mem::take(&mut *guard)
        };
        if timeout(SUPERVISOR_SHUTDOWN_GRACE, join_all(supervisors.iter_mut()))
            .await
            .is_err()
        {
            for supervisor in supervisors {
                supervisor.abort();
            }
        }
    }
}

impl Drop for ExtensionRuntime {
    fn drop(&mut self) {
        // The normal server paths call `shutdown().await`. This is the early
        // error/runtime-drop backstop; each tokio Child also has kill_on_drop.
        let _ = self.shutdown_tx.send(true);
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ExtensionFile {
    name: String,
    command: String,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    capabilities: Vec<ExtensionCapability>,
}

#[derive(Debug)]
struct ExtensionDeclaration {
    id: String,
    name: String,
    command: String,
    args: Vec<String>,
    capabilities: Vec<ExtensionCapability>,
    config_path: PathBuf,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ExtensionHandshake {
    url: String,
    token: String,
    #[serde(default)]
    singleton: bool,
    #[serde(default)]
    commands: Vec<ExtensionCommand>,
}

struct StartedExtension {
    entry: ExtensionEntry,
    child: Child,
    stdout: BufReader<ChildStdout>,
    process_group: Option<ExtensionProcessGroup>,
}

fn load_declarations(dir: &Path) -> Vec<ExtensionDeclaration> {
    let read_dir = match std::fs::read_dir(dir) {
        Ok(read_dir) => read_dir,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(error) => {
            tracing::warn!(path = %dir.display(), %error, "extension directory unreadable");
            return Vec::new();
        }
    };

    let mut paths = Vec::new();
    for entry in read_dir {
        match entry {
            Ok(entry) => paths.push(entry.path()),
            Err(error) => {
                tracing::warn!(path = %dir.display(), %error, "extension entry unreadable")
            }
        }
    }
    paths.sort();

    let mut declarations = Vec::new();
    for path in paths {
        if path.extension().and_then(|value| value.to_str()) != Some("toml") {
            continue;
        }
        let Some(id) = extension_id(&path) else {
            tracing::warn!(path = %path.display(), "extension filename is not a lowercase id");
            continue;
        };
        let metadata = match std::fs::metadata(&path) {
            Ok(metadata) if metadata.is_file() => metadata,
            Ok(_) => {
                tracing::warn!(path = %path.display(), "extension config is not a regular file");
                continue;
            }
            Err(error) => {
                tracing::warn!(path = %path.display(), %error, "extension config metadata unavailable");
                continue;
            }
        };
        if metadata.len() > CONFIG_LIMIT_BYTES {
            tracing::warn!(
                path = %path.display(),
                bytes = metadata.len(),
                limit = CONFIG_LIMIT_BYTES,
                "extension config is too large"
            );
            continue;
        }
        let raw = match std::fs::read_to_string(&path) {
            Ok(raw) => raw,
            Err(error) => {
                tracing::warn!(path = %path.display(), %error, "extension config unreadable");
                continue;
            }
        };
        let file: ExtensionFile = match toml::from_str(&raw) {
            Ok(file) => file,
            Err(error) => {
                tracing::warn!(path = %path.display(), %error, "malformed extension config");
                continue;
            }
        };
        let name = file.name.trim();
        if name.is_empty() || name.chars().count() > 128 {
            tracing::warn!(path = %path.display(), "extension name must contain 1 to 128 characters");
            continue;
        }
        if file.command.trim().is_empty() {
            tracing::warn!(path = %path.display(), "extension command is empty");
            continue;
        }
        declarations.push(ExtensionDeclaration {
            id,
            name: name.to_string(),
            command: file.command,
            args: file.args,
            capabilities: file.capabilities,
            config_path: path,
        });
    }
    declarations
}

fn extension_id(path: &Path) -> Option<String> {
    let id = path.file_stem()?.to_str()?;
    let mut bytes = id.bytes();
    let first = bytes.next()?;
    if !first.is_ascii_lowercase() && !first.is_ascii_digit() {
        return None;
    }
    if id.len() > 64
        || !bytes.all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'-' | b'_')
        })
    {
        return None;
    }
    Some(id.to_string())
}

fn extension_command(
    program: &str,
    args: &[String],
    config_path: &Path,
    parent: impl IntoIterator<Item = (OsString, OsString)>,
) -> Command {
    let mut command = Command::from(chan_library::background_command(program));
    command
        .args(args)
        .current_dir(config_path.parent().unwrap_or_else(|| Path::new(".")))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true);
    chan_library::terminal_sessions::clear_appimage_command_env(command.as_std_mut(), parent);
    #[cfg(unix)]
    command.process_group(0);
    command
}

async fn start_extension(declaration: ExtensionDeclaration) -> anyhow::Result<StartedExtension> {
    let ExtensionDeclaration {
        id,
        name,
        command,
        args,
        capabilities,
        config_path,
    } = declaration;
    let mut command_builder = extension_command(&command, &args, &config_path, std::env::vars_os());

    let mut child = command_builder.spawn().with_context(|| {
        format!(
            "extension {id} from {}: spawning {command}",
            config_path.display()
        )
    })?;
    let process_group = process_group_for_child(&child);
    let Some(stdout) = child.stdout.take() else {
        terminate_child(&mut child, process_group).await;
        bail!(
            "extension {id} from {}: stdout was not piped",
            config_path.display()
        );
    };
    let mut stdout = BufReader::new(stdout);

    let handshake = match timeout(HANDSHAKE_TIMEOUT, read_handshake(&mut stdout)).await {
        Ok(Ok(handshake)) => handshake,
        Ok(Err(error)) => {
            // A child that closed stdout by exiting had its exit status fixed
            // before its descriptors closed, so the termination below does
            // not change it and the status is the child's own (127 is a
            // shell's "command not found"). A child still running when the
            // read failed reports the termination's signal instead.
            let exited = match terminate_child(&mut child, process_group).await {
                Some(status) => format!(" (child {status})"),
                None => String::new(),
            };
            return Err(error).with_context(|| {
                format!(
                    "extension {id} from {}: reading handshake{exited}",
                    config_path.display()
                )
            });
        }
        Err(_) => {
            terminate_child(&mut child, process_group).await;
            bail!(
                "extension {id} from {}: no handshake within {} seconds",
                config_path.display(),
                HANDSHAKE_TIMEOUT.as_secs()
            );
        }
    };
    let entry = match extension_entry(&id, &name, capabilities, &handshake) {
        Ok(entry) => entry,
        Err(error) => {
            // `kill_on_drop` covers the direct child, but only the explicit
            // group teardown below covers descendants it may have started
            // before printing a malformed handshake.
            terminate_child(&mut child, process_group).await;
            return Err(error).with_context(|| {
                format!(
                    "extension {id} from {}: invalid handshake",
                    config_path.display()
                )
            });
        }
    };

    Ok(StartedExtension {
        entry,
        child,
        stdout,
        process_group,
    })
}

async fn read_handshake<R>(stdout: &mut R) -> anyhow::Result<ExtensionHandshake>
where
    R: AsyncBufRead + Unpin,
{
    for _ in 0..HANDSHAKE_LINE_LIMIT {
        let Some(line) = read_bounded_line(stdout).await? else {
            bail!("extension stdout closed before the handshake marker");
        };
        let line = std::str::from_utf8(&line).context("extension stdout is not UTF-8")?;
        let Some(marker_at) = line.find(EXTENSION_HANDSHAKE_MARKER) else {
            continue;
        };
        let payload = line[marker_at + EXTENSION_HANDSHAKE_MARKER.len()..].trim();
        return serde_json::from_str(payload).context("handshake JSON is malformed");
    }
    bail!("extension did not print the handshake marker within {HANDSHAKE_LINE_LIMIT} lines")
}

async fn read_bounded_line<R>(reader: &mut R) -> anyhow::Result<Option<Vec<u8>>>
where
    R: AsyncBufRead + Unpin,
{
    let mut line = Vec::new();
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return if line.is_empty() {
                Ok(None)
            } else {
                Ok(Some(line))
            };
        }
        let take = available
            .iter()
            .position(|byte| *byte == b'\n')
            .map_or(available.len(), |at| at + 1);
        if line.len() + take > HANDSHAKE_LINE_LIMIT_BYTES {
            bail!("extension handshake line exceeds {HANDSHAKE_LINE_LIMIT_BYTES} bytes");
        }
        line.extend_from_slice(&available[..take]);
        reader.consume(take);
        if line.ends_with(b"\n") {
            return Ok(Some(line));
        }
    }
}

fn extension_entry(
    id: &str,
    name: &str,
    capabilities: Vec<ExtensionCapability>,
    handshake: &ExtensionHandshake,
) -> anyhow::Result<ExtensionEntry> {
    if handshake.token.trim().is_empty() {
        bail!("handshake token is empty");
    }
    if handshake.token.len() > 4096 {
        bail!("handshake token exceeds 4096 bytes");
    }
    let mut upstream = Url::parse(&handshake.url).context("handshake URL is malformed")?;
    if upstream.scheme() != "http" {
        bail!("handshake URL must use http");
    }
    if !upstream.username().is_empty() || upstream.password().is_some() {
        bail!("handshake URL must not contain userinfo");
    }
    let local = match upstream.host() {
        Some(Host::Ipv4(address)) => address == std::net::Ipv4Addr::LOCALHOST,
        Some(Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
        _ => false,
    };
    if !local {
        bail!("handshake URL must use 127.0.0.1 or localhost");
    }
    if upstream
        .port_or_known_default()
        .is_none_or(|port| port == 0)
    {
        bail!("handshake URL must have a usable port");
    }
    if upstream.query_pairs().any(|(key, _)| key == "t") {
        bail!("handshake URL must not already contain a t query parameter");
    }
    // Pin `localhost` to IPv4 after validation. The extension contract is
    // explicitly 127.0.0.1-only, and proxy resolution must not consult a
    // mutable hosts file after accepting the handshake.
    upstream
        .set_host(Some("127.0.0.1"))
        .map_err(|_| anyhow::anyhow!("handshake URL host is invalid"))?;
    let commands = validate_commands(&handshake.commands)?;
    Ok(ExtensionEntry {
        id: id.to_string(),
        name: name.to_string(),
        upstream,
        token: handshake.token.clone(),
        capability: random_proxy_capability(),
        capabilities,
        singleton: handshake.singleton,
        running: Arc::new(AtomicBool::new(true)),
        commands,
    })
}

fn validate_commands(commands: &[ExtensionCommand]) -> anyhow::Result<Vec<ExtensionCommand>> {
    if commands.len() > 32 {
        bail!("handshake declares more than 32 commands");
    }
    let mut seen = std::collections::HashSet::new();
    let mut validated = Vec::with_capacity(commands.len());
    for command in commands {
        if !extension_command_id(&command.id) {
            bail!("extension command id is invalid: {}", command.id);
        }
        if !seen.insert(command.id.clone()) {
            bail!("extension command id is duplicated: {}", command.id);
        }
        let title = command.title.trim();
        if title.is_empty() || title.chars().count() > 128 {
            bail!("extension command title must contain 1 to 128 characters");
        }
        if command.keywords.len() > 8 {
            bail!("extension command declares more than 8 keywords");
        }
        let mut keywords = Vec::with_capacity(command.keywords.len());
        for keyword in &command.keywords {
            let keyword = keyword.trim();
            if keyword.is_empty() || keyword.chars().count() > 64 {
                bail!("extension command keyword must contain 1 to 64 characters");
            }
            keywords.push(keyword.to_string());
        }
        validated.push(ExtensionCommand {
            id: command.id.clone(),
            title: title.to_string(),
            keywords,
        });
    }
    Ok(validated)
}

fn extension_command_id(id: &str) -> bool {
    let mut bytes = id.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    (first.is_ascii_lowercase() || first.is_ascii_digit())
        && id.len() <= 64
        && bytes.all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
}

fn random_proxy_capability() -> String {
    let mut bytes = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut bytes);
    let mut capability = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(&mut capability, "{byte:02x}").expect("writing to a String cannot fail");
    }
    capability
}

async fn supervise_extension(started: StartedExtension, mut shutdown_rx: watch::Receiver<bool>) {
    let StartedExtension {
        entry,
        mut child,
        stdout,
        process_group,
    } = started;
    let id = entry.id;
    let mut stdout = stdout;
    let mut drain = tokio::spawn(async move {
        let _ = tokio::io::copy(&mut stdout, &mut tokio::io::sink()).await;
    });

    tokio::select! {
        status = child.wait() => {
            entry.running.store(false, Ordering::Relaxed);
            cleanup_process_group(process_group);
            match status {
                Ok(status) => tracing::warn!(extension_id = %id, %status, "extension exited; restart chan to relaunch it"),
                Err(error) => tracing::warn!(extension_id = %id, %error, "extension wait failed"),
            }
        }
        _ = shutdown_rx.changed() => {
            terminate_child(&mut child, process_group).await;
            entry.running.store(false, Ordering::Relaxed);
        }
    }

    if timeout(Duration::from_millis(250), &mut drain)
        .await
        .is_err()
    {
        drain.abort();
        let _ = drain.await;
    }
}

#[cfg(unix)]
fn process_group_for_child(child: &Child) -> Option<ExtensionProcessGroup> {
    child
        .id()
        .and_then(|pid| i32::try_from(pid).ok())
        .and_then(rustix::process::Pid::from_raw)
}

#[cfg(not(unix))]
fn process_group_for_child(_child: &Child) -> Option<ExtensionProcessGroup> {
    None
}

#[cfg(unix)]
fn cleanup_process_group(process_group: Option<ExtensionProcessGroup>) {
    if let Some(process_group) = process_group {
        let _ = rustix::process::kill_process_group(process_group, rustix::process::Signal::KILL);
    }
}

#[cfg(not(unix))]
fn cleanup_process_group(_process_group: Option<ExtensionProcessGroup>) {}

/// Stop the child and its process group, and return the child's exit status
/// when the wait for it succeeds.
#[cfg(unix)]
async fn terminate_child(
    child: &mut Child,
    process_group: Option<ExtensionProcessGroup>,
) -> Option<ExitStatus> {
    if let Some(process_group) = process_group {
        let _ = rustix::process::kill_process_group(process_group, rustix::process::Signal::TERM);
    } else {
        let _ = child.start_kill();
    }
    match timeout(CHILD_SHUTDOWN_GRACE, child.wait()).await {
        Ok(status) => {
            cleanup_process_group(process_group);
            status.ok()
        }
        Err(_) => {
            if let Some(process_group) = process_group {
                let _ = rustix::process::kill_process_group(
                    process_group,
                    rustix::process::Signal::KILL,
                );
            }
            let _ = child.start_kill();
            child.wait().await.ok()
        }
    }
}

/// Stop the child and return its exit status when the wait for it succeeds.
#[cfg(not(unix))]
async fn terminate_child(
    child: &mut Child,
    _process_group: Option<ExtensionProcessGroup>,
) -> Option<ExitStatus> {
    let _ = child.kill().await;
    child.wait().await.ok()
}

pub(crate) fn empty_catalog() -> Arc<ExtensionCatalog> {
    ExtensionCatalog::empty()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    fn appimage_parent(user_ld: &str) -> Vec<(OsString, OsString)> {
        // The AppRun path blocks are the terminal environment fixture's.
        let mount = "/tmp/.mount_Chan";
        let block = |entries: &[&str], user: &str| {
            let entries: Vec<_> = entries
                .iter()
                .map(|entry| format!("{mount}/{entry}"))
                .collect();
            format!("{}:{user}", entries.join(":"))
        };
        [
            ("APPDIR", mount.to_string()),
            ("APPIMAGE", "/home/u/Applications/Chan.AppImage".into()),
            ("ARGV0", "chan".into()),
            ("OWD", "/home/u".into()),
            (
                "PATH",
                block(
                    &["usr/bin/", "usr/sbin/", "usr/games/", "bin/", "sbin/"],
                    "/usr/local/bin:/usr/bin",
                ),
            ),
            (
                "LD_LIBRARY_PATH",
                block(
                    &[
                        "usr/lib/",
                        "usr/lib/i386-linux-gnu/",
                        "usr/lib/x86_64-linux-gnu/",
                        "usr/lib32/",
                        "usr/lib64/",
                        "lib/",
                        "lib/i386-linux-gnu/",
                        "lib/x86_64-linux-gnu/",
                        "lib32/",
                        "lib64/",
                    ],
                    user_ld,
                ),
            ),
            ("PYTHONHOME", format!("{mount}/usr")),
            ("GIO_MODULE_DIR", format!("{mount}//usr/lib/gio/modules")),
            ("GTK_THEME", "Adwaita:light".into()),
            ("GDK_BACKEND", "x11".into()),
            ("CHAN_LINUX_SYSTEM_GUI_REEXEC_PID", "1234".into()),
            ("CHAN_LINUX_SYSTEM_GUI_APPLIED", "1".into()),
            ("CHAN_LINUX_CLI_REEXEC_PID", "1234".into()),
        ]
        .into_iter()
        .map(|(key, value)| (key.into(), value.into()))
        .collect()
    }

    #[cfg(unix)]
    #[test]
    fn extension_commands_receive_the_terminal_environment() {
        use std::ffi::OsStr;
        for (user_ld, ld) in [
            ("", None),
            (":/opt/user/lib", Some(OsStr::new(":/opt/user/lib"))),
        ] {
            let command = extension_command(
                "python3",
                &["extension.py".into(), "space value".into()],
                Path::new("/home/u/extensions/example.toml"),
                appimage_parent(user_ld),
            );
            assert_eq!(command.as_std().get_program(), "python3");
            assert_eq!(
                command.as_std().get_args().collect::<Vec<_>>(),
                ["extension.py", "space value"]
            );
            assert_eq!(
                command.as_std().get_current_dir(),
                Some(Path::new("/home/u/extensions"))
            );
            let env: std::collections::BTreeMap<_, _> = command.as_std().get_envs().collect();
            assert_eq!(
                env.get(OsStr::new("PATH")),
                Some(&Some(OsStr::new("/usr/local/bin:/usr/bin")))
            );
            assert_eq!(env.get(OsStr::new("LD_LIBRARY_PATH")), Some(&ld));
            for removed in [
                "APPDIR",
                "APPIMAGE",
                "ARGV0",
                "OWD",
                "PYTHONHOME",
                "GIO_MODULE_DIR",
                "GTK_THEME",
                "GDK_BACKEND",
                "CHAN_LINUX_SYSTEM_GUI_REEXEC_PID",
                "CHAN_LINUX_SYSTEM_GUI_APPLIED",
                "CHAN_LINUX_CLI_REEXEC_PID",
            ] {
                assert_eq!(env.get(OsStr::new(removed)), Some(&None), "{removed}");
            }
        }
        for missing in ["APPDIR", "APPIMAGE"] {
            let parent = appimage_parent("")
                .into_iter()
                .filter(|(key, _)| key != missing);
            assert_eq!(
                extension_command("python3", &[], Path::new("example.toml"), parent)
                    .as_std()
                    .get_envs()
                    .count(),
                0,
                "{missing}"
            );
        }
    }

    #[test]
    fn extension_spawn_uses_the_prepared_command() {
        let source = include_str!("extensions.rs");
        let body = source
            .split_once("async fn start_extension(")
            .expect("extension starter")
            .1
            .split_once("let mut child =")
            .expect("spawn")
            .0;
        assert!(
            body.contains("extension_command(&command, &args, &config_path, std::env::vars_os())")
        );
        let constructor = source
            .split_once("fn extension_command(")
            .unwrap()
            .1
            .split_once("\n}\n")
            .unwrap()
            .0;
        assert!(constructor.contains("chan_library::background_command(program)"));
        assert!(!constructor.contains("Command::new("));
        assert!(!constructor.contains(".creation_flags("));
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_shares_one_grace_across_stuck_supervisors() {
        let supervisors: Vec<_> = (0..8)
            .map(|_| tokio::spawn(std::future::pending::<()>()))
            .collect();
        let aborts: Vec<_> = supervisors.iter().map(JoinHandle::abort_handle).collect();
        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
        let runtime = ExtensionRuntime {
            catalog: ExtensionCatalog::empty(),
            shutdown_tx,
            supervisors: Mutex::new(supervisors),
        };
        let started = tokio::time::Instant::now();
        runtime.shutdown().await;
        let elapsed = started.elapsed();
        assert!(*shutdown_rx.borrow_and_update());
        tokio::task::yield_now().await;
        assert!(aborts.iter().all(tokio::task::AbortHandle::is_finished));
        assert_eq!(elapsed, SUPERVISOR_SHUTDOWN_GRACE);
        runtime.shutdown().await;
        assert_eq!(
            started.elapsed(),
            elapsed,
            "a second shutdown must not wait"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_reaps_cooperative_supervisors_before_the_deadline() {
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let supervisors = [1, 2]
            .into_iter()
            .map(|seconds| {
                let mut shutdown_rx = shutdown_rx.clone();
                tokio::spawn(async move {
                    shutdown_rx.changed().await.unwrap();
                    tokio::time::sleep(Duration::from_secs(seconds)).await;
                })
            })
            .collect();
        let runtime = ExtensionRuntime {
            catalog: ExtensionCatalog::empty(),
            shutdown_tx,
            supervisors: Mutex::new(supervisors),
        };
        let started = tokio::time::Instant::now();
        runtime.shutdown().await;
        assert_eq!(started.elapsed(), Duration::from_secs(2));
    }

    /// Collects one line per event on the calling thread, `LEVEL name=value`
    /// per field, so a test can read the warning an operator would find in
    /// the journal. chan-server has plain `tracing` only, and a subscriber
    /// crate would be a new dependency edge for one assertion.
    #[cfg(unix)]
    struct CapturedLogs(Arc<Mutex<Vec<String>>>);

    #[cfg(unix)]
    impl tracing::Subscriber for CapturedLogs {
        fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
            true
        }
        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }
        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
        fn event(&self, event: &tracing::Event<'_>) {
            struct Line(String);
            impl tracing::field::Visit for Line {
                fn record_debug(
                    &mut self,
                    field: &tracing::field::Field,
                    value: &dyn std::fmt::Debug,
                ) {
                    use std::fmt::Write as _;
                    let _ = write!(self.0, " {}={value:?}", field.name());
                }
            }
            let mut line = Line(event.metadata().level().to_string());
            event.record(&mut line);
            self.0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(line.0);
        }
        fn enter(&self, _: &tracing::span::Id) {}
        fn exit(&self, _: &tracing::span::Id) {}
    }

    /// Install [`CapturedLogs`] for the current thread until the guard drops.
    /// A current-thread tokio test runs every future it awaits on this
    /// thread, so the runtime's own warnings land here too.
    ///
    /// Only [`report_extension_runtime`] calls it, in a process running one
    /// test. tracing caches each callsite's interest process-wide, and a test
    /// on another thread that reaches the same warning first, with no
    /// subscriber of its own, can store "never" for it after this subscriber
    /// registers; the capture then misses the warning. It did in 10 of 60
    /// parallel runs of these tests.
    #[cfg(unix)]
    fn capture_logs() -> (Arc<Mutex<Vec<String>>>, tracing::subscriber::DefaultGuard) {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let guard = tracing::subscriber::set_default(CapturedLogs(Arc::clone(&lines)));
        (lines, guard)
    }

    /// Set, to an extensions directory, in the re-run of one test that plays
    /// chan: the re-run starts the extension runtime over that directory and
    /// reports instead of running the test's own half.
    #[cfg(unix)]
    const EXTENSION_RUNTIME_CHILD: &str = "CHAN_TEST_EXTENSION_RUNTIME_CHILD";

    /// The re-run's half: start the runtime over `extensions` under a
    /// capture, stop it, and print the catalog ids and every captured line
    /// for [`start_in_child_process`] to read.
    #[cfg(unix)]
    async fn report_extension_runtime(extensions: &Path) {
        let (logs, guard) = capture_logs();
        let runtime = ExtensionRuntime::start_in(extensions).await;
        let mut ids: Vec<_> = runtime
            .catalog
            .views()
            .into_iter()
            .map(|view| view.id)
            .collect();
        ids.sort();
        runtime.shutdown().await;
        drop(guard);
        println!();
        println!("CATALOG={}", ids.join(","));
        for line in logs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
        {
            println!("LOG={}", line.replace('\n', " "));
        }
    }

    /// Re-run `test` alone as the chan process over `extensions` and return
    /// the catalog ids and every log line it reports. With `path`, the
    /// re-run's whole environment is that `PATH`, the way a systemd service
    /// starts; without it, the re-run inherits this process's environment.
    #[cfg(unix)]
    async fn start_in_child_process(
        test: &str,
        extensions: &Path,
        path: Option<&str>,
    ) -> (Vec<String>, Vec<String>) {
        let caller = std::thread::current()
            .name()
            .expect("libtest caller name")
            .to_owned();
        let mut command =
            tokio::process::Command::new(std::env::current_exe().expect("test binary"));
        command.args([
            "--exact",
            test,
            "--nocapture",
            "--test-threads=2",
            "--color=never",
        ]);
        if let Some(path) = path {
            command.env_clear().env("PATH", path);
        }
        let output = tokio::time::timeout(
            Duration::from_secs(60),
            command
                .env(EXTENSION_RUNTIME_CHILD, extensions)
                .kill_on_drop(true)
                .output(),
        )
        .await
        .expect("extension runtime child timed out")
        .expect("spawn the extension runtime child");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success(),
            "extension runtime child failed:\n{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            stdout.contains("test result: ok. 1 passed;"),
            "extension runtime child did not run one test:\n{stdout}"
        );
        let passed = format!("test {caller} ... ok");
        assert!(
            stdout.lines().any(|line| line == passed),
            "extension runtime child did not run its caller: {caller}\n{stdout}"
        );
        let catalog = stdout
            .lines()
            .find_map(|line| line.strip_prefix("CATALOG="))
            .expect("the child reports its catalog")
            .split(',')
            .filter(|id| !id.is_empty())
            .map(str::to_string)
            .collect();
        let logs = stdout
            .lines()
            .filter_map(|line| line.strip_prefix("LOG="))
            .map(str::to_string)
            .collect();
        (catalog, logs)
    }

    #[test]
    fn discovery_is_sorted_and_ignores_invalid_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            dir.path().join("z-last.toml"),
            "name = \"Last\"\ncommand = \"last\"\n",
        )
        .expect("write valid config");
        std::fs::write(
            dir.path().join("a-first.toml"),
            "name = \"First\"\ncommand = \"first\"\nargs = [\"one\"]\ncapabilities = [\"session-context\"]\n",
        )
        .expect("write valid config");
        std::fs::write(
            dir.path().join("Bad.toml"),
            "name = \"Bad id\"\ncommand = \"bad\"\n",
        )
        .expect("write invalid-id config");
        std::fs::write(
            dir.path().join("unknown.toml"),
            "name = \"Unknown field\"\ncommand = \"bad\"\nextra = true\n",
        )
        .expect("write unknown-field config");
        std::fs::write(
            dir.path().join("unknown-capability.toml"),
            "name = \"Unknown capability\"\ncommand = \"bad\"\ncapabilities = [\"workspace-files\"]\n",
        )
        .expect("write unknown-capability config");
        std::fs::write(dir.path().join("ignored.txt"), "not TOML").expect("write ignored file");

        let declarations = load_declarations(dir.path());
        let ids: Vec<_> = declarations.iter().map(|entry| entry.id.as_str()).collect();
        assert_eq!(ids, ["a-first", "z-last"]);
        assert_eq!(declarations[0].args, ["one"]);
        assert_eq!(
            declarations[0].capabilities,
            [ExtensionCapability::SessionContext]
        );
    }

    #[test]
    fn extension_ids_are_lowercase_filename_slugs() {
        assert_eq!(
            extension_id(Path::new("/tmp/echo-test.toml")).as_deref(),
            Some("echo-test")
        );
        assert_eq!(
            extension_id(Path::new("/tmp/a_2.toml")).as_deref(),
            Some("a_2")
        );
        assert_eq!(extension_id(Path::new("/tmp/Echo.toml")), None);
        assert_eq!(extension_id(Path::new("/tmp/-echo.toml")), None);
    }

    #[test]
    fn handshake_builds_a_capability_path_and_keeps_upstream_auth_private() {
        let entry = extension_entry(
            "echo",
            "Echo",
            vec![ExtensionCapability::Presentation],
            &ExtensionHandshake {
                url: "http://127.0.0.1:4567/echo?mode=test#app".to_string(),
                token: "a token/+".to_string(),
                singleton: true,
                commands: vec![ExtensionCommand {
                    id: "say-hello".to_string(),
                    title: "Say hello".to_string(),
                    keywords: vec!["greet".to_string()],
                }],
            },
        )
        .expect("valid handshake");
        let view = entry.view();
        // The only thing between the id segment and the upstream path is the
        // random 64-hex capability, so the upstream authority (host, port)
        // cannot appear in the browser-visible path. A substring check on the
        // port would race the random capability itself containing the digits.
        let capability = view
            .entry_path
            .strip_prefix(&format!("{EXTENSION_PROXY_PREFIX}/echo/"))
            .and_then(|rest| rest.strip_suffix("/echo?mode=test#app"))
            .expect("entry path is prefix/id/capability/upstream-path");
        assert_eq!(capability.len(), 64);
        assert!(capability
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)));
        assert!(!view.entry_path.contains("a%20token"));
        assert_eq!(view.capabilities, [ExtensionCapability::Presentation]);
        assert!(view.singleton);
        assert_eq!(view.commands[0].id, "say-hello");

        let upstream = entry.upstream_url("/echo", Some("mode=test"));
        assert_eq!(upstream.host_str(), Some("127.0.0.1"));
        assert!(upstream
            .query_pairs()
            .any(|(key, value)| key == "t" && value == "a token/+"));
    }

    #[test]
    fn handshake_refuses_nonlocal_or_ambiguous_auth_urls() {
        for url in [
            "https://127.0.0.1:4567/",
            "http://example.com:4567/",
            "http://[::1]:4567/",
            "http://127.0.0.1:4567/?t=already",
            "http://127.0.0.1:4567/?%74=encoded",
            "http://127.0.0.1:0/",
        ] {
            assert!(
                extension_entry(
                    "echo",
                    "Echo",
                    Vec::new(),
                    &ExtensionHandshake {
                        url: url.to_string(),
                        token: "secret".to_string(),
                        singleton: false,
                        commands: Vec::new(),
                    }
                )
                .is_err(),
                "accepted {url}"
            );
        }
        for token in ["", "   "] {
            assert!(extension_entry(
                "echo",
                "Echo",
                Vec::new(),
                &ExtensionHandshake {
                    url: "http://127.0.0.1:4567/".to_string(),
                    token: token.to_string(),
                    singleton: false,
                    commands: Vec::new(),
                }
            )
            .is_err());
        }
    }

    #[tokio::test]
    async fn handshake_line_is_bounded_and_marker_delimited() {
        let input = format!(
            "extension booting\nnoise {EXTENSION_HANDSHAKE_MARKER}{{\"url\":\"http://localhost:9/\",\"token\":\"x\"}}\n"
        );
        let mut input = BufReader::new(input.as_bytes());
        let handshake = read_handshake(&mut input).await.expect("handshake");
        assert_eq!(handshake.url, "http://localhost:9/");
        assert_eq!(handshake.token, "x");
        assert!(!handshake.singleton);
        assert!(handshake.commands.is_empty());

        let oversized = vec![b'x'; HANDSHAKE_LINE_LIMIT_BYTES + 1];
        let mut oversized = BufReader::new(oversized.as_slice());
        assert!(read_handshake(&mut oversized).await.is_err());
    }

    #[test]
    fn command_manifest_is_bounded_and_slugged() {
        let valid = ExtensionCommand {
            id: "play-solo".to_string(),
            title: " Play Solo ".to_string(),
            keywords: vec![" doom ".to_string()],
        };
        assert_eq!(validate_commands(&[valid]).unwrap()[0].title, "Play Solo");

        for id in ["Play", "-play", "play_solo", "play.solo", ""] {
            let command = ExtensionCommand {
                id: id.to_string(),
                title: "Play".to_string(),
                keywords: Vec::new(),
            };
            assert!(validate_commands(&[command]).is_err(), "accepted {id:?}");
        }
        let duplicate = ExtensionCommand {
            id: "play".to_string(),
            title: "Play".to_string(),
            keywords: Vec::new(),
        };
        assert!(validate_commands(&[duplicate.clone(), duplicate]).is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn catalog_reports_each_process_exit_and_shutdown() {
        let dir = tempfile::tempdir().expect("tempdir");
        for (id, after_handshake) in [("exits", "exit 0"), ("stays", "exec sleep 60")] {
            std::fs::write(
                dir.path().join(format!("{id}.toml")),
                format!("name = \"{id}\"\ncommand = \"/bin/sh\"\nargs = [\"{id}.sh\"]\n"),
            )
            .expect("write config");
            std::fs::write(
                dir.path().join(format!("{id}.sh")),
                format!(
                    "printf '%s\\n' '{}'\n{after_handshake}\n",
                    r#"CHAN_EXTENSION_V1={"url":"http://127.0.0.1:9/","token":"test"}"#,
                ),
            )
            .expect("write extension script");
        }

        let runtime = ExtensionRuntime::start_in(dir.path()).await;
        let catalog = runtime.catalog();
        let exited = catalog
            .views()
            .iter()
            .position(|view| view.id == "exits")
            .expect("exiting extension is in the catalog");
        let observed = timeout(Duration::from_secs(5), async {
            loop {
                if runtime.supervisors.lock().unwrap()[exited].is_finished() {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await;
        let before_shutdown = serde_json::to_value(catalog.views()).expect("catalog JSON");
        runtime.shutdown().await;
        let after_shutdown = serde_json::to_value(catalog.views()).expect("catalog JSON");

        assert!(observed.is_ok(), "supervisor did not observe the exit");
        assert_eq!(before_shutdown.as_array().unwrap().len(), 2);
        for view in before_shutdown.as_array().unwrap() {
            assert_eq!(
                view["running"],
                view["id"] == "stays",
                "the catalog must report each supervisor's process state: {view}"
            );
        }
        for view in after_shutdown.as_array().unwrap() {
            assert_eq!(
                view["running"], false,
                "shutdown must clear the catalog's process state: {view}"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn runtime_starts_and_reaps_a_declared_process() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            dir.path().join("echo.toml"),
            "name = \"Echo\"\ncommand = \"/bin/sh\"\nargs = [\"extension.sh\"]\n",
        )
        .expect("write config");
        std::fs::write(
            dir.path().join("extension.sh"),
            format!(
                "printf '%s' \"$$\" > extension.pid\nprintf '%s\\n' '{}'\nwhile :; do sleep 60; done\n",
                r#"CHAN_EXTENSION_V1={"url":"http://127.0.0.1:9/","token":"test"}"#,
            ),
        )
        .expect("write extension script");

        let runtime = ExtensionRuntime::start_in(dir.path()).await;
        assert_eq!(runtime.catalog.views().len(), 1);
        assert_eq!(runtime.catalog.views()[0].id, "echo");
        let raw_pid = std::fs::read_to_string(dir.path().join("extension.pid"))
            .expect("extension pid")
            .parse::<i32>()
            .expect("numeric extension pid");
        let pid = rustix::process::Pid::from_raw(raw_pid).expect("positive extension pid");
        assert!(rustix::process::test_kill_process(pid).is_ok());

        runtime.shutdown().await;
        let gone = tokio::time::timeout(Duration::from_secs(1), async {
            while rustix::process::test_kill_process(pid).is_ok() {
                tokio::task::yield_now().await;
            }
        })
        .await;
        assert!(gone.is_ok(), "extension process survived runtime shutdown");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn invalid_handshake_reaps_the_declared_process_group() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            dir.path().join("bad.toml"),
            "name = \"Bad\"\ncommand = \"/bin/sh\"\nargs = [\"extension.sh\"]\n",
        )
        .expect("write config");
        std::fs::write(
            dir.path().join("extension.sh"),
            format!(
                "sleep 60 &\nprintf '%s' \"$!\" > descendant.pid\nprintf '%s\\n' '{}'\nwait\n",
                r#"CHAN_EXTENSION_V1={"url":"https://example.com/","token":"test"}"#,
            ),
        )
        .expect("write extension script");

        let runtime = ExtensionRuntime::start_in(dir.path()).await;
        assert!(runtime.catalog.views().is_empty());
        let raw_pid = std::fs::read_to_string(dir.path().join("descendant.pid"))
            .expect("descendant pid")
            .parse::<i32>()
            .expect("numeric descendant pid");
        let pid = rustix::process::Pid::from_raw(raw_pid).expect("positive descendant pid");
        let gone = tokio::time::timeout(Duration::from_secs(1), async {
            while rustix::process::test_kill_process(pid).is_ok() {
                tokio::task::yield_now().await;
            }
        })
        .await;
        assert!(gone.is_ok(), "invalid extension left a descendant running");

        runtime.shutdown().await;
    }

    /// The failure a service-started devserver produces: the extension runs a
    /// helper its PATH cannot resolve and exits before the handshake. The one
    /// warning chan logs has to say so, or the operator is left with "reading
    /// handshake" and nothing else.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_closed_stdout_is_logged_with_its_cause_and_exit_status() {
        if let Some(extensions) = std::env::var_os(EXTENSION_RUNTIME_CHILD) {
            report_extension_runtime(Path::new(&extensions)).await;
            return;
        }
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            dir.path().join("helperless.toml"),
            "name = \"Helperless\"\ncommand = \"/bin/sh\"\nargs = [\"extension.sh\"]\n",
        )
        .expect("write config");
        std::fs::write(
            dir.path().join("extension.sh"),
            "printf 'booting\\n'\nexec chan-extension-helper-that-is-not-installed\n",
        )
        .expect("write extension script");

        let (catalog, logs) = start_in_child_process(
            "extensions::tests::a_closed_stdout_is_logged_with_its_cause_and_exit_status",
            dir.path(),
            None,
        )
        .await;
        assert!(catalog.is_empty(), "nothing starts: {catalog:?}");
        let ignored = logs
            .iter()
            .find(|line| line.contains("extension ignored"))
            .unwrap_or_else(|| panic!("no ignored-extension warning in {logs:?}"));
        assert!(
            ignored.contains("extension stdout closed before the handshake marker"),
            "the warning must name why the handshake failed: {ignored}"
        );
        // sh exits 127 for a command it cannot find, which is the quickest
        // pointer at PATH an operator gets from one log line.
        assert!(
            ignored.contains(&format!(
                "reading handshake (child {}): ",
                command_not_found_status()
            )),
            "the warning must carry the child's exit status: {ignored}"
        );
    }

    /// The exit status a shell gives a command it cannot find, 127. chan's
    /// own text is the `(child ...)` around it in the warning; how the status
    /// itself reads is the platform's.
    #[cfg(unix)]
    fn command_not_found_status() -> std::process::ExitStatus {
        std::os::unix::process::ExitStatusExt::from_raw(127 << 8)
    }

    /// A `PATH` of the standard system directories and none of the user's
    /// own, which is the shape a systemd user manager gives its services when
    /// no `environment.d` file or session import has extended its default:
    /// what a devserver started by a unit without a `PATH` line runs with.
    /// The test depends on that shape, not on the exact list any one systemd
    /// build compiles in.
    #[cfg(unix)]
    const SERVICE_DEFAULT_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin";

    #[cfg(unix)]
    fn write_executable(path: &Path, script: &str) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(path, script).expect("write executable");
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
            .expect("make executable");
    }

    /// An extension is spawned without a shell, so it inherits the serving
    /// process's `PATH` off an AppImage, and nothing reads a shell profile: a bare
    /// `command` and every helper the extension runs by name resolve through
    /// that `PATH` alone. Under a systemd service that is the unit's `PATH`
    /// line when it has one, and the user manager's default when it has none. The
    /// chan process here is a re-run of this test whose environment holds
    /// nothing but `PATH`, which is the case a service produces, covered
    /// without one.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_service_environment_is_what_an_extension_resolves_through() {
        const SERVICE_ENVIRONMENT_TEST: &str =
            "extensions::tests::a_service_environment_is_what_an_extension_resolves_through";
        if let Some(extensions) = std::env::var_os(EXTENSION_RUNTIME_CHILD) {
            report_extension_runtime(Path::new(&extensions)).await;
            return;
        }

        let root = tempfile::tempdir().expect("tempdir");
        // The user's own bin directory, which a login shell puts on PATH and
        // the user manager's default does not.
        let user_bin = root.path().join("bin");
        std::fs::create_dir(&user_bin).expect("user bin");
        let handshake = format!(
            "#!/bin/sh\nprintf '%s\\n' '{}'\n",
            r#"CHAN_EXTENSION_V1={"url":"http://127.0.0.1:9/","token":"test"}"#,
        );
        write_executable(&user_bin.join("chan-test-bare-extension"), &handshake);
        write_executable(&user_bin.join("chan-test-extension-helper"), &handshake);

        let extensions = root.path().join("extensions");
        std::fs::create_dir(&extensions).expect("extensions dir");
        std::fs::write(
            extensions.join("bare.toml"),
            "name = \"Bare\"\ncommand = \"chan-test-bare-extension\"\n",
        )
        .expect("write bare config");
        std::fs::write(
            extensions.join("helper.toml"),
            "name = \"Helper\"\ncommand = \"/bin/sh\"\nargs = [\"extension.sh\"]\n",
        )
        .expect("write helper config");
        std::fs::write(
            extensions.join("extension.sh"),
            "printf '%s\\n' \"$PATH\" > seen-path\nexec chan-test-extension-helper\n",
        )
        .expect("write helper extension script");
        let seen_path = || {
            std::fs::read_to_string(extensions.join("seen-path"))
                .expect("the extension recorded its PATH")
                .trim_end()
                .to_string()
        };

        // A unit without a PATH line: neither the bare command nor the
        // helper resolves, and each failure names itself.
        let (catalog, logs) = start_in_child_process(
            SERVICE_ENVIRONMENT_TEST,
            &extensions,
            Some(SERVICE_DEFAULT_PATH),
        )
        .await;
        assert!(catalog.is_empty(), "nothing resolves: {catalog:?}");
        assert_eq!(
            seen_path(),
            SERVICE_DEFAULT_PATH,
            "the extension inherits the service's PATH verbatim"
        );
        // chan's own text around the platform's error for a program that no
        // PATH entry holds.
        let not_found = std::process::Command::new("chan-test-bare-extension")
            .env("PATH", SERVICE_DEFAULT_PATH)
            .spawn()
            .expect_err("no directory on the default PATH holds the bare extension");
        let bare = format!("spawning chan-test-bare-extension: {not_found}");
        assert!(
            logs.iter()
                .any(|line| line.contains("extension bare from") && line.contains(&bare)),
            "a bare command outside PATH must say it was not found: {logs:#?}"
        );
        let helper = format!(
            "reading handshake (child {}): extension stdout closed before the handshake marker",
            command_not_found_status()
        );
        assert!(
            logs.iter()
                .any(|line| line.contains("extension helper from") && line.contains(&helper)),
            "a helper outside PATH must say the extension exited 127 before its handshake: \
             {logs:#?}"
        );

        // The unit chan renders from a login shell: the user's bin directory
        // is on the recorded PATH, and both resolve through it.
        let installed = format!("{}:{SERVICE_DEFAULT_PATH}", user_bin.display());
        let (catalog, logs) =
            start_in_child_process(SERVICE_ENVIRONMENT_TEST, &extensions, Some(&installed)).await;
        assert_eq!(catalog, ["bare", "helper"], "{logs:#?}");
        assert_eq!(
            seen_path(),
            installed,
            "the extension inherits the service's PATH verbatim"
        );
    }
}

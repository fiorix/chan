// Filesystem helpers for the workspace:
//   - atomic_write: tmpfile + fsync + rename. Used everywhere that
//     touches a file on behalf of the user. We never want a half-
//     written note.
//   - resolve_safe / resolve_safe_strict: normalize a request path
//     and reject anything that escapes the workspace root via `..` or
//     a symlink pointing outside.
//   - ensure_regular_file: lstat-based gate that rejects symlinks,
//     FIFOs, sockets, char/block devices, and directories before
//     we open a path for read or write. Without it, opening a FIFO
//     blocks waiting for a writer; opening /dev/zero never returns;
//     opening through a symlink can escape the workspace sandbox.
//   - is_editable_text: extension whitelist gate.
//   - walk_workspace / list_tree: recursive listing scoped to the workspace,
//     skipping `.git/`, `.chan/` and atomic-write temporaries at any
//     depth and dropping non-regular non-dir entries (symlinks, devices,
//     sockets) so the UI tree and the indexer never see them.
//
// Symlink policy: we never traverse a symlink that points outside
// the workspace's canonical root. Symlinks that resolve back inside
// the workspace are also rejected by default for the read/write API
// (final-component check via lstat) so a user's intentional
// `today.md -> 2026-05-06.md` doesn't silently get clobbered by
// atomic_write, and so reads always see real files. A future
// follower-mode could relax this once we've thought through the
// editor UX.

use std::collections::HashMap;
use std::fs::Metadata;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use ignore::gitignore::Gitignore;
use ignore::Match;
use serde::{Deserialize, Serialize};
use walkdir::{DirEntry, WalkDir};

pub use chan_report::rel_path_text;

use crate::error::{ChanError, Result};
use crate::vcs::is_vcs_control_path;
use crate::workspace::WorkspaceGeneration;

#[path = "atomic_write_temp.rs"]
mod atomic_write_temp;
use atomic_write_temp::AtomicWriteStage;
pub(crate) use atomic_write_temp::{move_aside, AtomicWriteDestination, AtomicWriteTemp};

/// Semantic policy applied by `Workspace::write_atomic_stream`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AtomicWriteKind {
    /// Editable UTF-8 content governed by the semantic text budget.
    Text,
    /// Opaque bytes governed by the binary-write budget.
    Bytes,
}

impl AtomicWriteKind {
    fn label(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Bytes => "bytes",
        }
    }
}

/// Chunk sink passed to `Workspace::write_atomic_stream`.
///
/// The sink writes directly to a same-directory temporary file. Callers never
/// receive the temporary path and cannot commit it themselves.
pub trait AtomicWriteSink {
    /// Append one chunk, enforcing the semantic budget before it reaches disk.
    fn write_chunk(&mut self, chunk: &[u8]) -> Result<()>;
    /// Bytes accepted so far.
    fn bytes_written(&self) -> u64;
    /// Maximum bytes this write may commit.
    fn limit(&self) -> u64;
}

/// True for paths inside the workspace-internal `.chan/` dir. chan-workspace
/// never writes there now (per-workspace state lives outside the user's
/// notes tree). The check stays as a defensive filter so a stray
/// `.chan/` from an older install or a third-party tool never
/// surfaces in the file tree or gets indexed.
pub fn is_chan_internal(rel: &str) -> bool {
    rel == ".chan" || rel.starts_with(".chan/")
}

/// True for paths whose class is editable through the UTF-8 text
/// gate (`Workspace::read_text` / `Workspace::write_text`). This is the
/// **editor**'s gate: every kind of textual file users can round-
/// trip through a UTF-8 buffer (markdown-class .md/.txt plus
/// arbitrary source / config text files like .py, .json, .yaml,
/// Makefile, Dockerfile, ...).
///
/// For the **indexer / graph** gate (markdown-class only, the
/// subset chan parses for headings / links / tokens) use
/// `is_indexable_text` instead. A `.py` file is `is_editable_text`
/// but not `is_indexable_text`.
pub fn is_editable_text(rel: &str) -> bool {
    matches!(classify(rel), FileClass::EditableText | FileClass::Text)
}

/// True for paths whose class is markdown-style content the indexer
/// and graph parse (`.md` / `.txt`, i.e. `FileClass::EditableText`).
/// Drives every per-file ingestion path: tantivy index entries,
/// graph nodes, link / token / heading extraction, link-rewrite on
/// rename, reindex-after-restore, etc.
///
/// Distinct from `is_editable_text`, which widens to any text file
/// the editor can edit. Arbitrary source-class text (`FileClass::Text`)
/// is editable but is **not** indexed: false positives like `#include`
/// looking like a `#tag` would pollute the graph, so this predicate stays
/// narrow.
pub fn is_indexable_text(rel: &str) -> bool {
    matches!(classify(rel), FileClass::EditableText)
}

/// True for files that should be parsed for Markdown-only semantic tokens.
///
/// `.txt` remains indexable text for full-text search, headings, and links, but
/// it is not Markdown for tag extraction. Without this narrower gate a plain
/// text note can create `#tag` graph nodes from incidental prose.
pub fn is_markdown_file(rel: &str) -> bool {
    rel.rsplit_once('.')
        .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("md"))
}

/// Coarse content class derived from a path's extension and (for
/// well-known no-extension files) basename. Drives:
///   - which files the editor reads/writes through the UTF-8 gate
///     (`read_text` / `write_text`): any `EditableText` or `Text`.
///   - which files the search index + graph ingest: `EditableText`
///     only (markdown-class .md / .txt). See `is_indexable_text`.
///   - which files the editor previews as media (`Image`, `Pdf`).
///   - everything else falls through to `Other`: still walkable,
///     readable as bytes, renameable / removeable. A caller that can read the
///     file may content-sniff it for the editor; the indexer still excludes it.
///
/// Extension matching is ASCII case-insensitive. Files with an
/// extension we don't recognize fall back to a basename check
/// against well-known textual filenames (Makefile, Dockerfile,
/// LICENSE, .gitignore, ...). The classifier does no I/O; callers that can
/// read the file sniff `Other` content with `looks_like_text`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileClass {
    /// `.md`, `.txt`. Editable through `read_text` / `write_text`,
    /// indexed by tantivy, parsed for graph edges + headings.
    EditableText,
    /// Source / config text the editor can edit but the indexer
    /// does not parse. Covers programming-language extensions
    /// (.py, .rs, .c, .go, ...), config formats (.toml, .yaml,
    /// .json, .ini, ...), shell scripts, web sources, build files,
    /// and well-known no-extension files (Makefile, Dockerfile,
    /// LICENSE, .gitignore, ...).
    Text,
    /// `.png`, `.jpg`, `.jpeg`, `.gif`, `.webp`, `.svg`, `.avif`, `.bmp`.
    /// Read-only via `read` / `write_bytes`; the editor's inspector
    /// pane previews these inline.
    Image,
    /// `.pdf`. Same I/O contract as `Image`; reserved as a separate
    /// class so the editor renders it through a dedicated viewer
    /// (browser PDF.js / inspector preview) rather than as a generic
    /// download.
    Pdf,
    /// Anything else (archives, audio, video, fonts, files with an
    /// unknown extension and no known basename). Walkable, byte-
    /// readable, renameable. Not indexed, not editable as text.
    Other,
}

/// Filesystem-level classification for a workspace-relative path.
///
/// This is the read/inspector-side twin of the write path's
/// `ensure_regular_file` guard: it uses lstat semantics, never opens
/// the path, and keeps symlinks visible as symlinks instead of
/// resolving them into their targets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PathClass {
    pub kind: PathKind,
    pub permission: PathPermission,
    /// `nlink` for regular files on Unix, otherwise 1.
    pub link_count: u64,
    /// Raw `readlink` target for symlinks.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<PathBuf>,
    /// True when a symlink target resolves outside the workspace root.
    #[serde(default, skip_serializing_if = "is_false")]
    pub target_escapes_workspace: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PathKind {
    Directory,
    Symlink,
    RegularFile,
    Fifo,
    Socket,
    BlockDevice,
    CharDevice,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PathPermission {
    ReadWrite,
    ReadOnly,
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// Classify a workspace-relative path without opening it. The path may be
/// the empty string, which classifies the workspace root itself.
pub fn classify_path(root: &Path, rel: &str) -> Result<PathClass> {
    let abs = if rel.is_empty() {
        root.to_path_buf()
    } else {
        let joined = resolve_safe(root, rel)?;
        ensure_parent_inside_root(root, &joined)?;
        joined
    };
    classify_abs(root, &abs)
}

/// Classify an already-resolved absolute path under `root`.
pub fn classify_abs(root: &Path, abs: &Path) -> Result<PathClass> {
    let meta = std::fs::symlink_metadata(abs)?;
    let ft = meta.file_type();
    let kind = path_kind(&ft);
    let permission = if meta.permissions().readonly() {
        PathPermission::ReadOnly
    } else {
        PathPermission::ReadWrite
    };
    let target = if ft.is_symlink() {
        std::fs::read_link(abs).ok()
    } else {
        None
    };
    let target_escapes_workspace = target
        .as_deref()
        .is_some_and(|target| symlink_target_escapes_workspace(root, abs, target));
    Ok(PathClass {
        kind,
        permission,
        link_count: if ft.is_file() && !ft.is_symlink() {
            nlink(&meta)
        } else {
            1
        },
        target,
        target_escapes_workspace,
    })
}

fn path_kind(ft: &std::fs::FileType) -> PathKind {
    if ft.is_dir() {
        return PathKind::Directory;
    }
    if ft.is_symlink() {
        return PathKind::Symlink;
    }
    if ft.is_file() {
        return PathKind::RegularFile;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt;
        if ft.is_fifo() {
            return PathKind::Fifo;
        }
        if ft.is_socket() {
            return PathKind::Socket;
        }
        if ft.is_block_device() {
            return PathKind::BlockDevice;
        }
        if ft.is_char_device() {
            return PathKind::CharDevice;
        }
    }
    PathKind::Other
}

#[cfg(unix)]
fn nlink(meta: &Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    meta.nlink()
}

#[cfg(not(unix))]
fn nlink(_meta: &Metadata) -> u64 {
    1
}

fn ensure_parent_inside_root(root: &Path, abs: &Path) -> Result<()> {
    let Some(parent) = abs.parent() else {
        return Ok(());
    };
    let root_canon = root
        .canonicalize()
        .map_err(|e| ChanError::io_with_context(e, "canonicalize workspace root"))?;
    if parent == root || parent == root_canon {
        return Ok(());
    }
    let parent_canon = parent
        .canonicalize()
        .map_err(|e| ChanError::io_with_context(e, "canonicalize path parent"))?;
    if !parent_canon.starts_with(&root_canon) {
        return Err(ChanError::SymlinkEscape(abs.to_path_buf()));
    }
    Ok(())
}

fn symlink_target_escapes_workspace(root: &Path, link_abs: &Path, target: &Path) -> bool {
    let target_abs = if target.is_absolute() {
        target.to_path_buf()
    } else {
        link_abs.parent().unwrap_or(root).join(target)
    };
    !target_inside_root(root, &target_abs)
}

fn target_inside_root(root: &Path, path: &Path) -> bool {
    let Ok(root_canon) = root.canonicalize() else {
        return false;
    };
    let mut probe = path;
    loop {
        match probe.canonicalize() {
            Ok(canon) => return canon.starts_with(&root_canon),
            // A missing leaf is expected for a dangling symlink target. Walking
            // to its deepest existing ancestor preserves the symlink-aware
            // guarantee. Other failures leave containment unknown and refuse.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => match probe.parent() {
                Some(parent) => probe = parent,
                None => return false,
            },
            Err(_) => return false,
        }
    }
}

/// Classify a relative path by extension first, then by basename
/// (for well-known no-extension files). See `FileClass` for the
/// downstream behaviour each class triggers.
pub fn classify(rel: &str) -> FileClass {
    // Extension path: rsplit_once('.') splits "Cargo.toml" into
    // ("Cargo", "toml"); for ".gitignore" it splits into
    // ("", "gitignore"). Both shapes feed `classify_ext` after
    // ASCII-lowercasing.
    if let Some((_, ext)) = rel.rsplit_once('.') {
        if !ext.is_empty() {
            let lower = ext.to_ascii_lowercase();
            if let Some(c) = classify_ext(&lower) {
                return c;
            }
            // Extension is present but not in the known set. Fall
            // through to the basename check so a file like
            // ".gitignore" still resolves via its full name.
        }
    }
    let basename = rel.rsplit('/').next().unwrap_or(rel);
    if let Some(c) = classify_basename(basename) {
        return c;
    }
    FileClass::Other
}

/// Extension -> FileClass for known suffixes. `ext` must already
/// be ASCII-lowercased. Returns `None` for anything not on the
/// whitelist so `classify` can fall back to the basename check.
fn classify_ext(ext: &str) -> Option<FileClass> {
    let class = match ext {
        // Markdown-class: indexed + graph-parsed.
        "md" | "txt" => FileClass::EditableText,

        // Media + dedicated preview classes.
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "svg" | "avif" | "bmp" => FileClass::Image,
        "pdf" => FileClass::Pdf,

        // Source / config text. Editable, not indexed.
        //
        // The list errs on the side of inclusion for common
        // programming languages and config formats; obscure or
        // ambiguous extensions stay out and either resolve via
        // basename ("Makefile") or fall to `Other` (we'd rather
        // refuse a sketchy ext than risk opening a binary as
        // text). Callers content-sniff unknown files classified as `Other`.
        "rs" | "py" | "pyi" | "pyx" | "c" | "cc" | "cpp" | "cxx" | "h" | "hh" | "hpp" | "hxx"
        | "m" | "mm" | "go" | "java" | "kt" | "kts" | "swift" | "js" | "jsx" | "ts" | "tsx"
        | "mjs" | "cjs" | "rb" | "php" | "pl" | "pm" | "lua" | "r" | "scala" | "sc" | "clj"
        | "cljs" | "cljc" | "ml" | "mli" | "hs" | "lhs" | "erl" | "hrl" | "ex" | "exs" | "dart"
        | "nim" | "zig" | "vue" | "svelte" | "astro" | "elm" | "fs" | "fsi" | "fsx" | "tcl"
        | "awk" | "asm" | "vb" | "sh" | "bash" | "zsh" | "fish" | "ksh" | "csh" | "tcsh"
        | "ps1" | "psm1" | "psd1" | "toml" | "yaml" | "yml" | "json" | "json5" | "jsonl"
        | "ndjson" | "ini" | "cfg" | "conf" | "properties" | "env" | "envrc" | "lock" | "html"
        | "htm" | "css" | "scss" | "sass" | "less" | "xml" | "xhtml" | "xsl" | "xslt" | "rss"
        | "atom" | "csv" | "tsv" | "sql" | "log" | "excalidraw" | "mk" | "mak" | "cmake"
        | "bzl" | "ninja" | "gradle" | "patch" | "diff" | "rst" | "adoc" | "asciidoc" | "org"
        | "tex" | "latex" | "ltx" | "bib" | "gitignore" | "gitattributes" | "editorconfig"
        | "npmrc" | "nvmrc" | "babelrc" | "prettierrc" | "eslintrc" | "eslintignore"
        | "dockerignore" | "cs" | "d" | "edn" | "f" | "f90" | "f95" | "gql" | "graphql" | "jl"
        | "jsonc" | "odin" | "proto" | "s" | "sv" | "v" | "verilog" | "vhd" | "vhdl" => {
            FileClass::Text
        }

        _ => return None,
    };
    Some(class)
}

/// Basename -> FileClass for well-known no-extension or all-caps
/// filenames. Used as the fallback when the extension is missing
/// or unknown; returns `None` so `classify` can settle on
/// `Other` when nothing matches.
fn classify_basename(name: &str) -> Option<FileClass> {
    let class = match name {
        "Makefile" | "GNUmakefile" | "BSDmakefile" | "makefile" => FileClass::Text,
        "Dockerfile" | "Containerfile" => FileClass::Text,
        "Rakefile" | "Gemfile" | "Procfile" | "Justfile" | "Vagrantfile" | "Berksfile"
        | "Brewfile" => FileClass::Text,
        "LICENSE" | "LICENCE" | "COPYING" | "COPYRIGHT" | "NOTICE" | "AUTHORS" | "CONTRIBUTORS"
        | "README" | "TODO" | "NEWS" | "CHANGELOG" | "HISTORY" | "INSTALL" | "MANIFEST" => {
            FileClass::Text
        }
        _ => return None,
    };
    Some(class)
}

/// Leading bytes `Workspace::sniff_is_text` reads and hands to
/// `looks_like_text` for every path `is_editable_text` refuses, so the
/// sniff costs one small read. The verdict covers only this prefix: a
/// NUL or an invalid UTF-8 sequence in it refuses the file, but a
/// binary file whose first 8 KiB are NUL-free valid UTF-8 (a long
/// ASCII header) passes, as does a file whose first NUL or invalid
/// byte comes later. The editor's full text reads decode the whole
/// file and fail on invalid UTF-8 anywhere; a later NUL is valid UTF-8
/// and reads as text.
pub const TEXT_SNIFF_BYTES: usize = 8192;

/// Content sniff for files `classify` settles on `FileClass::Other`:
/// treat the sampled bytes as text when they hold no NUL byte and are
/// valid UTF-8. This is the hand-rolled "magic" the editor and file
/// browser use so extensionless or odd-suffix text files (`.zshrc`,
/// `*.service`, `Kconfig`, a stray `Makefile.inc`) open instead of
/// being refused as binary. Deliberately dependency-free: a NUL byte
/// is the canonical binary marker, and UTF-8 validity rejects Latin-1
/// / UTF-16 / arbitrary byte soup without pulling in libmagic / infer.
///
/// `bytes` is a *prefix* of the file (the first `TEXT_SNIFF_BYTES`),
/// so a multibyte UTF-8 character may be cut mid-sequence at the end
/// of the sample. That single trailing truncation is tolerated; any
/// other invalid sequence, or any NUL anywhere in the sample, fails.
pub fn looks_like_text(bytes: &[u8]) -> bool {
    // NUL is the canonical "this is binary" signal. It is itself
    // valid UTF-8 (U+0000), so the from_utf8 check below would pass
    // it; screen for it explicitly first.
    if bytes.contains(&0) {
        return false;
    }
    match std::str::from_utf8(bytes) {
        Ok(_) => true,
        // `error_len() == None` is "unexpected end of input": a
        // multibyte char straddling the sample boundary. The bytes
        // before it are valid UTF-8, so the file still reads as text.
        // A `Some(_)` error_len is a genuinely invalid byte sequence.
        Err(e) => e.error_len().is_none(),
    }
}

/// Sniff the raster image type of `bytes` by its leading magic bytes,
/// returning the MIME string, or `None` when the header matches no known
/// format. The `cs copy` path uses this to type stdin that arrives with no
/// filename (the extension classifier in `classify` cannot help there).
///
/// Same hand-rolled, dependency-free spirit as `looks_like_text`: a handful
/// of well-known signatures rather than pulling in `infer` / libmagic. Only
/// the formats the clipboard round-trip cares about are listed; SVG is XML
/// text (handled by `looks_like_text`), not sniffed here.
pub fn sniff_image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

/// Caller-supplied list of directory names that the indexing /
/// graph-rebuild walks should not descend into. Matched at any
/// depth by exact basename, case-insensitive. `Library` loads the
/// default noise list (`node_modules`, `target`, `__pycache__`,
/// ...) from the registry config so a user pointing chan at a
/// source tree doesn't burn CPU indexing dependencies.
///
/// What this is NOT:
///   - Glob matching. Basename equality keeps the chan config simple and the walker cheap.
///   - A trash / lock / sandbox gate. `.git` / `.chan` skip is
///     hardcoded in `walk_workspace`; those are invariants, not
///     policy. The filter is purely additive on top.
///   - A read/write/list gate. `Workspace::list_tree` (the editor's
///     file-tree view) stays unfiltered so the user can still
///     open files inside a "noisy" dir on demand. Only the
///     reindex paths consult the filter.
#[derive(Debug, Clone, Default)]
pub struct WalkFilter {
    /// Directory basenames to skip at any depth.
    pub excluded_dir_names: Vec<String>,
}

impl WalkFilter {
    pub fn new<I, S>(names: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            excluded_dir_names: names.into_iter().map(Into::into).collect(),
        }
    }

    /// True when `name` is an excluded directory basename.
    pub fn is_excluded(&self, name: &str) -> bool {
        self.excluded_dir_names
            .iter()
            .any(|n| n.eq_ignore_ascii_case(name))
    }
}

/// Why a workspace-relative path is outside the generated index scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndexScopeExclusion {
    Hard,
    Gitignore,
    Configured,
}

/// Result of applying one immutable workspace scope policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndexScopeDecision {
    Include,
    Exclude(IndexScopeExclusion),
    /// Narrow VCS state needed by watcher consumers to detect checkouts.
    VcsControl,
}

/// One directory-local `.gitignore` matcher cached by this policy generation.
#[derive(Clone, Debug)]
struct RepositoryIgnoreLayer {
    matcher: Gitignore,
    whitelist_prefixes: Vec<PathBuf>,
}

/// Repository `.gitignore` rules, discovered lazily along requested paths.
///
/// Loading only ancestor files keeps `Workspace::open` metadata-only: a policy
/// construction never scans the workspace. Each directory-local matcher is
/// cached after its first use, so all consumers of this policy Arc share the
/// same interpretation until a `.gitignore` event replaces the generation.
#[derive(Debug)]
struct RepositoryIgnores {
    root: PathBuf,
    layers: Mutex<HashMap<PathBuf, RepositoryIgnoreLayer>>,
}

#[derive(Debug, Default)]
struct RepositoryIgnoreDecision {
    matched: Option<IndexScopeDecision>,
    may_reinclude_descendant: bool,
}

impl RepositoryIgnores {
    fn new(root: PathBuf) -> Self {
        Self {
            root,
            layers: Mutex::new(HashMap::new()),
        }
    }

    fn decision(&self, rel: &str, is_dir: bool) -> RepositoryIgnoreDecision {
        let path = self.root.join(rel);
        let mut result = RepositoryIgnoreDecision::default();
        for dir in self.ancestor_dirs(rel) {
            let layer = self.layer(&dir);
            result.may_reinclude_descendant |= layer
                .whitelist_prefixes
                .iter()
                .any(|prefix| paths_overlap(prefix, &path));
            match layer.matcher.matched_path_or_any_parents(&path, is_dir) {
                Match::None => {}
                Match::Ignore(_) => {
                    result.matched =
                        Some(IndexScopeDecision::Exclude(IndexScopeExclusion::Gitignore));
                }
                Match::Whitelist(_) => {
                    result.matched = Some(IndexScopeDecision::Include);
                }
            }
        }
        if is_dir {
            let layer = self.layer(&path);
            result.may_reinclude_descendant |= layer
                .whitelist_prefixes
                .iter()
                .any(|prefix| paths_overlap(prefix, &path));
        }
        result
    }

    /// `.gitignore` files apply to entries below their directory, never the
    /// directory that contains the file itself.
    fn ancestor_dirs(&self, rel: &str) -> Vec<PathBuf> {
        let mut dirs = vec![self.root.clone()];
        let mut current = self.root.clone();
        let Some(parent) = Path::new(rel).parent() else {
            return dirs;
        };
        for component in parent.components() {
            let Component::Normal(component) = component else {
                continue;
            };
            current.push(component);
            dirs.push(current.clone());
        }
        dirs
    }

    fn layer(&self, dir: &Path) -> RepositoryIgnoreLayer {
        let mut layers = self.layers.lock().unwrap();
        if let Some(layer) = layers.get(dir) {
            return layer.clone();
        }
        let path = dir.join(".gitignore");
        let (matcher, error) = Gitignore::new(&path);
        if let Some(error) = error {
            tracing::warn!(%error, path = %path.display(), "failed to load repository gitignore");
        }
        let layer = RepositoryIgnoreLayer {
            whitelist_prefixes: gitignore_whitelist_prefixes(&path),
            matcher,
        };
        layers.insert(dir.to_path_buf(), layer.clone());
        layer
    }
}

fn paths_overlap(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

/// Return the fixed path prefix of each negation. Extraction stops at the first
/// component with an unescaped wildcard or unterminated escape. A pattern with
/// no literal prefix applies anywhere below its `.gitignore` directory.
fn gitignore_whitelist_prefixes(path: &Path) -> Vec<PathBuf> {
    let Some(base) = path.parent() else {
        return Vec::new();
    };
    let Ok(contents) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    contents
        .lines()
        .filter_map(|line| gitignore_whitelist_prefix(base, line))
        .collect()
}

fn gitignore_whitelist_prefix(base: &Path, line: &str) -> Option<PathBuf> {
    let line = line.trim_end();
    let pattern = line.strip_prefix('!')?;
    if pattern.is_empty() {
        return None;
    }
    let (anchored, pattern) = pattern
        .strip_prefix('/')
        .map_or((false, pattern), |pattern| (true, pattern));
    let pattern = pattern.trim_end_matches('/');
    if !anchored && !pattern.contains('/') {
        return Some(base.to_path_buf());
    }
    let mut prefix = base.to_path_buf();
    for component in pattern.split('/') {
        if component.is_empty() {
            continue;
        }
        let mut literal = String::new();
        let mut escaped = false;
        let mut wildcard = false;
        for ch in component.chars() {
            if escaped {
                literal.push(ch);
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if matches!(ch, '*' | '?' | '[') {
                wildcard = true;
                break;
            } else {
                literal.push(ch);
            }
        }
        if wildcard || escaped || literal.is_empty() {
            break;
        }
        if matches!(literal.as_str(), "." | "..") {
            break;
        }
        prefix.push(literal);
    }
    Some(prefix)
}

/// One generated scope shared by index, graph, report, reconcile, and watch.
#[derive(Debug)]
pub struct IndexScopePolicy {
    root: PathBuf,
    generation: WorkspaceGeneration,
    configured: WalkFilter,
    repository_ignores: RepositoryIgnores,
}

impl IndexScopePolicy {
    pub fn new(
        root: PathBuf,
        generation: WorkspaceGeneration,
        configured: WalkFilter,
    ) -> Result<Self> {
        Ok(Self {
            repository_ignores: RepositoryIgnores::new(root.clone()),
            root,
            generation,
            configured,
        })
    }

    pub fn generation(&self) -> WorkspaceGeneration {
        self.generation
    }

    pub fn configured(&self) -> &WalkFilter {
        &self.configured
    }

    pub fn decision(&self, rel: &str, is_dir: bool) -> IndexScopeDecision {
        let rel = rel.trim_matches('/');
        if is_vcs_control_path(rel) {
            return IndexScopeDecision::VcsControl;
        }
        let components: Vec<&str> = rel.split('/').filter(|part| !part.is_empty()).collect();
        if components.iter().any(|part| {
            matches!(*part, ".chan" | ".git" | ".hg" | ".svn") || is_atomic_write_temp_name(part)
        }) {
            return IndexScopeDecision::Exclude(IndexScopeExclusion::Hard);
        }
        let repository = self.repository_ignores.decision(rel, is_dir);
        if let Some(decision) = repository.matched {
            return decision;
        }
        let directory_components = if is_dir {
            components.as_slice()
        } else {
            components
                .get(..components.len().saturating_sub(1))
                .unwrap_or_default()
        };
        if directory_components
            .iter()
            .any(|part| self.configured.is_excluded(part))
        {
            if is_dir && repository.may_reinclude_descendant {
                return IndexScopeDecision::Include;
            }
            return IndexScopeDecision::Exclude(IndexScopeExclusion::Configured);
        }
        IndexScopeDecision::Include
    }

    pub fn includes(&self, rel: &str, is_dir: bool) -> bool {
        self.decision(rel, is_dir) == IndexScopeDecision::Include
    }

    pub(crate) fn root(&self) -> &Path {
        &self.root
    }
}

impl chan_report::ReportPathPolicy for IndexScopePolicy {
    fn generation(&self) -> u64 {
        self.generation.get()
    }

    fn includes(&self, rel: &str, is_dir: bool) -> bool {
        IndexScopePolicy::includes(self, rel, is_dir)
    }
}

/// Recursive walker rooted at `root` that:
///   - skips `.git/` and `.chan/` at any depth;
///   - leaves out the atomic writer's reserved temporaries at any depth;
///   - never follows symlinks (`walkdir` default; we set it
///     explicitly so a future maintainer cannot flip it without
///     understanding what they're trading away);
///   - drops non-regular non-directory entries (symlinks, FIFOs,
///     sockets, char/block devices) at iteration time so the
///     listing and the indexer only ever see real files and dirs.
///
/// Per-entry errors are logged and skipped.
pub fn walk_workspace(root: &Path) -> impl Iterator<Item = DirEntry> {
    walk_workspace_with(root, None)
}

/// Variant of `walk_workspace` that additionally skips any directory
/// whose basename is in `filter.excluded_dir_names`. Used by the
/// reindex paths (graph rebuild + index facade). Pass `None` to
/// get the same behavior as `walk_workspace`.
pub fn walk_workspace_filtered<'a>(
    root: &Path,
    filter: &'a WalkFilter,
) -> impl Iterator<Item = DirEntry> + 'a {
    walk_workspace_with(root, Some(filter))
}

/// Recursive workspace walk governed by one generated scope policy.
///
/// [`crate::ListedFiles`] answers per path, with no walk, what the
/// whole-tree listing built on this walk lists as a file, so what this
/// enters and keeps is what it must answer.
pub fn walk_workspace_scoped<'a>(
    root: &'a Path,
    policy: &'a IndexScopePolicy,
) -> impl Iterator<Item = DirEntry> + 'a {
    #[cfg(any(test, feature = "test-hooks"))]
    crate::workspace::listing_limit_test_hooks::record_walk_built(root);
    WalkDir::new(root)
        .min_depth(1)
        .follow_links(false)
        .same_file_system(true)
        .into_iter()
        .filter_entry(move |entry| {
            let Ok(rel) = entry.path().strip_prefix(policy.root()) else {
                return false;
            };
            policy.includes(&rel_path_text(rel), entry.file_type().is_dir())
        })
        .filter_map(|result| match result {
            Ok(entry) => Some(entry),
            Err(error) => {
                tracing::warn!("walkdir error: {error}");
                None
            }
        })
        .filter(|entry| {
            let file_type = entry.file_type();
            file_type.is_dir() || file_type.is_file()
        })
}

/// Every regular file under `walk_from` that the index ingests: inside
/// `policy` and classified as indexable text. Yields the path relative
/// to `root` as [`rel_path_text`] spells it, the key the index and the
/// graph share, beside the walk entry so a caller that needs metadata
/// does not stat again.
pub(crate) fn indexable_rel_files<'a>(
    root: &'a Path,
    walk_from: &'a Path,
    policy: &'a IndexScopePolicy,
) -> impl Iterator<Item = (String, DirEntry)> + 'a {
    walk_workspace_scoped(walk_from, policy)
        .filter(|entry| entry.file_type().is_file())
        .filter_map(move |entry| {
            let rel = rel_path_text(entry.path().strip_prefix(root).ok()?);
            is_indexable_text(&rel).then_some((rel, entry))
        })
}

/// The tree entries of the files [`indexable_rel_files`] yields under `root`,
/// in walk order. Refuses with `ListingTooLarge` once more than `limit` such
/// files arrive: the bound counts the files the index reads, so directories
/// and files it never reads do not fail it. Once `cancel` is set, the next
/// file returns `Cancelled` instead.
pub(crate) fn list_indexable_files(
    root: &Path,
    policy: &IndexScopePolicy,
    limit: usize,
    cancel: Option<&AtomicBool>,
) -> Result<Vec<TreeEntry>> {
    let files = indexable_rel_files(root, root, policy).map(|(_, entry)| entry);
    tree_entries(root, files, limit, cancel)
}

/// Whether a recursive listing walk keeps `entry`, entering it when it is a
/// directory. The atomic writer's reserved names are left out whatever
/// their type (an in-flight temporary, a create's stage directory), as the
/// one-level listing leaves them out; `.git`, `.chan` and the directories
/// `filter` excludes are not entered.
fn listing_walk_keeps(entry: &DirEntry, filter: Option<&WalkFilter>) -> bool {
    let name = entry.file_name().to_string_lossy();
    if is_atomic_write_temp_name(&name) {
        return false;
    }
    if !entry.file_type().is_dir() {
        return true;
    }
    if name == ".git" || name == ".chan" {
        return false;
    }
    !filter.is_some_and(|filter| filter.is_excluded(&name))
}

fn walk_workspace_with<'a>(
    root: &Path,
    filter: Option<&'a WalkFilter>,
) -> impl Iterator<Item = DirEntry> + 'a {
    #[cfg(any(test, feature = "test-hooks"))]
    crate::workspace::listing_limit_test_hooks::record_walk_built(root);
    WalkDir::new(root)
        .min_depth(1)
        .follow_links(false)
        .same_file_system(true)
        .into_iter()
        .filter_entry(move |e| listing_walk_keeps(e, filter))
        .filter_map(|res| match res {
            Ok(e) => Some(e),
            Err(e) => {
                tracing::warn!("walkdir error: {e}");
                None
            }
        })
        .filter(|e| {
            let ft = e.file_type();
            // Keep dirs (we descend into them) and regular files.
            // Drop symlinks (regardless of where they point),
            // devices, sockets, and FIFOs.
            ft.is_dir() || ft.is_file()
        })
}

/// Atomically write `bytes` to `path`. Creates parent directories.
///
/// 1) Capture the target's mode + xattrs if it already exists. The
///    tmpfile we're about to create inherits the umask default, so
///    without this step every overwrite drops the file's mode back
///    to 0600 (or whatever umask gives) and strips xattrs. Editors
///    that rely on Finder tags / SELinux labels / capabilities would
///    silently lose them on every save. Best-effort: a failure to
///    read xattrs (permission, fs without xattr support) is logged
///    and skipped, not an error.
/// 2) Open a NamedTempFile in the same directory as `path`.
/// 3) Write all bytes.
/// 4) fsync the tempfile so the data is durable before the rename.
/// 5) Atomically rename over `path`.
/// 6) Re-apply the captured mode + xattrs. Mode is best-effort
///    (warn-on-failure) for the same reason: an exotic fs that
///    refuses chmod must not block a save.
/// 7) fsync the parent directory so the new dirent is durable too.
///    Without (7), POSIX permits the rename to be lost on power loss
///    even though the file's data was sync'd. ext4/xfs/btrfs/APFS all
///    need this for true atomic-write semantics.
pub fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let preserved = capture_metadata(path);
    let mut tmp = tempfile::Builder::new()
        .prefix(atomic_write_temp::PREFIX)
        .rand_bytes(16)
        .tempfile_in(dir)?;
    use std::io::Write;
    tmp.write_all(bytes)?;
    tmp.as_file().sync_all()?;
    persist_tempfile(tmp, path)?;
    apply_metadata(path, preserved);
    sync_dir(dir)?;
    Ok(())
}

/// Close `tmp`, clear Windows' temporary attribute, and rename it over `target`
/// via `std::fs::rename`.
///
/// `tmp` must live in `target`'s directory for an atomic rename, and callers
/// must sync `tmp` beforehand and that directory afterward when durability is
/// required. On Windows an open `target` is replaced only when its handle
/// shares delete and the filesystem supports POSIX-style rename; on failure
/// `target` is untouched and `tmp` is removed.
pub fn persist_tempfile(tmp: tempfile::NamedTempFile, target: &Path) -> std::io::Result<()> {
    let kept = tmp.into_temp_path().keep()?;
    // Cannot fail: tempfile makes its paths absolute when it creates them.
    let mut staged = tempfile::TempPath::try_from_path(kept)?;
    std::fs::rename(&staged, target)?;
    staged.disable_cleanup(true);
    Ok(())
}

/// Mode + xattrs captured before an atomic_write that overwrites an
/// existing file. None when the target doesn't exist or when stat
/// fails (we silently start fresh in those cases).
#[cfg(unix)]
struct PreservedMeta {
    mode: u32,
    xattrs: Vec<(std::ffi::OsString, Vec<u8>)>,
}

#[cfg(not(unix))]
struct PreservedMeta;

#[cfg(unix)]
fn capture_metadata(path: &Path) -> Option<PreservedMeta> {
    use std::os::unix::fs::PermissionsExt;
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.is_file() || meta.file_type().is_symlink() {
        return None;
    }
    let mode = meta.permissions().mode();
    let xattrs = read_xattrs(path);
    Some(PreservedMeta { mode, xattrs })
}

#[cfg(not(unix))]
fn capture_metadata(_path: &Path) -> Option<PreservedMeta> {
    None
}

#[cfg(unix)]
fn apply_metadata(path: &Path, preserved: Option<PreservedMeta>) {
    use std::os::unix::fs::PermissionsExt;
    let Some(p) = preserved else { return };
    if let Err(e) = std::fs::set_permissions(path, std::fs::Permissions::from_mode(p.mode)) {
        tracing::warn!(?path, mode = %format!("{:o}", p.mode), ?e, "atomic_write: chmod failed");
    }
    write_xattrs(path, &p.xattrs);
}

#[cfg(not(unix))]
fn apply_metadata(_path: &Path, _preserved: Option<PreservedMeta>) {}

#[cfg(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "freebsd",
    target_os = "netbsd"
))]
fn read_xattrs(path: &Path) -> Vec<(std::ffi::OsString, Vec<u8>)> {
    let names = match xattr::list(path) {
        Ok(it) => it,
        Err(e) => {
            // ENOTSUP is normal on tmpfs/FAT/SMB; don't pollute logs.
            if !matches!(e.raw_os_error(), Some(libc_enotsup) if libc_enotsup == enotsup_errno()) {
                tracing::debug!(?path, ?e, "atomic_write: xattr list failed");
            }
            return Vec::new();
        }
    };
    let mut out = Vec::new();
    for name in names {
        match xattr::get(path, &name) {
            Ok(Some(value)) => out.push((name, value)),
            Ok(None) => {}
            Err(e) => tracing::debug!(?path, ?name, ?e, "atomic_write: xattr get failed"),
        }
    }
    out
}

#[cfg(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "freebsd",
    target_os = "netbsd"
))]
fn write_xattrs(path: &Path, xattrs: &[(std::ffi::OsString, Vec<u8>)]) {
    for (name, value) in xattrs {
        if let Err(e) = xattr::set(path, name, value) {
            // Re-applying namespaced xattrs (e.g. security.selinux on
            // a fs without SELinux) can fail without that being our
            // fault; best-effort, warn at debug.
            tracing::debug!(?path, ?name, ?e, "atomic_write: xattr set failed");
        }
    }
}

#[cfg(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "freebsd",
    target_os = "netbsd"
))]
fn enotsup_errno() -> i32 {
    // ENOTSUP and EOPNOTSUPP share a number on Linux but differ on
    // BSDs; both indicate "filesystem doesn't support xattrs".
    #[cfg(target_os = "linux")]
    {
        95 // ENOTSUP / EOPNOTSUPP on Linux
    }
    #[cfg(any(target_os = "macos", target_os = "freebsd", target_os = "netbsd"))]
    {
        45 // ENOTSUP on macOS/BSD
    }
}

#[cfg(all(
    unix,
    not(any(
        target_os = "linux",
        target_os = "macos",
        target_os = "freebsd",
        target_os = "netbsd"
    ))
))]
fn read_xattrs(_path: &Path) -> Vec<(std::ffi::OsString, Vec<u8>)> {
    Vec::new()
}

#[cfg(all(
    unix,
    not(any(
        target_os = "linux",
        target_os = "macos",
        target_os = "freebsd",
        target_os = "netbsd"
    ))
))]
fn write_xattrs(_path: &Path, _xattrs: &[(std::ffi::OsString, Vec<u8>)]) {}

/// fsync a directory so a freshly-created or freshly-renamed entry
/// in it becomes durable. Unix-only: opening a directory and calling
/// `FlushFileBuffers` is not supported on Windows, where NTFS commits
/// dirent changes through the journal as part of the rename itself.
#[cfg(unix)]
pub fn sync_dir(dir: &Path) -> Result<()> {
    let f = std::fs::File::open(dir)?;
    f.sync_all()?;
    Ok(())
}

#[cfg(not(unix))]
pub fn sync_dir(_dir: &Path) -> Result<()> {
    Ok(())
}

/// fsync a single file's data + metadata. Used by callers that
/// produced a file via `fs::copy` (which does NOT fsync) and need
/// it durable before the next ordering point. Unix-only; the
/// non-unix path is a no-op for the same reason as `sync_dir`.
#[cfg(unix)]
pub(crate) fn sync_file(path: &Path) -> Result<()> {
    let f = std::fs::File::open(path)?;
    f.sync_all()?;
    Ok(())
}

#[cfg(not(unix))]
pub(crate) fn sync_file(_path: &Path) -> Result<()> {
    Ok(())
}

/// Recursively fsync every regular file under `root`, then fsync
/// `root` itself. Used after a recursive copy (trash move / restore
/// across filesystems) so the whole subtree is durable before we
/// commit a "this is moved" marker. Symlinks/special files inside
/// the tree are skipped; chan-workspace never creates them.
///
/// Best-effort: per-entry walkdir or fsync errors are logged at
/// warn and the walk continues. The caller already wrote the
/// bytes; the worst that a missed fsync does is widen the window
/// in which a power loss could lose data for that one file. A
/// hard error here would abort the surrounding trash op for a
/// single permission-denied entry, which is a worse trade than
/// "the durable barrier is one file weaker than ideal."
#[cfg(unix)]
pub(crate) fn sync_tree(root: &Path) -> Result<()> {
    let mut errors = 0usize;
    for entry in WalkDir::new(root).follow_links(false) {
        let entry = match entry {
            Ok(e) => e,
            Err(e) => {
                tracing::warn!(?root, ?e, "sync_tree: walk error; continuing");
                errors += 1;
                continue;
            }
        };
        let ft = entry.file_type();
        let res = if ft.is_file() {
            sync_file(entry.path())
        } else if ft.is_dir() {
            sync_dir(entry.path())
        } else {
            Ok(())
        };
        if let Err(e) = res {
            tracing::warn!(path = ?entry.path(), ?e, "sync_tree: fsync failed; continuing");
            errors += 1;
        }
    }
    if errors > 0 {
        tracing::warn!(?root, errors, "sync_tree: completed with per-entry errors");
    }
    Ok(())
}

#[cfg(not(unix))]
pub(crate) fn sync_tree(_root: &Path) -> Result<()> {
    Ok(())
}

/// Human-readable name for a file type, used in error messages and
/// log lines. Covers the unix-only special types behind cfg(unix);
/// other platforms collapse them under "unknown" since std doesn't
/// surface them through `FileType` directly.
pub fn describe_file_kind(ft: &std::fs::FileType) -> &'static str {
    if ft.is_dir() {
        return "directory";
    }
    if ft.is_symlink() {
        return "symlink";
    }
    if ft.is_file() {
        return "regular";
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt;
        if ft.is_fifo() {
            return "fifo";
        }
        if ft.is_socket() {
            return "socket";
        }
        if ft.is_char_device() {
            return "char_device";
        }
        if ft.is_block_device() {
            return "block_device";
        }
    }
    "unknown"
}

/// Reject anything that isn't a regular file. Uses `lstat` semantics
/// (`symlink_metadata`) so a symlink target's kind cannot mask the
/// link itself. Call this before opening a path for read or write
/// so the layer never:
///
///   - blocks forever on a FIFO with no writer;
///   - drains `/dev/zero` or the like into a buffer;
///   - sends ioctl-shaped reads to a char/block device;
///   - follows a symlink and writes through it (atomic_write
///     replaces the symlink itself, but `read_text` and friends
///     would happily resolve through one).
///
/// Returns `Ok(())` when the path is a regular file. `ENOENT`
/// propagates as a normal `Io` error so callers can distinguish
/// "no file" from "wrong file type".
pub fn ensure_regular_file(path: &Path) -> Result<()> {
    let meta = std::fs::symlink_metadata(path)?;
    let ft = meta.file_type();
    if ft.is_file() && !ft.is_symlink() {
        return Ok(());
    }
    Err(ChanError::SpecialFile {
        kind: describe_file_kind(&ft).to_string(),
        path: path.to_path_buf(),
    })
}

/// Stricter resolve: lexical `resolve_safe` plus a canonical-form
/// check that the deepest existing ancestor still lives under the
/// canonical workspace root. Catches the case where a mid-path
/// component is a symlink pointing outside the workspace (e.g. a user
/// has `Backup -> /Volumes/external` inside their workspace, and a
/// caller asks to write `Backup/today.md`; we refuse).
///
/// For paths that don't exist yet (typical for create/write), we
/// canonicalize the deepest existing ancestor instead of the leaf.
/// This mirrors what the kernel will do when it walks the path
/// during the actual open call.
///
/// Each call canonicalizes the workspace root. Hot-path callers that
/// hold a long-lived `Workspace` should use `resolve_safe_strict_canon`
/// with a cached canonical root instead, so cloud-synced workspace
/// roots (iCloud / Google Workspace / Dropbox) do not pay an FS-provider
/// round trip on every read or write.
pub fn resolve_safe_strict(root: &Path, requested: &str) -> Result<PathBuf> {
    let root_canon = root
        .canonicalize()
        .map_err(|e| ChanError::io_with_context(e, "canonicalize workspace root"))?;
    resolve_safe_strict_canon(root, &root_canon, requested)
}

/// Same gate as `resolve_safe_strict` but takes a pre-canonicalized
/// workspace root so the caller doesn't pay a `canonicalize` syscall on
/// every entry point. The canonical root MUST be the canonicalize
/// of `root`; passing anything else lets paths escape the sandbox.
pub fn resolve_safe_strict_canon(
    root: &Path,
    root_canon: &Path,
    requested: &str,
) -> Result<PathBuf> {
    let joined = resolve_safe(root, requested)?;

    // Find the deepest ancestor of `joined` that already exists,
    // canonicalize it, and check it stays under root_canon.
    let mut probe: &Path = &joined;
    let canon_ancestor = loop {
        match probe.canonicalize() {
            Ok(c) => break c,
            // Non-existent leaves are valid create targets, so check their
            // deepest existing ancestor. Any other canonicalization error
            // makes containment unknowable and is refused.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => match probe.parent() {
                Some(p) => probe = p,
                // We walked past the workspace root without finding
                // anything that canonicalizes; treat as escape.
                None => return Err(ChanError::SymlinkEscape(joined)),
            },
            Err(_) => return Err(ChanError::SymlinkEscape(joined)),
        }
    };

    if !canon_ancestor.starts_with(root_canon) {
        return Err(ChanError::SymlinkEscape(joined));
    }
    Ok(joined)
}

/// Whether a component belongs to the reserved atomic-write namespace.
/// Reserved files and directory subtrees are hidden from directory
/// listings, recursive listing walks, indexing and watch events, including
/// leftovers from an interrupted writer.
pub fn is_atomic_write_temp_name(name: &str) -> bool {
    name.starts_with(atomic_write_temp::PREFIX)
}

/// Validate a request rel-path for use with the cap-std sandboxed
/// `Dir`. Strips a leading `/`, refuses empty / `..` traversal /
/// absolute paths, and returns a `PathBuf` of pure `Component::Normal`
/// segments. cap-std performs the actual TOCTOU-free walk; this
/// helper just gives us cleaner error variants than mapping
/// cap-std's generic `io::Error`s.
pub fn validate_rel(requested: &str) -> Result<PathBuf> {
    if requested.contains('\0') {
        return Err(ChanError::PathEscape);
    }
    let trimmed = requested.trim_start_matches('/');
    if trimmed.is_empty() {
        return Err(ChanError::PathEmpty);
    }
    let raw = Path::new(trimmed);
    let mut out = PathBuf::new();
    for component in raw.components() {
        match component {
            Component::Normal(c) => out.push(c),
            Component::CurDir => {}
            _ => return Err(ChanError::PathEscape),
        }
    }
    if out.as_os_str().is_empty() {
        return Err(ChanError::PathEmpty);
    }
    Ok(out)
}

#[derive(Debug, Clone)]
enum AtomicStreamFailure {
    TooLarge {
        kind: &'static str,
        size: u64,
        limit: u64,
    },
    InvalidUtf8,
    Io {
        kind: std::io::ErrorKind,
        message: String,
    },
}

impl AtomicStreamFailure {
    fn error(&self) -> ChanError {
        match self {
            Self::TooLarge { kind, size, limit } => ChanError::WriteTooLarge {
                kind,
                size: *size,
                limit: *limit,
            },
            Self::InvalidUtf8 => ChanError::Io("invalid UTF-8 in streamed text write".to_string()),
            Self::Io { kind, message } => std::io::Error::new(*kind, message.clone()).into(),
        }
    }
}

struct AtomicStreamSink<P: std::ops::Deref<Target = cap_std::fs::Dir>> {
    tmp: Option<AtomicWriteTemp<P>>,
    kind: AtomicWriteKind,
    limit: u64,
    written: u64,
    validate_utf8: bool,
    utf8_tail: Vec<u8>,
    failure: Option<AtomicStreamFailure>,
}

impl<P: std::ops::Deref<Target = cap_std::fs::Dir>> AtomicStreamSink<P> {
    fn new(
        tmp: AtomicWriteTemp<P>,
        kind: AtomicWriteKind,
        limit: u64,
        validate_utf8: bool,
    ) -> Self {
        Self {
            tmp: Some(tmp),
            kind,
            limit,
            written: 0,
            validate_utf8,
            utf8_tail: Vec::new(),
            failure: None,
        }
    }

    fn fail(&mut self, failure: AtomicStreamFailure) -> ChanError {
        let error = failure.error();
        self.failure = Some(failure);
        error
    }

    fn validate_chunk_utf8(&mut self, chunk: &[u8]) -> Result<()> {
        let mut offset = 0usize;
        if !self.utf8_tail.is_empty() {
            let width = utf8_sequence_width(self.utf8_tail[0])
                .ok_or_else(|| self.fail(AtomicStreamFailure::InvalidUtf8))?;
            let needed = width.saturating_sub(self.utf8_tail.len());
            if chunk.len() < needed {
                self.utf8_tail.extend_from_slice(chunk);
                return Ok(());
            }
            let mut sequence = [0u8; 4];
            sequence[..self.utf8_tail.len()].copy_from_slice(&self.utf8_tail);
            sequence[self.utf8_tail.len()..width].copy_from_slice(&chunk[..needed]);
            if std::str::from_utf8(&sequence[..width]).is_err() {
                return Err(self.fail(AtomicStreamFailure::InvalidUtf8));
            }
            self.utf8_tail.clear();
            offset = needed;
        }

        match std::str::from_utf8(&chunk[offset..]) {
            Ok(_) => Ok(()),
            Err(error) if error.error_len().is_none() => {
                self.utf8_tail
                    .extend_from_slice(&chunk[offset + error.valid_up_to()..]);
                Ok(())
            }
            Err(_) => Err(self.fail(AtomicStreamFailure::InvalidUtf8)),
        }
    }

    fn finish(&mut self) -> Result<()> {
        if let Some(failure) = &self.failure {
            return Err(failure.error());
        }
        if self.validate_utf8 && !self.utf8_tail.is_empty() {
            return Err(self.fail(AtomicStreamFailure::InvalidUtf8));
        }
        Ok(())
    }

    fn take_temp(&mut self) -> AtomicWriteTemp<P> {
        self.tmp
            .take()
            .expect("atomic stream temp is present until commit")
    }
}

impl<P: std::ops::Deref<Target = cap_std::fs::Dir>> AtomicWriteSink for AtomicStreamSink<P> {
    fn write_chunk(&mut self, chunk: &[u8]) -> Result<()> {
        use std::io::Write;

        if let Some(failure) = &self.failure {
            return Err(failure.error());
        }
        let chunk_len = u64::try_from(chunk.len()).unwrap_or(u64::MAX);
        let attempted = self.written.saturating_add(chunk_len);
        if attempted > self.limit {
            return Err(self.fail(AtomicStreamFailure::TooLarge {
                kind: self.kind.label(),
                size: attempted,
                limit: self.limit,
            }));
        }
        if self.validate_utf8 {
            self.validate_chunk_utf8(chunk)?;
        }
        if let Err(error) = self
            .tmp
            .as_mut()
            .expect("atomic stream temp is present until commit")
            .as_file_mut()
            .write_all(chunk)
        {
            return Err(self.fail(AtomicStreamFailure::Io {
                kind: error.kind(),
                message: format!("write: {error}"),
            }));
        }
        self.written = attempted;
        Ok(())
    }

    fn bytes_written(&self) -> u64 {
        self.written
    }

    fn limit(&self) -> u64 {
        self.limit
    }
}

fn utf8_sequence_width(first: u8) -> Option<usize> {
    match first {
        0x00..=0x7f => Some(1),
        0xc2..=0xdf => Some(2),
        0xe0..=0xef => Some(3),
        0xf0..=0xf4 => Some(4),
        _ => None,
    }
}

/// Publish complete bytes without replacing any existing destination entry.
pub(crate) fn atomic_create_in(
    dir: &cap_std::fs::Dir,
    rel: &Path,
    content: &[u8],
    limit: u64,
    validate_utf8: bool,
) -> Result<()> {
    let parent = rel.parent().filter(|p| !p.as_os_str().is_empty());
    let parent_dir;
    let target_dir = match parent {
        Some(parent) => {
            dir.create_dir_all(parent)
                .map_err(|e| map_cap_err(e, rel))?;
            parent_dir = dir.open_dir(parent).map_err(|e| map_cap_err(e, rel))?;
            &parent_dir
        }
        None => dir,
    };
    let leaf = rel.file_name().ok_or(ChanError::PathEmpty)?;
    // A private same-filesystem stage gives the shared atomic writer a name
    // we can hard-link through directory capabilities. hard_link refuses an
    // occupied destination atomically, including symlinks and directories.
    let stage = AtomicWriteStage::new(target_dir)?;
    atomic_write_stream_in(
        stage.dir(),
        Path::new("payload"),
        AtomicWriteDestination::Create,
        AtomicWriteKind::Bytes,
        limit,
        validate_utf8,
        Publication::Replace,
        |sink| sink.write_chunk(content),
    )?;
    stage
        .dir()
        .hard_link("payload", target_dir, leaf)
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::AlreadyExists {
                ChanError::PathAlreadyExists(rel.to_string_lossy().into_owned())
            } else {
                map_cap_err(e, rel)
            }
        })?;
    stage.close()?;
    sync_dir_handle(target_dir)
}

/// How a write's temporary takes its target's name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Publication {
    /// Over whatever has the name.
    Replace,
    /// Only where nothing has the name, by the rename that refuses an
    /// existing destination: a file another program put there since the
    /// caller's look is kept, and the write is [`ChanError::WriteConflict`]
    /// naming that file's time.
    CreateOnly,
}

impl Publication {
    /// Rename `tmp`, made in `parent`, to `leaf` there.
    fn publish<P: std::ops::Deref<Target = cap_std::fs::Dir>>(
        self,
        tmp: AtomicWriteTemp<P>,
        parent: &cap_std::fs::Dir,
        leaf: &std::ffi::OsStr,
        rel: &Path,
    ) -> Result<()> {
        let published = match self {
            Self::Replace => tmp.replace(leaf),
            Self::CreateOnly => tmp.publish_new(leaf),
        };
        match published {
            Ok(()) => Ok(()),
            Err(error)
                if self == Self::CreateOnly
                    && error.kind() == std::io::ErrorKind::AlreadyExists =>
            {
                let current_mtime_ns = parent
                    .symlink_metadata(leaf)
                    .ok()
                    .filter(|meta| meta.is_file() && !meta.file_type().is_symlink())
                    .and_then(|meta| crate::rooted_fs::file_stat_from_cap(&meta).mtime_ns);
                Err(ChanError::WriteConflict { current_mtime_ns })
            }
            Err(error) => Err(map_cap_err(error, rel)),
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn atomic_write_stream_in<F>(
    dir: &cap_std::fs::Dir,
    rel: &Path,
    destination: AtomicWriteDestination,
    kind: AtomicWriteKind,
    limit: u64,
    validate_utf8: bool,
    publication: Publication,
    feed: F,
) -> Result<()>
where
    F: FnOnce(&mut dyn AtomicWriteSink) -> Result<()>,
{
    if let Some(parent) = rel.parent() {
        if !parent.as_os_str().is_empty() {
            dir.create_dir_all(parent)
                .map_err(|e| map_cap_err(e, rel))?;
        }
    }
    let preserved = capture_metadata_in(dir, rel);
    // Holding the parent keeps publication on the temporary's filesystem.
    let parent = rel.parent().filter(|p| !p.as_os_str().is_empty());
    let parent_dir;
    let target_dir: &cap_std::fs::Dir = match parent {
        Some(p) => {
            parent_dir = dir.open_dir(p).map_err(|e| map_cap_err(e, rel))?;
            &parent_dir
        }
        None => dir,
    };
    let leaf = rel.file_name().ok_or(ChanError::PathEmpty)?;
    let tmp = AtomicWriteTemp::new(target_dir, destination).map_err(|e| map_cap_err(e, rel))?;
    let mut sink = AtomicStreamSink::new(tmp, kind, limit, validate_utf8);
    feed(&mut sink)?;
    sink.finish()?;
    let tmp = sink
        .tmp
        .as_ref()
        .expect("atomic stream temp is present until commit");
    apply_metadata_in(tmp.as_file(), rel, preserved);
    tmp.as_file()
        .sync_all()
        .map_err(|e| ChanError::io_with_context(e, "fsync tmp"))?;
    let tmp = sink.take_temp();
    publication.publish(tmp, target_dir, leaf, rel)?;
    sync_dir_handle(target_dir)?;
    Ok(())
}

/// A streamed write held in its temporary beside its target, not yet
/// published: [`atomic_write_stream_in`] in two steps, so its caller can do
/// what must come between the body and the publication (take a lock, judge
/// the write) on another thread. Dropping it unpublished removes the
/// temporary.
pub(crate) struct StagedStream {
    tmp: AtomicWriteTemp<Box<cap_std::fs::Dir>>,
    rel: PathBuf,
    leaf: std::ffi::OsString,
}

/// Stream `feed` into a temporary beside `rel` under `dir`, as
/// [`atomic_write_stream_in`] does, and stop short of publishing it.
pub(crate) fn stage_atomic_stream_in<F>(
    dir: &cap_std::fs::Dir,
    rel: &Path,
    destination: AtomicWriteDestination,
    kind: AtomicWriteKind,
    limit: u64,
    validate_utf8: bool,
    feed: F,
) -> Result<StagedStream>
where
    F: FnOnce(&mut dyn AtomicWriteSink) -> Result<()>,
{
    if let Some(parent) = rel.parent() {
        if !parent.as_os_str().is_empty() {
            dir.create_dir_all(parent)
                .map_err(|e| map_cap_err(e, rel))?;
        }
    }
    // The temporary owns its parent's handle, so publication renames it in
    // the directory it was made in, and only while the path still names
    // that directory ([`StagedStream::commit_in`]).
    let parent = match rel.parent().filter(|p| !p.as_os_str().is_empty()) {
        Some(p) => dir.open_dir(p).map_err(|e| map_cap_err(e, rel))?,
        None => dir.try_clone().map_err(|e| map_cap_err(e, rel))?,
    };
    let leaf = rel.file_name().ok_or(ChanError::PathEmpty)?.to_os_string();
    let tmp =
        AtomicWriteTemp::new(Box::new(parent), destination).map_err(|e| map_cap_err(e, rel))?;
    let mut sink = AtomicStreamSink::new(tmp, kind, limit, validate_utf8);
    feed(&mut sink)?;
    sink.finish()?;
    Ok(StagedStream {
        tmp: sink.take_temp(),
        rel: rel.to_path_buf(),
        leaf,
    })
}

impl StagedStream {
    /// Publish the staged temporary over its target, as
    /// [`atomic_write_stream_in`] ends (its metadata, fsync, the rename and
    /// the directory's fsync), when the folder it was made in is the folder
    /// the target's path names under `dir` now: the folder a caller judged
    /// the write in, under its lock, just before. A folder moved or replaced
    /// since the body was staged (renamed aside with another put at its
    /// path, moved out of the root, removed, a file put in its place)
    /// publishes nothing and answers
    /// `Ok(false)`; the dropped temporary is removed where it is. The
    /// target's mode and extended attributes are read here, from the file
    /// the commit replaces, so a change to them while the body streamed is
    /// kept. A [`Publication::CreateOnly`] commit takes the name only where
    /// nothing has it.
    pub(crate) fn commit_in(
        self,
        dir: &cap_std::fs::Dir,
        publication: Publication,
    ) -> Result<bool> {
        let Some(named) = self.named_folder_in(dir)? else {
            return Ok(false);
        };
        let Self { tmp, rel, leaf } = self;
        let preserved = capture_metadata_in(&named, Path::new(&leaf));
        apply_metadata_in(tmp.as_file(), &rel, preserved);
        tmp.as_file()
            .sync_all()
            .map_err(|e| ChanError::io_with_context(e, "fsync tmp"))?;
        let parent = tmp.parent().try_clone().map_err(|e| map_cap_err(e, &rel))?;
        publication.publish(tmp, &parent, &leaf, &rel)?;
        sync_dir_handle(&parent)?;
        Ok(true)
    }
}

impl StagedStream {
    /// Whether the folder the temporary was made in is the folder the
    /// target's path names under `dir` now. It only looks: a folder missing
    /// at the path is not made, and answers false.
    pub(crate) fn folder_is_named_in(&self, dir: &cap_std::fs::Dir) -> Result<bool> {
        Ok(self.named_folder_in(dir)?.is_some())
    }

    /// The folder the target's path names under `dir` now, when it is the
    /// folder the temporary was made in. A folder on the way that is gone,
    /// or is a file now, names none.
    fn named_folder_in(&self, dir: &cap_std::fs::Dir) -> Result<Option<cap_std::fs::Dir>> {
        let named = match self.rel.parent().filter(|p| !p.as_os_str().is_empty()) {
            Some(parent) => dir.open_dir(parent),
            None => dir.try_clone(),
        };
        let named = match named {
            Ok(named) => named,
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                return Ok(None)
            }
            Err(error) => return Err(map_cap_err(error, &self.rel)),
        };
        let same = same_dir(self.tmp.parent(), &named).map_err(|e| map_cap_err(e, &self.rel))?;
        Ok(same.then_some(named))
    }
}

/// Whether `a` and `b` are handles of one directory: one device and inode,
/// or on Windows one volume and file index.
fn same_dir(a: &cap_std::fs::Dir, b: &cap_std::fs::Dir) -> std::io::Result<bool> {
    #[cfg(unix)]
    {
        use cap_std::fs::MetadataExt as _;
        let (a, b) = (a.dir_metadata()?, b.dir_metadata()?);
        Ok((a.dev(), a.ino()) == (b.dev(), b.ino()))
    }
    #[cfg(windows)]
    {
        Ok(dir_file_id(a)? == dir_file_id(b)?)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (a, b);
        Ok(true)
    }
}

/// The volume serial number and file index of an open directory.
#[cfg(windows)]
fn dir_file_id(dir: &cap_std::fs::Dir) -> std::io::Result<(u32, u32, u32)> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
    };

    // SAFETY: an all-zero `BY_HANDLE_FILE_INFORMATION` is a valid value of
    // the plain-data struct the call fills.
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: the handle stays open for the borrow of `dir`, and `info` is
    // writable for the call.
    if unsafe { GetFileInformationByHandle(dir.as_raw_handle(), &mut info) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok((
        info.dwVolumeSerialNumber,
        info.nFileIndexHigh,
        info.nFileIndexLow,
    ))
}

/// Map a `std::io::Error` returned by a cap-std op into our error
/// enum. cap-std rejects sandbox escapes (mid-path symlink pointing
/// outside the dir handle, absolute path passed as rel, `..` that
/// would walk above the root) with a generic io::Error, and how it
/// says so depends on who did the resolving. Where cap-std walks the
/// path itself the only signal is the message it produces ("a path
/// led outside of the filesystem"), which is fragile if cap-std
/// changes the string; a regression test pins it. On FreeBSD the
/// kernel does the resolving through `O_RESOLVE_BENEATH` and refuses
/// with `ENOTCAPABLE`, which carries no such message, so that errno
/// is matched first.
pub(crate) fn map_cap_err(err: std::io::Error, rel: &Path) -> ChanError {
    // The kernel-resolved escape, per the note above: no message to match on.
    #[cfg(target_os = "freebsd")]
    if err.raw_os_error() == Some(rustix::io::Errno::NOTCAPABLE.raw_os_error()) {
        return ChanError::SymlinkEscape(rel.to_path_buf());
    }
    let msg = err.to_string();
    if msg.contains("outside of the filesystem") || msg.contains("path escape") {
        return ChanError::SymlinkEscape(rel.to_path_buf());
    }
    ChanError::from(err)
}

#[cfg(unix)]
fn capture_metadata_in(dir: &cap_std::fs::Dir, rel: &Path) -> Option<PreservedMeta> {
    use cap_std::fs::MetadataExt;
    let meta = dir.symlink_metadata(rel).ok()?;
    if !meta.is_file() || meta.file_type().is_symlink() {
        return None;
    }
    let mode = meta.mode();
    // Read xattrs through the sandboxed fd (see `read_xattrs_via_fd`); platforms without xattr support capture none.
    let xattrs = read_xattrs_via_fd(dir, rel);
    Some(PreservedMeta { mode, xattrs })
}

#[cfg(not(unix))]
fn capture_metadata_in(_dir: &cap_std::fs::Dir, _rel: &Path) -> Option<PreservedMeta> {
    None
}

#[cfg(unix)]
fn apply_metadata_in(file: &cap_std::fs::File, rel: &Path, preserved: Option<PreservedMeta>) {
    use std::os::unix::fs::PermissionsExt;
    let Some(p) = preserved else { return };
    let perms = cap_std::fs::Permissions::from_std(std::fs::Permissions::from_mode(p.mode));
    if let Err(e) = file.set_permissions(perms) {
        tracing::warn!(?rel, mode = %format!("{:o}", p.mode), ?e, "apply_metadata_in: chmod failed");
    }
    write_xattrs_via_fd(file, rel, &p.xattrs);
}

#[cfg(not(unix))]
fn apply_metadata_in(_file: &cap_std::fs::File, _rel: &Path, _preserved: Option<PreservedMeta>) {}

#[cfg(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "freebsd",
    target_os = "netbsd"
))]
fn read_xattrs_via_fd(dir: &cap_std::fs::Dir, rel: &Path) -> Vec<(std::ffi::OsString, Vec<u8>)> {
    use xattr::FileExt;
    // Open through cap-std (sandbox-validated), then dup into a
    // std::fs::File so we can call xattr's FileExt. xattr's FileExt
    // is implemented on std::fs::File only; the dup keeps the
    // operation fd-bound (no abs-path round-trip) while satisfying
    // the trait impl.
    let Some(file) = open_std_file_through_dir(dir, rel) else {
        return Vec::new();
    };
    let names = match file.list_xattr() {
        Ok(it) => it,
        Err(e) => {
            tracing::debug!(?rel, ?e, "read_xattrs_via_fd: xattr list failed");
            return Vec::new();
        }
    };
    let mut out = Vec::new();
    for name in names {
        match file.get_xattr(&name) {
            Ok(Some(v)) => out.push((name, v)),
            Ok(None) => {}
            Err(e) => tracing::debug!(?rel, ?name, ?e, "read_xattrs_via_fd: xattr get failed"),
        }
    }
    out
}

#[cfg(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "freebsd",
    target_os = "netbsd"
))]
fn write_xattrs_via_fd(
    file: &cap_std::fs::File,
    rel: &Path,
    xattrs: &[(std::ffi::OsString, Vec<u8>)],
) {
    use xattr::FileExt;
    let file = match file.try_clone() {
        Ok(file) => file.into_std(),
        Err(error) => {
            tracing::debug!(?rel, ?error, "write_xattrs_via_fd: clone failed");
            return;
        }
    };
    for (name, value) in xattrs {
        if let Err(e) = file.set_xattr(name, value) {
            tracing::debug!(?rel, ?name, ?e, "write_xattrs_via_fd: xattr set failed");
        }
    }
}

/// Open `rel` through the cap-std `Dir` and dup the fd into a
/// `std::fs::File`. Used as a bridge to crates (like `xattr`) that
/// expect `std::fs::File` for their `FileExt` impls.
#[cfg(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "freebsd",
    target_os = "netbsd"
))]
fn open_std_file_through_dir(dir: &cap_std::fs::Dir, rel: &Path) -> Option<std::fs::File> {
    use std::os::fd::AsFd;
    let cap_file = dir.open(rel).ok()?;
    let owned = cap_file.as_fd().try_clone_to_owned().ok()?;
    Some(std::fs::File::from(owned))
}

#[cfg(all(
    unix,
    not(any(
        target_os = "linux",
        target_os = "macos",
        target_os = "freebsd",
        target_os = "netbsd"
    ))
))]
fn read_xattrs_via_fd(_dir: &cap_std::fs::Dir, _rel: &Path) -> Vec<(std::ffi::OsString, Vec<u8>)> {
    Vec::new()
}

#[cfg(all(
    unix,
    not(any(
        target_os = "linux",
        target_os = "macos",
        target_os = "freebsd",
        target_os = "netbsd"
    ))
))]
fn write_xattrs_via_fd(
    _file: &cap_std::fs::File,
    _rel: &Path,
    _xattrs: &[(std::ffi::OsString, Vec<u8>)],
) {
}

/// Fsync a cap-std `Dir` so a fresh dirent inside it becomes
/// durable. On Windows this is a no-op (NTFS commits dirent changes
/// through the journal as part of the rename itself).
///
/// `O_PATH` quirk: `Dir::open_ambient_dir` opens directories with
/// `O_PATH` wherever cap-primitives has it, and `target_o_path` in
/// `cap-primitives/src/rustix/fs/dir_utils.rs` names freebsd alongside
/// linux. An `O_PATH` fd does not support `fsync`: it returns `EBADF`.
/// Dup'ing the fd preserves `O_PATH`, so a straight `try_clone_to_owned`
/// plus `sync_all` fails on both, and each needs its own way back to a
/// plain directory fd. Linux re-opens through `/proc/self/fd/<n>`. FreeBSD has
/// no procfs mounted by default, but it does accept an `O_PATH` descriptor
/// as the `dirfd` of an `*at` call, so it re-opens through
/// `openat(dir, ".")`. macOS and the remaining BSDs carry no `O_PATH` at
/// all, so the dup path is correct there.
#[cfg(target_os = "linux")]
pub(crate) fn sync_dir_handle(dir: &cap_std::fs::Dir) -> Result<()> {
    use std::os::fd::AsRawFd;
    let raw = dir.as_raw_fd();
    let proc_path = format!("/proc/self/fd/{raw}");
    let f = std::fs::File::open(&proc_path)
        .map_err(|e| ChanError::io_with_context(e, "reopen dir via procfs for fsync"))?;
    f.sync_all()
        .map_err(|e| ChanError::io_with_context(e, "fsync dir"))?;
    Ok(())
}

#[cfg(target_os = "freebsd")]
pub(crate) fn sync_dir_handle(dir: &cap_std::fs::Dir) -> Result<()> {
    use std::os::fd::AsFd;
    let reopened = rustix::fs::openat(
        dir.as_fd(),
        ".",
        rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::DIRECTORY | rustix::fs::OFlags::CLOEXEC,
        rustix::fs::Mode::empty(),
    )
    .map_err(|e| ChanError::io_with_context(e.into(), "reopen dir for fsync"))?;
    let f: std::fs::File = reopened.into();
    f.sync_all()
        .map_err(|e| ChanError::io_with_context(e, "fsync dir"))?;
    Ok(())
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "freebsd"))))]
pub(crate) fn sync_dir_handle(dir: &cap_std::fs::Dir) -> Result<()> {
    use std::os::fd::AsFd;
    let owned = dir
        .as_fd()
        .try_clone_to_owned()
        .map_err(|e| ChanError::io_with_context(e, "dup dir fd"))?;
    let f: std::fs::File = owned.into();
    f.sync_all()
        .map_err(|e| ChanError::io_with_context(e, "fsync dir"))?;
    Ok(())
}

#[cfg(not(unix))]
pub(crate) fn sync_dir_handle(_dir: &cap_std::fs::Dir) -> Result<()> {
    Ok(())
}

/// Take an untrusted request path (`notes/x.md` or `../etc/passwd`)
/// and join it onto the workspace root, rejecting any traversal that
/// escapes the root. Returns the absolute joined path.
///
/// This is a LEXICAL check only: it does not detect mid-path
/// symlinks pointing outside the workspace. Use `resolve_safe_strict`
/// for that. We keep this as a fast-path for tests and for the
/// strict variant's first leg.
pub fn resolve_safe(root: &Path, requested: &str) -> Result<PathBuf> {
    let requested = requested.trim_start_matches('/');
    if requested.is_empty() {
        return Err(ChanError::PathEmpty);
    }
    let raw = Path::new(requested);
    let mut joined = PathBuf::from(root);
    for component in raw.components() {
        match component {
            Component::Normal(c) => joined.push(c),
            Component::CurDir => {}
            _ => return Err(ChanError::PathEscape),
        }
    }
    Ok(joined)
}

/// One entry in the file tree. Path is relative to the workspace root, as
/// [`rel_path_text`] spells it: `/` between components on every platform,
/// and on Unix a `\` in a name stays part of the name.
#[derive(Debug, Clone, Serialize)]
pub struct TreeEntry {
    pub path: String,
    pub is_dir: bool,
    /// Last modification time as Unix seconds. None if unavailable.
    pub mtime: Option<i64>,
    /// File size in bytes. 0 for directories.
    pub size: u64,
}

/// Hard cap on entries returned by `list_tree`. 500k covers any
/// realistic notes workspace with margin (Obsidian-shaped vaults run a
/// few thousand files; the largest in-the-wild notes corpora hit
/// low six figures). Past this we refuse to allocate the result
/// vec rather than OOM the editor; the user has either pointed
/// chan at the wrong directory (e.g. `~`) or has a cleanup job.
pub const LIST_TREE_LIMIT: usize = 500_000;

/// Hard cap on entries returned by a single-directory `list`. 50k
/// fits any directory a human could reasonably navigate; beyond
/// that the editor's tree view is unusable anyway.
pub const LIST_DIR_LIMIT: usize = 50_000;

/// Recursively list everything under `root`. Skips `.git/`, `.chan/` and
/// atomic-write temporaries at any depth. Errors with `ListingTooLarge`
/// once the walker sees more than `LIST_TREE_LIMIT` entries, so a runaway
/// or mis-pointed workspace never OOMs the caller.
pub fn list_tree(root: &Path) -> Result<Vec<TreeEntry>> {
    list_tree_cancelable(root, None)
}

/// [`list_tree`] that stops at the next walked entry once `cancel` is set,
/// returning [`ChanError::Cancelled`].
pub(crate) fn list_tree_cancelable(
    root: &Path,
    cancel: Option<&AtomicBool>,
) -> Result<Vec<TreeEntry>> {
    list_tree_inner(root, root, 1, None, LIST_TREE_LIMIT, cancel)
}

/// Variant of `list_tree` that also applies a caller-supplied
/// directory-name blocklist. Used by the reindex paths so a
/// `node_modules/` under the workspace doesn't force the graph
/// rebuild to walk a hundred thousand README.md files. The
/// editor's tree view keeps using the unfiltered `list_tree`.
pub fn list_tree_filtered(root: &Path, filter: &WalkFilter) -> Result<Vec<TreeEntry>> {
    list_tree_inner(root, root, 1, Some(filter), LIST_TREE_LIMIT, None)
}

/// `list_tree` variant governed by one generated scope policy.
pub fn list_tree_scoped(root: &Path, policy: &IndexScopePolicy) -> Result<Vec<TreeEntry>> {
    list_tree_scoped_cancelable(root, policy, LIST_TREE_LIMIT, None)
}

/// [`list_tree_scoped`] bounded at `limit` entries that stops at the next
/// walked entry once `cancel` is set, returning [`ChanError::Cancelled`].
pub(crate) fn list_tree_scoped_cancelable(
    root: &Path,
    policy: &IndexScopePolicy,
    limit: usize,
    cancel: Option<&AtomicBool>,
) -> Result<Vec<TreeEntry>> {
    list_tree_scoped_inner(root, root, 1, policy, limit, cancel)
}

/// Variant of `list_tree` scoped to the subtree at `subtree_abs`,
/// which must be `root` or a descendant. Walks only that subtree;
/// returned `TreeEntry.path` values stay relative to `root` so
/// callers see the same shape as `list_tree`.
///
/// When `subtree_abs` points at a regular file, the result is a
/// single-entry vec for that file. When it points at a directory,
/// the directory itself is included followed by its descendants
/// (matching the previous client-side filter `e.path == p ||
/// e.path.starts_with(format!("{p}/"))`). When the path doesn't
/// exist on disk, returns `Ok(vec![])` rather than an error so the
/// `list_files` tool can return an empty listing instead of a hard
/// failure when a model probes a non-existent prefix.
///
/// `LIST_TREE_LIMIT` still applies, in case a misconfigured prefix
/// covers the whole workspace (e.g. the user pointed chan at `~`).
pub fn list_tree_prefix(root: &Path, subtree_abs: &Path) -> Result<Vec<TreeEntry>> {
    list_tree_prefix_cancelable(root, subtree_abs, None)
}

/// [`list_tree_prefix`] that stops at the next walked entry once `cancel` is
/// set, returning [`ChanError::Cancelled`].
pub(crate) fn list_tree_prefix_cancelable(
    root: &Path,
    subtree_abs: &Path,
    cancel: Option<&AtomicBool>,
) -> Result<Vec<TreeEntry>> {
    list_tree_prefix_with_limit(root, subtree_abs, LIST_TREE_LIMIT, cancel)
}

pub(crate) fn list_tree_prefix_with_limit(
    root: &Path,
    subtree_abs: &Path,
    limit: usize,
    cancel: Option<&AtomicBool>,
) -> Result<Vec<TreeEntry>> {
    if !subtree_abs.exists() {
        return Ok(Vec::new());
    }
    // min_depth=0 so the prefix entry itself is included; the
    // legacy client-side filter in chan-llm did the same. Files
    // come back as their single self-entry; directories come back
    // with their own entry plus descendants.
    list_tree_inner(root, subtree_abs, 0, None, limit, cancel)
}

/// Subtree listing governed by one generated scope policy.
pub fn list_tree_prefix_scoped(
    root: &Path,
    subtree_abs: &Path,
    policy: &IndexScopePolicy,
) -> Result<Vec<TreeEntry>> {
    if !subtree_abs.exists() {
        return Ok(Vec::new());
    }
    list_tree_scoped_inner(root, subtree_abs, 0, policy, LIST_TREE_LIMIT, None)
}

fn list_tree_scoped_inner(
    root: &Path,
    walk_from: &Path,
    min_depth: usize,
    policy: &IndexScopePolicy,
    limit: usize,
    cancel: Option<&AtomicBool>,
) -> Result<Vec<TreeEntry>> {
    let iter: Box<dyn Iterator<Item = DirEntry> + '_> = if walk_from == root {
        Box::new(walk_workspace_scoped(root, policy))
    } else {
        #[cfg(any(test, feature = "test-hooks"))]
        crate::workspace::listing_limit_test_hooks::record_walk_built(walk_from);
        let walker = WalkDir::new(walk_from)
            .min_depth(min_depth)
            .follow_links(false)
            .same_file_system(true)
            .into_iter()
            .filter_entry(move |entry| {
                let Ok(rel) = entry.path().strip_prefix(policy.root()) else {
                    return false;
                };
                policy.includes(&rel_path_text(rel), entry.file_type().is_dir())
            })
            .filter_map(|result| match result {
                Ok(entry) => Some(entry),
                Err(error) => {
                    tracing::warn!("walkdir error: {error}");
                    None
                }
            })
            .filter(|entry| {
                let file_type = entry.file_type();
                file_type.is_dir() || file_type.is_file()
            });
        Box::new(walker)
    };
    tree_entries(root, iter, limit, cancel)
}

/// Collect walked entries into tree entries, refusing with
/// `ListingTooLarge` when an entry arrives after `limit` entries are collected.
/// Entries whose metadata read fails are skipped and not counted. Once
/// `cancel` is set, the next entry returns `Cancelled` instead.
fn tree_entries<'a>(
    root: &Path,
    iter: impl Iterator<Item = DirEntry> + 'a,
    limit: usize,
    cancel: Option<&AtomicBool>,
) -> Result<Vec<TreeEntry>> {
    let mut out = Vec::new();
    for entry in iter {
        if cancel.is_some_and(|cancel| cancel.load(Ordering::Relaxed)) {
            return Err(ChanError::Cancelled);
        }
        if out.len() >= limit {
            return Err(ChanError::ListingTooLarge {
                observed: out.len(),
                limit,
            });
        }
        let rel = entry
            .path()
            .strip_prefix(root)
            .map_err(|_| ChanError::PathEscape)?;
        let path_str = rel_path_text(rel);
        let meta = match entry.metadata() {
            Ok(metadata) => metadata,
            Err(error) => {
                tracing::warn!(?path_str, ?error, "metadata failed; skipping");
                continue;
            }
        };
        let mtime = meta
            .modified()
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|duration| duration.as_secs() as i64);
        out.push(TreeEntry {
            path: path_str,
            is_dir: meta.is_dir(),
            mtime,
            size: if meta.is_dir() { 0 } else { meta.len() },
        });
    }
    Ok(out)
}

fn list_tree_inner(
    root: &Path,
    walk_from: &Path,
    min_depth: usize,
    filter: Option<&WalkFilter>,
    limit: usize,
    cancel: Option<&AtomicBool>,
) -> Result<Vec<TreeEntry>> {
    let iter: Box<dyn Iterator<Item = DirEntry>> = if walk_from == root {
        // Same shape the public `walk_workspace` / `walk_workspace_filtered`
        // helpers offer; reuse them so the .git / .chan, reserved-name and
        // special-file filters live in one place.
        match filter {
            Some(f) => Box::new(walk_workspace_filtered(root, f)),
            None => Box::new(walk_workspace(root)),
        }
    } else {
        // Subtree walk. Apply the same entry filter `walk_workspace`
        // applies, with `min_depth` overridden so the prefix entry
        // itself is included for callers that want to see it. When a
        // `WalkFilter` is supplied it also prunes the blocklisted dir
        // basenames at any depth, matching `walk_workspace_filtered`.
        let filter = filter.cloned();
        #[cfg(any(test, feature = "test-hooks"))]
        crate::workspace::listing_limit_test_hooks::record_walk_built(walk_from);
        let walker = WalkDir::new(walk_from)
            .min_depth(min_depth)
            .follow_links(false)
            .same_file_system(true)
            .into_iter()
            .filter_entry(move |e| listing_walk_keeps(e, filter.as_ref()))
            .filter_map(|res| match res {
                Ok(e) => Some(e),
                Err(e) => {
                    tracing::warn!("walkdir error: {e}");
                    None
                }
            })
            .filter(|e| {
                let ft = e.file_type();
                ft.is_dir() || ft.is_file()
            });
        Box::new(walker)
    };
    tree_entries(root, iter, limit, cancel)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::Library;
    use crate::workspace::{
        semantic_write_budget, AtomicWriteKind, WorkspacePath, BINARY_STREAM_CHUNK_SIZE,
    };
    use tempfile::TempDir;

    fn workspace_fixture() -> (TempDir, TempDir, std::sync::Arc<crate::Workspace>) {
        let cfg = TempDir::new().unwrap();
        let root = TempDir::new().unwrap();
        let library = Library::open_at(cfg.path().join("config.toml")).unwrap();
        library.register_workspace(root.path()).unwrap();
        let workspace = library.open_workspace(root.path()).unwrap();
        (cfg, root, workspace)
    }

    #[test]
    fn classify_path_reports_directory_and_regular_file() {
        let tmp = TempDir::new().unwrap();
        std::fs::create_dir(tmp.path().join("notes")).unwrap();
        std::fs::write(tmp.path().join("notes/a.md"), "hello").unwrap();

        let dir = classify_path(tmp.path(), "notes").unwrap();
        assert_eq!(dir.kind, PathKind::Directory);
        assert_eq!(dir.permission, PathPermission::ReadWrite);
        assert_eq!(dir.link_count, 1);

        let file = classify_path(tmp.path(), "notes/a.md").unwrap();
        assert_eq!(file.kind, PathKind::RegularFile);
        assert_eq!(file.permission, PathPermission::ReadWrite);
        assert_eq!(file.link_count, 1);
        assert_eq!(file.target, None);
        assert!(!file.target_escapes_workspace);
    }

    #[cfg(unix)]
    #[test]
    fn classify_path_reports_read_only_permission() {
        use std::os::unix::fs::PermissionsExt;

        // Puts the directory's mode back when the test ends, pass or fail, so
        // that a user who is not root can remove the temp directory.
        struct ModeRestore(std::path::PathBuf, std::fs::Permissions);
        impl Drop for ModeRestore {
            fn drop(&mut self) {
                let _ = std::fs::set_permissions(&self.0, self.1.clone());
            }
        }

        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("locked");
        std::fs::create_dir(&path).unwrap();
        let _restore = ModeRestore(
            path.clone(),
            std::fs::metadata(&path).unwrap().permissions(),
        );
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o555)).unwrap();

        let class = classify_path(tmp.path(), "locked").unwrap();
        assert_eq!(class.kind, PathKind::Directory);
        assert_eq!(class.permission, PathPermission::ReadOnly);
    }

    #[cfg(unix)]
    #[test]
    fn classify_path_reports_symlink_escape() {
        use std::os::unix::fs::symlink;

        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("a.md"), "hello").unwrap();
        symlink("a.md", tmp.path().join("alias.md")).unwrap();
        symlink("/etc/hosts", tmp.path().join("outside.md")).unwrap();

        let inside = classify_path(tmp.path(), "alias.md").unwrap();
        assert_eq!(inside.kind, PathKind::Symlink);
        assert_eq!(inside.target.as_deref(), Some(Path::new("a.md")));
        assert!(!inside.target_escapes_workspace);

        let outside = classify_path(tmp.path(), "outside.md").unwrap();
        assert_eq!(outside.kind, PathKind::Symlink);
        assert!(outside.target_escapes_workspace);
    }

    #[test]
    fn canonicalize_failures_refuse_an_unavailable_workspace_root() {
        let parent = TempDir::new().unwrap();
        let root = parent.path().join("missing-root");
        let target = root.join("inside.md");

        assert!(matches!(
            ensure_parent_inside_root(&root, &target),
            Err(ChanError::NotFound(_))
        ));
        assert!(!target_inside_root(&root, &target));
        assert!(matches!(
            resolve_safe_strict(&root, "inside.md"),
            Err(ChanError::NotFound(_))
        ));
    }

    #[cfg(unix)]
    #[test]
    fn canonicalize_failures_refuse_an_unavailable_path_parent() {
        use std::os::unix::fs::symlink;

        let root = TempDir::new().unwrap();
        symlink("loop", root.path().join("loop")).unwrap();
        let target = root.path().join("loop/inside.md");

        assert!(matches!(
            ensure_parent_inside_root(root.path(), &target),
            Err(ChanError::Io(_))
        ));
        assert!(!target_inside_root(root.path(), &target));

        let root_canon = root.path().canonicalize().unwrap();
        assert!(matches!(
            resolve_safe_strict_canon(root.path(), &root_canon, "loop/inside.md"),
            Err(ChanError::SymlinkEscape(_))
        ));
    }

    #[test]
    fn missing_leaf_uses_its_canonical_existing_parent() {
        let root = TempDir::new().unwrap();
        std::fs::create_dir(root.path().join("notes")).unwrap();
        let target = root.path().join("notes/missing.md");

        ensure_parent_inside_root(root.path(), &target).unwrap();
        assert!(target_inside_root(root.path(), &target));
        assert_eq!(
            resolve_safe_strict(root.path(), "notes/missing.md").unwrap(),
            target
        );
    }

    #[cfg(unix)]
    #[test]
    fn classify_path_reports_hardlink_count() {
        let tmp = TempDir::new().unwrap();
        let original = tmp.path().join("a.md");
        let twin = tmp.path().join("b.md");
        std::fs::write(&original, "hello").unwrap();
        std::fs::hard_link(&original, &twin).unwrap();

        let class = classify_path(tmp.path(), "a.md").unwrap();
        assert_eq!(class.kind, PathKind::RegularFile);
        assert!(
            class.link_count > 1,
            "expected hardlink count, got {class:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn classify_path_reports_fifo_and_socket() {
        use std::os::unix::net::UnixListener;

        let tmp = TempDir::new().unwrap();
        let fifo = tmp.path().join("pipe");
        let status = std::process::Command::new("mkfifo").arg(&fifo).status();
        if matches!(status, Ok(s) if s.success()) {
            let class = classify_path(tmp.path(), "pipe").unwrap();
            assert_eq!(class.kind, PathKind::Fifo);
        }

        let socket = tmp.path().join("sock");
        let _listener = UnixListener::bind(&socket).unwrap();
        let class = classify_path(tmp.path(), "sock").unwrap();
        assert_eq!(class.kind, PathKind::Socket);
    }

    #[cfg(unix)]
    #[test]
    fn classify_abs_reports_device_when_available() {
        let null = Path::new("/dev/null");
        if null.exists() {
            let class = classify_abs(Path::new("/"), null).unwrap();
            assert!(matches!(class.kind, PathKind::CharDevice | PathKind::Other));
        }
    }

    #[test]
    fn atomic_write_creates_dirs() {
        let tmp = TempDir::new().unwrap();
        let p = tmp.path().join("a/b/c.txt");
        atomic_write(&p, b"hello").unwrap();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "hello");
    }

    #[test]
    fn atomic_write_overwrites() {
        let tmp = TempDir::new().unwrap();
        let p = tmp.path().join("x.txt");
        atomic_write(&p, b"v1").unwrap();
        atomic_write(&p, b"v2").unwrap();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "v2");
    }

    #[cfg(unix)]
    #[test]
    fn atomic_write_preserves_mode_across_overwrites() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = TempDir::new().unwrap();
        let p = tmp.path().join("note.md");
        atomic_write(&p, b"v1").unwrap();
        // User chmods to 0644 (a-w for group/world is the typical
        // share setting). The next save must keep that.
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
        atomic_write(&p, b"v2").unwrap();
        let mode = std::fs::metadata(&p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o644, "mode dropped on overwrite");
    }

    /// A staged write keeps the mode its target has when the write commits,
    /// not the mode it had when the body began: a chmod while the body
    /// streams is kept.
    #[cfg(unix)]
    #[test]
    fn a_staged_write_keeps_the_mode_its_target_has_at_the_commit() {
        use std::os::unix::fs::PermissionsExt;
        let root = TempDir::new().unwrap();
        let path = root.path().join("note.md");
        std::fs::write(&path, "before").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let dir =
            cap_std::fs::Dir::open_ambient_dir(root.path(), cap_std::ambient_authority()).unwrap();
        let staged = stage_atomic_stream_in(
            &dir,
            Path::new("note.md"),
            AtomicWriteDestination::Replace,
            AtomicWriteKind::Text,
            1024,
            true,
            |sink| {
                sink.write_chunk(b"after ")?;
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
                sink.write_chunk(b"the chmod")
            },
        )
        .unwrap();
        assert!(
            staged.commit_in(&dir, Publication::Replace).unwrap(),
            "the write commits"
        );
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            (std::fs::read_to_string(&path).unwrap(), format!("{mode:o}")),
            ("after the chmod".to_string(), "600".to_string()),
            "(text, mode) after a chmod while the body streamed"
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn atomic_write_preserves_user_xattr_across_overwrites() {
        let tmp = TempDir::new().unwrap();
        let p = tmp.path().join("note.md");
        atomic_write(&p, b"v1").unwrap();
        // user.* is the unprivileged xattr namespace on Linux and a
        // valid attr on macOS HFS+/APFS. We test against it because
        // it doesn't require any privilege and is supported on the
        // target's standard test filesystem.
        let key = "user.chan.test";
        if let Err(_e) = xattr::set(&p, key, b"hello") {
            // tmpfs / sandboxed CI may reject user.* xattrs; skip.
            return;
        }
        atomic_write(&p, b"v2").unwrap();
        let got = xattr::get(&p, key).unwrap();
        assert_eq!(
            got.as_deref(),
            Some(&b"hello"[..]),
            "xattr lost on overwrite"
        );
    }

    #[test]
    fn atomic_write_failure_leaves_no_temporaries() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let target = dir.join("out");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("keep"), b"kept").unwrap();
        // Renaming a file over a non-empty directory fails on every
        // platform, after the temporary is written and synced.
        let result = atomic_write(&target, b"unpublished");
        assert!(
            result.is_err(),
            "write over a directory unexpectedly published"
        );
        assert_eq!(
            std::fs::read(target.join("keep")).unwrap(),
            b"kept",
            "failed write disturbed the directory's content"
        );
        assert!(
            std::fs::read_dir(dir)
                .unwrap()
                .all(|entry| !is_atomic_write_temp_name(
                    entry.unwrap().file_name().to_str().unwrap_or("")
                )),
            "temporary left behind after failed write"
        );
    }

    /// A reader holding the old file open keeps the old bytes while a fresh
    /// open sees the replacement. The open handle shares delete access, so
    /// the rename replaces the target instead of failing on it.
    #[test]
    fn atomic_write_replaces_a_file_open_by_another_handle() {
        use std::io::Read;

        let tmp = TempDir::new().unwrap();
        let target = tmp.path().join("shared.bin");
        std::fs::write(&target, b"old-bytes").unwrap();
        let mut reader = std::fs::File::open(&target).unwrap();
        atomic_write(&target, b"new-bytes").unwrap();
        let mut old = Vec::new();
        reader.read_to_end(&mut old).unwrap();
        assert_eq!(old, b"old-bytes", "open reader did not keep the old bytes");
        assert_eq!(
            std::fs::read(&target).unwrap(),
            b"new-bytes",
            "fresh open did not see the replacement"
        );
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_TEMPORARY;
            let attributes = std::fs::metadata(&target)
                .expect("stat published file")
                .file_attributes();
            assert_eq!(
                attributes & FILE_ATTRIBUTE_TEMPORARY,
                0,
                "published file kept the temporary attribute"
            );
        }
    }

    #[test]
    fn tree_entries_refuses_with_the_callers_limit() {
        let root = TempDir::new().unwrap();
        for name in ["a.md", "b.md", "c.md"] {
            std::fs::write(root.path().join(name), "x").unwrap();
        }
        let walk = || {
            WalkDir::new(root.path())
                .min_depth(1)
                .into_iter()
                .filter_map(|entry| entry.ok())
        };
        // The bound is the caller's, not `LIST_TREE_LIMIT`.
        let error = tree_entries(root.path(), walk(), 2, None).unwrap_err();
        assert!(
            matches!(
                error,
                ChanError::ListingTooLarge {
                    observed: 2,
                    limit: 2
                }
            ),
            "{error:?}"
        );
        assert_eq!(tree_entries(root.path(), walk(), 3, None).unwrap().len(), 3);
    }

    #[test]
    fn a_cancel_during_the_walk_stops_it_at_the_next_entry() {
        let root = TempDir::new().unwrap();
        for name in ["a.md", "b.md", "c.md", "d.md"] {
            std::fs::write(root.path().join(name), "x").unwrap();
        }
        let cancel = AtomicBool::new(false);
        let mut yielded = 0;
        let walk = WalkDir::new(root.path())
            .min_depth(1)
            .into_iter()
            .filter_map(|entry| entry.ok())
            .inspect(|_| {
                yielded += 1;
                if yielded == 2 {
                    cancel.store(true, std::sync::atomic::Ordering::Relaxed);
                }
            });
        let result = tree_entries(root.path(), walk, LIST_TREE_LIMIT, Some(&cancel));
        assert!(
            matches!(result, Err(ChanError::Cancelled)),
            "a cancelled walk returned {:?}",
            result.as_ref().map(Vec::len)
        );
        assert_eq!(yielded, 2, "the walk read past the cancel");
    }

    #[test]
    fn list_tree_skips_internal_dirs() {
        let tmp = TempDir::new().unwrap();
        std::fs::create_dir_all(tmp.path().join(".chan")).unwrap();
        std::fs::create_dir_all(tmp.path().join(".git/objects")).unwrap();
        std::fs::write(tmp.path().join(".chan/x"), b"").unwrap();
        std::fs::write(tmp.path().join(".git/HEAD"), b"").unwrap();
        std::fs::write(tmp.path().join("note.md"), b"hi").unwrap();
        let tree = list_tree(tmp.path()).unwrap();
        let paths: Vec<_> = tree.iter().map(|e| e.path.as_str()).collect();
        assert!(paths.contains(&"note.md"));
        assert!(!paths.iter().any(|p| p.starts_with(".chan")));
        assert!(!paths.iter().any(|p| p.starts_with(".git")));
    }

    #[test]
    fn list_tree_prefix_walks_only_subtree() {
        let tmp = TempDir::new().unwrap();
        // Layout:
        //   notes/
        //     a.md
        //     deep/b.md
        //   other/c.md
        //   top.md
        std::fs::create_dir_all(tmp.path().join("notes/deep")).unwrap();
        std::fs::create_dir_all(tmp.path().join("other")).unwrap();
        std::fs::write(tmp.path().join("notes/a.md"), b"a").unwrap();
        std::fs::write(tmp.path().join("notes/deep/b.md"), b"b").unwrap();
        std::fs::write(tmp.path().join("other/c.md"), b"c").unwrap();
        std::fs::write(tmp.path().join("top.md"), b"t").unwrap();

        let entries = list_tree_prefix(tmp.path(), &tmp.path().join("notes")).unwrap();
        let paths: Vec<_> = entries.iter().map(|e| e.path.as_str()).collect();
        // The prefix entry itself is included (matches the legacy
        // client-side filter), plus everything under it.
        assert!(paths.contains(&"notes"), "got {paths:?}");
        assert!(paths.contains(&"notes/a.md"));
        assert!(paths.contains(&"notes/deep"));
        assert!(paths.contains(&"notes/deep/b.md"));
        // Nothing outside the subtree leaks in.
        assert!(!paths.iter().any(|p| p.starts_with("other")));
        assert!(!paths.contains(&"top.md"));
    }

    #[test]
    fn list_tree_prefix_returns_single_entry_for_file() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("note.md"), b"hi").unwrap();
        let entries = list_tree_prefix(tmp.path(), &tmp.path().join("note.md")).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].path, "note.md");
        assert!(!entries[0].is_dir);
    }

    #[test]
    fn list_tree_prefix_missing_path_returns_empty() {
        let tmp = TempDir::new().unwrap();
        // The model passes a nonexistent prefix (typo, stale path);
        // we want an empty listing rather than a hard error.
        let entries = list_tree_prefix(tmp.path(), &tmp.path().join("nope")).unwrap();
        assert!(entries.is_empty());
    }

    /// The recursive listing walks, taken while a streamed write holds its
    /// temporary on disk and a create holds its stage directory, leave both
    /// reserved names out at every depth, as the one-level listing does. A
    /// subtree walk asked for a reserved name answers empty, as it does for
    /// `.git`. Other dot names stay listed.
    #[test]
    fn recursive_listing_walks_omit_atomic_write_temporaries() {
        let (_cfg, root, workspace) = workspace_fixture();
        std::fs::create_dir_all(root.path().join("sub/deep")).unwrap();
        for name in [".chan-note", "sub/.hidden", "sub/deep/a.md"] {
            std::fs::write(root.path().join(name), "user").unwrap();
        }
        let sub = cap_std::fs::Dir::open_ambient_dir(
            root.path().join("sub"),
            cap_std::ambient_authority(),
        )
        .unwrap();
        let stage = AtomicWriteStage::new(&sub).unwrap();
        stage.dir().write("payload", b"staged").unwrap();
        let filter = WalkFilter::new([] as [&str; 0]);
        let rel = |entry: DirEntry| rel_path_text(entry.path().strip_prefix(root.path()).unwrap());
        let paths = |tree: Vec<TreeEntry>| -> Vec<String> {
            tree.into_iter().map(|entry| entry.path).collect()
        };
        workspace
            .write_atomic_stream("sub/deep/upload.bin", AtomicWriteKind::Bytes, |sink| {
                sink.write_chunk(b"partial")?;
                let reserved: Vec<String> = WalkDir::new(root.path())
                    .into_iter()
                    .map(|entry| entry.unwrap())
                    .filter(|entry| is_atomic_write_temp_name(&entry.file_name().to_string_lossy()))
                    .map(rel)
                    .collect();
                assert_eq!(
                    reserved.len(),
                    2,
                    "a temporary and a stage on disk: {reserved:?}"
                );
                for (walk, listed) in [
                    ("list_tree", paths(list_tree(root.path()).unwrap())),
                    (
                        "list_tree_filtered",
                        paths(list_tree_filtered(root.path(), &filter).unwrap()),
                    ),
                    (
                        "list_tree_prefix",
                        paths(list_tree_prefix(root.path(), &root.path().join("sub")).unwrap()),
                    ),
                    (
                        "walk_workspace",
                        walk_workspace(root.path()).map(rel).collect(),
                    ),
                ] {
                    assert!(
                        !listed
                            .iter()
                            .any(|path| path.split('/').any(is_atomic_write_temp_name)),
                        "{walk} lists a reserved name: {listed:?}"
                    );
                    for name in ["sub/.hidden", "sub/deep/a.md"] {
                        assert!(listed.iter().any(|path| path == name), "{walk}: {listed:?}");
                    }
                }
                for name in &reserved {
                    assert_eq!(
                        paths(list_tree_prefix(root.path(), &root.path().join(name)).unwrap()),
                        Vec::<String>::new(),
                        "{name}"
                    );
                }
                Ok(())
            })
            .unwrap();
        drop(stage);
        assert!(paths(list_tree(root.path()).unwrap()).contains(&"sub/deep/upload.bin".to_string()));
    }

    #[test]
    fn resolve_safe_rejects_traversal() {
        let tmp = TempDir::new().unwrap();
        assert!(matches!(
            resolve_safe(tmp.path(), "../escape").unwrap_err(),
            ChanError::PathEscape
        ));
        assert!(matches!(
            resolve_safe(tmp.path(), "a/../b").unwrap_err(),
            ChanError::PathEscape
        ));
    }

    #[test]
    fn validate_rel_rejects_nul_in_any_component() {
        for path in ["\0marked.md", "notes/\0marked.md", "notes/marked\0.md"] {
            assert!(matches!(validate_rel(path), Err(ChanError::PathEscape)));
        }
    }

    #[test]
    fn resolve_safe_accepts_normal() {
        let tmp = TempDir::new().unwrap();
        let r = resolve_safe(tmp.path(), "notes/x.md").unwrap();
        assert!(r.starts_with(tmp.path()));
        assert!(r.ends_with("notes/x.md"));
    }

    #[test]
    fn is_editable_text_covers_markdown_and_text() {
        // Markdown-class.
        assert!(is_editable_text("note.md"));
        assert!(is_editable_text("a/b/c.txt"));
        assert!(is_editable_text("README.MD"));
        // Text-class (source / config / shell / well-known
        // basenames). All editable through the UTF-8 gate.
        assert!(is_editable_text("src/main.py"));
        assert!(is_editable_text("Cargo.toml"));
        assert!(is_editable_text("config.yaml"));
        assert!(is_editable_text("script.sh"));
        assert!(is_editable_text(".gitignore"));
        assert!(is_editable_text("Makefile"));
        assert!(is_editable_text("Dockerfile"));
        assert!(is_editable_text("LICENSE"));
        // Non-textual.
        assert!(!is_editable_text("image.png"));
        assert!(!is_editable_text("doc.pdf"));
        assert!(!is_editable_text("archive.zip"));
        assert!(!is_editable_text("song.mp3"));
        assert!(!is_editable_text(""));
    }

    #[test]
    fn is_indexable_text_stays_markdown_only() {
        // Markdown-class is indexable + graph-parsed.
        assert!(is_indexable_text("note.md"));
        assert!(is_indexable_text("a/b/c.txt"));
        assert!(is_indexable_text("README.MD"));
        // Text-class is editable but **not** indexed: avoids
        // `#include` looking like a `#tag` and similar false
        // positives.
        assert!(!is_indexable_text("src/main.py"));
        assert!(!is_indexable_text("Cargo.toml"));
        assert!(!is_indexable_text("Makefile"));
        // Everything else stays excluded.
        assert!(!is_indexable_text("image.png"));
        assert!(!is_indexable_text("doc.pdf"));
        assert!(!is_indexable_text("song.mp3"));
        assert!(!is_indexable_text(""));
    }

    #[test]
    fn is_markdown_file_excludes_plain_text() {
        assert!(is_markdown_file("note.md"));
        assert!(is_markdown_file("README.MD"));
        assert!(!is_markdown_file("notes/notes.txt"));
        assert!(!is_markdown_file("src/main.py"));
        assert!(!is_markdown_file("Cargo.toml"));
        assert!(!is_markdown_file("Makefile"));
        assert!(!is_markdown_file(""));
    }

    #[test]
    fn classify_covers_each_class() {
        // EditableText (markdown-class).
        assert_eq!(classify("note.md"), FileClass::EditableText);
        assert_eq!(classify("a/b/c.txt"), FileClass::EditableText);
        assert_eq!(classify("README.MD"), FileClass::EditableText);
        // Image.
        assert_eq!(classify("img.png"), FileClass::Image);
        assert_eq!(classify("photo.JPG"), FileClass::Image);
        assert_eq!(classify("icon.svg"), FileClass::Image);
        assert_eq!(classify("anim.gif"), FileClass::Image);
        assert_eq!(classify("modern.webp"), FileClass::Image);
        assert_eq!(classify("new.avif"), FileClass::Image);
        // Pdf.
        assert_eq!(classify("doc.pdf"), FileClass::Pdf);
        assert_eq!(classify("paper.PDF"), FileClass::Pdf);
        // Text: source code.
        assert_eq!(classify("script.sh"), FileClass::Text);
        assert_eq!(classify("main.py"), FileClass::Text);
        assert_eq!(classify("lib.rs"), FileClass::Text);
        assert_eq!(classify("App.tsx"), FileClass::Text);
        assert_eq!(classify("server.go"), FileClass::Text);
        // Text: config + data.
        assert_eq!(classify("Cargo.toml"), FileClass::Text);
        assert_eq!(classify("config.yaml"), FileClass::Text);
        assert_eq!(classify("package.json"), FileClass::Text);
        assert_eq!(classify("data.csv"), FileClass::Text);
        assert_eq!(classify("schema.sql"), FileClass::Text);
        // Whiteboard scene: Text so the write gate accepts CREATING a new
        // board (an unknown extension with nothing on disk to sniff would
        // otherwise be refused).
        assert_eq!(classify("board.excalidraw"), FileClass::Text);
        // Text: web / markup.
        assert_eq!(classify("index.html"), FileClass::Text);
        assert_eq!(classify("style.css"), FileClass::Text);
        assert_eq!(classify("readme.rst"), FileClass::Text);
        // Text: well-known basenames (no ext or all-caps).
        assert_eq!(classify("Makefile"), FileClass::Text);
        assert_eq!(classify("notes/Dockerfile"), FileClass::Text);
        assert_eq!(classify("LICENSE"), FileClass::Text);
        assert_eq!(classify("CHANGELOG"), FileClass::Text);
        // Text: dotfiles.
        assert_eq!(classify(".gitignore"), FileClass::Text);
        assert_eq!(classify(".editorconfig"), FileClass::Text);
        // Other: opaque binaries and unknowns.
        assert_eq!(classify("archive.zip"), FileClass::Other);
        assert_eq!(classify("song.mp3"), FileClass::Other);
        assert_eq!(classify("font.ttf"), FileClass::Other);
        assert_eq!(classify(""), FileClass::Other);
        // Case insensitivity for known textual extensions.
        assert_eq!(classify("Main.PY"), FileClass::Text);
        assert_eq!(classify("Build.YAML"), FileClass::Text);
    }

    #[test]
    fn classify_reads_schema_and_hardware_sources_as_text_and_bmp_as_image() {
        // The frontend's path classifier mirrors these arms and
        // `make file-classes-check` holds the two together.
        for ext in [
            "cs", "d", "edn", "f", "f90", "f95", "gql", "graphql", "jl", "jsonc", "odin", "proto",
            "s", "sv", "v", "verilog", "vhd", "vhdl",
        ] {
            assert_eq!(classify(&format!("a.{ext}")), FileClass::Text, "a.{ext}");
        }
        assert_eq!(classify("a.cs"), FileClass::Text);
        assert_eq!(classify("a.proto"), FileClass::Text);
        assert_eq!(classify("a.bmp"), FileClass::Image);
        assert_eq!(classify("Scan.BMP"), FileClass::Image);
    }

    #[test]
    fn looks_like_text_accepts_real_text() {
        assert!(looks_like_text(b""));
        assert!(looks_like_text(b"plain ascii\n"));
        assert!(looks_like_text(
            "alias gs='git status'\nexport EDITOR=vim\n".as_bytes()
        ));
        // Multibyte UTF-8 well inside the sample.
        assert!(looks_like_text(
            "caf\u{e9} \u{1f600} \u{4e2d}\u{6587}".as_bytes()
        ));
    }

    #[test]
    fn looks_like_text_rejects_binary() {
        // A NUL byte is the canonical binary marker.
        assert!(!looks_like_text(b"text then\x00binary"));
        // A PNG header: NUL bytes + non-UTF-8.
        assert!(!looks_like_text(&[
            0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a
        ]));
        // A lone continuation byte is invalid UTF-8 (error_len = Some).
        assert!(!looks_like_text(&[0x80]));
        // Latin-1 bytes that aren't valid UTF-8.
        assert!(!looks_like_text(&[b'a', 0xe9, b'b']));
    }

    #[test]
    fn looks_like_text_tolerates_truncated_trailing_multibyte() {
        // A 3-byte CJK char cut after its first byte at the sample
        // boundary: valid up to the cut, no NUL -> still text.
        let full = "\u{4e2d}".as_bytes(); // 3 bytes
        assert!(looks_like_text(&full[..1]));
        // But a NUL anywhere still wins over the truncation grace.
        assert!(!looks_like_text(&[full[0], 0x00]));
    }

    #[test]
    fn sniff_image_mime_matches_known_signatures() {
        assert_eq!(
            sniff_image_mime(b"\x89PNG\r\n\x1a\nrest"),
            Some("image/png")
        );
        assert_eq!(
            sniff_image_mime(&[0xFF, 0xD8, 0xFF, 0xE0]),
            Some("image/jpeg")
        );
        assert_eq!(sniff_image_mime(b"GIF89a..."), Some("image/gif"));
        assert_eq!(sniff_image_mime(b"GIF87a..."), Some("image/gif"));
        // WEBP is RIFF....WEBP: the size word between the two tags varies.
        assert_eq!(
            sniff_image_mime(b"RIFF\x24\x00\x00\x00WEBPVP8 "),
            Some("image/webp")
        );
    }

    #[test]
    fn sniff_image_mime_rejects_non_images() {
        assert_eq!(sniff_image_mime(b""), None);
        assert_eq!(sniff_image_mime(b"plain text"), None);
        // A truncated or wrong RIFF (no WEBP tag) is not an image.
        assert_eq!(sniff_image_mime(b"RIFF\x24\x00\x00\x00WAVE"), None);
        assert_eq!(sniff_image_mime(b"RIFF"), None);
        // SVG is XML text, not sniffed here.
        assert_eq!(sniff_image_mime(b"<svg xmlns=\"...\">"), None);
    }

    #[test]
    fn ensure_regular_file_accepts_regular() {
        let tmp = TempDir::new().unwrap();
        let p = tmp.path().join("a.md");
        std::fs::write(&p, b"hi").unwrap();
        ensure_regular_file(&p).unwrap();
    }

    #[test]
    fn ensure_regular_file_rejects_directory() {
        let tmp = TempDir::new().unwrap();
        let err = ensure_regular_file(tmp.path()).unwrap_err();
        match err {
            ChanError::SpecialFile { kind, .. } => assert_eq!(kind, "directory"),
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn ensure_regular_file_rejects_symlink() {
        use std::os::unix::fs::symlink;
        let tmp = TempDir::new().unwrap();
        let target = tmp.path().join("real.md");
        let link = tmp.path().join("link.md");
        std::fs::write(&target, b"hi").unwrap();
        symlink(&target, &link).unwrap();
        let err = ensure_regular_file(&link).unwrap_err();
        match err {
            ChanError::SpecialFile { kind, .. } => assert_eq!(kind, "symlink"),
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn ensure_regular_file_rejects_unix_socket() {
        use std::os::unix::net::UnixListener;
        let tmp = TempDir::new().unwrap();
        let sock = tmp.path().join("s");
        let _l = UnixListener::bind(&sock).unwrap();
        let err = ensure_regular_file(&sock).unwrap_err();
        match err {
            ChanError::SpecialFile { kind, .. } => assert_eq!(kind, "socket"),
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn resolve_safe_strict_rejects_midpath_symlink_to_outside() {
        use std::os::unix::fs::symlink;
        let outside = TempDir::new().unwrap();
        let workspace = TempDir::new().unwrap();
        // Backup -> outside dir.
        symlink(outside.path(), workspace.path().join("Backup")).unwrap();
        let err = resolve_safe_strict(workspace.path(), "Backup/today.md").unwrap_err();
        assert!(matches!(err, ChanError::SymlinkEscape(_)));
    }

    #[cfg(unix)]
    #[test]
    fn resolve_safe_strict_allows_symlink_pointing_inside() {
        use std::os::unix::fs::symlink;
        let workspace = TempDir::new().unwrap();
        std::fs::create_dir(workspace.path().join("real")).unwrap();
        // alias -> ./real, both under the workspace. The strict resolve
        // doesn't reject in-workspace symlinks; the per-path lstat gate
        // in Workspace::read_text / write_text is what catches them as
        // a final-component policy.
        symlink("real", workspace.path().join("alias")).unwrap();
        resolve_safe_strict(workspace.path(), "alias/x.md").unwrap();
    }

    #[test]
    fn resolve_safe_strict_passes_normal_path() {
        let tmp = TempDir::new().unwrap();
        std::fs::create_dir(tmp.path().join("notes")).unwrap();
        resolve_safe_strict(tmp.path(), "notes/x.md").unwrap();
    }

    #[test]
    fn walk_workspace_filtered_skips_named_dirs_at_any_depth() {
        // node_modules at the root and again nested under web/ both
        // get pruned: the indexing walker should never descend into
        // them. .git stays hardcoded in the unfiltered walk, so we
        // confirm the filter is additive, not replacing.
        let tmp = TempDir::new().unwrap();
        std::fs::create_dir_all(tmp.path().join("notes")).unwrap();
        std::fs::write(tmp.path().join("notes/a.md"), b"a").unwrap();
        std::fs::create_dir_all(tmp.path().join("node_modules/pkg")).unwrap();
        std::fs::write(tmp.path().join("node_modules/pkg/README.md"), b"junk").unwrap();
        std::fs::create_dir_all(tmp.path().join("web/node_modules/x")).unwrap();
        std::fs::write(tmp.path().join("web/node_modules/x/README.md"), b"junk").unwrap();
        std::fs::create_dir_all(tmp.path().join(".git")).unwrap();
        std::fs::write(tmp.path().join(".git/HEAD"), b"junk").unwrap();
        let filter = WalkFilter::new(["node_modules"]);
        let names: Vec<_> = walk_workspace_filtered(tmp.path(), &filter)
            .map(|e| rel_path_text(e.path().strip_prefix(tmp.path()).unwrap()))
            .collect();
        assert!(names.iter().any(|n| n == "notes/a.md"));
        assert!(!names.iter().any(|n| n.contains("node_modules")));
        assert!(!names.iter().any(|n| n.contains(".git")));
    }

    #[test]
    fn scoped_walk_only_descends_configured_dir_targeted_by_negation() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join(".gitignore"), "!/vendor/keep.md\n").unwrap();
        for path in [
            "vendor/keep.md",
            "vendor/drop.md",
            "target/deep/noise.md",
            "notes/visible.md",
        ] {
            let path = tmp.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, b"x").unwrap();
        }
        let policy = IndexScopePolicy::new(
            tmp.path().to_path_buf(),
            crate::WorkspaceGeneration::INITIAL,
            WalkFilter::new(["target", "vendor"]),
        )
        .unwrap();

        let paths: Vec<String> = walk_workspace_scoped(tmp.path(), &policy)
            .map(|entry| rel_path_text(entry.path().strip_prefix(tmp.path()).unwrap()))
            .collect();

        assert!(paths.iter().any(|path| path == "vendor/keep.md"));
        assert!(
            !paths.iter().any(|path| path.starts_with("target/")),
            "vendor-specific negation widened unrelated configured target/: {paths:?}"
        );
    }

    #[test]
    fn scoped_walk_prunes_when_the_negation_prefix_is_escaped() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join(".gitignore"), "!/vendor\\ libs/keep.md\n").unwrap();
        for path in [
            "vendor libs/keep.md",
            "target/deep/noise.md",
            "notes/visible.md",
        ] {
            let path = tmp.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, b"x").unwrap();
        }
        let policy = IndexScopePolicy::new(
            tmp.path().to_path_buf(),
            crate::WorkspaceGeneration::INITIAL,
            WalkFilter::new(["target", "vendor libs"]),
        )
        .unwrap();

        let paths: Vec<String> = walk_workspace_scoped(tmp.path(), &policy)
            .map(|entry| rel_path_text(entry.path().strip_prefix(tmp.path()).unwrap()))
            .collect();

        assert!(paths.iter().any(|path| path == "vendor libs/keep.md"));
        assert!(
            !paths.iter().any(|path| path.starts_with("target/")),
            "escaped negation prefix widened unrelated configured target/: {paths:?}"
        );
    }

    #[test]
    fn scoped_walk_descends_for_basename_negation_that_applies_anywhere() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join(".gitignore"), "!keep.md\n").unwrap();
        std::fs::create_dir_all(tmp.path().join("vendor")).unwrap();
        std::fs::write(tmp.path().join("vendor/keep.md"), b"x").unwrap();
        let policy = IndexScopePolicy::new(
            tmp.path().to_path_buf(),
            crate::WorkspaceGeneration::INITIAL,
            WalkFilter::new(["vendor"]),
        )
        .unwrap();

        let paths: Vec<String> = walk_workspace_scoped(tmp.path(), &policy)
            .map(|entry| rel_path_text(entry.path().strip_prefix(tmp.path()).unwrap()))
            .collect();

        assert!(paths.iter().any(|path| path == "vendor/keep.md"));
    }

    #[test]
    fn scoped_walk_descends_for_unanchored_directory_negation() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join(".gitignore"), "!keep/\n").unwrap();
        std::fs::create_dir_all(tmp.path().join("vendor/keep")).unwrap();
        std::fs::write(tmp.path().join("vendor/keep/file.md"), b"x").unwrap();
        let policy = IndexScopePolicy::new(
            tmp.path().to_path_buf(),
            crate::WorkspaceGeneration::INITIAL,
            WalkFilter::new(["vendor"]),
        )
        .unwrap();

        let paths: Vec<String> = walk_workspace_scoped(tmp.path(), &policy)
            .map(|entry| rel_path_text(entry.path().strip_prefix(tmp.path()).unwrap()))
            .collect();

        assert!(
            paths.iter().any(|path| path == "vendor/keep/file.md"),
            "unanchored directory negation should widen configured pruning: {paths:?}"
        );
    }

    #[test]
    fn directory_negation_prefix_distinguishes_leading_anchor() {
        let base = Path::new("workspace");
        assert_eq!(
            gitignore_whitelist_prefix(base, "!keep/"),
            Some(base.to_path_buf())
        );
        assert_eq!(
            gitignore_whitelist_prefix(base, "!/keep/"),
            Some(base.join("keep"))
        );
    }

    #[test]
    fn escaped_literal_component_still_extends_prefix() {
        let base = Path::new("workspace");
        assert_eq!(
            gitignore_whitelist_prefix(base, r"!/vendor\ libs/keep.md"),
            Some(base.join("vendor libs").join("keep.md"))
        );
        assert_eq!(
            gitignore_whitelist_prefix(base, r"!/vendor\"),
            Some(base.to_path_buf())
        );
        assert_eq!(
            gitignore_whitelist_prefix(base, "!/ven*dor/keep.md"),
            Some(base.to_path_buf())
        );
    }

    #[test]
    fn walk_filter_is_case_insensitive_on_dir_basename() {
        // Same dir name with different casing matches the filter.
        // Defensive: macOS' default volume is case-insensitive, so a
        // user-visible "Node_Modules" should not slip through.
        let tmp = TempDir::new().unwrap();
        std::fs::create_dir_all(tmp.path().join("Node_Modules/pkg")).unwrap();
        std::fs::write(tmp.path().join("Node_Modules/pkg/README.md"), b"junk").unwrap();
        let filter = WalkFilter::new(["node_modules"]);
        let count = walk_workspace_filtered(tmp.path(), &filter)
            .filter(|e| e.file_type().is_file())
            .count();
        assert_eq!(count, 0);
    }

    #[cfg(unix)]
    #[test]
    fn walk_workspace_drops_symlinks_and_special_files() {
        use std::os::unix::fs::symlink;
        use std::os::unix::net::UnixListener;
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("note.md"), b"hi").unwrap();
        symlink("note.md", tmp.path().join("alias.md")).unwrap();
        let _l = UnixListener::bind(tmp.path().join("sock")).unwrap();
        let names: Vec<_> = walk_workspace(tmp.path())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert!(names.contains(&"note.md".to_string()));
        assert!(!names.contains(&"alias.md".to_string()));
        assert!(!names.contains(&"sock".to_string()));
    }

    #[test]
    fn semantic_write_budget_keeps_legacy_text_editable_without_growth() {
        assert_eq!(semantic_write_budget(None), crate::TEXT_WRITE_LIMIT);
        assert_eq!(
            semantic_write_budget(Some(crate::TEXT_WRITE_LIMIT - 1)),
            crate::TEXT_WRITE_LIMIT
        );
        assert_eq!(
            semantic_write_budget(Some(crate::TEXT_WRITE_LIMIT + 1)),
            crate::TEXT_WRITE_LIMIT + 1
        );
    }

    #[test]
    #[cfg(unix)]
    fn read_link_contents_keeps_targets_inert_and_sandboxed() {
        let (_cfg, root, workspace) = workspace_fixture();
        let outside = TempDir::new().unwrap();
        let target = outside.path().join("missing");
        std::os::unix::fs::symlink(&target, root.path().join("link")).unwrap();
        assert_eq!(workspace.read_link_contents("link").unwrap(), target);
        assert!(workspace.read("link").is_err());
        assert!(matches!(
            workspace.read_link_contents("../escape"),
            Err(ChanError::PathEscape)
        ));
        workspace.write_bytes("regular.txt", b"ordinary").unwrap();
        assert!(workspace.read_link_contents("regular.txt").is_err());
    }

    #[test]
    fn exclusive_byte_publication_never_replaces_an_existing_file() {
        let root = TempDir::new().unwrap();
        let dir =
            cap_std::fs::Dir::open_ambient_dir(root.path(), cap_std::ambient_authority()).unwrap();
        atomic_create_in(&dir, Path::new("image.png"), b"first", 64, false).unwrap();
        let error =
            atomic_create_in(&dir, Path::new("image.png"), b"second", 64, false).unwrap_err();
        assert!(matches!(error, ChanError::PathAlreadyExists(_)));
        assert_eq!(
            std::fs::read(root.path().join("image.png")).unwrap(),
            b"first"
        );
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
    }

    #[test]
    fn exclusive_byte_publication_cleans_up_invalid_or_oversized_payloads() {
        let root = TempDir::new().unwrap();
        let dir =
            cap_std::fs::Dir::open_ambient_dir(root.path(), cap_std::ambient_authority()).unwrap();
        assert!(atomic_create_in(&dir, Path::new("bad.md"), &[0xff], 64, true).is_err());
        assert!(matches!(
            atomic_create_in(&dir, Path::new("large.png"), b"123", 2, false),
            Err(ChanError::WriteTooLarge { .. })
        ));
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
    }

    #[test]
    fn create_bytes_keeps_the_workspace_sandbox_and_text_gate() {
        let (_cfg, root, workspace) = workspace_fixture();
        assert!(matches!(
            workspace.create_bytes("../escape.png", b"bytes"),
            Err(ChanError::PathEscape)
        ));
        assert!(workspace.create_bytes("bad.md", &[0xff]).is_err());
        workspace.create_dir("occupied").unwrap();
        assert!(matches!(
            workspace.create_bytes("occupied", b"bytes"),
            Err(ChanError::PathAlreadyExists(_))
        ));
        workspace.create_bytes("images/one.png", b"first").unwrap();
        assert!(matches!(
            workspace.create_bytes("images/one.png", b"second"),
            Err(ChanError::PathAlreadyExists(_))
        ));
        assert_eq!(workspace.read("images/one.png").unwrap(), b"first");
        assert_eq!(
            std::fs::read_dir(root.path().join("images"))
                .unwrap()
                .count(),
            1
        );
    }

    #[test]
    fn atomic_stream_limit_error_leaves_no_target_or_temp() {
        let (_cfg, root, workspace) = workspace_fixture();
        let too_large = vec![b'x'; semantic_write_budget(None) as usize + 1];

        let err = workspace
            .write_atomic_stream("too-large.md", AtomicWriteKind::Text, |sink| {
                sink.write_chunk(&too_large)
            })
            .unwrap_err();

        assert!(matches!(err, ChanError::WriteTooLarge { kind: "text", .. }));
        assert!(!root.path().join("too-large.md").exists());
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
    }

    /// A staged write publishes nothing until its commit, which may run on
    /// another thread: the target keeps its text meanwhile, and the commit
    /// renames the temporary over it.
    #[test]
    fn a_staged_stream_publishes_only_at_its_commit() {
        let (_cfg, root, workspace) = workspace_fixture();
        std::fs::create_dir(root.path().join("notes")).unwrap();
        std::fs::write(root.path().join("notes/a.md"), "old").unwrap();
        let staged = workspace
            .stage_atomic_stream("notes/a.md", AtomicWriteKind::Text, |sink| {
                sink.write_chunk(b"new")
            })
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(root.path().join("notes/a.md")).unwrap(),
            "old"
        );
        let committed = std::thread::spawn({
            let workspace = std::sync::Arc::clone(&workspace);
            move || workspace.commit_staged(staged)
        })
        .join()
        .unwrap()
        .unwrap();
        assert_eq!(committed.size, 3);
        assert_eq!(
            std::fs::read_to_string(root.path().join("notes/a.md")).unwrap(),
            "new"
        );
        assert_eq!(
            std::fs::read_dir(root.path().join("notes"))
                .unwrap()
                .count(),
            1
        );
    }

    /// A staged write that is dropped, or whose feed fails, leaves the
    /// target as it was and no temporary.
    #[test]
    fn a_staged_stream_dropped_or_refused_leaves_the_target_and_no_temp() {
        let (_cfg, root, workspace) = workspace_fixture();
        std::fs::write(root.path().join("a.md"), "old").unwrap();
        let staged = workspace
            .stage_atomic_stream("a.md", AtomicWriteKind::Text, |sink| {
                sink.write_chunk(b"new")
            })
            .unwrap();
        drop(staged);
        let err = workspace
            .stage_atomic_stream("a.md", AtomicWriteKind::Text, |sink| {
                sink.write_chunk(b"partial")?;
                Err(ChanError::Cancelled)
            })
            .unwrap_err();
        assert!(matches!(err, ChanError::Cancelled));
        assert_eq!(
            std::fs::read_to_string(root.path().join("a.md")).unwrap(),
            "old"
        );
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
    }

    /// A staged write committed create-only takes its name only where
    /// nothing has it: a file another program put at the path after the
    /// body was staged keeps its name and its bytes, the commit is the write
    /// conflict naming that file's time, and no temporary is left. With
    /// nothing at the path, the same commit publishes the file.
    #[test]
    fn a_create_only_commit_keeps_a_file_put_at_its_path_after_staging() {
        let (_cfg, root, workspace) = workspace_fixture();
        let staged = workspace
            .stage_atomic_stream("taken.md", AtomicWriteKind::Text, |sink| {
                sink.write_chunk(b"mine")
            })
            .unwrap();
        std::fs::write(root.path().join("taken.md"), "theirs").unwrap();
        let theirs = workspace.stat("taken.md").unwrap().mtime_ns;
        let refused = match workspace.commit_staged_create_only(staged) {
            Err(ChanError::WriteConflict { current_mtime_ns }) => Ok(current_mtime_ns),
            other => Err(format!("{other:?}")),
        };
        let free = workspace
            .stage_atomic_stream("free.md", AtomicWriteKind::Text, |sink| {
                sink.write_chunk(b"mine")
            })
            .unwrap();
        let created = workspace
            .commit_staged_create_only(free)
            .map(|stat| stat.size)
            .map_err(|error| error.to_string());
        assert_eq!(
            (
                refused,
                std::fs::read_to_string(root.path().join("taken.md")).unwrap(),
                created,
                std::fs::read_to_string(root.path().join("free.md")).unwrap(),
                std::fs::read_dir(root.path()).unwrap().count(),
            ),
            (
                Ok(theirs),
                "theirs".to_string(),
                Ok(4),
                "mine".to_string(),
                2
            ),
            "(the taken path's commit, its file, the free path's commit, its file, the entries)"
        );
    }

    /// A compare-and-swap write that expects no file creates one only where
    /// none is: a file another program puts at the path after the write's
    /// last look and before its rename keeps its name and its bytes, the
    /// write is the conflict naming that file's time, and no temporary is
    /// left.
    #[test]
    fn a_write_expecting_no_file_never_replaces_one_put_there_before_its_rename() {
        let (_cfg, root, workspace) = workspace_fixture();
        let file = root.path().join("a.md");
        let _hook =
            crate::workspace::cas_write_hooks::before_publish(&workspace.root().join("a.md"), {
                let file = file.clone();
                move || std::fs::write(&file, "theirs").unwrap()
            });
        let written = match workspace.write_text_if_unchanged("a.md", None, None, "mine") {
            Err(ChanError::WriteConflict { current_mtime_ns }) => Ok(current_mtime_ns),
            other => Err(format!("{other:?}")),
        };
        assert_eq!(
            (
                written,
                std::fs::read_to_string(&file).unwrap(),
                std::fs::read_dir(root.path()).unwrap().count(),
            ),
            (
                Ok(workspace.stat("a.md").unwrap().mtime_ns),
                "theirs".to_string(),
                1
            ),
            "(the write, the file, the entries)"
        );
    }

    #[test]
    fn atomic_stream_feed_error_leaves_no_target_or_temp() {
        let (_cfg, root, workspace) = workspace_fixture();

        let err = workspace
            .write_atomic_stream("cancelled.bin", AtomicWriteKind::Bytes, |sink| {
                sink.write_chunk(b"partial")?;
                Err(ChanError::Cancelled)
            })
            .unwrap_err();

        assert!(matches!(err, ChanError::Cancelled));
        assert!(!root.path().join("cancelled.bin").exists());
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
    }

    #[test]
    fn atomic_text_stream_accepts_split_utf8_code_point() {
        let (_cfg, _root, workspace) = workspace_fixture();
        let body = "a\u{20ac}z".as_bytes();

        let stat = workspace
            .write_atomic_stream("split.md", AtomicWriteKind::Text, |sink| {
                sink.write_chunk(&body[..2])?;
                sink.write_chunk(&body[2..])?;
                Ok(())
            })
            .unwrap();

        assert_eq!(stat.size, body.len() as u64);
        assert_eq!(workspace.read_text("split.md").unwrap(), "a\u{20ac}z");
    }

    #[test]
    fn bounded_binary_reader_emits_fixed_size_chunks() {
        let (_cfg, root, workspace) = workspace_fixture();
        let size = BINARY_STREAM_CHUNK_SIZE * 2 + 17;
        std::fs::write(root.path().join("large.bin"), vec![0x5a; size]).unwrap();

        let mut reader = workspace.read_bytes_bounded("large.bin").unwrap();
        assert_eq!(reader.stat().size, size as u64);
        let chunks: Vec<Vec<u8>> = reader.by_ref().collect::<crate::Result<_>>().unwrap();

        assert_eq!(
            chunks.iter().map(Vec::len).collect::<Vec<_>>(),
            vec![BINARY_STREAM_CHUNK_SIZE, BINARY_STREAM_CHUNK_SIZE, 17]
        );
        assert!(chunks
            .iter()
            .all(|chunk| chunk.len() <= BINARY_STREAM_CHUNK_SIZE));
    }

    #[test]
    fn bounded_slice_reader_is_byte_exact_and_reports_its_window() {
        let (_cfg, root, workspace) = workspace_fixture();
        // Position-dependent pattern: any off-by-one in seek or clamp
        // produces bytes that cannot match the expected slice.
        let source: Vec<u8> = (0..BINARY_STREAM_CHUNK_SIZE * 2 + 311)
            .map(|i| (i % 251) as u8)
            .collect();
        std::fs::write(root.path().join("sliced.bin"), &source).unwrap();

        let start = BINARY_STREAM_CHUNK_SIZE as u64 - 7;
        let len = BINARY_STREAM_CHUNK_SIZE as u64 + 19;
        let mut reader = workspace
            .read_bytes_bounded_slice("sliced.bin", start, len)
            .unwrap();
        assert_eq!(reader.stat().size, source.len() as u64);
        assert_eq!(reader.slice(), (start, len));

        let streamed: Vec<u8> = reader
            .by_ref()
            .collect::<crate::Result<Vec<_>>>()
            .unwrap()
            .concat();
        assert_eq!(
            streamed,
            source[start as usize..(start + len) as usize],
            "slice reader must stream exactly the requested window"
        );
    }

    #[test]
    fn bounded_slice_reader_clamps_past_eof_windows() {
        let (_cfg, root, workspace) = workspace_fixture();
        let source: Vec<u8> = (0..1024).map(|i| (i % 251) as u8).collect();
        std::fs::write(root.path().join("clamped.bin"), &source).unwrap();

        // Tail window with an oversized length clamps to EOF.
        let mut tail = workspace
            .read_bytes_bounded_slice("clamped.bin", 1000, u64::MAX)
            .unwrap();
        assert_eq!(tail.slice(), (1000, 24));
        let streamed: Vec<u8> = tail
            .by_ref()
            .collect::<crate::Result<Vec<_>>>()
            .unwrap()
            .concat();
        assert_eq!(streamed, source[1000..]);

        // Start past EOF clamps to an empty window and streams nothing.
        let mut empty = workspace
            .read_bytes_bounded_slice("clamped.bin", 4096, 10)
            .unwrap();
        assert_eq!(empty.slice(), (1024, 0));
        assert_eq!(empty.by_ref().count(), 0);
    }

    #[test]
    fn bounded_reader_reads_lazily_instead_of_buffering_ahead() {
        // Reads happen on the caller's thread. Truncating after open but before the first pull must report the shortfall instead of returning buffered bytes.
        let (_cfg, root, workspace) = workspace_fixture();
        let size = BINARY_STREAM_CHUNK_SIZE * 4;
        let path = root.path().join("lazy.bin");
        std::fs::write(&path, vec![0x5a; size]).unwrap();

        let mut reader = workspace.read_bytes_bounded("lazy.bin").unwrap();
        assert_eq!(reader.slice(), (0, size as u64));

        // Nothing has been pulled yet, so nothing has been read yet.
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(0)
            .unwrap();

        match reader.next() {
            Some(Err(ChanError::Io(message))) => assert!(
                message.contains("file shortened during bounded read"),
                "unexpected error: {message}"
            ),
            other => panic!("a lazy reader must observe the truncation, got {other:?}"),
        }
    }

    #[test]
    fn workspace_path_classification_and_writability_share_one_stat_shape() {
        let (_cfg, root, workspace) = workspace_fixture();
        assert!(matches!(
            workspace.classify_workspace_path("new.md").unwrap(),
            WorkspacePath::Missing
        ));

        std::fs::write(root.path().join("note.md"), "hello").unwrap();
        std::fs::create_dir(root.path().join("notes")).unwrap();

        let regular = workspace.classify_workspace_path("note.md").unwrap();
        let stat = match regular {
            WorkspacePath::Regular(stat) => stat,
            other => panic!("expected regular file, got {other:?}"),
        };
        assert_eq!(stat.size, 5);
        assert_eq!(
            workspace.ensure_writable("note.md").unwrap().stat,
            Some(stat)
        );
        assert_eq!(workspace.ensure_writable("new.md").unwrap().stat, None);
        assert!(matches!(
            workspace.classify_workspace_path("notes").unwrap(),
            WorkspacePath::Directory(_)
        ));
        assert!(matches!(
            workspace.ensure_writable("notes").unwrap_err(),
            ChanError::SpecialFile { .. }
        ));
        assert!(matches!(
            workspace.classify_workspace_path("../escape").unwrap_err(),
            ChanError::PathEscape
        ));
    }

    /// On Unix `\` is an ordinary character of a name, so a file may be
    /// called `a\b.md`. Every surface carries it as that name: one that sent
    /// `a/b.md` would name a different file, which no store could read.
    #[cfg(unix)]
    mod backslash_name {
        use super::*;
        use crate::workspace::SearchOpts;

        const ROOT_NAME: &str = "a\\b.md";
        const NESTED_NAME: &str = "dir/a\\b.md";
        /// A real file at the path the rewritten spelling would name.
        const TWIN_NAME: &str = "a/b.md";

        fn fixture() -> (TempDir, TempDir, std::sync::Arc<crate::Workspace>) {
            let (cfg, root, workspace) = workspace_fixture();
            std::fs::write(root.path().join(ROOT_NAME), "# Root\n\nrootslashword\n").unwrap();
            std::fs::create_dir(root.path().join("dir")).unwrap();
            std::fs::write(
                root.path().join(NESTED_NAME),
                "# Nested\n\nnestedslashword\n",
            )
            .unwrap();
            (cfg, root, workspace)
        }

        fn add_twin(root: &Path) {
            std::fs::create_dir(root.join("a")).unwrap();
            std::fs::write(root.join(TWIN_NAME), "# Twin\n\ntwinword\n").unwrap();
        }

        fn file_paths(entries: &[TreeEntry]) -> Vec<String> {
            let mut paths: Vec<String> = entries
                .iter()
                .filter(|entry| !entry.is_dir)
                .map(|entry| entry.path.clone())
                .collect();
            paths.sort();
            paths
        }

        fn hits(workspace: &crate::Workspace, word: &str) -> Vec<String> {
            let opts = SearchOpts {
                mode: crate::SearchMode::Bm25,
                ..SearchOpts::default()
            };
            let mut paths: Vec<String> = workspace
                .search(word, &opts)
                .unwrap()
                .hits
                .into_iter()
                .map(|hit| hit.path)
                .collect();
            paths.sort();
            paths.dedup();
            paths
        }

        #[test]
        fn a_backslash_name_walks_as_itself() {
            let (_cfg, _root, workspace) = fixture();
            let listed: Vec<String> = workspace
                .list("dir")
                .unwrap()
                .into_iter()
                .map(|entry| entry.name)
                .collect();
            assert_eq!(listed, ["a\\b.md"], "one-level listing");

            for (surface, tree) in [
                ("tree", workspace.list_tree().unwrap()),
                (
                    "scoped tree",
                    workspace.list_tree_filtered_unified().unwrap(),
                ),
            ] {
                assert_eq!(file_paths(&tree), [ROOT_NAME, NESTED_NAME], "{surface}");
            }
            for (surface, tree) in [
                (
                    "prefix tree",
                    workspace.list_tree_prefix_unified("dir").unwrap(),
                ),
                (
                    "scoped prefix tree",
                    workspace.list_tree_prefix_filtered_unified("dir").unwrap(),
                ),
            ] {
                assert_eq!(file_paths(&tree), [NESTED_NAME], "{surface}");
            }
        }

        #[test]
        fn a_backslash_name_is_searched_as_itself() {
            let (_cfg, _root, workspace) = fixture();
            workspace.reindex(None).unwrap();
            assert_eq!(hits(&workspace, "rootslashword"), [ROOT_NAME]);
            assert_eq!(hits(&workspace, "nestedslashword"), [NESTED_NAME]);
            let mut indexed = workspace.indexed_paths().unwrap();
            indexed.sort();
            assert_eq!(indexed, [ROOT_NAME, NESTED_NAME]);
        }

        #[test]
        fn a_backslash_name_is_graphed_as_itself() {
            let (_cfg, _root, workspace) = fixture();
            workspace.reindex(None).unwrap();
            assert_eq!(
                workspace.graph().unwrap().files().unwrap(),
                [ROOT_NAME, NESTED_NAME]
            );
        }

        #[test]
        fn reconcile_indexes_a_backslash_name_beside_its_slash_twin() {
            let (_cfg, root, workspace) = fixture();
            add_twin(root.path());
            let report = workspace.reconcile().unwrap();
            assert_eq!(report.failed, Vec::<String>::new(), "failed");
            assert_eq!(report.upserted, [TWIN_NAME, ROOT_NAME, NESTED_NAME]);
            assert_eq!(hits(&workspace, "twinword"), [TWIN_NAME]);
            assert_eq!(hits(&workspace, "rootslashword"), [ROOT_NAME]);
            assert_eq!(
                workspace.graph().unwrap().files().unwrap(),
                [TWIN_NAME, ROOT_NAME, NESTED_NAME]
            );
        }

        #[test]
        fn a_backslash_name_is_reported_as_itself() {
            let (_cfg, _root, workspace) = fixture();
            let mut reported: Vec<String> = workspace
                .report()
                .unwrap()
                .files
                .into_iter()
                .map(|file| file.path)
                .collect();
            reported.sort();
            assert_eq!(reported, [ROOT_NAME, NESTED_NAME]);
        }

        /// An excluded directory `a` excludes what is inside a directory
        /// named `a`, never a file whose own name starts `a\`.
        #[test]
        fn scope_policy_reads_a_backslash_name_as_one_name() {
            let (_cfg, _root, workspace) = fixture();
            workspace.set_excluded_dirs(vec!["a".to_string()]).unwrap();

            assert_eq!(
                file_paths(&workspace.list_tree_filtered_unified().unwrap()),
                [ROOT_NAME, NESTED_NAME],
                "scoped tree"
            );
            assert_eq!(
                file_paths(&workspace.list_tree_prefix_filtered_unified("dir").unwrap()),
                [NESTED_NAME],
                "scoped prefix tree"
            );
            let bootstrap = workspace.bootstrap().unwrap();
            let names: Vec<&str> = bootstrap.files.iter().map(|f| f.name.as_str()).collect();
            assert_eq!(names, [ROOT_NAME], "bootstrap files");
            let dir = bootstrap.dirs.iter().find(|d| d.name == "dir").unwrap();
            assert_eq!(dir.subtree.files, 1, "bootstrap subtree of dir");
            let mut reported: Vec<String> = workspace
                .report()
                .unwrap()
                .files
                .into_iter()
                .map(|file| file.path)
                .collect();
            reported.sort();
            assert_eq!(reported, [ROOT_NAME, NESTED_NAME], "report");
        }

        #[test]
        fn removing_a_backslash_name_keeps_its_slash_twin() {
            let (_cfg, root, workspace) = fixture();
            add_twin(root.path());
            workspace.reconcile().unwrap();
            workspace.remove(ROOT_NAME).unwrap();
            assert_eq!(hits(&workspace, "twinword"), [TWIN_NAME]);
            assert!(workspace
                .graph()
                .unwrap()
                .files()
                .unwrap()
                .contains(&TWIN_NAME.to_string()));
        }

        #[test]
        fn a_backslash_directory_moves_into_its_slash_twin() {
            let (_cfg, root, workspace) = fixture();
            std::fs::create_dir(root.path().join("x\\y")).unwrap();
            std::fs::write(root.path().join("x\\y/f.md"), "f").unwrap();
            std::fs::create_dir_all(root.path().join("x/y/z")).unwrap();
            let moved = workspace.rename("x\\y", "x/y/z/x\\y");
            assert!(moved.is_ok(), "{moved:?}");
            assert!(root.path().join("x/y/z/x\\y/f.md").is_file());
        }

        #[test]
        fn a_standalone_start_directory_keeps_a_backslash_name() {
            let root = TempDir::new().unwrap();
            let start = root.path().join("a\\b");
            std::fs::create_dir(&start).unwrap();
            let mini = crate::MiniWorkspace::open(root.path(), &start, 1024).unwrap();
            assert_eq!(mini.start_rel(), "a\\b");
        }

        #[test]
        fn promoting_a_draft_reports_a_backslash_target_as_itself() {
            let (_cfg, root, workspace) = workspace_fixture();
            let draft = workspace.create_draft_dir("untitled-1").unwrap();
            std::fs::write(draft.abs.join("draft.md"), b"# hello\n").unwrap();
            let report = workspace.promote_draft("untitled-1", ROOT_NAME).unwrap();
            assert_eq!(report.target_path, ROOT_NAME);
            assert!(root.path().join(ROOT_NAME).is_file());
        }
    }
}

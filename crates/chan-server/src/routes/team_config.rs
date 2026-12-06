//! Team Work config, persisted INSIDE the workspace.
//!
//! Backs the Team Work dialog's New/Load flow. The dialog persists
//! its full state under a user-chosen workspace-RELATIVE directory
//! `{dir}/` (e.g. `new-team-1` or `teams/alpha`). The on-disk layout
//! is:
//!
//! ```text
//! {dir}/
//!   config.toml   the TeamConfig (users may hand-edit; revalidated
//!                 on every reload)
//!   bootstrap.md  generated team-wide process doc (tool-owned;
//!                 regenerated from config.toml on every write except
//!                 a load's (the dialog, a `load --script`
//!                 script), which keeps an existing one)
//!   tasks/        task-{from}-{to}-{n}.md  (owned by `to`, append-only)
//!   journals/     journal-{member}.md      (owned by each member)
//!   followups/    followup-{from}-{to}-{n}.md (owned by `to`)
//! ```
//!
//! A `load --script` script writes `config.toml` and `bootstrap.md` only where each is missing, preserving existing files byte for byte. A `new --script` script writes both from the supplied config and brief. The dialog keeps an existing config when its loaded form is unchanged; edited Loads save the modeled config. Every dialog Load keeps an existing bootstrap.
//!
//! Route file I/O goes through `Workspace::{read_text,write_text,create_bytes,create_dir}`, so the team config lives inside the same sandbox and atomic-write contract as notes content. `config.toml` and the generated `.md` both pass the editable-text gate. The team's `.md` docs are indexed and graphed like other workspace content. Generated scripts write files directly through the shell.

use std::path::Path;
use std::sync::Arc;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use chan_workspace::paths::strip_verbatim_prefix;
use chan_workspace::{ChanError, Member, TeamConfig};
use serde::Deserialize;

use crate::error::{err, err_state};
use crate::extract::Json;
use crate::routes::run_blocking;
use crate::state::AppState;

/// `POST /api/team-config/read` body. `dir` is workspace-relative.
#[derive(Deserialize)]
pub struct ReadTeamConfigPayload {
    pub dir: String,
}

/// `POST /api/team-config/write` body. `dir` is workspace-relative;
/// `config` mirrors the SPA's `TeamConfigWire` shape 1:1 (it IS
/// `chan_workspace::TeamConfig`). `brief_content` is the optional brief
/// folded verbatim into the generated `bootstrap.md` (the dialog reads the
/// file client-side and sends its text, mirroring the CLI's `--brief`).
/// `keep_bootstrap` leaves an existing `bootstrap.md` as it is: the dialog's
/// Load keeps a team's bootstrap, which may carry a brief or hand edits that
/// a regenerate would drop.
/// `keep_config` leaves an existing `config.toml` byte for byte when the
/// dialog's loaded form is unchanged. Missing files are still created.
#[derive(Deserialize)]
pub struct WriteTeamConfigPayload {
    pub dir: String,
    pub config: TeamConfig,
    #[serde(default)]
    pub brief_content: Option<String>,
    #[serde(default)]
    pub keep_bootstrap: bool,
    #[serde(default)]
    pub keep_config: bool,
}

/// Up-front guard so a bad `dir` produces a clean 400 message instead
/// of a sandbox error deeper in the write path. The Workspace sandbox
/// already refuses `..` traversal, so we only reject empty + absolute
/// here. Returns the trimmed dir on success.
fn require_relative_dir(dir: &str) -> Result<String, String> {
    let trimmed = dir.trim();
    if trimmed.is_empty() {
        return Err("team directory is required".into());
    }
    if trimmed.starts_with('/') {
        return Err(format!(
            "team directory must be workspace-relative, not absolute: {trimmed}"
        ));
    }
    Ok(trimmed.to_string())
}

/// Stamp `created_at` with the current time when the input config omitted
/// it. The SPA dialog always sends a timestamp; the CLI `cs terminal team
/// new` lets a hand-written config.toml omit it, so the server fills it in
/// here (RFC 3339 UTC, the survey.rs convention) before the config is
/// written or rendered into a `--script` bootstrap.
pub(crate) fn ensure_created_at(config: &mut TeamConfig) {
    if config.created_at.trim().is_empty() {
        config.created_at = chrono::Utc::now().to_rfc3339();
    }
}

/// Structural validation run on BOTH read and write. Returns the first
/// failure as a human-readable string that becomes the 400 body, so
/// the SPA's New/Load flow can surface it inline.
pub(crate) fn validate_team_config(config: &TeamConfig) -> Result<(), String> {
    if config.members.is_empty() || config.members.len() > 9 {
        return Err("team must have between 1 and 9 members".into());
    }
    let lead_count = config.members.iter().filter(|m| m.is_lead).count();
    if lead_count != 1 {
        return Err("exactly one member must be marked as lead".into());
    }
    if config.team_name.trim().is_empty() {
        return Err("team_name must not be empty".into());
    }
    if config.host_name.trim().is_empty() {
        return Err("host_name must not be empty".into());
    }
    if config.host_handle.trim().is_empty() {
        return Err("host_handle must not be empty".into());
    }
    if config.members.iter().any(|m| m.handle.trim().is_empty()) {
        return Err("every member must have a non-empty handle".into());
    }
    // A member's env reaches the same spawn as a terminal request's, under
    // the member's handle as its tab name.
    for member in &config.members {
        crate::routes::validate_terminal_env(&member.env, Some(&member.handle))
            .map_err(|error| format!("member {}: {error}", member.handle))?;
    }
    if let Some((rows, cols)) = team_grid_shape(config) {
        // The cap mirrors the 9-member cap above: the SPA dialog's largest
        // offered shapes are 3x3 and 1x9 / 9x1, and a stray coordinate like
        // {row = 9, col = 9} must not carve a 100-pane grid.
        if u64::from(rows) * u64::from(cols) > 9 {
            return Err(format!(
                "member positions span a {rows}x{cols} pane grid ({} panes); the grid is capped at 9 panes",
                u64::from(rows) * u64::from(cols)
            ));
        }
    }
    // The submit-encoding agent is not a stored field: it is DERIVED
    // from each member's command (+ a `CHAN_AGENT` env override) at use time,
    // so there is nothing to validate here. An unrecognized command simply
    // resolves to a shell member (no chord). See `member_agent`.
    Ok(())
}

/// The pane grid a positioned config asks for: `(rows, cols)` derived from
/// the members' maximum coordinates, or `None` when no member is positioned
/// (tabs mode). Derived, not stored: the config carries only per-member
/// coordinates, and the SPA reconstructs the same shape (`realEstateFromWire`).
pub(crate) fn team_grid_shape(config: &TeamConfig) -> Option<(u32, u32)> {
    config
        .members
        .iter()
        .filter_map(|m| m.position)
        .fold(None, |shape, p| {
            let (rows, cols) = shape.unwrap_or((0, 0));
            Some((
                rows.max(p.row.saturating_add(1)),
                cols.max(p.col.saturating_add(1)),
            ))
        })
}

/// The submit-encoding agent a member's terminal uses, derived from its
/// spawn command and an optional `CHAN_AGENT` env override. This is the
/// single source of truth (`chan_shell::SubmitAgent::derive`, mirrored by
/// `agentForMember` in the SPA). `None` is a shell member with no submit
/// chord. Returns the lower-case agent name for the roster/script text.
fn member_agent(m: &Member) -> Option<&'static str> {
    chan_shell::SubmitAgent::derive(&m.command, m.env.get("CHAN_AGENT").map(String::as_str))
        .map(chan_shell::SubmitAgent::name)
}

/// The submit chord a member's agent reads as "submit this buffer", as a
/// human-readable escape literal for the bootstrap poke note. Mirrors the
/// shared submit map (`chan_shell::apply_submit_chord` / submitMode.ts;
/// the chord is the agent's DEFAULT template, overridable at runtime):
/// claude uses the xterm
/// modifyOtherKeys Cmd+Enter CSI; gemini submits on a bare CR; agy, codex,
/// kimi, muse, and opencode use bracketed paste followed by CR in one write
/// (codex coalesces a single `text + CR` write into a paste burst whose
/// trailing CR never submits), so a bare CR alone does NOT submit codex.
fn submit_chord_literal(agent: Option<&str>) -> &'static str {
    match agent {
        // These agents take bracketed paste before the CR.
        Some("agy" | "codex" | "kimi" | "muse" | "opencode") => "bracketed-paste + \\r",
        Some("gemini") => "\\r",
        // claude is the default chord for any agent member; a shell member
        // (None) is not poked as an agent, so it falls through to the claude
        // literal only as a harmless default in the note.
        _ => "\\x1b[27;9;13~",
    }
}

/// `POST /api/team-config/read` - read `{dir}/config.toml`, parse +
/// validate it. 400 on missing file / invalid TOML / failed
/// validation so the Load flow surfaces the message inline.
pub async fn api_team_config_read(
    State(state): State<Arc<AppState>>,
    Json(payload): Json<ReadTeamConfigPayload>,
) -> Response {
    let dir = match require_relative_dir(&payload.dir) {
        Ok(d) => d,
        Err(msg) => return err(StatusCode::BAD_REQUEST, msg),
    };
    let workspace = match state.try_workspace() {
        Ok(workspace) => workspace,
        Err(error) => return err_state(&error),
    };
    let result = run_blocking("read team config", move || {
        read_team_config(&workspace, &dir)
    })
    .await;
    match result {
        Ok(Ok(config)) => Json(config).into_response(),
        Ok(Err(msg)) => err(StatusCode::BAD_REQUEST, msg),
        Err(failed) => failed.into_response(),
    }
}

/// `POST /api/team-config/write` - validate, create the `{dir}/` tree,
/// then write `config.toml` + the regenerated `bootstrap.md` (or, with
/// `keep_bootstrap`, only a missing one) through the Workspace sandbox.
/// `keep_config` also preserves an existing config.toml.
/// 200 `{}` on success; 400 on bad dir / failed validation / write failure.
pub async fn api_team_config_write(
    State(state): State<Arc<AppState>>,
    Json(payload): Json<WriteTeamConfigPayload>,
) -> Response {
    let dir = match require_relative_dir(&payload.dir) {
        Ok(d) => d,
        Err(msg) => return err(StatusCode::BAD_REQUEST, msg),
    };
    let config = payload.config;
    let brief = payload.brief_content;
    let keep_bootstrap = payload.keep_bootstrap;
    let keep_config = payload.keep_config;
    let workspace = match state.try_workspace() {
        Ok(workspace) => workspace,
        Err(error) => return err_state(&error),
    };
    let result = run_blocking("write team config", move || {
        write_team_files(
            &workspace,
            &dir,
            &config,
            brief.as_deref(),
            keep_bootstrap,
            keep_config,
        )
    })
    .await;
    match result {
        Ok(Ok(())) => Json(serde_json::json!({})).into_response(),
        Ok(Err(msg)) => err(StatusCode::BAD_REQUEST, msg),
        Err(failed) => failed.into_response(),
    }
}

pub(crate) fn read_team_config(
    workspace: &chan_workspace::Workspace,
    dir: &str,
) -> Result<TeamConfig, String> {
    let rel = format!("{dir}/config.toml");
    let text = workspace
        .read_text(&rel)
        .map_err(|e| format!("cannot read {rel}: {e}"))?;
    let mut config = toml::from_str::<TeamConfig>(&text)
        .map_err(|e| format!("invalid team config at {rel}: {e}"))?;
    restate_saved_tab_names(&mut config, &rel);
    validate_team_config(&config)?;
    Ok(config)
}

/// Replace each member's `CHAN_TAB_NAME` that does not restate its handle
/// with the handle, warning for each one replaced. This lets the dialog load
/// the team without exposing a field set at spawn for editing. The write and
/// spawn still refuse mismatches. An edited Load or New writes the corrected
/// value; an unchanged Load preserves the saved file.
fn restate_saved_tab_names(config: &mut TeamConfig, rel: &str) {
    use chan_library::terminal_sessions::{chan_overrides_spawn_env, is_chan_spawn_env_key};
    for member in &mut config.members {
        let handle = member.handle.clone();
        for (key, value) in member.env.iter_mut() {
            // The one key chan sets that a restated handle may carry,
            // matched as the child's environment matches keys.
            let tab_name_key = is_chan_spawn_env_key(key)
                && !chan_overrides_spawn_env(key, &handle, Some(&handle));
            if !tab_name_key {
                continue;
            }
            // Compared as the spawn's validator compares it.
            let entry = std::collections::BTreeMap::from([(key.clone(), value.clone())]);
            if crate::routes::validate_terminal_env(&entry, Some(&handle)).is_ok() {
                continue;
            }
            tracing::warn!(
                file = rel,
                member = %handle,
                saved = %value,
                "a saved team member's CHAN_TAB_NAME is not its handle; reading it as the handle"
            );
            *value = handle.clone();
        }
    }
}

pub(crate) fn write_team_config(
    workspace: &chan_workspace::Workspace,
    dir: &str,
    config: &TeamConfig,
    brief: Option<&str>,
) -> Result<(), String> {
    write_team_files(workspace, dir, config, brief, false, false)
}

/// `write_team_config`, except that `keep_bootstrap` leaves an existing
/// `{dir}/bootstrap.md` as it is and generates one only where none exists.
/// `keep_config` independently does the same for `{dir}/config.toml`.
fn write_team_files(
    workspace: &chan_workspace::Workspace,
    dir: &str,
    config: &TeamConfig,
    brief: Option<&str>,
    keep_bootstrap: bool,
    keep_config: bool,
) -> Result<(), String> {
    validate_team_config(config)?;
    let toml_text =
        toml::to_string_pretty(config).map_err(|e| format!("cannot serialize team config: {e}"))?;

    // create_dir is create_dir_all, so creating the leaf subdirs also
    // materializes the `{dir}` parent. We still create `{dir}` first
    // for clarity and to fail early with a clean message on a bad path.
    for sub in [
        dir.to_string(),
        format!("{dir}/tasks"),
        format!("{dir}/journals"),
        format!("{dir}/followups"),
    ] {
        workspace
            .create_dir(&sub)
            .map_err(|e| format!("cannot create {sub}: {e}"))?;
    }

    let config_rel = format!("{dir}/config.toml");
    let config_write = if keep_config {
        match workspace.create_bytes(&config_rel, toml_text.as_bytes()) {
            Err(ChanError::PathAlreadyExists(_)) if workspace.exists(&config_rel) => Ok(()),
            Err(ChanError::PathAlreadyExists(_)) => {
                return Err(format!(
                    "cannot preserve {config_rel}: path is not a regular file"
                ));
            }
            result => result,
        }
    } else {
        workspace.write_text(&config_rel, &toml_text)
    };
    config_write.map_err(|e| format!("cannot write {config_rel}: {e}"))?;

    let bootstrap_rel = format!("{dir}/bootstrap.md");
    if keep_bootstrap && workspace.exists(&bootstrap_rel) {
        return Ok(());
    }
    let bootstrap = generate_bootstrap_md(dir, config, brief);
    workspace
        .write_text(&bootstrap_rel, &bootstrap)
        .map_err(|e| format!("cannot write {bootstrap_rel}: {e}"))?;

    Ok(())
}

/// Generate the team-wide `bootstrap.md` process doc from `config`.
/// Tool-owned artifact, regenerated on every write that does not keep an
/// existing one (`keep_bootstrap`). ASCII only, no em dashes. `team_dir` is
/// the workspace-relative dir the team lives in.
/// Shared by the HTTP write path, the `cs terminal team` control-socket
/// handler, and the `--script` generator so there is one source of truth
/// for the bootstrap text (never a client-side regeneration).
pub(crate) fn generate_bootstrap_md(
    team_dir: &str,
    config: &TeamConfig,
    brief: Option<&str>,
) -> String {
    let team_name = &config.team_name;
    let host_handle = &config.host_handle;
    let host_name = &config.host_name;
    // Validation guarantees exactly one lead by the time a write
    // reaches here; fall back to the first member defensively so the
    // generator never panics on a hand-built config that skipped the
    // gate (e.g. a future direct caller).
    let lead = config
        .members
        .iter()
        .find(|m| m.is_lead)
        .or_else(|| config.members.first());
    let lead_handle = lead.map(|m| m.handle.as_str()).unwrap_or("@@Lead");

    let mut out = String::new();
    out.push_str(&format!("# {team_name} - team bootstrap\n\n"));
    out.push_str(&format!(
        "Generated for the {team_name} team. created_at: {}.\n\n",
        config.created_at
    ));

    out.push_str("## Who we are\n\n");
    out.push_str(&format!(
        "- Host: {host_handle} ({host_name}). The host sets scope and is the only\n  \
         one who acts outside the team; reach the host through {lead_handle}.\n"
    ));
    out.push_str(&format!(
        "- Lead: {lead_handle}. Distributes tasks, sequences the work, and\n  \
         aggregates requests for the host.\n\n"
    ));

    out.push_str("## Roster\n\n");
    out.push_str(&render_roster(config));
    out.push('\n');

    // The `--brief` file (or the dialog's brief field) folds in verbatim here,
    // after the Roster and before the generated process sections, so a round's
    // custom operating instructions survive a normal `new`/regenerate instead
    // of forcing the hand-author + `load` workaround. Outer whitespace is
    // trimmed so the section sits flush; an absent or blank brief emits
    // nothing (the boilerplate is augmented, never replaced).
    if let Some(brief) = brief {
        let brief = brief.trim();
        if !brief.is_empty() {
            out.push_str("## Brief\n\n");
            out.push_str(brief);
            out.push_str("\n\n");
        }
    }

    out.push_str("## How we work\n\n");
    out.push_str(&format!(
        "- Workers hold and wait for {lead_handle} to distribute tasks. Do not\n  \
         start until you are poked with your task path.\n"
    ));
    out.push_str(&format!(
        "- {lead_handle} cuts a task into {team_dir}/tasks/task-{{from}}-{{to}}-{{n}}.md\n  \
         (owned by the recipient, N is an atomic increment, append-only) and\n  \
         pokes the recipient.\n"
    ));
    out.push_str(&format!(
        "- On completion, cut a task back to {lead_handle} in the same place and\n  \
         format, then poke back.\n"
    ));
    out.push_str(&format!(
        "- Keep a running log in {team_dir}/journals/journal-{{your-name}}.md\n  \
         (owned by you, append-only).\n"
    ));
    out.push_str(&format!(
        "- Worker-to-host communication routes through {lead_handle} (see\n  \
         \"Reaching the host\" below); workers do not contact {host_handle} directly.\n\n"
    ));

    out.push_str("## Between tasks - drain your queue\n\n");
    out.push_str(
        "Pokes QUEUE in your terminal: `cs terminal write` feeds a per-tab FIFO\n\
         (bound 100). When you go idle (finish generating), consecutive\n\
         submitted pokes are delivered together in one chronological batch.\n\
         Read the entire batch before acting: later pokes may update or\n\
         supersede earlier ones. Rich Prompt and unsubmitted input stay\n\
         separate turns and form queue boundaries. There is no poll command -\n\
         the queue delivers to you.\n\n",
    );
    out.push_str(
        "Take real turn breaks to drain input when it is pending, or immediately\n\
         after a poke when a burst may still be arriving. This matters especially\n\
         for the lead, where every lane's pokes converge. At a safe checkpoint,\n\
         finish or park any active command, stop issuing tools, and yield/end the\n\
         turn so queued input can become the next prompt.\n\
         Do not simulate this with a sleep command.\n\
         The queue's idle signal is the silence of visible PTY output:\n\
         stdout/stderr postpones the drain, while a silent sleep may let bytes\n\
         enter the terminal without ending the active model turn that needs to\n\
         consume them.\n\n\
         When nothing is pending and your brief defines a next step, CONTINUE;\n\
         waiting on an empty queue is a stall, not discipline. Never end a turn\n\
         solely to wait for input that may not exist.\n\n",
    );
    out.push_str("BEFORE you start the next task:\n\n");
    out.push_str(
        "1. Drain your queue - process EVERY pending poke that has arrived\n\
        \x20  (read + act/ack each). Don't start new work while pokes are still\n\
        \x20  pending.\n\
         2. Use the pause to reconcile what you're doing against what peers now\n\
        \x20  expect - a queued poke may be a correction, a re-scope, a \"my work\n\
        \x20  landed at sha X\", or a HOLD. Reconcile FIRST.\n\n",
    );
    out.push_str(
        "(To read another member's terminal, use `cs terminal scrollback\n\
         --tab-name=<their-tab>`.)\n\n",
    );

    out.push_str("## Reaching the host\n\n");
    out.push_str(&format!(
        "{lead_handle} reaches {host_handle} with `cs terminal survey` (a blocking\n\
         overlay in the host's window) whenever possible - decisions, status\n\
         checks, smoke requests - not only when a decision is needed. Never use a\n\
         TUI / in-editor survey (AskUserQuestion), and never survey the host from\n\
         a worker: workers cut their question to {lead_handle} (a task, or folded\n\
         into the completion task). {lead_handle} consolidates the open questions,\n\
         keeps each survey focused (one decision, up to 4 options), and batches or\n\
         sequences several pending questions rather than firing many tiny ones:\n\n"
    ));
    out.push_str(&format!(
        "    cs terminal survey --tab-name={host_handle} --title '<topic>' \\\n\
        \x20       --option '<a>' --option '<b>' $'<question / context, markdown>'\n\n"
    ));
    out.push_str(&format!(
        "`--tab-name` must match a live tab the host's WINDOW owns. When\n\
         {host_handle} has no member tab of their own, target the lead's tab\n\
         (`--tab-name={lead_handle}`) or the team's tab group instead; the overlay\n\
         surfaces in the owning window either way.\n\n"
    ));
    out.push_str(&format!(
        "The overlay is keyboard-first for the host: {host_handle} picks an option\n\
         with 1..N (or a click), presses F to follow up (a promise to answer\n\
         later in a separate prompt), or X to dismiss (Escape or the Dismiss\n\
         button do the same). The reply routed back to {lead_handle} says which:\n\
         an answer, a follow-up, or a dismissal (see `cs terminal survey --help`\n\
         for the current flags).\n\n"
    ));
    out.push_str(&format!(
        "IMPORTANT: an [F] follow-up means {host_handle} will follow up later in\n\
         a separate prompt. It is \"more is coming\", NOT an answer and NOT a\n\
         dismissal: do not act on the surveyed question until that follow-up\n\
         arrives.\n\n"
    ));

    out.push_str("## The poke 1-liner\n\n");
    out.push_str(
        "Pokes are one-line pointers, not fat context. The context lives in the\n\
         task file you point to.\n\n",
    );
    out.push_str(
        "    cs terminal write --tab-name=<target> --submit=<target-agent> \\\n\
        \x20       $'poke from <me>: <1-line>; read <path>'\n\n",
    );
    out.push_str(
        "`--submit=<target-agent>` makes the poke SUBMIT instead of parking in the\n\
         compose box, and the agent you name is the chord that gets applied. The\n\
         server derives each target's own agent from its spawn command and\n\
         `CHAN_AGENT` spawn env (`CHAN_MODE` is read by nothing), but only to note\n\
         a disagreement in the ack; it never overrides you. Name the target's\n\
         agent correctly: a wrong name now delivers a wrong chord instead of being\n\
         corrected. `cs terminal list` shows each session's derived agent, and the\n\
         roster above records what each member runs:\n\n",
    );
    out.push_str(&render_poke_chords(config));
    out.push_str(
        "A shell member derives no agent of its own, so its trailing newline is\n\
         what submits. Naming an agent in --submit still encodes that agent's\n\
         chord for it, which is how you reach an agent someone started by hand\n\
         inside a shell session. Without --submit an agent poke parks unsubmitted\n\
         in the compose box.\n\n",
    );

    out.push_str("## Files\n\n");
    out.push_str(
        "- config.toml    the team config (you may hand-edit; revalidated on reload)\n\
         - bootstrap.md   this file (generated from config.toml)\n\
         - tasks/         task-{from}-{to}-{n}.md, owned by the recipient, append-only\n\
         - journals/      journal-{member}.md, owned by each member, append-only\n\
         - followups/     followup-{from}-{to}-{n}.md, owned by the recipient\n\n",
    );
    out.push_str(
        "Task and followup filenames use the bare name (handle without the @@),\n\
         e.g. tasks/task-Lead-Alice-1.md.\n",
    );

    out
}

/// The team's terminal group base: the explicit `tab_group`, else the team
/// name (matching the dialog's `defaultTabGroupFromPath` fallback intent).
/// Shared by the `--script` generator and the server-side spawner so both
/// agree on the base group; the spawner additionally resolves a live
/// collision by appending `-N`.
pub(crate) fn team_base_group(config: &TeamConfig) -> &str {
    if config.tab_group.trim().is_empty() {
        config.team_name.as_str()
    } else {
        config.tab_group.as_str()
    }
}

/// The lead-first spawn order: the lead, then the remaining members in roster
/// order, mirroring `teamOrchestrator.svelte.ts runTeamBootstrap`. Shared by
/// the `--script` generator (renders each member to shell) and the
/// server-side spawner (brings each up via the terminal registry) so both
/// reproduce the same team. Falls back to plain roster order when no member
/// is flagged lead (validation guarantees exactly one, but a direct caller
/// that skipped the gate must not panic).
pub(crate) fn lead_first_order(config: &TeamConfig) -> Vec<&Member> {
    let lead_idx = config.members.iter().position(|m| m.is_lead);
    let mut order: Vec<&Member> = Vec::with_capacity(config.members.len());
    if let Some(i) = lead_idx {
        order.push(&config.members[i]);
    }
    for (i, m) in config.members.iter().enumerate() {
        if Some(i) != lead_idx {
            order.push(m);
        }
    }
    order
}

/// A quoted-heredoc terminator that no line of `body` equals. The bodies carry
/// user text (the brief, member commands), and a line equal to the terminator
/// would end the heredoc early and run everything after it as shell.
fn heredoc_delimiter(base: &str, body: &str) -> String {
    let taken = |candidate: &str| body.lines().any(|line| line == candidate);
    if !taken(base) {
        return base.to_string();
    }
    (2u64..)
        .map(|n| format!("{base}_{n}"))
        .find(|candidate| !taken(candidate))
        .expect("a body has finitely many lines")
}

/// Generate a paste-and-run bootstrap shell script for `config` at the
/// workspace-relative `team_dir`. This is the `--script` form of the team
/// bootstrap: run from a chan terminal it recreates the WHOLE team using
/// only the public `cs` surface plus plain shell:
///
///   1. the `{dir}/{tasks,journals,followups}` tree,
///   2. `{dir}/config.toml` (the validated config),
///   3. `{dir}/bootstrap.md` (the server-generated process doc),
///   4. the lead-first agent spawn (`cs terminal new` with the member's
///      env + launch), then
///   5. an identity poke per agent (`cs terminal write --submit=<agent>`).
///
/// With `keep_bootstrap` (a `load`), steps 2 and 3 write each file only where it is missing: a saved team's config may carry comments and formatting, and its bootstrap may carry its brief or hand edits. Without it (a `new`), both files are written from the supplied config and brief. The route's separate write path controls config preservation with `keep_config`, independently of `keep_bootstrap`.
///
/// The script resolves `{dir}` against `$PWD` once, at the top, prints the
/// result, and uses that one value for the tree it writes and for the pokes
/// it sends, so the two cannot disagree wherever it runs. `team_dir` is the
/// form the CLI resolved at generation time, so the tree lands where the
/// direct spawn puts it only when the script runs from the workspace root;
/// run anywhere else, the members are still pointed at where it is.
///
/// The config.toml + bootstrap.md bodies are generated here, server-side,
/// and emitted verbatim into quoted heredocs; the script only writes them,
/// so the bootstrap text is never regenerated client-side. The spawn order
/// mirrors `teamOrchestrator.svelte.ts runTeamBootstrap` (lead first).
/// ASCII only, no em dashes.
pub(crate) fn generate_bootstrap_script(
    team_dir: &str,
    config: &TeamConfig,
    brief: Option<&str>,
    keep_bootstrap: bool,
) -> String {
    let dir = team_dir.trim_end_matches('/');
    // The team's terminal group base. The `--script` form uses it verbatim
    // (a shell script cannot cheaply query the live registry); the
    // server-side spawner resolves collisions against it (-N). Shared so the
    // two paths agree on the base group.
    let group = team_base_group(config);
    let config_toml = toml::to_string_pretty(config)
        .unwrap_or_else(|e| format!("# failed to serialize team config: {e}\n"));
    let bootstrap_md = generate_bootstrap_md(dir, config, brief);

    let mut out = String::new();
    out.push_str("#!/usr/bin/env bash\n");
    out.push_str(&format!(
        "# Team bootstrap for {:?} ({dir}).\n",
        config.team_name
    ));
    out.push_str(
        "# Generated by `cs terminal team ... --script`. Paste-and-run from a chan\n\
         # terminal (one with $CHAN_CONTROL_SOCKET + $CHAN_WINDOW_ID set). The team\n\
         # directory is resolved against $PWD once, below; the tree is written\n\
         # there and every identity poke names that same path.\n",
    );
    out.push_str("set -euo pipefail\n\n");

    // One resolution of the team directory, shared by the tree and the pokes,
    // so the two cannot disagree wherever the script runs. The variables carry
    // a chan_ prefix because a pasted script runs in the caller's own shell.
    out.push_str("# 1. Team directory tree, under $PWD.\n");
    out.push_str("chan_team_root=$PWD\n");
    out.push_str(&format!(
        "chan_team_dir=\"$chan_team_root\"/{}\n",
        sh_squote(dir)
    ));
    out.push_str("printf 'team directory: %s\\n' \"$chan_team_dir\"\n");
    out.push_str(
        "mkdir -p \"$chan_team_dir\"/tasks \"$chan_team_dir\"/journals \"$chan_team_dir\"/followups\n\n",
    );

    if keep_bootstrap {
        out.push_str(
            "# 2. config.toml (the validated team config), only where none exists.\n\
             if [ ! -e \"$chan_team_dir\"/config.toml ]; then\n",
        );
    } else {
        out.push_str("# 2. config.toml (the validated team config).\n");
    }
    let config_eof = heredoc_delimiter("CHAN_TEAM_CONFIG_EOF", &config_toml);
    out.push_str(&format!(
        "cat <<'{config_eof}' > \"$chan_team_dir\"/config.toml\n"
    ));
    out.push_str(&config_toml);
    if !config_toml.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(&format!("{config_eof}\n"));
    if keep_bootstrap {
        out.push_str("fi\n");
    }
    out.push('\n');

    let bootstrap_eof = heredoc_delimiter("CHAN_TEAM_BOOTSTRAP_EOF", &bootstrap_md);
    if keep_bootstrap {
        out.push_str(
            "# 3. bootstrap.md (server-generated team process doc), only where none\n\
             #    exists: the team's own may carry its brief or hand edits.\n\
             if [ ! -e \"$chan_team_dir\"/bootstrap.md ]; then\n",
        );
    } else {
        out.push_str("# 3. bootstrap.md (server-generated team process doc).\n");
    }
    out.push_str(&format!(
        "cat <<'{bootstrap_eof}' > \"$chan_team_dir\"/bootstrap.md\n"
    ));
    out.push_str(&bootstrap_md);
    if !bootstrap_md.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(&format!("{bootstrap_eof}\n"));
    if keep_bootstrap {
        out.push_str("fi\n");
    }
    out.push('\n');

    // Spawn order: lead first, then the rest in roster order, mirroring
    // runTeamBootstrap (the lead's pane is never momentarily empty in the
    // UI; the CLI just spawns fresh tabs in the same order). Shared with the
    // server-side spawner so both bring the team up in the same order.
    let order = lead_first_order(config);

    out.push_str("# 4. Spawn the team, lead first. Each tab's $CHAN_TAB_NAME is its handle.\n");
    for &m in &order {
        let role = if m.is_lead { "lead" } else { "worker" };
        let agent = member_agent(m).unwrap_or("shell");
        out.push_str(&format!("# --- {} ({role}, {agent}) ---\n", m.handle));
        out.push_str(&format!(
            "cs terminal new --tab-name={} --tab-group={}",
            sh_squote(&m.handle),
            sh_squote(group),
        ));
        // The member's env reaches its tab as the direct spawn's does. Each
        // entry is one quoted word, so a value with spaces or quotes arrives
        // whole, and `cs` splits it at the first `=`, which a validated key
        // cannot hold.
        for (key, value) in &m.env {
            out.push_str(" --env ");
            out.push_str(&sh_squote(&format!("{key}={value}")));
        }
        out.push('\n');
        if !m.command.trim().is_empty() {
            // Launch the member's command in the fresh tab; the agent (or
            // shell program) inherits $CHAN_TAB_NAME from the tab's env.
            out.push_str(&format!(
                "cs terminal write --tab-name={} $'{}\\n'\n",
                sh_squote(&m.handle),
                ansi_c_escape(&m.command),
            ));
        }
        out.push('\n');
    }

    out.push_str("# Approximate the server path's per-agent bracketed-paste readiness gate.\n");
    out.push_str("# This standalone script cannot observe server-owned PTY output.\n");
    out.push_str("sleep 3\n\n");

    out.push_str("# 5. Poke each agent its identity + the team process pointer. A shell\n");
    out.push_str("#    member has no compose box, so it gets no identity poke.\n");
    for &m in &order {
        let Some(agent) = member_agent(m) else {
            continue;
        };
        let prompt = IdentityPrompt::for_member(config, m);
        // --submit makes the poke fire instead of parking in the compose
        // box; the server derives the target's chord at enqueue, and the
        // <agent> named here is the same derived roster value. The two paths
        // the poke names are spliced in as double-quoted expansions between
        // the $'...' pieces, where `ansi_c_escape` keeps `$` literal.
        out.push_str(&format!(
            "cs terminal write --tab-name={} --submit={agent} $'{}'\"$chan_team_dir\"$'/bootstrap.md{}'\"$chan_team_root\"$'{}'\n",
            sh_squote(&m.handle),
            ansi_c_escape(&prompt.before_bootstrap),
            ansi_c_escape(&prompt.before_root),
            ansi_c_escape(&prompt.after_root),
        ));
    }

    out
}

/// The per-agent identity poke, split around the two absolute paths it
/// names: the generated `bootstrap.md` to read, and the directory that
/// document's relative paths resolve against. `bootstrap.md` keeps its
/// workspace-relative paths because it is a persisted, shareable workspace
/// file (`team load` respawns a saved team without regenerating it), so the
/// poke is what anchors them; a team directory is commonly gitignored, and an
/// agent that searches for the file instead finds nothing.
///
/// The server-side spawner has the workspace root in hand and renders the
/// pieces through [`identity_prompt`]; the `--script` form knows the paths
/// only at run time, so it emits the pieces as bash `$'...'` strings and
/// splices the `$PWD`-derived values between them. Personalized per member
/// (the CLI pokes each tab individually, unlike the SPA's single lead-editor
/// prompt). ASCII only.
pub(crate) struct IdentityPrompt {
    /// The text up to the `bootstrap.md` path.
    pub(crate) before_bootstrap: String,
    /// The text between the `bootstrap.md` path and the anchor directory.
    pub(crate) before_root: String,
    /// The text after the anchor directory.
    pub(crate) after_root: String,
}

impl IdentityPrompt {
    /// The pieces for `member`: who it is, and what to do once it has read
    /// the process (the lead distributes, a worker waits to be assigned).
    pub(crate) fn for_member(config: &TeamConfig, member: &Member) -> Self {
        let lead_handle = config
            .members
            .iter()
            .find(|m| m.is_lead)
            .map(|m| m.handle.as_str())
            .unwrap_or("@@Lead");
        let size = config.members.len();
        let before_bootstrap = format!(
            "# Team work\n\
             You are {} on team {:?} (a team of {size}; host {}, lead {lead_handle}).\n\
             Read the team process at ",
            member.handle, config.team_name, config.host_handle,
        );
        let next_step = if member.is_lead {
            format!(
                "distribute the work and coordinate with {}",
                config.host_handle
            )
        } else {
            format!("wait for {lead_handle} to assign your task")
        };
        Self {
            before_bootstrap,
            before_root: format!(
                ", identify yourself, then {next_step}.\n\
                 Relative paths in that document resolve against "
            ),
            after_root: ".".to_string(),
        }
    }

    /// The poke with the two paths filled in.
    pub(crate) fn render(&self, bootstrap: &str, root: &str) -> String {
        format!(
            "{}{bootstrap}{}{root}{}",
            self.before_bootstrap, self.before_root, self.after_root
        )
    }
}

/// The identity poke for `member` of the team at the workspace-relative
/// `team_dir` under `workspace_root`, naming the absolute `bootstrap.md` and
/// the root itself. The root is shown without a Windows verbatim prefix, the
/// spelling the registry keeps for registered roots, so the poke reads the
/// same however the root arrived. The server-side spawner appends the
/// agent's submit chord to this via `apply_submit_chord`, the same bytes the
/// script's `--submit` produces.
pub(crate) fn identity_prompt(
    config: &TeamConfig,
    workspace_root: &Path,
    team_dir: &str,
    member: &Member,
) -> String {
    let root = strip_verbatim_prefix(workspace_root);
    // `team_dir` is a wire path with `/` separators; joining it component by
    // component gives the platform's own spelling.
    let bootstrap = team_dir
        .split('/')
        .filter(|component| !component.is_empty())
        .fold(root.clone(), |path, component| path.join(component))
        .join("bootstrap.md");
    IdentityPrompt::for_member(config, member)
        .render(&bootstrap.to_string_lossy(), &root.to_string_lossy())
}

/// Wrap `s` for a POSIX shell single-quoted context, escaping embedded
/// single quotes the standard `'\''` way so a handle/dir/command with odd
/// characters cannot break out of the quoting in the generated script.
pub(super) fn sh_squote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for ch in s.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

/// Escape `s` for a bash ANSI-C `$'...'` quoted context (the identity poke,
/// which carries newlines). Only backslash, single quote, and the
/// whitespace controls need escaping; `$` stays literal inside `$'...'`
/// (bash does no parameter expansion there), so a literal `$CHAN_TAB_NAME`
/// in a prompt survives to the agent.
fn ansi_c_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\'' => out.push_str("\\'"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\r' => out.push_str("\\r"),
            _ => out.push(ch),
        }
    }
    out
}

/// Render the roster as a pure-ASCII table (handle | command | agent | role),
/// columns padded to content width, targeting <=80 cols. One row per member;
/// role is "lead" or "worker"; agent is the submit-encoding type ("shell" when
/// the member carries no agent) so members know which chord pokes each peer.
fn render_roster(config: &TeamConfig) -> String {
    const H_HANDLE: &str = "handle";
    const H_COMMAND: &str = "command";
    const H_AGENT: &str = "agent";
    const H_ROLE: &str = "role";
    type Row = (String, String, String, &'static str);

    let rows: Vec<Row> = config
        .members
        .iter()
        .map(|m| {
            let role = if m.is_lead { "lead" } else { "worker" };
            let agent = member_agent(m).unwrap_or("shell").to_string();
            (m.handle.clone(), m.command.clone(), agent, role)
        })
        .collect();

    // A column is as wide as its widest cell or its header.
    let col_width = |cell: for<'a> fn(&'a Row) -> &'a str, header: &str| {
        rows.iter()
            .map(|row| cell(row).len())
            .fold(header.len(), usize::max)
    };
    let w_handle = col_width(|(h, _, _, _)| h.as_str(), H_HANDLE);
    let w_command = col_width(|(_, c, _, _)| c.as_str(), H_COMMAND);
    let w_agent = col_width(|(_, _, a, _)| a.as_str(), H_AGENT);
    let w_role = col_width(|(_, _, _, r)| *r, H_ROLE);

    let border = format!(
        "+{}+{}+{}+{}+\n",
        "-".repeat(w_handle + 2),
        "-".repeat(w_command + 2),
        "-".repeat(w_agent + 2),
        "-".repeat(w_role + 2),
    );

    let mut out = String::new();
    out.push_str(&border);
    out.push_str(&format!(
        "| {H_HANDLE:<w_handle$} | {H_COMMAND:<w_command$} | {H_AGENT:<w_agent$} | {H_ROLE:<w_role$} |\n"
    ));
    out.push_str(&border);
    for (handle, command, agent, role) in &rows {
        out.push_str(&format!(
            "| {handle:<w_handle$} | {command:<w_command$} | {agent:<w_agent$} | {role:<w_role$} |\n"
        ));
    }
    out.push_str(&border);
    out
}

/// Bullet list of `--submit=<agent>` -> chord for each distinct agent on the
/// roster, so a poker knows which encoding the target reads. Only the agent
/// types actually present are listed (a shell-only team gets the claude
/// default line so the doc still names the common chord).
fn render_poke_chords(config: &TeamConfig) -> String {
    let mut agents: Vec<&str> = config.members.iter().filter_map(member_agent).collect();
    agents.sort_unstable();
    agents.dedup();
    if agents.is_empty() {
        agents.push("claude");
    }
    let mut out = String::new();
    for agent in agents {
        out.push_str(&format!(
            "- {agent}: --submit={agent} (chord {})\n",
            submit_chord_literal(Some(agent))
        ));
    }
    out.push('\n');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use chan_workspace::teams::Member;

    fn sample_config() -> TeamConfig {
        TeamConfig {
            team_name: "alpha".into(),
            host_name: "Neo".into(),
            host_handle: "@@Neo".into(),
            tab_group: "alpha".into(),
            auto_prefix_at: true,
            mcp_env: false,
            created_at: "2026-05-29T00:00:00Z".into(),
            members: vec![
                Member {
                    handle: "@@Lead".into(),
                    command: "claude".into(),
                    env: std::collections::BTreeMap::from([(
                        "CHAN_TAB_NAME".to_string(),
                        "@@Lead".to_string(),
                    )]),
                    is_lead: true,
                    position: None,
                },
                Member {
                    handle: "@@Alice".into(),
                    command: "codex".into(),
                    env: std::collections::BTreeMap::new(),
                    is_lead: false,
                    position: None,
                },
            ],
        }
    }

    fn test_workspace() -> (
        tempfile::TempDir,
        tempfile::TempDir,
        Arc<chan_workspace::Workspace>,
    ) {
        let cfg = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        // Keep the TempDirs alive for the duration of the test by
        // returning them alongside the workspace.
        (cfg, root, workspace)
    }

    #[test]
    fn write_then_read_round_trips_including_tab_group() {
        let (_cfg, _root, workspace) = test_workspace();
        let config = sample_config();

        write_team_config(&workspace, "new-team-1", &config, None).unwrap();
        let read = read_team_config(&workspace, "new-team-1").unwrap();

        assert_eq!(read, config, "read config must equal written config");
        assert_eq!(read.tab_group, "alpha", "tab_group must round-trip");
    }

    /// Whether a whitespace-split token of the generated document names an
    /// absolute filesystem path: a POSIX root, a home shorthand, a Windows
    /// drive, or a UNC prefix. Leading punctuation (a backtick, a quote, a
    /// dash) is skipped so a quoted path is still seen.
    fn looks_absolute(token: &str) -> bool {
        let token = token.trim_start_matches(|c: char| !c.is_alphanumeric() && !"/~\\".contains(c));
        let bytes = token.as_bytes();
        let posix = bytes.len() > 1 && bytes[0] == b'/' && bytes[1] != b'/';
        let home = token.starts_with("~/");
        let drive = bytes.len() > 2
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && (bytes[2] == b'\\' || bytes[2] == b'/');
        let unc = token.starts_with("\\\\");
        posix || home || drive || unc
    }

    #[test]
    fn bootstrap_md_keeps_workspace_relative_paths() {
        // bootstrap.md is a persisted, shareable workspace file that `team
        // load` respawns without regenerating, so it must not carry the
        // author's absolute layout; the identity poke is what anchors it.
        let doc = generate_bootstrap_md("teams/alpha", &sample_config(), None);
        let absolute: Vec<&str> = doc
            .split_whitespace()
            .filter(|token| looks_absolute(token))
            .collect();
        assert!(
            absolute.is_empty(),
            "bootstrap.md names absolute paths: {absolute:?}"
        );
        assert!(
            doc.contains("teams/alpha/tasks/task-{from}-{to}-{n}.md"),
            "task paths stay workspace-relative: {doc}"
        );
        assert!(
            doc.contains("teams/alpha/journals/journal-{your-name}.md"),
            "journal paths stay workspace-relative: {doc}"
        );
        // The detector itself sees what the assertion guards against.
        assert!(looks_absolute("/home/someone/ws/teams/alpha"));
        assert!(looks_absolute("`C:\\ws\\teams`"));
        assert!(looks_absolute("~/ws"));
        assert!(!looks_absolute("teams/alpha/tasks"));
        assert!(!looks_absolute("/"));
    }

    #[test]
    fn write_creates_config_bootstrap_and_subdirs() {
        let (_cfg, _root, workspace) = test_workspace();
        write_team_config(&workspace, "teams/alpha", &sample_config(), None).unwrap();

        assert!(workspace.exists("teams/alpha/config.toml"));
        assert!(workspace.exists("teams/alpha/bootstrap.md"));
        assert!(workspace.stat("teams/alpha/tasks").unwrap().is_dir);
        assert!(workspace.stat("teams/alpha/journals").unwrap().is_dir);
        assert!(workspace.stat("teams/alpha/followups").unwrap().is_dir);
    }

    #[test]
    fn bootstrap_contains_team_host_lead_and_poke_chord() {
        let (_cfg, _root, workspace) = test_workspace();
        write_team_config(&workspace, "new-team-1", &sample_config(), None).unwrap();
        let bootstrap = workspace.read_text("new-team-1/bootstrap.md").unwrap();

        assert!(bootstrap.contains("alpha"), "team name present");
        assert!(bootstrap.contains("@@Neo"), "host handle present");
        assert!(bootstrap.contains("@@Lead"), "lead handle present");
        assert!(
            bootstrap.contains("\\x1b[27;9;13~"),
            "poke submit chord literal present"
        );
        // Survey-first host comms: the lead surveys whenever possible,
        // not only on decisions, and the host's keys are documented.
        assert!(
            bootstrap.contains("whenever possible"),
            "survey-first 'whenever possible' language"
        );
        assert!(
            bootstrap.contains("picks an option\nwith 1..N"),
            "host 1..N pick documented"
        );
        assert!(
            bootstrap.contains("presses F to follow up"),
            "host F follow-up key documented"
        );
        assert!(
            bootstrap.contains("X to dismiss"),
            "host X dismiss key documented"
        );
        // The no-member-tab fallback: target a tab the host's window owns.
        assert!(
            bootstrap.contains("target the lead's tab"),
            "--tab-name fallback guidance present"
        );
        // The between-tasks queue-drain discipline is baked into every team.
        assert!(
            bootstrap.contains("## Between tasks - drain your queue"),
            "queue-drain section present"
        );
        assert!(
            bootstrap.contains("Drain your queue - process EVERY pending poke"),
            "queue-drain step 1 present"
        );
        assert!(
            bootstrap.contains("submitted pokes are delivered together"),
            "pending pokes are batched at idle"
        );
        assert!(
            bootstrap.contains("Read the entire batch before acting"),
            "batch reconciliation guidance present"
        );
        assert!(
            bootstrap.contains("Take real turn breaks to drain input when it is pending"),
            "conditional real turn-break guidance present"
        );
        assert!(
            bootstrap.contains("Do not simulate this with a sleep command"),
            "sleep is distinguished from yielding the active turn"
        );
        assert!(
            bootstrap.contains("queue's idle signal is the silence of visible PTY output"),
            "the implemented output-quiescence signal is documented"
        );
        // No em dashes; ASCII only.
        assert!(!bootstrap.contains('\u{2014}'), "no em dashes");
        assert!(bootstrap.is_ascii(), "bootstrap must be pure ASCII");
    }

    #[test]
    fn bootstrap_queue_guidance_continues_when_nothing_is_pending() {
        let bootstrap = generate_bootstrap_md("teams/alpha", &sample_config(), None);
        let queue_guidance = bootstrap
            .split_once("## Between tasks - drain your queue")
            .expect("queue guidance section")
            .1
            .split_once("## Reaching the host")
            .expect("queue guidance terminator")
            .0;
        let queue_guidance = queue_guidance
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");

        assert!(
            queue_guidance.contains("when it is pending")
                && queue_guidance.contains("immediately after a poke"),
            "turn breaks must be conditional on pending or newly arriving input"
        );
        assert!(
            !queue_guidance.contains("Take real turn breaks whenever a safe checkpoint permits"),
            "queue guidance must reject an unconditional turn-break directive"
        );
        assert!(
            queue_guidance.contains("for the lead, where every lane's pokes converge"),
            "queue guidance must retain the lead's converging traffic"
        );
        assert!(
            queue_guidance.contains("nothing is pending")
                && queue_guidance.contains("brief defines a next step")
                && queue_guidance.contains("CONTINUE")
                && queue_guidance.contains("empty queue is a stall"),
            "an empty queue must explicitly continue the brief instead of stalling"
        );
    }

    #[test]
    fn bootstrap_folds_brief_verbatim_after_roster() {
        let config = sample_config();
        let brief = "# Round 7\n\nRepro-first. Do NOT touch cli.rs.";
        let bootstrap = generate_bootstrap_md("teams/alpha", &config, Some(brief));
        // The brief is its own section with a stable heading, content verbatim.
        assert!(bootstrap.contains("## Brief\n\n"), "brief heading present");
        assert!(
            bootstrap.contains("Repro-first. Do NOT touch cli.rs."),
            "brief body folded verbatim"
        );
        // It lands AFTER the Roster and BEFORE the generated process sections,
        // augmenting (not replacing) them.
        let brief_at = bootstrap.find("## Brief").expect("brief section");
        let roster_at = bootstrap.find("## Roster").expect("roster section");
        let how_at = bootstrap
            .find("## How we work")
            .expect("how-we-work section");
        assert!(roster_at < brief_at, "brief after roster");
        assert!(brief_at < how_at, "brief before how-we-work");
        assert!(bootstrap.contains("## How we work"), "boilerplate retained");
    }

    #[test]
    fn bootstrap_omits_brief_section_when_absent_or_blank() {
        let config = sample_config();
        // No brief at all: no heading.
        let none = generate_bootstrap_md("teams/alpha", &config, None);
        assert!(
            !none.contains("## Brief"),
            "no brief section without a brief"
        );
        // A whitespace-only brief is treated as absent, not an empty section.
        let blank = generate_bootstrap_md("teams/alpha", &config, Some("   \n\n"));
        assert!(!blank.contains("## Brief"), "blank brief emits nothing");
    }

    #[test]
    fn write_team_config_persists_the_brief_into_bootstrap() {
        let (_cfg, _root, workspace) = test_workspace();
        write_team_config(
            &workspace,
            "new-team-1",
            &sample_config(),
            Some("Custom round instructions."),
        )
        .unwrap();
        let bootstrap = workspace.read_text("new-team-1/bootstrap.md").unwrap();
        assert!(bootstrap.contains("## Brief"), "brief section written");
        assert!(
            bootstrap.contains("Custom round instructions."),
            "brief body written verbatim"
        );
    }

    #[test]
    fn validate_rejects_zero_members() {
        let mut config = sample_config();
        config.members.clear();
        let err = validate_team_config(&config).unwrap_err();
        assert!(err.contains("between 1 and 9"), "got: {err}");
    }

    #[test]
    fn validate_rejects_ten_members() {
        let mut config = sample_config();
        // 10 members, exactly one lead, all handles non-empty.
        config.members = (0..10)
            .map(|i| Member {
                handle: format!("@@M{i}"),
                command: "claude".into(),
                env: std::collections::BTreeMap::new(),
                is_lead: i == 0,
                position: None,
            })
            .collect();
        let err = validate_team_config(&config).unwrap_err();
        assert!(err.contains("between 1 and 9"), "got: {err}");
    }

    #[test]
    fn team_grid_shape_derives_from_the_max_coordinates() {
        use chan_workspace::Position;
        let mut config = sample_config();
        // No positioned member: tabs mode, no grid.
        assert_eq!(team_grid_shape(&config), None);
        // One positioned member is enough to define a grid; the shape is
        // max row/col + 1, holes included.
        config.members[0].position = Some(Position { row: 0, col: 0 });
        assert_eq!(team_grid_shape(&config), Some((1, 1)));
        config.members[1].position = Some(Position { row: 2, col: 1 });
        assert_eq!(team_grid_shape(&config), Some((3, 2)));
    }

    #[test]
    fn validate_caps_the_position_grid_at_nine_panes() {
        use chan_workspace::Position;
        let mut config = sample_config();
        // 3x3 (the largest shape the dialog offers) passes.
        config.members[0].position = Some(Position { row: 2, col: 2 });
        assert!(validate_team_config(&config).is_ok());
        // A stray coordinate would carve a 10x10 grid; refused.
        config.members[0].position = Some(Position { row: 9, col: 9 });
        let err = validate_team_config(&config).unwrap_err();
        assert!(err.contains("10x10"), "got: {err}");
        assert!(err.contains("capped at 9 panes"), "got: {err}");
    }

    // A member's env reaches the same spawn a terminal request does, so a key
    // chan sets for itself is refused there too, naming the key and the
    // member, while a caller-set CHAN_AGENT stays accepted.
    #[test]
    fn validate_refuses_a_member_env_key_chan_sets_for_itself() {
        let mut config = sample_config();
        config.members[1]
            .env
            .insert("CHAN_AGENT".into(), "codex".into());
        assert!(validate_team_config(&config).is_ok());
        // The SPA restates each member's own handle as CHAN_TAB_NAME, as the
        // sample's lead does: accepted.
        let own = config.members[1].handle.clone();
        config.members[1]
            .env
            .insert("CHAN_TAB_NAME".into(), own.clone());
        assert!(validate_team_config(&config).is_ok());
        let other = config.members[0].handle.clone();
        config.members[1].env.insert("CHAN_TAB_NAME".into(), other);
        let err = validate_team_config(&config).expect_err("another member's handle is refused");
        assert!(err.contains("CHAN_TAB_NAME"), "got: {err}");
        assert!(err.contains(&own), "got: {err}");
    }

    /// Collects one line per event, `LEVEL name=value` per field, on the
    /// calling thread while `f` runs. chan-server has plain `tracing` only.
    fn capture_warnings<T>(f: impl FnOnce() -> T) -> (Vec<String>, T) {
        struct Capture(Arc<std::sync::Mutex<Vec<String>>>);
        impl tracing::Subscriber for Capture {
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
        let lines = Arc::new(std::sync::Mutex::new(Vec::new()));
        let out = tracing::subscriber::with_default(Capture(Arc::clone(&lines)), f);
        let lines = lines
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        (lines, out)
    }

    // A config saved while a typed CHAN_TAB_NAME was still accepted must
    // load, or the dialog that would heal it never opens: the read takes
    // the member's handle instead and says so once.
    #[test]
    fn a_saved_tab_name_that_does_not_restate_the_handle_reads_as_the_handle() {
        let (_cfg, _root, workspace) = test_workspace();
        let mut saved = sample_config();
        saved.members[0]
            .env
            .insert("CHAN_TAB_NAME".into(), "Custom".into());
        workspace.create_dir("new-team-1").unwrap();
        workspace
            .write_text(
                "new-team-1/config.toml",
                &toml::to_string_pretty(&saved).unwrap(),
            )
            .unwrap();

        let (lines, read) = capture_warnings(|| read_team_config(&workspace, "new-team-1"));
        let read = read.expect("a saved CHAN_TAB_NAME that is not the handle refuses the read");
        assert_eq!(
            read.members[0].env.get("CHAN_TAB_NAME").map(String::as_str),
            Some("@@Lead"),
            "the member's env carries its handle"
        );
        assert_eq!(read.members[1].env, saved.members[1].env);
        let warnings: Vec<&String> = lines
            .iter()
            .filter(|line| line.starts_with("WARN"))
            .collect();
        assert_eq!(
            warnings.len(),
            1,
            "one warning for the one member: {lines:?}"
        );
        assert!(
            warnings[0].contains("new-team-1/config.toml") && warnings[0].contains("@@Lead"),
            "the warning names the file and the member: {}",
            warnings[0]
        );
    }

    // The read's tolerance is for configs already on disk: saving one still
    // refuses the key, so the next save writes the handle.
    #[test]
    fn a_tab_name_that_does_not_restate_the_handle_is_still_refused_on_write() {
        let (_cfg, _root, workspace) = test_workspace();
        let mut config = sample_config();
        config.members[0]
            .env
            .insert("CHAN_TAB_NAME".into(), "Custom".into());
        let err = write_team_config(&workspace, "new-team-1", &config, None)
            .expect_err("a typed CHAN_TAB_NAME is refused on write");
        assert!(
            err.contains("CHAN_TAB_NAME") && err.contains("@@Lead"),
            "got: {err}"
        );
        assert!(
            workspace.read_text("new-team-1/config.toml").is_err(),
            "nothing is written"
        );
    }

    // Only the tab-name key is read as the handle: any other entry the
    // validator refuses is refused on read too, here a NUL in an ordinary
    // key's value, which the handle would otherwise have passed for.
    #[test]
    fn a_saved_config_with_another_refused_entry_is_still_refused_on_read() {
        let (_cfg, _root, workspace) = test_workspace();
        let mut saved = sample_config();
        saved.members[1]
            .env
            .insert("EDITOR".into(), "vi\u{0}m".into());
        workspace.create_dir("new-team-1").unwrap();
        workspace
            .write_text(
                "new-team-1/config.toml",
                &toml::to_string_pretty(&saved).unwrap(),
            )
            .unwrap();

        let err = read_team_config(&workspace, "new-team-1")
            .expect_err("a NUL in a saved member's env value is refused on read");
        assert!(err.contains("contains NUL"), "got: {err}");
    }

    #[test]
    fn agent_is_derived_from_command_in_roster_and_pokes() {
        // No stored agent field: a "claude"/"codex" command derives the agent.
        let mut config = sample_config();
        assert_eq!(member_agent(&config.members[0]), Some("claude"));
        assert_eq!(member_agent(&config.members[1]), Some("codex"));
        // CHAN_AGENT in the env overrides the command sniff.
        config.members[1]
            .env
            .insert("CHAN_AGENT".into(), "gemini".into());
        assert_eq!(member_agent(&config.members[1]), Some("gemini"));
        config.members[1]
            .env
            .insert("CHAN_AGENT".into(), "opencode".into());
        assert_eq!(member_agent(&config.members[1]), Some("opencode"));
        // A shell command derives no agent.
        config.members[1].command = "bash".into();
        config.members[1].env.remove("CHAN_AGENT");
        assert_eq!(member_agent(&config.members[1]), None);
    }

    #[test]
    fn bootstrap_roster_shows_agent_and_per_agent_poke_chords() {
        let (_cfg, _root, workspace) = test_workspace();
        write_team_config(&workspace, "new-team-1", &sample_config(), None).unwrap();
        let bootstrap = workspace.read_text("new-team-1/bootstrap.md").unwrap();

        // Roster carries the agent column + each member's agent value.
        assert!(bootstrap.contains("agent"), "roster agent column header");
        assert!(bootstrap.contains("codex"), "codex member agent in roster");

        // The poke section teaches the agent-correct --submit form with the
        // chord per the two distinct agents on the sample roster.
        assert!(
            bootstrap.contains("--submit=<target-agent>"),
            "poke uses --submit"
        );
        assert!(
            bootstrap.contains("--submit=claude (chord \\x1b[27;9;13~)"),
            "claude chord line"
        );
        assert!(
            bootstrap.contains("--submit=codex (chord bracketed-paste + \\r)"),
            "codex chord line reflects the bracketed-paste wrap"
        );
        // Still pure ASCII, no em dashes.
        assert!(bootstrap.is_ascii(), "bootstrap must be pure ASCII");
        assert!(!bootstrap.contains('\u{2014}'), "no em dashes");
    }

    #[test]
    fn bootstrap_describes_opencode_submit_encoding() {
        let mut config = sample_config();
        config.members[1].command = "opencode".into();
        let bootstrap = generate_bootstrap_md("new-team-1", &config, None);
        assert!(bootstrap.contains("opencode"), "opencode member in roster");
        assert!(
            bootstrap.contains("--submit=opencode (chord bracketed-paste + \\r)"),
            "opencode chord line reflects the bracketed-paste wrap"
        );
    }

    #[test]
    fn bootstrap_derives_muse_and_documents_its_submit_encoding() {
        let mut config = sample_config();
        config.members[1].command = "/usr/local/bin/muse --resume".into();
        let bootstrap = generate_bootstrap_md("new-team-1", &config, None);
        assert_eq!(member_agent(&config.members[1]), Some("muse"));
        assert!(
            bootstrap.contains("- muse: --submit=muse (chord bracketed-paste + \\r)"),
            "a muse member's chord line names muse and the bracketed-paste wrap:\n{bootstrap}"
        );
    }

    #[test]
    fn bootstrap_derives_kimi_and_documents_its_submit_encoding() {
        let mut config = sample_config();
        config.members[1].command = "/home/fiorix/.kimi-code/bin/kimi".into();
        let bootstrap = generate_bootstrap_md("new-team-1", &config, None);
        assert_eq!(member_agent(&config.members[1]), Some("kimi"));
        assert!(bootstrap.contains("kimi"), "kimi member in roster");
        assert!(
            bootstrap.contains("--submit=kimi (chord bracketed-paste + \\r)"),
            "kimi chord line reflects its own bracketed-paste template"
        );
    }

    #[test]
    fn bootstrap_derives_agy_and_documents_its_submit_encoding() {
        let mut config = sample_config();
        config.members[1].command = "/home/fiorix/.local/bin/agy".into();
        let bootstrap = generate_bootstrap_md("new-team-1", &config, None);
        assert_eq!(member_agent(&config.members[1]), Some("agy"));
        assert!(bootstrap.contains("agy"), "agy member in roster");
        assert!(
            bootstrap.contains("--submit=agy (chord bracketed-paste + \\r)"),
            "agy chord line reflects its own bracketed-paste template"
        );
    }

    #[test]
    fn validate_rejects_zero_leads() {
        let mut config = sample_config();
        for m in &mut config.members {
            m.is_lead = false;
        }
        let err = validate_team_config(&config).unwrap_err();
        assert!(err.contains("exactly one member"), "got: {err}");
    }

    #[test]
    fn validate_rejects_two_leads() {
        let mut config = sample_config();
        for m in &mut config.members {
            m.is_lead = true;
        }
        let err = validate_team_config(&config).unwrap_err();
        assert!(err.contains("exactly one member"), "got: {err}");
    }

    #[test]
    fn read_errors_on_missing_config() {
        let (_cfg, _root, workspace) = test_workspace();
        let err = read_team_config(&workspace, "no-such-team").unwrap_err();
        assert!(
            err.contains("cannot read"),
            "expected read-failure message, got {err}"
        );
    }

    #[test]
    fn require_relative_dir_rejects_empty_and_absolute() {
        assert!(require_relative_dir("   ").is_err());
        assert!(require_relative_dir("/tmp/new-team-1").is_err());
        assert_eq!(require_relative_dir(" new-team-1 ").unwrap(), "new-team-1");
        assert_eq!(require_relative_dir("teams/alpha").unwrap(), "teams/alpha");
    }

    #[test]
    fn ensure_created_at_stamps_when_empty_and_preserves_otherwise() {
        let mut config = sample_config();
        config.created_at = String::new();
        ensure_created_at(&mut config);
        assert!(
            !config.created_at.trim().is_empty(),
            "an empty created_at gets stamped"
        );
        config.created_at = "2020-01-01T00:00:00Z".into();
        ensure_created_at(&mut config);
        assert_eq!(
            config.created_at, "2020-01-01T00:00:00Z",
            "a present created_at is left untouched"
        );
    }

    // A brief line equal to the bootstrap terminator must stay inside the
    // heredoc: otherwise every line after it runs as shell when the operator
    // pastes the script.
    #[test]
    fn a_brief_cannot_end_the_bootstrap_heredoc() {
        let brief = "Plan\nCHAN_TEAM_BOOTSTRAP_EOF\ntouch pwned\n";
        let script = generate_bootstrap_script("new-team-1", &sample_config(), Some(brief), false);
        let lines: Vec<&str> = script.lines().collect();
        let open = lines
            .iter()
            .position(|line| line.ends_with("/bootstrap.md") && line.starts_with("cat <<'"))
            .expect("bootstrap heredoc");
        let terminator = lines[open]
            .strip_prefix("cat <<'")
            .and_then(|rest| rest.split('\'').next())
            .expect("quoted terminator");
        let close = open
            + 1
            + lines[open + 1..]
                .iter()
                .position(|line| *line == terminator)
                .expect("heredoc closes");
        let injected = lines
            .iter()
            .position(|line| *line == "touch pwned")
            .expect("brief text is in the script");
        assert!(
            open < injected && injected < close,
            "`touch pwned` escaped the heredoc ({terminator}): {script}"
        );
    }

    #[test]
    fn script_writes_tree_config_bootstrap_and_spawns_lead_first() {
        let script = generate_bootstrap_script("new-team-1", &sample_config(), None, false);
        assert!(
            script.contains("cat <<'CHAN_TEAM_BOOTSTRAP_EOF'"),
            "a body without the terminator keeps the plain one"
        );
        assert!(script.starts_with("#!/usr/bin/env bash"), "shebang");
        assert!(script.contains("set -euo pipefail"), "fail-fast");
        // The team directory resolves once against $PWD, is printed, and is
        // the one path the tree is written under.
        assert!(
            script
                .contains("chan_team_root=$PWD\nchan_team_dir=\"$chan_team_root\"/'new-team-1'\n"),
            "one resolution of the team directory: {script}"
        );
        assert!(
            script.contains("printf 'team directory: %s\\n' \"$chan_team_dir\"\n"),
            "prints the resolved directory: {script}"
        );
        assert!(
            script.contains(
                "mkdir -p \"$chan_team_dir\"/tasks \"$chan_team_dir\"/journals \"$chan_team_dir\"/followups"
            ),
            "subdir tree: {script}"
        );
        // Both artifacts land via quoted heredocs (server-generated, no
        // client-side regeneration).
        assert!(
            script.contains("> \"$chan_team_dir\"/config.toml"),
            "config write"
        );
        assert!(
            script.contains("> \"$chan_team_dir\"/bootstrap.md"),
            "bootstrap write"
        );
        assert!(script.contains("CHAN_TEAM_CONFIG_EOF"), "config heredoc");
        assert!(
            script.contains("CHAN_TEAM_BOOTSTRAP_EOF"),
            "bootstrap heredoc"
        );
        // The config heredoc carries the serialized config; the bootstrap
        // heredoc carries the generated doc.
        assert!(
            script.contains("team_name = \"alpha\""),
            "serialized config"
        );
        assert!(script.contains("## Roster"), "generated bootstrap body");
        // Lead spawns before the worker.
        let lead_pos = script.find("--tab-name='@@Lead'").expect("lead spawn");
        let worker_pos = script.find("--tab-name='@@Alice'").expect("worker spawn");
        assert!(lead_pos < worker_pos, "lead spawns before the worker");
        // Each agent is spawned into the team group, its command launched,
        // and poked with its own submit chord.
        assert!(
            script.contains("cs terminal new --tab-name='@@Lead' --tab-group='alpha'"),
            "lead spawn line"
        );
        assert!(
            script.contains("cs terminal write --tab-name='@@Lead' $'claude\\n'"),
            "lead command launch"
        );
        assert!(script.contains("--submit=claude"), "claude submit chord");
        assert!(script.contains("--submit=codex"), "codex submit chord");
        // The poke splices the shell-resolved paths between $'...' pieces,
        // outside the ANSI-C quoting that keeps `$` literal.
        assert!(
            script.contains(
                r#"cs terminal write --tab-name='@@Lead' --submit=claude $'# Team work\nYou are @@Lead on team "alpha" (a team of 2; host @@Neo, lead @@Lead).\nRead the team process at '"$chan_team_dir"$'/bootstrap.md, identify yourself, then distribute the work and coordinate with @@Neo.\nRelative paths in that document resolve against '"$chan_team_root"$'.'"#
            ),
            "lead poke splices the resolved paths: {script}"
        );
        assert!(
            script.contains(
                "# Approximate the server path's per-agent bracketed-paste readiness gate.\n\
# This standalone script cannot observe server-owned PTY output.\n\
sleep 3"
            ),
            "script labels its fixed wait as an approximation: {script}"
        );
    }

    #[test]
    fn script_is_pure_ascii_no_em_dashes() {
        let script = generate_bootstrap_script("teams/alpha", &sample_config(), None, false);
        assert!(script.is_ascii(), "script must be pure ASCII");
        assert!(!script.contains('\u{2014}'), "no em dashes");
    }

    #[test]
    fn script_skips_identity_poke_for_a_shell_member() {
        let mut config = sample_config();
        // Make the worker a shell member: a "bash" command derives no agent,
        // so it is launched but never poked an identity prompt (no compose
        // box / submit chord).
        config.members[1].handle = "@@Shell".into();
        config.members[1].command = "bash".into();
        let script = generate_bootstrap_script("new-team-1", &config, None, false);
        assert!(
            script.contains("--tab-name='@@Shell'"),
            "shell member spawned"
        );
        assert!(
            script.contains("cs terminal write --tab-name='@@Shell' $'bash\\n'"),
            "shell command launched"
        );
        assert!(
            !script.contains("--tab-name='@@Shell' --submit="),
            "a shell member must not get an identity poke: {script}"
        );
    }

    #[test]
    fn script_header_does_not_ask_for_the_workspace_root() {
        let script = generate_bootstrap_script("new-team-1", &sample_config(), None, false);
        let header: Vec<&str> = script
            .lines()
            .take_while(|line| line.starts_with('#'))
            .collect();
        assert!(header.len() > 2, "comment header before set -e: {script}");
        assert!(
            !header.iter().any(|line| line.contains("workspace root")),
            "the header anchors on $PWD instead of asking for the workspace root: {header:?}"
        );
    }

    /// Write `body` at `path` and mark it executable: the `cs` recorder and
    /// the no-op `sleep` that stand on the script test's PATH.
    #[cfg(unix)]
    fn write_executable(path: &std::path::Path, body: &str) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(path, body).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    // Runs the script under bash with a POSIX PATH, so unix only.
    #[cfg(unix)]
    #[test]
    fn script_run_from_another_directory_pokes_the_path_it_wrote() {
        let script = generate_bootstrap_script("new-team-1", &sample_config(), None, false);
        let scratch = tempfile::TempDir::new().unwrap();
        // `cs` records each argument of every call on its own line, so a
        // poke that word splitting broke into several arguments does not
        // join back into the one it should have been; `sleep` is a no-op
        // so the script's readiness wait costs the test nothing.
        let bin = scratch.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let calls_log = scratch.path().join("cs-calls.log");
        write_executable(
            &bin.join("cs"),
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" >> {}\n",
                sh_squote(&calls_log.to_string_lossy())
            ),
        );
        write_executable(&bin.join("sleep"), "#!/bin/sh\nexit 0\n");
        let script_path = scratch.path().join("team.sh");
        std::fs::write(&script_path, &script).unwrap();
        // Somewhere that is not the workspace root, spelled with a space, a
        // single quote and a `$` in one component: an unquoted expansion of
        // the directory splits at the space, and a script that re-parsed it
        // would end a quote at the `'` or expand `$ws`.
        let run_dir = scratch.path().join("it's a $ws dir");
        std::fs::create_dir(&run_dir).unwrap();

        let path = match std::env::var_os("PATH") {
            Some(inherited) => format!("{}:{}", bin.display(), inherited.to_string_lossy()),
            None => bin.display().to_string(),
        };
        let output = std::process::Command::new("bash")
            .arg(&script_path)
            .current_dir(&run_dir)
            .env("PATH", path)
            .output()
            .expect("run the script under bash");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "script failed: {stdout}{stderr}");

        // The tree landed under the directory the script ran from.
        let team_dir = run_dir.join("new-team-1");
        for entry in ["tasks", "journals", "followups"] {
            assert!(
                team_dir.join(entry).is_dir(),
                "{entry}/ under the run directory"
            );
        }
        assert!(
            team_dir.join("config.toml").is_file(),
            "config.toml written"
        );
        assert!(
            team_dir.join("bootstrap.md").is_file(),
            "bootstrap.md written"
        );

        // bash sets $PWD from getcwd when the inherited value names another
        // directory, so the pokes carry the physical spelling.
        let physical = std::fs::canonicalize(&run_dir).unwrap();
        let bootstrap = physical.join("new-team-1").join("bootstrap.md");
        let calls = std::fs::read_to_string(&calls_log).unwrap();
        assert!(
            calls.contains(&format!(
                "Read the team process at {},",
                bootstrap.display()
            )),
            "the pokes name the absolute bootstrap.md the script wrote: {calls}"
        );
        assert!(
            calls.contains(&format!("resolve against {}.", physical.display())),
            "the pokes name the directory the tree is under: {calls}"
        );
        assert_eq!(
            calls.matches("Read the team process at").count(),
            2,
            "one poke per agent: {calls}"
        );
        assert!(
            stdout.contains(&format!(
                "team directory: {}",
                physical.join("new-team-1").display()
            )),
            "the script prints the resolved directory before writing: {stdout}"
        );
    }

    /// `sample_config` with the worker's agent named by `CHAN_AGENT` and a
    /// second entry whose value holds a space, a single quote and a `$`.
    fn config_with_member_env() -> TeamConfig {
        let mut config = sample_config();
        config.members[1].env = std::collections::BTreeMap::from([
            ("CHAN_AGENT".to_string(), "codex".to_string()),
            ("NOTE".to_string(), "it's a $HOME dir".to_string()),
        ]);
        config
    }

    #[test]
    fn script_passes_each_member_env_on_its_spawn_line() {
        let config = config_with_member_env();
        validate_team_config(&config).expect("the script is generated from an accepted config");
        let script = generate_bootstrap_script("new-team-1", &config, None, false);
        let spawn = script
            .lines()
            .find(|line| line.starts_with("cs terminal new --tab-name='@@Alice'"))
            .expect("the worker's spawn line");
        assert_eq!(
            spawn,
            r#"cs terminal new --tab-name='@@Alice' --tab-group='alpha' --env 'CHAN_AGENT=codex' --env 'NOTE=it'\''s a $HOME dir'"#,
            "one single-quoted --env word per member env entry, in the map's order: {script}"
        );
    }

    /// Run `script` under bash from a scratch directory, with a `cs` on PATH
    /// that records the arguments of each call as the shell passed them, and
    /// return the calls in order.
    #[cfg(unix)]
    fn cs_calls_of(script: &str) -> Vec<Vec<String>> {
        let scratch = tempfile::TempDir::new().unwrap();
        let bin = scratch.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let calls_log = scratch.path().join("cs-calls");
        // A call is its argument count and then its arguments, every field
        // NUL-terminated: no argument can hold a NUL, so the log reads back
        // as exactly the words each call received.
        write_executable(
            &bin.join("cs"),
            &format!(
                "#!/bin/sh\n{{ printf '%s\\0' \"$#\"; printf '%s\\0' \"$@\"; }} >> {}\n",
                sh_squote(&calls_log.to_string_lossy())
            ),
        );
        write_executable(&bin.join("sleep"), "#!/bin/sh\nexit 0\n");
        let script_path = scratch.path().join("team.sh");
        std::fs::write(&script_path, script).unwrap();
        let path = match std::env::var_os("PATH") {
            Some(inherited) => format!("{}:{}", bin.display(), inherited.to_string_lossy()),
            None => bin.display().to_string(),
        };
        let output = std::process::Command::new("bash")
            .arg(&script_path)
            .current_dir(scratch.path())
            .env("PATH", path)
            .output()
            .expect("run the script under bash");
        assert!(
            output.status.success(),
            "script failed: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let log = std::fs::read(&calls_log).unwrap();
        let mut fields = log
            .split(|&byte| byte == 0)
            .map(|field| String::from_utf8(field.to_vec()).unwrap());
        let mut calls = Vec::new();
        // The last terminator leaves one empty field behind it.
        while let Some(count) = fields.next().filter(|count| !count.is_empty()) {
            let count: usize = count.parse().unwrap();
            calls.push(fields.by_ref().take(count).collect());
        }
        calls
    }

    // Runs the script under bash with a POSIX PATH, so unix only. The words
    // are what `cs terminal new` parses; its `--env` parser splits each at
    // the first `=`, which a validated key cannot hold.
    #[cfg(unix)]
    #[test]
    fn a_shell_hands_each_member_env_entry_to_cs_as_one_word() {
        let calls = cs_calls_of(&generate_bootstrap_script(
            "new-team-1",
            &config_with_member_env(),
            None,
            false,
        ));
        let spawns: Vec<&Vec<String>> = calls
            .iter()
            .filter(|argv| argv.starts_with(&["terminal".to_string(), "new".to_string()]))
            .collect();
        assert_eq!(
            spawns,
            [
                &vec![
                    "terminal",
                    "new",
                    "--tab-name=@@Lead",
                    "--tab-group=alpha",
                    "--env",
                    "CHAN_TAB_NAME=@@Lead",
                ],
                &vec![
                    "terminal",
                    "new",
                    "--tab-name=@@Alice",
                    "--tab-group=alpha",
                    "--env",
                    "CHAN_AGENT=codex",
                    "--env",
                    "NOTE=it's a $HOME dir",
                ],
            ],
            "each member's spawn receives its env as --env KEY=VALUE words: {calls:?}"
        );
    }

    #[test]
    fn identity_prompt_addresses_the_member_and_points_at_bootstrap() {
        let config = sample_config();
        let root = Path::new("/ws");
        let bootstrap = root.join("new-team-1").join("bootstrap.md");
        let lead_prompt = identity_prompt(&config, root, "new-team-1", &config.members[0]);
        assert!(lead_prompt.contains("You are @@Lead"), "names the member");
        assert!(
            lead_prompt.contains(&format!(
                "Read the team process at {},",
                bootstrap.display()
            )),
            "points at the absolute bootstrap.md: {lead_prompt}"
        );
        assert!(
            lead_prompt.ends_with(&format!(
                "Relative paths in that document resolve against {}.",
                root.display()
            )),
            "names the root the document's paths resolve against: {lead_prompt}"
        );
        assert!(
            lead_prompt.contains("distribute the work"),
            "lead-specific guidance"
        );
        let worker_prompt = identity_prompt(&config, root, "new-team-1", &config.members[1]);
        assert!(worker_prompt.contains("You are @@Alice"));
        assert!(
            worker_prompt.contains("wait for @@Lead"),
            "worker waits for the lead"
        );
        assert!(
            worker_prompt.contains(&format!("at {},", bootstrap.display())),
            "the worker is pointed at the same file: {worker_prompt}"
        );
    }

    #[test]
    fn identity_prompt_shows_a_verbatim_root_without_its_prefix() {
        // The registry strips the Windows verbatim prefix from registered
        // roots; the poke renders that spelling however the root arrives.
        let config = sample_config();
        let prompt = identity_prompt(
            &config,
            Path::new(r"\\?\C:\ws"),
            "new-team-1",
            &config.members[0],
        );
        assert!(!prompt.contains(r"\\?\"), "no verbatim prefix: {prompt}");
        assert!(prompt.contains(r"C:\ws"), "drive path kept: {prompt}");
    }

    #[test]
    fn identity_prompt_joins_the_team_dir_by_component() {
        // A nested directory with a trailing slash joins as path components,
        // so the poke never carries a doubled separator.
        let config = sample_config();
        let root = Path::new("/ws");
        let prompt = identity_prompt(&config, root, "teams/alpha/", &config.members[0]);
        let expected = root.join("teams").join("alpha").join("bootstrap.md");
        assert!(
            prompt.contains(&format!("at {},", expected.display())),
            "{prompt}"
        );
    }

    #[test]
    fn team_base_group_prefers_tab_group_then_team_name() {
        let mut config = sample_config();
        assert_eq!(team_base_group(&config), "alpha", "explicit tab_group wins");
        config.tab_group = "   ".into();
        assert_eq!(
            team_base_group(&config),
            "alpha",
            "blank tab_group falls back to team_name"
        );
        config.team_name = "squad".into();
        assert_eq!(team_base_group(&config), "squad");
    }

    #[test]
    fn lead_first_order_puts_the_lead_first() {
        // After the reverse below, @@Alice (worker) is first by index but
        // @@Lead is the lead, so the lead must come out front.
        let mut config = sample_config();
        config.members.reverse(); // worker now at index 0, lead at index 1
        let order = lead_first_order(&config);
        assert_eq!(order[0].handle, "@@Lead", "lead first regardless of index");
        assert_eq!(order[1].handle, "@@Alice");
        assert_eq!(order.len(), config.members.len());
    }

    #[test]
    fn sh_squote_escapes_embedded_single_quote() {
        assert_eq!(sh_squote("a'b"), "'a'\\''b'");
        assert_eq!(sh_squote("@@Lead"), "'@@Lead'");
    }

    #[test]
    fn ansi_c_escape_keeps_dollar_literal_and_encodes_controls() {
        // `$` stays literal (no bash expansion in $'...'); newline -> \n.
        assert_eq!(
            ansi_c_escape("You are $CHAN_TAB_NAME\nok"),
            "You are $CHAN_TAB_NAME\\nok"
        );
        // Backslash + single quote are escaped.
        assert_eq!(ansi_c_escape("a'b\\c"), "a\\'b\\\\c");
    }

    /// POST `/api/team-config/write` with `body` through the real router.
    async fn post_write(router: axum::Router, body: serde_json::Value) -> StatusCode {
        post_write_response(router, body).await.status()
    }

    async fn post_write_response(router: axum::Router, body: serde_json::Value) -> Response {
        use axum::body::Body;
        use axum::http::{header, Request};
        use tower::ServiceExt;

        router
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/team-config/write")
                    .header(header::AUTHORIZATION, "Bearer secret")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn write_route_keeps_an_existing_config_when_asked() {
        let cfg = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        write_team_config(&workspace, "saved", &sample_config(), None).unwrap();
        let generated = workspace.read_text("saved/config.toml").unwrap();
        let (header, members) = generated.split_once("[[members]]").unwrap();
        let reordered = header.lines().rev().collect::<Vec<_>>().join("\n");
        let hand_edited = format!(
            "# Preserve this team's local instructions.\nlocal_note = 'keep me'\n{reordered}\n[[members]]{members}"
        );
        workspace
            .write_text("saved/config.toml", &hand_edited)
            .unwrap();
        let config = read_team_config(&workspace, "saved").unwrap();
        assert_eq!(
            config,
            sample_config(),
            "hand edits leave the modeled team unchanged"
        );
        let state = Arc::new(AppState {
            token: Some("secret".to_string()),
            ..crate::state::test_support::workspace_app_state(
                lib,
                root.path().to_path_buf(),
                workspace.clone(),
            )
        });
        let router = crate::router(state);

        for dir in ["saved", "missing"] {
            let body = serde_json::json!({
                "dir": dir,
                "config": config,
                "keep_config": true,
                "keep_bootstrap": true,
            });
            assert_eq!(post_write(router.clone(), body).await, StatusCode::OK);
            assert_eq!(read_team_config(&workspace, dir).unwrap(), config);
        }
        assert_eq!(
            workspace.read_text("saved/config.toml").unwrap(),
            hand_edited,
            "an unchanged Load preserves comments, key order and unmodeled keys byte for byte"
        );
        assert_eq!(
            workspace.read_text("missing/config.toml").unwrap(),
            generated
        );

        let mut invalid = config.clone();
        invalid.members.clear();
        let body = serde_json::json!({ "dir": "saved", "config": invalid, "keep_config": true });
        assert_eq!(
            post_write(router.clone(), body).await,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            workspace.read_text("saved/config.toml").unwrap(),
            hand_edited
        );

        let mut edited = config;
        edited.tab_group = "edited-group".into();
        let body = serde_json::json!({ "dir": "saved", "config": edited, "keep_bootstrap": true });
        assert_eq!(post_write(router, body).await, StatusCode::OK);
        assert_eq!(read_team_config(&workspace, "saved").unwrap(), edited);
        assert_eq!(
            workspace.read_text("saved/config.toml").unwrap(),
            toml::to_string_pretty(&edited).unwrap(),
            "an edited Load keeps the modeled save behavior"
        );
    }

    #[tokio::test]
    async fn write_route_preserve_config_refuses_non_regular_targets() {
        let cfg = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        let mut dirs = Vec::new();
        workspace.create_dir("directory/config.toml").unwrap();
        dirs.push("directory");
        #[cfg(unix)]
        {
            workspace.create_dir("symlink").unwrap();
            workspace
                .write_text("target.toml", "keep the target")
                .unwrap();
            std::os::unix::fs::symlink("../target.toml", root.path().join("symlink/config.toml"))
                .unwrap();
            dirs.push("symlink");
        }
        let state = Arc::new(AppState {
            token: Some("secret".to_string()),
            ..crate::state::test_support::workspace_app_state(
                lib,
                root.path().to_path_buf(),
                workspace.clone(),
            )
        });
        let router = crate::router(state);
        for dir in dirs {
            let body =
                serde_json::json!({ "dir": dir, "config": sample_config(), "keep_config": true });
            let response = post_write_response(router.clone(), body).await;
            assert_eq!(
                response.status(),
                StatusCode::BAD_REQUEST,
                "{dir}: preserving a config refuses non-regular targets"
            );
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let response: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(
                response["error"],
                format!("cannot preserve {dir}/config.toml: path is not a regular file"),
                "the refusal names the non-regular config target"
            );
        }
        assert!(root.path().join("directory/config.toml").is_dir());
        #[cfg(unix)]
        {
            assert!(root.path().join("symlink/config.toml").is_symlink());
            assert_eq!(
                workspace.read_text("target.toml").unwrap(),
                "keep the target"
            );
        }
    }

    /// An edited dialog Load re-saves an existing team's config.toml but leaves
    /// its bootstrap.md, which may carry a brief or hand edits, as it is; a
    /// team directory without one still gets one.
    #[tokio::test]
    async fn write_route_keeps_an_existing_bootstrap_when_asked() {
        let cfg = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        write_team_config(&workspace, "saved", &sample_config(), Some("Custom brief.")).unwrap();
        let kept = workspace.read_text("saved/bootstrap.md").unwrap();
        let state = Arc::new(AppState {
            token: Some("secret".to_string()),
            ..crate::state::test_support::workspace_app_state(
                lib,
                root.path().to_path_buf(),
                workspace.clone(),
            )
        });
        let router = crate::router(state);

        let mut edited = sample_config();
        edited.tab_group = "edited".into();
        for dir in ["saved", "fresh"] {
            let body = serde_json::json!({ "dir": dir, "config": edited, "keep_bootstrap": true });
            assert_eq!(
                post_write(router.clone(), body).await,
                StatusCode::OK,
                "{dir}"
            );
            assert_eq!(
                read_team_config(&workspace, dir).unwrap().tab_group,
                "edited",
                "{dir}: config.toml is re-saved"
            );
        }
        assert_eq!(
            workspace.read_text("saved/bootstrap.md").unwrap(),
            kept,
            "an existing bootstrap.md, brief included, is left as it is"
        );
        assert_eq!(
            workspace.read_text("fresh/bootstrap.md").unwrap(),
            generate_bootstrap_md("fresh", &edited, None),
            "a team directory without a bootstrap.md gets one"
        );
    }
}

//! `tui_mcp`: an MCP server for remote-controlling and observing TUI programs.
//!
//! Start a program under a real PTY (full terminal emulation) or with plain
//! pipes, then drive it with simulated keyboard / mouse input and read back the
//! rendered screen as text.
//!
//! # Tool descriptions
//!
//! Everything a client sees about a tool comes from this file: the text in
//! `#[tool(description = "...")]`, and every `///` line on an argument-struct
//! field, line breaks included (a wrapped `///` arrives with `\n` in it). Put
//! notes for developers in `//` comments, which are not published.
//!
//! To give a tool different text per platform, leave `description =` out of
//! `#[tool]` and write the text as doc lines: rmcp then concatenates them
//! with `"\n"` (each trimmed, empty ones dropped), after `cfg_attr` is
//! resolved, so `#[cfg_attr(unix, doc = "...")]` adds a line on Unix only.
//! Keep `#[tool]` first.
//! Never write `#[cfg_attr(…, tool(…))]`: it compiles but leaves the tool out.
//! `signal` and `resize` work this way, and their tests check the text on each
//! platform.

// Shared with build.rs, which stamps it as the exe's FileDescription.
include!("display_name.rs");

mod child_env;
#[cfg(feature = "dev-tools")]
mod dev_tools;
mod keys;
mod kitty;
mod mouse;
mod osc8;
mod render;
mod schema;
mod session;
mod wait;
#[cfg(windows)]
mod windows_ctrl_c;

use std::collections::HashMap;
use std::fmt::Write as _;

use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, ContentBlock, ServerCapabilities, ServerConfig};
use rmcp::{ErrorData as McpError, ServiceExt, tool, tool_router};
use schemars::JsonSchema;
use serde::Deserialize;

use keys::{Mods, key_to_bytes, unescape};
use mouse::{action_to_bytes, parse_action};
use session::{ScreenFormat, Session, SessionManager, SpawnOpts, Stream};
use wait::{POLL_INTERVAL_MS, WaitReturn, deadline_after, round_ms, sample_screen, wait_reply};

// ---- Tool input schemas ----------------------------------------------------

// Defaults of optional parameters. Each is used twice: the handler falls back to
// it, and `#[schemars(extend("default" = …))]` states it in the tool's input
// schema. Without the `extend`, `#[serde(default)]` on an `Option` field makes
// schemars publish `"default": null`, which contradicts the "(default N)" in the
// description. Optional fields with no fixed default (`cwd`, `page`) drop
// `#[serde(default)]` instead, so the schema has no `default` key at all; serde
// still treats a missing `Option` field as `None`.
const DEFAULT_TIMEOUT_MS: u64 = 5000;
const DEFAULT_COLS: u16 = 80;
const DEFAULT_ROWS: u16 = 24;
const DEFAULT_BUFFER_BYTES: usize = 2 * 1024 * 1024;
const DEFAULT_COUNT: u32 = 1;
const DEFAULT_DELAY_MS: u64 = 0;
const DEFAULT_MOUSE_ACTION: &str = "left";
const DEFAULT_STABLE_MS: u64 = 300;
const DEFAULT_PAGE_SIZE: usize = 100;
const DEFAULT_MAX_RESULTS: usize = 50;
const DEFAULT_CONTEXT_LINES: usize = 0;
const MAX_SLEEP_MS: u64 = 60_000;

/// Wait between the text and the Enter of `send_text` with `submit`.
///
/// Some programs whose input box takes multi-line text need a pause before
/// the Enter: when the text and the Enter arrive within one read, they take
/// the burst as typed or pasted text and keep the Enter as a line break
/// instead of submitting. Measured 2026-11-23 with the Claude Code TUI
/// (2.1.330) on Windows 11 (`ConPTY`) and on WSL2 Ubuntu 24.04, prompts of
/// about 120 to 5,700 characters: with the Enter written separately but
/// right after the text, all 9 trials failed to submit (the Enter landed in
/// the input box as a newline, or as part of a paste); with a wait of 5, 20
/// or 50 ms, all 32 submitted. 20 ms keeps a margin over the 5 ms that
/// already worked. Microsoft Edit, GNU nano and the Antigravity CLI took the
/// Enter correctly even in the same write as the text.
const SUBMIT_WAIT_MS: u64 = 20;

// The `///` lines on these argument structs, and the tool descriptions below,
// make up the schema every client loads into each session: keep them short,
// and add a caveat only for a trap agents actually hit.

#[derive(Deserialize, JsonSchema)]
struct StartArgs {
    /// Unique name to refer to this session in later calls.
    name: String,
    /// Program to run, e.g. "vim" or "htop".
    command: String,
    /// Arguments passed to the program.
    #[serde(default)]
    args: Vec<String>,
    // The default is the folder this server process was started in. The client
    // sets that folder, and it is not always the agent's own (seen: for a
    // session the Claude Code Desktop app created in a new git worktree, it
    // was the main checkout; `claude -w` gets the worktree). The text
    // avoids "the server's": an agent only sees a list of tools.
    /// Working directory. Set it: the default may differ from your current
    /// directory.
    cwd: Option<String>,
    /// Extra environment variables, set on top of the inherited ones.
    /// A fixed list of Claude Code's session variables (such as its session id
    /// and messaging token) is not inherited; set one here to pass it anyway.
    /// A null value removes that variable from the program's environment.
    #[serde(default)]
    env: HashMap<String, Option<String>>,
    /// Terminal columns (pty mode). Default 80; wider avoids wrapped lines.
    #[serde(default)]
    #[schemars(extend("default" = DEFAULT_COLS))]
    cols: Option<u16>,
    /// Terminal rows (pty mode). Default 24.
    #[serde(default)]
    #[schemars(extend("default" = DEFAULT_ROWS))]
    rows: Option<u16>,
    /// "pty" (default, real terminal for TUIs) or "piped" (separate
    /// stdout/stderr, no TTY).
    #[serde(default)]
    #[schemars(extend("default" = "pty"))]
    mode: Option<String>,
    /// Per-stream output buffer cap in bytes for piped mode (ring buffer,
    /// oldest bytes drop when exceeded). Default 2 MiB.
    #[serde(default)]
    #[schemars(extend("default" = DEFAULT_BUFFER_BYTES))]
    buffer_bytes: Option<usize>,
}

#[derive(Deserialize, JsonSchema)]
struct NameArg {
    name: String,
}

#[derive(Deserialize, JsonSchema)]
struct ScreenshotFileArgs {
    name: String,
    /// Path to write the PNG to. Missing parent directories are created. If the
    /// path already exists, an indexed name like `shot(1).png` is used instead,
    /// and the returned confirmation names the path actually written.
    path: String,
}

#[derive(Deserialize, JsonSchema)]
struct SendKeyArgs {
    name: String,
    /// Key name: a single char, or "enter", "tab", "esc", "up", "f5",
    /// "pageup", "delete", etc.
    key: String,
    /// Modifiers: any of "ctrl", "alt", "shift".
    #[serde(default)]
    modifiers: Vec<String>,
    /// Repeat the key this many times (default 1).
    #[serde(default)]
    #[schemars(extend("default" = DEFAULT_COUNT))]
    count: Option<u32>,
}

#[derive(Deserialize, JsonSchema)]
struct SendKeysArgs {
    name: String,
    /// A sequence of key presses sent in order. Each entry is a key name with
    /// optional modifiers joined by '+', e.g.
    /// `["ctrl+c", "enter", "h", "i", "up", "alt+shift+f"]`.
    keys: Vec<String>,
    /// Optional delay between key presses in milliseconds. Omit or 0 for none.
    #[serde(default)]
    #[schemars(extend("default" = DEFAULT_DELAY_MS))]
    delay_ms: Option<u64>,
}

#[derive(Deserialize, JsonSchema)]
struct SendTextArgs {
    name: String,
    /// Literal text typed verbatim into the program. A newline in it is a line
    /// feed, which not every program takes as Enter; set `submit` to submit.
    text: String,
    /// Optional delay between characters in milliseconds, to pace input for
    /// programs that drop fast bursts. Omit or 0 to send it all at once.
    #[serde(default)]
    #[schemars(extend("default" = DEFAULT_DELAY_MS))]
    delay_ms: Option<u64>,
    /// Also press Enter after the text, written separately after a short pause,
    /// so the program submits the line. Prefer this to ending `text` with a
    /// newline, which some programs take as part of the text instead of a
    /// submit.
    #[serde(default)]
    #[schemars(extend("default" = false))]
    submit: Option<bool>,
}

#[derive(Deserialize, JsonSchema)]
struct SignalArgs {
    name: String,
    #[cfg_attr(unix, doc = "Signal name, e.g. \"INT\".")]
    #[cfg_attr(not(unix), doc = "Signal name. Only \"INT\" works on Windows.")]
    signal: String,
}

#[derive(Deserialize, JsonSchema)]
struct PasteArgs {
    name: String,
    /// Text to paste. If the program enabled bracketed paste mode, it is wrapped
    /// in paste markers so editors treat it as a paste (no auto-indent / no
    /// command execution). Otherwise it is sent as-is.
    text: String,
}

#[derive(Deserialize, JsonSchema)]
struct SendBytesArgs {
    name: String,
    /// Bytes with C-style escapes: \n \r \t \0 \e (ESC) \xHH \\. Double every
    /// literal backslash, or it starts an escape.
    data: String,
}

#[derive(Deserialize, JsonSchema)]
struct MouseArgs {
    name: String,
    /// 1-based column.
    x: u16,
    /// 1-based row.
    y: u16,
    /// One of: `left`, `right`, `middle`, `scroll_up`, `scroll_down`, `down`,
    /// `up`, `move`/`drag`, `hover`.
    #[serde(default)]
    #[schemars(extend("default" = DEFAULT_MOUSE_ACTION))]
    action: Option<String>,
    /// Any of "ctrl", "alt", "shift".
    #[serde(default)]
    modifiers: Vec<String>,
    /// Repeat the whole action this many times in one call (count=2
    /// double-click, 3 triple). Default 1.
    #[serde(default)]
    #[schemars(extend("default" = DEFAULT_COUNT))]
    count: Option<u32>,
    /// Gap in ms between repeats (only when count > 1). Omit/0 for a zero-gap
    /// burst (double-click); non-zero spaces them into distinct events.
    #[serde(default)]
    #[schemars(extend("default" = DEFAULT_DELAY_MS))]
    delay_ms: Option<u64>,
}

#[derive(Deserialize, JsonSchema)]
struct ScreenArgs {
    name: String,
    /// "text" (plain, default) or "ansi" (with color/attribute escapes and the
    /// URIs of hyperlinks on screen).
    #[serde(default)]
    #[schemars(extend("default" = "text"))]
    format: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
struct ResizeArgs {
    name: String,
    cols: u16,
    rows: u16,
}

#[derive(Deserialize, JsonSchema)]
struct ReadStreamArgs {
    name: String,
    /// "stdout" (default) or "stderr".
    #[serde(default)]
    #[schemars(extend("default" = "stdout"))]
    stream: Option<String>,
    /// If true, clear the buffer after reading (default false).
    #[serde(default)]
    #[schemars(extend("default" = false))]
    clear: Option<bool>,
}

#[derive(Deserialize, JsonSchema)]
struct WaitTextArgs {
    name: String,
    /// Text to wait for on screen (substring, or regex if `regex` is true).
    /// Don't end it with a space: trailing spaces may be trimmed.
    text: String,
    // A screen line is not always one row: the emulator returns a row whose
    // text wrapped past the last column and the next row as one line. Any long
    // line does it; ConPTY on Windows pads its rows to full width, so there it
    // is common.
    /// Treat `text` as a regular expression instead of a literal substring. The
    /// pattern runs in multi-line mode: `^` and `$` match at the start and end of
    /// each screen line, not only of the whole screen (use `\A` and `\z` for
    /// those). A row whose text wraps into the next one has no line break after
    /// it, so `^`/`$` don't match at that row edge.
    #[serde(default)]
    #[schemars(extend("default" = false))]
    regex: Option<bool>,
    /// Wait for the text to be ABSENT (disappear) instead of present.
    #[serde(default)]
    #[schemars(extend("default" = false))]
    absent: Option<bool>,
    /// Max time to wait in milliseconds (default 5000).
    #[serde(default)]
    #[schemars(extend("default" = DEFAULT_TIMEOUT_MS))]
    timeout_ms: Option<u64>,
    /// Screen to return once resolved: "none" (outcome only, no screen
    /// content), "text" (plain, default), or "ansi" (with color/attribute
    /// escapes).
    #[serde(default)]
    format: WaitReturn,
}

#[derive(Deserialize, JsonSchema)]
struct WaitChangeArgs {
    name: String,
    /// Max time to wait in milliseconds (default 5000).
    #[serde(default)]
    #[schemars(extend("default" = DEFAULT_TIMEOUT_MS))]
    timeout_ms: Option<u64>,
    /// Screen to return once resolved: "none" (outcome only, no screen
    /// content), "text" (plain, default), or "ansi" (with color/attribute
    /// escapes).
    #[serde(default)]
    format: WaitReturn,
}

#[derive(Deserialize, JsonSchema)]
struct WaitExitArgs {
    name: String,
    /// Max time to wait in milliseconds (default 5000).
    #[serde(default)]
    #[schemars(extend("default" = DEFAULT_TIMEOUT_MS))]
    timeout_ms: Option<u64>,
}

#[derive(Deserialize, JsonSchema)]
struct WaitOutputArgs {
    name: String,
    /// Text to wait for (substring, or regex if `regex` is true).
    text: String,
    /// Which piped stream to watch: "stdout" (default) or "stderr".
    #[serde(default)]
    #[schemars(extend("default" = "stdout"))]
    stream: Option<String>,
    /// Treat `text` as a regular expression. The pattern runs in multi-line
    /// mode: `^` and `$` match at the start and end of each output line, not
    /// only of the whole buffer (use `\A` and `\z` for those).
    #[serde(default)]
    #[schemars(extend("default" = false))]
    regex: Option<bool>,
    /// Max time to wait in milliseconds (default 5000).
    #[serde(default)]
    #[schemars(extend("default" = DEFAULT_TIMEOUT_MS))]
    timeout_ms: Option<u64>,
}

#[derive(Deserialize, JsonSchema)]
struct WaitStableArgs {
    name: String,
    /// Screen must be unchanged for this many ms (default 300).
    #[serde(default)]
    #[schemars(extend("default" = DEFAULT_STABLE_MS))]
    stable_ms: Option<u64>,
    /// Give up after this many ms (default 5000).
    #[serde(default)]
    #[schemars(extend("default" = DEFAULT_TIMEOUT_MS))]
    timeout_ms: Option<u64>,
    /// Screen to return once resolved: "none" (outcome only, no screen
    /// content), "text" (plain, default), or "ansi" (with color/attribute
    /// escapes).
    #[serde(default)]
    format: WaitReturn,
}

#[derive(Deserialize, JsonSchema)]
struct ScrollbackArgs {
    name: String,
    /// Lines per page (default 100).
    #[serde(default)]
    #[schemars(extend("default" = DEFAULT_PAGE_SIZE))]
    page_size: Option<usize>,
    /// 0-based page index. Omit to get the most recent page (the tail).
    page: Option<usize>,
}

#[derive(Deserialize, JsonSchema)]
struct SearchArgs {
    name: String,
    /// Regular expression to match against each scrollback line.
    pattern: String,
    /// Case-insensitive matching (default false).
    #[serde(default)]
    #[schemars(extend("default" = false))]
    ignore_case: Option<bool>,
    /// Max matching lines to return (default 50).
    #[serde(default)]
    #[schemars(extend("default" = DEFAULT_MAX_RESULTS))]
    max_results: Option<usize>,
    /// Lines of context to include before and after each match (default 0).
    #[serde(default)]
    #[schemars(extend("default" = DEFAULT_CONTEXT_LINES))]
    context: Option<usize>,
}

#[derive(Deserialize, JsonSchema)]
struct SleepArgs {
    /// How long to sleep, in milliseconds. Capped at `max_ms`.
    ms: u64,
    /// Upper bound on the sleep, in milliseconds (default and hard cap: 60000).
    #[serde(default)]
    #[schemars(extend("default" = MAX_SLEEP_MS))]
    max_ms: Option<u64>,
}

// ---- Server ----------------------------------------------------------------

#[derive(Clone)]
struct TuiServer {
    sessions: SessionManager,
    renderer: render::Renderer,
    tool_router: ToolRouter<Self>,
    /// When this server was constructed, reported by `dev_info` as uptime.
    ///
    /// Stands in for the process start time, which it trails by however long
    /// argument parsing and logger setup take -- microseconds. Asking the OS for
    /// the real value would mean a separate implementation per platform to
    /// sharpen a number that is only ever read as "minutes ago" or "hours ago".
    #[cfg(feature = "dev-tools")]
    started_at: std::time::SystemTime,
}

fn reply(text: impl Into<String>) -> CallToolResult {
    CallToolResult::success(vec![ContentBlock::text(text.into())])
}

/// Parse a key combo like "ctrl+shift+a" or "enter" into `(key, modifiers)`.
/// The last '+'-separated token is the key, and earlier tokens are modifiers.
fn parse_combo(combo: &str) -> (String, Mods) {
    // Empty last token means a literal '+' (e.g. "+" or "ctrl+"), so treat the
    // whole string as the key rather than producing an empty key name.
    match combo.rsplit_once('+') {
        Some((mods, key)) if !key.is_empty() => {
            let mods: Vec<String> = mods.split('+').map(str::to_string).collect();
            (key.to_string(), Mods::from_list(&mods))
        }
        _ => (combo.to_string(), Mods::default()),
    }
}

/// Resolve a key + modifiers to bytes for a session: kitty encoding when the
/// pty session has the protocol enabled, else the legacy encoding; a piped
/// session gets `keys::piped_key_to_bytes`.
fn key_bytes_for(session: &session::Session, key: &str, mods: Mods) -> Option<Vec<u8>> {
    Some(match session {
        Session::Pty(p) => pty_key_bytes(p, key, mods, key_to_bytes(key, mods)?).0,
        Session::Piped(_) => keys::piped_key_to_bytes(key, mods)?,
    })
}

/// Bytes for a key in a pty session, and whether they are the kitty encoding.
/// A key the line discipline turns into a signal keeps its legacy byte.
fn pty_key_bytes(
    p: &session::PtySession,
    key: &str,
    mods: Mods,
    legacy: Vec<u8>,
) -> (Vec<u8>, bool) {
    match keys::kitty_encode(key, mods, p.kitty_flags()) {
        #[cfg(unix)]
        Some(_) if p.is_signal_char(&legacy) => (legacy, false),
        Some(kitty) => (kitty, true),
        None => (legacy, false),
    }
}

/// Valid signal names for the `signal` tool, without the "SIG" prefix.
const SIGNAL_NAMES: [&str; 11] = [
    "INT", "TERM", "KILL", "HUP", "QUIT", "TSTP", "CONT", "STOP", "WINCH", "USR1", "USR2",
];

/// A known signal name in its canonical form (upper case, no "SIG" prefix), or
/// `None` for an unknown one. Platform-neutral, so Windows rejects an unknown
/// name the same way Unix does.
fn normalize_signal(name: &str) -> Option<&'static str> {
    let n = name.trim().to_ascii_uppercase();
    let n = n.strip_prefix("SIG").unwrap_or(&n);
    SIGNAL_NAMES.iter().copied().find(|&s| s == n)
}

/// Map a signal name (with or without a leading "SIG") to a nix signal.
#[cfg(unix)]
fn parse_signal(name: &str) -> Option<nix::sys::signal::Signal> {
    use nix::sys::signal::Signal;
    Some(match normalize_signal(name)? {
        "INT" => Signal::SIGINT,
        "TERM" => Signal::SIGTERM,
        "KILL" => Signal::SIGKILL,
        "HUP" => Signal::SIGHUP,
        "QUIT" => Signal::SIGQUIT,
        "TSTP" => Signal::SIGTSTP,
        "CONT" => Signal::SIGCONT,
        "STOP" => Signal::SIGSTOP,
        "WINCH" => Signal::SIGWINCH,
        "USR1" => Signal::SIGUSR1,
        "USR2" => Signal::SIGUSR2,
        _ => return None,
    })
}

/// Quote a path for a shell command line if it contains awkward characters.
fn shell_quote(s: &str) -> String {
    if s.is_empty()
        || s.chars()
            .any(|c| c.is_whitespace() || "\"'\\$`".contains(c))
    {
        format!("'{}'", s.replace('\'', "'\\''"))
    } else {
        s.to_string()
    }
}

fn err(e: &anyhow::Error) -> McpError {
    McpError::internal_error(e.to_string(), None)
}

const MAX_SCREENSHOT_COLLISIONS: u32 = 1000;

/// Candidate path for the `n`-th collision: `0` is `path` itself, `n >= 1`
/// inserts `(n)` before the extension, e.g. `shot(1).png`.
fn indexed_path(path: &std::path::Path, n: u32) -> std::path::PathBuf {
    if n == 0 {
        return path.to_path_buf();
    }
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or_default();
    let name = match path.extension().and_then(|e| e.to_str()) {
        Some(ext) => format!("{stem}({n}).{ext}"),
        None => format!("{stem}({n})"),
    };
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(name),
        _ => std::path::PathBuf::from(name),
    }
}

/// Write `png` to `path` without overwriting: missing parent directories are
/// created, and if `path` exists the name gains `(1)`, `(2)`, ... until one is
/// free. Returns the path actually written.
///
/// # Errors
/// Returns an error if the directory or file cannot be created, or if every
/// indexed name up to the collision limit is already taken.
async fn write_png(path: &std::path::Path, png: &[u8]) -> std::io::Result<std::path::PathBuf> {
    use tokio::io::AsyncWriteExt as _;

    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        tokio::fs::create_dir_all(parent).await?;
    }
    for n in 0..=MAX_SCREENSHOT_COLLISIONS {
        let candidate = indexed_path(path, n);
        // create_new tests and creates in one syscall, so an existing file is
        // never truncated and two writers cannot pick the same name.
        match tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
            .await
        {
            Ok(mut file) => {
                file.write_all(png).await?;
                file.flush().await?;
                return Ok(candidate);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "too many colliding screenshot files",
    ))
}

/// Compile a `wait_for_text` or `wait_for_output` pattern. The screen, and a
/// piped stream's buffer, is one string with a line break per line, so in the
/// default single-line mode `$` matched only at the very end and a pattern like
/// `done 3:16 PM$` could never match a line in the middle. Multi-line mode makes
/// `^` and `$` work per line; `\A` and `\z` still anchor to the whole text.
/// CRLF mode lets `$` match before a `\r\n` too, as Windows programs write it to
/// a pipe; without it `foo$` would miss `foo\r\n`.
fn line_regex(pattern: &str) -> Result<regex::Regex, regex::Error> {
    regex::RegexBuilder::new(pattern)
        .multi_line(true)
        .crlf(true)
        .build()
}

fn screen_format(s: Option<&str>) -> ScreenFormat {
    match s {
        Some("ansi") => ScreenFormat::Ansi,
        _ => ScreenFormat::Text,
    }
}

#[tool_router]
impl TuiServer {
    fn new() -> anyhow::Result<Self> {
        Ok(Self {
            sessions: SessionManager::new(),
            renderer: render::Renderer::start()?,
            tool_router: Self::router(),
            #[cfg(feature = "dev-tools")]
            started_at: std::time::SystemTime::now(),
        })
    }

    /// The full tool set: the tools below, plus the `dev-tools` ones when that
    /// feature is on. Those arrive as a second router; `crate::dev_tools`
    /// explains why they cannot live in this impl block.
    fn router() -> ToolRouter<Self> {
        let router = Self::tool_router();
        #[cfg(feature = "dev-tools")]
        let router = router + Self::dev_tool_router();
        router
    }

    #[tool(
        description = "Start a program in a new session. Use mode 'pty' (default) \
        for interactive TUI programs, or 'piped' for tools whose stdout and stderr \
        should be read separately (no TTY)."
    )]
    async fn session_start(
        &self,
        Parameters(a): Parameters<StartArgs>,
    ) -> Result<CallToolResult, McpError> {
        let mode_pty = a.mode.as_deref() != Some("piped");
        let opts = SpawnOpts {
            command: a.command,
            args: a.args,
            cwd: a.cwd,
            env: a.env,
            cols: a.cols.unwrap_or(DEFAULT_COLS),
            rows: a.rows.unwrap_or(DEFAULT_ROWS),
            buffer_bytes: a.buffer_bytes.unwrap_or(DEFAULT_BUFFER_BYTES),
        };
        let (cmdline, cwd) = self
            .sessions
            .create(a.name.clone(), mode_pty, &opts)
            .map_err(|e| err(&e))?;
        let mode = if mode_pty { "pty" } else { "piped" };
        Ok(reply(format!(
            "started session '{}' ({mode} mode)\n  command: {cmdline}\n  cwd: {cwd}\n\
             \n  to reproduce: (cd {} && {cmdline})",
            a.name,
            shell_quote(&cwd),
        )))
    }

    #[tool(
        description = "List all active sessions with their kind, pid, command, cwd and exit status."
    )]
    async fn session_list(&self) -> Result<CallToolResult, McpError> {
        let list = self.sessions.list();
        if list.is_empty() {
            return Ok(reply("no active sessions"));
        }
        let mut out = String::new();
        for s in list {
            let st = s.status.unwrap_or_else(|| "running".to_string());
            let pid = s.pid.map_or_else(|| "-".to_string(), |p| p.to_string());
            let _ = writeln!(
                out,
                "{} [{}, pid {pid}, {st}]\n  command: {}\n  cwd: {}",
                s.name, s.kind, s.cmdline, s.cwd
            );
        }
        Ok(reply(out))
    }

    // Per-platform text built from doc lines: see "Tool descriptions" in the
    // crate docs at the top of this file before editing them.
    // On Unix, TSTP does nothing because the kernel discards it, not this code:
    // the pty child leads its own session and its parent is outside it, so its
    // process group is orphaned. STOP is not affected. "Only the session's own
    // process" because the signal goes to one pid, not to the terminal's
    // foreground process group.
    #[tool]
    /// Send a signal to a session's program. The session is not removed.
    #[cfg_attr(
        unix,
        doc = "Signal names: INT, TERM, KILL, HUP, QUIT, TSTP, CONT, STOP, WINCH, USR1, \
        USR2 (leading 'SIG' optional). Only the session's own process gets it; for a \
        command inside a shell send Ctrl+C with send_key. To suspend use STOP; TSTP \
        does nothing in pty mode."
    )]
    #[cfg_attr(
        not(unix),
        doc = "Windows has no signals: only INT works, and only in pty mode, where it \
        types Ctrl+C (byte 0x03), even when the program uses the kitty keyboard \
        protocol. A piped session cannot be interrupted; use session_stop."
    )]
    async fn signal(
        &self,
        Parameters(a): Parameters<SignalArgs>,
    ) -> Result<CallToolResult, McpError> {
        let unknown = || McpError::invalid_params(format!("unknown signal '{}'", a.signal), None);
        #[cfg(unix)]
        {
            let sig = parse_signal(&a.signal).ok_or_else(unknown)?;
            let pid = self.sessions.signal(&a.name, sig).map_err(|e| err(&e))?;
            Ok(reply(format!("sent {sig:?} to pid {pid}")))
        }
        #[cfg(not(unix))]
        {
            // INT becomes a typed Ctrl+C (see `SessionManager::interrupt`),
            // every other signal is refused.
            let sig = normalize_signal(&a.signal).ok_or_else(unknown)?;
            if sig != "INT" {
                return Err(McpError::invalid_params(
                    format!(
                        "signal {sig} is not supported on Windows: only INT works, in pty \
                         mode, where it types Ctrl+C; use session_stop to end the program"
                    ),
                    None,
                ));
            }
            self.sessions.interrupt(&a.name).map_err(|e| err(&e))?;
            Ok(reply(
                "typed Ctrl+C (byte 0x03) into the session: Windows has no signals. The \
                 program may handle or ignore it, so it can still be running; check with \
                 wait_for_exit or read_screen.",
            ))
        }
    }

    #[tool(description = "Stop and remove a session, killing its program.")]
    async fn session_stop(
        &self,
        Parameters(a): Parameters<NameArg>,
    ) -> Result<CallToolResult, McpError> {
        self.sessions.remove(&a.name).map_err(|e| err(&e))?;
        Ok(reply(format!("stopped session '{}'", a.name)))
    }

    #[tool(
        description = "Remove all sessions whose program has already exited, freeing them. \
        Returns the names that were purged. Running sessions are left untouched."
    )]
    async fn session_purge(&self) -> Result<CallToolResult, McpError> {
        let purged = self.sessions.purge_exited();
        if purged.is_empty() {
            return Ok(reply("no exited sessions to purge"));
        }
        Ok(reply(format!(
            "purged {}: {}",
            purged.len(),
            purged.join(", ")
        )))
    }

    #[tool(
        description = "Press a named key (optionally with ctrl/alt/shift modifiers), \
        e.g. key='enter', key='c' modifiers=['ctrl'], key='up'. If the program has enabled \
        the kitty keyboard protocol, keys are encoded accordingly automatically. If ctrl+c \
        does not interrupt a program, send_bytes \"\\x03\" sends the raw byte and signal INT \
        sends SIGINT (on Windows: types Ctrl+C into a pty)."
    )]
    async fn send_key(
        &self,
        Parameters(a): Parameters<SendKeyArgs>,
    ) -> Result<CallToolResult, McpError> {
        let mods = Mods::from_list(&a.modifiers);
        // Validate the key name up front for a clean error, using the legacy
        // encoding as the fallback byte sequence.
        let legacy = key_to_bytes(&a.key, mods)
            .ok_or_else(|| McpError::invalid_params(format!("unknown key '{}'", a.key), None))?;
        let count = a.count.unwrap_or(DEFAULT_COUNT).max(1);
        let mut kitty_used = false;
        self.sessions
            .with(&a.name, |s| {
                let bytes = match s {
                    Session::Pty(p) => {
                        let (bytes, kitty) = pty_key_bytes(p, &a.key, mods, legacy.clone());
                        kitty_used = kitty;
                        bytes
                    }
                    // The key is known (checked above), and piped_key_to_bytes
                    // knows the same keys, so the fallback never runs.
                    Session::Piped(_) => {
                        keys::piped_key_to_bytes(&a.key, mods).unwrap_or_else(|| legacy.clone())
                    }
                };
                for _ in 0..count {
                    write_session(s, &bytes)?;
                }
                Ok(())
            })
            .map_err(|e| err(&e))?;
        Ok(reply(format!(
            "sent key '{}' x{}{}",
            a.key,
            count,
            if kitty_used { " (kitty)" } else { "" }
        )))
    }

    #[tool(description = "Send a sequence of key presses in one call, e.g. \
        keys=[\"ctrl+c\", \"enter\"] or keys=[\"h\",\"i\",\"enter\"]. Each entry is a key \
        name with optional ctrl/alt/shift modifiers joined by '+'. Saves round-trips \
        versus calling send_key repeatedly. (To type a literal '+', use send_text.)")]
    async fn send_keys(
        &self,
        Parameters(a): Parameters<SendKeysArgs>,
    ) -> Result<CallToolResult, McpError> {
        // Validate every combo up front so a bad key aborts before sending any.
        let parsed: Vec<(String, Mods)> = a.keys.iter().map(|c| parse_combo(c)).collect();
        for (key, mods) in &parsed {
            if key_to_bytes(key, *mods).is_none() {
                return Err(McpError::invalid_params(
                    format!("unknown key '{key}'"),
                    None,
                ));
            }
        }
        let delay = a.delay_ms.unwrap_or(DEFAULT_DELAY_MS);
        if delay > 0 {
            for (key, mods) in &parsed {
                self.sessions
                    .with(&a.name, |s| {
                        if let Some(bytes) = key_bytes_for(s, key, *mods) {
                            write_session(s, &bytes)?;
                        }
                        Ok(())
                    })
                    .map_err(|e| err(&e))?;
                tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
            }
        } else {
            self.sessions
                .with(&a.name, |s| {
                    for (key, mods) in &parsed {
                        if let Some(bytes) = key_bytes_for(s, key, *mods) {
                            write_session(s, &bytes)?;
                        }
                    }
                    Ok(())
                })
                .map_err(|e| err(&e))?;
        }
        Ok(reply(format!(
            "sent {} key(s): {}",
            parsed.len(),
            a.keys.join(" ")
        )))
    }

    // The pointer to paste repeats what paste's own text says, on purpose: a
    // client that loads tools on demand may load send_text alone, and then the
    // agent never sees that paste exists.
    #[tool(
        description = "Type literal text into the program (no special-key handling). Set \
        delay_ms to pace the characters for programs that drop fast input. Set submit=true \
        to press Enter afterwards. For multi-line/indented blocks see the paste tool."
    )]
    async fn send_text(
        &self,
        Parameters(a): Parameters<SendTextArgs>,
    ) -> Result<CallToolResult, McpError> {
        match a.delay_ms {
            Some(delay) if delay > 0 => {
                for ch in a.text.chars() {
                    let mut buf = [0u8; 4];
                    let bytes = ch.encode_utf8(&mut buf).as_bytes().to_vec();
                    self.sessions
                        .with(&a.name, |s| write_session(s, &bytes))
                        .map_err(|e| err(&e))?;
                    tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
                }
            }
            _ => {
                let bytes = a.text.into_bytes();
                self.sessions
                    .with(&a.name, |s| write_session(s, &bytes))
                    .map_err(|e| err(&e))?;
            }
        }
        if !a.submit.unwrap_or(false) {
            return Ok(reply("text sent"));
        }
        // As on the delay_ms paths, the session lock is released during the
        // wait, so a concurrent write to the same session can land between the
        // text and the Enter.
        tokio::time::sleep(std::time::Duration::from_millis(SUBMIT_WAIT_MS)).await;
        // Same bytes as `send_key enter`: kitty-encoded when the program enabled
        // it, `\n` in pipes mode.
        self.sessions
            .with(&a.name, |s| {
                let bytes = key_bytes_for(s, "enter", Mods::default())
                    .ok_or_else(|| anyhow::anyhow!("no byte sequence for key 'enter'"))?;
                write_session(s, &bytes)
            })
            // The error reports that the text is already typed, so the caller
            // retries only the Enter instead of typing the text twice.
            .map_err(|e| err(&anyhow::anyhow!("text sent, but Enter failed: {e}")))?;
        Ok(reply("text sent, then Enter"))
    }

    #[tool(
        description = "Paste multi-line text into the program. If the program has enabled \
        bracketed paste mode (most editors do while editing), the text is wrapped in paste \
        markers so it is treated as a single paste, so no auto-indent and no accidental command \
        execution. Otherwise it falls back to sending the text as-is. Prefer this over \
        send_text for pasting code/blocks into editors like vim or nano."
    )]
    async fn paste(
        &self,
        Parameters(a): Parameters<PasteArgs>,
    ) -> Result<CallToolResult, McpError> {
        let mut bracketed = false;
        self.sessions
            .with(&a.name, |s| {
                let payload = match s {
                    Session::Pty(p) if p.paste_enabled() => {
                        bracketed = true;
                        format!("\x1b[200~{}\x1b[201~", a.text).into_bytes()
                    }
                    _ => a.text.clone().into_bytes(),
                };
                write_session(s, &payload)
            })
            .map_err(|e| err(&e))?;
        Ok(reply(if bracketed {
            "pasted (bracketed)"
        } else {
            "pasted (raw, program has not enabled bracketed paste)"
        }))
    }

    #[tool(
        description = "Send raw bytes with C-style escapes (\\n \\r \\t \\e \\xHH). \
        Use for escape sequences your key/mouse tools don't cover."
    )]
    async fn send_bytes(
        &self,
        Parameters(a): Parameters<SendBytesArgs>,
    ) -> Result<CallToolResult, McpError> {
        let bytes = unescape(&a.data);
        let n = bytes.len();
        self.sessions
            .with(&a.name, |s| write_session(s, &bytes))
            .map_err(|e| err(&e))?;
        Ok(reply(format!("sent {n} bytes")))
    }

    #[tool(
        description = "Simulate a mouse event at 1-based (x, y). Actions: left, right, \
        middle, scroll_up, scroll_down, down, up, move/drag, hover. Set count=2 for a \
        double-click (count=3 triple); the repeats are written back-to-back with no delay, \
        which is what a program reads as a double-click. delay_ms spaces the repeats apart \
        if you want distinct clicks instead. The program must have mouse reporting enabled \
        (most full-screen TUIs do)."
    )]
    async fn send_mouse(
        &self,
        Parameters(a): Parameters<MouseArgs>,
    ) -> Result<CallToolResult, McpError> {
        let action_name = a.action.as_deref().unwrap_or(DEFAULT_MOUSE_ACTION);
        let action = parse_action(action_name).ok_or_else(|| {
            McpError::invalid_params(format!("unknown mouse action '{action_name}'"), None)
        })?;
        let mods = Mods::from_list(&a.modifiers);
        let count = a.count.unwrap_or(DEFAULT_COUNT).max(1);
        let delay = a.delay_ms.unwrap_or(DEFAULT_DELAY_MS);
        let seqs = action_to_bytes(action, a.x, a.y, mods);
        // Mirrors send_keys: with no delay, write every cycle under a single lock
        // hold so the burst can't be interleaved by another tool call (a
        // double-click stays contiguous). With a delay we re-acquire per cycle,
        // since the lock can't be held across the await between cycles.
        if delay == 0 {
            self.sessions
                .with(&a.name, |s| {
                    for _ in 0..count {
                        for seq in &seqs {
                            write_session(s, seq)?;
                        }
                    }
                    Ok(())
                })
                .map_err(|e| err(&e))?;
        } else {
            for i in 0..count {
                self.sessions
                    .with(&a.name, |s| {
                        for seq in &seqs {
                            write_session(s, seq)?;
                        }
                        Ok(())
                    })
                    .map_err(|e| err(&e))?;
                if i.saturating_add(1) < count {
                    tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
                }
            }
        }
        Ok(reply(format!(
            "mouse '{action_name}' x{count} at ({},{})",
            a.x, a.y
        )))
    }

    #[tool(
        description = "Read the current terminal screen as text (pty sessions only). \
        format='text' (default) or 'ansi' for colors/attributes. Includes a status \
        line with size and 0-based cursor position."
    )]
    async fn read_screen(
        &self,
        Parameters(a): Parameters<ScreenArgs>,
    ) -> Result<CallToolResult, McpError> {
        let fmt = screen_format(a.format.as_deref());
        let out = self
            .sessions
            .with(&a.name, |s| match s {
                Session::Pty(p) => Ok(p.dump(fmt).render()),
                Session::Piped(_) => {
                    Err(anyhow::anyhow!("session is piped, use read_output instead"))
                }
            })
            .map_err(|e| err(&e))?;
        Ok(reply(out))
    }

    #[tool(
        description = "Take a PNG screenshot of the pty screen, for checking colors / \
        layout; returns the image only, no text. PREFER read_screen (plain text) when you \
        only need the content, since it is much cheaper in tokens."
    )]
    async fn screenshot(
        &self,
        Parameters(a): Parameters<NameArg>,
    ) -> Result<CallToolResult, McpError> {
        let snapshot = self
            .sessions
            .with(&a.name, |s| match s {
                Session::Pty(p) => Ok(p.snapshot()),
                Session::Piped(_) => Err(anyhow::anyhow!("screenshots need a pty session")),
            })
            .map_err(|e| err(&e))?;
        let b64 = self
            .renderer
            .png_base64(snapshot)
            .await
            .map_err(|e| err(&e))?;
        Ok(CallToolResult::success(vec![ContentBlock::image(
            b64,
            "image/png".to_string(),
        )]))
    }

    #[tool(
        description = "Take a PNG screenshot of the pty screen and write it to `path`, \
        returning a short text confirmation instead of the image. Use this when the \
        screenshot is only needed as a file, for the user or for documentation. To get a \
        screenshot back inline for inspection, use screenshot. An existing `path` is never \
        overwritten: an indexed name like `shot(1).png` is used instead, and the result \
        reports the path actually written."
    )]
    async fn screenshot_to_file(
        &self,
        Parameters(a): Parameters<ScreenshotFileArgs>,
    ) -> Result<CallToolResult, McpError> {
        let snapshot = self
            .sessions
            .with(&a.name, |s| match s {
                Session::Pty(p) => Ok(p.snapshot()),
                Session::Piped(_) => Err(anyhow::anyhow!("screenshots need a pty session")),
            })
            .map_err(|e| err(&e))?;
        let png = self.renderer.png(snapshot).await.map_err(|e| err(&e))?;
        let written = write_png(std::path::Path::new(&a.path), &png)
            .await
            .map_err(|e| {
                McpError::internal_error(
                    format!("failed to write screenshot for '{}': {e}", a.path),
                    None,
                )
            })?;
        Ok(reply(format!(
            "wrote {} bytes to {}",
            png.len(),
            written.display()
        )))
    }

    #[tool(
        description = "Read the terminal scrollback history (visible screen + lines that \
        scrolled off the top), one page at a time so it doesn't flood context. Returns the \
        requested page with line numbers; omit `page` to get the most recent page. For \
        full-screen TUIs there is usually no scrollback, so use read_screen instead."
    )]
    async fn read_scrollback(
        &self,
        Parameters(a): Parameters<ScrollbackArgs>,
    ) -> Result<CallToolResult, McpError> {
        let lines = self
            .sessions
            .with(&a.name, |s| match s {
                Session::Pty(p) => Ok(p.scrollback_lines()),
                Session::Piped(_) => Err(anyhow::anyhow!("scrollback needs a pty session")),
            })
            .map_err(|e| err(&e))?;

        let total = lines.len();
        let page_size = a.page_size.unwrap_or(DEFAULT_PAGE_SIZE).max(1);
        let total_pages = total.div_ceil(page_size).max(1);
        let page = a
            .page
            .unwrap_or(total_pages.saturating_sub(1))
            .min(total_pages.saturating_sub(1));
        let start = page.saturating_mul(page_size).min(total);
        let end = start.saturating_add(page_size).min(total);

        let mut out = format!(
            "scrollback: {total} lines, page {}/{} (lines {}-{})\n",
            page.saturating_add(1),
            total_pages,
            start.saturating_add(1),
            end
        );
        for (i, line) in lines.get(start..end).unwrap_or_default().iter().enumerate() {
            let _ = writeln!(
                out,
                "{:>6} | {line}",
                start.saturating_add(i).saturating_add(1)
            );
        }
        Ok(reply(out))
    }

    #[tool(
        description = "Search the scrollback history with a regular expression. Returns \
        matching lines with their line numbers (and optional surrounding context), so you \
        can locate output without dumping the whole buffer."
    )]
    async fn search_scrollback(
        &self,
        Parameters(a): Parameters<SearchArgs>,
    ) -> Result<CallToolResult, McpError> {
        let re = regex::RegexBuilder::new(&a.pattern)
            .case_insensitive(a.ignore_case.unwrap_or(false))
            .build()
            .map_err(|e| McpError::invalid_params(format!("bad regex: {e}"), None))?;
        let max = a.max_results.unwrap_or(DEFAULT_MAX_RESULTS).max(1);
        let ctx = a.context.unwrap_or(DEFAULT_CONTEXT_LINES);

        let lines = self
            .sessions
            .with(&a.name, |s| match s {
                Session::Pty(p) => Ok(p.scrollback_lines()),
                Session::Piped(_) => Err(anyhow::anyhow!("scrollback needs a pty session")),
            })
            .map_err(|e| err(&e))?;

        let mut out = String::new();
        let mut hits = 0;
        for (i, line) in lines.iter().enumerate() {
            if re.is_match(line) {
                if hits >= max {
                    let _ = writeln!(out, "... (more than {max} matches, truncated)");
                    break;
                }
                let lo = i.saturating_sub(ctx);
                let hi = i.saturating_add(ctx).saturating_add(1).min(lines.len());
                for (offset, line) in lines.get(lo..hi).unwrap_or_default().iter().enumerate() {
                    let j = lo.saturating_add(offset);
                    let marker = if j == i { ">" } else { " " };
                    let _ = writeln!(out, "{marker}{:>6} | {line}", j.saturating_add(1));
                }
                if ctx > 0 {
                    out.push_str("--\n");
                }
                hits = hits.saturating_add(1);
            }
        }
        if hits == 0 {
            return Ok(reply(format!(
                "no matches for /{}/ in {} lines",
                a.pattern,
                lines.len()
            )));
        }
        Ok(reply(format!("{hits} match(es):\n{out}")))
    }

    // Per-platform text built from doc lines: see "Tool descriptions" in the
    // crate docs at the top of this file before editing them. The Unix line
    // exists because the vt100 emulator does not reflow on resize; ConPTY on
    // Windows does.
    #[tool]
    /// Resize the terminal of a pty session (cols x rows).
    #[cfg_attr(unix, doc = "Existing lines are not reflowed; longer ones are cut.")]
    async fn resize(
        &self,
        Parameters(a): Parameters<ResizeArgs>,
    ) -> Result<CallToolResult, McpError> {
        self.sessions
            .with(&a.name, |s| match s {
                Session::Pty(p) => p.resize(a.cols, a.rows),
                Session::Piped(_) => Err(anyhow::anyhow!("cannot resize a piped session")),
            })
            .map_err(|e| err(&e))?;
        Ok(reply(format!("resized to {}x{}", a.cols, a.rows)))
    }

    #[tool(description = "Read buffered stdout or stderr of a piped session. \
        stream='stdout' (default) or 'stderr'. clear=true drains the buffer.")]
    async fn read_output(
        &self,
        Parameters(a): Parameters<ReadStreamArgs>,
    ) -> Result<CallToolResult, McpError> {
        let which = match a.stream.as_deref() {
            Some("stderr") => Stream::Stderr,
            _ => Stream::Stdout,
        };
        let clear = a.clear.unwrap_or(false);
        let out = self
            .sessions
            .with(&a.name, |s| match s {
                Session::Piped(p) => Ok(p.read_stream(which, clear)),
                Session::Pty(_) => Err(anyhow::anyhow!("session is pty, use read_screen instead")),
            })
            .map_err(|e| err(&e))?;
        Ok(reply(out))
    }

    #[tool(description = "Close the stdin of a piped session (signals EOF to the program).")]
    async fn close_stdin(
        &self,
        Parameters(a): Parameters<NameArg>,
    ) -> Result<CallToolResult, McpError> {
        self.sessions
            .with(&a.name, |s| match s {
                Session::Piped(p) => {
                    p.close_stdin();
                    Ok(())
                }
                Session::Pty(_) => Err(anyhow::anyhow!("not a piped session")),
            })
            .map_err(|e| err(&e))?;
        Ok(reply("stdin closed"))
    }

    #[tool(
        description = "Sleep for `ms` milliseconds (capped by `max_ms`, hard cap 60000). \
        Use to wait a fixed time for a program to react before reading the screen."
    )]
    async fn sleep(
        &self,
        Parameters(a): Parameters<SleepArgs>,
    ) -> Result<CallToolResult, McpError> {
        let cap = a.max_ms.unwrap_or(MAX_SLEEP_MS).min(MAX_SLEEP_MS);
        let ms = a.ms.min(cap);
        tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
        Ok(reply(format!("slept {ms}ms")))
    }

    #[tool(
        description = "Block until text appears on the screen (pty sessions), then return \
        the screen. Set regex=true to match a pattern, or absent=true to instead wait for \
        the text to DISAPPEAR (e.g. a 'Loading...' spinner). Use this to synchronize with \
        the program instead of guessing delays. Text already on screen matches at once."
    )]
    async fn wait_for_text(
        &self,
        Parameters(a): Parameters<WaitTextArgs>,
    ) -> Result<CallToolResult, McpError> {
        let timeout = a.timeout_ms.unwrap_or(DEFAULT_TIMEOUT_MS);
        let absent = a.absent.unwrap_or(false);
        let format = a.format;
        let re = if a.regex.unwrap_or(false) {
            Some(
                line_regex(&a.text)
                    .map_err(|e| McpError::invalid_params(format!("bad regex: {e}"), None))?,
            )
        } else {
            None
        };
        let started = tokio::time::Instant::now();
        let deadline = deadline_after(started, timeout);
        loop {
            let expired = tokio::time::Instant::now() >= deadline;
            let sample = sample_screen(
                &self.sessions,
                &a.name,
                "wait_for_text",
                format,
                expired,
                |text| {
                    let found = match &re {
                        Some(r) => r.is_match(text),
                        None => text.contains(&a.text),
                    };
                    found != absent
                },
            )
            .map_err(|e| err(&e))?;
            if sample.matched {
                let what = if absent { "gone" } else { "matched" };
                let outcome = format!("{what} in ~{}ms", round_ms(started.elapsed().as_millis()));
                return Ok(reply(wait_reply(&outcome, format, &sample)));
            }
            if expired {
                let what = if absent { "still present" } else { "not found" };
                return Ok(reply(wait_reply(
                    &format!("TIMEOUT after {timeout}ms: text {what}"),
                    format,
                    &sample,
                )));
            }
            tokio::time::sleep(std::time::Duration::from_millis(POLL_INTERVAL_MS)).await;
        }
    }

    #[tool(
        description = "Block until the screen changes from its current contents, or timeout \
        (pty sessions). Useful after sending input when you expect any visible reaction."
    )]
    async fn wait_for_change(
        &self,
        Parameters(a): Parameters<WaitChangeArgs>,
    ) -> Result<CallToolResult, McpError> {
        let timeout = a.timeout_ms.unwrap_or(DEFAULT_TIMEOUT_MS);
        let format = a.format;
        let started = tokio::time::Instant::now();
        let deadline = deadline_after(started, timeout);
        // Snapshot the starting frame (never rendered/returned) to compare against.
        let initial = sample_screen(
            &self.sessions,
            &a.name,
            "wait_for_change",
            WaitReturn::None,
            false,
            |_| false,
        )
        .map_err(|e| err(&e))?
        .base
        .text;
        loop {
            let sample = sample_screen(
                &self.sessions,
                &a.name,
                "wait_for_change",
                format,
                false,
                |text| text != initial,
            )
            .map_err(|e| err(&e))?;
            if sample.matched {
                let outcome = format!("changed in ~{}ms", round_ms(started.elapsed().as_millis()));
                return Ok(reply(wait_reply(&outcome, format, &sample)));
            }
            // Timeout means the screen never changed, so it still equals what the
            // caller already had — return the outcome only, never the screen.
            if tokio::time::Instant::now() >= deadline {
                return Ok(reply(format!(
                    "TIMEOUT after {timeout}ms: screen unchanged while this tool ran. \
                    If you expected a reaction to an earlier call, it may have landed before \
                    the wait began — confirm with read_screen."
                )));
            }
            tokio::time::sleep(std::time::Duration::from_millis(POLL_INTERVAL_MS)).await;
        }
    }

    #[tool(
        description = "Block until the program in a session exits, or timeout (both pty and \
        piped). Returns the exit status, or reports still-running on timeout."
    )]
    async fn wait_for_exit(
        &self,
        Parameters(a): Parameters<WaitExitArgs>,
    ) -> Result<CallToolResult, McpError> {
        let timeout = a.timeout_ms.unwrap_or(DEFAULT_TIMEOUT_MS);
        let deadline = deadline_after(tokio::time::Instant::now(), timeout);
        loop {
            let status = self
                .sessions
                .with(&a.name, |s| {
                    Ok(match s {
                        Session::Pty(p) => p.exit_status(),
                        Session::Piped(p) => p.exit_status(),
                    })
                })
                .map_err(|e| err(&e))?;
            if let Some(st) = status {
                return Ok(reply(format!("exited: {st}")));
            }
            if tokio::time::Instant::now() >= deadline {
                return Ok(reply(format!("TIMEOUT after {timeout}ms: still running")));
            }
            tokio::time::sleep(std::time::Duration::from_millis(POLL_INTERVAL_MS)).await;
        }
    }

    #[tool(
        description = "Block until the buffered stdout/stderr of a piped session contains \
        the given text (or regex), or timeout. The pty equivalent is wait_for_text."
    )]
    async fn wait_for_output(
        &self,
        Parameters(a): Parameters<WaitOutputArgs>,
    ) -> Result<CallToolResult, McpError> {
        let timeout = a.timeout_ms.unwrap_or(DEFAULT_TIMEOUT_MS);
        let which = match a.stream.as_deref() {
            Some("stderr") => Stream::Stderr,
            _ => Stream::Stdout,
        };
        let re = if a.regex.unwrap_or(false) {
            Some(
                line_regex(&a.text)
                    .map_err(|e| McpError::invalid_params(format!("bad regex: {e}"), None))?,
            )
        } else {
            None
        };
        let deadline = deadline_after(tokio::time::Instant::now(), timeout);
        loop {
            let buf = self
                .sessions
                .with(&a.name, |s| match s {
                    Session::Piped(p) => Ok(p.read_stream(which, false)),
                    Session::Pty(_) => {
                        Err(anyhow::anyhow!("wait_for_output needs a piped session"))
                    }
                })
                .map_err(|e| err(&e))?;
            let found = match &re {
                Some(r) => r.is_match(&buf),
                None => buf.contains(&a.text),
            };
            if found {
                return Ok(reply(format!("matched\n{buf}")));
            }
            if tokio::time::Instant::now() >= deadline {
                return Ok(reply(format!(
                    "TIMEOUT after {timeout}ms: not found\n{buf}"
                )));
            }
            tokio::time::sleep(std::time::Duration::from_millis(POLL_INTERVAL_MS)).await;
        }
    }

    #[tool(
        description = "Block until the screen stops changing for `stable_ms`, or until \
        timeout (pty sessions). Useful to wait for a program to finish redrawing. Never \
        settles while a spinner or clock animates: use wait_for_text."
    )]
    async fn wait_for_stable(
        &self,
        Parameters(a): Parameters<WaitStableArgs>,
    ) -> Result<CallToolResult, McpError> {
        let stable_ms = a.stable_ms.unwrap_or(DEFAULT_STABLE_MS);
        let timeout = a.timeout_ms.unwrap_or(DEFAULT_TIMEOUT_MS);
        let format = a.format;
        let started = tokio::time::Instant::now();
        let deadline = deadline_after(started, timeout);
        let mut last = String::new();
        let mut stable_since = started;
        loop {
            let now = tokio::time::Instant::now();
            let expired = now >= deadline;
            let stable_for = std::time::Duration::from_millis(stable_ms);
            // Stable only when the frame equals the last one AND it has held
            // long enough; a changed frame is never "stable" this poll.
            let sample = sample_screen(
                &self.sessions,
                &a.name,
                "wait_for_stable",
                format,
                expired,
                |text| text == last && now.duration_since(stable_since) >= stable_for,
            )
            .map_err(|e| err(&e))?;

            if sample.matched {
                let outcome = format!("stable in ~{}ms", round_ms(started.elapsed().as_millis()));
                return Ok(reply(wait_reply(&outcome, format, &sample)));
            }
            if sample.base.text != last {
                last = sample.base.text.clone();
                stable_since = now;
            }
            if expired {
                return Ok(reply(wait_reply(
                    &format!("TIMEOUT after {timeout}ms: still changing"),
                    format,
                    &sample,
                )));
            }
            tokio::time::sleep(std::time::Duration::from_millis(POLL_INTERVAL_MS)).await;
        }
    }
}

/// Write bytes to whichever session variant.
fn write_session(s: &mut Session, bytes: &[u8]) -> anyhow::Result<()> {
    match s {
        Session::Pty(p) => p.write(bytes),
        Session::Piped(p) => p.write(bytes),
    }
}

impl rmcp::ServerHandler for TuiServer {
    async fn call_tool(
        &self,
        request: rmcp::model::CallToolRequestParams,
        context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> Result<rmcp::model::CallToolResponse, McpError> {
        let tcc = rmcp::handler::server::tool::ToolCallContext::new(self, request, context);
        self.tool_router.call(tcc).await
    }

    fn list_tools(
        &self,
        _request: Option<rmcp::model::PaginatedRequestParams>,
        _context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> impl Future<Output = Result<rmcp::model::ListToolsResult, McpError>> + Send + '_ {
        std::future::ready(Ok(rmcp::model::ListToolsResult::with_all_items(
            self.tool_router.list_all(),
        )))
    }

    fn get_info(&self) -> ServerConfig {
        // Set identity explicitly: rmcp's `Implementation::from_build_env()` would
        // report rmcp's own name/version (its `env!` runs in rmcp's crate), not ours.
        let server_info =
            rmcp::model::Implementation::new(env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"))
                .with_title(DISPLAY_NAME)
                .with_website_url(env!("CARGO_PKG_REPOSITORY"));
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(server_info)
            .with_instructions(
                "Remote-control TUI programs. Start a session (pty for TUIs, piped for \
                 line tools), then send_key / send_text / send_mouse, and read_screen \
                 (pty) or read_output (piped). Use wait_for_text / wait_for_stable to \
                 synchronize before reading.",
            )
    }
}

// `help_text()` interpolates these optional Cargo fields; fail the build if a
// fork drops them rather than silently emitting a dangling label at runtime.
const _: () = assert!(
    !env!("CARGO_PKG_DESCRIPTION").is_empty(),
    "set `description` in Cargo.toml (used in --help output)"
);
const _: () = assert!(
    !env!("CARGO_PKG_REPOSITORY").is_empty(),
    "set `repository` in Cargo.toml (used in --help output)"
);

/// `$name $version`, e.g. `tui_mcp 1.1.0`. Sourced from Cargo so it always
/// matches the crate metadata (and the `serverInfo` the server reports).
fn version_line() -> String {
    format!("{} {}", env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"))
}

fn help_text() -> String {
    format!(
        "{name} {version}\n\
         {desc}\n\n\
         USAGE:\n    {name} [OPTIONS]\n\n\
         OPTIONS:\n    \
         -h, --help       Print this help and exit\n    \
         -V, --version    Print version and exit\n\n\
         With no options, runs the MCP server over stdio: JSON-RPC on stdin/stdout,\n\
         logs on stderr.\n\
         Repository: {repo}",
        name = env!("CARGO_PKG_NAME"),
        version = env!("CARGO_PKG_VERSION"),
        desc = env!("CARGO_PKG_DESCRIPTION"),
        repo = env!("CARGO_PKG_REPOSITORY"),
    )
}

/// What the top-level CLI arguments ask the process to do. Every variant is a
/// normal (exit-0) outcome; a usage error is the `Err` side of the parse result.
#[derive(Debug, PartialEq, Eq)]
enum CliAction {
    /// No recognized flag: start the MCP server (the default).
    RunServer,
    /// Print the version line to stdout, then exit.
    ShowVersion,
    /// Print the help text to stdout, then exit.
    ShowHelp,
}

/// Decide what to do from the argv tail (everything after the program name).
/// The recognized flags take no further arguments, so anything trailing one is
/// rejected — that keeps the syntax reserved should a flag gain arguments (or a
/// subcommand appear) later. Returns the action, or an `Err` holding a
/// ready-to-print usage message. Pure (no I/O, no exit) so it can be unit-tested.
fn parse_cli_args<I, S>(args: I) -> Result<CliAction, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    /// Prefix a usage error with the standard "try --help" hint.
    fn usage(msg: impl std::fmt::Display) -> String {
        format!("{msg}\nTry '{} --help'.", env!("CARGO_PKG_NAME"))
    }

    let owned: Vec<S> = args.into_iter().collect();
    let args: Vec<&str> = owned.iter().map(AsRef::as_ref).collect();
    match args.as_slice() {
        [] => Ok(CliAction::RunServer),
        ["--version" | "-V"] => Ok(CliAction::ShowVersion),
        ["--help" | "-h"] => Ok(CliAction::ShowHelp),
        [flag @ ("--version" | "-V" | "--help" | "-h"), extra, ..] => Err(usage(format!(
            "unexpected argument '{extra}' after '{flag}'"
        ))),
        [other, ..] => Err(usage(format!("unknown argument: {other}"))),
    }
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
const MMAP_THRESHOLD_BYTES: nix::libc::c_int = 128 * 1024;

fn main() -> anyhow::Result<()> {
    // Pin glibc's mmap threshold so large freed buffers go back to the OS.
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    // SAFETY: `mallopt` is not thread safe; this is the first statement of
    // `main` and runs before any other thread exists.
    let mmap_threshold_pinned =
        unsafe { nix::libc::mallopt(nix::libc::M_MMAP_THRESHOLD, MMAP_THRESHOLD_BYTES) == 1 };
    #[cfg(not(all(target_os = "linux", target_env = "gnu")))]
    let mmap_threshold_pinned = true;

    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(run(mmap_threshold_pinned))
}

async fn run(mmap_threshold_pinned: bool) -> anyhow::Result<()> {
    // Handle CLI flags before touching stdio, so `--version`/`--help` print and
    // exit instead of blocking in the JSON-RPC loop waiting for a client.
    match parse_cli_args(std::env::args().skip(1)) {
        Ok(CliAction::ShowVersion) => {
            println!("{}", version_line());
            return Ok(());
        }
        Ok(CliAction::ShowHelp) => {
            println!("{}", help_text());
            return Ok(());
        }
        Err(msg) => {
            eprintln!("{msg}");
            std::process::exit(2);
        }
        Ok(CliAction::RunServer) => {}
    }

    // Logs go to stderr so they don't corrupt the stdio MCP protocol on stdout.
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();

    if !mmap_threshold_pinned {
        tracing::warn!("could not pin malloc's mmap threshold; screenshots may keep more memory");
    }

    #[cfg(windows)]
    if !windows_ctrl_c::pass_to_children() {
        tracing::warn!("could not clear an inherited \"ignore Ctrl+C\" flag");
    }

    let service = TuiServer::new()?.serve(rmcp::transport::stdio()).await?;
    service.waiting().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn start_args_env_null_means_remove_and_empty_means_empty() {
        let args: StartArgs = serde_json::from_value(serde_json::json!({
            "name": "s",
            "command": "prog",
            "env": { "GONE": null, "EMPTY": "", "SET": "x" }
        }))
        .unwrap();
        assert_eq!(args.env.get("GONE"), Some(&None));
        assert_eq!(args.env.get("EMPTY"), Some(&Some(String::new())));
        assert_eq!(args.env.get("SET"), Some(&Some("x".to_string())));
    }

    #[tokio::test]
    async fn write_png_creates_parent_dirs() {
        let base = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(".tmp-tests");
        let _ = tokio::fs::remove_dir_all(&base).await;
        let path = base.join("nested").join("shot.png");
        let bytes = [0x89u8, b'P', b'N', b'G', 1, 2, 3];

        let written = write_png(&path, &bytes)
            .await
            .expect("write_png should succeed");

        assert_eq!(written, path);
        let read_back = tokio::fs::read(&path)
            .await
            .expect("written file should exist");
        assert_eq!(read_back, bytes);
        tokio::fs::remove_dir_all(&base).await.expect("cleanup");
    }

    #[tokio::test]
    async fn write_png_indexes_on_collision() {
        let base = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(".tmp-tests-collision");
        let _ = tokio::fs::remove_dir_all(&base).await;
        let path = base.join("shot.png");
        let first = [1u8, 2, 3];
        let second = [4u8, 5, 6];

        let p1 = write_png(&path, &first).await.expect("first write");
        let p2 = write_png(&path, &second).await.expect("second write");

        assert_eq!(p1, path);
        assert_eq!(p2, base.join("shot(1).png"));
        // The original file must be left untouched by the second write.
        assert_eq!(tokio::fs::read(&path).await.expect("original"), first);
        assert_eq!(tokio::fs::read(&p2).await.expect("indexed"), second);
        tokio::fs::remove_dir_all(&base).await.expect("cleanup");
    }

    #[test]
    fn indexed_path_inserts_index_before_extension() {
        let p = std::path::Path::new("/tmp/shot.png");
        assert_eq!(
            indexed_path(p, 0),
            std::path::PathBuf::from("/tmp/shot.png")
        );
        assert_eq!(
            indexed_path(p, 2),
            std::path::PathBuf::from("/tmp/shot(2).png")
        );
        assert_eq!(
            indexed_path(std::path::Path::new("shot"), 1),
            std::path::PathBuf::from("shot(1)")
        );
    }

    #[test]
    fn parse_combo_plain_key() {
        let (key, mods) = parse_combo("enter");
        assert_eq!(key, "enter");
        assert!(!mods.ctrl && !mods.alt && !mods.shift);
    }

    #[test]
    fn parse_combo_with_modifiers() {
        let (key, mods) = parse_combo("ctrl+shift+a");
        assert_eq!(key, "a");
        assert!(mods.ctrl && mods.shift && !mods.alt);
    }

    #[test]
    fn parse_combo_single_plus_is_literal() {
        // A lone "+" has no modifiers and is treated as the key itself.
        let (key, _mods) = parse_combo("+");
        assert_eq!(key, "+");
    }

    #[test]
    fn parse_combo_trailing_plus_is_literal() {
        let (key, mods) = parse_combo("ctrl+");
        assert_eq!(key, "ctrl+");
        assert!(!mods.ctrl && !mods.alt && !mods.shift);
        let (key, mods) = parse_combo("ctrl++");
        assert_eq!(key, "ctrl++");
        assert!(!mods.ctrl);
    }

    #[test]
    fn line_regex_anchors_per_line() {
        let screen = "✻ Churned for 10s · done 3:16 PM\n> \nfooter";
        // `$` and `^` match at a line in the middle of the screen.
        assert!(line_regex("done 3:16 PM$").unwrap().is_match(screen));
        assert!(line_regex("^> $").unwrap().is_match(screen));
        // `\A` and `\z` still anchor to the whole screen.
        assert!(!line_regex(r"done 3:16 PM\z").unwrap().is_match(screen));
        assert!(line_regex(r"footer\z").unwrap().is_match(screen));
        assert!(!line_regex(r"\A> ").unwrap().is_match(screen));
    }

    #[test]
    fn line_regex_anchors_before_crlf() {
        let output = "building\r\ndone in 3s\r\nexit\r\n";
        assert!(line_regex("^done in 3s$").unwrap().is_match(output));
        assert!(line_regex(r"exit\r?\n\z").unwrap().is_match(output));
    }

    #[test]
    fn line_regex_reports_bad_patterns() {
        assert!(line_regex("(unclosed").is_err());
    }

    #[test]
    fn screen_format_selects_ansi() {
        assert!(matches!(screen_format(Some("ansi")), ScreenFormat::Ansi));
        assert!(matches!(screen_format(Some("text")), ScreenFormat::Text));
        assert!(matches!(screen_format(None), ScreenFormat::Text));
    }

    // --- CLI argument classification (pure `parse_cli_args`) ---

    #[test]
    fn no_args_runs_server() {
        let empty: [&str; 0] = [];
        assert_eq!(parse_cli_args(empty), Ok(CliAction::RunServer));
    }

    #[test]
    fn version_flag_is_classified() {
        assert_eq!(parse_cli_args(["--version"]), Ok(CliAction::ShowVersion));
        assert_eq!(parse_cli_args(["-V"]), Ok(CliAction::ShowVersion));
    }

    #[test]
    fn help_flag_is_classified() {
        assert_eq!(parse_cli_args(["--help"]), Ok(CliAction::ShowHelp));
        assert_eq!(parse_cli_args(["-h"]), Ok(CliAction::ShowHelp));
    }

    #[test]
    fn unknown_arg_is_error() {
        let err = parse_cli_args(["--nope"]).unwrap_err();
        assert!(err.contains("unknown argument"));
        assert!(err.contains("--nope"));
    }

    #[test]
    fn trailing_arg_after_flag_is_error() {
        let err = parse_cli_args(["--version", "extra"]).unwrap_err();
        assert!(err.contains("unexpected argument"));
        assert!(err.contains("extra"));
        // Also rejected after --help.
        assert!(
            parse_cli_args(["--help", "junk"])
                .unwrap_err()
                .contains("unexpected argument")
        );
    }

    // --- CLI output text (built directly, independent of classification) ---

    #[test]
    fn version_line_has_name_and_version() {
        let v = version_line();
        assert!(v.contains(env!("CARGO_PKG_NAME")));
        assert!(v.contains(env!("CARGO_PKG_VERSION")));
    }

    #[test]
    fn help_text_has_usage_and_flags() {
        let h = help_text();
        assert!(h.contains("USAGE"));
        assert!(h.contains("--help"));
        assert!(h.contains("--version"));
    }

    /// `send_mouse` with `count: 2` must emit the click's byte sequence twice in
    /// a single call (the zero-gap double-click). We verify it by echoing the
    /// bytes back through a piped `cat`. Unix-only: relies on `cat` (which copies
    /// stdin to stdout immediately, via a raw read/write loop with no stdio
    /// buffering) and on a pipe not adding terminal echo of its own.
    #[cfg(unix)]
    #[tokio::test]
    async fn send_mouse_count_repeats_the_click() {
        let srv = TuiServer::new().expect("server starts");
        srv.session_start(Parameters(StartArgs {
            name: "catsess".into(),
            command: "cat".into(),
            args: vec![],
            cwd: None,
            env: HashMap::new(),
            cols: None,
            rows: None,
            mode: Some("piped".into()),
            buffer_bytes: None,
        }))
        .await
        .unwrap();

        srv.send_mouse(Parameters(MouseArgs {
            name: "catsess".into(),
            x: 3,
            y: 4,
            action: Some("left".into()),
            modifiers: vec![],
            count: Some(2),
            delay_ms: None,
        }))
        .await
        .unwrap();

        // Close stdin so cat sees EOF and exits (cat echoes each write promptly;
        // this is for a clean exit, not to flush).
        srv.close_stdin(Parameters(NameArg {
            name: "catsess".into(),
        }))
        .await
        .unwrap();

        // A left click is press (M) + release (m); count=2 doubles it. Poll the
        // echoed output until the reader thread has drained the pipe.
        let cycle = "\x1b[<0;3;4M\x1b[<0;3;4m";
        let mut out = String::new();
        for _ in 0..40 {
            out = srv
                .sessions
                .with("catsess", |s| match s {
                    Session::Piped(p) => Ok(p.read_stream(Stream::Stdout, false)),
                    Session::Pty(_) => unreachable!("started as piped"),
                })
                .unwrap();
            if out.matches(cycle).count() >= 2 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert_eq!(out, format!("{cycle}{cycle}"));

        srv.sessions.remove("catsess").ok();
    }

    /// Fails if `send_text` with `submit` writes the text and the Enter in one
    /// write, drops the wait between them, or sends an Enter other than `\n`
    /// to a piped session; see `SUBMIT_WAIT_MS` for why they are separate.
    /// As in the `send_mouse` delay test below, the future is driven only
    /// partway, parked on its wait, to see the text echoed without the Enter.
    /// Unix-only, same reasons as the count test.
    #[cfg(unix)]
    #[tokio::test]
    async fn send_text_submit_appends_enter() {
        let srv = TuiServer::new().expect("server starts");
        srv.session_start(Parameters(StartArgs {
            name: "catsess".into(),
            command: "cat".into(),
            args: vec![],
            cwd: None,
            env: HashMap::new(),
            cols: None,
            rows: None,
            mode: Some("piped".into()),
            buffer_bytes: None,
        }))
        .await
        .unwrap();

        let read_stdout = || {
            srv.sessions
                .with("catsess", |s| match s {
                    Session::Piped(p) => Ok(p.read_stream(Stream::Stdout, false)),
                    Session::Pty(_) => unreachable!("started as piped"),
                })
                .unwrap()
        };

        let fut = srv.send_text(Parameters(SendTextArgs {
            name: "catsess".into(),
            text: "hi".into(),
            delay_ms: None,
            submit: Some(true),
        }));
        tokio::pin!(fut);

        // Poll once, racing a timer shorter than SUBMIT_WAIT_MS: the future
        // writes the text and parks on its wait (see the `send_mouse` delay
        // test for why `biased` and the pinned `&mut`).
        tokio::select! {
            biased;
            () = tokio::time::sleep(std::time::Duration::from_millis((SUBMIT_WAIT_MS / 4).max(1))) => {}
            _ = &mut fut => panic!("send_text returned before its submit wait elapsed"),
        }

        // cat echoes the text; the Enter cannot be written while the future
        // is parked, so the buffer must hold the text alone.
        let mut mid = String::new();
        for _ in 0..40 {
            mid = read_stdout();
            if mid.contains("hi") {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert_eq!(mid, "hi");

        let r = fut.await.unwrap();
        let reply = r.content[0].as_text().map(|t| t.text.as_str());
        assert_eq!(reply, Some("text sent, then Enter"));

        let mut out = String::new();
        for _ in 0..40 {
            out = read_stdout();
            if out.ends_with('\n') {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        srv.sessions.remove("catsess").ok();
        assert_eq!(out, "hi\n");
    }

    /// With a non-zero `delay_ms`, `send_mouse` must emit the first click cycle,
    /// pause, then emit the second — not both at once. We drive the future only
    /// partway by racing it against a shorter timer through a pinned `&mut`
    /// (which does NOT cancel it, unlike a plain moved future), observe that
    /// `cat` has echoed just the first cycle, then await it to completion and
    /// confirm the second arrives. Unix-only, same reasons as the count test.
    #[cfg(unix)]
    #[tokio::test]
    async fn send_mouse_delay_spaces_the_cycles() {
        let srv = TuiServer::new().expect("server starts");
        srv.session_start(Parameters(StartArgs {
            name: "catsess".into(),
            command: "cat".into(),
            args: vec![],
            cwd: None,
            env: HashMap::new(),
            cols: None,
            rows: None,
            mode: Some("piped".into()),
            buffer_bytes: None,
        }))
        .await
        .unwrap();

        let read_stdout = || {
            srv.sessions
                .with("catsess", |s| match s {
                    Session::Piped(p) => Ok(p.read_stream(Stream::Stdout, false)),
                    Session::Pty(_) => unreachable!("started as piped"),
                })
                .unwrap()
        };

        let cycle = "\x1b[<0;3;4M\x1b[<0;3;4m";

        // A future is lazy: nothing runs until it is polled.
        let fut = srv.send_mouse(Parameters(MouseArgs {
            name: "catsess".into(),
            x: 3,
            y: 4,
            action: Some("left".into()),
            modifiers: vec![],
            count: Some(2),
            delay_ms: Some(30),
        }));
        tokio::pin!(fut);

        // Poll the future once by racing it against a timer shorter than the
        // delay. The pinned `&mut` means it is NOT dropped when the timer wins:
        // it has written the first cycle and is now parked on its delay sleep.
        // `biased` with the timer first: if a scheduling stall lets both
        // deadlines pass at once, the (necessarily also-ready) timer is polled
        // first, so a correct impl never trips the panic. The panic still fires
        // for a broken delay path that finishes synchronously before the timer.
        tokio::select! {
            biased;
            () = tokio::time::sleep(std::time::Duration::from_millis(5)) => {}
            _ = &mut fut => panic!("send_mouse returned before its inter-click delay elapsed"),
        }

        // Wait for cat to finish echoing the first cycle (it can arrive in two
        // reads: press, then release). This relies on cat echoing promptly with
        // no stdio buffering, since stdin is still open here. The loop condition
        // is the weak `contains` on purpose, so the equality assert below is an
        // INDEPENDENT check — proving the buffer holds exactly one cycle and
        // nothing more, not just re-stating the loop's own exit condition. A
        // second cycle cannot appear here: the future is parked, nothing drives it.
        let mut mid = String::new();
        let mut echoed = false;
        for _ in 0..20 {
            mid = read_stdout();
            if mid.contains(cycle) {
                echoed = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert!(
            echoed,
            "timed out waiting for the first click cycle to be echoed"
        );
        assert_eq!(
            mid, cycle,
            "exactly one click cycle must be present mid-delay, got {mid:?}"
        );

        // Drive the rest: MouseArgs's delay elapses and the second cycle is sent.
        fut.await.unwrap();
        srv.close_stdin(Parameters(NameArg {
            name: "catsess".into(),
        }))
        .await
        .unwrap();

        let mut out = String::new();
        for _ in 0..40 {
            out = read_stdout();
            if out.matches(cycle).count() >= 2 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert_eq!(out, format!("{cycle}{cycle}"));

        srv.sessions.remove("catsess").ok();
    }

    #[test]
    fn wait_return_defaults_to_text() {
        assert_eq!(WaitReturn::default(), WaitReturn::Text);
    }

    #[test]
    fn wait_return_schema_is_flat_enum() {
        // The `schema::flatten_enum` transform must collapse schemars' default
        // oneOf/const representation into a compact `{"type":"string","enum":[…]}`.
        let schema = schemars::schema_for!(WaitReturn);
        let obj = schema.as_object().unwrap();
        assert_eq!(obj.get("type").and_then(|v| v.as_str()), Some("string"));
        assert_eq!(
            obj.get("enum").and_then(|v| v.as_array()),
            Some(&vec![
                serde_json::json!("none"),
                serde_json::json!("text"),
                serde_json::json!("ansi"),
            ]),
        );
        // The oneOf shape (and per-variant descriptions) must be gone.
        assert!(
            obj.get("oneOf").is_none(),
            "oneOf should be collapsed: {schema:?}"
        );
    }

    #[test]
    fn wait_return_property_is_inlined() {
        // `#[schemars(inline)]` must embed the enum directly into each tool's
        // `format` property (no `$ref` / `$defs`), so clients that don't resolve
        // references still see the type and allowed values.
        for root in [
            schemars::schema_for!(WaitTextArgs),
            schemars::schema_for!(WaitStableArgs),
        ] {
            let root = root.as_object().unwrap();
            assert!(
                root.get("$defs").is_none() && root.get("definitions").is_none(),
                "enum should be inlined, no defs: {root:?}"
            );
            let fmt = root["properties"]["format"].as_object().unwrap();
            assert!(
                fmt.get("$ref").is_none(),
                "format must not be a $ref: {fmt:?}"
            );
            assert_eq!(fmt.get("type").and_then(|v| v.as_str()), Some("string"));
            assert!(fmt.get("enum").is_some());
            assert_eq!(fmt.get("default").and_then(|v| v.as_str()), Some("text"));
        }
    }

    #[test]
    fn wait_args_schema_emits_format_default() {
        // `#[serde(default)]` + `Serialize` on WaitReturn is enough for schemars
        // to surface `"default":"text"` — no `#[schemars(default)]` needed.
        for schema in [
            serde_json::to_string(&schemars::schema_for!(WaitTextArgs)).unwrap(),
            serde_json::to_string(&schemars::schema_for!(WaitStableArgs)).unwrap(),
        ] {
            assert!(
                schema.contains(r#""default":"text""#),
                "missing default in {schema}"
            );
        }
    }

    #[test]
    fn no_tool_parameter_publishes_a_null_default() {
        // `#[serde(default)]` on an `Option` field makes schemars publish
        // `"default": null`. Such a field must state its real default with
        // `#[schemars(extend("default" = …))]`, or drop `#[serde(default)]` when
        // it has no fixed default. `router()` includes the `dev-tools` tools when
        // that feature is on.
        for tool in TuiServer::router().list_all() {
            let props = tool
                .input_schema
                .get("properties")
                .and_then(|p| p.as_object());
            for (param, schema) in props.into_iter().flatten() {
                assert_ne!(
                    schema.get("default"),
                    Some(&serde_json::Value::Null),
                    "{}.{param} publishes \"default\": null",
                    tool.name
                );
            }
        }
    }

    #[test]
    fn schema_default_comes_from_the_handler_constant() {
        let tool = TuiServer::router()
            .list_all()
            .into_iter()
            .find(|t| t.name == "wait_for_text")
            .unwrap();
        assert_eq!(
            tool.input_schema["properties"]["timeout_ms"]["default"],
            serde_json::json!(DEFAULT_TIMEOUT_MS)
        );
    }

    #[test]
    fn wait_return_deserializes_lowercase() {
        assert_eq!(
            serde_json::from_str::<WaitReturn>("\"none\"").unwrap(),
            WaitReturn::None
        );
        assert_eq!(
            serde_json::from_str::<WaitReturn>("\"text\"").unwrap(),
            WaitReturn::Text
        );
        assert_eq!(
            serde_json::from_str::<WaitReturn>("\"ansi\"").unwrap(),
            WaitReturn::Ansi
        );
        assert!(serde_json::from_str::<WaitReturn>("\"bogus\"").is_err());
    }

    #[test]
    fn wait_text_args_format_is_optional_and_defaults() {
        // Omitting `format` must keep the plain-text default (backward compat).
        let a: WaitTextArgs = serde_json::from_str(r#"{"name":"s","text":"Ready"}"#).unwrap();
        assert_eq!(a.format, WaitReturn::Text);
        let a: WaitTextArgs =
            serde_json::from_str(r#"{"name":"s","text":"Ready","format":"none"}"#).unwrap();
        assert_eq!(a.format, WaitReturn::None);
    }

    /// `signal`'s tool and parameter descriptions carry only the running
    /// platform's text (built from `cfg_attr` doc lines).
    #[test]
    fn signal_description_is_per_platform() {
        let tool = TuiServer::router()
            .list_all()
            .into_iter()
            .find(|t| t.name == "signal")
            .expect("signal is registered");
        let desc = tool.description.as_deref().unwrap_or_default().to_string();
        let param = tool.input_schema["properties"]["signal"]["description"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        assert!(
            desc.starts_with("Send a signal to a session's program."),
            "{desc}"
        );
        if cfg!(unix) {
            assert!(
                desc.contains("USR2") && desc.contains("use STOP") && !desc.contains("Windows"),
                "{desc}"
            );
            assert!(
                param.starts_with("Signal name") && !param.contains("Windows"),
                "{param}"
            );
        } else {
            assert!(
                desc.contains("types Ctrl+C") && !desc.contains("TSTP"),
                "{desc}"
            );
            assert!(param.contains("Only \"INT\" works on Windows"), "{param}");
        }
    }

    #[test]
    fn resize_description_is_per_platform() {
        let tool = TuiServer::router()
            .list_all()
            .into_iter()
            .find(|t| t.name == "resize")
            .expect("resize is registered");
        let desc = tool.description.as_deref().unwrap_or_default().to_string();
        assert!(desc.starts_with("Resize the terminal"), "{desc}");
        assert_eq!(desc.contains("not reflowed"), cfg!(unix), "{desc}");
    }

    #[test]
    fn signal_names_are_normalized() {
        assert_eq!(normalize_signal("int"), Some("INT"));
        assert_eq!(normalize_signal(" SIGterm "), Some("TERM"));
        assert_eq!(normalize_signal("usr2"), Some("USR2"));
        assert_eq!(normalize_signal("FOO"), None);
        assert_eq!(normalize_signal("SIG"), None);
    }
}

/// `signal` on Windows: INT types a raw 0x03 into a pty session, everything
/// else is refused with a message naming what works.
#[cfg(all(test, unix))]
mod kitty_signal_tests {
    use super::*;

    fn text(r: &CallToolResult) -> String {
        r.content
            .iter()
            .filter_map(|c| c.as_text().map(|t| t.text.clone()))
            .collect()
    }

    /// Start `script` under `sh -c` in a pty and wait until it has enabled kitty flags.
    async fn start_with_kitty(srv: &TuiServer, name: &str, script: &str) {
        srv.session_start(Parameters(StartArgs {
            name: name.into(),
            command: "sh".into(),
            args: vec!["-c".into(), script.into()],
            cwd: None,
            env: HashMap::new(),
            cols: None,
            rows: None,
            mode: Some("pty".into()),
            buffer_bytes: None,
        }))
        .await
        .expect("session_start");
        for _ in 0..100 {
            let flags = srv
                .sessions
                .with(name, |s| match s {
                    Session::Pty(p) => Ok(p.kitty_flags()),
                    Session::Piped(_) => unreachable!("started as pty"),
                })
                .unwrap();
            if flags != 0 {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        srv.sessions.remove(name).ok();
        panic!("kitty flags not enabled within 5 s");
    }

    async fn ctrl_c(srv: &TuiServer, name: &str) -> String {
        let r = srv
            .send_key(Parameters(SendKeyArgs {
                name: name.into(),
                key: "c".into(),
                modifiers: vec!["ctrl".into()],
                count: None,
            }))
            .await
            .expect("send_key");
        text(&r)
    }

    fn exit_status(srv: &TuiServer, name: &str) -> Option<String> {
        srv.sessions
            .with(name, |s| match s {
                Session::Pty(p) => Ok(p.exit_status()),
                Session::Piped(_) => unreachable!("started as pty"),
            })
            .unwrap()
    }

    /// Regression test for issue #23: in line mode with ISIG on, ctrl+c was
    /// kitty-encoded, so the line discipline raised no SIGINT.
    #[tokio::test]
    async fn ctrl_c_interrupts_a_kitty_program_in_line_mode() {
        let srv = TuiServer::new().expect("server starts");
        start_with_kitty(&srv, "line", r"printf '\033[>1u'; sleep 30").await;
        let reply = ctrl_c(&srv, "line").await;
        assert_eq!(reply, "sent key 'c' x1");
        let mut status = None;
        for _ in 0..100 {
            status = exit_status(&srv, "line");
            if status.is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        srv.sessions.remove("line").ok();
        let status = status.expect("program did not exit within 5 s");
        assert!(status.starts_with("signal"), "{status}");
    }

    #[tokio::test]
    async fn ctrl_c_stays_kitty_encoded_in_raw_mode() {
        let srv = TuiServer::new().expect("server starts");
        start_with_kitty(&srv, "raw", r"stty raw -echo; printf '\033[>1u'; sleep 30").await;
        let reply = ctrl_c(&srv, "raw").await;
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        let status = exit_status(&srv, "raw");
        srv.sessions.remove("raw").ok();
        assert_eq!(reply, "sent key 'c' x1 (kitty)");
        assert_eq!(status, None);
    }
}

#[cfg(all(test, windows))]
mod windows_signal_tests {
    use super::*;

    fn text(r: &CallToolResult) -> String {
        r.content
            .iter()
            .filter_map(|c| c.as_text().map(|t| t.text.clone()))
            .collect()
    }

    async fn start(srv: &TuiServer, name: &str, command: &str, args: &[&str], mode: &str) {
        srv.session_start(Parameters(StartArgs {
            name: name.into(),
            command: command.into(),
            args: args.iter().map(|a| (*a).to_string()).collect(),
            cwd: None,
            env: HashMap::new(),
            cols: None,
            rows: None,
            mode: Some(mode.into()),
            buffer_bytes: None,
        }))
        .await
        .expect("session_start");
    }

    async fn signal(srv: &TuiServer, name: &str, sig: &str) -> Result<CallToolResult, McpError> {
        srv.signal(Parameters(SignalArgs {
            name: name.into(),
            signal: sig.into(),
        }))
        .await
    }

    #[tokio::test]
    async fn int_interrupts_a_pty_program() {
        // The server does this at startup; a test run from Git Bash would
        // otherwise pass an inherited "ignore Ctrl+C" flag on to ping.
        assert!(windows_ctrl_c::pass_to_children());
        let srv = TuiServer::new().expect("server starts");
        start(&srv, "ping", "ping", &["-n", "30", "127.0.0.1"], "pty").await;
        // Wait until ping is running and printing, so the Ctrl+C reaches it.
        let mut started = false;
        for _ in 0..100 {
            let screen = srv
                .sessions
                .with("ping", |s| match s {
                    Session::Pty(p) => Ok(p.dump(ScreenFormat::Text).text),
                    Session::Piped(_) => unreachable!("started as pty"),
                })
                .unwrap();
            if screen.contains("127.0.0.1") {
                started = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        if !started {
            srv.sessions.remove("ping").ok();
            panic!("ping printed nothing within 5 s");
        }

        let r = signal(&srv, "ping", "SIGINT").await.expect("signal INT");
        assert!(
            text(&r).starts_with("typed Ctrl+C (byte 0x03)"),
            "{}",
            text(&r)
        );
        let r = srv
            .wait_for_exit(Parameters(WaitExitArgs {
                name: "ping".into(),
                timeout_ms: Some(5000),
            }))
            .await
            .expect("wait_for_exit");
        srv.sessions.remove("ping").ok();
        assert!(text(&r).starts_with("exited: "), "{}", text(&r));
    }

    #[tokio::test]
    async fn other_signals_piped_sessions_and_exited_programs_are_refused() {
        let srv = TuiServer::new().expect("server starts");
        start(&srv, "pty", "ping", &["-n", "30", "127.0.0.1"], "pty").await;
        start(&srv, "piped", "ping", &["-n", "30", "127.0.0.1"], "piped").await;
        start(&srv, "done", "cmd.exe", &["/c", "exit 0"], "pty").await;
        srv.wait_for_exit(Parameters(WaitExitArgs {
            name: "done".into(),
            timeout_ms: Some(5000),
        }))
        .await
        .expect("wait_for_exit");

        let term = signal(&srv, "pty", "TERM").await.unwrap_err().message;
        let unknown = signal(&srv, "pty", "FOO").await.unwrap_err().message;
        let piped = signal(&srv, "piped", "INT").await.unwrap_err().message;
        let done = signal(&srv, "done", "INT").await.unwrap_err().message;
        for name in ["pty", "piped", "done"] {
            srv.sessions.remove(name).ok();
        }

        assert!(
            term.contains("TERM is not supported on Windows") && term.contains("INT"),
            "{term}"
        );
        assert_eq!(unknown, "unknown signal 'FOO'");
        assert!(
            piped.contains("piped session cannot be interrupted"),
            "{piped}"
        );
        assert!(done.contains("already exited"), "{done}");
    }
}

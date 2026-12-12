# tui_mcp

An MCP server for remote-controlling and observing TUI programs. It runs a
program under a real PTY with an embedded terminal emulator (`vt100`). You drive
the program with simulated keyboard and mouse input, and read the rendered
screen back as text. This works even when the program toggles raw mode, switches
to the alternate screen, or restarts a child at runtime.

## Why a PTY plus emulator

You never touch the controlling terminal. The program writes bytes to a pseudo
terminal, and those bytes are fed to a `vt100` parser that keeps a virtual
screen grid. Reading the screen just dumps that grid. That sidesteps the usual
raw-mode testing pain. Raw and cooked toggles, alternate-screen switches, and
programs that come and go are all just byte streams the emulator already
understands.

## Build

```bash
cargo build --release
```

## Development build

The `dev-tools` feature adds tooling that exists only to support work on
`tui_mcp` itself. It is off by default, so a released binary never carries it:

```bash
cargo build --features dev-tools
```

It currently adds one tool:

| Tool | Purpose |
|------|---------|
| `dev_info` | Report the running executable's path and mtime, version, enabled features, target and uptime. |

The problem it solves: an MCP server over stdio never hot-reloads. Rebuilding
replaces the file on disk, but the client keeps talking to the process it
already spawned, so until that connection is restarted the server answering is
still the old build &ndash; and rereading the source will never reveal it. This
gets worse under a launcher that runs the binary from a snapshot copy &ndash; one
way to keep the build directory writable while the server holds a binary open
&ndash; because then the running file is not even the one just built.

`dev_info` makes the running image state its own identity:

```
tui_mcp 1.2.1
  executable:       /home/dev/tui_mcp/target/debug/tui_mcp
  binary mtime:     2026-09-05 17:21:18 UTC (2m26s ago)
  started:          2026-09-05 17:23:45 UTC (0s ago)
  features:         dev-tools
  target:           x86_64 linux (gnu)
  family:           unix
  debug_assertions: on
  protocol:         MCP 2025-03-26
```

`binary mtime` identifies which build is running &ndash; compare it against when
you last built. Timestamps are UTC, so they also compare directly against file
listings and logs from any machine.

Read the label literally: it is the mtime of the file at the executable's path,
not of the loaded image. Those diverge as soon as a rebuild replaces or removes
that file, and on Linux the divergence is the clearest reading of all. Cargo
does not overwrite the binary in place; it unlinks it and links a fresh one, so
a server still running the old build reports:

```
  executable:       /home/dev/tui_mcp/target/debug/tui_mcp (deleted)
  binary mtime:     <unavailable>
  started:          2026-09-05 17:26:15 UTC (1m58s ago)
```

The `(deleted)` suffix is the kernel's own annotation on `/proc/pid/exe` for a
path that has been unlinked, and it says outright that this process is serving a
binary no longer on disk.

Where a rebuild leaves the running file untouched &ndash; a snapshot launcher, or
any platform that will not unlink a mapped image &ndash; nothing in the output
flags a stale process, and the mtime is the only clue: it will name the build
you made before last.

The behavior above was checked on Linux and Windows. macOS is untested: it
resolves the executable's path by a different mechanism than Linux does, so
which of the two readings a stale process gets there is unconfirmed.

## Register with an MCP client

`tui_mcp` speaks MCP over stdio, so any MCP-capable client can run it. Point the
client at the binary you built, using the absolute path to
`target/release/tui_mcp`. Configure it the way your client expects. Two common
formats are shown below.

Many clients (Claude Code, Cursor, VS Code, Windsurf, and others) use a JSON
config that lists MCP servers:

```json
{
  "mcpServers": {
    "tui": { "command": "/path/to/tui_mcp/target/release/tui_mcp" }
  }
}
```

Others use a TOML config. For the Codex CLI, add this to `~/.codex/config.toml`:

```toml
[mcp_servers.tui]
command = "/path/to/tui_mcp/target/release/tui_mcp"
```

Some clients also provide a command-line helper that writes the config for you:

```bash
# Claude Code
claude mcp add tui -- /path/to/tui_mcp/target/release/tui_mcp

# Codex CLI
codex mcp add tui -- /path/to/tui_mcp/target/release/tui_mcp
```

Check your client's own documentation for the exact location and format.

### Optional: huge pages on Linux

On Linux with glibc, large screenshots can be a few milliseconds faster if malloc
uses huge pages. Set `GLIBC_TUNABLES` in the server's registration, since glibc
only reads it when the process starts:

```json
{
  "mcpServers": {
    "tui": {
      "command": "/path/to/tui_mcp/target/release/tui_mcp",
      "env": { "GLIBC_TUNABLES": "glibc.malloc.hugetlb=1" }
    }
  }
}
```

In a 130x70 terminal this cut a screenshot from about 29-34 ms to 25-27 ms, for
1-2 MB more memory. Small screens don't benefit: an 80x24 image is smaller than
one 2 MB huge page. The setting needs glibc 2.35 or newer, and
`/sys/kernel/mm/transparent_hugepage/enabled` must be `madvise` or `always`.

Programs started with `session_start` inherit the variable. To start one without
it, pass `"env": { "GLIBC_TUNABLES": null }`.

## Tools

| Tool | Purpose |
|------|---------|
| `session_start` | Spawn a program. `mode: "pty"` (default, real TUI) or `"piped"` (separate stdout/stderr, no TTY). |
| `session_list` | List sessions with kind, command, cwd and exit status (`running`, `exit code: N`, or on Unix `signal: ...`). |
| `session_stop` | Kill and remove a session. |
| `session_purge` | Remove all sessions whose program has already exited. |
| `signal` | Send an OS signal (INT, TERM, HUP, TSTP, CONT, WINCH, USR1, ...) to a session's process. On Windows only `INT` works, in pty mode: it types Ctrl+C (byte `0x03`). |
| `send_key` | Named key plus ctrl/alt/shift modifiers, optional repeat `count`. |
| `send_keys` | A sequence of key presses in one call, e.g. `["ctrl+c", "enter"]` (optional `delay_ms`). |
| `send_text` | Type literal text (optional `delay_ms` to pace characters, `submit` to press Enter afterwards). |
| `paste` | Paste multi-line text. Wraps in bracketed-paste markers when the program enabled the mode. |
| `send_bytes` | Raw bytes with `\n \r \t \e \xHH` escapes, for anything the key and mouse tools don't cover. |
| `send_mouse` | Click, scroll, drag, or hover at 1-based `(x, y)` (SGR mouse reporting). `count` repeats the action (`count: 2` = double-click); `delay_ms` spaces the repeats. |
| `read_screen` | Dump the pty screen as text or ANSI, with size and cursor. Preferred and cheapest. |
| `screenshot` | PNG of the pty screen for color and layout checks. Costlier, so use it only when colors matter. |
| `screenshot_to_file` | Write a PNG of the pty screen to a file and return a short confirmation, for the user or documentation. Never overwrites: uses an indexed name like `shot(1).png` on collision. |
| `read_scrollback` | Paged scrollback history (visible plus scrolled-off lines) with line numbers. |
| `search_scrollback` | Regex search over scrollback. Returns matching lines with optional context. |
| `read_output` | Read buffered stdout/stderr of a piped session (`clear` to drain). |
| `close_stdin` | Send EOF to a piped program. |
| `resize` | Resize a pty (cols by rows). |
| `wait_for_text` | Block until text appears on screen. `regex` matches a pattern, `absent` waits for it to disappear. `format` controls the returned screen (`none`/`text`/`ansi`). |
| `wait_for_stable` | Block until the screen stops changing (with timeout). `format` controls the returned screen (`none`/`text`/`ansi`). |
| `wait_for_change` | Block until the screen changes from its current contents. `format` controls the returned screen (`none`/`text`/`ansi`). If screen is not changed &ndash; just returns status line. |
| `wait_for_exit` | Block until the program exits. Returns the exit status: `exit code: N` in both modes, or on Unix `signal: ...` (pty: the signal's description, piped: its number and name). |
| `wait_for_output` | Block until a piped session's stdout/stderr contains text or a regex match. |
| `sleep` | Fixed wait, capped by `max_ms` (hard cap 60 s). |

## Kitty keyboard protocol

If a program enables the [kitty keyboard protocol](https://sw.kovidgoyal.net/kitty/keyboard-protocol/)
(as some modern TUIs do), the server notices it on the program's output stream
and answers the flags query so the program actually turns it on. `send_key` then
encodes keys in the kitty form, so `Ctrl+C` becomes `CSI 99;5u`. That cleanly
disambiguates modified keys. Programs that do not use it are unaffected and get
the legacy xterm encoding. Functional keys such as arrows, F-keys, and Home/End
keep their standard CSI forms. `send_key` adds `(kitty)` to its result when it
used the kitty encoding.

## Pasting multi-line text

Typing a multi-line block with `send_text` makes editors treat each line as
keystrokes. Auto-indent then shifts your code, and leading characters can
trigger commands. The `paste` tool avoids that. The server notices when a
program has enabled bracketed paste mode (`CSI ? 2004 h` on its output) and wraps
the text in `ESC[200~ ... ESC[201~`, so editors like vim and nano insert it
verbatim. If the program has not enabled the mode, `paste` sends the text as-is
and says so in its result.

## Key names

Single characters, or one of: `enter`, `tab`, `esc`, `backspace`, `delete`,
`insert`, `home`, `end`, `pageup`, `pagedown`, `up`, `down`, `left`, `right`,
`f1` through `f12`, `space`. Modifiers combine, for example
`key="c", modifiers=["ctrl"]`.

## Reading the screen: text vs screenshot

`read_screen` returns plain text and is the cheapest way to observe a TUI, so use
it by default. `screenshot` renders the screen to a PNG with the real foreground
and background colors, which costs far more tokens. Reach for it only when a
color or layout question cannot be answered from text alone.

`screenshot_to_file` writes the same PNG to a file and returns only a short
confirmation, so it spends no image tokens. Use it when the picture is for a
human or for documentation rather than for the model. It never overwrites an
existing file: it adds `(1)`, `(2)`, ... to the name instead and reports the
path it wrote.

When a program emits OSC 8 hyperlinks, `format: "ansi"` appends a `Hyperlinks:`
footnote listing the URIs of links whose text is currently on screen. This is
best effort: links are matched back to the screen by their display text, since
the emulator does not track their exact position. A link is forgotten as soon as
a read no longer finds its text, so a link that has scrolled away will not
reappear later just because another line happens to contain the same words.

## Wait tools: returning the screen

`wait_for_text`, `wait_for_stable`, and `wait_for_change` take an optional
`format` that says what to return once the wait resolves:

- `none` — the outcome only (e.g. `matched in ~40ms` / `gone in ~40ms` /
  `changed in ~40ms` / `stable in ~350ms`, or a `TIMEOUT ...` line). No screen
  payload. Use it when the call is pure synchronization and the screen would be
  discarded.
- `text` — the plain-text screen (the default; omitting `format` is unchanged
  behavior).
- `ansi` — the screen with ANSI color/attribute escapes, like
  `read_screen { format: "ansi" }`.

Matching always runs on the plain-text screen, so the `format` value never
changes *whether* the wait matches — only what comes back. `text`/`ansi` capture
the screen from the same frame that satisfied the wait, so the returned ANSI is
guaranteed to be the state that matched (no separate `read_screen` race on UIs
that redraw quickly).

A successful outcome carries how long the wait took (`in ~{N}ms`). It is
approximate — measured from when the tool started polling, not from any earlier
input, and rounded to the poll granularity — so treat it as a rough latency
signal, not an exact reaction time.

For `wait_for_change`, a timeout means the screen never changed, so it still
equals what the caller already had. In that case the timeout returns the outcome
line alone regardless of `format` — the unchanged screen is never echoed back.

## Scrollback

The visible screen is only `rows` by `cols`. Lines that scroll off the top are
kept in an internal scrollback buffer of 5000 lines. `read_scrollback` returns
that history one page at a time (100 lines per page by default, most recent
first) so it does not flood context. `search_scrollback` runs a regex over the
whole history and returns just the matching lines. Full-screen TUIs like vim and
htop usually have no scrollback, so use `read_screen` there.

## Output buffering (piped mode)

Each piped session keeps its stdout and stderr in a bounded ring buffer, 2 MiB
per stream by default and configurable with `buffer_bytes` on `session_start`.
If a program produces more than that between reads, the oldest bytes are dropped.
`read_output` then prepends a notice like
`[tui_mcp: N earlier byte(s) dropped ...]` so the truncated output is never
mistaken for the program's complete output. For chatty long-running programs,
read often and pass `clear: true`.

## Environment of started programs

A started program inherits the server's environment, with one exception: the
variables an MCP client sets about its own session and account are removed, such
as its session ids, its messaging token and socket, and the signed-in user's
email and account ids. They describe the agent's session, not the program's, and
some are private. A nested agent started with them would also act as part of the
host session. Everything else is passed on as the server has it, including
variables you set yourself with the same prefix.

Only Claude Code's variables are removed for now. The full list is
`STRIPPED_CLIENT_ENV` in [`src/child_env.rs`](src/child_env.rs). To pass one of
them anyway, set it in the `env` argument of `session_start`: values given there
always win. A `null` value in `env` removes that variable instead, for any name,
inherited or not.

## Security model

This server runs whatever commands the connected client asks it to, in the
server's own user account, environment, and working directory. That is the whole
point of it. Only connect it to clients you trust, and run it with no more
privilege than the tasks need. It opens no network ports of its own.

## Typical flow

1. `session_start { name, command }`
2. `wait_for_text` or `wait_for_stable` to sync
3. `send_key`, `send_keys`, `send_text`, or `send_mouse`
4. `read_screen` to observe
5. `session_stop` (or `session_purge`) when done

## License

Dual-licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT license ([LICENSE-MIT](LICENSE-MIT))

at your option. The bundled font `assets/DejaVuSansMono.ttf` is distributed
under the Bitstream Vera license. See
[`assets/DejaVuSansMono.LICENSE.txt`](assets/DejaVuSansMono.LICENSE.txt).

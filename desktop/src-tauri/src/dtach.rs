//! dtach terminal backend: raw bytes in, raw bytes out.
//!
//! tmux sits between J1 and the agent as a terminal emulator: input goes in as `send-keys`
//! commands, output comes back as `capture-pane` snapshots, and whatever scrolled past between two
//! snapshots is gone. dtach is only a PTY holder with a Unix socket, so nothing is interpreted on
//! the way through. A session here is three existing tools stacked:
//!
//! ```text
//! dtach (keeps the PTY alive, socket for input + resize)
//!   └─ script -f (writes every output byte to <name>.log, attached client or not)
//!        └─ the agent CLI
//! ```
//!
//! dtach itself keeps no history and DISCARDS output while no client is attached, which is why
//! `script` is in the stack: the log is the output stream, addressed by byte offset, and it keeps
//! growing while this process is down. Because there is no emulator to ask "what is on screen",
//! the same bytes are replayed into a headless `vt100` parser here — that is what replaces
//! `capture-pane`, and it also knows the pane's modes (application cursor keys, bracketed paste),
//! which is what `send-keys` used tmux for.
//!
//! Opt-in per host with `JOHNNYONE_TERMINAL_BACKEND=dtach`. A session's backend is carried by its
//! pane id (`dtach:<name>` versus tmux's `%N`), so both kinds coexist on one host: sessions created
//! under tmux, external tmux sessions the user attached, and the plan-agent panes all keep working.
//!
//! Linux only for now: it relies on util-linux `script --log-out` and `/proc`.

use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, UNIX_EPOCH};

const PANE_PREFIX: &str = "dtach:";
/// Scrollback the screen model keeps — the same ceiling the tmux path reports (`history_lines`).
const SCROLLBACK_LINES: usize = 2000;
/// After a host restart the screen is rebuilt by replaying the log. Replaying an unbounded log
/// would stall the first capture, so only the tail is replayed; a TUI repaints well within this.
const REPLAY_TAIL_BYTES: u64 = 8 * 1024 * 1024;
const DEFAULT_COLS: u16 = 100;
const DEFAULT_ROWS: u16 = 30;

// dtach's wire protocol (dtach.h): fixed 10-byte packets — type, len, then 8 payload bytes that
// are either input (`MSG_PUSH`, `len` of them valid) or a `struct winsize` (`MSG_WINCH`).
const MSG_PUSH: u8 = 0;
const MSG_WINCH: u8 = 3;
const PACKET_PAYLOAD: usize = 8;

/// One captured screen, in the shape the tmux path produces.
#[derive(Debug)]
pub struct Capture {
    pub content: String,
    pub cursor_x: u16,
    pub cursor_y: u16,
    pub history_lines: u16,
}

/// Whether NEW owned sessions are created under dtach.
pub fn enabled() -> bool {
    std::env::var("JOHNNYONE_TERMINAL_BACKEND")
        .map(|v| v.trim().eq_ignore_ascii_case("dtach"))
        .unwrap_or(false)
}

pub fn pane_id(name: &str) -> String {
    format!("{PANE_PREFIX}{name}")
}

/// The session name behind a pane id, if the pane is a dtach one.
pub fn pane_name(pane_id: &str) -> Option<&str> {
    pane_id.strip_prefix(PANE_PREFIX)
}

/// Session names become file names, so only the characters `tmux_session_name` emits are allowed.
fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// Where sockets, logs and pid files live. A Unix socket path is limited to ~108 bytes, so the
/// default is the short per-user runtime dir rather than the data dir.
fn dir() -> PathBuf {
    if let Ok(custom) = std::env::var("JOHNNYONE_DTACH_DIR") {
        if !custom.trim().is_empty() {
            return PathBuf::from(custom);
        }
    }
    let base = std::env::var("XDG_RUNTIME_DIR")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    base.join("johnnyone-dtach")
}

fn file(name: &str, ext: &str) -> Result<PathBuf, String> {
    if !valid_name(name) {
        return Err(format!("'{name}' is not a valid dtach session name"));
    }
    Ok(dir().join(format!("{name}.{ext}")))
}

/// The raw output log of a session — the byte-addressed stream a live terminal view reads.
pub fn log_path(name: &str) -> Result<PathBuf, String> {
    file(name, "log")
}

/// Is a dtach master listening for this session? Decided by connecting, not by the socket file
/// existing: a killed master leaves its socket behind.
pub fn alive(name: &str) -> bool {
    file(name, "sock")
        .map(|sock| UnixStream::connect(sock).is_ok())
        .unwrap_or(false)
}

/// Every live dtach session: name, creation time (unix seconds), attached clients.
///
/// Attached is always 0 — dtach does not report its clients. That errs toward the orphan sweep
/// treating a session as unwatched, which is the same answer tmux gives for a headless pane.
pub fn inventory() -> Vec<(String, i64, u32)> {
    let Ok(entries) = std::fs::read_dir(dir()) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("sock") {
            continue;
        }
        let Some(name) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        if !alive(name) {
            continue;
        }
        let created = entry
            .metadata()
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        out.push((name.to_string(), created, 0));
    }
    out.sort();
    out
}

pub fn live_names() -> Vec<String> {
    inventory().into_iter().map(|(name, _, _)| name).collect()
}

/// Quote one argument for `sh`. `script -c` takes a command STRING, so the argv has to survive a
/// shell parse intact — a model name or path with a space must not split.
fn shell_quote(arg: &str) -> String {
    if !arg.is_empty()
        && arg
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/' | '=' | ':' | ','))
    {
        return arg.to_string();
    }
    format!("'{}'", arg.replace('\'', "'\\''"))
}

/// How [`create_with`] starts a session.
#[derive(Debug, Clone, Copy, Default)]
pub struct CreateOptions {
    /// Keep the existing log and append to it, so a session re-run under the same name keeps its
    /// history on screen (what tmux's `respawn-pane` gave).
    pub append: bool,
    /// Keep the session up after the command exits, marked [`finished`], so its last screen stays
    /// readable (what tmux's `remain-on-exit` gave). [`kill`] ends it.
    pub hold: bool,
}

/// Start `command args…` in `working_dir` under dtach + script, detached.
pub async fn create(
    name: &str,
    working_dir: &str,
    command: &str,
    args: &[String],
    cols: u16,
    rows: u16,
) -> Result<(), String> {
    create_with(name, working_dir, command, args, cols, rows, CreateOptions::default()).await
}

/// Whether a held session's command has exited (see [`CreateOptions::hold`]).
pub fn finished(name: &str) -> bool {
    file(name, "done").map(|p| p.exists()).unwrap_or(false)
}

/// [`create`], with [`CreateOptions`].
pub async fn create_with(
    name: &str,
    working_dir: &str,
    command: &str,
    args: &[String],
    cols: u16,
    rows: u16,
    opts: CreateOptions,
) -> Result<(), String> {
    let sock = file(name, "sock")?;
    let log = file(name, "log")?;
    let pid = file(name, "pid")?;
    let done = file(name, "done")?;
    let (cols, rows) = (cols.max(20), rows.max(5));

    let dir = dir();
    std::fs::create_dir_all(&dir).map_err(|e| format!("Failed to create {}: {e}", dir.display()))?;
    // Logs hold everything an agent printed; keep them to this user.
    let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    // A dead master leaves its socket behind and dtach refuses to bind over it.
    let _ = std::fs::remove_file(&sock);
    let _ = std::fs::remove_file(&done);
    if !opts.append {
        let _ = std::fs::remove_file(&log);
    }

    let inner = std::iter::once(command)
        .chain(args.iter().map(String::as_str))
        .map(shell_quote)
        .collect::<Vec<_>>()
        .join(" ");
    // Values go in as positional parameters so no path or command is spliced into shell text.
    // `stty` first: with no client attached the PTY starts 0x0, and `script` copies whatever size
    // it finds at startup to the agent's terminal. `exec` so the recorded pid is `script` itself.
    // A held session runs `script` as a child instead, then marks itself done and idles until
    // killed (`kill` ends the whole process tree).
    let script = if opts.append { "script -qfa" } else { "script -qf" };
    let wrapper = if opts.hold {
        format!(r#"echo $$ > "$1"; stty rows "$2" cols "$3"; {script} --log-out "$4" -c "$5"; : > "$6"; exec sleep 2147483647"#)
    } else {
        format!(r#"echo $$ > "$1"; stty rows "$2" cols "$3"; exec {script} --log-out "$4" -c "$5""#)
    };

    let output = tokio::process::Command::new("dtach")
        .arg("-n")
        .arg(&sock)
        // No detach or suspend characters: every input byte belongs to the agent.
        .args(["-E", "-z", "-r", "none", "sh", "-c", &wrapper, "sh"])
        .arg(&pid)
        .arg(rows.to_string())
        .arg(cols.to_string())
        .arg(&log)
        .arg(&inner)
        .arg(&done)
        .current_dir(working_dir)
        // The host is often launched without a terminal (or from inside tmux); the agent must see
        // the terminal type the screen model implements.
        .env("TERM", "xterm-256color")
        .env_remove("TMUX")
        .env_remove("TMUX_PANE")
        .output()
        .await
        .map_err(|e| format!("Failed to run dtach (is it installed?): {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(if stderr.is_empty() {
            format!("dtach failed with status {}", output.status)
        } else {
            stderr
        });
    }

    {
        let mut screens = screens().lock().unwrap();
        // An appended log keeps the screen it already had (or rebuilds it from the log on demand).
        if !opts.append || !screens.contains_key(name) {
            screens.insert(name.to_string(), Screen::new(rows, cols));
        }
    }
    let _ = std::fs::write(file(name, "size")?, format!("{cols} {rows}"));

    // `dtach -n` returns as soon as it has forked; the socket appears a moment later.
    for _ in 0..40 {
        if alive(name) {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Err(format!("dtach session '{name}' did not start"))
}

fn connect(name: &str) -> Result<UnixStream, String> {
    let sock = file(name, "sock")?;
    UnixStream::connect(&sock).map_err(|e| format!("dtach session '{name}' is not running: {e}"))
}

/// Write raw bytes to the session's terminal, exactly as given.
pub fn send_bytes(name: &str, bytes: &[u8]) -> Result<(), String> {
    if bytes.is_empty() {
        return Ok(());
    }
    let mut stream = connect(name)?;
    // One `write` per packet, as `dtach -p` does: the master reads one fixed-size packet per
    // wakeup and has no reassembly, so a packet must never straddle two writes.
    for chunk in bytes.chunks(PACKET_PAYLOAD) {
        let mut packet = [0u8; 2 + PACKET_PAYLOAD];
        packet[0] = MSG_PUSH;
        packet[1] = chunk.len() as u8;
        packet[2..2 + chunk.len()].copy_from_slice(chunk);
        stream
            .write_all(&packet)
            .map_err(|e| format!("Failed to write to dtach session '{name}': {e}"))?;
    }
    Ok(())
}

/// Paste a block of text. Bracketed when the program asked for it, so a multi-line prompt arrives
/// as one paste instead of a line-by-line submit; otherwise newlines become carriage returns,
/// which is what `tmux paste-buffer` did.
pub fn paste(name: &str, text: &str) -> Result<(), String> {
    let bracketed = with_screen(name, |screen| screen.parser.screen().bracketed_paste())?;
    if bracketed {
        let mut bytes = b"\x1b[200~".to_vec();
        bytes.extend_from_slice(text.as_bytes());
        bytes.extend_from_slice(b"\x1b[201~");
        send_bytes(name, &bytes)
    } else {
        send_bytes(name, text.replace("\r\n", "\r").replace('\n', "\r").as_bytes())
    }
}

/// Send tmux-style key names (`Enter`, `Down`, `C-c`, `M-x` …) as the bytes a terminal would.
pub fn send_keys(name: &str, keys: &[String]) -> Result<(), String> {
    let app_cursor = with_screen(name, |screen| screen.parser.screen().application_cursor())?;
    let mut bytes = Vec::new();
    for key in keys {
        bytes.extend(key_bytes(key, app_cursor).ok_or_else(|| format!("Unknown key `{key}`"))?);
    }
    send_bytes(name, &bytes)
}

/// The bytes for one tmux key name. `app_cursor` is the pane's DECCKM mode: arrows, Home and End
/// are `ESC O x` in application mode and `ESC [ x` otherwise, and full-screen agent CLIs switch
/// into the former — the reason the tmux path sent names rather than bytes.
fn key_bytes(key: &str, app_cursor: bool) -> Option<Vec<u8>> {
    let cursor = |letter: char| -> Vec<u8> {
        let intro = if app_cursor { "\x1bO" } else { "\x1b[" };
        format!("{intro}{letter}").into_bytes()
    };
    let cursor_letter = |name: &str| match name {
        "Up" => Some('A'),
        "Down" => Some('B'),
        "Right" => Some('C'),
        "Left" => Some('D'),
        "Home" => Some('H'),
        "End" => Some('F'),
        _ => None,
    };

    if let Some(letter) = cursor_letter(key) {
        return Some(cursor(letter));
    }
    let named: Option<&[u8]> = match key {
        "Enter" => Some(b"\r"),
        "Escape" => Some(b"\x1b"),
        "Tab" => Some(b"\t"),
        "BTab" => Some(b"\x1b[Z"),
        "Space" => Some(b" "),
        "BSpace" => Some(b"\x7f"),
        "DC" => Some(b"\x1b[3~"),
        "IC" => Some(b"\x1b[2~"),
        "PageUp" => Some(b"\x1b[5~"),
        "PageDown" => Some(b"\x1b[6~"),
        "F1" => Some(b"\x1bOP"),
        "F2" => Some(b"\x1bOQ"),
        "F3" => Some(b"\x1bOR"),
        "F4" => Some(b"\x1bOS"),
        "F5" => Some(b"\x1b[15~"),
        "F6" => Some(b"\x1b[17~"),
        "F7" => Some(b"\x1b[18~"),
        "F8" => Some(b"\x1b[19~"),
        "F9" => Some(b"\x1b[20~"),
        "F10" => Some(b"\x1b[21~"),
        "F11" => Some(b"\x1b[23~"),
        "F12" => Some(b"\x1b[24~"),
        _ => None,
    };
    if let Some(bytes) = named {
        return Some(bytes.to_vec());
    }

    for (prefix, modifier) in [("C-", 5u8), ("M-", 3u8)] {
        let Some(rest) = key.strip_prefix(prefix) else {
            continue;
        };
        // Modified cursor keys use the xterm `CSI 1 ; <mod> <letter>` form in either cursor mode.
        if let Some(letter) = cursor_letter(rest) {
            return Some(format!("\x1b[1;{modifier}{letter}").into_bytes());
        }
        if prefix == "M-" {
            let mut bytes = vec![0x1b];
            bytes.extend(key_bytes(rest, app_cursor)?);
            return Some(bytes);
        }
        let mut chars = rest.chars();
        return match (chars.next(), chars.next()) {
            (Some(c), None) if c.is_ascii() => Some(vec![match c {
                '?' => 0x7f,
                _ => (c.to_ascii_uppercase() as u8) & 0x1f,
            }]),
            // Control on a named key that has no control form (C-Enter …) is the key itself.
            _ => key_bytes(rest, app_cursor),
        };
    }

    let mut chars = key.chars();
    match (chars.next(), chars.next()) {
        (Some(c), None) => Some(c.to_string().into_bytes()),
        _ => None,
    }
}

/// Resize the session's terminal. The master applies the size to its PTY, `script` gets the
/// SIGWINCH and passes the size on to the agent's.
pub fn resize(name: &str, cols: u16, rows: u16) -> Result<(), String> {
    let (cols, rows) = (cols.max(20), rows.max(5));
    let mut packet = [0u8; 2 + PACKET_PAYLOAD];
    packet[0] = MSG_WINCH;
    // struct winsize { ws_row, ws_col, ws_xpixel, ws_ypixel } in host byte order.
    packet[2..4].copy_from_slice(&rows.to_ne_bytes());
    packet[4..6].copy_from_slice(&cols.to_ne_bytes());
    connect(name)?
        .write_all(&packet)
        .map_err(|e| format!("Failed to resize dtach session '{name}': {e}"))?;

    with_screen(name, |screen| screen.parser.screen_mut().set_size(rows, cols))?;
    let _ = std::fs::write(file(name, "size")?, format!("{cols} {rows}"));
    Ok(())
}

/// `(cols, rows)` of the session's terminal.
pub fn size(name: &str) -> Result<(u16, u16), String> {
    with_screen(name, |screen| {
        let (rows, cols) = screen.parser.screen().size();
        (cols, rows)
    })
}

/// The current screen, with `history` scrollback lines above it when available.
pub fn capture(name: &str, history: u16) -> Result<Capture, String> {
    if !alive(name) {
        return Err(format!("dtach session '{name}' is not running"));
    }
    with_screen(name, |screen| screen.capture(history as usize))
}

/// The visible screen as plain text, no colour — what `tmux capture-pane -p` gives, for readers
/// that look for words on the screen (the question watcher).
pub fn screen_text(name: &str) -> Result<String, String> {
    if !alive(name) {
        return Err(format!("dtach session '{name}' is not running"));
    }
    with_screen(name, |screen| {
        screen.parser.screen_mut().set_scrollback(0);
        screen.parser.screen().contents()
    })
}

/// End a session: terminate `script` (which hangs up the agent's terminal), then force whatever
/// is still alive. `Ok(true)` when a live session was ended.
pub async fn kill(name: &str) -> Result<bool, String> {
    let was_alive = alive(name);
    let pid_file = file(name, "pid")?;
    let root = std::fs::read_to_string(&pid_file)
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok());

    if let (true, Some(root)) = (was_alive, root) {
        // Collected BEFORE the first signal: once `script` exits its children are reparented and
        // can no longer be found from it.
        let family = descendants(root);
        signal("-TERM", &[root]);
        for _ in 0..40 {
            if !alive(name) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let mut all = family;
        all.push(root);
        signal("-KILL", &all);
        for _ in 0..20 {
            if !alive(name) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        if alive(name) {
            return Err(format!("dtach session '{name}' could not be stopped"));
        }
    }

    // The log is deliberately kept: it is the record of what the agent did.
    for ext in ["sock", "pid", "size", "done"] {
        let _ = std::fs::remove_file(file(name, ext)?);
    }
    screens().lock().unwrap().remove(name);
    Ok(was_alive)
}

fn descendants(root: u32) -> Vec<u32> {
    let mut found = Vec::new();
    let mut queue = vec![root];
    while let Some(pid) = queue.pop() {
        let children = std::fs::read_to_string(format!("/proc/{pid}/task/{pid}/children"))
            .unwrap_or_default();
        for child in children.split_whitespace().filter_map(|c| c.parse::<u32>().ok()) {
            found.push(child);
            queue.push(child);
        }
    }
    found
}

fn signal(sig: &str, pids: &[u32]) {
    if pids.is_empty() {
        return;
    }
    let _ = std::process::Command::new("kill")
        .arg(sig)
        .args(pids.iter().map(u32::to_string))
        .stderr(std::process::Stdio::null())
        .status();
}

// ── screen model ──────────────────────────────────────────────────────────────────────────────

struct Screen {
    parser: vt100::Parser,
    /// How much of the log has been fed to `parser`.
    offset: u64,
    /// Whether the byte at `offset` starts a line (where `script` writes its banner).
    line_start: bool,
}

fn screens() -> &'static Mutex<HashMap<String, Screen>> {
    static SCREENS: OnceLock<Mutex<HashMap<String, Screen>>> = OnceLock::new();
    SCREENS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// The line `script` writes into its log each time it starts, which the agent never printed.
const BANNER: &[u8] = b"Script started on ";

/// Drop every `script` start banner from `data` — one per run, so an appended log (a session
/// re-run under the same name) has one per run, not only at offset 0. `line_start` says whether
/// `data[0]` begins a line. Returns the bytes to feed and how many of `data` were consumed: a
/// banner still being written stops consumption in front of it, to be taken up on the next call.
fn strip_banners(data: &[u8], line_start: bool) -> (Vec<u8>, usize) {
    let mut out = Vec::with_capacity(data.len());
    let mut i = 0;
    let mut at_start = line_start;
    while i < data.len() {
        if at_start {
            let rest = &data[i..];
            let n = rest.len().min(BANNER.len());
            if rest[..n] == BANNER[..n] {
                match rest.iter().position(|b| *b == b'\n') {
                    Some(end) if n == BANNER.len() => {
                        i += end + 1;
                        continue;
                    }
                    // Too short to tell yet, or the banner's line is not finished.
                    _ if n < BANNER.len() || !rest.contains(&b'\n') => return (out, i),
                    _ => {}
                }
            }
        }
        // Copy through the end of this line.
        let end = data[i..].iter().position(|b| *b == b'\n').map(|p| i + p + 1).unwrap_or(data.len());
        out.extend_from_slice(&data[i..end]);
        at_start = data[end - 1] == b'\n';
        i = end;
    }
    (out, i)
}

/// Run `f` on a session's screen model after bringing it up to date with the log.
fn with_screen<R>(name: &str, f: impl FnOnce(&mut Screen) -> R) -> Result<R, String> {
    let log = file(name, "log")?;
    let mut all = screens().lock().unwrap();
    let screen = match all.entry(name.to_string()) {
        std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
        // First sight of a session that outlived a host restart: size from the sidecar, content
        // from replaying the log.
        std::collections::hash_map::Entry::Vacant(entry) => {
            let (cols, rows) = std::fs::read_to_string(file(name, "size")?)
                .ok()
                .and_then(|s| {
                    let mut parts = s.split_whitespace();
                    Some((parts.next()?.parse().ok()?, parts.next()?.parse().ok()?))
                })
                .unwrap_or((DEFAULT_COLS, DEFAULT_ROWS));
            entry.insert(Screen::new(rows, cols))
        }
    };
    screen.sync(&log)?;
    Ok(f(screen))
}

impl Screen {
    fn new(rows: u16, cols: u16) -> Self {
        Self { parser: vt100::Parser::new(rows, cols, SCROLLBACK_LINES), offset: 0, line_start: true }
    }

    /// Feed the parser whatever the log gained since the last call.
    fn sync(&mut self, log: &std::path::Path) -> Result<(), String> {
        let mut file = match std::fs::File::open(log) {
            Ok(file) => file,
            // `script` has not created it yet — an empty screen, not an error.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(format!("Failed to open {}: {e}", log.display())),
        };
        let len = file.metadata().map_err(|e| e.to_string())?.len();
        if len < self.offset {
            // The log was replaced: a new session under the same name.
            let (rows, cols) = self.parser.screen().size();
            *self = Self::new(rows, cols);
        }
        if self.offset == 0 && len > REPLAY_TAIL_BYTES {
            self.offset = len - REPLAY_TAIL_BYTES;
        }
        if len == self.offset {
            return Ok(());
        }
        file.seek(SeekFrom::Start(self.offset)).map_err(|e| e.to_string())?;
        let mut bytes = Vec::with_capacity((len - self.offset) as usize);
        file.take(len - self.offset).read_to_end(&mut bytes).map_err(|e| e.to_string())?;

        let (feed, consumed) = strip_banners(&bytes, self.line_start);
        self.parser.process(&feed);
        if consumed > 0 {
            self.line_start = bytes[consumed - 1] == b'\n';
        }
        self.offset += consumed as u64;
        Ok(())
    }

    fn capture(&mut self, history: usize) -> Capture {
        let (rows, cols) = self.parser.screen().size();
        // The parser clamps the offset to what it holds, so asking for everything measures it.
        self.parser.screen_mut().set_scrollback(usize::MAX);
        let available = self.parser.screen().scrollback();

        let mut content = String::new();
        // Scrollback is only reachable by moving the view, so walk it down a screenful at a time,
        // taking from each view the rows not yet emitted.
        let mut above = history.min(available);
        while above > 0 {
            self.parser.screen_mut().set_scrollback(above);
            let take = above.min(rows as usize) as u16;
            push_rows(&mut content, self.parser.screen(), 0..take, cols);
            above -= take as usize;
        }
        self.parser.screen_mut().set_scrollback(0);
        let screen = self.parser.screen();
        push_rows(&mut content, screen, 0..rows, cols);

        let (cursor_y, cursor_x) = screen.cursor_position();
        Capture {
            content,
            cursor_x,
            cursor_y,
            history_lines: available.min(SCROLLBACK_LINES) as u16,
        }
    }
}

/// Append rows as `capture-pane -e -J` would: SGR colour inline, one line per row, and a row that
/// wrapped joined to the next so a long line reads as one.
fn push_rows(out: &mut String, screen: &vt100::Screen, rows: std::ops::Range<u16>, cols: u16) {
    for row in rows {
        let wrapped = screen.row_wrapped(row);
        push_row(out, screen, row, cols, wrapped);
        if !wrapped {
            out.push('\n');
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Default)]
struct Attrs {
    fg: Option<vt100::Color>,
    bg: Option<vt100::Color>,
    bold: bool,
    italic: bool,
    underline: bool,
    inverse: bool,
}

impl Attrs {
    fn of(cell: &vt100::Cell) -> Self {
        let colour = |c: vt100::Color| (c != vt100::Color::Default).then_some(c);
        Self {
            fg: colour(cell.fgcolor()),
            bg: colour(cell.bgcolor()),
            bold: cell.bold(),
            italic: cell.italic(),
            underline: cell.underline(),
            inverse: cell.inverse(),
        }
    }

    /// A full SGR that resets first, so each change is self-contained and a consumer that starts
    /// reading mid-line cannot inherit a stale attribute.
    fn sgr(&self) -> String {
        let mut codes = vec!["0".to_string()];
        for (on, code) in [(self.bold, "1"), (self.italic, "3"), (self.underline, "4"), (self.inverse, "7")] {
            if on {
                codes.push(code.to_string());
            }
        }
        for (colour, base, bright, extended) in [(self.fg, 30u16, 90u16, 38u16), (self.bg, 40, 100, 48)] {
            match colour {
                Some(vt100::Color::Idx(i)) if i < 8 => codes.push((base + i as u16).to_string()),
                Some(vt100::Color::Idx(i)) if i < 16 => codes.push((bright + i as u16 - 8).to_string()),
                Some(vt100::Color::Idx(i)) => codes.push(format!("{extended};5;{i}")),
                Some(vt100::Color::Rgb(r, g, b)) => codes.push(format!("{extended};2;{r};{g};{b}")),
                _ => {}
            }
        }
        format!("\x1b[{}m", codes.join(";"))
    }
}

/// One row as text with inline SGR. Blank cells are real spaces — never cursor movement — because
/// the watchdogs read this as text and a skipped gap would glue two words together. Trailing
/// blanks are dropped unless the row continues onto the next.
fn push_row(out: &mut String, screen: &vt100::Screen, row: u16, cols: u16, keep_trailing: bool) {
    let plain = Attrs::default();
    let mut current = plain;
    let mut blanks = 0usize;
    for col in 0..cols {
        let Some(cell) = screen.cell(row, col) else {
            break;
        };
        if cell.is_wide_continuation() {
            continue;
        }
        let attrs = Attrs::of(cell);
        let text = cell.contents();
        if text.is_empty() && attrs == plain {
            blanks += 1;
            continue;
        }
        out.extend(std::iter::repeat(' ').take(blanks));
        blanks = 0;
        if attrs != current {
            // A run of plain blanks was just written under `current`; harmless, they have no ink.
            out.push_str(&attrs.sgr());
            current = attrs;
        }
        if text.is_empty() {
            out.push(' ');
        } else {
            out.push_str(text);
        }
    }
    if current != plain {
        out.push_str("\x1b[0m");
    }
    if keep_trailing {
        out.extend(std::iter::repeat(' ').take(blanks));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn screen_from(rows: u16, cols: u16, bytes: &[u8]) -> Screen {
        let mut screen = Screen::new(rows, cols);
        screen.parser.process(bytes);
        screen
    }

    #[test]
    fn key_names_become_the_bytes_a_terminal_sends() {
        let cases: &[(&str, bool, &[u8])] = &[
            ("Enter", false, b"\r"),
            ("Escape", false, b"\x1b"),
            ("BTab", false, b"\x1b[Z"),
            ("BSpace", false, b"\x7f"),
            ("Down", false, b"\x1b[B"),
            // Application cursor mode — what full-screen agent CLIs run in.
            ("Down", true, b"\x1bOB"),
            ("Home", true, b"\x1bOH"),
            ("C-c", false, b"\x03"),
            ("C-m", false, b"\r"),
            ("C-Left", true, b"\x1b[1;5D"),
            ("M-x", false, b"\x1bx"),
            ("M-Enter", false, b"\x1b\r"),
            ("F5", false, b"\x1b[15~"),
            ("2", false, b"2"),
        ];
        for (key, app_cursor, want) in cases {
            assert_eq!(key_bytes(key, *app_cursor).as_deref(), Some(*want), "{key} app_cursor={app_cursor}");
        }
        assert_eq!(key_bytes("NotAKey", false), None);
    }

    #[test]
    fn shell_quote_keeps_an_argument_whole() {
        let cases = [
            ("claude", "claude"),
            ("--permission-mode", "--permission-mode"),
            ("my model", "'my model'"),
            ("it's", "'it'\\''s'"),
            ("", "''"),
            ("$(rm -rf x)", "'$(rm -rf x)'"),
        ];
        for (input, want) in cases {
            assert_eq!(shell_quote(input), want);
        }
    }

    #[test]
    fn pane_ids_round_trip_and_tmux_ids_are_not_dtach() {
        assert_eq!(pane_name(&pane_id("johnnyone_abc")), Some("johnnyone_abc"));
        assert_eq!(pane_name("%17"), None);
    }

    #[test]
    fn names_that_would_escape_the_directory_are_refused() {
        for bad in ["", "../x", "a/b", "a b", "x.sock"] {
            assert!(file(bad, "sock").is_err(), "{bad:?}");
        }
        assert!(file("johnnyone_0b1c-2d", "sock").is_ok());
    }

    #[test]
    fn capture_is_plain_text_with_gaps_as_spaces() {
        // Cursor addressing leaves a gap between the words; it must come out as spaces.
        let mut screen = screen_from(3, 20, b"left\x1b[1;11Hright\r\nnext");
        let capture = screen.capture(0);
        assert_eq!(capture.content, "left      right\nnext\n\n");
        assert_eq!((capture.cursor_x, capture.cursor_y), (4, 1));
        assert_eq!(capture.history_lines, 0);
    }

    #[test]
    fn capture_carries_colour_and_resets_it_at_the_row_end() {
        let mut screen = screen_from(2, 20, b"a\x1b[1;31mred\x1b[0m");
        assert_eq!(screen.capture(0).content, "a\x1b[0;1;31mred\x1b[0m\n\n");
    }

    #[test]
    fn capture_joins_a_wrapped_line() {
        let mut screen = screen_from(3, 5, b"abcdefg\r\nx");
        assert_eq!(screen.capture(0).content, "abcdefg\nx\n");
    }

    #[test]
    fn capture_includes_only_the_history_asked_for() {
        let mut screen = screen_from(2, 10, b"1\r\n2\r\n3\r\n4\r\n5");
        // Rows 4 and 5 are on screen; 1-3 scrolled off.
        assert_eq!(screen.capture(0).content, "4\n5\n");
        assert_eq!(screen.capture(1).content, "3\n4\n5\n");
        let all = screen.capture(50);
        assert_eq!(all.content, "1\n2\n3\n4\n5\n");
        assert_eq!(all.history_lines, 3);
    }

    #[test]
    fn modes_the_input_path_depends_on_are_tracked() {
        let screen = screen_from(2, 10, b"\x1b[?1h\x1b[?2004h");
        assert!(screen.parser.screen().application_cursor());
        assert!(screen.parser.screen().bracketed_paste());
    }

    #[test]
    fn sync_skips_the_script_banner_and_resumes_from_its_offset() {
        let dir = std::env::temp_dir().join(format!("j1-dtach-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("s.log");
        std::fs::write(&log, b"Script started on 2026-12-07 [COMMAND=\"x\"]\nhello").unwrap();

        let mut screen = Screen::new(2, 20);
        screen.sync(&log).unwrap();
        assert_eq!(screen.capture(0).content, "hello\n\n");

        // Only the appended bytes are fed on the next sync — a re-feed would print "hello" twice.
        let mut file = std::fs::OpenOptions::new().append(true).open(&log).unwrap();
        file.write_all(b" world").unwrap();
        screen.sync(&log).unwrap();
        assert_eq!(screen.capture(0).content, "hello world\n\n");

        // A shorter log is a new session under the same name: start over.
        std::fs::write(&log, b"new").unwrap();
        screen.sync(&log).unwrap();
        assert_eq!(screen.capture(0).content, "new\n\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn dtach_available() -> bool {
        std::process::Command::new("dtach")
            .arg("--help")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok()
    }

    /// Poll the screen until it shows `needle`; panics with the screen if it never does.
    async fn wait_for(name: &str, needle: &str) {
        let mut last = String::new();
        for _ in 0..200 {
            if let Ok(capture) = capture(name, 0) {
                if capture.content.contains(needle) {
                    return;
                }
                last = capture.content;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("screen never showed {needle:?}; last screen:\n{last}");
    }

    /// The whole stack against a real dtach: output reaches the log with no client attached, input
    /// arrives byte-exact, a resize reaches the program, and kill leaves nothing running.
    #[tokio::test]
    async fn a_real_session_takes_raw_input_resizes_and_is_killed() {
        if !dtach_available() {
            eprintln!("dtach not installed; skipping");
            return;
        }
        let name = format!("j1test_{}", uuid::Uuid::new_v4());
        let cwd = std::env::temp_dir();
        // Echoes each line back with the terminal size it sees at that moment.
        let program = r#"stty -echo; echo ready; while IFS= read -r l; do echo "got:$l:$(stty size)"; done"#;
        create(&name, &cwd.to_string_lossy(), "sh", &["-c".to_string(), program.to_string()], 80, 24)
            .await
            .unwrap();
        wait_for(&name, "ready").await;
        assert!(live_names().contains(&name));

        send_bytes(&name, b"it's a $HOME \\ test\r").unwrap();
        wait_for(&name, "got:it's a $HOME \\ test:24 80").await;

        resize(&name, 100, 30).unwrap();
        assert_eq!(size(&name).unwrap(), (100, 30));
        send_keys(&name, &["x".to_string(), "Enter".to_string()]).unwrap();
        wait_for(&name, "got:x:30 100").await;

        // Longer than one 8-byte packet many times over: nothing dropped or reordered.
        let long = "abcdefghij".repeat(20);
        send_bytes(&name, format!("{long}\r").as_bytes()).unwrap();
        wait_for(&name, &format!("got:{}", &long[..60])).await;

        assert!(kill(&name).await.unwrap(), "a live session was ended");
        assert!(!alive(&name));
        assert!(!live_names().contains(&name));
        assert!(capture(&name, 0).is_err(), "a dead session is an error, as a dead tmux pane is");
        assert!(!kill(&name).await.unwrap(), "killing again is a no-op");
        let _ = std::fs::remove_file(log_path(&name).unwrap());
    }

    #[test]
    fn every_script_banner_is_dropped_not_only_the_first() {
        let log = b"Script started on A [COMMAND=\"x\"]\none\r\n\nScript done on A [COMMAND_EXIT_CODE=\"0\"]\nScript started on B [COMMAND=\"y\"]\ntwo";
        let (feed, used) = strip_banners(log, true);
        assert_eq!(used, log.len());
        let text = String::from_utf8(feed).unwrap();
        assert!(!text.contains("Script started"), "{text:?}");
        assert!(text.contains("one") && text.ends_with("two"));
        // Mid-line text that merely contains the words is the agent's, and stays.
        let (feed, _) = strip_banners(b"echo Script started on x\n", true);
        assert_eq!(feed, b"echo Script started on x\n");
        let (feed, _) = strip_banners(b"Script started on x\n", false);
        assert_eq!(feed, b"Script started on x\n");
    }

    #[test]
    fn a_banner_still_being_written_waits_for_its_line() {
        let (feed, used) = strip_banners(b"one\nScript sta", true);
        assert_eq!((feed.as_slice(), used), (&b"one\n"[..], 4));
        let (feed, used) = strip_banners(b"one\nScript started on 2026", true);
        assert_eq!((feed.as_slice(), used), (&b"one\n"[..], 4));
    }

    #[tokio::test]
    async fn a_held_session_outlives_its_program_and_an_appended_run_keeps_history() {
        if !dtach_available() {
            eprintln!("dtach not installed; skipping");
            return;
        }
        let name = format!("j1test_{}", uuid::Uuid::new_v4());
        let cwd = std::env::temp_dir().to_string_lossy().to_string();
        let held = CreateOptions { append: true, hold: true };
        create_with(&name, &cwd, "sh", &["-c".into(), "echo first-run".into()], 80, 24, held).await.unwrap();
        wait_for(&name, "first-run").await;
        for _ in 0..100 {
            if finished(&name) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(finished(&name), "the program exited");
        assert!(alive(&name), "but the session is kept, so its screen stays readable");

        // A second run under the same name: the first run's output is still on screen.
        kill(&name).await.unwrap();
        create_with(&name, &cwd, "sh", &["-c".into(), "echo second-run; sleep 30".into()], 80, 24, held).await.unwrap();
        wait_for(&name, "second-run").await;
        assert!(!finished(&name), "the second run is still going");
        let screen = capture(&name, 100).unwrap().content;
        assert!(screen.contains("first-run"), "history lost: {screen:?}");
        assert!(!screen.contains("Script started"), "{screen:?}");

        assert!(kill(&name).await.unwrap());
        assert!(!alive(&name) && !finished(&name));
        let _ = std::fs::remove_file(log_path(&name).unwrap());
    }
}

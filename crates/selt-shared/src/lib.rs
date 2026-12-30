//! Shared contracts, validation, preferences, and crash-durability helpers
//! for Selt. Pure Rust with zero UI framework dependencies.

pub mod bg_jobs;
pub mod commands;
pub mod crash_log;
pub mod desktop_use;
pub mod durable_write;
pub mod external_tools;
pub mod frame_shm;
pub mod fsync;
pub mod github_ref;
pub mod memory;
pub mod permissions;
pub mod plan_task;
pub mod preferences;
pub mod project_claims;
pub mod project_keys;
pub mod review_hunk;
pub mod session_inbox;
pub mod session_meta;
pub mod subagent_approval;
pub mod subagent_inspector;
pub mod subagent_wire;
pub mod tty;
pub mod usage;
pub mod web_preview;

/// Writes `text` (optionally followed by `\n`) to `writer` and flushes, returning
/// `Ok(true)` on success, `Ok(false)` when the downstream pipe has closed
/// (`ErrorKind::BrokenPipe`), or `Err` on any other I/O error. Used by CLI entrypoints
/// so piping into `head`/`grep` never panics with `Broken pipe (os error 32)`.
pub fn write_cli_output(
    writer: &mut impl std::io::Write,
    text: &str,
    newline: bool,
) -> std::io::Result<bool> {
    let mut res = writer.write_all(text.as_bytes());
    if res.is_ok() && newline {
        res = writer.write_all(b"\n");
    }
    if res.is_ok() {
        res = writer.flush();
    }
    match res {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::BrokenPipe => Ok(false),
        Err(err) => Err(err),
    }
}

/// Writes `text` to stdout without panicking on `BrokenPipe` (closed downstream pipe).
/// Returns `Ok(true)` on success, `Ok(false)` on `BrokenPipe`, or `Err` on other I/O errors.
pub fn print_stdout_safe(text: &str) -> std::io::Result<bool> {
    let mut out = std::io::stdout().lock();
    write_cli_output(&mut out, text, false)
}

/// Writes `text` + `\n` to stdout without panicking on `BrokenPipe` (closed downstream pipe).
/// Returns `Ok(true)` on success, `Ok(false)` on `BrokenPipe`, or `Err` on other I/O errors.
pub fn println_stdout_safe(text: &str) -> std::io::Result<bool> {
    let mut out = std::io::stdout().lock();
    write_cli_output(&mut out, text, true)
}

/// Writes `text` + `\n` to stderr without panicking on `BrokenPipe`.
pub fn println_stderr_safe(text: &str) {
    let mut err = std::io::stderr().lock();
    let _ = write_cli_output(&mut err, text, true);
}

/// Canonical `~` / `~/` expansion against a non-empty `HOME` environment variable.
pub fn expand_tilde_path(raw: &str) -> std::path::PathBuf {
    if raw == "~"
        && let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty())
    {
        return std::path::PathBuf::from(home);
    }
    if let Some(rest) = raw.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty())
    {
        let rest = rest.trim_start_matches('/');
        let home_pb = std::path::PathBuf::from(home);
        return if rest.is_empty() {
            home_pb
        } else {
            home_pb.join(rest)
        };
    }
    std::path::PathBuf::from(raw)
}

/// Canonical UTF-8 byte-budget truncation that never splits a multi-byte character.
pub fn truncate_utf8(s: &str, max_bytes: usize) -> String {
    if max_bytes == 0 || s.is_empty() {
        return String::new();
    }
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

/// Returns a byte offset `<= limit.min(bytes.len())` that does not split a valid UTF-8
/// multi-byte sequence, while bounding continuation-byte backtracking to at most 3 bytes
/// so non-UTF-8 binary/Latin-1 runs (`0x80..=0xBF`) never rewind to `0` and stall pagination.
pub fn utf8_truncation_boundary(bytes: &[u8], limit: usize) -> usize {
    let cap = limit.min(bytes.len());
    if cap == 0 || cap == bytes.len() {
        return cap;
    }
    let mut cut = cap;
    let min_cut = cap.saturating_sub(3);
    while cut > min_cut && (bytes[cut] & 0b1100_0000) == 0b1000_0000 {
        cut -= 1;
    }
    if (bytes[cut] & 0b1100_0000) == 0b1000_0000 {
        // Long run of invalid continuation bytes: keep `cap` for guaranteed forward progress.
        cap
    } else {
        cut
    }
}

/// Canonical wall-clock epoch timestamp in seconds.
pub fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Canonical wall-clock epoch timestamp in milliseconds.
pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Canonical file/directory freshness stamp `(mtime, len, Unix dev+ino)` for all Selt caches.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FileStamp {
    pub mtime_secs: u64,
    pub mtime_nanos: u32,
    pub len: u64,
    #[cfg(unix)]
    pub dev: u64,
    #[cfg(unix)]
    pub ino: u64,
}

impl FileStamp {
    /// Sentinel stamp guaranteed not to match real files, forcing a retry on the next refresh.
    pub const INVALID: Self = Self {
        mtime_secs: u64::MAX,
        mtime_nanos: u32::MAX,
        len: u64::MAX,
        #[cfg(unix)]
        dev: u64::MAX,
        #[cfg(unix)]
        ino: u64::MAX,
    };

    /// Build a freshness stamp from already-fetched filesystem metadata (zero extra syscalls).
    pub fn from_meta(meta: &std::fs::Metadata) -> Self {
        let dur = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .unwrap_or_default();
        Self {
            mtime_secs: dur.as_secs(),
            mtime_nanos: dur.subsec_nanos(),
            len: meta.len(),
            #[cfg(unix)]
            dev: {
                use std::os::unix::fs::MetadataExt as _;
                meta.dev()
            },
            #[cfg(unix)]
            ino: {
                use std::os::unix::fs::MetadataExt as _;
                meta.ino()
            },
        }
    }

    /// Fetch freshness stamp for a regular file (following symlinks via `fs::metadata`).
    pub fn for_file(path: &std::path::Path) -> Option<Self> {
        let meta = std::fs::metadata(path).ok()?;
        meta.is_file().then(|| Self::from_meta(&meta))
    }

    /// Fetch freshness stamp for a directory (following symlinks via `fs::metadata`).
    pub fn for_dir(path: &std::path::Path) -> Option<Self> {
        let meta = std::fs::metadata(path).ok()?;
        meta.is_dir().then(|| Self::from_meta(&meta))
    }

    /// Returns `true` if the stamp comes from a coarse-granularity (1s, `mtime_nanos == 0`)
    /// filesystem within 2 seconds of `now_secs`, where same-length overwrites could share a stamp.
    #[inline]
    pub fn is_coarse_recent(self, now_secs: u64) -> bool {
        self.mtime_nanos == 0 && now_secs.saturating_sub(self.mtime_secs) <= 2
    }

    /// Convert modification time to epoch milliseconds.
    #[inline]
    pub fn mtime_ms(self) -> u64 {
        self.mtime_secs
            .saturating_mul(1_000)
            .saturating_add((self.mtime_nanos / 1_000_000) as u64)
    }
}

/// Advance past a Rust `regex` character class starting at `bytes[open_idx] == b'['`,
/// properly handling escapes (`\]`), leading `]` / `^]`, POSIX classes (`[:digit:]`),
/// and nested set classes (`[[a-z]...]`, `[a-z--[e]]`). Returns the byte index immediately
/// after the matching `]` (or `bytes.len()` if unclosed).
pub fn skip_regex_char_class(bytes: &[u8], open_idx: usize) -> usize {
    if bytes.get(open_idx) != Some(&b'[') {
        return open_idx;
    }
    let mut j = open_idx + 1;
    let mut depth = 1usize;
    let mut prev_was_range_start = false;
    let mut after_range_hyphen = false;
    if bytes.get(j) == Some(&b'^') {
        j += 1;
    }
    if bytes.get(j) == Some(&b']') {
        // Leading `]` in `[...]` / `[^...]` is pushed directly and cannot start a range.
        j += 1;
    }
    while j < bytes.len() && depth > 0 {
        match bytes[j] {
            b'\\' => {
                let esc = bytes.get(j + 1).copied().unwrap_or(0);
                let next_j = if matches!(esc, b'p' | b'P') {
                    if bytes.get(j + 2) == Some(&b'{') {
                        bytes[j + 3..]
                            .iter()
                            .position(|&c| c == b'}')
                            .map_or(bytes.len(), |off| j + 3 + off + 1)
                    } else {
                        (j + 3).min(bytes.len())
                    }
                } else if matches!(esc, b'N' | b'o') && bytes.get(j + 2) == Some(&b'{') {
                    bytes[j + 3..]
                        .iter()
                        .position(|&c| c == b'}')
                        .map_or(bytes.len(), |off| j + 3 + off + 1)
                } else if matches!(esc, b'x' | b'u' | b'U') {
                    if bytes.get(j + 2) == Some(&b'{') {
                        bytes[j + 3..]
                            .iter()
                            .position(|&c| c == b'}')
                            .map_or(bytes.len(), |off| j + 3 + off + 1)
                    } else {
                        let digits = match esc {
                            b'x' => 2,
                            b'u' => 4,
                            _ => 8,
                        };
                        (j + 2 + digits).min(bytes.len())
                    }
                } else {
                    (j + 2).min(bytes.len())
                };
                let is_class_escape =
                    matches!(esc, b'd' | b'D' | b'w' | b'W' | b's' | b'S' | b'p' | b'P');
                prev_was_range_start = !after_range_hyphen && !is_class_escape;
                after_range_hyphen = false;
                j = next_j;
            }
            b'-' if !after_range_hyphen => {
                if bytes.get(j + 1) == Some(&b'-') {
                    // `--` set difference operator inside class.
                    j += 2;
                    prev_was_range_start = false;
                    after_range_hyphen = false;
                } else if prev_was_range_start && bytes.get(j + 1) != Some(&b']') {
                    // Range hyphen `a-b` where next item (including `[` as in `[A-[]`) is endpoint.
                    after_range_hyphen = true;
                    prev_was_range_start = false;
                    j += 1;
                } else {
                    // Literal `-` (leading or after a completed range).
                    prev_was_range_start = true;
                    after_range_hyphen = false;
                    j += 1;
                }
            }
            b'&' if !after_range_hyphen && bytes.get(j + 1) == Some(&b'&') => {
                j += 2;
                prev_was_range_start = false;
            }
            b'~' if !after_range_hyphen && bytes.get(j + 1) == Some(&b'~') => {
                j += 2;
                prev_was_range_start = false;
            }
            b'[' => {
                if after_range_hyphen {
                    // Unescaped `[` as character-range endpoint (e.g. `[A-[]`), NOT a nested class.
                    after_range_hyphen = false;
                    prev_was_range_start = false;
                    j += 1;
                } else {
                    // Both valid POSIX classes (`[:digit:]`, `[:^alpha:]`) and non-POSIX nested
                    // set classes (`[[a-z]...]`, `[[:a]]`, `[a-z--[e]]`) balance `[` / `]` via `depth`.
                    depth += 1;
                    j += 1;
                    prev_was_range_start = false;
                    if bytes.get(j) == Some(&b'^') {
                        j += 1;
                    }
                    if bytes.get(j) == Some(&b']') {
                        j += 1;
                    }
                }
            }
            b']' => {
                depth -= 1;
                j += 1;
                prev_was_range_start = false;
                after_range_hyphen = false;
            }
            _ => {
                // Consume a complete UTF-8 scalar as one atom so continuation bytes of a
                // multi-byte range endpoint (e.g. `[a-é-[b]]`) never re-arm `prev_was_range_start`.
                j += 1;
                while j < bytes.len() && (bytes[j] & 0b1100_0000) == 0b1000_0000 {
                    j += 1;
                }
                prev_was_range_start = !after_range_hyphen;
                after_range_hyphen = false;
            }
        }
    }
    j
}

/// Returns `true` if `pattern` contains an inline regex flag group `(?...)` setting `flag`
/// (or negating it when `want_negated` is true), ignoring escapes and (possibly nested) `[...]`.
pub fn regex_has_inline_flag(pattern: &str, flag: u8, want_negated: bool) -> bool {
    let bytes = pattern.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => {
                i = (i + 2).min(bytes.len());
                continue;
            }
            b'[' => {
                i = skip_regex_char_class(bytes, i);
                continue;
            }
            b'(' if bytes.get(i + 1) == Some(&b'?') => {
                let mut j = i + 2;
                let mut negated = false;
                let mut valid_flags = true;
                let mut saw_flag = false;
                while j < bytes.len() && !matches!(bytes[j], b':' | b')') {
                    match bytes[j] {
                        b'-' => negated = true,
                        b'i' | b'm' | b's' | b'U' | b'u' | b'x' | b'R' => {
                            if bytes[j] == flag && negated == want_negated {
                                saw_flag = true;
                            }
                        }
                        _ => {
                            valid_flags = false;
                            break;
                        }
                    }
                    j += 1;
                }
                if valid_flags && saw_flag && matches!(bytes.get(j), Some(b':' | b')')) {
                    return true;
                }
            }
            _ => {}
        }
        i += 1;
    }
    false
}

/// Returns `true` if `pattern` uses `\A`, `\z`, or inline `(?-m)` / `(?i-m)` that disable
/// multiline mode, requiring line-by-line scanning instead of whole-buffer multiline regex matching.
pub fn regex_disables_multiline(pattern: &str) -> bool {
    pattern.contains("\\A") || pattern.contains("\\z") || regex_has_inline_flag(pattern, b'm', true)
}

/// Overwrites every byte in `bytes` with zero using volatile writes and a
/// compiler fence so the compiler cannot optimize away secret scrubbing.
pub fn zeroize_bytes(bytes: &mut [u8]) {
    for byte in bytes.iter_mut() {
        // SAFETY: `byte` is a valid, aligned, exclusively borrowed `&mut u8`.
        unsafe {
            core::ptr::write_volatile(byte, 0);
        }
    }
    core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
}

/// Sends `SIGTERM` (or `SIGKILL` when `force` is true) to the Unix process group `-pid`.
///
/// Rejects `pid <= 1` and values outside `pid_t` range so callers can never
/// accidentally signal their own process group (`0`) or all user processes (`-1`).
#[cfg(unix)]
pub fn kill_process_group(pid: u32, force: bool) -> std::io::Result<()> {
    let pid_t = libc::pid_t::try_from(pid).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "process group id out of range",
        )
    })?;
    if pid_t <= 1 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "refusing to signal process group <= 1",
        ));
    }
    let sig = if force { libc::SIGKILL } else { libc::SIGTERM };
    // SAFETY: `pid_t > 1`, so `-pid_t < -1` addresses only process group `pid_t`.
    let rc = unsafe { libc::kill(-pid_t, sig) };
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(not(unix))]
pub fn kill_process_group(_pid: u32, _force: bool) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "process groups are not supported on this platform",
    ))
}

/// Returns `true` if a process with `pid` currently exists on this host.
pub fn is_pid_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        let Ok(p) = libc::pid_t::try_from(pid) else {
            return false;
        };
        if p <= 0 {
            return false;
        }
        // SAFETY: `libc::kill(p, 0)` checks process existence without sending a signal.
        let rc = unsafe { libc::kill(p, 0) };
        if rc == 0 {
            return true;
        }
        std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        true
    }
}

/// Returns `true` if any process currently belongs to Unix process group `pgid`.
pub fn is_process_group_alive(pgid: u32) -> bool {
    #[cfg(unix)]
    {
        let Ok(p) = libc::pid_t::try_from(pgid) else {
            return false;
        };
        if p <= 1 {
            return false;
        }
        // SAFETY: `p > 1`, so `-p < -1` probes process group `p` without sending a signal.
        let rc = unsafe { libc::kill(-p, 0) };
        if rc == 0 {
            return true;
        }
        std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
    #[cfg(not(unix))]
    {
        let _ = pgid;
        false
    }
}

/// Non-reaping Unix exit probe (`waitid(P_PID, ..., WEXITED | WNOHANG | WNOWAIT)`).
///
/// Returns `true` when direct child `pid` has exited (or is already reaped / `ECHILD`),
/// while keeping the zombie unreaped so the OS cannot recycle `pid` before group signals finish.
pub fn child_exited_unreaped(pid: u32) -> bool {
    #[cfg(unix)]
    {
        if pid == 0 {
            return true;
        }
        let id = libc::id_t::from(pid);
        // SAFETY: `siginfo_t` is POD; POSIX `waitid` requires zeroing so `si_pid == 0` when running.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: Peeks exit status of direct child `pid` without reaping it.
        let rc = unsafe {
            libc::waitid(
                libc::P_PID,
                id,
                &mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        };
        if rc == 0 {
            #[cfg(any(target_os = "linux", target_os = "android"))]
            // SAFETY: `si_pid()` reads the populated `siginfo_t` union field after `waitid == 0`.
            let si_pid = unsafe { info.si_pid() };
            #[cfg(not(any(target_os = "linux", target_os = "android")))]
            let si_pid = info.si_pid;
            si_pid != 0
        } else {
            std::io::Error::last_os_error().raw_os_error() == Some(libc::ECHILD)
        }
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        false
    }
}

/// Compares two byte slices in constant time with respect to their contents.
///
/// Returns `false` immediately when lengths differ.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Rejects any symlink component (ancestor directory or final path) under `root`.
///
/// Stops at the first `NotFound` component so callers can validate creation targets.
pub fn reject_symlinks_under_root(
    root: &std::path::Path,
    validated_rel: &std::path::Path,
) -> Result<(), String> {
    let mut cur = root.to_path_buf();
    for comp in validated_rel.components() {
        cur.push(comp);
        match std::fs::symlink_metadata(&cur) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(format!(
                    "Refusing to traverse or overwrite symlink: {}",
                    cur.display()
                ));
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
            Err(e) => return Err(e.to_string()),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zeroize_bytes_clears_buffer() {
        let mut secret = *b"super-secret-token";
        zeroize_bytes(&mut secret);
        assert!(secret.iter().all(|&b| b == 0));
    }

    #[test]
    fn kill_process_group_rejects_dangerous_pids() {
        assert_eq!(
            kill_process_group(0, false).unwrap_err().kind(),
            std::io::ErrorKind::InvalidInput
        );
        assert_eq!(
            kill_process_group(1, true).unwrap_err().kind(),
            std::io::ErrorKind::InvalidInput
        );
        assert_eq!(
            kill_process_group(u32::MAX, false).unwrap_err().kind(),
            std::io::ErrorKind::InvalidInput
        );
    }

    #[test]
    fn now_ms_is_nonzero_and_truncate_utf8_respects_boundaries() {
        assert!(now_ms() > 0);
        assert_eq!(truncate_utf8("áéíóú", 3), "á");
        assert_eq!(truncate_utf8("abc", 0), "");
        assert_eq!(truncate_utf8("abc", 10), "abc");
    }

    #[test]
    fn is_pid_alive_checks_current_and_invalid_pids() {
        assert!(is_pid_alive(std::process::id()));
        assert!(!is_pid_alive(0));
        assert!(!is_pid_alive(u32::MAX));
    }

    #[test]
    fn constant_time_eq_compares_bytes_and_lengths() {
        assert!(constant_time_eq(b"secret", b"secret"));
        assert!(!constant_time_eq(b"secret", b"secreT"));
        assert!(!constant_time_eq(b"secret", b"short"));
    }

    #[cfg(unix)]
    #[test]
    fn reject_symlinks_under_root_blocks_symlink_and_allows_missing_leaf() {
        let base =
            std::env::temp_dir().join(format!("selt-shared-symlink-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let target = base.join("target");
        std::fs::write(&target, b"ok").unwrap();
        let link = base.join("link");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        assert!(reject_symlinks_under_root(&base, std::path::Path::new("target")).is_ok());
        assert!(reject_symlinks_under_root(&base, std::path::Path::new("missing/file.rs")).is_ok());
        assert!(reject_symlinks_under_root(&base, std::path::Path::new("link")).is_err());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn expand_tilde_path_handles_tilde_and_redundant_slashes() {
        assert_eq!(
            expand_tilde_path("/abs/path"),
            std::path::PathBuf::from("/abs/path")
        );
        assert_eq!(
            expand_tilde_path("rel/path"),
            std::path::PathBuf::from("rel/path")
        );
        assert_eq!(
            expand_tilde_path("~other/file"),
            std::path::PathBuf::from("~other/file")
        );
        if let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty()) {
            let home_pb = std::path::PathBuf::from(home);
            assert_eq!(expand_tilde_path("~"), home_pb);
            assert_eq!(expand_tilde_path("~/"), home_pb);
            assert_eq!(
                expand_tilde_path("~/notes/a.md"),
                home_pb.join("notes/a.md")
            );
            assert_eq!(
                expand_tilde_path("~//etc/passwd"),
                home_pb.join("etc/passwd")
            );
        }
    }

    #[test]
    fn write_cli_output_handles_normal_writes_broken_pipe_and_other_errors() {
        struct FailingWriter(std::io::ErrorKind);
        impl std::io::Write for FailingWriter {
            fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
                Err(std::io::Error::new(self.0, "simulated"))
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        struct FlushBrokenPipeWriter(Vec<u8>);
        impl std::io::Write for FlushBrokenPipeWriter {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "closed on flush",
                ))
            }
        }

        let mut buf = Vec::new();
        assert!(write_cli_output(&mut buf, "hello", true).unwrap());
        assert_eq!(buf, b"hello\n");

        buf.clear();
        assert!(write_cli_output(&mut buf, "", true).unwrap());
        assert_eq!(buf, b"\n");

        buf.clear();
        assert!(write_cli_output(&mut buf, "raw", false).unwrap());
        assert_eq!(buf, b"raw");

        let mut broken = FailingWriter(std::io::ErrorKind::BrokenPipe);
        assert!(!write_cli_output(&mut broken, "ignored", true).unwrap());

        let mut broken_flush = FlushBrokenPipeWriter(Vec::new());
        assert!(!write_cli_output(&mut broken_flush, "buffered", true).unwrap());
        assert_eq!(broken_flush.0, b"buffered\n");

        let mut denied = FailingWriter(std::io::ErrorKind::PermissionDenied);
        let err = write_cli_output(&mut denied, "fail", true).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
    }
}

//! A size-capped log file for the output of a game started by `bevy-agent run`.
//!
//! The game's stdout and stderr go through a pipe to a small pump process
//! (`bevy-agent log-pump`, see [`pump`]) which writes them to the file through
//! [`CappedLog`]. Two things keep the file small:
//!
//! - A line repeated back to back is written once, followed by a
//!   `last line repeated N more times` marker. Timestamps and colour codes are
//!   ignored when comparing, so a log line flooding from a callback collapses.
//! - When the file would grow past its limit, the middle is cut out: the start of
//!   the run and the newest output stay, with a marker line between them saying
//!   how much was dropped. The file never exceeds the limit.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;

/// Default limit for one game's log.
pub const DEFAULT_MAX: u64 = 32 * 1024 * 1024;
/// Limits below this are raised to it, so the markers always fit.
pub const MIN_MAX: u64 = 4096;
/// Environment variable that sets the limit for `bevy-agent run`.
pub const MAX_ENV: &str = "BEVY_AGENT_LOG_MAX";

/// Most of the start of the run that is kept once the middle is cut.
const HEAD_MAX: u64 = 1024 * 1024;
/// A line longer than this is written through in pieces and never compared.
const LINE_MAX: usize = 64 * 1024;
const COPY_CHUNK: usize = 64 * 1024;

/// Parse a size such as `32M`, `500k`, `1G`, `64MiB` or a plain byte count.
/// Units are binary (1M = 1024 * 1024 bytes).
pub fn parse_size(s: &str) -> Result<u64, String> {
    let t = s.trim().to_ascii_lowercase();
    let t = t.trim_end_matches("ib").trim_end_matches('b');
    let (digits, unit) = match t.find(|c: char| !c.is_ascii_digit() && c != '.') {
        Some(i) => t.split_at(i),
        None => (t, ""),
    };
    let scale: u64 = match unit.trim() {
        "" => 1,
        "k" => 1 << 10,
        "m" => 1 << 20,
        "g" => 1 << 30,
        _ => return Err(format!("unknown size `{s}`; write e.g. 32M, 500K or 1G")),
    };
    let n: f64 = digits
        .parse()
        .map_err(|_| format!("unknown size `{s}`; write e.g. 32M, 500K or 1G"))?;
    let bytes = (n * scale as f64) as u64;
    if bytes < MIN_MAX {
        return Err(format!(
            "`{s}` is too small; the minimum is {MIN_MAX} bytes"
        ));
    }
    Ok(bytes)
}

/// `32 MiB`, `1.5 KiB`, `12 bytes`.
pub fn format_size(bytes: u64) -> String {
    let units = [("GiB", 1u64 << 30), ("MiB", 1 << 20), ("KiB", 1 << 10)];
    for (name, scale) in units {
        if bytes >= scale {
            let n = bytes as f64 / scale as f64;
            return if n.fract() < 0.05 {
                format!("{n:.0} {name}")
            } else {
                format!("{n:.1} {name}")
            };
        }
    }
    format!("{bytes} bytes")
}

/// What two lines are compared by: the text without colour codes and without a
/// leading timestamp. `None` for lines too long to be worth comparing.
fn line_key(line: &[u8]) -> Option<Vec<u8>> {
    if line.len() > LINE_MAX {
        return None;
    }
    let mut key = Vec::with_capacity(line.len());
    let mut bytes = line.iter().copied().peekable();
    while let Some(b) = bytes.next() {
        if b == 0x1b && bytes.peek() == Some(&b'[') {
            // CSI sequence: parameters, then one final byte in @..~
            bytes.next();
            for c in bytes.by_ref() {
                if (0x40..=0x7e).contains(&c) {
                    break;
                }
            }
        } else {
            key.push(b);
        }
    }
    let start = key
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .unwrap_or(key.len());
    let token_end = key[start..]
        .iter()
        .position(|b| b.is_ascii_whitespace())
        .map_or(key.len(), |i| start + i);
    let token = &key[start..token_end];
    let is_timestamp = token.first().is_some_and(|b| b.is_ascii_digit())
        && token.contains(&b':')
        && token
            .iter()
            .all(|b| b.is_ascii_digit() || b"-:.TZ+".contains(b));
    if is_timestamp {
        key.drain(..token_end);
    }
    Some(key)
}

/// Writes a stream to a file that never grows past `max` bytes. See the module docs.
pub struct CappedLog {
    file: File,
    max: u64,
    size: u64,
    /// Where the kept start of the run ends, once the middle has been cut.
    head_end: Option<u64>,
    /// Length of the dropped-output marker that follows the head.
    marker_len: u64,
    dropped_bytes: u64,
    dropped_lines: u64,
    /// The unfinished last line, held back until its newline arrives.
    partial: Vec<u8>,
    /// The start of the current line has already been written.
    mid_line: bool,
    last_key: Option<Vec<u8>>,
    /// How many times the last written line came again, and its latest copy.
    repeats: u64,
    last_repeat: Vec<u8>,
}

impl CappedLog {
    /// Create (or empty) `path` and cap it at `max` bytes.
    pub fn create(path: &Path, max: u64) -> io::Result<Self> {
        let file = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(path)?;
        Ok(Self {
            file,
            max: max.max(MIN_MAX),
            size: 0,
            head_end: None,
            marker_len: 0,
            dropped_bytes: 0,
            dropped_lines: 0,
            partial: Vec::new(),
            mid_line: false,
            last_key: None,
            repeats: 0,
            last_repeat: Vec::new(),
        })
    }

    /// Bytes currently in the file.
    pub fn size(&self) -> u64 {
        self.size
    }

    /// Whether repeated lines are being counted but not yet reported in the file.
    pub fn has_repeats(&self) -> bool {
        self.repeats > 0
    }

    /// Whether anything received is not in the file yet (a repeat count or an unfinished line).
    pub fn has_pending(&self) -> bool {
        self.repeats > 0 || !self.partial.is_empty()
    }

    /// Add output. Complete lines reach the file before this returns, except
    /// repeats of the previous line, which are counted until [`Self::flush_repeats`].
    pub fn push(&mut self, mut data: &[u8]) -> io::Result<()> {
        while let Some(i) = data.iter().position(|&b| b == b'\n') {
            let (piece, rest) = data.split_at(i + 1);
            data = rest;
            if self.mid_line {
                self.mid_line = false;
                self.write(piece)?;
            } else if self.partial.is_empty() {
                self.line(piece)?;
            } else {
                let mut line = std::mem::take(&mut self.partial);
                line.extend_from_slice(piece);
                self.line(&line)?;
            }
        }
        if self.mid_line {
            return self.write(data);
        }
        self.partial.extend_from_slice(data);
        if self.partial.len() > LINE_MAX {
            self.flush()?;
        }
        Ok(())
    }

    fn line(&mut self, line: &[u8]) -> io::Result<()> {
        let key = line_key(line);
        if key.is_some() && key == self.last_key {
            self.repeats += 1;
            self.last_repeat.clear();
            self.last_repeat.extend_from_slice(line);
            return Ok(());
        }
        self.flush_repeats()?;
        self.last_key = key;
        self.write(line)
    }

    /// Report the repeats counted so far. Later copies of the same line are counted anew.
    pub fn flush_repeats(&mut self) -> io::Result<()> {
        let repeats = std::mem::take(&mut self.repeats);
        match repeats {
            0 => Ok(()),
            // A marker would be longer than the line; write the line itself.
            1 => {
                let line = std::mem::take(&mut self.last_repeat);
                let result = self.write(&line);
                self.last_repeat = line;
                result
            }
            n => self.write(
                format!("--- bevy-agent: last line repeated {n} more times ---\n").as_bytes(),
            ),
        }
    }

    /// Write everything held back: the repeat count and an unfinished line.
    /// Call when the stream goes quiet and when it ends.
    pub fn flush(&mut self) -> io::Result<()> {
        self.flush_repeats()?;
        if !self.partial.is_empty() {
            let partial = std::mem::take(&mut self.partial);
            self.mid_line = true;
            self.last_key = None;
            self.write(&partial)?;
        }
        Ok(())
    }

    /// Append to the file, cutting out the middle first whenever it would pass the limit.
    fn write(&mut self, mut data: &[u8]) -> io::Result<()> {
        while !data.is_empty() {
            if self.size + data.len() as u64 > self.max {
                self.compact()?;
            }
            let room = (self.max - self.size).min(data.len() as u64) as usize;
            self.file.write_all(&data[..room])?;
            self.size += room as u64;
            data = &data[room..];
        }
        Ok(())
    }

    /// Shrink the file to about half the limit: keep the head, replace what follows
    /// with a marker, and move the newest output up behind it.
    fn compact(&mut self) -> io::Result<()> {
        let head_end = match self.head_end {
            Some(end) => end,
            None => self.find_head_end()?,
        };
        let body = head_end + self.marker_len;
        let marker_room = 256;
        let keep = (self.max / 2).saturating_sub(head_end + marker_room);
        let mut src = self.size.saturating_sub(keep).max(body);

        // Count the lines being dropped, and start the tail on a line boundary.
        let mut buf = vec![0u8; COPY_CHUNK];
        let mut lines = 0u64;
        let mut at = body;
        self.file.seek(SeekFrom::Start(body))?;
        while at < src {
            let n = (src - at).min(COPY_CHUNK as u64) as usize;
            self.file.read_exact(&mut buf[..n])?;
            lines += buf[..n].iter().filter(|&&b| b == b'\n').count() as u64;
            at += n as u64;
        }
        let ends_line = src == 0 || {
            self.file.seek(SeekFrom::Start(src - 1))?;
            self.file.read_exact(&mut buf[..1])?;
            buf[0] == b'\n'
        };
        if !ends_line {
            let n = (self.size - src).min(COPY_CHUNK as u64) as usize;
            self.file.read_exact(&mut buf[..n])?;
            if let Some(i) = buf[..n].iter().position(|&b| b == b'\n') {
                src += i as u64 + 1;
                lines += 1;
            }
        }

        self.dropped_bytes += src - body;
        self.dropped_lines += lines;
        let head_ends_line = head_end == 0 || {
            self.file.seek(SeekFrom::Start(head_end - 1))?;
            self.file.read_exact(&mut buf[..1])?;
            buf[0] == b'\n'
        };
        let marker = format!(
            "{}--- bevy-agent: {} lines ({}) dropped here to keep this log under {}; \
             the start of the run is above, the newest output below ---\n",
            if head_ends_line { "" } else { "\n" },
            self.dropped_lines,
            format_size(self.dropped_bytes),
            format_size(self.max),
        );
        // The marker and the tail move towards the start, so writes never overtake reads.
        self.file.seek(SeekFrom::Start(head_end))?;
        self.file.write_all(marker.as_bytes())?;
        let mut dst = head_end + marker.len() as u64;
        while src < self.size {
            let n = (self.size - src).min(COPY_CHUNK as u64) as usize;
            self.file.seek(SeekFrom::Start(src))?;
            self.file.read_exact(&mut buf[..n])?;
            self.file.seek(SeekFrom::Start(dst))?;
            self.file.write_all(&buf[..n])?;
            src += n as u64;
            dst += n as u64;
        }
        self.file.set_len(dst)?;
        self.file.seek(SeekFrom::Start(dst))?;
        self.size = dst;
        self.head_end = Some(head_end);
        self.marker_len = marker.len() as u64;
        Ok(())
    }

    /// The head is the first eighth of the limit (at most 1 MiB), cut back to a whole line.
    fn find_head_end(&mut self) -> io::Result<u64> {
        let budget = (self.max / 8).min(HEAD_MAX).min(self.size) as usize;
        let mut head = vec![0u8; budget];
        self.file.seek(SeekFrom::Start(0))?;
        self.file.read_exact(&mut head)?;
        Ok(match head.iter().rposition(|&b| b == b'\n') {
            Some(i) => i as u64 + 1,
            None => budget as u64,
        })
    }
}

/// Wait until `input` has something to read. `false` after `ms` without any.
#[cfg(unix)]
fn readable(input: &impl std::os::fd::AsRawFd, ms: i32) -> bool {
    let mut fd = libc::pollfd {
        fd: input.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: poll on one valid pollfd for the lifetime of the call.
    unsafe { libc::poll(&mut fd, 1, ms) != 0 }
}

/// Copy `input` into a capped log at `path` until the input ends, which is when
/// the last process holding the other end of the pipe (the game) is gone.
///
/// Errors writing the file are ignored: the pump keeps reading whatever
/// happens, because a game whose output pipe stops being read would block.
#[cfg(unix)]
pub fn pump(mut input: impl Read + std::os::fd::AsRawFd, path: &Path, max: u64) -> io::Result<()> {
    use std::time::{Duration, Instant};

    // Keep taking the game's last words when the terminal that ran it goes away.
    // SAFETY: setting two signal dispositions to ignore.
    unsafe {
        libc::signal(libc::SIGHUP, libc::SIG_IGN);
        libc::signal(libc::SIGINT, libc::SIG_IGN);
    }
    let mut log = CappedLog::create(path, max)?;
    let mut buf = vec![0u8; COPY_CHUNK];
    let mut repeating_since: Option<Instant> = None;
    loop {
        // Nothing new for a moment: write out what is held back.
        if log.has_pending() && !readable(&input, 300) {
            let _ = log.flush();
        }
        let n = match input.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        let _ = log.push(&buf[..n]);
        // During a flood, report the count once a second so a reader sees it going on.
        if !log.has_repeats() {
            repeating_since = None;
        } else if repeating_since.get_or_insert_with(Instant::now).elapsed()
            >= Duration::from_secs(1)
        {
            let _ = log.flush_repeats();
            repeating_since = None;
        }
    }
    let _ = log.flush();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("bevy-agent-log-cap-{}-{name}", std::process::id()))
    }

    fn read(path: &Path) -> String {
        String::from_utf8(std::fs::read(path).unwrap()).unwrap()
    }

    #[test]
    fn output_under_the_limit_is_written_unchanged() {
        let path = temp("plain");
        let mut log = CappedLog::create(&path, 64 * 1024).unwrap();
        log.push(b"one\ntwo\nthr").unwrap();
        log.push(b"ee\n\n\nfour").unwrap();
        log.flush().unwrap();
        assert_eq!(read(&path), "one\ntwo\nthree\n\n\nfour");
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn the_file_never_passes_the_limit_and_keeps_head_and_tail() {
        let path = temp("cap");
        let max = 16 * 1024;
        let mut log = CappedLog::create(&path, max).unwrap();
        let mut sent = 0u64;
        for i in 0..20_000 {
            let line = format!("line {i} with some padding to make it longer\n");
            sent += line.len() as u64;
            // Arbitrary chunk boundaries, as a pipe would deliver them.
            let (a, b) = line.as_bytes().split_at(i % line.len());
            log.push(a).unwrap();
            log.push(b).unwrap();
            assert!(log.size() <= max);
            assert_eq!(log.size(), std::fs::metadata(&path).unwrap().len());
        }
        log.flush().unwrap();
        assert!(sent > 40 * max);

        let text = read(&path);
        assert!(text.len() as u64 <= max);
        assert!(text.starts_with("line 0 with"));
        assert!(text.ends_with("line 19999 with some padding to make it longer\n"));

        // One marker, and every line is whole; numbers run on without a gap on each side.
        let lines: Vec<&str> = text.lines().collect();
        let marker = lines
            .iter()
            .position(|l| l.starts_with("--- bevy-agent:"))
            .unwrap();
        assert_eq!(lines.iter().filter(|l| l.starts_with("---")).count(), 1);
        let number = |l: &str| l.split(' ').nth(1).unwrap().parse::<usize>().unwrap();
        for (i, line) in lines[..marker].iter().enumerate() {
            assert_eq!(number(line), i);
        }
        let first_tail = number(lines[marker + 1]);
        for (i, line) in lines[marker + 1..].iter().enumerate() {
            assert_eq!(number(line), first_tail + i);
        }
        let dropped = first_tail - marker;
        assert!(
            lines[marker].contains(&format!("{dropped} lines (")),
            "{}",
            lines[marker]
        );
        assert!(lines[marker].contains("under 16 KiB"));
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn a_repeated_line_is_written_once_with_a_count() {
        let path = temp("repeat");
        let mut log = CappedLog::create(&path, 64 * 1024).unwrap();
        log.push(b"start\n").unwrap();
        for i in 0..50_000 {
            let line = format!(
                "\x1b[2m2026-12-02T03:19:{:02}.{i:06}Z\x1b[0m \x1b[31mERROR\x1b[0m rodio::stream: alsa::poll() returned POLLERR\n",
                i % 60
            );
            log.push(line.as_bytes()).unwrap();
        }
        assert!(log.has_repeats());
        log.push(b"twice\ntwice\nend\n").unwrap();
        log.flush().unwrap();
        let text = read(&path);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 6, "{text}");
        assert_eq!(lines[0], "start");
        assert!(lines[1].ends_with("returned POLLERR"));
        assert_eq!(
            lines[2],
            "--- bevy-agent: last line repeated 49999 more times ---"
        );
        // A single repeat is written as it came.
        assert_eq!(lines[3..], ["twice", "twice", "end"]);
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn flushing_mid_flood_reports_the_count_so_far() {
        let path = temp("flush");
        let mut log = CappedLog::create(&path, 64 * 1024).unwrap();
        for _ in 0..10 {
            log.push(b"same\n").unwrap();
        }
        log.flush_repeats().unwrap();
        for _ in 0..5 {
            log.push(b"same\n").unwrap();
        }
        log.flush().unwrap();
        assert_eq!(
            read(&path),
            "same\n--- bevy-agent: last line repeated 9 more times ---\n\
             --- bevy-agent: last line repeated 5 more times ---\n"
        );
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn a_line_without_end_is_still_capped() {
        let path = temp("endless");
        let max = 8 * 1024;
        let mut log = CappedLog::create(&path, max).unwrap();
        for _ in 0..1000 {
            log.push(&[b'x'; 1000]).unwrap();
            assert!(std::fs::metadata(&path).unwrap().len() <= max);
        }
        log.push(b"\nlast\n").unwrap();
        log.flush().unwrap();
        let text = read(&path);
        assert!(text.len() as u64 <= max);
        assert!(text.ends_with("x\nlast\n"));
        assert!(text.contains("dropped here"));
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn lines_differing_beyond_the_timestamp_are_all_kept() {
        assert_eq!(line_key(b"12:00:01 a\n"), line_key(b"12:00:02 a\n"));
        assert_ne!(line_key(b"12:00:01 a\n"), line_key(b"12:00:01 b\n"));
        assert_ne!(line_key(b"3 coins\n"), line_key(b"4 coins\n"));
        assert_eq!(
            line_key(b"\x1b[2m2026-12-02T03:19:24.025810Z\x1b[0m \x1b[32m INFO\x1b[0m x\n"),
            line_key(b"2026-12-02T03:19:25.000000Z  INFO x\n")
        );
    }

    #[test]
    fn sizes_parse_and_print() {
        assert_eq!(parse_size("32M"), Ok(32 << 20));
        assert_eq!(parse_size("64MiB"), Ok(64 << 20));
        assert_eq!(parse_size("500k"), Ok(500 << 10));
        assert_eq!(parse_size("1.5G"), Ok(3 << 29));
        assert_eq!(parse_size("1048576"), Ok(1 << 20));
        assert!(parse_size("12").is_err());
        assert!(parse_size("lots").is_err());
        assert_eq!(format_size(32 << 20), "32 MiB");
        assert_eq!(format_size(1536), "1.5 KiB");
        assert_eq!(format_size(12), "12 bytes");
    }
}

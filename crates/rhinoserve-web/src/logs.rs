//! Reading and rotating the plain-text log files that builds and apps write.
//!
//! App output goes straight to `app-<deploy>.log`, opened with `O_APPEND` by both runners (the
//! dev runner's `OpenOptions::append`, systemd's `StandardOutput=append:`). Rotation relies on
//! that: it copies the tail aside and truncates the file in place, and the writer's next
//! append lands at the new end. Never switch either runner to `file:`/non-append output.

use std::fs::{File, OpenOptions};
use std::future::Future;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::time::Duration;
use rhinoserve_core::util::{fmt_ts, now};

/// Emitted to a streaming reader whose file was rotated or cut underneath it.
pub const ROTATED_MARKER: &str = "[rhinoserve] log rotated\n";

const CHUNK: usize = 64 * 1024;

/// A build log that grows past this loses its middle. What went wrong is nearly always at the end,
/// and what was being built at the start.
const BUILD_LOG_MAX: u64 = 10 * 1024 * 1024;
const BUILD_LOG_HEAD: u64 = 5 * 1024 * 1024;
const BUILD_LOG_TAIL: u64 = 2 * 1024 * 1024;

/// Followed by how many bytes are missing, all earlier cuts included.
const CUT_MARK: &str = "[rhinoserve] the middle of this log was cut to keep it small; bytes removed: ";

/// How many bytes at the start of a log, and right before the place it was read up to, a [`Follower`]
/// remembers.
const REMEMBERED: usize = 128;

/// Reads a log that is still being written, from some place on.
///
/// A log that was rotated or cut can have grown past that place again by the next look, so its length
/// does not give it away. What was read does: the follower compares the start of the file and the
/// bytes before its place with what they were. An app can write the same lines all over again, which
/// is why [`rotate_if_large`] begins every new log with a line that has the time in it.
pub struct Follower {
    path: PathBuf,
    offset: u64,
    head: Vec<u8>,
    last: Vec<u8>,
    /// Blank out the names of other projects, for a reader who may see only one.
    hide: bool,
}

/// The start of the line that says whose build a deploy waits for.
const WAITING: &[u8] = b"waiting: only one build runs at a time, and ";

/// Replace the name in every "waiting" line with as many `*`, so that places in the log stay the same.
fn hide_names(text: &mut [u8]) {
    let mut at = 0;
    while let Some(found) = text[at..].windows(WAITING.len()).position(|w| w == WAITING) {
        at += found + WAITING.len();
        if !text[at..].starts_with(b"another project") {
            for byte in text[at..].iter_mut().take_while(|b| !matches!(b, b' ' | b'\n')) {
                *byte = b'*';
            }
        }
    }
}

impl Follower {
    /// Starts with roughly the last `max_bytes` of the log; with all of it for `u64::MAX`.
    pub fn new(path: &Path, max_bytes: u64) -> Self {
        let mut follower = Self { path: path.to_path_buf(), offset: 0, head: Vec::new(), last: Vec::new(), hide: false };
        if let Ok(file) = File::open(path) {
            follower.go_to(&file, tail_start(path, max_bytes));
        }
        follower
    }

    /// Go on where [`cursor`](Self::cursor) was taken, for a reader that comes back with each request.
    /// If the log was rotated or cut since, or the cursor makes no sense, the flag is set and reading
    /// starts where [`read`](Self::read) would have gone.
    pub fn resume(path: &Path, cursor: &str, hide: bool) -> (Self, bool) {
        let mut follower = Self { path: path.to_path_buf(), offset: 0, head: Vec::new(), last: Vec::new(), hide };
        let Ok(file) = File::open(path) else {
            return (follower, false);
        };
        let mut parts = cursor.split('.');
        let (Some(Ok(offset)), Some(head), Some(last)) = (parts.next().map(str::parse::<u64>), parts.next(), parts.next()) else {
            return (follower, true);
        };
        follower.go_to(&file, offset);
        if mark(&follower.head) != head {
            follower.go_to(&file, 0);
        } else if mark(&follower.last) != last {
            follower.go_to(&file, tail_start(path, CHUNK as u64));
        } else {
            return (follower, false);
        }
        (follower, true)
    }

    /// Where this follower is. Empty before anything was read.
    pub fn cursor(&self) -> String {
        match self.offset {
            0 => String::new(),
            offset => format!("{offset}.{}.{}", mark(&self.head), mark(&self.last)),
        }
    }

    fn bytes(&self, file: &File, at: u64, len: usize) -> Vec<u8> {
        if !self.hide {
            return bytes_at(file, at, len);
        }
        // From far enough back to see what a name at `at` belongs to.
        let from = at.saturating_sub(256);
        let mut buf = bytes_at(file, from, (at - from) as usize + len);
        hide_names(&mut buf);
        buf.split_off(((at - from) as usize).min(buf.len()))
    }

    fn go_to(&mut self, file: &File, offset: u64) {
        let size = offset.min(REMEMBERED as u64) as usize;
        self.offset = offset;
        self.head = self.bytes(file, 0, size);
        self.last = self.bytes(file, offset - size as u64, size);
    }

    /// Up to 64 KiB of what was written since the last call, but only complete UTF-8, so that a
    /// multi-byte character split across two reads is not mangled. If the log was rotated or cut, say
    /// so and go on with what it holds now: all of a rotated log, which has just started again, and
    /// the newest lines of a build log, whose start was read before.
    pub fn read(&mut self) -> String {
        let Ok(file) = File::open(&self.path) else {
            return String::new();
        };
        let same = |was: &[u8], at: u64| self.bytes(&file, at, was.len()) == was;
        let rotated = !same(&self.head, 0);
        if rotated || !same(&self.last, self.offset - self.last.len() as u64) {
            let start = if rotated { 0 } else { tail_start(&self.path, CHUNK as u64) };
            self.go_to(&file, start);
            return ROTATED_MARKER.to_string();
        }
        let mut buf = self.bytes(&file, self.offset, CHUNK);
        match std::str::from_utf8(&buf) {
            Err(e) if e.error_len().is_none() => buf.truncate(e.valid_up_to()),
            _ => {}
        }
        self.offset += buf.len() as u64;
        self.head.extend(buf.iter().take(REMEMBERED.saturating_sub(self.head.len())));
        self.last.extend(&buf);
        self.last.drain(..self.last.len().saturating_sub(REMEMBERED));
        String::from_utf8_lossy(&buf).into_owned()
    }
}

/// A short digest, to recognise bytes by.
fn mark(bytes: &[u8]) -> String {
    rhinoserve_core::auth::sha256_hex(&String::from_utf8_lossy(bytes))[..16].to_string()
}

/// Up to `len` bytes from `offset`, fewer at the end of the file.
fn bytes_at(file: &File, offset: u64, len: usize) -> Vec<u8> {
    let mut buf = vec![0u8; len];
    let mut got = 0;
    while got < len {
        match file.read_at(&mut buf[got..], offset + got as u64) {
            Ok(0) | Err(_) => break,
            Ok(n) => got += n,
        }
    }
    buf.truncate(got);
    buf
}

/// Where to start streaming so a new viewer sees roughly the last `max_bytes`, beginning on a
/// line boundary rather than halfway through one.
fn tail_start(path: &Path, max_bytes: u64) -> u64 {
    let Ok(mut f) = File::open(path) else {
        return 0;
    };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    if len <= max_bytes {
        return 0;
    }
    let start = len - max_bytes;
    let mut probe = vec![0u8; 4096.min(max_bytes as usize)];
    if f.seek(SeekFrom::Start(start)).is_err() {
        return start;
    }
    let n = f.read(&mut probe).unwrap_or(0);
    match probe[..n].iter().position(|b| *b == b'\n') {
        Some(i) => start + i as u64 + 1,
        None => start,
    }
}

/// If `path` is bigger than `max_bytes`, keep its last `keep_bytes` in `<path>.1` (replacing any
/// earlier one) and start it again, with a line that says so. Lines written between the copy and the
/// truncate are lost.
pub fn rotate_if_large(path: &Path, max_bytes: u64, keep_bytes: u64) -> std::io::Result<bool> {
    let len = std::fs::metadata(path)?.len();
    if len <= max_bytes {
        return Ok(false);
    }
    let mut src = File::open(path)?;
    src.seek(SeekFrom::Start(len.saturating_sub(keep_bytes)))?;
    let mut tail = Vec::new();
    src.take(keep_bytes).read_to_end(&mut tail)?;
    let mut rotated = path.as_os_str().to_owned();
    rotated.push(".1");
    File::create(&rotated)?.write_all(&tail)?;
    // No O_TRUNC through a new descriptor would also work; set_len keeps the inode the writer
    // already has open.
    let mut log = OpenOptions::new().append(true).open(path)?;
    log.set_len(0)?;
    let rotated = Path::new(&rotated).file_name().unwrap_or_default().to_string_lossy();
    // With the time, so that no two logs start alike: see `Follower`.
    writeln!(log, "[rhinoserve] this log was getting large and started again at {}. The lines before this are in {rotated}", fmt_ts(now()))?;
    Ok(true)
}

/// Run `work`, which appends to the build log at `path`, without letting that log grow without end.
///
/// ponytail: checked twice a second, so a build that prints as fast as the disk can write goes over
/// the limit in between; pipe the output through rhinoserve if that ever fills a disk.
pub async fn capped<T>(path: &Path, work: impl Future<Output = T>) -> T {
    let cut = || match cut_middle(path, BUILD_LOG_MAX, BUILD_LOG_HEAD, BUILD_LOG_TAIL) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => tracing::warn!("shortening {}: {e}", path.display()),
        _ => {}
    };
    let mut work = std::pin::pin!(work);
    let mut tick = tokio::time::interval(Duration::from_millis(500));
    loop {
        tokio::select! {
            out = &mut work => {
                cut();
                return out;
            }
            _ = tick.tick() => cut(),
        }
    }
}

/// If `path` is bigger than `max` bytes, keep about its first `head` and last `tail` bytes, in whole
/// lines, with a line in between that says how much is missing. Done in place, because the build has
/// the file open; lines it writes at that very moment are lost.
fn cut_middle(path: &Path, max: u64, head: u64, tail: u64) -> std::io::Result<()> {
    let mut file = OpenOptions::new().read(true).write(true).open(path)?;
    let len = file.metadata()?.len();
    if len <= max {
        return Ok(());
    }
    // A little more than `head`, to find the mark an earlier cut left right behind it.
    let mut start = Vec::new();
    (&mut file).take(head + 256).read_to_end(&mut start)?;
    let mark = CUT_MARK.as_bytes();
    let (keep, cut_before) = match start.windows(mark.len()).position(|w| w == mark) {
        Some(at) => {
            let digits = start[at + mark.len()..].iter().take_while(|b| b.is_ascii_digit());
            (at, digits.fold(0u64, |n, b| n.saturating_mul(10).saturating_add(u64::from(b - b'0'))))
        }
        None => {
            let head = start.len().min(head as usize);
            (start[..head].iter().rposition(|b| *b == b'\n').map_or(head, |i| i + 1), 0)
        }
    };
    file.seek(SeekFrom::Start(len.saturating_sub(tail).max(keep as u64)))?;
    let mut end = Vec::new();
    (&mut file).take(tail).read_to_end(&mut end)?;
    let end = &end[end.iter().position(|b| *b == b'\n').map_or(0, |i| i + 1)..];
    let cut = (len - keep as u64).saturating_sub(end.len() as u64).saturating_add(cut_before);
    let line_break = if start[..keep].last().is_none_or(|b| *b == b'\n') { "" } else { "\n" };
    file.seek(SeekFrom::Start(keep as u64))?;
    file.write_all(format!("{line_break}{CUT_MARK}{cut}\n").as_bytes())?;
    file.write_all(end)?;
    let len = file.stream_position()?;
    file.set_len(len)
}

/// Rotate every `projects/<id>/logs/app-*.log` under `root`. Returns how many were rotated.
pub fn rotate_all(root: &Path, max_bytes: u64) -> usize {
    let mut rotated = 0;
    let Ok(projects) = std::fs::read_dir(root.join("projects")) else {
        return 0;
    };
    for project in projects.flatten() {
        let Ok(files) = std::fs::read_dir(project.path().join("logs")) else {
            continue;
        };
        for file in files.flatten() {
            let name = file.file_name();
            let name = name.to_string_lossy();
            // Everything a unit keeps open; a build log has an end.
            if ["app-", "worker-", "job-"].iter().any(|kind| name.starts_with(kind)) && name.ends_with(".log") {
                match rotate_if_large(&file.path(), max_bytes, (max_bytes / 4).max(1024)) {
                    Ok(true) => rotated += 1,
                    Ok(false) => {}
                    Err(e) => tracing::warn!("rotating {}: {e}", file.path().display()),
                }
            }
        }
    }
    rotated
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunks_respect_utf8_boundaries() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("l");
        let bytes = "héllo".as_bytes();
        std::fs::write(&path, &bytes[..2]).unwrap(); // 'h' + first byte of 'é'
        let mut log = Follower::new(&path, u64::MAX);
        assert_eq!(log.read(), "h");
        std::fs::write(&path, bytes).unwrap();
        assert_eq!(log.read(), "éllo");
    }

    #[test]
    fn a_shrunk_file_is_reported_and_read_from_the_top() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("l");
        std::fs::write(&path, "0123456789".repeat(10)).unwrap();
        let mut log = Follower::new(&path, u64::MAX);
        assert_eq!(log.read().len(), 100);
        // Rotated: the same path now holds less than we had already read.
        std::fs::write(&path, "new\n").unwrap();
        assert_eq!(log.read(), ROTATED_MARKER);
        assert_eq!(log.read(), "new\n");
        assert_eq!(log.read(), "", "nothing more yet");
        assert_eq!(Follower::new(&dir.path().join("missing"), u64::MAX).read(), "");
    }

    #[test]
    fn a_log_that_was_rotated_and_outgrew_its_reader_is_noticed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("l");
        for (before, after) in [("a\n", "b\n"), ("same start\n", "same start\nbut not after that\n")] {
            std::fs::write(&path, before.repeat(1000)).unwrap();
            let mut log = Follower::new(&path, u64::MAX);
            assert_eq!(log.read().len(), before.len() * 1000);
            // Between two reads: shortened, and longer again than what was read.
            std::fs::write(&path, after.repeat(5000)).unwrap();
            assert_eq!(log.read(), ROTATED_MARKER, "{before:?}");
            let rest: String = std::iter::from_fn(|| Some(log.read()).filter(|chunk| !chunk.is_empty())).collect();
            assert_eq!(rest, after.repeat(5000), "{before:?}: goes on with what is there now");
        }
    }

    #[test]
    fn an_app_that_repeats_itself_does_not_hide_a_rotation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("app-1.log");
        let mut app = OpenOptions::new().create(true).append(true).open(&path).unwrap();
        app.write_all("spam\n".repeat(1000).as_bytes()).unwrap();
        // One that saw it from the start, and one that came later and began near the end.
        let mut logs = [Follower::new(&path, u64::MAX), Follower::new(&path, 500)];
        assert_eq!(logs.each_mut().map(|l| l.read().len()), [5000, 495]);
        assert!(rotate_if_large(&path, 1000, 500).unwrap());
        app.write_all("spam\n".repeat(3000).as_bytes()).unwrap();
        for log in &mut logs {
            assert_eq!(log.read(), ROTATED_MARKER);
            let text = log.read();
            assert!(text.starts_with("[rhinoserve] this log was getting large") && text.ends_with(&"spam\n".repeat(3000)), "every line since");
            assert_eq!(log.read(), "");
        }
    }

    #[test]
    fn tail_starts_on_a_line_boundary() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("l");
        let text: String = (0..100).map(|i| format!("line-{i:03}\n")).collect();
        std::fs::write(&path, &text).unwrap();
        assert_eq!(tail_start(&path, 10_000), 0, "small files are shown whole");
        let start = tail_start(&path, 50);
        let shown = &text[start as usize..];
        assert!(shown.starts_with("line-"), "begins at a line, not mid-line: {shown:?}");
        assert!(shown.len() <= 50 && shown.ends_with("line-099\n"));
        assert_eq!(tail_start(&dir.path().join("missing"), 50), 0);
    }

    #[test]
    fn rotation_keeps_the_tail_and_writers_keep_appending() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("app-1.log");
        // The writer holds the file open with O_APPEND, as both runners do.
        let mut writer = OpenOptions::new().create(true).append(true).open(&path).unwrap();
        let line = "x".repeat(99) + "\n";
        for _ in 0..50 {
            writer.write_all(line.as_bytes()).unwrap();
        }
        assert!(!rotate_if_large(&path, 10_000, 1000).unwrap(), "under the limit: untouched");
        assert!(rotate_if_large(&path, 1_000, 500).unwrap());
        let note = std::fs::read_to_string(&path).unwrap();
        assert!(note.contains("started again") && note.ends_with("are in app-1.log.1\n") && note.lines().count() == 1, "{note}");
        let kept = std::fs::read(dir.path().join("app-1.log.1")).unwrap();
        assert_eq!(kept.len(), 500, "the last 500 bytes were kept");
        // The writer's next write lands at the new end, not at its old offset (no sparse hole).
        writer.write_all(b"after rotation\n").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), note + "after rotation\n");
    }

    #[test]
    fn a_long_build_log_keeps_its_start_and_end_and_says_what_was_cut() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("build-1.log");
        let mut writer = OpenOptions::new().create(true).append(true).open(&path).unwrap();
        let mut write = |from: usize, to: usize| {
            for i in from..to {
                writer.write_all(format!("line {i:05}\n").as_bytes()).unwrap(); // 11 bytes
            }
        };
        write(0, 1000);
        cut_middle(&path, 11_000, 4_000, 2_000).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 11_000, "at the limit: untouched");

        write(1000, 2000);
        cut_middle(&path, 11_000, 4_000, 2_000).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let (start, end) = text.split_once(CUT_MARK).unwrap();
        assert!(start.starts_with("line 00000\n") && start.ends_with("line 00362\n"), "whole lines: {:?}", &start[start.len() - 30..]);
        let (cut, end) = end.split_once('\n').unwrap();
        assert!(end.starts_with("line ") && end.ends_with("line 01999\n"), "{end}");
        assert_eq!(cut.parse::<usize>().unwrap() + start.len() + end.len(), 22_000, "nothing is unaccounted for");

        // The build goes on writing at the new end, and a second cut replaces the first mark.
        write(2000, 3000);
        cut_middle(&path, 11_000, 4_000, 2_000).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text.matches(CUT_MARK).count(), 1);
        assert!(text.starts_with(start) && text.ends_with("line 02999\n") && text.len() < 7_000);
        let total: u64 = text.split_once(CUT_MARK).unwrap().1.lines().next().unwrap().parse().unwrap();
        assert!((27_000..28_000).contains(&total), "{total}: adds up over cuts");

        // One endless line has no boundary to cut at, but is cut all the same.
        std::fs::write(&path, "x".repeat(20_000)).unwrap();
        cut_middle(&path, 11_000, 4_000, 2_000).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.len() < 7_000 && text.contains(&format!("\n{CUT_MARK}")));
    }

    #[test]
    fn a_reader_of_a_log_that_was_cut_goes_on_near_its_end() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("l");
        let line = "x".repeat(99) + "\n";
        std::fs::write(&path, line.repeat(5000)).unwrap();
        let mut log = Follower::new(&path, 0);
        std::fs::write(&path, line.repeat(3000) + "the end\n").unwrap();
        assert_eq!(log.read(), ROTATED_MARKER);
        let rest = log.read();
        assert!(rest.len() <= CHUNK && rest.ends_with("the end\n"), "not everything again");
    }

    #[test]
    fn rotate_all_finds_the_logs_of_what_keeps_running() {
        let dir = tempfile::tempdir().unwrap();
        let logs = dir.path().join("projects/7/logs");
        std::fs::create_dir_all(&logs).unwrap();
        std::fs::write(logs.join("app-3.log"), vec![b'a'; 5000]).unwrap();
        std::fs::write(logs.join("build-3.log"), vec![b'b'; 5000]).unwrap();
        std::fs::write(logs.join("app-4.log"), "tiny").unwrap();
        std::fs::write(logs.join("worker-3-queue.log"), vec![b'w'; 5000]).unwrap();
        std::fs::write(logs.join("job-9-nightly.log"), vec![b'j'; 5000]).unwrap();
        assert_eq!(rotate_all(dir.path(), 1000), 3);
        assert!(std::fs::metadata(logs.join("app-3.log")).unwrap().len() < 1000);
        assert_eq!(std::fs::metadata(logs.join("build-3.log")).unwrap().len(), 5000, "build logs are left alone");
        assert_eq!(rotate_all(&dir.path().join("nope"), 1000), 0);
    }
}

//! Reading and rotating the plain-text log files that builds and apps write.
//!
//! App output goes straight to `app-<deploy>.log`, opened with `O_APPEND` by both runners (the
//! dev runner's `OpenOptions::append`, systemd's `StandardOutput=append:`). Rotation relies on
//! that: it copies the tail aside and truncates the file in place, and the writer's next
//! append lands at the new end. Never switch either runner to `file:`/non-append output.

use std::fs::{File, OpenOptions};
use std::future::Future;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::time::Duration;

/// Emitted to a streaming reader whose file shrank underneath it.
pub const ROTATED_MARKER: &str = "[rhinoserve] log rotated\n";

const CHUNK: usize = 64 * 1024;

/// A build log that grows past this loses its middle. What went wrong is nearly always at the end,
/// and what was being built at the start.
const BUILD_LOG_MAX: u64 = 10 * 1024 * 1024;
const BUILD_LOG_HEAD: u64 = 5 * 1024 * 1024;
const BUILD_LOG_TAIL: u64 = 2 * 1024 * 1024;

/// Followed by how many bytes are missing, all earlier cuts included.
const CUT_MARK: &str = "[rhinoserve] the middle of this log was cut to keep it small; bytes removed: ";

/// Read up to 64 KiB from `offset` and advance it, but only past complete UTF-8 so a
/// multi-byte character split across two reads is not mangled. If the file is now shorter than
/// `offset` it was rotated or cut: say so and go on with its newest lines (all of a rotated log,
/// which has just started again; only the end of a build log, whose start was read before).
pub fn read_chunk(path: &Path, offset: &mut u64) -> String {
    let Ok(mut f) = File::open(path) else {
        return String::new();
    };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    if len < *offset {
        *offset = tail_start(path, CHUNK as u64);
        return ROTATED_MARKER.to_string();
    }
    if f.seek(SeekFrom::Start(*offset)).is_err() {
        return String::new();
    }
    let mut buf = vec![0u8; CHUNK];
    let n = f.read(&mut buf).unwrap_or(0);
    buf.truncate(n);
    let keep = match std::str::from_utf8(&buf) {
        Ok(_) => n,
        Err(e) if e.error_len().is_some() => n,
        Err(e) => e.valid_up_to(),
    };
    *offset += keep as u64;
    String::from_utf8_lossy(&buf[..keep]).into_owned()
}

/// Where to start streaming so a new viewer sees roughly the last `max_bytes`, beginning on a
/// line boundary rather than halfway through one.
pub fn tail_start(path: &Path, max_bytes: u64) -> u64 {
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
/// earlier one) and truncate it. Lines written between the copy and the truncate are lost.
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
    OpenOptions::new().write(true).open(path)?.set_len(0)?;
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
            if name.starts_with("app-") && name.ends_with(".log") {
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
        let mut off = 0;
        assert_eq!(read_chunk(&path, &mut off), "h");
        std::fs::write(&path, bytes).unwrap();
        assert_eq!(read_chunk(&path, &mut off), "éllo");
    }

    #[test]
    fn a_shrunk_file_is_reported_and_read_from_the_top() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("l");
        std::fs::write(&path, "0123456789".repeat(10)).unwrap();
        let mut off = 0;
        assert_eq!(read_chunk(&path, &mut off).len(), 100);
        assert_eq!(off, 100);
        // Rotated: the same path now holds less than we had already read.
        std::fs::write(&path, "new\n").unwrap();
        assert_eq!(read_chunk(&path, &mut off), ROTATED_MARKER);
        assert_eq!(off, 0);
        assert_eq!(read_chunk(&path, &mut off), "new\n");
        assert_eq!(read_chunk(&path, &mut off), "", "nothing more yet");
        assert_eq!(read_chunk(&dir.path().join("missing"), &mut off), "");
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
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 0, "truncated");
        let kept = std::fs::read(dir.path().join("app-1.log.1")).unwrap();
        assert_eq!(kept.len(), 500, "the last 500 bytes were kept");
        // The writer's next write lands at the new end, not at its old offset (no sparse hole).
        writer.write_all(b"after rotation\n").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "after rotation\n");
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
        let mut off = 500_000;
        std::fs::write(&path, line.repeat(3000) + "the end\n").unwrap();
        assert_eq!(read_chunk(&path, &mut off), ROTATED_MARKER);
        let rest = read_chunk(&path, &mut off);
        assert!(rest.len() <= CHUNK && rest.ends_with("the end\n"), "not everything again");
    }

    #[test]
    fn rotate_all_finds_app_logs_only() {
        let dir = tempfile::tempdir().unwrap();
        let logs = dir.path().join("projects/7/logs");
        std::fs::create_dir_all(&logs).unwrap();
        std::fs::write(logs.join("app-3.log"), vec![b'a'; 5000]).unwrap();
        std::fs::write(logs.join("build-3.log"), vec![b'b'; 5000]).unwrap();
        std::fs::write(logs.join("app-4.log"), "tiny").unwrap();
        assert_eq!(rotate_all(dir.path(), 1000), 1);
        assert_eq!(std::fs::metadata(logs.join("app-3.log")).unwrap().len(), 0);
        assert_eq!(std::fs::metadata(logs.join("build-3.log")).unwrap().len(), 5000, "build logs are left alone");
        assert_eq!(rotate_all(&dir.path().join("nope"), 1000), 0);
    }
}

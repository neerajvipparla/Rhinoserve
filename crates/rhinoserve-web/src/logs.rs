//! Reading and rotating the plain-text log files that builds and apps write.
//!
//! App output goes straight to `app-<deploy>.log`, opened with `O_APPEND` by both runners (the
//! dev runner's `OpenOptions::append`, systemd's `StandardOutput=append:`). Rotation relies on
//! that: it copies the tail aside and truncates the file in place, and the writer's next
//! append lands at the new end. Never switch either runner to `file:`/non-append output.

use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

/// Emitted to a streaming reader whose file shrank underneath it.
pub const ROTATED_MARKER: &str = "[rhinoserve] log rotated\n";

const CHUNK: usize = 64 * 1024;

/// Read up to 64 KiB from `offset` and advance it, but only past complete UTF-8 so a
/// multi-byte character split across two reads is not mangled. If the file is now shorter than
/// `offset` it was rotated: restart from the top and say so.
pub fn read_chunk(path: &Path, offset: &mut u64) -> String {
    let Ok(mut f) = File::open(path) else {
        return String::new();
    };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    if len < *offset {
        *offset = 0;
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

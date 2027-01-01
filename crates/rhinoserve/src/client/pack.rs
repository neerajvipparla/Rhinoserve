//! Making the `.tar.gz` of a folder that `deploy --upload` sends.
//!
//! Links are never followed, and one that leads out of the folder stops the upload before anything
//! is sent: the server would refuse it. What is left out is returned, to be said.

use sha2::{Digest, Sha256};
use std::fs::{File, Metadata, OpenOptions};
use std::io::{self, Read, Seek};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

pub struct Packed {
    /// The `.tar.gz`, ready to be read. It has no name any more, so nothing is left behind however this
    /// program ends.
    pub archive: File,
    pub size: u64,
    pub sha256: String,
    pub files: usize,
    /// What is in the folder and not in the archive.
    pub left_out: Vec<String>,
}

/// A file that is deleted when done with, if it is still there.
pub struct Temporary(pub PathBuf);

impl Drop for Temporary {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

struct Entry {
    path: PathBuf,
    name: PathBuf,
    meta: Metadata,
    link: Option<PathBuf>,
}

/// Whether a relative link in a folder `depth` levels down stays inside, going by its text.
fn stays_inside(target: &Path, mut depth: usize) -> bool {
    target.components().all(|part| match part {
        Component::Normal(_) => {
            depth += 1;
            true
        }
        Component::ParentDir => depth.checked_sub(1).map(|d| depth = d).is_some(),
        Component::CurDir => true,
        _ => false,
    })
}

fn walk(root: &Path, with_env: bool) -> io::Result<(Vec<Entry>, Vec<String>)> {
    let (mut entries, mut left_out, mut folders) = (Vec::new(), Vec::new(), vec![PathBuf::new()]);
    while let Some(folder) = folders.pop() {
        let mut found: Vec<_> = std::fs::read_dir(root.join(&folder))?.collect::<io::Result<_>>()?;
        found.sort_by_key(std::fs::DirEntry::file_name);
        for entry in found {
            let (name, path) = (folder.join(entry.file_name()), entry.path());
            let meta = std::fs::symlink_metadata(&path)?;
            let file_name = entry.file_name();
            let file_name = file_name.to_string_lossy();
            let env_file = file_name == ".env" || file_name.starts_with(".env.");
            if file_name == ".git" || file_name == ".DS_Store" || (meta.is_dir() && (file_name == "__pycache__" || path.join("pyvenv.cfg").is_file())) || (env_file && !with_env) {
                left_out.push(name.display().to_string());
                continue;
            }
            let mut link = None;
            if meta.is_symlink() {
                let target = std::fs::read_link(&path)?;
                // By its text, and by where it really ends up, which may go through other links.
                let out = !stays_inside(&target, folder.components().count()) || std::fs::canonicalize(&path).is_ok_and(|real| !real.starts_with(root));
                if out {
                    return Err(io::Error::other(format!("{} is a link that leads outside the folder, which the server refuses. Put the file itself there, or remove the link", name.display())));
                }
                link = Some(target);
            } else if meta.is_dir() {
                folders.push(name.clone());
            } else if !meta.is_file() {
                left_out.push(name.display().to_string());
                continue;
            }
            entries.push(Entry { path, name, meta, link });
        }
    }
    Ok((entries, left_out))
}

fn write(entries: &[Entry], to: impl io::Write) -> io::Result<()> {
    let mut tar = tar::Builder::new(to);
    for entry in entries {
        let mut header = tar::Header::new_gnu();
        header.set_metadata_in_mode(&entry.meta, tar::HeaderMode::Complete);
        // Who owns it here means nothing on the server.
        header.set_uid(0);
        header.set_gid(0);
        if let Some(target) = &entry.link {
            header.set_size(0);
            tar.append_link(&mut header, &entry.name, target)?;
        } else if entry.meta.is_dir() {
            header.set_size(0);
            tar.append_data(&mut header, &entry.name, io::empty())?;
        } else {
            let file = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW).open(&entry.path)?;
            // Exactly as many bytes as announced, also if the file changes while it is read.
            let len = entry.meta.len();
            header.set_size(len);
            tar.append_data(&mut header, &entry.name, file.chain(io::repeat(0)).take(len))?;
        }
    }
    tar.finish()
}

pub fn pack(folder: &Path, with_env: bool) -> io::Result<Packed> {
    let root = folder.canonicalize()?;
    if !root.is_dir() {
        return Err(io::Error::other("it is not a folder"));
    }
    let (entries, left_out) = walk(&root, with_env)?;
    let files = entries.iter().filter(|e| !e.meta.is_dir()).count();
    if files == 0 {
        return Err(io::Error::other("there is no file in it to upload"));
    }
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |t| t.as_nanos());
    let path = std::env::temp_dir().join(format!("rhinoserve-upload-{}-{nanos}.tgz", std::process::id()));
    // It may hold secrets, and the temporary folder is shared.
    let mut archive = OpenOptions::new().read(true).write(true).create_new(true).mode(0o600).open(&path)?;
    std::fs::remove_file(&path)?;
    let out = archive.try_clone()?;
    let mut gzip = Command::new("gzip").args(["-n", "-c"]).env_remove("RHINOSERVE_TOKEN").stdin(Stdio::piped()).stdout(out).spawn().map_err(|e| io::Error::other(format!("starting gzip: {e}")))?;
    let input = gzip.stdin.take().ok_or_else(|| io::Error::other("gzip has no input"))?;
    let written = write(&entries, input);
    let ended = gzip.wait()?;
    written?;
    if !ended.success() {
        return Err(io::Error::other("gzip could not compress it. Is the disk full?"));
    }
    let mut hash = Sha256::new();
    archive.rewind()?;
    let mut piece = vec![0; 64 << 10];
    let mut size = 0;
    loop {
        let read = archive.read(&mut piece)?;
        if read == 0 {
            break;
        }
        hash.update(&piece[..read]);
        size += read as u64;
    }
    archive.rewind()?;
    Ok(Packed { archive, size, sha256: format!("{:x}", hash.finalize()), files, left_out })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    fn names(packed: &Packed) -> Vec<String> {
        let mut archive = packed.archive.try_clone().unwrap();
        archive.rewind().unwrap();
        let out = Command::new("tar").args(["-tzf", "-"]).stdin(archive).output().unwrap();
        let mut names: Vec<_> = String::from_utf8(out.stdout).unwrap().lines().map(|l| l.trim_end_matches('/').to_string()).collect();
        names.sort();
        names
    }

    #[test]
    fn a_folder_is_packed_without_what_should_stay_and_says_what_that_was() {
        let dir = tempfile::tempdir().unwrap();
        let at = |p: &str| dir.path().join(p);
        for folder in [".git", "node_modules/x", "env/bin", "__pycache__", "sub"] {
            std::fs::create_dir_all(at(folder)).unwrap();
        }
        for file in ["index.html", ".env", ".env.local", ".git/config", "node_modules/x/i.js", "env/pyvenv.cfg", "__pycache__/a.pyc", "sub/.env"] {
            std::fs::write(at(file), "x").unwrap();
        }
        symlink("../index.html", at("sub/link")).unwrap();
        let packed = pack(dir.path(), false).unwrap();
        assert_eq!(names(&packed), ["index.html", "node_modules", "node_modules/x", "node_modules/x/i.js", "sub", "sub/link"]);
        let mut left_out = packed.left_out.clone();
        left_out.sort();
        assert_eq!(left_out, [".env", ".env.local", ".git", "__pycache__", "env", "sub/.env"]);
        let meta = packed.archive.metadata().unwrap();
        assert_eq!((meta.permissions().mode() & 0o777, std::os::unix::fs::MetadataExt::nlink(&meta)), (0o600, 0), "private, and gone already");
        assert!(names(&pack(dir.path(), true).unwrap()).contains(&"sub/.env".to_string()));
    }

    #[test]
    fn a_link_that_leads_out_of_the_folder_stops_the_upload() {
        for target in ["/etc/hosts", "../outside", "sub/../../outside", "up/outside"] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().join("app");
            std::fs::create_dir_all(root.join("sub")).unwrap();
            std::fs::write(dir.path().join("outside"), "secret").unwrap();
            std::fs::write(root.join("index.html"), "x").unwrap();
            if target.starts_with("up/") {
                // Through a second link, which looks harmless by itself.
                symlink("sub/..", root.join("up")).unwrap();
                symlink("up/../outside", root.join("bad")).unwrap();
            } else {
                symlink(target, root.join("bad")).unwrap();
            }
            let why = pack(&root, false).err().expect(target).to_string();
            assert!(why.contains("outside the folder"), "{target}: {why}");
        }
    }
}

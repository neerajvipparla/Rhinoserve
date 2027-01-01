//! Kept folders: what an app stores in `uploads` or `data` and must not lose with the next deploy.
//!
//! The real folders are in `projects/<id>/keep`, outside every release, and each release has a link
//! to them in the usual place. `keep` belongs to root, so a hosted app can change what is *in* its
//! folders, but not swap one for a link: systemd resolves the paths it makes writable as root.
//!
//! What is inside is the app's, and so is not to be trusted. Root counts it, and deletes it, without
//! following links. Whoever copies it has to do the same.

use crate::background;
use crate::state::AppState;
use anyhow::{Context, Result, bail};
use rhinoserve_core::models::Project;
use rhinoserve_run::Sandbox;
use rhinoserve_run::exec::{append_log, hand_over, private_dir, remove_dir};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Being filled. A name with a `+` in front can not be a folder's: see [`dir_name`].
const NEW: &str = "+new";

/// A kept folder on the disk.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeptFolder {
    /// Its path inside a release, such as `public/media`.
    pub path: String,
    /// Where it really is.
    pub dir: PathBuf,
    /// The live release uses it. If not it was taken off the list, and stays until someone deletes it.
    pub in_use: bool,
}

fn keep_dir(state: &AppState, project: i64) -> Result<PathBuf> {
    // Links to it are put in other directories, so it must not depend on where we are.
    Ok(std::path::absolute(state.paths.project_dir(project).join("keep"))?)
}

/// `public/media` is kept as `public+media`. A `+` is not allowed in the name of a kept folder, so two
/// of them never share one.
fn dir_name(folder: &str) -> String {
    folder.replace('/', "+")
}

/// There until something of the app runs for the first time. Until then the folder only has what the
/// repository shipped, and the next deploy may fill it anew.
fn unused_mark(keep: &Path, folder: &str) -> PathBuf {
    keep.join(format!("+unused+{}", dir_name(folder)))
}

/// The folder a release brings along itself. An error if it is something else, or behind a link.
fn shipped(release: &Path, folder: &str) -> Result<Option<PathBuf>> {
    let mut path = release.to_path_buf();
    for part in folder.split('/') {
        path.push(part);
        match std::fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_dir() => {}
            Ok(meta) => {
                let (what, at) = (if meta.is_symlink() { "a link" } else { "a file" }, path.strip_prefix(release).unwrap_or(&path).display());
                bail!("the folder `{folder}` cannot be kept: `{at}` is {what} in the repository. Remove it there, or keep another folder");
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        }
    }
    Ok(Some(path))
}

/// Put links to the kept folders into a new release, and make those that are not there yet, with the
/// files the repository has in that place. The release must still be one that only root can enter.
pub fn place(state: &AppState, project: i64, release: &Path, folders: &[String], sandbox: Option<&Sandbox>, log: &Path) -> Result<()> {
    if folders.is_empty() {
        return Ok(());
    }
    let keep = keep_dir(state, project)?;
    std::fs::create_dir_all(&keep)?;
    std::fs::set_permissions(&keep, std::fs::Permissions::from_mode(0o711))?;
    for folder in folders {
        let (real, unused) = (keep.join(dir_name(folder)), unused_mark(&keep, folder));
        let shipped = shipped(release, folder)?;
        if unused.exists() {
            remove_dir(&real)?;
        }
        if real.exists() {
            let more_than_git = |dir: &Path| Ok::<_, std::io::Error>(std::fs::read_dir(dir)?.flatten().any(|e| !e.file_name().to_string_lossy().starts_with(".git")));
            if shipped.as_deref().map(more_than_git).transpose()?.unwrap_or(false) {
                append_log(log, &format!("`{folder}` is a kept folder and has its files from before; those the repository has there are not used"));
            }
        } else {
            // First, so that whatever happens next the folder is known to be unused.
            std::fs::File::create(&unused)?;
            make(&keep, folder, shipped.as_deref(), sandbox)?;
            let with = if shipped.is_some() { "with the files the repository has there" } else { "empty" };
            append_log(log, &format!("`{folder}` is kept between deploys from now on; it starts {with}"));
        }
        let place = release.join(folder);
        if let Some(parent) = place.parent() {
            std::fs::create_dir_all(parent)?;
        }
        remove_dir(&place)?;
        std::os::unix::fs::symlink(&real, &place).with_context(|| format!("linking {}", place.display()))?;
    }
    Ok(())
}

/// Make the real folder, complete or not at all.
fn make(keep: &Path, folder: &str, files: Option<&Path>, sandbox: Option<&Sandbox>) -> Result<()> {
    let new = keep.join(NEW);
    private_dir(&new)?;
    if let Some(files) = files {
        // Links are copied as links.
        let out = std::process::Command::new("cp").arg("-RPp").arg(files.join(".")).arg(&new).output().context("running `cp`")?;
        if !out.status.success() {
            bail!("copying the files of `{folder}`: {}", String::from_utf8_lossy(&out.stderr).trim());
        }
        std::fs::set_permissions(&new, std::fs::Permissions::from_mode(0o700))?; // `cp` copied this too
    }
    if let Some(sb) = sandbox {
        hand_over(&new, sb.uid, sb.gid)?;
    }
    std::fs::rename(&new, keep.join(dir_name(folder))).with_context(|| format!("making the kept folder `{folder}`"))
}

/// After the build, which may do as it likes with the release: are the links still there? An app
/// would otherwise store its files in the release and lose them with the next deploy.
pub fn check(state: &AppState, project: i64, release: &Path, folders: &[String]) -> Result<()> {
    let keep = keep_dir(state, project)?;
    for folder in folders {
        // Root only compares what the link says and does not go there.
        if std::fs::read_link(release.join(folder)).ok() != Some(keep.join(dir_name(folder))) {
            bail!(
                "the build deleted or replaced `{folder}`, which is a kept folder. What the app stores there would be lost with the next deploy. \
                 Change the build so that it leaves this folder alone, or keep one that the build does not touch"
            );
        }
    }
    Ok(())
}

/// The real folders of a release that is about to run, for its list of writable places. One that is gone
/// is made again, empty: its owner deleted it, and then went back to a release that uses it.
pub async fn ready(state: &AppState, project: i64, folders: &[String]) -> Result<Vec<PathBuf>> {
    let keep = keep_dir(state, project)?;
    let mut ready = Vec::new();
    for folder in folders {
        let real = keep.join(dir_name(folder));
        if !real.is_dir() {
            let sandbox = state.runner.prepare_project(project).await?;
            std::fs::create_dir_all(&keep)?;
            std::fs::set_permissions(&keep, std::fs::Permissions::from_mode(0o711))?;
            make(&keep, folder, None, sandbox.as_ref())?;
        }
        let unused = unused_mark(&keep, folder);
        if unused.exists() {
            // If this did not last, the next deploy would take the app's files for shipped ones.
            std::fs::remove_file(&unused)?;
            std::fs::File::open(&keep)?.sync_all()?;
        }
        ready.push(real);
    }
    Ok(ready)
}

/// Every kept folder a project has on the disk, by name. For a backup too: see the top of this file
/// about what is inside.
pub fn folders(state: &AppState, project: &Project) -> Result<Vec<KeptFolder>> {
    let keep = keep_dir(state, project.id)?;
    let live = match project.current_deploy_id.map(|id| state.db.get_deploy(id)).transpose()?.flatten() {
        Some(deploy) => background::of_release(&deploy)?.keep,
        None => Vec::new(),
    };
    let entries = match std::fs::read_dir(&keep) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).with_context(|| format!("reading {}", keep.display())),
    };
    let mut found = Vec::new();
    for entry in entries {
        let name = entry?.file_name().to_string_lossy().into_owned();
        if !name.starts_with('+') {
            let path = name.replace('+', "/");
            found.push(KeptFolder { in_use: live.contains(&path), dir: keep.join(name), path });
        }
    }
    found.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(found)
}

/// How many bytes a folder takes up, or `None` if it has so many files that counting takes too long.
pub async fn size(dir: &Path) -> Option<u64> {
    let mut du = tokio::process::Command::new("du");
    du.arg("-skx").arg("--").arg(dir).env("LC_ALL", "C").stdin(std::process::Stdio::null()).kill_on_drop(true);
    let out = tokio::time::timeout(Duration::from_secs(5), du.output()).await.ok()?.ok()?;
    // It fails for a file that went away meanwhile, and still prints the sum.
    let kb: u64 = String::from_utf8_lossy(&out.stdout).split_whitespace().next()?.parse().ok()?;
    Some(kb * 1024)
}

/// Delete a kept folder that the live release does not use, with everything in it.
pub async fn delete(state: &AppState, project: i64, folder: &str) -> Result<()> {
    let lock = state.project_lock(project);
    let Ok(_guard) = lock.try_lock() else {
        bail!("a deploy, rollback or stop of this project is at work. Try again when it has ended");
    };
    let project = state.db.get_project(project)?.context("project not found")?;
    let found = folders(state, &project)?.into_iter().find(|f| f.path == folder).context("this project has no such kept folder")?;
    if found.in_use {
        bail!("the live version uses `{folder}`. Take it off the list of kept folders and deploy, then delete it");
    }
    tokio::task::spawn_blocking(move || remove_dir(&found.dir)).await?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::test_state;

    struct Case {
        state: AppState,
        project: i64,
        releases: i64,
    }

    impl Case {
        fn new() -> Self {
            let state = test_state();
            let project = state.db.create_project("api", "/r", "main").unwrap();
            Self { state, project, releases: 0 }
        }

        /// A new release with these files, and its kept folders put in place.
        fn release(&mut self, files: &[(&str, &str)], folders: &[&str]) -> Result<PathBuf> {
            self.releases += 1;
            let release = self.state.paths.release_dir(self.project, self.releases);
            private_dir(&release).unwrap();
            for (path, text) in files {
                let path = release.join(path);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                match text.strip_prefix("-> ") {
                    Some(target) => std::os::unix::fs::symlink(target, path).unwrap(),
                    None => std::fs::write(path, text).unwrap(),
                }
            }
            place(&self.state, self.project, &release, &list(folders), None, &self.log())?;
            Ok(release)
        }

        fn log(&self) -> PathBuf {
            self.state.paths.build_log(self.project, 1)
        }

        fn logged(&self) -> String {
            std::fs::read_to_string(self.log()).unwrap_or_default()
        }
    }

    fn list(folders: &[&str]) -> Vec<String> {
        folders.iter().map(|f| f.to_string()).collect()
    }

    fn read(path: PathBuf) -> String {
        std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
    }

    #[tokio::test]
    async fn files_last_from_release_to_release_and_shipped_ones_are_only_used_once() {
        let mut case = Case::new();
        let first = case.release(&[("data/seed", "1"), ("data/sub/x", "x"), ("index", "")], &["data", "public/media"]).unwrap();
        assert_eq!(read(first.join("data/seed")) + &read(first.join("data/sub/x")), "1x");
        assert!(case.logged().contains("`data` is kept between deploys from now on; it starts with the files the repository has there"));
        assert!(case.logged().contains("`public/media` is kept between deploys from now on; it starts empty"));
        let dirs = ready(&case.state, case.project, &list(&["data", "public/media"])).await.unwrap();
        std::fs::write(dirs[0].join("seed"), "changed by the app").unwrap();
        std::fs::write(first.join("public/media/photo"), "p").unwrap();

        let second = case.release(&[("data/seed", "2"), ("data/new", "n")], &["data", "public/media"]).unwrap();
        assert_eq!(read(second.join("data/seed")), "changed by the app");
        assert!(!second.join("data/new").exists());
        assert!(case.logged().contains("those the repository has there are not used"));
        assert_eq!(read(second.join("public/media/photo")), "p");
        assert_eq!(read(first.join("data/seed")), "changed by the app", "going back finds the same files");

        let mode = |dir: &Path| std::fs::metadata(dir).unwrap().permissions().mode() & 0o777;
        assert_eq!((mode(&dirs[0]), mode(dirs[0].parent().unwrap())), (0o700, 0o711));
    }

    #[tokio::test]
    async fn a_deploy_that_never_ran_does_not_settle_what_is_in_a_folder() {
        let mut case = Case::new();
        case.release(&[("data/seed", "wrong")], &["data"]).unwrap();
        // Its build failed. The next one brings the right file, and runs.
        let second = case.release(&[("data/seed", "right")], &["data"]).unwrap();
        assert_eq!(read(second.join("data/seed")), "right");
        ready(&case.state, case.project, &list(&["data"])).await.unwrap();
        let third = case.release(&[("data/seed", "later")], &["data"]).unwrap();
        assert_eq!(read(third.join("data/seed")), "right");
    }

    #[test]
    fn a_link_or_a_file_in_the_repository_is_refused_and_nothing_outside_is_touched() {
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret"), "s").unwrap();
        let to_outside = format!("-> {}", outside.path().display());
        let mut case = Case::new();
        for (files, folder, what) in [
            (vec![("data", to_outside.as_str())], "data", "`data` is a link"),
            (vec![("public", to_outside.as_str())], "public/media", "`public` is a link"),
            (vec![("data", "text")], "data", "`data` is a file"),
        ] {
            let why = case.release(&files, &[folder]).unwrap_err().to_string();
            assert!(why.contains(what), "{why}");
        }
        // A link inside of it is the app's business. It is kept as a link and not followed.
        let release = case.release(&[("data/out", to_outside.as_str())], &["data"]).unwrap();
        assert!(release.join("data/out").symlink_metadata().unwrap().is_symlink());
        assert_eq!(std::fs::read_dir(outside.path()).unwrap().count(), 1);
    }

    #[tokio::test]
    async fn a_build_that_replaces_a_kept_folder_is_noticed() {
        let mut case = Case::new();
        let release = case.release(&[("public/index", "")], &["public/media"]).unwrap();
        check(&case.state, case.project, &release, &list(&["public/media"])).unwrap();
        std::fs::remove_dir_all(release.join("public")).unwrap();
        let why = check(&case.state, case.project, &release, &list(&["public/media"])).unwrap_err().to_string();
        assert!(why.contains("`public/media`") && why.contains("lost with the next deploy"), "{why}");
        std::fs::create_dir_all(release.join("public/media")).unwrap();
        assert!(check(&case.state, case.project, &release, &list(&["public/media"])).is_err());
    }

    #[tokio::test]
    async fn a_folder_taken_off_the_list_stays_until_it_is_deleted_on_purpose() {
        let mut case = Case::new();
        case.release(&[], &["data", "up/loads"]).unwrap();
        let dirs = ready(&case.state, case.project, &list(&["data", "up/loads"])).await.unwrap();
        std::fs::write(dirs[1].join("big"), vec![1; 300_000]).unwrap();
        let (state, project) = (&case.state, case.project);
        let live = state.db.create_deploy(project, "main", "test").unwrap();
        state.db.set_deploy_plan(live, r#"{"stack":"x","install":null,"build":[],"run":{"kind":"static","dir":".","spa":false},"health":null,"background":{"keep":["data"]}}"#).unwrap();
        state.db.promote_deploy(project, live).unwrap();

        let listed = || folders(state, &state.db.get_project(project).unwrap().unwrap()).unwrap();
        assert_eq!(listed().iter().map(|f| (f.path.as_str(), f.in_use)).collect::<Vec<_>>(), [("data", true), ("up/loads", false)]);
        assert!((300_000..600_000).contains(&size(&listed()[1].dir).await.unwrap()));

        assert!(delete(state, project, "data").await.unwrap_err().to_string().contains("the live version uses `data`"));
        for other in ["../releases", "up+loads", "", "+new", "nope"] {
            assert!(delete(state, project, other).await.unwrap_err().to_string().contains("no such kept folder"), "{other}");
        }
        let lock = state.project_lock(project);
        let guard = lock.lock().await;
        assert!(delete(state, project, "up/loads").await.unwrap_err().to_string().contains("at work"));
        drop(guard);
        delete(state, project, "up/loads").await.unwrap();
        assert_eq!(listed().len(), 1);
        // A release that used it comes back: the folder does too, without the files.
        let again = ready(state, project, &list(&["up/loads"])).await.unwrap();
        assert_eq!(std::fs::read_dir(&again[0]).unwrap().count(), 0);
    }
}

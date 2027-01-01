//! Kept folders: what an app stores in `uploads` or `data` and must not lose with the next deploy.
//!
//! The real folders are in `projects/<id>/keep`, outside every release, and each release has a link
//! to them in the usual place. `keep` belongs to root, so a hosted app can change what is *in* its
//! folders, but not swap one for a link: systemd resolves the paths it makes writable as root.
//!
//! What is inside is the app's, and so is not to be trusted. Root counts it, and deletes it, without
//! following links. Whoever copies it has to do the same.

use crate::background;
use crate::deploy::KEEP_RELEASES;
use crate::state::AppState;
use anyhow::{Context, Result, bail};
use rhinoserve_core::models::Project;
use rhinoserve_run::Sandbox;
use rhinoserve_run::exec::{append_log, hand_over, has_dir, private_dir, remove_dir};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Being made. A name with a `+` in front can not be a folder's: see [`dir_name`].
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
///
/// A big folder takes a while to give away or delete. That happens off the async threads, which also
/// serve every site, and only inside the release: if the deploy is cancelled meanwhile the work goes on
/// without the project's lock, in a directory that is being deleted. The rest is a handful of renames,
/// with no point in between where a cancel could stop it.
pub async fn place(state: &AppState, project: &Project, release: &Path, folders: &[String], sandbox: Option<&Sandbox>, log: &Path) -> Result<()> {
    if folders.is_empty() {
        return Ok(());
    }
    let keep = keep_dir(state, project.id)?;
    std::fs::create_dir_all(&keep)?;
    std::fs::set_permissions(&keep, std::fs::Permissions::from_mode(0o711))?;
    let more_than_git = |dir: &Path| Ok::<_, std::io::Error>(std::fs::read_dir(dir)?.flatten().any(|e| !e.file_name().to_string_lossy().starts_with(".git")));
    let (mut plan, mut to_give, mut unwanted) = (Vec::new(), Vec::new(), Vec::new());
    for folder in folders {
        let (real, unused) = (keep.join(dir_name(folder)), unused_mark(&keep, folder));
        let (files, fill) = (shipped(release, folder)?, unused.exists() || !real.exists());
        match &files {
            Some(files) if fill => {
                std::fs::set_permissions(files, std::fs::Permissions::from_mode(0o700))?;
                to_give.push(files.clone());
            }
            Some(files) => {
                if more_than_git(files)? {
                    append_log(log, &format!("`{folder}` is a kept folder and has its files from before; those the repository has there are not used"));
                }
                unwanted.push(files.clone());
            }
            None => {}
        }
        plan.push((folder, real, unused, files, fill));
    }
    let user = sandbox.map(|sb| (sb.uid, sb.gid));
    tokio::task::spawn_blocking(move || {
        unwanted.iter().try_for_each(|dir| remove_dir(dir))?;
        user.map_or(Ok(()), |(uid, gid)| to_give.iter().try_for_each(|dir| hand_over(dir, uid, gid)))
    })
    .await??;

    let mut old = Vec::new();
    for (folder, real, unused, files, fill) in plan {
        if fill {
            // First, so that whatever happens next the folder is known to be unused.
            std::fs::File::create(&unused)?;
            if real.exists() {
                // Into the release, so that it goes away with that if this is cut short.
                let aside = (0..).map(|n| release.join(format!("+old{n}"))).find(|p| p.symlink_metadata().is_err()).context("no free name")?;
                std::fs::rename(&real, &aside).with_context(|| format!("replacing {}", real.display()))?;
                old.push(aside);
            }
            let with = if let Some(files) = &files {
                // Given to the project's user already, but nobody could enter the release it was in.
                std::fs::rename(files, &real).with_context(|| format!("moving the files of `{folder}` to {}", real.display()))?;
                "with the files the repository has there"
            } else {
                make_empty(&keep, folder, sandbox)?;
                "empty"
            };
            append_log(log, &format!("`{folder}` is kept between deploys from now on; it starts {with}"));
        }
        if let Some(own) = left_behind(state, project, folder) {
            append_log(log, &format!("warning: {own} Copy what you still need to {}", real.display()));
        }
        let place = release.join(folder);
        if let Some(parent) = place.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::os::unix::fs::symlink(&real, &place).with_context(|| format!("linking {}", place.display()))?;
    }
    tokio::task::spawn_blocking(move || old.iter().try_for_each(|dir| remove_dir(dir))).await?
}

/// Make the real folder, complete or not at all.
fn make_empty(keep: &Path, folder: &str, sandbox: Option<&Sandbox>) -> Result<()> {
    let new = keep.join(NEW);
    private_dir(&new)?;
    if let Some(sb) = sandbox {
        hand_over(&new, sb.uid, sb.gid)?;
    }
    std::fs::rename(&new, keep.join(dir_name(folder))).with_context(|| format!("making the kept folder `{folder}`"))
}

/// An app that stored files in this place before it was kept has them in its own version, and loses them
/// with it. What to tell the owner then, in whole sentences.
pub fn left_behind(state: &AppState, project: &Project, folder: &str) -> Option<String> {
    let current = project.current_deploy_id?;
    let release = state.paths.release_dir(project.id, current);
    has_dir(&release, folder).then(|| {
        format!(
            "Version {current} has a `{folder}` of its own, which may hold files that the app stored: {}. They are not copied, and are deleted with that version once {KEEP_RELEASES} newer ones have gone live.",
            release.join(folder).display()
        )
    })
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
            make_empty(&keep, folder, sandbox.as_ref())?;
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
    let Ok(guard) = lock.try_lock_owned() else {
        bail!("a deploy, rollback or stop of this project is at work. Try again when it has ended");
    };
    let project = state.db.get_project(project)?.context("project not found")?;
    let found = folders(state, &project)?.into_iter().find(|f| f.path == folder).context("this project has no such kept folder")?;
    if found.in_use {
        bail!("the live version uses `{folder}`. Take it off the list of kept folders and deploy, then delete it");
    }
    tokio::task::spawn_blocking(move || {
        let _guard = guard; // no release may start using it until this is over
        remove_dir(&found.dir)
    })
    .await?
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
        async fn release(&mut self, files: &[(&str, &str)], folders: &[&str]) -> Result<PathBuf> {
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
            let project = self.state.db.get_project(self.project).unwrap().unwrap();
            place(&self.state, &project, &release, &list(folders), Some(&me()), &self.log()).await?;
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

    /// Giving files to ourselves is allowed without being root, so that this step is tested too.
    fn me() -> Sandbox {
        use std::os::unix::fs::MetadataExt;
        let meta = tempfile::tempdir().unwrap().path().metadata().unwrap();
        Sandbox { user: "me".into(), uid: meta.uid(), gid: meta.gid(), home: PathBuf::new() }
    }

    fn read(path: PathBuf) -> String {
        std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
    }

    #[tokio::test]
    async fn files_last_from_release_to_release_and_shipped_ones_are_only_used_once() {
        let mut case = Case::new();
        let first = case.release(&[("data/seed", "1"), ("data/sub/x", "x"), ("index", "")], &["data", "public/media"]).await.unwrap();
        assert_eq!(read(first.join("data/seed")) + &read(first.join("data/sub/x")), "1x");
        assert!(case.logged().contains("`data` is kept between deploys from now on; it starts with the files the repository has there"));
        assert!(case.logged().contains("`public/media` is kept between deploys from now on; it starts empty"));
        let dirs = ready(&case.state, case.project, &list(&["data", "public/media"])).await.unwrap();
        std::fs::write(dirs[0].join("seed"), "changed by the app").unwrap();
        std::fs::write(first.join("public/media/photo"), "p").unwrap();

        let second = case.release(&[("data/seed", "2"), ("data/new", "n")], &["data", "public/media"]).await.unwrap();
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
        case.release(&[("data/seed", "wrong")], &["data"]).await.unwrap();
        // Its build failed. The next one brings the right file, and runs.
        let second = case.release(&[("data/seed", "right")], &["data"]).await.unwrap();
        assert_eq!(read(second.join("data/seed")), "right");
        ready(&case.state, case.project, &list(&["data"])).await.unwrap();
        let third = case.release(&[("data/seed", "later")], &["data"]).await.unwrap();
        assert_eq!(read(third.join("data/seed")), "right");
    }

    #[tokio::test]
    async fn a_link_or_a_file_in_the_repository_is_refused_and_nothing_outside_is_touched() {
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret"), "s").unwrap();
        let to_outside = format!("-> {}", outside.path().display());
        let mut case = Case::new();
        for (files, folder, what) in [
            (vec![("data", to_outside.as_str())], "data", "`data` is a link"),
            (vec![("public", to_outside.as_str())], "public/media", "`public` is a link"),
            (vec![("data", "text")], "data", "`data` is a file"),
        ] {
            let why = case.release(&files, &[folder]).await.unwrap_err().to_string();
            assert!(why.contains(what), "{why}");
        }
        // A link inside of it is the app's business. It is kept as a link and not followed.
        let release = case.release(&[("data/out", to_outside.as_str())], &["data"]).await.unwrap();
        assert!(release.join("data/out").symlink_metadata().unwrap().is_symlink());
        assert_eq!(std::fs::read_dir(outside.path()).unwrap().count(), 1);
    }

    #[tokio::test]
    async fn a_build_that_replaces_a_kept_folder_is_noticed() {
        let mut case = Case::new();
        let release = case.release(&[("public/index", "")], &["public/media"]).await.unwrap();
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
        case.release(&[], &["data", "up/loads"]).await.unwrap();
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

    #[tokio::test]
    async fn work_on_a_big_folder_leaves_the_async_threads_to_the_sites() {
        let mut case = Case::new();
        let names: Vec<String> = (0..300).map(|n| format!("data/{n}")).collect();
        let files: Vec<(&str, &str)> = names.iter().map(|n| (n.as_str(), "x")).collect();
        for what in ["filling it", "filling it again", "deleting what is not used"] {
            // There is one thread, as on a server with one CPU. It only gets to this task while `place` waits.
            let turns = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
            let count = turns.clone();
            let site = tokio::spawn(async move {
                loop {
                    count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    tokio::task::yield_now().await;
                }
            });
            case.release(&files, &["data"]).await.unwrap();
            site.abort();
            assert!(turns.load(std::sync::atomic::Ordering::Relaxed) > 0, "{what} held up everything else");
            if what == "filling it again" {
                ready(&case.state, case.project, &list(&["data"])).await.unwrap();
            }
        }
        let release = case.release(&files, &["data"]).await.unwrap();
        assert_eq!(std::fs::read_dir(release.join("data/")).unwrap().count(), 300);
        assert_eq!(std::fs::read_dir(&release).unwrap().count(), 1, "nothing that was put aside is left");
    }

    #[tokio::test]
    async fn an_app_that_already_stored_files_there_is_told_where_they_are() {
        let mut case = Case::new();
        let (state, p) = (case.state.clone(), case.project);
        let live = state.db.create_deploy(p, "main", "test").unwrap();
        state.db.promote_deploy(p, live).unwrap();
        let first = case.release(&[("data/app.db", "rows"), ("index", "")], &[]).await.unwrap();
        assert_eq!(first, state.paths.release_dir(p, live));
        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), first.join("uploads")).unwrap();

        case.release(&[], &["data", "uploads", "new"]).await.unwrap();
        let log = case.logged();
        let old = format!("Version {live} has a `data` of its own, which may hold files that the app stored: {}", first.join("data").display());
        assert!(log.contains(&old) && log.contains("once 3 newer ones have gone live") && log.contains("keep/data"), "{log}");
        assert!(!log.contains("has a `uploads` of its own") && !log.contains("has a `new` of its own"), "a link is not followed: {log}");
        assert_eq!(read(first.join("data/app.db")), "rows", "they stay where they are");
    }
}

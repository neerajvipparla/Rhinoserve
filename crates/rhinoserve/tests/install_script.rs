//! `scripts/install.sh`, run for real with stand-ins for everything that would touch the machine:
//! it "downloads" from a temporary directory and the program it starts only writes down that it ran.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

struct Machine(tempfile::TempDir);

impl Machine {
    fn new() -> Self {
        let m = Self(tempfile::tempdir().unwrap());
        for dir in ["tools", "tmp", "release"] {
            std::fs::create_dir(m.path(dir)).unwrap();
        }
        m.tool("id", "echo 0");
        m.tool("uname", "[ \"$1\" = -m ] && echo x86_64 || echo Linux");
        m.tool("sha256sum", "shasum -a 256 \"$1\" 2>/dev/null || /usr/bin/sha256sum \"$1\"");
        m.tool("curl", &format!("echo \"$*\" >>{0}/curl.log; while [ $# -gt 1 ]; do [ \"$1\" = --output ] && out=$2; shift; done; cp \"{0}/release/${{1##*/}}\" \"$out\"", m.0.path().display()));
        m.write_program("release/rhinoserve", &format!("echo \"$*\" >>{}/installed.log", m.0.path().display()));
        let archive = m.path("release").join(ARCHIVE);
        assert!(Command::new("tar").arg("-czf").arg(&archive).arg("-C").arg(m.path("release")).arg("rhinoserve").status().unwrap().success());
        let sum = Command::new(m.path("tools/sha256sum")).arg(&archive).output().unwrap();
        let sum = String::from_utf8(sum.stdout).unwrap();
        std::fs::write(m.path("release/SHA256SUMS"), format!("{}  {ARCHIVE}\n", &sum[..64])).unwrap();
        m
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.path().join(name)
    }

    fn write_program(&self, name: &str, body: &str) {
        std::fs::write(self.path(name), format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(self.path(name), std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn tool(&self, name: &str, body: &str) {
        self.write_program(&format!("tools/{name}"), body);
    }

    /// Like `curl | sh -s -- <args>`: the script arrives on standard input.
    fn pipe(&self, script: &[u8], args: &[&str]) -> Output {
        let file = self.path("script");
        std::fs::write(&file, script).unwrap();
        Command::new("sh")
            .arg("-s")
            .arg("--")
            .args(args)
            .env_clear()
            .env("PATH", format!("{}:/usr/bin:/bin", self.path("tools").display()))
            .env("TMPDIR", self.path("tmp"))
            .stdin(Stdio::from(std::fs::File::open(&file).unwrap()))
            .output()
            .unwrap()
    }

    fn log(&self, name: &str) -> String {
        std::fs::read_to_string(self.path(name)).unwrap_or_default()
    }
}

const ARCHIVE: &str = "rhinoserve-x86_64-unknown-linux-musl.tar.gz";

fn script() -> Vec<u8> {
    std::fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/install.sh")).unwrap()
}

#[test]
fn it_downloads_checks_and_runs_the_installer_with_the_options_given() {
    let m = Machine::new();
    let out = m.pipe(&script(), &["--swap", "2G"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(m.log("installed.log"), "install --swap 2G\n");
    assert_eq!(std::fs::read_dir(m.path("tmp")).unwrap().count(), 0, "cleans up after itself");
    for line in m.log("curl.log").lines() {
        assert!(line.starts_with("-q ") && line.contains("--proto =https") && line.contains("https://github.com/neerajvipparla/rhinoserve/releases/latest/download/"), "{line}");
    }
}

#[test]
fn a_download_cut_off_anywhere_does_nothing() {
    let m = Machine::new();
    let script = script();
    let body = script.iter().rposition(|b| !b.is_ascii_whitespace()).unwrap(); // the last character that counts
    // Every cut near the end, where the function is called, and a sample of the rest.
    for end in (0..body).filter(|end| body - end < 60 || end % 37 == 0) {
        m.pipe(&script[..end], &[]);
        assert!(m.log("curl.log").is_empty() && m.log("installed.log").is_empty(), "cut at {end}: {:?}", String::from_utf8_lossy(&script[end.saturating_sub(40)..end]));
    }
}

#[test]
fn a_file_that_does_not_match_its_checksum_is_never_run() {
    let m = Machine::new();
    for sums in [format!("{}  {ARCHIVE}\n", "0".repeat(64)), format!("{}  other.tar.gz\n", "0".repeat(64)), String::new()] {
        std::fs::write(m.path("release/SHA256SUMS"), sums).unwrap();
        let out = m.pipe(&script(), &[]);
        assert!(!out.status.success() && String::from_utf8_lossy(&out.stderr).contains("checksum"));
        assert_eq!(m.log("installed.log"), "");
        assert_eq!(std::fs::read_dir(m.path("tmp")).unwrap().count(), 0);
    }
}

#[test]
fn it_explains_what_is_wrong_with_the_machine() {
    for (tool, body, says) in [("id", "echo 1000", "sudo"), ("uname", "[ \"$1\" = -m ] && echo riscv64 || echo Linux", "riscv64"), ("uname", "echo Darwin", "Darwin"), ("curl", "exit 22", "could not download")] {
        let m = Machine::new();
        m.tool(tool, body);
        let out = m.pipe(&script(), &[]);
        let err = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(!out.status.success() && err.contains(says), "{tool}: {err}");
        assert_eq!(m.log("installed.log"), "");
    }
}

#[test]
fn the_documented_way_to_choose_a_version_gets_past_sudo() {
    let m = Machine::new();
    // Like the real one, it keeps only the variables named after it.
    m.tool("sudo", "exec env -i PATH=\"$PATH\" TMPDIR=\"$TMPDIR\" \"$@\"");
    std::fs::write(m.path("script"), script()).unwrap();
    let text = String::from_utf8(script()).unwrap();
    let documented = text.lines().find_map(|l| l.strip_prefix("#   curl ")?.split_once("| ").map(|(_, c)| c).filter(|c| c.contains("RHINOSERVE_VERSION"))).expect("the script's own help shows how");
    let out = Command::new("sh").arg("-c").arg(format!("cat \"$0\" | {documented}")).arg(m.path("script")).env_clear().env("PATH", format!("{}:/usr/bin:/bin", m.path("tools").display())).env("TMPDIR", m.path("tmp")).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(!m.log("curl.log").is_empty() && m.log("curl.log").lines().all(|l| l.contains("/releases/download/v0.1.0/")), "{}", m.log("curl.log"));
}

/// The shell commands of the release workflow's last step, run with a stand-in for `gh`.
#[test]
fn a_pre_release_is_marked_as_one_so_that_it_is_never_the_newest() {
    let m = Machine::new();
    m.tool("gh", &format!("echo \"$*\" >>{}", m.path("gh.log").display()));
    let workflow = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.github/workflows/release.yml")).unwrap();
    let step = workflow.split("- run: ").find(|s| s.contains("gh release create")).unwrap();
    let step: String = step.trim_start_matches('|').lines().take_while(|l| !l.trim_start().starts_with("env:")).map(|l| format!("{}\n", l.trim())).collect();
    for (tag, marked) in [("v1.0.0", false), ("v1.0.0-rc.1", true)] {
        let status = Command::new("sh").args(["-e", "-c", &step]).env_clear().env("PATH", format!("{}:/usr/bin:/bin", m.path("tools").display())).env("GITHUB_REF_NAME", tag).status().unwrap();
        let call = m.log("gh.log").lines().last().unwrap().to_string();
        assert!(status.success() && call.starts_with(&format!("release create {tag} ")) && call.contains(" --draft "), "{call}");
        assert_eq!(call.contains(" --prerelease "), marked, "{call}");
    }
}

//! SSH keys for projects, and the host keys that say a Git server is the one it claims to be.

use anyhow::{Result, anyhow};
use base64::Engine;
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD};
use ring::rand::SecureRandom;
use ring::signature::KeyPair;

/// `known_hosts` lines of GitHub, GitLab and Bitbucket, from their own pages.
pub const PUBLISHED: &str = include_str!("known_hosts");

/// A new Ed25519 key: the private half the way OpenSSH stores it, and the line to add where the
/// repository is hosted. Made here and not by `ssh-keygen`, which would write it to the disk.
pub fn generate_key(comment: &str) -> Result<(String, String)> {
    let rng = ring::rand::SystemRandom::new();
    let fail = |_| anyhow!("no random numbers from the operating system");
    let (mut seed, mut check) = ([0u8; 32], [0u8; 4]);
    rng.fill(&mut seed).map_err(fail)?;
    rng.fill(&mut check).map_err(fail)?;
    let pair = ring::signature::Ed25519KeyPair::from_seed_unchecked(&seed).map_err(|e| anyhow!("making a key: {e}"))?;
    let public = pair.public_key().as_ref();

    // https://github.com/openssh/openssh-portable/blob/master/PROTOCOL.key
    fn put(out: &mut Vec<u8>, bytes: &[u8]) {
        out.extend((bytes.len() as u32).to_be_bytes());
        out.extend(bytes);
    }
    let mut public_blob = Vec::new();
    put(&mut public_blob, b"ssh-ed25519");
    put(&mut public_blob, public);

    let mut secret = [check, check].concat();
    put(&mut secret, b"ssh-ed25519");
    put(&mut secret, public);
    put(&mut secret, &[&seed, public].concat());
    put(&mut secret, comment.as_bytes());
    for i in 1.. {
        if secret.len().is_multiple_of(8) {
            break;
        }
        secret.push(i);
    }

    let mut file = b"openssh-key-v1\0".to_vec();
    put(&mut file, b"none"); // cipher
    put(&mut file, b"none"); // key derivation
    put(&mut file, b"");
    file.extend(1u32.to_be_bytes());
    put(&mut file, &public_blob);
    put(&mut file, &secret);

    let mut private = "-----BEGIN OPENSSH PRIVATE KEY-----\n".to_string();
    let body = STANDARD.encode(file);
    for line in body.as_bytes().chunks(70) {
        private.extend(line.iter().map(|b| *b as char));
        private.push('\n');
    }
    private.push_str("-----END OPENSSH PRIVATE KEY-----\n");
    Ok((private, format!("ssh-ed25519 {} {comment}", STANDARD.encode(public_blob))))
}

/// The host (and port) an SSH repository address connects to. `None`: it is not an SSH address, or one
/// that Git may read in another way than this does. Git finds a port inside brackets and behind `%3A`
/// too, and a host whose name we get wrong is one whose key is never checked.
pub fn address(url: &str) -> Option<(String, u16)> {
    let plain = |host: &str| !host.is_empty() && host.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b));
    // Git also looks for a host in brackets behind the first slash, and goes there instead.
    let bracket_in_path = |path: Option<&str>| path.is_some_and(|p| p.contains("@["));
    if let Some(rest) = url.strip_prefix("ssh://") {
        let authority = rest.split('/').next().filter(|a| !a.contains('%') && !bracket_in_path(rest.get(a.len()..)))?;
        let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
        if let Some(v6) = host.strip_prefix('[') {
            let (host, port) = v6.split_once(']').filter(|(host, _)| host.parse::<std::net::Ipv6Addr>().is_ok())?;
            return Some((host.to_lowercase(), port.strip_prefix(':').map_or(Some(22), |p| p.parse().ok())?));
        }
        let (host, port) = match host.split_once(':') {
            Some((host, port)) => (host, port.parse().ok()?),
            None => (host, 22),
        };
        return plain(host).then(|| (host.to_lowercase(), port));
    }
    if url.contains("://") || url.starts_with('/') {
        return None;
    }
    // git@host:path
    let (user_host, _) = url.split_once(':').filter(|(_, path)| !bracket_in_path(Some(path)))?;
    let host = user_host.rsplit_once('@').map_or(user_host, |(_, h)| h);
    plain(host).then(|| (host.to_lowercase(), 22))
}

/// The SSH address of a repository that was given as a web address, for the hosts where we know it.
pub fn from_web_address(url: &str) -> Option<String> {
    let (host, path) = url.strip_prefix("https://")?.split_once('/')?;
    let path = path.trim_end_matches('/').trim_end_matches(".git");
    (["github.com", "gitlab.com", "bitbucket.org"].contains(&host) && path.split('/').filter(|p| !p.is_empty()).count() >= 2)
        .then(|| format!("git@{host}:{path}.git"))
}

/// How `known_hosts` names a host.
pub fn known_name(host: &str, port: u16) -> String {
    if port == 22 { host.to_string() } else { format!("[{host}]:{port}") }
}

/// The lines that hold a key of this host (see [`known_name`]).
pub fn lines_for<'a>(lines: &'a str, name: &'a str) -> impl Iterator<Item = &'a str> {
    lines.lines().filter(move |l| !l.starts_with(['#', '@']) && l.split(' ').next().is_some_and(|names| names.split(',').any(|n| n == name)))
}

/// Is this a line `ssh` could have written: a host, a kind of key and the key?
pub fn is_host_line(line: &str) -> bool {
    line.len() < 4096 && !line.starts_with(['#', '@', '|']) && !line.contains(|c: char| c.is_control()) && fingerprint(line).is_some()
}

/// The fingerprint of the key in a `known_hosts` line, the way `ssh` and the hosts' own pages show it.
pub fn fingerprint(line: &str) -> Option<String> {
    let mut words = line.split(' ').skip(1);
    let kind = words.next()?;
    let blob = STANDARD.decode(words.next()?).ok()?;
    // The key names its own kind first, so this is a key and not just any base64.
    (blob.get(4..4 + kind.len())? == kind.as_bytes()).then_some(())?;
    let hash = ring::digest::digest(&ring::digest::SHA256, &blob);
    Some(format!("SHA256:{}", STANDARD_NO_PAD.encode(hash)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_key_is_one_openssh_can_read_and_both_halves_belong_together() {
        use std::os::unix::fs::PermissionsExt;
        let (private, public) = generate_key("rhinoserve-7").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("key");
        std::fs::write(&file, &private).unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
        let out = std::process::Command::new("ssh-keygen").arg("-yf").arg(&file).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), public);
        assert!(public.ends_with(" rhinoserve-7"));
        assert_ne!(generate_key("rhinoserve-7").unwrap().1, public, "every key is new");
    }

    #[test]
    fn the_host_of_an_ssh_address_is_found_and_nothing_else_is_taken_for_one() {
        for (url, host, port) in [
            ("git@github.com:a/b.git", "github.com", 22),
            ("ssh://git@GitHub.com/a/b.git", "github.com", 22),
            ("ssh://git@git.example.com:2222/a/b", "git.example.com", 2222),
            ("ssh://git@[::1]:2222/a", "::1", 2222),
            ("ssh://[fe80::1]/a", "fe80::1", 22),
        ] {
            assert_eq!(address(url), Some((host.to_string(), port)), "{url}");
        }
        for url in ["https://github.com/a/b.git", "/srv/repos/a:b", "file:///srv/a", "git://host/a", "", "ssh://host:99999/a"] {
            assert_eq!(address(url), None, "{url}");
        }
        // Git connects to port 2222 of git.example.com for the first four, and to another host for the last.
        for url in ["git@[git.example.com:2222]:a", "ssh://git@[git.example.com:2222]/a", "ssh://git@git.example.com%3A2222/a", "ssh://git@git.example.com%3a2222/a", "ssh://git@git.example.com:/a", "ssh://git@good.example/x@[git.example.com]/a", "ssh://git@good.example/@[git.example.com:2222]/a", "git@good.example:x@[git.example.com]:a", "git@:a", "ssh://git@/a", "ssh://git@other.example%2F@git.example.com/a"] {
            assert_eq!(address(url), None, "{url}");
            assert!(crate::util::validate_repo_url(url).unwrap_err().contains("ssh://git@host:2222/owner/repo.git"), "{url}");
        }
    }

    #[test]
    fn a_web_address_is_turned_into_the_ssh_one_where_we_know_how() {
        assert_eq!(from_web_address("https://github.com/you/app").as_deref(), Some("git@github.com:you/app.git"));
        assert_eq!(from_web_address("https://gitlab.com/group/sub/app.git").as_deref(), Some("git@gitlab.com:group/sub/app.git"));
        for url in ["https://git.example.com/you/app", "https://github.com/you", "http://github.com/you/app", "git@github.com:you/app.git"] {
            assert_eq!(from_web_address(url), None, "{url}");
        }
    }

    #[test]
    fn the_shipped_host_keys_have_the_fingerprints_the_hosts_publish() {
        // Typed from the pages named in the file, not worked out from it.
        for (host, prints) in [
            ("github.com", ["+DiY3wvvV6TuJJhbpZisF/zLDA0zPMSvHdkr4UvCOqU", "p2QAMXNIC1TJYWeIOttrVc98/R1BUFWu3/LiyKgUfQM", "uNiVztksCsDhcc0u9e8BujQXVUpKZIDTMczCvj3tD2s"]),
            ("gitlab.com", ["eUXGGm1YGsMAS7vkcx6JOJdOGHPem5gQp4taiCfCLB8", "HbW3g8zUjNSksFbqTiUWPWg2Bq1x8xdGUrliXFzSnUw", "ROQFvPThGrW4RuWLoL9tq9I9zJ42fK4XywyRtbOz/EQ"]),
            ("bitbucket.org", ["ybgmFkzwOSotHTHLJgHO0QN8L0xErw6vd0VhFA9m3SM", "FC73VB6C4OQLSCrjEayhMp9UMxS97caD/Yyi2bhW/J0", "46OSHA1Rmj8E8ERTC6xkNcmGOw9oFxYr0WF6zWW8l1E"]),
        ] {
            let mut found: Vec<_> = lines_for(PUBLISHED, host).map(|l| fingerprint(l).unwrap()).collect();
            let mut expected: Vec<_> = prints.iter().map(|p| format!("SHA256:{p}")).collect();
            found.sort();
            expected.sort();
            assert_eq!(found, expected, "{host}");
        }
        assert_eq!(lines_for(PUBLISHED, "[ssh.github.com]:443").count(), 3);
        assert_eq!(lines_for(PUBLISHED, "hub.com").count(), 0);
    }

    #[test]
    fn only_a_plain_host_key_line_is_kept() {
        let key = lines_for(PUBLISHED, "github.com").next().unwrap().split_once(' ').unwrap().1;
        assert!(is_host_line(&format!("[git.example.com]:2222 {key}")));
        for bad in [
            format!("@cert-authority * {key}"),
            format!("|1|aGVsbG8=|aGVsbG8= {key}"),
            format!("# host {key}"),
            "host ssh-ed25519 aGVsbG8gd29ybGQ=".to_string(),
            "host ssh-ed25519".to_string(),
            String::new(),
        ] {
            assert!(!is_host_line(&bad), "{bad}");
        }
    }
}

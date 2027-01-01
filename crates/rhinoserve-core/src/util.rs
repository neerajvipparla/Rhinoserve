use std::time::{SystemTime, UNIX_EPOCH};

pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Unix seconds -> `YYYY-MM-DD HH:MM:SS UTC`.
pub fn fmt_ts(ts: i64) -> String {
    let days = ts.div_euclid(86_400);
    let secs = ts.rem_euclid(86_400);
    // Civil-from-days (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02} UTC",
        secs / 3600,
        (secs % 3600) / 60,
        secs % 60
    )
}

/// Project names become hostnames later, so keep them DNS-label shaped.
pub fn validate_name(name: &str) -> Result<(), &'static str> {
    let ok = !name.is_empty()
        && name.len() <= 40
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !name.starts_with('-')
        && !name.ends_with('-');
    if ok {
        Ok(())
    } else {
        Err("the name must be 1 to 40 lowercase letters, digits and dashes, and not start or end with a dash")
    }
}

pub fn validate_branch(branch: &str) -> Result<(), &'static str> {
    let ok = !branch.is_empty()
        && branch.len() <= 200
        && !branch.starts_with('-')
        && !branch.starts_with('/')
        && !branch.ends_with('/')
        && !branch.contains("..")
        && !branch.contains("//")
        && branch
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'/'));
    if ok {
        Ok(())
    } else {
        Err("that is not a branch name. Use the name as Git shows it, such as main or feature/login")
    }
}

/// The largest file [`read_regular`] reads. Manifests and lock files are far smaller, and parsed they
/// take many times this in memory.
const MAX_READ: u64 = 2 << 20;

/// Read a small file a repository controls, refusing symlinks. Releases are extracted from untrusted
/// git content, and rhinoserve reads `package.json` etc. with its own privileges: a symlink to
/// `/etc/shadow` must not be followed (a TOML parse error would even echo the content), a pipe would
/// never end, and an endless file would take all memory.
pub fn read_regular(path: &std::path::Path) -> std::io::Result<String> {
    use std::io::Read;
    let refuse = |why: &str| {
        let name = path.file_name().map_or_else(|| path.display().to_string(), |n| n.to_string_lossy().into_owned());
        std::io::Error::other(format!("{name} {why}"))
    };
    if !std::fs::symlink_metadata(path)?.is_file() {
        return Err(refuse("must be a regular file (not a symlink)"));
    }
    let mut text = String::new();
    std::fs::File::open(path)?.take(MAX_READ + 1).read_to_string(&mut text)?;
    if text.len() as u64 > MAX_READ {
        return Err(refuse(&format!("is larger than {} MB, which is more than Rhino Serve reads", MAX_READ >> 20)));
    }
    Ok(text)
}

/// `scheme`, `user:password` (if any), and the rest of a `scheme://` URL.
fn split_userinfo(url: &str) -> Option<(&str, Option<&str>, &str)> {
    let (scheme, rest) = url.split_once("://")?;
    let authority = &rest[..rest.find(['/', '?', '#']).unwrap_or(rest.len())];
    let at = authority.rfind('@').or_else(|| {
        // A password with a slash in it, `bob:s3/cret@host`: what looks like a port is not a number.
        let (_, port) = authority.split_once(':')?;
        if port.bytes().all(|b| b.is_ascii_digit()) { None } else { rest.rfind('@') }
    });
    Some(match at {
        Some(at) => (scheme, Some(&rest[..at]), &rest[at + 1..]),
        None => (scheme, None, rest),
    })
}

/// Strip `user:password@` from a URL so credentials never reach a log line or a page. The user
/// name of an SSH address (`ssh://git@host`) is not a secret and stays.
pub fn redact_url(url: &str) -> String {
    match split_userinfo(url) {
        // `ends_with`: in running text a quote can stand before the address.
        Some((scheme, Some(user), rest)) if !scheme.ends_with("ssh") || user.contains(':') => format!("{scheme}://***@{rest}"),
        _ => url.to_string(),
    }
}

/// [`redact_url`] for every address in a text, such as a message from git.
pub fn redact_urls(text: &str) -> String {
    text.split_inclusive(char::is_whitespace).map(redact_url).collect()
}

/// Lowercase a hostname and validate it as DNS labels (no wildcards, ports or trailing dot).
pub fn normalize_domain(input: &str) -> Result<String, String> {
    let d = input.trim().trim_end_matches('.').to_ascii_lowercase();
    let label_ok = |l: &str| {
        !l.is_empty()
            && l.len() <= 63
            && !l.starts_with('-')
            && !l.ends_with('-')
            && l.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    };
    if d.is_empty() || d.len() > 253 || !d.split('.').all(label_ok) {
        return Err(format!("`{}` is not a valid domain name. Use one like app.example.com, without https:// and without a path", input.trim()));
    }
    Ok(d)
}

/// Accepts https/http/ssh/git URLs, scp-style `git@host:path`, `file://` URLs and absolute
/// local paths. Rejects leading `-` (option injection) and git's `ext::` style transports.
pub fn validate_repo_url(url: &str) -> Result<(), &'static str> {
    let url = url.trim();
    if url.is_empty() || url.len() > 500 || url.starts_with('-') || url.contains("::") {
        return Err("that is not a repository address. Use one like https://github.com/you/app.git");
    }
    if url.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err("the repository address must not contain spaces");
    }
    if (url.starts_with("ssh://") || url.starts_with("git@")) && crate::ssh::address(url).is_none() {
        return Err("write an SSH address as git@host:owner/repo.git, or with a port as ssh://git@host:2222/owner/repo.git");
    }
    // A password here would end up in git's configuration, in process lists and in logs. A bare
    // user name in front of an https host is usually a token, so that is refused too; and so is a
    // port that is not a number, which is what a password with a slash in it looks like.
    if let Some((scheme, user, rest)) = split_userinfo(url) {
        let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
        let odd_port = authority.split_once(':').is_some_and(|(_, port)| !port.bytes().all(|b| b.is_ascii_digit()));
        if user.is_some_and(|u| scheme != "ssh" || u.contains(':')) || (scheme != "file" && odd_port) {
            return Err("the repository address must not contain a password or token. For a private repository use its SSH address, \
                        git@host:owner/repo.git, and create a key for it on the project page");
        }
    }
    let ok = ["https://", "http://", "ssh://", "git://", "file://", "/"]
        .iter()
        .any(|p| url.starts_with(p))
        || url.starts_with("git@");
    if ok {
        Ok(())
    } else {
        Err("the repository address must start with https:// or git@, such as git@github.com:you/app.git, or be a full path on this server")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_timestamps() {
        assert_eq!(fmt_ts(0), "1970-01-01 00:00:00 UTC");
        assert_eq!(fmt_ts(1_700_000_000), "2023-11-14 22:13:20 UTC");
        assert_eq!(fmt_ts(951_782_400), "2000-02-29 00:00:00 UTC");
    }

    #[test]
    fn read_regular_refuses_symlinks_and_directories() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real.txt");
        std::fs::write(&real, "hello").unwrap();
        assert_eq!(read_regular(&real).unwrap(), "hello");

        let link = dir.path().join("link.txt");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let err = read_regular(&link).unwrap_err().to_string();
        assert!(err.contains("regular file"), "{err}");
        assert!(read_regular(dir.path()).is_err());
        // A file with a hole: large to read, and nothing on the disk.
        std::fs::File::create(&real).unwrap().set_len(MAX_READ + 1).unwrap();
        assert!(read_regular(&real).unwrap_err().to_string().contains("larger than 2 MB"));
        assert_eq!(read_regular(&dir.path().join("missing")).unwrap_err().kind(), std::io::ErrorKind::NotFound);
    }

    #[test]
    fn redacts_url_credentials() {
        assert_eq!(redact_url("https://bob:s3cret@github.com/a/b.git"), "https://***@github.com/a/b.git");
        assert_eq!(redact_url("https://token@github.com"), "https://***@github.com");
        assert_eq!(redact_url("https://github.com/a/b.git"), "https://github.com/a/b.git");
        assert_eq!(redact_url("git@github.com:a/b.git"), "git@github.com:a/b.git");
        assert_eq!(redact_url("/srv/repo"), "/srv/repo");
        assert!(!redact_url("ssh://u:p@h/x").contains(":p@"));
        assert_eq!(redact_url("ssh://git@h/x"), "ssh://git@h/x", "an SSH user name is not a secret");
        assert_eq!(redact_url("https://u:p@ss@h/x@y"), "https://***@h/x@y");
        assert_eq!(redact_url("https://u:p@h?x=1"), "https://***@h?x=1");
        assert_eq!(redact_url("https://bob:s3/cret@h/a"), "https://***@h/a", "a slash in the password");
        assert_eq!(redact_url("https://h:8443/a@b"), "https://h:8443/a@b");
    }

    #[test]
    fn addresses_are_redacted_inside_a_message() {
        for (text, want) in [
            ("fatal: could not read Password for 'http://ghp_x@h:80': terminal prompts disabled\n", "fatal: could not read Password for 'http://***@h:80': terminal prompts disabled\n"),
            ("fatal: unable to access 'https://bob:s3/cret@h/a/': URL rejected", "fatal: unable to access 'https://***@h/a/': URL rejected"),
            ("a https://u:p'q@h/x b\thttps://t@h\n\n", "a https://***@h/x b\thttps://***@h\n\n"),
            ("From ssh://git@h/x\n * branch main -> main", "From ssh://git@h/x\n * branch main -> main"),
            ("cloning 'ssh://git@h/x'", "cloning 'ssh://git@h/x'"),
            ("mail me@h about http://h/a", "mail me@h about http://h/a"),
            ("", ""),
        ] {
            assert_eq!(redact_urls(text), want);
        }
    }

    #[test]
    fn repository_addresses_with_credentials_are_refused_and_say_what_to_use() {
        for bad in [
            "https://bob:s3cret@github.com/a/b.git",
            "https://ghp_token@github.com/a/b.git",
            "https://:s3cret@github.com/a/b",
            "https://bob:@github.com/a/b",
            "http://bob:s3cret@h:8080/a",
            "https://bob:s3%40cret@github.com/a/b",
            "https://bob:s3/cret@github.com/a/b",
            "https://bob:s3cret@github.com",
            "ssh://git:s3cret@github.com/a/b",
            "git://bob:s3cret@h/a",
        ] {
            let err = validate_repo_url(bad).expect_err(bad);
            assert!(err.contains("git@host:owner/repo.git") && !err.contains("s3cret"), "{bad}: {err}");
        }
        for good in [
            "git@github.com:a/b.git",
            "ssh://git@github.com/a/b.git",
            "ssh://git@github.com:2222/a/b.git",
            "https://github.com/a/b.git",
            "https://git.example.com:8443/a/b.git",
            "https://github.com/a/b@c",
            "file:///srv/a@b",
            "/srv/a@b",
        ] {
            assert!(validate_repo_url(good).is_ok(), "{good}");
        }
    }

    #[test]
    fn normalizes_domains() {
        assert_eq!(normalize_domain(" API.Example.com. ").unwrap(), "api.example.com");
        assert_eq!(normalize_domain("my-app.localhost").unwrap(), "my-app.localhost");
        for bad in ["", "a b.com", "-a.com", "a..com", "*.example.com", "a.com:80", "a_b.com", "http://a.com"] {
            assert!(normalize_domain(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn validates_inputs() {
        assert!(validate_name("my-api").is_ok());
        assert!(validate_name("My_Api").is_err());
        assert!(validate_name("-x").is_err());
        assert!(validate_branch("feature/login-2").is_ok());
        assert!(validate_branch("--upload-pack=x").is_err());
        assert!(validate_branch("a..b").is_err());
        assert!(validate_repo_url("https://github.com/a/b.git").is_ok());
        assert!(validate_repo_url("git@github.com:a/b.git").is_ok());
        assert!(validate_repo_url("/tmp/repo").is_ok());
        assert!(validate_repo_url("ext::sh -c evil").is_err());
        assert!(validate_repo_url("--upload-pack=evil").is_err());
    }
}

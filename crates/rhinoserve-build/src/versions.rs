//! From what a repository writes down (`^20.9 || >=22`, `>=3.11,<3.14`, `lts/iron`) to one exact version.
//!
//! npm's ranges, Python's specifiers and Poetry's mix of the two use different signs for different
//! things, so one parser reads them all. Only finished releases are ever picked for a range.

use crate::tools::Want;
use anyhow::{Result, anyhow, bail};

/// What a repo that names no version gets, and what a range is filled with when it allows it: the
/// version most packages have ready-made downloads for. Node 24 is a long-term version until April
/// 2028. Node 26 is the newer one, but needs a system library (`libatomic1`) that a fresh Debian 12
/// or Ubuntu 24.04 does not have. Python packages that were pinned a while ago have no files for 3.14.
const NODE_DEFAULT: &str = "24";
const PYTHON_DEFAULT: &str = "3.13";

/// Node's long-term versions by the names `.nvmrc` uses for them, oldest first.
const NODE_LTS: [(&str, &str); 12] = [
    ("argon", "4"),
    ("boron", "6"),
    ("carbon", "8"),
    ("dubnium", "10"),
    ("erbium", "12"),
    ("fermium", "14"),
    ("gallium", "16"),
    ("hydrogen", "18"),
    ("iron", "20"),
    ("jod", "22"),
    ("krypton", "24"),
    ("lithium", "26"),
];

/// The newest version there is, whatever it is.
pub(crate) const LATEST: &str = "latest";
/// No preference.
pub(crate) const ANY: &str = "*";

type Version = [u64; 3];

/// `.nvmrc` and `.node-version` also take names: `lts/iron`, `lts/*`, `node`.
pub(crate) fn node_alias(text: &str) -> Option<&'static str> {
    let text = text.to_ascii_lowercase();
    if matches!(text.as_str(), "node" | "current" | "latest" | "stable") {
        return Some(LATEST);
    }
    match text.strip_prefix("lts")?.trim_start_matches(['/', '-']) {
        "" | "*" => NODE_LTS.last().map(|(_, major)| *major),
        name => NODE_LTS.iter().find(|(n, _)| *n == name).map(|(_, major)| *major),
    }
}

/// A finished release: two or three numbers and nothing else (Go 1.20 and older leave out a `.0`).
pub fn stable(version: &str) -> Option<Version> {
    let numbers: Vec<u64> = version.split('.').map(|p| p.parse().ok()).collect::<Option<_>>()?;
    match numbers[..] {
        [a, b] => Some([a, b, 0]),
        [a, b, c] => Some([a, b, c]),
        _ => None,
    }
}

/// From `.0` (included) to `.1` (not included), or everything outside that.
struct Bound {
    from: Version,
    to: Version,
    outside: bool,
}

const END: Version = [u64::MAX; 3];

/// The start of the next version, counting at `place`: `1.2.3` at place 1 gives `1.3.0`.
fn next(v: Version, place: usize) -> Version {
    let mut up = [0; 3];
    up[..=place].copy_from_slice(&v[..=place]);
    up[place] += 1;
    up
}

/// `python` reads `<=3.12` as Python does: nothing after 3.12.0. For npm `<=20` includes all of 20.
fn bound(sign: &str, text: &str, python: bool) -> Option<Bound> {
    let text = text.trim_start_matches(['v', '=']);
    let (mut numbers, mut wildcard) = (Vec::new(), false);
    for part in text.split('.').take(3) {
        if matches!(part, "x" | "X" | "*") {
            wildcard = true;
            break;
        }
        let digits = part.find(|c: char| !c.is_ascii_digit()).unwrap_or(part.len());
        numbers.push(u64::from(part[..digits].parse::<u32>().ok()?));
        if digits < part.len() {
            break; // `3.13.0rc1`, `18.0.0-beta.1`: only the numbers count
        }
    }
    let mut v = [0; 3];
    v[..numbers.len()].copy_from_slice(&numbers);
    let Some(last) = numbers.len().checked_sub(1) else {
        return (wildcard && sign.is_empty()).then_some(Bound { from: v, to: END, outside: false });
    };
    let after = if python { next(v, 2) } else { next(v, last) };
    let (from, to) = match sign {
        "" | "=" => (v, next(v, last)),
        "==" | "===" | "!=" if wildcard => (v, next(v, last)),
        "==" | "===" | "!=" => (v, next(v, 2)),
        "^" => (v, next(v, numbers.iter().position(|n| *n > 0).unwrap_or(last))),
        "~" | "~>" => (v, next(v, last.min(1))),
        "~=" => (v, next(v, last.saturating_sub(1))),
        ">=" => (v, END),
        ">" => (after, END),
        "<" => ([0; 3], v),
        "<=" => ([0; 3], after),
        _ => return None,
    };
    Some(Bound { from, to, outside: sign == "!=" })
}

/// Any of these groups, all of the bounds in it. `None` if it is not a range.
fn parse(range: &str, python: bool) -> Option<Vec<Vec<Bound>>> {
    // Every bound is compared with every version there is, so a file full of them would take minutes.
    if range.len() > 500 {
        return None;
    }
    range
        .split('|')
        .filter(|group| !group.trim().is_empty())
        .map(|group| {
            // npm's `18 - 20` is a range of its own.
            if let Some((low, high)) = group.split_once(" - ") {
                return Some(vec![bound(">=", low.trim(), python)?, bound("<=", high.trim(), python)?]);
            }
            let mut bounds = Vec::new();
            let mut rest = group.trim_start_matches([',', ' ']);
            while !rest.is_empty() {
                let sign = &rest[..rest.find(|c| !"<>=~^!".contains(c)).unwrap_or(rest.len())];
                let after = rest[sign.len()..].trim_start();
                let version = &after[..after.find([',', ' ', '\t', '<', '>', '=', '~', '^', '!']).unwrap_or(after.len())];
                bounds.push(bound(sign, version, python)?);
                rest = after[version.len()..].trim_start_matches([',', ' ', '\t']);
            }
            (!bounds.is_empty()).then_some(bounds)
        })
        .collect::<Option<Vec<_>>>()
        .filter(|groups| !groups.is_empty())
}

fn within(v: Version, groups: &[Vec<Bound>]) -> bool {
    groups.iter().any(|all| all.iter().all(|b| (b.from <= v && v < b.to) != b.outside))
}

/// Does this version of `tool` fit the range?
pub fn satisfies(tool: &str, range: &str, version: &str) -> bool {
    stable(version).is_some_and(|v| parse(range, tool == "python").is_some_and(|groups| within(v, &groups)))
}

/// The one version to install for what the repository asks for.
pub fn resolve(want: &Want, available: &[String]) -> Result<String> {
    let (name, asked) = (want.name(), want.asked());
    let by = want.named_in.as_deref().unwrap_or("Rhino Serve");
    // Also how a repo gets a version that is not finished yet: by naming it exactly.
    let exact = want.range.trim_start_matches(['v', '=']).trim();
    if let Some(v) = available.iter().find(|v| *v == exact) {
        return Ok(v.clone());
    }
    let finished = || available.iter().filter_map(|v| Some((stable(v)?, v)));
    let newest = finished().max().ok_or_else(|| anyhow!("the list of {name} versions is empty"))?.1;
    if asked == LATEST {
        return Ok(newest.clone());
    }
    let Some(groups) = parse(&want.range, want.tool == "python") else {
        bail!("{by} asks for {name} `{asked:.60}`, which Rhino Serve does not understand. Write a version number there, such as {newest}, then push again");
    };
    let fits = || finished().filter(|(v, _)| within(*v, &groups));
    let usual = match want.tool {
        "node" => NODE_DEFAULT,
        "python" => PYTHON_DEFAULT,
        _ => ANY,
    };
    let usual = parse(usual, false).unwrap_or_default();
    let pick = fits()
        .filter(|(v, _)| within(*v, &usual))
        .max()
        // Node's even versions are the ones with long-term support.
        .or_else(|| fits().filter(|(v, _)| want.tool == "node" && v[0] % 2 == 0).max())
        .or_else(|| fits().max());
    let Some((_, version)) = pick else {
        // The same series helps most: whoever asks for 3.10.1 can have 3.10.22.
        let asked_for = bound("", asked, false).map(|b| b.from);
        let near = [2, 1].into_iter().find_map(|n| finished().filter(|(v, _)| asked_for.is_some_and(|a| a[..n] == v[..n])).max());
        let hint = near.map(|(_, v)| format!("The closest one is {v}, and the newest is {newest}")).unwrap_or_else(|| format!("The newest is {newest}"));
        bail!("{by} asks for {name} {asked:.60}, and there is no such version to download. {hint}. Change it, then push again");
    };
    Ok(version.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pick(tool: &'static str, range: &str) -> Result<String> {
        let list: &[&str] = match tool {
            "node" => &["0.12.18", "18.20.8", "20.9.0", "20.20.2", "22.23.5", "22.24.0", "23.11.1", "24.0.0", "24.24.0", "25.9.0", "26.15.1", "27.0.0-alpha.0.6.0"],
            "python" => &["pypy3.11-8.0.1", "3.10.2", "3.10.22", "3.11.17", "3.12.0", "3.12.16", "3.13.18", "3.14.0rc3", "3.14.11", "3.15.3", "3.15.0", "3.15.0a1", "3.16.0a3"],
            "go" => &["1.20", "1.20.14", "1.21.0", "1.21.13", "1.22.3", "1.22.12", "1.27.5"],
            _ => &["1.22.22", "3.8.7", "4.19.0"],
        };
        let available: Vec<String> = list.iter().map(|v| v.to_string()).collect();
        resolve(&Want { tool, range: range.into(), named_in: Some(".file".into()), system: None }, &available)
    }

    fn all(tool: &'static str, cases: &[(&str, &str)]) {
        for (range, expected) in cases {
            assert_eq!(pick(tool, range).unwrap_or_else(|e| format!("error: {e}")), *expected, "{tool} {range}");
        }
    }

    #[test]
    fn node_ranges_give_the_default_when_it_fits_and_else_the_newest_long_term_version() {
        all("node", &[
            ("*", "24.24.0"),
            (">=18", "24.24.0"),
            (">= 18.0.0", "24.24.0"),
            (">=18 <23", "22.24.0"),
            (">=18.0.0 <=20", "20.20.2"),
            ("18 - 20", "20.20.2"),
            ("^20.9 || >=22", "24.24.0"),
            ("^18 || ^20", "20.20.2"),
            ("^20.10.0", "20.20.2"),
            ("~22.23.0", "22.23.5"),
            ("20.x", "20.20.2"),
            ("v20.9.0", "20.9.0"),
            ("=20.9.0", "20.9.0"),
            ("20", "20.20.2"),
            (">24", "26.15.1"),
            (">22 <24", "23.11.1"),
            ("^0.12.0", "0.12.18"),
            ("27.0.0-alpha.0.6.0", "27.0.0-alpha.0.6.0"),
            (LATEST, "26.15.1"),
        ]);
    }

    #[test]
    fn python_specifiers_are_read_the_way_python_reads_them() {
        all("python", &[
            (">=3.10", "3.13.18"),
            (">=3.10,<3.13", "3.12.16"),
            (">=3.10, <4.0", "3.13.18"),
            ("~=3.11", "3.13.18"),
            ("~=3.12.1", "3.12.16"),
            ("==3.12.*", "3.12.16"),
            ("==3.12", "3.12.0"),
            ("<=3.12,>=3.11", "3.12.0"),
            (">=3.14,!=3.14.*", "3.15.3"),
            ("^3.11", "3.13.18"),
            ("3.13", "3.13.18"),
            ("3.14.0rc3", "3.14.0rc3"),
            (">=3.15", "3.15.3"),
        ]);
    }

    #[test]
    fn a_range_of_a_million_parts_is_refused_and_not_compared() {
        let e = pick("node", &">1 ".repeat(1_000_000)).unwrap_err().to_string();
        assert!(e.contains("does not understand") && e.len() < 400, "{e:.400}");
    }

    #[test]
    fn go_keeps_to_the_minor_version_and_takes_its_newest_patch() {
        all("go", &[("~1.22.3", "1.22.12"), ("~1.20", "1.20.14"), ("1.21.0", "1.21.0"), ("*", "1.27.5")]);
    }

    #[test]
    fn a_version_that_does_not_exist_says_who_asked_and_what_there_is() {
        let e = pick("node", "99").unwrap_err().to_string();
        assert!(e.starts_with(".file asks for Node.js 99, and there is no such version"), "{e}");
        assert!(e.contains("The newest is 26.15.1"), "{e}");
        let e = pick("python", "3.10.1").unwrap_err().to_string();
        assert!(e.contains("The closest one is 3.10.22"), "{e}");
        let e = pick("node", "20.99.0").unwrap_err().to_string();
        assert!(e.contains("The closest one is 20.20.2, and the newest is 26.15.1"), "{e}");
    }

    #[test]
    fn what_is_no_version_is_refused_by_name() {
        for bad in ["banana", "", "lts/nope", "system", "path:/usr", ">=", "20; rm -rf /", "$(id)", "99999999999999999999999"] {
            let e = pick("node", bad).expect_err(bad).to_string();
            assert!(e.contains(".file asks for Node.js"), "{bad}: {e}");
        }
    }

    #[test]
    fn nvm_names() {
        assert_eq!(node_alias("lts/iron"), Some("20"));
        assert_eq!(node_alias("lts/*"), Some("26"));
        assert_eq!(node_alias("node"), Some(LATEST));
        assert_eq!((node_alias("lts/nope"), node_alias("20")), (None, None));
    }

    #[test]
    fn checks_one_version_against_a_range() {
        assert!(satisfies("node", ">=18", "20.1.0"));
        assert!(!satisfies("node", "20.x", "18.20.8"));
        assert!(!satisfies("node", ">=18", "27.0.0-alpha.1"));
        assert!(!satisfies("node", ">=18", "not found"));
    }
}

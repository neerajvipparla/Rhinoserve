//! Which tools a release needs (Node.js, Python, Go, and the package managers npm does not replace),
//! and where the repository says which version.

use crate::versions::{ANY, LATEST, node_alias};
use crate::package_json;
use anyhow::{Result, bail};
use rhinoserve_core::models::{Plan, RunKind};
use rhinoserve_core::util::read_regular;
use std::collections::HashSet;
use std::path::Path;

/// One tool a release needs, and what decides its version.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Want {
    /// `node`, `python`, `go`, `pnpm`, `yarn` or `uv`.
    pub tool: &'static str,
    /// Any way of writing a version or a range. [`resolve`](crate::resolve) makes it one version.
    pub range: String,
    /// The file that asks for it. `None`: nothing does, and the range is our own choice.
    pub named_in: Option<String>,
    /// A copy the server's owner installed is used instead of a download if its version fits this.
    pub system: Option<String>,
}

impl Want {
    /// What people call it.
    pub fn name(&self) -> &'static str {
        match self.tool {
            "node" => "Node.js",
            "python" => "Python",
            "go" => "Go",
            "yarn" => "Yarn",
            other => other,
        }
    }

    /// The range as the repository has it. For Go we add a `~` to what `go.mod` says.
    pub fn asked(&self) -> &str {
        if self.tool == "go" { self.range.trim_start_matches('~') } else { &self.range }
    }

    /// The program to look for.
    pub fn program(&self) -> &'static str {
        if self.tool == "python" { "python3" } else { self.tool }
    }
}

/// Does a command of this release name one of these programs?
pub fn runs(plan: &Plan, programs: &[&str]) -> bool {
    let start = match &plan.run {
        RunKind::Command { cmd } => Some(cmd),
        RunKind::Static { .. } => None,
    };
    let commands = plan.install.iter().chain(&plan.build).chain(start);
    commands.flat_map(|c| c.split(|c: char| c.is_whitespace() || ";&|()'\"`".contains(c))).any(|word| programs.contains(&word))
}

/// The tools this release's commands need, with the version the repository asks for.
pub fn wanted_tools(dir: &Path, plan: &Plan) -> Result<Vec<Want>> {
    // A Go server with a front end made by Node.js, a static site made by either: the commands tell.
    let runs = |programs: &[&str]| runs(plan, programs);
    let mut wants = Vec::new();
    let (pnpm, yarn) = (runs(&["pnpm", "pnpx"]), runs(&["yarn"]));
    if plan.stack == "node" || pnpm || yarn || runs(&["node", "npm", "npx", "corepack"]) {
        let (range, named_in) = node_version(dir)?;
        let system = Some(range.clone());
        wants.push(Want { tool: "node", range, named_in, system });
        if pnpm {
            wants.push(pnpm_version(dir)?);
        }
        if yarn {
            wants.push(yarn_version(dir)?);
        }
    }
    let uv = runs(&["uv", "uvx"]);
    if plan.stack == "python" || uv || runs(&["python", "python3", "pip", "pip3"]) {
        let (range, named_in) = python_version(dir)?;
        // Debian's own Python cannot make the environment that `detect` put on the `PATH`. Commands
        // that install nothing may count on packages from apt.
        let system = plan.path.is_empty().then(|| range.clone());
        wants.push(Want { tool: "python", range, named_in, system });
    }
    if uv {
        wants.push(Want { tool: "uv", range: "0.14".into(), named_in: None, system: Some(ANY.into()) });
    }
    if plan.stack == "go" || runs(&["go"]) {
        wants.push(go_version(dir)?);
    }
    Ok(wants)
}

type Found = (String, Option<String>);

/// The first line that says something in a file holding just a version.
fn version_file(dir: &Path, name: &str) -> Result<Option<String>> {
    if !dir.join(name).exists() {
        return Ok(None);
    }
    let text = read_regular(dir, name)?;
    Ok(text.lines().map(|l| l.split('#').next().unwrap_or("").trim()).find(|l| !l.is_empty()).map(Into::into))
}

/// `.tool-versions`, shared by asdf and mise: a tool and its version on each line.
fn tool_versions(dir: &Path, names: &[&str]) -> Result<Option<Found>> {
    const FILE: &str = ".tool-versions";
    if !dir.join(FILE).exists() {
        return Ok(None);
    }
    let text = read_regular(dir, FILE)?;
    let version = text.lines().find_map(|line| {
        let mut words = line.split('#').next()?.split_whitespace();
        words.next().filter(|tool| names.contains(tool))?;
        words.next()
    });
    Ok(version.map(|v| (v.to_string(), Some(FILE.to_string()))))
}

fn node_version(dir: &Path) -> Result<Found> {
    let named = |v: String, file: &str| (node_alias(&v).map(Into::into).unwrap_or(v), Some(file.to_string()));
    for file in [".nvmrc", ".node-version"] {
        if let Some(v) = version_file(dir, file)? {
            return Ok(named(v, file));
        }
    }
    let package = package_json(dir)?;
    if let Some(v) = package.pointer("/engines/node").and_then(|v| v.as_str()).map(str::trim).filter(|v| !v.is_empty()) {
        return Ok(named(v.to_string(), "`engines` in package.json"));
    }
    Ok(match tool_versions(dir, &["nodejs", "node"])? {
        Some((v, _)) => named(v, ".tool-versions"),
        None => (ANY.into(), None),
    })
}

fn python_version(dir: &Path) -> Result<Found> {
    if let Some(v) = version_file(dir, ".python-version")? {
        return Ok((v.strip_prefix("cpython-").unwrap_or(&v).to_string(), Some(".python-version".into())));
    }
    if let Some(v) = version_file(dir, "runtime.txt")? {
        return Ok((v.strip_prefix("python-").unwrap_or(&v).to_string(), Some("runtime.txt".into())));
    }
    let project = crate::python::pyproject(dir)?;
    let get = |path: &[&str]| path.iter().try_fold(&project, |v, key| v.get(key)).and_then(|v| v.as_str()).map(String::from);
    if let Some(v) = get(&["project", "requires-python"]) {
        return Ok((v, Some("`requires-python` in pyproject.toml".into())));
    }
    if let Some(v) = get(&["tool", "poetry", "dependencies", "python"]) {
        return Ok((v, Some("`python` in pyproject.toml".into())));
    }
    Ok(tool_versions(dir, &["python"])?.unwrap_or((ANY.into(), None)))
}

fn go_version(dir: &Path) -> Result<Want> {
    let text = if dir.join("go.mod").exists() { read_regular(dir, "go.mod")? } else { String::new() };
    let line = |key: &str| {
        text.lines().find_map(|l| {
            let mut words = l.split("//").next()?.split_whitespace();
            (words.next()? == key).then(|| words.next())?
        })
    };
    let want = |range: String, named_in: &str, system: String| Want { tool: "go", range, named_in: Some(named_in.into()), system: Some(system) };
    // Both lines name the oldest Go that will do, so a newer one on the server does as well.
    if let Some(v) = line("toolchain").and_then(|v| v.strip_prefix("go")) {
        return Ok(want(v.into(), "`toolchain` in go.mod", format!(">={v}")));
    }
    if let Some(v) = line("go") {
        // A patch release only fixes things.
        return Ok(want(format!("~{v}"), "go.mod", format!(">={v}")));
    }
    Ok(match tool_versions(dir, &["golang", "go"])? {
        Some((v, file)) => Want { tool: "go", system: Some(v.clone()), range: v, named_in: file },
        None => Want { tool: "go", range: LATEST.into(), named_in: None, system: Some(ANY.into()) },
    })
}

/// `"packageManager": "pnpm@9.12.0+sha512.abc"` gives `9.12.0` for `pnpm`.
fn package_manager(dir: &Path, name: &str) -> Result<Option<String>> {
    let package = package_json(dir)?;
    let field = package.get("packageManager").and_then(|v| v.as_str()).unwrap_or_default();
    Ok(field.strip_prefix(name).and_then(|v| v.strip_prefix('@')).map(|v| v.split('+').next().unwrap_or(v).to_string()))
}

const PACKAGE_MANAGER: &str = "`packageManager` in package.json";

/// What the lock file's own version number says: the text after `key` on the first line that has it.
fn lock_version(dir: &Path, file: &str, key: &str) -> Result<Option<u64>> {
    if !dir.join(file).is_file() {
        return Ok(None);
    }
    let text = read_regular(dir, file)?;
    let value = text.lines().find_map(|l| l.trim_start().strip_prefix(key));
    Ok(value.and_then(|v| v.trim().trim_matches(['\'', '"']).split('.').next()?.parse().ok()))
}

fn pnpm_version(dir: &Path) -> Result<Want> {
    if let Some(v) = package_manager(dir, "pnpm")? {
        return Ok(Want { tool: "pnpm", system: Some(v.clone()), range: v, named_in: Some(PACKAGE_MANAGER.into()) });
    }
    // pnpm 9 and everything after it write the same format. 10 reads what 9 wrote, and unlike 11 it
    // does not fail on a dependency whose install script nobody allowed.
    let format = lock_version(dir, "pnpm-lock.yaml", "lockfileVersion:")?;
    let (range, system) = match format {
        Some(..=5) => ("7", ANY),
        Some(6..=8) => ("8", ANY),
        _ => ("10", ">=9"),
    };
    Ok(Want { tool: "pnpm", range: range.into(), named_in: format.map(|_| "the format of pnpm-lock.yaml".into()), system: Some(system.into()) })
}

fn yarn_version(dir: &Path) -> Result<Want> {
    if let Some(v) = package_manager(dir, "yarn")? {
        return Ok(Want { tool: "yarn", system: Some(v.clone()), range: v, named_in: Some(PACKAGE_MANAGER.into()) });
    }
    let range = if modern_yarn(dir)? {
        // The format's number, under `__metadata:`. In a build, Yarn refuses a file in an older format
        // than its own, so this is the newest Yarn that writes the same one.
        match lock_version(dir, "yarn.lock", "version:")? {
            Some(..=6) => "3",
            Some(7 | 8) => ">=4 <4.14",
            Some(9) => "~4.14",
            _ => "4",
        }
    } else {
        "1"
    };
    // A Yarn kept in the repository is the one that runs, whichever is started.
    let kept = version_file(dir, ".yarnrc.yml")?.is_some() && read_regular(dir, ".yarnrc.yml")?.contains("yarnPath:");
    let named_in = dir.join("yarn.lock").is_file().then(|| "the format of yarn.lock".into());
    Ok(Want { tool: "yarn", range: range.into(), named_in, system: Some(if kept { ANY } else { range }.into()) })
}

/// Yarn 2 and later. Yarn 1's lock file says `# yarn lockfile v1` at the top.
pub(crate) fn modern_yarn(dir: &Path) -> Result<bool> {
    if let Some(v) = package_manager(dir, "yarn")? {
        return Ok(!v.starts_with("1."));
    }
    Ok(dir.join("yarn.lock").is_file() && read_regular(dir, "yarn.lock")?.contains("__metadata:"))
}

/// The names in `requirements.txt`, and in the files it includes, in small letters.
pub(crate) fn requirement_names(dir: &Path) -> Result<HashSet<String>> {
    const TOP: &str = "requirements.txt";
    // All of them together: many files that are each allowed would still fill the memory.
    const MOST: usize = 4 << 20;
    let mut read = 0;
    let mut names = HashSet::new();
    // Each file once, by its real path: one that includes itself, or is included by many, would keep
    // this busy for days.
    let mut seen: HashSet<_> = dir.join(TOP).canonicalize().into_iter().collect();
    let mut todo = vec![Path::new(TOP).to_path_buf()];
    while let Some(file) = todo.pop() {
        let text = match read_regular(dir, &file) {
            // Only to know what is in it: what is wrong with an included file is for pip to say.
            Err(_) if file != Path::new(TOP) => continue,
            text => text?,
        };
        read += text.len();
        if read > MOST {
            bail!("{TOP} and the files it includes are larger than {} MB together, which is more than Rhino Serve reads", MOST >> 20);
        }
        for line in text.lines().map(str::trim) {
            let include = line.strip_prefix("-r").or_else(|| line.strip_prefix("--requirement"));
            if let Some(other) = include.map(|o| o.trim_start_matches([' ', '=']).trim()) {
                let other = file.with_file_name("").join(other);
                if dir.join(&other).canonicalize().is_ok_and(|real| seen.insert(real)) {
                    todo.push(other);
                }
            } else {
                names.extend(requirement_name(line));
            }
        }
    }
    Ok(names)
}

/// `Flask[async]>=3 ; python_version > "3.9"` -> `flask`
pub(crate) fn requirement_name(text: &str) -> Option<String> {
    let text = text.trim();
    let end = text.find(|c: char| !(c.is_ascii_alphanumeric() || "-_.".contains(c))).unwrap_or(text.len());
    let name = text[..end].to_ascii_lowercase().replace(['_', '.'], "-");
    name.starts_with(|c: char| c.is_ascii_alphanumeric()).then_some(name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{detect, tests::repo};
    use rhinoserve_core::config::ProjectConfig;

    fn wants(files: &[(&str, &str)], config: &str) -> Vec<Want> {
        let d = repo(files);
        let cfg = rhinoserve_core::config::parse(config).unwrap().0;
        wanted_tools(d.path(), &detect(d.path(), &cfg).unwrap()).unwrap()
    }

    /// (tool, range, the file that names it)
    fn short(wants: &[Want]) -> Vec<(&str, &str, &str)> {
        wants.iter().map(|w| (w.tool, w.range.as_str(), w.named_in.as_deref().unwrap_or(""))).collect()
    }

    const START: &str = r#"{"scripts":{"start":"node ."},"engines":{"node":">=18"}}"#;

    #[test]
    fn node_version_comes_from_the_first_file_that_has_one() {
        let all = [("package.json", START), (".nvmrc", "# ours\nlts/iron\n"), (".node-version", "v22.1.0"), (".tool-versions", "nodejs 16.20.2")];
        assert_eq!(short(&wants(&all, "")), [("node", "20", ".nvmrc")]);
        assert_eq!(short(&wants(&[all[0], all[2], all[3]], "")), [("node", "v22.1.0", ".node-version")]);
        assert_eq!(short(&wants(&[all[0], all[3]], "")), [("node", ">=18", "`engines` in package.json")]);
        let plain = ("package.json", r#"{"main":"a.js"}"#);
        assert_eq!(short(&wants(&[plain, all[3]], "")), [("node", "16.20.2", ".tool-versions")]);
        assert_eq!(short(&wants(&[plain], "")), [("node", "*", "")]);
    }

    #[test]
    fn python_version_comes_from_the_first_file_that_has_one() {
        let app = [("requirements.txt", "flask"), ("app.py", "app = Flask(__name__)")];
        let with = |extra: &[(&str, &str)]| {
            let w = wants(&[&app[..], extra].concat(), "");
            let (range, file) = (w[0].range.clone(), w[0].named_in.clone().unwrap_or_default());
            assert_eq!((w[0].tool, &w[0].system), ("python", &None), "the server's own Python is no use here");
            (range, file)
        };
        let project = ("pyproject.toml", "[project]\nname = \"x\"\nrequires-python = \">=3.11\"\n");
        let poetry = ("pyproject.toml", "[tool.poetry.dependencies]\npython = \"^3.12\"\n");
        assert_eq!(with(&[(".python-version", "3.12\n"), ("runtime.txt", "python-3.11.4"), project]), ("3.12".into(), ".python-version".into()));
        assert_eq!(with(&[("runtime.txt", "python-3.11.4"), project]), ("3.11.4".into(), "runtime.txt".into()));
        assert_eq!(with(&[project, (".tool-versions", "python 3.10.2")]).0, ">=3.11");
        assert_eq!(with(&[poetry]).0, "^3.12");
        assert_eq!(with(&[(".tool-versions", "# x\npython 3.10.2 3.9.1")]), ("3.10.2".into(), ".tool-versions".into()));
        assert_eq!(with(&[]), ("*".into(), String::new()));
    }

    #[test]
    fn go_version_comes_from_toolchain_then_go_and_a_newer_one_on_the_server_will_do() {
        let go = |text: &str| wants(&[("go.mod", text)], "").remove(0);
        let w = go("module x\n\ngo 1.21 // why\n\ntoolchain go1.22.3\n");
        assert_eq!((w.range.as_str(), w.system.as_deref()), ("1.22.3", Some(">=1.22.3")));
        let w = go("module x\ngo 1.21.4\ntoolchain default\n");
        assert_eq!((w.range.as_str(), w.system.as_deref()), ("~1.21.4", Some(">=1.21.4")));
        assert_eq!(go("module x\n").range, LATEST);
    }

    #[test]
    fn the_lock_file_and_package_json_decide_the_package_manager() {
        let pm = |extra: &[(&str, &str)], field: &str| {
            let package = format!(r#"{{"scripts":{{"start":"x"}}{field}}}"#);
            let w = wants(&[&[("package.json", package.as_str())], extra].concat(), "");
            w.get(1).map(|w| format!("{} {}", w.tool, w.range)).unwrap_or_default()
        };
        let lock = wants(&[("package.json", START), ("pnpm-lock.yaml", "lockfileVersion: '9.0'\n")], "[app]\nstart = \"pnpm start && yarn\"\n");
        assert_eq!(short(&lock)[1..], [("pnpm", "10", "the format of pnpm-lock.yaml"), ("yarn", "1", "")], "there is no yarn.lock to ask");
        let pinned = r#","packageManager":"pnpm@9.12.0+sha512.abc""#;
        assert_eq!(pm(&[("pnpm-lock.yaml", "lockfileVersion: '9.0'\n")], pinned), "pnpm 9.12.0");
        assert_eq!(pm(&[("pnpm-lock.yaml", "lockfileVersion: '9.0'\n")], ""), "pnpm 10");
        assert_eq!(pm(&[("pnpm-lock.yaml", "lockfileVersion: '6.0'\n")], ""), "pnpm 8");
        assert_eq!(pm(&[("pnpm-lock.yaml", "lockfileVersion: 5.4\n")], ""), "pnpm 7");
        assert_eq!(pm(&[("yarn.lock", "# yarn lockfile v1\n")], ""), "yarn 1");
        assert_eq!(pm(&[("yarn.lock", "__metadata:\n  version: 10\n")], ""), "yarn 4");
        assert_eq!(pm(&[("yarn.lock", "__metadata:\n  version: 8\n")], ""), "yarn >=4 <4.14");
        assert_eq!(pm(&[("yarn.lock", "__metadata:\n  version: 6\n")], ""), "yarn 3");
        assert_eq!(pm(&[("yarn.lock", "__metadata:\n  version: 8\n")], r#","packageManager":"yarn@4.5.0""#), "yarn 4.5.0");
        assert_eq!(pm(&[("package-lock.json", "{}")], pinned), "", "npm comes with Node.js");
    }

    #[test]
    fn commands_that_run_a_tool_need_it_whatever_the_app_is() {
        let w = wants(&[("go.mod", "module x\ngo 1.22\n"), ("package.json", "{}")], "[build]\ninstall = \"cd web && npm ci\"\n");
        assert_eq!(short(&w), [("node", "*", ""), ("go", "~1.22", "go.mod")]);
        let w = wants(&[("x", "")], "[app]\nstart = \"python3 app.py\"\n");
        assert_eq!((w[0].tool, w[0].system.as_deref()), ("python", Some("*")), "their own commands may count on Debian's packages");
        assert_eq!(wants(&[("index.html", "")], ""), []);
        assert_eq!(wants(&[("x", "")], "[app]\nstart = \"./mynode --go\"\n"), []);
    }

    #[test]
    fn a_requirements_file_is_read_once_however_often_it_is_included() {
        let many = "-r requirements.txt\n-r ./more/../requirements.txt\n-r all/more/list.txt\n".repeat(100);
        let d = repo(&[("requirements.txt", &many), ("more/list.txt", &format!("-r ../requirements.txt\nFlask>=3\n{many}"))]);
        std::os::unix::fs::symlink(".", d.path().join("all")).unwrap();
        assert_eq!(requirement_names(d.path()).unwrap(), HashSet::from(["flask".to_string()]));
        // Nor are many large ones, each of them allowed.
        let big = "a\n".repeat(1 << 20);
        let d = repo(&[("requirements.txt", "-r a\n-r b\n-r c\n"), ("a", &big), ("b", &big), ("c", &big)]);
        assert!(requirement_names(d.path()).unwrap_err().to_string().contains("together"));
    }

    #[test]
    fn nothing_outside_the_repository_is_read_through_a_linked_folder() {
        let outside = repo(&[("list", "fastapi\n"), ("main.py", "secret_name = FastAPI()\n")]);
        let d = repo(&[("requirements.txt", "-r deps/list\n")]);
        std::os::unix::fs::symlink(outside.path(), d.path().join("deps")).unwrap();
        assert!(requirement_names(d.path()).unwrap().is_empty());
        std::fs::write(d.path().join("requirements.txt"), "fastapi\n").unwrap();
        std::os::unix::fs::symlink(outside.path(), d.path().join("app")).unwrap();
        let e = detect(d.path(), &ProjectConfig::default()).unwrap_err().to_string();
        assert!(e.contains("app/main.py is outside the repository") && !e.contains("secret_name"), "{e}");
    }

    #[test]
    fn a_linked_version_file_is_not_followed() {
        let d = repo(&[("package.json", START)]);
        std::os::unix::fs::symlink("/etc/hosts", d.path().join(".nvmrc")).unwrap();
        let cfg = ProjectConfig::default();
        let e = wanted_tools(d.path(), &detect(d.path(), &cfg).unwrap()).unwrap_err().to_string();
        assert!(e.contains(".nvmrc must be a regular file"), "{e}");
    }
}

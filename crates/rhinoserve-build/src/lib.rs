//! Stack detection: look at a checked-out release and decide how to build and run it.
//!
//! Detection order is Rust, Go, Node, Python, static. `rhinoserve.toml` overrides any detected step.
//! [`wanted_tools`] says which tools the steps need and [`resolve`] which version; getting them onto
//! the machine is for the caller.

mod python;
mod tools;
mod versions;

pub use python::MAKE_VENV;
pub use tools::{Want, runs, wanted_tools};
pub use versions::{resolve, satisfies, stable};

use anyhow::{Result, bail};
use rhinoserve_core::config::ProjectConfig;
use rhinoserve_core::models::{Plan, RunKind};
use std::path::{Component, Path};

pub fn detect(dir: &Path, cfg: &ProjectConfig) -> Result<Plan> {
    let mut plan = match detect_stack(dir, cfg) {
        Ok(plan) => plan,
        // An explicit [app] start or [static] dir is enough to run a repo with no known stack.
        Err(_) if cfg.app.start.is_some() || cfg.static_site.dir.is_some() => Plan {
            stack: if cfg.app.start.is_some() { "custom" } else { "static" }.into(),
            install: None,
            build: vec![],
            run: RunKind::Static {
                dir: ".".into(),
                spa: false,
            },
            health: None,
            rate_limit: None,
            memory_mb: None,
            path: vec![],
        },
        Err(e) => return Err(e),
    };

    if let Some(install) = &cfg.build.install {
        plan.install = Some(install.clone());
    }
    if let Some(commands) = &cfg.build.commands {
        plan.build = commands.clone();
    }
    if let Some(start) = &cfg.app.start {
        plan.run = RunKind::Command { cmd: start.clone() };
    }
    if let Some(sub) = &cfg.static_site.dir {
        check_relative(sub)?;
        // An explicit [static] dir wins unless the app also set a start command.
        if cfg.app.start.is_none() {
            plan.run = RunKind::Static {
                dir: sub.clone(),
                spa: cfg.static_site.spa,
            };
        }
    } else if let RunKind::Static { spa, .. } = &mut plan.run {
        *spa = cfg.static_site.spa;
    }
    plan.health = cfg.app.health.clone();
    plan.rate_limit = match &cfg.app.rate_limit {
        Some(rl) => Some(rl.resolve().map_err(|e| anyhow::anyhow!(e))?),
        None => None,
    };
    plan.memory_mb = cfg.app.memory.as_ref().map(|m| m.resolve()).transpose().map_err(|e| anyhow::anyhow!(e))?;

    if let RunKind::Static { dir: sub, .. } = &plan.run
        && !dir.join(sub).is_dir() {
            bail!("static directory `{sub}` does not exist in the repository");
        }
    if plan.stack == "go" && cfg.build.commands.is_none() {
        plan.build = vec![format!("go build -o app {}", go_main(dir)?)];
    }
    // `pip` needs an environment of the release's own, whoever wrote the command: a new server has no
    // `pip`, and what it puts in the project's home is on no `PATH` and shared by all releases. The
    // install commands we write make one, and so do some of the owner's.
    if plan.stack == "python" || runs(&plan, &["pip", "pip3"]) {
        let ours = plan.stack == "python" && cfg.build.install.is_none();
        if !ours && !runs(&plan, &["venv", "virtualenv"])
            && let Some(theirs) = plan.install.replace(MAKE_VENV.into()) {
                plan.build.insert(0, theirs);
            }
        plan.path.push(python::VENV.to_string() + "/bin");
    }
    Ok(plan)
}

fn check_relative(p: &str) -> Result<()> {
    let path = Path::new(p);
    let ok = !path.is_absolute()
        && path
            .components()
            .all(|c| matches!(c, Component::Normal(_) | Component::CurDir));
    if !ok {
        bail!("`{p}` must be a relative path inside the repository");
    }
    Ok(())
}

fn detect_stack(dir: &Path, cfg: &ProjectConfig) -> Result<Plan> {
    if dir.join("Cargo.toml").is_file() {
        return rust(dir);
    }
    if dir.join("go.mod").is_file() {
        return Ok(Plan {
            stack: "go".into(),
            install: None,
            build: vec![], // `detect` adds it
            run: RunKind::Command {
                cmd: "./app".into(),
            },
            health: None,
            rate_limit: None,
            memory_mb: None,
            path: vec![],
        });
    }
    // A repo that only serves a folder needs none of its Python.
    let is_python = python::is_python(dir) && (cfg.static_site.dir.is_none() || cfg.app.start.is_some());
    if dir.join("package.json").is_file() {
        match node(dir, is_python) {
            // A Python site often has a `package.json` too, for its styles. That one starts nothing.
            Err(_) if is_python => {}
            plan => return plan,
        }
    }
    if is_python {
        match python::python(dir, cfg.app.start.is_some()) {
            // A page with a few scripts next to it.
            Err(_) if dir.join("index.html").is_file() => {}
            plan => return plan,
        }
    }
    if dir.join("index.html").is_file() {
        return Ok(Plan {
            stack: "static".into(),
            install: None,
            build: vec![],
            run: RunKind::Static {
                dir: ".".into(),
                spa: false,
            },
            health: None,
            rate_limit: None,
            memory_mb: None,
            path: vec![],
        });
    }
    bail!(
        "could not detect the stack (looked for Cargo.toml, go.mod, package.json, requirements.txt, pyproject.toml, index.html); \
         add a rhinoserve.toml with [app] start = \"...\""
    )
}

/// The package to build: the top folder, or else the only program under `cmd/`.
fn go_main(dir: &Path) -> Result<String> {
    if is_go_program(dir, Path::new("")) {
        return Ok(".".into());
    }
    let mut found: Vec<String> = Vec::new();
    for entry in std::fs::read_dir(dir.join("cmd")).into_iter().flatten().flatten() {
        // The name becomes part of a command. Go itself skips folders that start with `_` or `.`.
        let name = entry.file_name().to_string_lossy().into_owned();
        let fine = name.starts_with(|c: char| c.is_ascii_alphanumeric()) && name.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c));
        if fine && is_go_program(dir, &Path::new("cmd").join(&name)) {
            found.push(format!("./cmd/{name}"));
        }
    }
    if is_go_program(dir, Path::new("cmd")) {
        found.push("./cmd".into());
    }
    found.sort();
    match found.as_slice() {
        // Go says what is missing.
        [] => Ok(".".into()),
        [one] => Ok(one.clone()),
        [first, ..] => bail!(
            "this repository has more than one Go program: {}. Say which one to build: fill in the build commands in the project's settings, or set `commands` \
             under [build] in rhinoserve.toml, for example commands = [\"go build -o app {first}\"]",
            found.join(", ")
        ),
    }
}

/// Is there a `package main` in this folder that an ordinary build includes?
fn is_go_program(dir: &Path, folder: &Path) -> bool {
    std::fs::read_dir(dir.join(folder)).into_iter().flatten().flatten().any(|entry| {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.ends_with(".go") || name.ends_with("_test.go") || name.starts_with(['_', '.']) {
            return false;
        }
        // One that cannot be read, such as a very large generated file, is not the one that says it.
        rhinoserve_core::util::read_regular(dir, folder.join(name)).is_ok_and(|text| {
            let helper = text.lines().filter_map(|l| l.strip_prefix("//go:build ")).any(|tag| matches!(tag.trim(), "ignore" | "mage" | "tools"));
            let package = text.lines().find_map(|l| l.strip_prefix("package "));
            !helper && package.is_some_and(|p| p.split("//").next().unwrap_or_default().trim() == "main")
        })
    })
}

fn rust(dir: &Path) -> Result<Plan> {
    let text = rhinoserve_core::util::read_regular(dir, "Cargo.toml")?;
    let manifest: toml::Value = toml::from_str(&text)?;
    let bin = manifest
        .get("bin")
        .and_then(|b| b.as_array())
        .and_then(|b| b.first())
        .and_then(|b| b.get("name"))
        .and_then(|n| n.as_str())
        .or_else(|| {
            manifest
                .get("package")
                .and_then(|p| p.get("name"))
                .and_then(|n| n.as_str())
        });
    let Some(bin) = bin else {
        bail!(
            "Cargo.toml has no [package] name (workspace root?); \
             set [app] start = \"./target/release/<bin>\" in rhinoserve.toml"
        );
    };
    if bin.contains(['/', ' ', '\'', '"', '$', ';']) {
        bail!("unsupported binary name `{bin}`");
    }
    Ok(Plan {
        stack: "rust".into(),
        install: None,
        build: vec!["cargo build --release".into()],
        run: RunKind::Command {
            cmd: format!("./target/release/{bin}"),
        },
        health: None,
            rate_limit: None,
            memory_mb: None,
            path: vec![],
    })
}

/// `null` when there is none.
fn package_json(dir: &Path) -> Result<serde_json::Value> {
    if !dir.join("package.json").is_file() {
        return Ok(serde_json::Value::Null);
    }
    let text = rhinoserve_core::util::read_regular(dir, "package.json")?;
    serde_json::from_str(&text).map_err(|e| anyhow::anyhow!("package.json: {e}"))
}

fn node(dir: &Path, maybe_python: bool) -> Result<Plan> {
    let pkg = package_json(dir)?;
    let scripts = pkg.get("scripts");
    let has_script = |name: &str| scripts.and_then(|s| s.get(name)).is_some_and(|v| v.is_string());

    let (pm, install) = if dir.join("pnpm-lock.yaml").is_file() {
        ("pnpm", "pnpm install --frozen-lockfile")
    } else if dir.join("yarn.lock").is_file() {
        ("yarn", if tools::modern_yarn(dir)? { "yarn install --immutable" } else { "yarn install --frozen-lockfile" })
    } else if dir.join("package-lock.json").is_file() || dir.join("npm-shrinkwrap.json").is_file()
    {
        ("npm", "npm ci")
    } else {
        ("npm", "npm install")
    };

    let build = if has_script("build") {
        vec![format!("{pm} run build")]
    } else {
        vec![]
    };

    let cmd = if has_script("start") {
        format!("{pm} start")
    } else if let Some(main) = pkg.get("main").and_then(|m| m.as_str())
        // `npm init` writes `"main": "index.js"` whether or not there is one.
        && (!maybe_python || dir.join(main).is_file())
    {
        check_relative(main)?;
        format!("node {main}")
    } else if dir.join("index.js").is_file() {
        "node index.js".into()
    } else {
        bail!("package.json has no `start` script or `main`; set [app] start in rhinoserve.toml");
    };

    Ok(Plan {
        stack: "node".into(),
        install: Some(install.into()),
        build,
        run: RunKind::Command { cmd },
        health: None,
            rate_limit: None,
            memory_mb: None,
            path: vec![],
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::fs;

    pub(crate) fn repo(files: &[(&str, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for (name, body) in files {
            let path = dir.path().join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, body).unwrap();
        }
        dir
    }

    pub(crate) fn cmd(plan: &Plan) -> &str {
        match &plan.run {
            RunKind::Command { cmd } => cmd,
            other => panic!("expected command, got {other:?}"),
        }
    }

    #[test]
    fn detects_rust_with_package_name_and_bin_override() {
        let d = repo(&[("Cargo.toml", "[package]\nname = \"api\"\nversion = \"0.1.0\"\n")]);
        let p = detect(d.path(), &ProjectConfig::default()).unwrap();
        assert_eq!(p.stack, "rust");
        assert_eq!(p.build, vec!["cargo build --release"]);
        assert_eq!(cmd(&p), "./target/release/api");

        let d = repo(&[(
            "Cargo.toml",
            "[package]\nname = \"api\"\n[[bin]]\nname = \"server\"\npath = \"src/main.rs\"\n",
        )]);
        assert_eq!(cmd(&detect(d.path(), &ProjectConfig::default()).unwrap()), "./target/release/server");
    }

    #[test]
    fn rust_workspace_root_needs_config() {
        let d = repo(&[("Cargo.toml", "[workspace]\nmembers = [\"a\"]\n")]);
        assert!(detect(d.path(), &ProjectConfig::default()).is_err());
    }

    #[test]
    fn detects_go() {
        let d = repo(&[("go.mod", "module x\n")]);
        let p = detect(d.path(), &ProjectConfig::default()).unwrap();
        assert_eq!((p.stack.as_str(), cmd(&p)), ("go", "./app"));
        assert_eq!(p.build, ["go build -o app ."]);
    }

    #[test]
    fn a_go_program_under_cmd_is_built_when_it_is_the_only_one() {
        let build = |files: &[(&str, &str)], config: &str| {
            let d = repo(&[&[("go.mod", "module x\n")], files].concat());
            detect(d.path(), &rhinoserve_core::config::parse(config).unwrap().0).map(|p| p.build.join("; ")).map_err(|e| e.to_string())
        };
        let library = [("x.go", "// Package x\npackage x\n"), ("x_test.go", "package main\n"), ("gen.go", "//go:build ignore\n\npackage main\n")];
        let server = ("cmd/server/main.go", "package main // the server\n");
        let with = |more: &[(&'static str, &'static str)]| [&library[..], more].concat();
        assert_eq!(build(&with(&[server, ("cmd/internal/a.go", "package internal\n")]), "").unwrap(), "go build -o app ./cmd/server");
        assert_eq!(build(&with(&[("cmd/main.go", "package main\n")]), "").unwrap(), "go build -o app ./cmd");
        assert_eq!(build(&with(&[server, ("main.go", "package main\n")]), "").unwrap(), "go build -o app .", "the top folder comes first");
        assert_eq!(build(&with(&[("cmd/a;id/main.go", "package main\n")]), "").unwrap(), "go build -o app .", "never in a command");

        let two = with(&[server, ("cmd/worker/main.go", "package main\n")]);
        for config in ["", "[app]\nstart = \"./app\"\n"] {
            let e = build(&two, config).unwrap_err();
            assert!(e.contains("./cmd/server, ./cmd/worker") && e.contains("build commands in the project's settings") && e.contains("[build]"), "{e}");
        }
        assert_eq!(build(&two, "[build]\ncommands = [\"go build -o app ./cmd/worker\"]\n").unwrap(), "go build -o app ./cmd/worker");
    }

    #[test]
    fn node_picks_package_manager_and_scripts() {
        let d = repo(&[
            ("package.json", r#"{"scripts":{"build":"tsc","start":"node dist/s.js"}}"#),
            ("pnpm-lock.yaml", ""),
        ]);
        let p = detect(d.path(), &ProjectConfig::default()).unwrap();
        assert_eq!(p.install.as_deref(), Some("pnpm install --frozen-lockfile"));
        assert_eq!(p.build, vec!["pnpm run build"]);
        assert_eq!(cmd(&p), "pnpm start");

        let d = repo(&[("package.json", r#"{"main":"server.js"}"#)]);
        let p = detect(d.path(), &ProjectConfig::default()).unwrap();
        assert_eq!(p.install.as_deref(), Some("npm install"));
        assert!(p.build.is_empty());
        assert_eq!(cmd(&p), "node server.js");

        let d = repo(&[("package.json", "{}")]);
        assert!(detect(d.path(), &ProjectConfig::default()).is_err());
    }

    #[test]
    fn detects_static_and_spa_flag() {
        let d = repo(&[("index.html", "<h1>hi</h1>")]);
        let cfg = rhinoserve_core::config::parse("[static]\nspa = true\n").unwrap().0;
        let p = detect(d.path(), &cfg).unwrap();
        assert_eq!(p.run, RunKind::Static { dir: ".".into(), spa: true });
    }

    #[test]
    fn config_overrides_detection() {
        let d = repo(&[("package.json", r#"{"scripts":{"start":"x"}}"#)]);
        let cfg = rhinoserve_core::config::parse(
            "[app]\nstart = \"node custom.js\"\nhealth = \"/up\"\n[build]\ninstall = \"true\"\ncommands = [\"echo a\", \"echo b\"]\n",
        )
        .unwrap()
        .0;
        let p = detect(d.path(), &cfg).unwrap();
        assert_eq!(p.install.as_deref(), Some("true"));
        assert_eq!(p.build, vec!["echo a", "echo b"]);
        assert_eq!(cmd(&p), "node custom.js");
        assert_eq!(p.health.as_deref(), Some("/up"));
    }

    #[test]
    fn static_dir_must_exist_and_stay_inside() {
        let d = repo(&[("public/index.html", "x")]);
        let ok = rhinoserve_core::config::parse("[static]\ndir = \"public\"\n").unwrap().0;
        assert!(matches!(detect(d.path(), &ok).unwrap().run, RunKind::Static { .. }));

        let missing = rhinoserve_core::config::parse("[static]\ndir = \"nope\"\n").unwrap().0;
        assert!(detect(d.path(), &missing).is_err());

        let escape = rhinoserve_core::config::parse("[static]\ndir = \"../etc\"\n").unwrap().0;
        assert!(detect(d.path(), &escape).is_err());
    }

    #[test]
    fn symlinked_manifests_are_not_followed() {
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret"), "root:x:0:0\n").unwrap();
        let d = repo(&[]);
        std::os::unix::fs::symlink(outside.path().join("secret"), d.path().join("Cargo.toml")).unwrap();
        let err = detect(d.path(), &ProjectConfig::default()).unwrap_err().to_string();
        assert!(err.contains("regular file"), "{err}");
        assert!(!err.contains("root:x"), "file content must not leak into the error: {err}");
    }

    #[test]
    fn unknown_stack_errors() {
        let d = repo(&[("README.md", "hi")]);
        let err = detect(d.path(), &ProjectConfig::default()).unwrap_err().to_string();
        assert!(err.contains("could not detect"));
    }
}

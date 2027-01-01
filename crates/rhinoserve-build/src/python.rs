//! Python: how to install what a repository lists, and how to start a Django, FastAPI or Flask app.

use crate::tools::{requirement_name, requirement_names};
use anyhow::{Result, bail};
use rhinoserve_core::models::{Plan, RunKind};
use rhinoserve_core::util::read_regular;
use std::path::Path;

/// Each release gets its own environment here, and its programs come first on the `PATH`.
pub(crate) const VENV: &str = ".venv";
/// Comes before an install command that somebody else wrote, as a step of its own.
pub const MAKE_VENV: &str = "python3 -m venv --clear .venv";

const MANIFESTS: [&str; 4] = ["uv.lock", "poetry.lock", "requirements.txt", "pyproject.toml"];

pub(crate) fn is_python(dir: &Path) -> bool {
    MANIFESTS.iter().any(|f| dir.join(f).is_file())
}

/// An empty table when there is none.
pub(crate) fn pyproject(dir: &Path) -> Result<toml::Value> {
    if !dir.join("pyproject.toml").is_file() {
        return Ok(toml::Value::Table(Default::default()));
    }
    toml::from_str(&read_regular(dir, "pyproject.toml")?).map_err(|e| anyhow::anyhow!("pyproject.toml: {e}"))
}

enum Installer {
    Uv,
    Poetry,
    Pip,
}

/// `start_is_set`: `rhinoserve.toml` or the project's settings say how to start the app.
pub(crate) fn python(dir: &Path, start_is_set: bool) -> Result<Plan> {
    let project = pyproject(dir)?;
    let has = |file: &str| dir.join(file).is_file();
    let poetry = project.get("tool").and_then(|t| t.get("poetry"));
    let (installer, install) = if has("uv.lock") {
        (Installer::Uv, "uv sync --frozen --no-dev")
    } else if has("poetry.lock") || (!has("requirements.txt") && project.get("project").is_none() && poetry.is_some()) {
        // Poetry needs an environment of its own. pip picks the newest Poetry this Python can run.
        // The app runs from its folder, so it need not be a package that can be installed.
        (
            Installer::Poetry,
            r#"python3 -m venv --clear "${TMPDIR:-/tmp}/poetry" && "${TMPDIR:-/tmp}/poetry/bin/pip" install --quiet 'poetry<3' && "${TMPDIR:-/tmp}/poetry/bin/poetry" --version && POETRY_VIRTUALENVS_IN_PROJECT=true "${TMPDIR:-/tmp}/poetry/bin/poetry" install --only main --no-root --no-interaction"#,
        )
    } else if has("requirements.txt") {
        (Installer::Pip, "python3 -m venv --clear .venv && .venv/bin/pip install -r requirements.txt")
    } else if project.get("project").is_some() {
        (Installer::Uv, "uv sync --no-dev")
    } else {
        bail!(
            "pyproject.toml has no [project] table, so Rhino Serve cannot tell what to install. \
             List the packages your app needs in a requirements.txt file, or set both `install` under [build] and `start` under [app] in rhinoserve.toml"
        );
    };

    let mut needs: Vec<String> = Vec::new();
    if has("requirements.txt") {
        needs.extend(requirement_names(dir)?);
    }
    let listed = project.get("project").and_then(|p| p.get("dependencies")).and_then(|d| d.as_array());
    needs.extend(listed.into_iter().flatten().filter_map(|d| requirement_name(d.as_str()?)));
    let listed = poetry.and_then(|p| p.get("dependencies")).and_then(|d| d.as_table());
    needs.extend(listed.into_iter().flatten().filter_map(|(name, _)| requirement_name(name)));

    let (cmd, server) = match start(dir, &needs)? {
        Some(found) => found,
        // Replaced by the one that was set.
        None if start_is_set => (String::new(), None),
        None => bail!(
            "this is a Python app, and Rhino Serve could not work out how to start it. It looked for a `web:` line in a Procfile, \
             and for a Django, FastAPI or Flask app in the usual files. Fill in the start command in the project's settings, or set `start` under [app] \
             in rhinoserve.toml, for example start = \"gunicorn --bind 127.0.0.1:$PORT main:app\""
        ),
    };
    let mut install = install.to_string();
    // The servers people leave out, because the framework's own one is enough on their computer. Not
    // part of the first command: a requirements file with checksums accepts nothing without one.
    if let Some(server) = server.filter(|s| !start_is_set && !needs.iter().any(|n| n == s)) {
        let pip = match installer {
            Installer::Uv => "uv pip install",
            Installer::Poetry => r#""${TMPDIR:-/tmp}/poetry/bin/pip" --python .venv/bin/python install"#,
            Installer::Pip => ".venv/bin/pip install",
        };
        install = format!("{install} && {pip} {server}");
    }
    Ok(Plan {
        stack: "python".into(),
        install: Some(install),
        build: vec![],
        run: RunKind::Command { cmd },
        health: None,
        rate_limit: None,
        memory_mb: None,
        path: vec![],
    })
}

/// The start command, and the server it needs if the repository's list may not have it.
fn start(dir: &Path, needs: &[String]) -> Result<Option<(String, Option<&'static str>)>> {
    if let Some(cmd) = procfile_web(dir)? {
        return Ok(Some((cmd, None)));
    }
    let uses = |name: &str| needs.iter().any(|n| n == name);
    // One process with a few threads: the servers this runs on are small. `WEB_CONCURRENCY` in the
    // project's variables sets the number of processes.
    let gunicorn = |app: &str| (format!("gunicorn --bind 127.0.0.1:$PORT --threads 4 {app}"), Some("gunicorn"));
    let uvicorn = |app: &str| (format!("uvicorn --host 127.0.0.1 --port $PORT {app}"), Some("uvicorn"));
    if dir.join("manage.py").is_file()
        && let Some(Django { module, wsgi, asgi }) = django(dir)? {
            return Ok(Some(if asgi && (!wsgi || (uses("uvicorn") && !uses("gunicorn"))) {
                uvicorn(&format!("{module}.asgi:application"))
            } else {
                gunicorn(&format!("{module}.wsgi:application"))
            }));
        }
    if uses("fastapi") {
        // Where FastAPI's own command looks, and `server.py`.
        for file in ["main.py", "app.py", "api.py", "server.py", "app/main.py", "app/app.py", "app/api.py"] {
            if let Some(app) = app_object(dir, file, "FastAPI")? {
                return Ok(Some(uvicorn(&app)));
            }
        }
    }
    if uses("flask") {
        for file in ["app.py", "wsgi.py", "main.py", "server.py", "application.py", "run.py", "app/__init__.py", "app/app.py", "app/main.py"] {
            if let Some(app) = app_object(dir, file, "Flask")? {
                return Ok(Some(gunicorn(&app)));
            }
        }
    }
    Ok(None)
}

/// `web: gunicorn mysite.wsgi` in a Procfile, as on Heroku.
fn procfile_web(dir: &Path) -> Result<Option<String>> {
    if !dir.join("Procfile").is_file() {
        return Ok(None);
    }
    let text = read_regular(dir, "Procfile")?;
    Ok(text.lines().find_map(|l| l.strip_prefix("web:")).map(|cmd| cmd.trim().to_string()).filter(|cmd| !cmd.is_empty()))
}

/// Letters that are safe in a shell command and make up a Python module's name.
fn is_module(name: &str) -> bool {
    !name.is_empty() && name.split('.').all(|p| p.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') && p.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
}

/// The package a Django project is started from, and which of `wsgi.py` and `asgi.py` it has.
struct Django {
    module: String,
    wsgi: bool,
    asgi: bool,
}

fn django(dir: &Path) -> Result<Option<Django>> {
    let has = |module: &str, file: &str| dir.join(module.replace('.', "/")).join(file).is_file();
    // `manage.py` names the settings, which are next to it or below: `config.settings.production`.
    let text = read_regular(dir, "manage.py")?;
    let settings = text.split("DJANGO_SETTINGS_MODULE").nth(1).and_then(|rest| rest.split(['"', '\'']).nth(2)).unwrap_or_default();
    // Ten levels are plenty, and a name with a million dots would take all the memory there is.
    let above = std::iter::successors(Some(settings), |m| m.rsplit_once('.').map(|(up, _)| up)).take(10);
    let mut modules: Vec<String> = above.map(String::from).collect();
    let mut top: Vec<String> = std::fs::read_dir(dir)?.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    top.sort();
    modules.extend(top);
    Ok(modules
        .into_iter()
        .filter(|m| is_module(m))
        .map(|module| Django { wsgi: has(&module, "wsgi.py"), asgi: has(&module, "asgi.py"), module })
        .find(|d| d.wsgi || d.asgi))
}

/// `app = FastAPI()` in `app/main.py` gives `app.main:app`.
fn app_object(dir: &Path, file: &str, class: &str) -> Result<Option<String>> {
    if !dir.join(file).is_file() {
        return Ok(None);
    }
    let text = read_regular(dir, file)?;
    let name = text.lines().find_map(|line| {
        let (left, right) = line.split_once('=')?;
        // `app: Flask = Flask(__name__)`. Indented: inside a function, where no server can see it.
        let name = left.split(':').next()?.trim_end();
        let called = right.split_once('(')?.0.trim();
        let called = called.rsplit('.').next().unwrap_or_default();
        // `app = create_app()` in a `wsgi.py`, with the function in a package of any name.
        let makes_app = called == class || (class == "Flask" && called == "create_app");
        (is_module(name) && !name.contains('.') && makes_app).then(|| name.to_string())
    });
    let module = file.trim_end_matches(".py").trim_end_matches("/__init__").replace('/', ".");
    Ok(match name {
        Some(name) => Some(format!("{module}:{name}")),
        None if class == "Flask" && text.lines().any(|l| l.starts_with("def create_app(")) => Some(format!("'{module}:create_app()'")),
        None => None,
    })
}

#[cfg(test)]
mod tests {
    use super::MAKE_VENV;
    use crate::{detect, tests::{cmd, repo}};
    use rhinoserve_core::config::ProjectConfig;
    use rhinoserve_core::models::Plan;
    use std::path::Path;

    fn plan(files: &[(&str, &str)]) -> Plan {
        with_config(files, "")
    }

    fn with_config(files: &[(&str, &str)], config: &str) -> Plan {
        detect(repo(files).path(), &rhinoserve_core::config::parse(config).unwrap().0).unwrap()
    }

    const MANAGE: (&str, &str) = ("manage.py", "os.environ.setdefault('DJANGO_SETTINGS_MODULE', 'config.settings.local')\n");

    #[test]
    fn django_is_started_from_the_package_its_settings_are_in() {
        let base = [MANAGE, ("aaa/wsgi.py", ""), ("config/wsgi.py", ""), ("config/asgi.py", "")];
        let p = plan(&[&base[..], &[("requirements.txt", "Django>=5\ngunicorn==23\n")]].concat());
        assert_eq!(p.stack, "python");
        assert_eq!(cmd(&p), "gunicorn --bind 127.0.0.1:$PORT --threads 4 config.wsgi:application");
        assert_eq!(p.install.as_deref(), Some("python3 -m venv --clear .venv && .venv/bin/pip install -r requirements.txt"));
        assert_eq!(p.path, [".venv/bin"]);

        let p = plan(&[&base[..], &[("requirements.txt", "-r requirements/base.txt\n"), ("requirements/base.txt", "django\nuvicorn[standard]\n")]].concat());
        assert_eq!(cmd(&p), "uvicorn --host 127.0.0.1 --port $PORT config.asgi:application");

        let p = plan(&[&base[..], &[("requirements.txt", "django --hash=sha256:00\n")]].concat());
        assert!(p.install.unwrap().ends_with("-r requirements.txt && .venv/bin/pip install gunicorn"), "a server is added, in a command of its own");
    }

    #[test]
    fn fastapi_and_flask_are_found_by_the_line_that_makes_the_app() {
        let p = plan(&[("requirements.txt", "fastapi[standard]\nuvicorn\n"), ("app/main.py", "def f():\n    no = FastAPI()\nserver: FastAPI = fastapi.FastAPI(\n")]);
        assert_eq!(cmd(&p), "uvicorn --host 127.0.0.1 --port $PORT app.main:server");
        let p = plan(&[("requirements.txt", "Flask\nGunicorn\n"), ("app.py", "app = Flask(__name__)\n")]);
        assert_eq!(cmd(&p), "gunicorn --bind 127.0.0.1:$PORT --threads 4 app:app");
        let p = plan(&[("requirements.txt", "flask\ngunicorn\n"), ("app/__init__.py", "def create_app():\n    app = Flask(__name__)\n")]);
        assert_eq!(cmd(&p), "gunicorn --bind 127.0.0.1:$PORT --threads 4 'app:create_app()'");
        let p = plan(&[("requirements.txt", "flask\n"), ("shop/__init__.py", "def create_app():\n"), ("wsgi.py", "from shop import create_app\n\napplication = create_app()\n")]);
        assert_eq!(cmd(&p), "gunicorn --bind 127.0.0.1:$PORT --threads 4 wsgi:application");
    }

    #[test]
    fn a_procfile_wins_over_guessing() {
        let p = plan(&[("requirements.txt", "flask\n"), ("app.py", "app = Flask(__name__)\n"), ("Procfile", "worker: x\nweb: gunicorn -w 2 app:app\n")]);
        assert_eq!(cmd(&p), "gunicorn -w 2 app:app");
    }

    #[test]
    fn the_lock_file_picks_the_installer() {
        let app = ("main.py", "app = FastAPI()\n");
        let project = ("pyproject.toml", "[project]\nname = \"x\"\ndependencies = [\"fastapi>=0.1\", \"uvicorn\"]\n");
        assert_eq!(plan(&[app, project, ("uv.lock", "")]).install.as_deref(), Some("uv sync --frozen --no-dev"));
        assert_eq!(plan(&[app, project]).install.as_deref(), Some("uv sync --no-dev"));
        let poetry = ("pyproject.toml", "[tool.poetry.dependencies]\npython = \"^3.12\"\nfastapi = \"*\"\n");
        for files in [&[app, poetry, ("poetry.lock", "")][..], &[app, poetry]] {
            let install = plan(files).install.unwrap();
            assert!(install.contains("install --only main --no-root") && install.ends_with("--python .venv/bin/python install uvicorn"), "{install}");
        }
        let e = detect(repo(&[("pyproject.toml", "[tool.black]\n")]).path(), &ProjectConfig::default()).unwrap_err().to_string();
        assert!(e.contains("requirements.txt") && e.contains("[build]") && e.contains("[app]"), "{e}");
        // What it says to do helps.
        let p = with_config(&[("pyproject.toml", "[tool.black]\n")], "[build]\ninstall = \"pip install flask\"\n[app]\nstart = \"flask run\"\n");
        assert_eq!((p.install.as_deref(), p.build, p.path), (Some(MAKE_VENV), vec!["pip install flask".to_string()], vec![".venv/bin".to_string()]));
    }

    #[test]
    fn whoever_writes_the_install_command_gets_an_environment_for_it() {
        let app = [("requirements.txt", "flask\ngunicorn\n"), ("app.py", "app = Flask(__name__)\n")];
        let steps = |files: &[(&str, &str)], config: &str| {
            let p = with_config(files, config);
            assert_eq!(p.path, [".venv/bin"]);
            let wants = crate::wanted_tools(Path::new("/nowhere"), &p).unwrap();
            assert!(wants.iter().any(|w| w.tool == "python" && w.system.is_none()), "the server's own Python cannot make one");
            [p.install.into_iter().collect(), p.build].concat()
        };
        let usual = "[build]\ninstall = \"pip install -r requirements.txt\"\n[app]\nstart = \"gunicorn app:app\"\n";
        assert_eq!(steps(&app, usual), [MAKE_VENV, "pip install -r requirements.txt"]);
        // The app is in a folder of its own, so this is not seen as a Python app.
        let below = "[build]\ninstall = \"cd api && pip install -r requirements.txt\"\ncommands = [\"true\"]\n[app]\nstart = \"cd api && gunicorn app:app\"\n";
        assert_eq!(steps(&[("api/requirements.txt", "flask\n")], below), [MAKE_VENV, "cd api && pip install -r requirements.txt", "true"]);
        // Commands that make one keep doing that.
        let own = "python3 -m venv .venv && .venv/bin/pip install -r requirements.txt";
        assert_eq!(steps(&app, &format!("[build]\ninstall = \"{own}\"\n")), [own]);
    }

    #[test]
    fn a_settings_name_with_a_million_parts_does_not_fill_the_memory() {
        let manage = format!("DJANGO_SETTINGS_MODULE', '{}x'", "x.".repeat(1_000_000));
        assert_eq!(cmd(&plan(&[("requirements.txt", "django\n"), ("manage.py", &manage), ("site/wsgi.py", "")])), "gunicorn --bind 127.0.0.1:$PORT --threads 4 site.wsgi:application");
    }

    #[test]
    fn an_app_that_cannot_be_started_says_which_setting_to_fill_in() {
        let d = repo(&[("requirements.txt", "requests\n"), ("bot.py", "")]);
        let e = detect(d.path(), &ProjectConfig::default()).unwrap_err().to_string();
        assert!(e.contains("start command in the project's settings") && e.contains("`start` under [app]"), "{e}");
        // With it filled in, the packages are still installed.
        let cfg = rhinoserve_core::config::parse("[app]\nstart = \"python3 bot.py\"\n").unwrap().0;
        let p = detect(d.path(), &cfg).unwrap();
        assert_eq!((p.stack.as_str(), cmd(&p), p.install.is_some()), ("python", "python3 bot.py", true));
    }

    #[test]
    fn a_package_json_for_styles_does_not_make_it_a_node_app_and_a_requirements_file_no_python_one() {
        let python = [("requirements.txt", "flask\ngunicorn\n"), ("app.py", "app = Flask(__name__)\n")];
        assert_eq!(plan(&[&python[..], &[("package.json", r#"{"main":"index.js"}"#)]].concat()).stack, "python");
        assert_eq!(plan(&[&python[..], &[("package.json", r#"{"scripts":{"start":"node ."}}"#)]].concat()).stack, "node");
        assert_eq!(plan(&[("requirements.txt", "requests\n"), ("index.html", "")]).stack, "static");
    }

    #[test]
    fn names_that_are_no_module_never_reach_the_command() {
        let d = repo(&[("requirements.txt", "django\n"), ("manage.py", "DJANGO_SETTINGS_MODULE', 'x;id.settings'"), ("x;id/wsgi.py", ""), ("a b/wsgi.py", "")]);
        assert!(detect(d.path(), &ProjectConfig::default()).is_err());
    }
}

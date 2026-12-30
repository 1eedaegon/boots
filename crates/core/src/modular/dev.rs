//! `boots dev` runs a workspace of flows as it is written; `boots check` says
//! what is wrong with it in as few lines as it takes.

use super::{Component, Workspace, execute::npm_install, execute::run, plan::npm};
use anyhow::{Context, Result, bail, ensure};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};

/// Where the types of the client are written.
const SCHEMA: &str = "apps/client/web/src/schema.ts";
/// Settings of this machine, never committed.
const SETTINGS: &str = ".env.local";
/// What the server keeps while it is developed, unless the settings name a database.
const DEV_STORE: &str = "file:target/dev-data.json";
/// Has the server print mail instead of sending it.
const PRINT_MAIL: &str = "print";
/// Where the web app is, for the links in mail.
const DEV_WEB: &str = "http://localhost:3000";
const LOOK: Duration = Duration::from_millis(300);
/// How much is printed of what one tool finds wrong.
const MOST_LINES: usize = 60;

/// The native apps to run next to the server and the web app.
#[derive(Debug, Clone, Copy, Default)]
pub struct Clients {
    pub desktop: bool,
    pub ios: bool,
    pub android: bool,
}

pub fn dev(root: &Path, config: &Workspace, clients: Clients) -> Result<()> {
    ensure_flow(config, "dev")?;
    ensure!(
        config.desktop || !clients.desktop,
        "This workspace has no desktop app"
    );
    ensure!(
        config.mobile || !(clients.ios || clients.android),
        "This workspace has no mobile app"
    );
    let stopping = Arc::new(AtomicBool::new(false));
    let told = Arc::clone(&stopping);
    ctrlc::set_handler(move || told.store(true, Ordering::SeqCst))?;

    if config.web.is_some() {
        npm_install(root)?;
    }
    let mut seen = changed_at(root);
    let mut server = Server::new(root, config)?;
    server.restart()?;
    let mut others = Vec::new();
    if config.web.is_some() {
        let web = root.join(Component::Web.path());
        others.push(Running::start(node(root, "vite", &web))?);
        println!("web app: http://localhost:3000");
    }
    for command in native_apps(root, clients)? {
        others.push(Running::start(command)?);
    }
    while !stopping.load(Ordering::SeqCst) {
        std::thread::sleep(LOOK);
        let now = changed_at(root);
        if now != seen {
            seen = now;
            server.restart()?;
        }
        for other in &mut others {
            if let Some(status) = other.0.try_wait()? {
                bail!("One of the apps stopped with {status}");
            }
        }
    }
    Ok(())
}

pub(super) fn ensure_flow(config: &Workspace, command: &str) -> Result<()> {
    ensure!(
        config.flow,
        "boots {command} is for workspaces made with boots app or --server flow"
    );
    Ok(())
}

/// A process that is stopped, with all it started, when this is dropped.
struct Running(Child);

impl Running {
    fn start(mut command: Command) -> Result<Self> {
        command.stdin(Stdio::null());
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut command, 0);
        let child = command
            .spawn()
            .with_context(|| format!("Starting {}", command.get_program().display()))?;
        Ok(Self(child))
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let id = self.0.id();
        let stop = if cfg!(unix) {
            Command::new("kill")
                .args(["-TERM", "--", &format!("-{id}")])
                .stderr(Stdio::null())
                .status()
        } else {
            Command::new("taskkill")
                .args(["/T", "/F", "/PID", &id.to_string()])
                .stdout(Stdio::null())
                .status()
        };
        if !stop.is_ok_and(|status| status.success()) {
            // It is gone already, or this is all that is left to try.
            let _ = self.0.kill();
        }
        let _ = self.0.wait();
    }
}

struct Server<'a> {
    root: &'a Path,
    config: &'a Workspace,
    settings: Vec<(String, String)>,
    running: Option<Running>,
}

impl<'a> Server<'a> {
    fn new(root: &'a Path, config: &'a Workspace) -> Result<Self> {
        let mut settings = settings(root)?;
        for (name, value) in [
            ("DATABASE_URL", DEV_STORE),
            ("SMTP_URL", PRINT_MAIL),
            ("APP_URL", DEV_WEB),
        ] {
            if !settings.iter().any(|(set, _)| set == name) {
                settings.push((name.to_owned(), value.to_owned()));
            }
        }
        Ok(Self {
            root,
            config,
            settings,
            running: None,
        })
    }

    /// Builds the server and has it take the place of the one running, which
    /// goes on if there is something wrong with the new one.
    fn restart(&mut self) -> Result<()> {
        let package = Component::Api.package(&self.config.name);
        let built = Command::new("cargo")
            .args(["build", "-q", "-p", &package])
            .current_dir(self.root)
            .status()
            .context("Starting cargo")?;
        if !built.success() {
            eprintln!("the server was not built; it is tried again when a file changes");
            return Ok(());
        }
        let binary = binary(self.root, &package)?;
        if !write_types(self.root, self.config, &binary)?.is_empty() {
            return Ok(());
        }
        self.running = None;
        let mut server = Command::new(binary);
        server
            .current_dir(self.root)
            .envs(self.settings.iter().cloned());
        self.running = Some(Running::start(server)?);
        Ok(())
    }
}

/// Has the server write the client's types, which also looks through app.yaml.
/// What is wrong with it is printed and handed back.
fn write_types(root: &Path, config: &Workspace, binary: &Path) -> Result<String> {
    let mut command = Command::new(binary);
    if config.web.is_some() {
        command.args(["types", SCHEMA]);
    } else {
        command.arg("check").stdout(Stdio::null());
    }
    let output = command.current_dir(root).output()?;
    let said = String::from_utf8_lossy(&output.stderr).into_owned();
    if output.status.success() {
        return Ok(String::new());
    }
    eprint!("{said}");
    Ok(said)
}

/// The debug binary of `package`, wherever cargo puts it.
fn binary(root: &Path, package: &str) -> Result<PathBuf> {
    let output = Command::new("cargo")
        .args(["metadata", "--format-version", "1", "--no-deps"])
        .current_dir(root)
        .output()?;
    let metadata: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    let target = metadata["target_directory"]
        .as_str()
        .context("Cargo names no target directory")?;
    let name = format!("{package}{}", std::env::consts::EXE_SUFFIX);
    Ok(Path::new(target).join("debug").join(name))
}

/// The `NAME=value` lines of the settings, if there are any.
fn settings(root: &Path) -> Result<Vec<(String, String)>> {
    let path = root.join(SETTINGS);
    if !path.is_file() {
        return Ok(Vec::new());
    }
    let text = std::fs::read_to_string(path)?;
    let lines = text.lines().map(str::trim);
    lines
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(|line| {
            let (name, value) = line
                .split_once('=')
                .with_context(|| format!("{SETTINGS}: `{line}` is not NAME=value"))?;
            let value = value.trim().trim_matches(['"', '\'']);
            Ok((name.trim().to_owned(), value.to_owned()))
        })
        .collect()
}

/// When a file the server is made of last changed.
fn changed_at(root: &Path) -> Option<SystemTime> {
    fn latest(path: &Path) -> Option<SystemTime> {
        let entries = std::fs::read_dir(path).ok()?;
        entries
            .flatten()
            .filter_map(|entry| match entry.file_type() {
                Ok(kind) if kind.is_dir() => latest(&entry.path()),
                _ => entry.metadata().ok()?.modified().ok(),
            })
            .max()
    }
    latest(&root.join("crates"))
}

/// A tool that npm installed at the root, run by node itself so that it is not
/// left behind when it is stopped.
fn node(root: &Path, tool: &str, dir: &Path) -> Command {
    let path = root.join("node_modules/.bin").join(tool);
    let mut command = if cfg!(windows) {
        Command::new(path.with_extension("cmd"))
    } else {
        Command::new(path)
    };
    command.current_dir(dir);
    command
}

fn native_apps(root: &Path, clients: Clients) -> Result<Vec<Command>> {
    // The web app runs already.
    const NO_WEB: &str = r#"{"build":{"beforeDevCommand":""}}"#;
    let mut commands = Vec::new();
    if clients.desktop {
        let mut command = node(root, "tauri", &root.join(Component::Desktop.path()));
        command.args(["dev", "--config", NO_WEB]);
        commands.push(command);
    }
    let dir = root.join(Component::Mobile.path());
    for (wanted, platform, project) in [
        (clients.ios, "ios", "apple"),
        (clients.android, "android", "android"),
    ] {
        if !wanted {
            continue;
        }
        if !dir.join("src-tauri/gen").join(project).is_dir() {
            run(
                &dir,
                npm(),
                &["run", "tauri", "--", platform, "init", "--ci"],
            )?;
        }
        let mut command = node(root, "tauri", &dir);
        command.args([platform, "dev", "--config", NO_WEB]);
        commands.push(command);
    }
    Ok(commands)
}

/// Formats, lints and tests what was written, and prints only what is wrong.
pub fn check(root: &Path, config: &Workspace) -> Result<()> {
    ensure_flow(config, "check")?;
    let began = Instant::now();
    let packages: Vec<String> = config
        .components()
        .into_iter()
        .filter(|component| component.is_rust())
        .map(|component| component.package(&config.name))
        .collect();
    let cargo = |args: &[&str], after: &[&str]| {
        let mut command = Command::new("cargo");
        command.args(args).current_dir(root);
        for package in &packages {
            command.args(["-p", package]);
        }
        command.args(after);
        command
    };
    if has_cargo_tool(root, "fmt") {
        quiet("cargo fmt", cargo(&["fmt"], &[]))?;
    }
    if has_cargo_tool(root, "clippy") {
        let args = ["clippy", "-q", "--no-deps", "--all-targets"];
        quiet("cargo clippy", cargo(&args, &["--", "-D", "warnings"]))?;
    }
    let api = Component::Api.package(&config.name);
    let mut build = Command::new("cargo");
    build.args(["build", "-q", "-p", &api]).current_dir(root);
    quiet("cargo build", build)?;
    ensure!(
        write_types(root, config, &binary(root, &api)?)?.is_empty(),
        "app.yaml has to be put right first"
    );
    let web = config.web.is_some().then(|| {
        let root = root.to_owned();
        std::thread::spawn(move || check_web(&root))
    });
    let tested = quiet("cargo test", cargo(&["test", "-q"], &[]));
    if let Some(web) = web {
        // Both are told, so that both can be put right at once.
        let web = web.join().expect("the check of the web app does not panic");
        if let (Err(web), Err(tested)) = (&web, &tested) {
            bail!("{tested}; {web}");
        }
        web?;
    }
    tested?;
    println!("ok ({:.1} s)", began.elapsed().as_secs_f32());
    Ok(())
}

/// Runs the engine's own tests, which `check` leaves out.
pub(super) fn test_engine(root: &Path) -> Result<()> {
    let mut command = Command::new("cargo");
    command.args(["test", "-q", "-p", "flow"]).current_dir(root);
    quiet("cargo test -p flow", command)
}

fn check_web(root: &Path) -> Result<()> {
    npm_install(root)?;
    let dir = root.join(Component::Web.path());
    let mut types = node(root, "tsc", &dir);
    types.args(["-b", "--pretty", "false"]);
    quiet("tsc", types)?;
    let mut lint = node(root, "eslint", &dir);
    lint.arg(".");
    quiet("eslint", lint)
}

fn has_cargo_tool(root: &Path, tool: &str) -> bool {
    let asked = Command::new("cargo")
        .args([tool, "--version"])
        .current_dir(root)
        .output();
    asked.is_ok_and(|output| output.status.success())
}

/// Runs `command`; if it fails, prints what it said without what says nothing.
fn quiet(name: &str, mut command: Command) -> Result<()> {
    let output = command
        .env("CARGO_TERM_COLOR", "never")
        .env("NO_COLOR", "1")
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("Starting {name}"))?;
    if output.status.success() {
        return Ok(());
    }
    let said = [output.stdout, output.stderr].concat();
    print!("{}", telling(&String::from_utf8_lossy(&said)));
    bail!("{name} failed");
}

/// The lines of `said` that help to put it right, the first of them if many.
fn telling(said: &str) -> String {
    const NOISE: [&str; 10] = [
        "running ",
        "test result: ",
        "failures:",
        "error: test failed",
        "error: could not compile",
        "note: run with `RUST_BACKTRACE",
        "= note: `#[",
        "= note: `-D",
        "= help: to override",
        "= help: for further information",
    ];
    let mut blank = true;
    let lines: Vec<&str> = said
        .lines()
        .map(str::trim_end)
        .filter(|line| {
            let text = line.trim_start();
            let noise = NOISE.iter().any(|noise| text.starts_with(noise))
                || !text.is_empty() && text.chars().all(|c| ".F ".contains(c));
            let doubled = text.is_empty() && blank;
            if !noise {
                blank = text.is_empty();
            }
            !noise && !doubled
        })
        .collect();
    let mut out: String = lines
        .iter()
        .take(MOST_LINES)
        .map(|line| format!("{line}\n"))
        .collect();
    if lines.len() > MOST_LINES {
        out.push_str(&format!("… {} lines more\n", lines.len() - MOST_LINES));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_a_failed_test_run_says_is_cut_to_what_failed() {
        let said = "\nrunning 2 tests\n.F\nfailures:\n\n---- a stdout ----\n\nthread 'a' panicked at tests/app.rs:9:5:\nleft: 1\nright: 2\nnote: run with `RUST_BACKTRACE=1` environment variable to display a backtrace\n\n\nfailures:\n    a\n\ntest result: FAILED. 1 passed; 1 failed\n\nerror: test failed, to rerun pass `-p x`\n";
        assert_eq!(
            telling(said),
            "---- a stdout ----\n\nthread 'a' panicked at tests/app.rs:9:5:\nleft: 1\nright: 2\n\n    a\n\n"
        );
    }

    #[test]
    fn a_flood_of_errors_is_cut_short() {
        let said = "error: x\n".repeat(MOST_LINES + 5);
        let told = telling(&said);
        assert_eq!(told.lines().count(), MOST_LINES + 1);
        assert!(told.ends_with("… 5 lines more\n"));
    }

    #[test]
    fn settings_are_read_without_comments_and_quotes() {
        let dir = tempfile::tempdir().unwrap();
        assert!(settings(dir.path()).unwrap().is_empty());
        std::fs::write(dir.path().join(SETTINGS), "# mine\nA=1\n\nB = \"x=y\"\n").unwrap();
        let read = settings(dir.path()).unwrap();
        assert_eq!(
            read,
            [
                ("A".to_owned(), "1".to_owned()),
                ("B".to_owned(), "x=y".to_owned())
            ]
        );
        std::fs::write(dir.path().join(SETTINGS), "nonsense").unwrap();
        assert!(settings(dir.path()).is_err());
    }
}

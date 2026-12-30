//! Replaces the engine in an existing workspace with the one in this version of boots.

use super::{Workspace, dev, flow};
use crate::{TemplateEngine, Templates};
use anyhow::{Context, Result, bail, ensure};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

/// Version and hashes of the files as boots wrote them. Used to detect local edits.
const SUMS: &str = "crates/flow/.boots.sums";
/// Hashes of the 0.2.1 templates. That version did not write `SUMS`.
const FIRST_SUMS: &str = "modular/flow/engine-0.2.1.sums";
const VERSION: &str = env!("CARGO_PKG_VERSION");
/// Files outside `crates/flow` that must match the engine version.
const WITH_ENGINE: [(&str, &str); 1] = [("modular/flow/base/AGENTS.md", "AGENTS.md")];
const WITH_WEB: [(&str, &str); 5] = [
    ("modular/flow/web/src/api.ts", "apps/client/web/src/api.ts"),
    (
        "modular/flow/web/src/Keys.tsx",
        "apps/client/web/src/Keys.tsx",
    ),
    (
        "modular/flow/web/src/OrgProvider.tsx",
        "apps/client/web/src/OrgProvider.tsx",
    ),
    (
        "modular/flow/web/src/Orgs.tsx",
        "apps/client/web/src/Orgs.tsx",
    ),
    (
        "modular/flow/web/src/SignIn.tsx",
        "apps/client/web/src/SignIn.tsx",
    ),
];

type Files = BTreeMap<String, String>;

#[derive(Debug, Clone, Copy, Default)]
pub struct Upgrade {
    /// Print the changes without writing them.
    pub dry_run: bool,
    /// Replace files that were edited, keeping a copy of each as `FILE.orig`.
    pub force: bool,
    /// Do not run the checks and tests afterwards.
    pub no_test: bool,
}

struct Sums {
    version: String,
    files: Files,
}

impl Sums {
    fn parse(text: &str) -> Result<Self> {
        let mut lines = text.lines();
        let version = lines
            .next()
            .and_then(|line| line.strip_prefix("boots "))
            .context("Missing version")?;
        let files = lines
            .map(|line| {
                let (hash, path) = line.split_once("  ").context("Invalid line")?;
                Ok((path.to_owned(), hash.to_owned()))
            })
            .collect::<Result<_>>()?;
        Ok(Self {
            version: version.to_owned(),
            files,
        })
    }

    fn of(files: &Files) -> String {
        let lines = files
            .iter()
            .map(|(path, text)| format!("{}  {path}\n", hash(text)));
        format!("boots {VERSION}\n{}", lines.collect::<String>())
    }
}

/// What an upgrade does to the files of a workspace.
#[derive(Debug, Default)]
struct Plan {
    write: Vec<String>,
    delete: Vec<String>,
    /// Edited locally and also changed in this version.
    conflicts: Vec<String>,
    /// Edited locally and not changed in this version.
    keep: Vec<String>,
}

/// SHA-256 with line endings normalized, since git may check files out with CRLF.
fn hash(text: &str) -> String {
    let digest = Sha256::digest(text.replace("\r\n", "\n").as_bytes());
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The files that `upgrade` manages, as this version of boots generates them.
fn managed(config: &Workspace) -> Result<Files> {
    let mut engine = TemplateEngine::new();
    engine.set("project_name", &config.name);
    let prefix = "modular/flow/engine/";
    let sources = Templates::list_templates(prefix).into_iter().map(|source| {
        let path = format!("{}/{}", flow::ENGINE_PATH, &source[prefix.len()..]);
        (source, path)
    });
    let web = config.web.map_or(&[][..], |_| &WITH_WEB[..]);
    let others = WITH_ENGINE.iter().chain(web);
    let others = others.map(|(source, path)| ((*source).to_owned(), (*path).to_owned()));
    sources
        .chain(others)
        .map(|(source, path)| {
            let text = Templates::get_template(&source)
                .with_context(|| format!("Missing template {source}"))?;
            Ok((path, engine.render(&text)))
        })
        .collect()
}

/// Records the generated files so that a later upgrade can detect edits.
pub(super) fn write_sums(root: &Path, config: &Workspace) -> Result<()> {
    record(root, &managed(config)?)
}

fn record(root: &Path, files: &Files) -> Result<()> {
    fs::write(root.join(SUMS), Sums::of(files)).with_context(|| format!("Writing {SUMS}"))
}

/// Web files that the app has under a name that boots uses only since a later version.
fn unrelated(current: &Files, recorded: &Files, new: &Files) -> Vec<String> {
    let differs =
        |path: &str, text: &str| current.get(path).is_some_and(|own| hash(own) != hash(text));
    new.iter()
        .filter(|(path, text)| {
            path.starts_with("apps/") && !recorded.contains_key(*path) && differs(path, text)
        })
        .map(|(path, _)| path.clone())
        .collect()
}

fn read(root: &Path, path: &str) -> Result<Option<String>> {
    match fs::read_to_string(root.join(path)) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("Reading {path}")),
    }
}

/// The recorded hashes. Without a record the workspace is taken for one made by 0.2.1.
fn recorded(root: &Path, config: &Workspace) -> Result<Sums> {
    if let Some(text) = read(root, SUMS)? {
        return Sums::parse(&text).with_context(|| format!("Reading {SUMS}"));
    }
    let text = Templates::get_template(FIRST_SUMS).context("Missing hashes of 0.2.1")?;
    let mut sums = Sums::parse(&text)?;
    sums.files
        .retain(|path, _| config.web.is_some() || !path.starts_with("apps/"));
    // Those hashes are of the templates, before the project name was filled in.
    for (path, expected) in &mut sums.files {
        if let Some(text) = read(root, path)?
            && hash(&text.replace(&config.name, "{{project_name}}")) == *expected
        {
            *expected = hash(&text);
        }
    }
    Ok(sums)
}

fn plan(current: &Files, recorded: &Files, new: &Files) -> Plan {
    let mut plan = Plan::default();
    for (path, text) in new {
        let (wanted, before) = (hash(text), recorded.get(path));
        let list = match current.get(path).map(|text| hash(text)) {
            Some(now) if now == wanted => continue,
            now if now.as_ref() == before => &mut plan.write,
            _ if before == Some(&wanted) => &mut plan.keep,
            _ => &mut plan.conflicts,
        };
        list.push(path.clone());
    }
    for (path, before) in recorded.iter().filter(|(path, _)| !new.contains_key(*path)) {
        match current.get(path).map(|text| hash(text)) {
            None => {}
            Some(now) if now == *before => plan.delete.push(path.clone()),
            Some(_) => plan.conflicts.push(path.clone()),
        }
    }
    plan
}

fn version(text: &str) -> Vec<u64> {
    let numbers = text.split(['-', '+']).next().unwrap_or_default().split('.');
    numbers.map(|part| part.parse().unwrap_or(0)).collect()
}

/// Upgrades the engine and then checks and tests the workspace.
pub fn upgrade(root: &Path, config: &Workspace, options: Upgrade) -> Result<()> {
    dev::ensure_flow(config, "upgrade")?;
    let mut new = managed(config)?;
    let recorded = recorded(root, config)?;
    let mut current = Files::new();
    for path in new.keys().chain(recorded.files.keys()) {
        if let Some(text) = read(root, path)? {
            current.insert(path.clone(), text);
        }
    }
    ensure!(
        version(&recorded.version) <= version(VERSION),
        "This workspace uses the engine of boots {}, which is newer than {VERSION}. Update boots first: cargo install --locked boots",
        recorded.version
    );
    for path in unrelated(&current, &recorded.files, &new) {
        println!("not from boots, kept: {path}");
        new.remove(&path);
    }
    let plan = plan(&current, &recorded.files, &new);
    show(&plan);
    if !plan.conflicts.is_empty() && !options.force {
        bail!(
            "{} edited file(s) also changed in boots {VERSION}. Nothing was written. Run `boots upgrade --force` to replace them; each edited file is kept as FILE.orig",
            plan.conflicts.len()
        );
    }
    if options.dry_run {
        return Ok(());
    }
    if plan.write.is_empty() && plan.delete.is_empty() && plan.conflicts.is_empty() {
        record(root, &new)?;
        println!("The engine is up to date (boots {VERSION})");
        return Ok(());
    }
    apply(root, &plan, &current, &new)?;
    record(root, &new)?;
    println!("Engine upgraded: boots {} -> {VERSION}", recorded.version);
    if options.no_test {
        println!("Tests were not run. Before you deploy, run: boots check && cargo test -p flow");
        return Ok(());
    }
    test(root, config)
}

fn show(plan: &Plan) {
    for (label, paths) in [
        ("update", &plan.write),
        ("delete", &plan.delete),
        ("edited, kept", &plan.keep),
        ("edited, conflict", &plan.conflicts),
    ] {
        for path in paths {
            println!("{label}: {path}");
        }
    }
}

fn apply(root: &Path, plan: &Plan, current: &Files, new: &Files) -> Result<()> {
    let edited = plan
        .conflicts
        .iter()
        .filter_map(|path| Some((format!("{path}.orig"), current.get(path)?)));
    let copies: Vec<(String, &String)> = edited.collect();
    for (copy, _) in &copies {
        ensure!(
            !root.join(copy).exists(),
            "{copy} already exists. Move or delete it first"
        );
    }
    for (copy, text) in copies {
        fs::write(root.join(&copy), text).with_context(|| format!("Writing {copy}"))?;
    }
    for path in plan.write.iter().chain(&plan.conflicts) {
        let Some(text) = new.get(path) else {
            continue;
        };
        let file = root.join(path);
        if let Some(dir) = file.parent() {
            fs::create_dir_all(dir)?;
        }
        fs::write(&file, text).with_context(|| format!("Writing {path}"))?;
    }
    let dropped = plan
        .conflicts
        .iter()
        .filter(|path| !new.contains_key(*path));
    for path in plan.delete.iter().chain(dropped) {
        if root.join(path).exists() {
            fs::remove_file(root.join(path)).with_context(|| format!("Deleting {path}"))?;
        }
    }
    Ok(())
}

fn test(root: &Path, config: &Workspace) -> Result<()> {
    println!("Running boots check and the engine tests");
    dev::check(root, config)
        .and_then(|()| dev::test_engine(root))
        .context("The engine was replaced, but the checks failed. Fix the errors above and run: boots check && cargo test -p flow")?;
    if std::env::var_os("TEST_DATABASE_URL").is_none() {
        println!(
            "The engine was tested in memory only. To test it on PostgreSQL, set TEST_DATABASE_URL to an empty database and run: cargo test -p flow"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn files(pairs: &[(&str, &str)]) -> Files {
        let own = |(path, text): &(&str, &str)| ((*path).to_owned(), (*text).to_owned());
        pairs.iter().map(own).collect()
    }

    fn hashes(files: &Files) -> Files {
        let hashed = |(path, text): (&String, &String)| (path.clone(), hash(text));
        files.iter().map(hashed).collect()
    }

    #[test]
    fn edited_files_are_kept_or_reported_as_conflicts() {
        let old = files(&[
            ("same", "1"),
            ("changed", "1\n"),
            ("edited", "1"),
            ("both", "1"),
            ("gone", "1"),
        ]);
        let now = files(&[
            ("same", "1"),
            ("changed", "1\r\n"),
            ("edited", "x"),
            ("both", "x"),
            ("gone", "1"),
        ]);
        let new = files(&[
            ("same", "1"),
            ("changed", "2"),
            ("edited", "1"),
            ("both", "2"),
            ("added", "2"),
        ]);
        let plan = plan(&now, &hashes(&old), &new);
        assert_eq!(plan.write, ["added", "changed"]);
        assert_eq!(plan.keep, ["edited"]);
        assert_eq!(plan.conflicts, ["both"]);
        assert_eq!(plan.delete, ["gone"]);
    }

    #[test]
    fn a_web_file_the_app_had_before_is_not_replaced() {
        let web = "apps/client/web/src/Orgs.tsx";
        let (own, boots) = (files(&[(web, "own")]), files(&[(web, "boots")]));
        let none = Files::new();
        assert_eq!(unrelated(&own, &none, &boots), [web]);
        assert!(unrelated(&own, &hashes(&boots), &boots).is_empty());
        assert!(unrelated(&boots, &none, &boots).is_empty());
        assert!(unrelated(&none, &none, &boots).is_empty());
    }

    #[test]
    fn versions_are_compared_by_number() {
        assert!(version("0.2.10") > version("0.2.9"));
        assert_eq!(version("1.0.0-rc.1"), version("1.0.0"));
    }

    #[test]
    fn the_record_can_be_read_back() {
        let written = files(&[("a b", "1"), ("c", "2")]);
        let read = Sums::parse(&Sums::of(&written)).unwrap();
        assert_eq!(read.version, VERSION);
        assert_eq!(read.files, hashes(&written));
    }
}

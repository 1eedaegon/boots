#[allow(dead_code)]
mod common;

use common::{TempProject, project_path, run_boots_command};
use std::fs;
use std::path::{Path, PathBuf};

const SUMS: &str = "crates/flow/.boots.sums";
const CHANGED: &str = "crates/flow/src/run.rs";
const OTHER: &str = "crates/flow/src/store.rs";

fn new_app(temp: &TempProject) -> PathBuf {
    let made = run_boots_command(&["app", "shop"], temp.path());
    assert!(made.success, "{}", made.stderr);
    project_path(temp, "shop")
}

/// Makes `CHANGED` look like an older version that boots generated.
fn age(project: &Path) -> String {
    let current = fs::read_to_string(project.join(CHANGED)).unwrap();
    fs::copy(project.join(OTHER), project.join(CHANGED)).unwrap();
    let sums = fs::read_to_string(project.join(SUMS)).unwrap();
    let line = |path: &str| {
        let found = sums.lines().find(|line| line.ends_with(path));
        found.unwrap().to_owned()
    };
    let old = line(OTHER).replace(OTHER, CHANGED);
    let sums = sums.replace(&line(CHANGED), &old);
    fs::write(project.join(SUMS), sums).unwrap();
    current
}

#[test]
fn a_new_app_is_up_to_date() {
    let temp = TempProject::new();
    let project = new_app(&temp);
    let done = run_boots_command(&["upgrade"], &project);
    assert!(done.success, "{}", done.stderr);
    assert!(done.stdout.contains("up to date"), "{}", done.stdout);
}

#[test]
fn an_old_engine_is_replaced_and_untested_upgrades_print_the_test_command() {
    let temp = TempProject::new();
    let project = new_app(&temp);
    let current = age(&project);
    let read = || fs::read_to_string(project.join(CHANGED)).unwrap();

    let listed = run_boots_command(&["upgrade", "--dry-run"], &project);
    assert!(listed.stdout.contains(&format!("update: {CHANGED}")));
    assert_ne!(read(), current);

    let done = run_boots_command(&["upgrade", "--no-test"], &project);
    assert!(done.success, "{}", done.stderr);
    assert!(done.stdout.contains("boots check && cargo test -p flow"));
    assert_eq!(read(), current);
}

#[test]
fn an_edited_file_is_replaced_only_with_force_and_a_copy_is_kept() {
    let temp = TempProject::new();
    let project = new_app(&temp);
    let current = age(&project);
    fs::write(project.join(CHANGED), "// edited").unwrap();

    let refused = run_boots_command(&["upgrade", "--no-test"], &project);
    assert!(!refused.success && refused.stderr.contains("--force"));
    let read = |path: &str| fs::read_to_string(project.join(path)).unwrap();
    assert_eq!(read(CHANGED), "// edited");

    let forced = run_boots_command(&["upgrade", "--no-test", "--force"], &project);
    assert!(forced.success, "{}", forced.stderr);
    assert_eq!(read(CHANGED), current);
    assert_eq!(read(&format!("{CHANGED}.orig")), "// edited");
}

#[test]
fn an_engine_from_a_newer_boots_is_left_alone() {
    let temp = TempProject::new();
    let project = new_app(&temp);
    let sums = fs::read_to_string(project.join(SUMS)).unwrap();
    let (_, files) = sums.split_once('\n').unwrap();
    fs::write(project.join(SUMS), format!("boots 999.0.0\n{files}")).unwrap();
    let refused = run_boots_command(&["upgrade"], &project);
    assert!(!refused.success && refused.stderr.contains("newer"));
}

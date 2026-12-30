#[allow(dead_code)]
mod common;

use common::{TempProject, project_path, run_boots_command};
use std::path::{Path, PathBuf};
use std::process::Command;

fn files(dir: &Path) -> Vec<PathBuf> {
    let entries = std::fs::read_dir(dir).unwrap().flatten();
    entries
        .flat_map(|entry| match entry.file_type().unwrap().is_dir() {
            true => files(&entry.path()),
            false => vec![entry.path()],
        })
        .collect()
}

#[test]
fn one_command_makes_a_backend_and_three_apps_that_share_a_ui() {
    let temp = TempProject::new();
    let app = run_boots_command(&["app", "flow-app"], temp.path());
    assert!(app.success, "{}", app.stderr);
    let project = project_path(&temp, "flow-app");
    for file in [
        "AGENTS.md",
        "CLAUDE.md",
        ".ignore",
        "crates/flow/Cargo.toml",
        "crates/core/app.yaml",
        "crates/server/api/src/main.rs",
        "apps/client/web/src/api.ts",
        "apps/client/web/.env.native",
        "apps/client/desktop/src-tauri/tauri.conf.json",
        "apps/client/mobile/src-tauri/tauri.conf.json",
        "deploy/compose.yaml",
    ] {
        assert!(project.join(file).is_file(), "{file}");
    }
    for file in files(&project) {
        let Ok(text) = std::fs::read_to_string(&file) else {
            continue;
        };
        for left in ["{{project_name", "{{component", "{{web_", "{{app_"] {
            assert!(!text.contains(left), "{left} is left in {}", file.display());
        }
    }
    for client in ["desktop", "mobile"] {
        let dir = project.join("apps/client").join(client);
        let config = std::fs::read_to_string(dir.join("src-tauri/tauri.conf.json")).unwrap();
        assert!(config.contains("../../web/dist-native"), "{client}");
        assert!(!dir.join("src").exists(), "{client} has a UI of its own");
    }
    // Nothing runs with a key or a password that everyone knows.
    let compose = std::fs::read_to_string(project.join("deploy/compose.yaml")).unwrap();
    assert!(compose.contains("${APP_TOKEN_KEY:?") && compose.contains("${POSTGRES_PASSWORD:?"));
}

#[test]
fn a_new_app_passes_its_own_tests_and_its_client_types_are_up_to_date() {
    // The engine tests skip PostgreSQL when TEST_DATABASE_URL is not set.
    assert!(
        std::env::var_os("CI").is_none() || std::env::var_os("TEST_DATABASE_URL").is_some(),
        "TEST_DATABASE_URL must be set in CI"
    );
    let temp = TempProject::new();
    let app = run_boots_command(
        &["init", "typed-app", "--server", "flow", "--web", "vite"],
        temp.path(),
    );
    assert!(app.success, "{}", app.stderr);
    let project = project_path(&temp, "typed-app");
    let cargo = |args: &[&str]| {
        let output = Command::new("cargo")
            .args(args)
            .current_dir(&project)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "cargo {args:?}: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    };
    let tested = cargo(&["test"]);
    assert!(tested.contains("a_note_is_summarized_for_its_owner_only ... ok"));
    let types = cargo(&["run", "-q", "-p", "typed-app-api", "--", "types"]);
    let kept = std::fs::read_to_string(project.join("apps/client/web/src/schema.ts")).unwrap();
    assert_eq!(
        types, kept,
        "run boots check in a new app and keep its schema.ts"
    );
}

#[test]
fn what_does_not_go_with_flows_is_refused_and_makes_nothing() {
    for (args, told) in [
        (&["--server", "flow,grpc"][..], "stands alone"),
        (&["--server", "flow", "--cli"][..], "stands alone"),
        (&["--server", "flow", "--web", "nextjs"][..], "--web vite"),
    ] {
        let temp = TempProject::new();
        let init = run_boots_command(&[&["init", "mixed"], args].concat(), temp.path());
        assert!(!init.success, "{args:?}");
        assert!(init.stderr.contains(told), "{}", init.stderr);
        assert!(temp.path().read_dir().unwrap().next().is_none());
    }
    let temp = TempProject::new();
    assert!(run_boots_command(&["init", "plain", "--lib"], temp.path()).success);
    let check = run_boots_command(&["check"], &project_path(&temp, "plain"));
    assert!(
        !check.success && check.stderr.contains("boots app"),
        "{}",
        check.stderr
    );
}

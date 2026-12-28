#[allow(dead_code)]
mod common;

use common::{TempProject, project_path, run_boots_command};

#[test]
fn modular_workspace_lists_selected_components() {
    let temp = TempProject::new();
    let init = run_boots_command(
        &[
            "init",
            "modular-app",
            "--server",
            "api,stream",
            "--web",
            "vite",
            "--desktop",
            "--mobile",
            "--cli",
            "--lib",
        ],
        temp.path(),
    );
    assert!(init.success, "{}", init.stderr);
    let project = project_path(&temp, "modular-app");
    for file in [
        "boots.toml",
        "crates/server/api/Cargo.toml",
        "crates/server/stream/Cargo.toml",
        "crates/core/Cargo.toml",
        "crates/lib/Cargo.toml",
        "crates/cli/Cargo.toml",
        "apps/client/web/package.json",
        "apps/client/desktop/src-tauri/Cargo.toml",
        "apps/client/mobile/src-tauri/Cargo.toml",
        "tests/tests/events.rs",
    ] {
        assert!(project.join(file).is_file(), "{file}");
    }
    let plan = run_boots_command(
        &["plan", "--component", "api"],
        &project.join("crates/core"),
    );
    assert!(plan.success, "{}", plan.stderr);
    assert!(plan.stdout.contains("api"));
    assert!(plan.stdout.contains("stream"));
    assert!(plan.stdout.contains("mobile") && plan.stdout.contains("SKIP"));
    let unknown = run_boots_command(&["plan", "--component", "runtime"], &project);
    assert!(!unknown.success);
    assert!(unknown.stderr.contains("Unknown or unconfigured component"));
}

#[test]
fn standalone_library_builds_and_tests_through_boots() {
    let temp = TempProject::new();
    let init = run_boots_command(&["init", "boot-test", "--lib"], temp.path());
    assert!(init.success, "{}", init.stderr);
    let project = project_path(&temp, "boot-test");
    let build = run_boots_command(&["build", "--component", "lib"], &project);
    assert!(build.success, "{}", build.stderr);
    let test = run_boots_command(&["test"], &project);
    assert!(test.success, "{}", test.stderr);
    assert!(test.stdout.contains("test result: ok"));
}

#[test]
fn invalid_project_name_creates_no_files() {
    let temp = TempProject::new();
    let init = run_boots_command(&["init", "../invalid"], temp.path());
    assert!(!init.success);
    assert!(temp.path().read_dir().unwrap().next().is_none());
}

#[test]
fn stream_includes_api_and_tests_cross_component_delivery() {
    let temp = TempProject::new();
    let init = run_boots_command(&["init", "event-test", "--server", "stream"], temp.path());
    assert!(init.success, "{}", init.stderr);
    let project = project_path(&temp, "event-test");
    let result = run_boots_command(&["test"], &project);
    assert!(result.success, "{}", result.stderr);
    assert!(
        result
            .stdout
            .contains("publishing_over_http_delivers_an_sse_event ... ok")
    );
}

#[test]
fn incompatible_build_modes_are_reported_without_running_a_builder() {
    let temp = TempProject::new();
    let init = run_boots_command(&["init", "image-test", "--server", "api"], temp.path());
    assert!(init.success, "{}", init.stderr);
    let project = project_path(&temp, "image-test");
    let args = [
        "--component",
        "api",
        "--output",
        "image",
        "--executor",
        "host",
    ];
    let plan = run_boots_command(&[&["plan"][..], &args].concat(), &project);
    assert!(plan.success, "{}", plan.stderr);
    assert!(
        plan.stdout
            .contains("BLOCKED (OCI output requires the container executor)")
    );
    let build = run_boots_command(&[&["build"][..], &args].concat(), &project);
    assert!(!build.success);
    assert!(
        build
            .stderr
            .contains("OCI output requires the container executor")
    );
}

#[test]
fn doctor_reports_child_directory_sizes_largest_first() {
    let temp = TempProject::new();
    let root = temp.path();
    std::fs::create_dir_all(root.join("large/nested")).unwrap();
    std::fs::create_dir(root.join("small")).unwrap();
    std::fs::write(root.join("large/nested/blob"), vec![1u8; 128 * 1024]).unwrap();
    std::fs::write(root.join("small/blob"), vec![1u8; 4096]).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(root, root.join("large/loop")).unwrap();
    let result = run_boots_command(&["doctor"], root);
    assert!(result.success, "{}", result.stderr);
    let large = result
        .stdout
        .lines()
        .position(|row| row.ends_with("large"))
        .unwrap();
    let small = result
        .stdout
        .lines()
        .position(|row| row.ends_with("small"))
        .unwrap();
    assert!(large < small);
    assert!(result.stdout.contains("Total"));
}

#[cfg(unix)]
#[test]
fn build_delegates_to_the_selected_linux_backends() {
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;

    let temp = TempProject::new();
    let root = temp.path();
    let init = run_boots_command(&["init", "linux-test", "--server", "api"], root);
    assert!(init.success, "{}", init.stderr);
    let project = project_path(&temp, "linux-test");
    let bin_dir = root.join("bin");
    std::fs::create_dir(&bin_dir).unwrap();
    let commands = root.join("commands");
    for binary in ["docker", "cross"] {
        let path = bin_dir.join(binary);
        std::fs::write(
            &path,
            "#!/bin/sh\nprintf '%s %s\\n' \"${0##*/}\" \"$*\" >> \"$BOOTS_TEST_COMMANDS\"\n",
        )
        .unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let current_path = std::env::var_os("PATH").unwrap_or_default();
    let path =
        std::env::join_paths(std::iter::once(bin_dir).chain(std::env::split_paths(&current_path)))
            .unwrap();
    let boots = |args: &[&str]| -> common::CommandResult {
        Command::new(env!("CARGO_BIN_EXE_cargo-boots"))
            .args(args)
            .env("PATH", &path)
            .env("BOOTS_TEST_COMMANDS", &commands)
            .current_dir(&project)
            .output()
            .unwrap()
            .into()
    };

    let status = boots(&["status"]);
    assert!(status.success, "{}", status.stderr);
    assert!(status.stdout.contains("CONTAINER") && status.stdout.contains("IMAGE"));

    for args in [
        &[
            "build",
            "--component",
            "api",
            "--target",
            "aarch64-unknown-linux-gnu",
            "--executor",
            "container",
        ][..],
        &[
            "build",
            "--component",
            "api",
            "--target",
            "aarch64-unknown-linux-gnu",
            "--output",
            "image",
        ][..],
    ] {
        let output = boots(args);
        assert!(output.success, "{}", output.stderr);
    }
    let debug_image = boots(&[
        "build",
        "--component",
        "api",
        "--target",
        "aarch64-unknown-linux-gnu",
        "--output",
        "image",
        "--profile",
        "debug",
    ]);
    assert!(debug_image.success, "{}", debug_image.stderr);
    let log = std::fs::read_to_string(commands).unwrap();
    assert!(log.contains("--build-arg PROFILE=dev --tag linux-test-api:arm64-debug"));

    assert!(log.contains("cross build -p linux-test-api --target aarch64-unknown-linux-gnu"));
    assert!(log.contains("docker buildx build --pull --load --platform linux/arm64 --build-arg PACKAGE=linux-test-api"));
}

#[test]
fn grpc_and_graphql_share_the_api_listener() {
    let temp = TempProject::new();
    let init = run_boots_command(
        &["init", "protocol-test", "--server", "grpc,graphql,stream"],
        temp.path(),
    );
    assert!(init.success, "{}", init.stderr);
    let project = project_path(&temp, "protocol-test");
    assert!(
        project
            .join("crates/server/api/proto/service.proto")
            .is_file()
    );
    assert!(project.join("crates/server/api/src/graphql.rs").is_file());
    for file in [
        "contracts/event.schema.json",
        "contracts/openapi.yaml",
        "contracts/asyncapi.yaml",
    ] {
        assert!(project.join(file).is_file(), "{file}");
    }
    let result = run_boots_command(&["test"], &project);
    assert!(result.success, "{}", result.stderr);
    assert!(
        result
            .stdout
            .contains("grpc_and_http_share_the_listener ... ok")
    );
    assert!(
        result
            .stdout
            .contains("graphql_executes_query_and_mutation ... ok")
    );
}

#[test]
fn api_alone_has_no_additional_protocol_dependencies() {
    let temp = TempProject::new();
    let init = run_boots_command(&["init", "http-api", "--server", "api"], temp.path());
    assert!(init.success, "{}", init.stderr);
    let api = project_path(&temp, "http-api").join("crates/server/api");
    let manifest = std::fs::read_to_string(api.join("Cargo.toml")).unwrap();
    assert!(!manifest.contains("tonic"));
    assert!(!manifest.contains("async-graphql"));
    assert!(!api.join("build.rs").exists());
    assert!(!api.join("src/graphql.rs").exists());
}

#[test]
fn builds_explain_the_selected_profile() {
    let temp = TempProject::new();
    assert!(run_boots_command(&["init", "profile-test", "--lib"], temp.path()).success);
    let project = project_path(&temp, "profile-test");
    for profile in ["dev", "debug", "release"] {
        let result = run_boots_command(&["plan", "--profile", profile], &project);
        assert!(result.success, "{}", result.stderr);
        assert!(result.stdout.contains(&format!("profile: {profile}")));
    }
    let conflict = run_boots_command(&["build", "--profile", "debug", "--release"], &project);
    assert!(!conflict.success);
}

#[test]
fn api_deployment_templates_and_preview_cover_each_backend() {
    let temp = TempProject::new();
    assert!(run_boots_command(&["init", "deploy-test", "--server", "api"], temp.path()).success);
    let project = project_path(&temp, "deploy-test");
    for (backend, path, expected) in [
        ("compose", "deploy/compose.yaml", "docker compose"),
        ("helm", "deploy/helm/Chart.yaml", "helm upgrade"),
        (
            "kustomize",
            "deploy/kustomize/kustomization.yaml",
            "kubectl",
        ),
        ("systemd", "deploy/systemd/api.service", "systemctl --user"),
    ] {
        assert!(project.join(path).is_file(), "{path}");
        let mut args = vec!["deploy", "--backend", backend, "--dry-run"];
        match backend {
            "helm" | "kustomize" => args.extend(["--image", "ghcr.io/example/api:v1"]),
            "systemd" => args.extend(["--binary", "target/release/deploy-test-api"]),
            _ => {}
        }
        let result = run_boots_command(&args, &project);
        assert!(result.success, "{}", result.stderr);
        assert!(result.stdout.contains(expected), "{}", result.stdout);
    }
    let invalid = run_boots_command(
        &[
            "deploy",
            "--backend",
            "helm",
            "--image",
            "app:v1,bad=override",
            "--dry-run",
        ],
        &project,
    );
    assert!(!invalid.success);
}

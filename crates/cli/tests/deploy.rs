//! Which database an app runs on, and where: chosen when it is made or later.

#[allow(dead_code)]
mod common;

use common::{TempProject, project_path, run_boots_command};
use std::fs;
use std::path::{Path, PathBuf};

/// An app made with `args`, and what `boots.toml` says of it.
fn app(temp: &TempProject, name: &str, args: &[&str]) -> (PathBuf, String) {
    let made = run_boots_command(&[&["app", name], args].concat(), temp.path());
    assert!(made.success, "{}", made.stderr);
    let project = project_path(temp, name);
    let config = fs::read_to_string(project.join("boots.toml")).unwrap();
    (project, config)
}

fn compose(project: &Path) -> String {
    fs::read_to_string(project.join("deploy/compose.yaml")).unwrap()
}

#[test]
fn postgres_is_chosen_with_the_volume_that_keeps_its_data() {
    // The image keeps its data elsewhere from 18 on; on the wrong path it is
    // lost with the container.
    for (version, volume) in [
        ("15", "- postgres:/var/lib/postgresql/data\n"),
        ("17", "- postgres:/var/lib/postgresql/data\n"),
        ("18", "- postgres:/var/lib/postgresql\n"),
        ("19", "- postgres:/var/lib/postgresql\n"),
    ] {
        let temp = TempProject::new();
        let (project, config) = app(&temp, "chosen", &["--postgres", version]);
        assert!(
            config.contains(&format!("postgres = {version}\n")),
            "{config}"
        );
        let compose = compose(&project);
        assert!(
            compose.contains(&format!("image: postgres:{version}\n")),
            "{compose}"
        );
        assert!(compose.contains(volume), "{version}: {compose}");
    }
    let temp = TempProject::new();
    let (_, config) = app(&temp, "usual", &[]);
    assert!(config.contains("postgres = 18\n"), "{config}");
}

#[test]
fn a_version_that_does_not_fit_makes_nothing() {
    for (args, told) in [
        (&["app", "a", "--postgres", "14"][..], "15"),
        (
            &["init", "a", "--server", "api", "--postgres", "17"][..],
            "flow",
        ),
    ] {
        let temp = TempProject::new();
        let made = run_boots_command(args, temp.path());
        assert!(
            !made.success && made.stderr.contains(told),
            "{}",
            made.stderr
        );
        assert!(temp.path().read_dir().unwrap().next().is_none());
    }
}

#[test]
fn another_major_version_is_not_started_on_the_data_of_the_last() {
    let temp = TempProject::new();
    let (project, config) = app(&temp, "moved", &[]);
    fs::write(
        project.join("boots.toml"),
        config.replace("postgres = 18", "postgres = 19"),
    )
    .unwrap();
    let args = ["deploy", "--backend", "compose", "--dry-run"];
    let moved = run_boots_command(&args, &project);
    assert!(!moved.success);
    assert!(moved.stderr.contains("pg_dump"), "{}", moved.stderr);

    // The image alone is not enough: 17 keeps its data elsewhere.
    fs::write(
        project.join("boots.toml"),
        config.replace("postgres = 18", "postgres = 17"),
    )
    .unwrap();
    let usual = compose(&project);
    let file = project.join("deploy/compose.yaml");
    fs::write(&file, usual.replace("postgres:18", "postgres:17")).unwrap();
    let beside = run_boots_command(&args, &project);
    assert!(!beside.success);
    assert!(
        beside
            .stderr
            .contains("mount it at /var/lib/postgresql/data"),
        "{}",
        beside.stderr
    );
    fs::write(&file, usual).unwrap();
    fs::write(
        project.join("boots.toml"),
        config.replace("postgres = 18", "postgres = 19"),
    )
    .unwrap();

    // Once the file says the same, or runs no database of its own, it goes on.
    for image in ["postgres:19.1-alpine", "example/other:1"] {
        fs::write(&file, compose(&project).replace("postgres:18", image)).unwrap();
        let same = run_boots_command(&args, &project);
        assert!(same.success, "{image}: {}", same.stderr);
    }
}

#[test]
fn where_it_runs_is_kept_and_may_be_overruled() {
    let temp = TempProject::new();
    let (project, config) = app(&temp, "placed", &["--deploy", "cloud-run"]);
    assert!(config.contains("deploy = \"cloud-run\"\n"), "{config}");
    let image = ["--image", "docker.io/org/placed-api:v1"];
    let kept = run_boots_command(&[&["deploy", "--dry-run"], &image[..]].concat(), &project);
    assert!(
        kept.stdout.contains("gcloud run services replace"),
        "{}{}",
        kept.stdout,
        kept.stderr
    );
    let other = run_boots_command(&["deploy", "--dry-run", "--backend", "compose"], &project);
    assert!(other.stdout.contains("docker compose"), "{}", other.stderr);

    let (project, _) = app(&temp, "nowhere", &[]);
    let asked = run_boots_command(&["deploy", "--dry-run"], &project);
    assert!(!asked.success);
    for choice in ["container", "compose", "serverless", "cloud-run"] {
        assert!(asked.stderr.contains(choice), "{choice}: {}", asked.stderr);
    }
}

#[test]
fn options_of_another_backend_are_refused() {
    let temp = TempProject::new();
    let (project, _) = app(&temp, "strict", &[]);
    let image = ["--image", "docker.io/org/strict-api:v1"];
    for (args, told) in [
        (vec!["cloud-run"], "--image"),
        (
            [&["cloud-run", "--namespace", "x"][..], &image].concat(),
            "--namespace",
        ),
        (
            [&["helm", "--region", "europe-west1"][..], &image].concat(),
            "--region",
        ),
        (vec!["compose", "--project", "x"], "--project"),
    ] {
        let args = [&["deploy", "--dry-run", "--backend"][..], &args].concat();
        let refused = run_boots_command(&args, &project);
        assert!(!refused.success, "{args:?}");
        assert!(refused.stderr.contains(told), "{}", refused.stderr);
    }
}

#[cfg(unix)]
#[test]
fn cloud_run_gets_the_image_and_no_secret_in_the_open() {
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;

    let temp = TempProject::new();
    let (project, _) = app(&temp, "cloudy", &["--deploy", "cloud-run"]);
    // Stands in for gcloud: keeps what it was told and the file it was given.
    let tools = temp.path().join("tools");
    fs::create_dir(&tools).unwrap();
    let gcloud = tools.join("gcloud");
    fs::write(
        &gcloud,
        "#!/bin/sh\necho \"$@\" > \"$KEPT/args\"\ncat \"$4\" > \"$KEPT/service.yaml\"\n",
    )
    .unwrap();
    fs::set_permissions(&gcloud, fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!("{}:{}", tools.display(), std::env::var("PATH").unwrap());
    let deployed = Command::new(env!("CARGO_BIN_EXE_boots"))
        .args(["deploy", "--image", "docker.io/org/cloudy-api:v1"])
        .args(["--region", "europe-west1", "--project", "mine"])
        .current_dir(&project)
        .env("PATH", path)
        .env("KEPT", temp.path())
        .output()
        .unwrap();
    let told = String::from_utf8_lossy(&deployed.stderr);
    assert!(deployed.status.success(), "{told}");
    // The sample app has nothing that goes by time.
    assert!(!told.contains("minScale"), "{told}");

    let kept = |name: &str| fs::read_to_string(temp.path().join(name)).unwrap();
    let args = kept("args");
    assert!(args.starts_with("run services replace "), "{args}");
    assert!(
        args.ends_with(" --region europe-west1 --project mine\n"),
        "{args}"
    );
    let service = kept("service.yaml");
    assert!(
        service.contains("image: docker.io/org/cloudy-api:v1\n"),
        "{service}"
    );
    assert!(service.contains("cpu-throttling: \"false\""), "{service}");
    for secret in ["DATABASE_URL", "APP_TOKEN_KEY"] {
        let from = service.split(&format!("name: {secret}\n")).nth(1).unwrap();
        assert!(from.trim_start().starts_with("valueFrom:"), "{secret}");
    }
    // The file of the project keeps no image, so that the next one can be named.
    let own = fs::read_to_string(project.join("deploy/cloud-run/service.yaml")).unwrap();
    assert!(!own.contains("cloudy-api:v1"));
}

#[test]
fn flows_that_go_by_time_are_warned_of_where_nothing_runs_at_times() {
    let temp = TempProject::new();
    let (project, _) = app(&temp, "timely", &["--deploy", "cloud-run"]);
    let yaml = project.join("crates/core/app.yaml");
    let flows = fs::read_to_string(&yaml).unwrap();
    fs::write(
        &yaml,
        format!("{flows}\n  tidy:\n    on: every 10m\n    steps:\n      go:\n"),
    )
    .unwrap();
    let args = [
        "deploy",
        "--dry-run",
        "--image",
        "docker.io/org/timely-api:v1",
    ];
    let told = run_boots_command(&args, &project);
    assert!(
        told.success && told.stderr.contains("minScale"),
        "{}",
        told.stderr
    );

    let service = project.join("deploy/cloud-run/service.yaml");
    let one = fs::read_to_string(&service)
        .unwrap()
        .replace("minScale: \"0\"", "minScale: \"1\"");
    fs::write(&service, one).unwrap();
    let quiet = run_boots_command(&args, &project);
    assert!(
        quiet.success && !quiet.stderr.contains("minScale"),
        "{}",
        quiet.stderr
    );

    // A dry run does not promise what the real one refuses.
    let named = fs::read_to_string(&service)
        .unwrap()
        .replace("boots-api-placeholder", "example/other:1");
    fs::write(&service, named).unwrap();
    let refused = run_boots_command(&args, &project);
    assert!(!refused.success && refused.stderr.contains("image of its own"));
}

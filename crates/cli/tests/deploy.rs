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
    let (project, config) = app(&temp, "placed", &["--deploy", "vercel"]);
    assert!(config.contains("deploy = \"vercel\"\n"), "{config}");
    let kept = run_boots_command(&["deploy", "--dry-run"], &project);
    assert!(
        kept.stdout.contains("vercel deploy --prod"),
        "{}{}",
        kept.stdout,
        kept.stderr
    );
    let other = run_boots_command(&["deploy", "--dry-run", "--backend", "compose"], &project);
    assert!(other.stdout.contains("docker compose"), "{}", other.stderr);

    let (project, _) = app(&temp, "nowhere", &[]);
    let asked = run_boots_command(&["deploy", "--dry-run"], &project);
    assert!(!asked.success);
    for choice in ["container", "compose", "aws", "vercel", "cloudflare"] {
        assert!(asked.stderr.contains(choice), "{choice}: {}", asked.stderr);
    }
}

#[test]
fn only_the_stack_that_was_chosen_leaves_files() {
    let temp = TempProject::new();
    let files = [
        ("aws", &["deploy/aws/stack.yaml"][..]),
        ("vercel", &["vercel.json", ".vercelignore"]),
        (
            "cloudflare",
            &[
                "deploy/cloudflare/wrangler.jsonc",
                "deploy/cloudflare/worker.ts",
                "apps/client/web/public/_headers",
            ],
        ),
    ];
    let (usual, _) = app(&temp, "usual", &[]);
    for (chosen, own) in files {
        let (project, _) = app(&temp, &format!("on-{chosen}"), &["--deploy", chosen]);
        for (stack, files) in files {
            for file in files {
                assert_eq!(project.join(file).is_file(), stack == chosen, "{file}");
                assert!(!usual.join(file).exists(), "{file}");
            }
        }
        for file in own {
            let text = fs::read_to_string(project.join(file)).unwrap();
            // What is left in braces is for AWS to fill in.
            let left = text.replace("{{resolve:secretsmanager:", "");
            assert!(!left.contains("{{"), "{file}: {text}");
        }
    }
}

#[test]
fn each_stack_gets_a_postgres_that_it_has() {
    let temp = TempProject::new();
    let (_, config) = app(&temp, "supa", &["--deploy", "vercel"]);
    assert!(config.contains("postgres = 17\n"), "{config}");
    let (project, config) = app(&temp, "rds", &["--deploy", "aws"]);
    assert!(config.contains("postgres = 18\n"), "{config}");
    let stack = fs::read_to_string(project.join("deploy/aws/stack.yaml")).unwrap();
    assert!(stack.contains("EngineVersion: \"18\"\n"), "{stack}");

    let newer = ["app", "newer", "--deploy", "aws", "--postgres", "19"];
    let refused = run_boots_command(&newer, temp.path());
    assert!(!refused.success && refused.stderr.contains("RDS"));
    assert!(!project_path(&temp, "newer").exists());

    let (project, _) = app(&temp, "own", &["--deploy", "vercel", "--postgres", "18"]);
    let told = run_boots_command(&["deploy", "--dry-run"], &project);
    assert!(told.success && told.stderr.contains("Supabase runs PostgreSQL 17"));
}

#[test]
fn a_stack_is_for_an_app_it_can_run() {
    let temp = TempProject::new();
    for (args, told) in [
        (&["--server", "api", "--deploy", "aws"][..], "flow"),
        (&["--server", "flow", "--deploy", "vercel"], "--web"),
        (&["--server", "flow", "--deploy", "cloudflare"], "--web"),
    ] {
        let refused = run_boots_command(&[&["init", "a"], args].concat(), temp.path());
        assert!(!refused.success, "{args:?}");
        assert!(refused.stderr.contains(told), "{}", refused.stderr);
        assert!(!project_path(&temp, "a").exists());
    }
    // The desktop app brings the web app with it.
    let desktop = [
        "init",
        "b",
        "--server",
        "flow",
        "--desktop",
        "--deploy",
        "vercel",
    ];
    let made = run_boots_command(&desktop, temp.path());
    assert!(made.success, "{}", made.stderr);
}

#[test]
fn options_of_another_backend_are_refused() {
    let temp = TempProject::new();
    let (project, _) = app(&temp, "strict", &[]);
    let image = ["--image", "docker.io/org/strict-api:v1"];
    for (args, told) in [
        (vec!["aws"], "--image"),
        ([&["vercel"][..], &image].concat(), "--image"),
        (
            [&["aws", "--namespace", "x"][..], &image].concat(),
            "--namespace",
        ),
        (
            [&["helm", "--region", "eu-west-1"][..], &image].concat(),
            "--region",
        ),
    ] {
        let args = [&["deploy", "--dry-run", "--backend"][..], &args].concat();
        let refused = run_boots_command(&args, &project);
        assert!(!refused.success, "{args:?}");
        assert!(refused.stderr.contains(told), "{}", refused.stderr);
    }
}

/// Runs `boots deploy` with `args` in `project` where each of `tools` only tells what it was asked.
#[cfg(unix)]
fn deployed(temp: &TempProject, project: &Path, tools: &[&str], args: &[&str]) -> String {
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;

    let dir = temp.path().join("tools");
    fs::create_dir_all(&dir).unwrap();
    for tool in tools {
        let file = dir.join(tool);
        fs::write(&file, format!("#!/bin/sh\necho \"{tool} $@\"\n")).unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let path = format!("{}:{}", dir.display(), std::env::var("PATH").unwrap());
    let done = Command::new(env!("CARGO_BIN_EXE_boots"))
        .arg("deploy")
        .args(args)
        .current_dir(project)
        .env("PATH", path)
        .output()
        .unwrap();
    let told = String::from_utf8_lossy(&done.stderr);
    assert!(done.status.success(), "{told}");
    String::from_utf8(done.stdout).unwrap()
}

#[cfg(unix)]
#[test]
fn aws_gets_the_image_and_tells_the_address() {
    let temp = TempProject::new();
    let (project, _) = app(&temp, "cloudy", &["--deploy", "aws"]);
    let image = "123456789012.dkr.ecr.eu-west-1.amazonaws.com/cloudy-api:v1";
    let args = ["--image", image, "--region", "eu-west-1"];
    let asked = deployed(&temp, &project, &["aws"], &args);
    let (deploy, tell) = asked.trim_end().split_once('\n').unwrap();
    assert_eq!(
        deploy,
        format!(
            "aws cloudformation deploy --template-file deploy/aws/stack.yaml --stack-name cloudy \
             --capabilities CAPABILITY_IAM --parameter-overrides Image={image} --region eu-west-1"
        )
    );
    assert!(tell.starts_with("aws cloudformation describe-stacks --stack-name cloudy "));

    let readme = fs::read_to_string(project.join("README.md")).unwrap();
    assert!(readme.contains("--stack-name cloudy "), "{readme}");
    assert!(!readme.contains("{{"), "{readme}");

    // The task gets its secrets by reference, never in the open.
    let stack = fs::read_to_string(project.join("deploy/aws/stack.yaml")).unwrap();
    for secret in ["PGPASSWORD", "APP_TOKEN_KEY", "APP_ADMIN"] {
        assert!(
            stack.contains(&format!("{{ Name: {secret}, ValueFrom: !Ref ")),
            "{secret}"
        );
    }
}

#[cfg(unix)]
#[test]
fn cloudflare_gets_the_web_app_built_first() {
    let temp = TempProject::new();
    let (project, _) = app(&temp, "edge", &["--deploy", "cloudflare"]);
    let asked = deployed(&temp, &project, &["npm", "npx"], &[]);
    let asked: Vec<&str> = asked.lines().collect();
    assert!(asked[0].starts_with("npm install"), "{asked:?}");
    assert_eq!(
        asked[1..],
        [
            "npm run build -w edge-web",
            "npx --yes wrangler deploy --config deploy/cloudflare/wrangler.jsonc",
        ]
    );
}

/// What the server tells browsers never to do has to be told as well where it does not serve the pages.
#[test]
fn pages_are_guarded_wherever_they_are_served() {
    let temp = TempProject::new();
    let (vercel, _) = app(&temp, "one", &["--deploy", "vercel"]);
    let (cloudflare, _) = app(&temp, "other", &["--deploy", "cloudflare"]);
    let server = fs::read_to_string(vercel.join("crates/flow/src/server/http.rs")).unwrap();
    let (_, guard) = server.split_once("const SAID").unwrap();
    let (guard, _) = guard.split_once("];\n").unwrap();
    let said: Vec<&str> = guard.split('"').skip(1).step_by(2).collect();
    assert_eq!(said.len(), 4, "{guard}");
    for file in [
        vercel.join("vercel.json"),
        cloudflare.join("apps/client/web/public/_headers"),
    ] {
        let text = fs::read_to_string(&file).unwrap();
        for value in &said {
            assert!(text.contains(value), "{} lacks {value}", file.display());
        }
    }
}

#[test]
fn secrets_and_builds_stay_off_vercel() {
    let temp = TempProject::new();
    let (project, _) = app(&temp, "quiet", &["--deploy", "vercel"]);
    let text = fs::read_to_string(project.join(".vercelignore")).unwrap();
    for left_out in [".env", ".env.*", "target/", "node_modules/"] {
        assert!(
            text.lines().any(|line| line == left_out),
            "{left_out}: {text}"
        );
    }
}

#[test]
fn on_vercel_what_answers_leaves_the_work_to_the_worker() {
    let temp = TempProject::new();
    let (project, _) = app(&temp, "split", &["--deploy", "vercel"]);
    let text = fs::read_to_string(project.join("vercel.json")).unwrap();
    let (services, daemons) = text.split_once("\"daemons\"").unwrap();
    assert!(services.contains("\"command\": [\"answer\"]"), "{text}");
    // Without a command it runs as the image says: it serves, and works.
    assert!(!daemons.contains("command"), "{text}");
    let image = fs::read_to_string(project.join("Dockerfile")).unwrap();
    assert!(image.contains("ARG PACKAGE=split-api\n"), "{image}");
}

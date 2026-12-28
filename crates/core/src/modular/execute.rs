use super::{
    Component, Workspace,
    plan::{
        Decision, Executor, Output, Profile, Request, Tools, image_platform, npm, plans,
        supports_image_profiles,
    },
};
use anyhow::{Context, Result, bail, ensure};
use std::path::Path;
use std::process::Command;

pub fn build(root: &Path, config: &Workspace, request: &Request) -> Result<()> {
    let tools = Tools::probe(root)?;
    let plans = plans(root, config, request, &tools)?;
    let mut runnable = Vec::new();
    let mut blocked = Vec::new();
    for plan in &plans {
        for (component, decision) in &plan.jobs {
            let executor = match decision {
                Decision::Ready(executor) => *executor,
                Decision::Unknown(_) => Executor::Host,
                Decision::Skip(_) => continue,
                Decision::Blocked(reason) => {
                    blocked.push(format!("{} / {}: {reason}", plan.target, component.name()));
                    continue;
                }
            };
            runnable.push((plan, *component, executor));
        }
    }
    if !blocked.is_empty() {
        bail!("Build blocked:\n{}", blocked.join("\n"));
    }
    ensure!(
        !runnable.is_empty(),
        "No buildable components match the request"
    );
    for (plan, component, executor) in runnable {
        // Cargo builds API dependencies itself. Keep them visible in the plan.
        if request.component.as_deref() == Some("api") && component != Component::Api
            || request.component.is_none()
                && request.output == Output::Artifact
                && component == Component::Stream
                && config.api
        {
            continue;
        }
        println!("Building {} / {}", plan.target, component.name());
        if let Err(error) = execute(
            root,
            &config.name,
            &plan.target,
            component,
            executor,
            request,
        ) {
            eprintln!("FAILED {} / {}", plan.target, component.name());
            return Err(error);
        }
        println!("SUCCESS {} / {}", plan.target, component.name());
    }
    Ok(())
}

fn execute(
    root: &Path,
    name: &str,
    target: &str,
    component: Component,
    executor: Executor,
    request: &Request,
) -> Result<()> {
    if request.output == Output::Image {
        return image(root, name, target, component, request.profile());
    }
    if component.is_rust() {
        let command = if executor == Executor::Host {
            "cargo"
        } else {
            "cross"
        };
        let package = component.package(name);
        let mut args = vec!["build", "-p", &package, "--target", target];
        if request.profile() == Profile::Release {
            args.push("--release");
        }
        return run(root, command, &args);
    }
    let dir = root.join(component.path());
    install_client(&dir)?;
    if component == Component::Web {
        return run(&dir, npm(), &["run", "build"]);
    }
    let mut args = vec!["run", "tauri", "--"];
    if component == Component::Mobile {
        let arch = tauri_mobile_target(target)?;
        let ios = target.contains("-apple-ios");
        let platform = if ios { "ios" } else { "android" };
        let native_dir = if ios { "apple" } else { "android" };
        if !dir.join("src-tauri/gen").join(native_dir).is_dir() {
            run(
                &dir,
                npm(),
                &[
                    "run",
                    "tauri",
                    "--",
                    platform,
                    "init",
                    "--ci",
                    "--skip-targets-install",
                ],
            )?;
        }
        args.extend([platform, "build", "--target", arch]);
    } else {
        args.extend(["build", "--target", target]);
    }
    args.push("--ci");
    if request.profile() != Profile::Release {
        args.push("--debug");
    }
    run(&dir, npm(), &args)
}

fn tauri_mobile_target(target: &str) -> Result<&'static str> {
    match target {
        "aarch64-apple-ios" | "aarch64-linux-android" => Ok("aarch64"),
        "aarch64-apple-ios-sim" => Ok("aarch64-sim"),
        "x86_64-apple-ios" | "x86_64-linux-android" => Ok("x86_64"),
        "i686-linux-android" => Ok("i686"),
        "armv7-linux-androideabi" => Ok("armv7"),
        _ => bail!("Unsupported Tauri mobile target {target}"),
    }
}

fn image(
    root: &Path,
    name: &str,
    target: &str,
    component: Component,
    profile: Profile,
) -> Result<()> {
    let platform = image_platform(target).context("Unsupported OCI target")?;
    let package = format!("PACKAGE={}", component.package(name));
    let arch = platform.trim_start_matches("linux/");
    let mut tag = format!("{}-{}:{arch}", name, component.name());
    let profile_arg = if profile == Profile::Release {
        "PROFILE=release"
    } else {
        tag.push('-');
        tag.push_str(profile.name());
        "PROFILE=dev"
    };
    let mut command = vec![
        "buildx",
        "build",
        "--pull",
        "--load",
        "--platform",
        platform,
        "--build-arg",
        &package,
    ];
    if supports_image_profiles(root) {
        command.extend(["--build-arg", profile_arg]);
    }
    command.extend(["--tag", &tag, "."]);
    run(root, "docker", &command)
}

pub fn test(root: &Path, config: &Workspace, native: bool) -> Result<()> {
    run(root, "cargo", &["test"])?;
    for component in config
        .components()
        .into_iter()
        .filter(|component| !component.is_rust())
    {
        let dir = root.join(component.path());
        println!("Testing {}", component.name());
        install_client(&dir)?;
        run(&dir, npm(), &["test", "--if-present"])?;
        run(&dir, npm(), &["run", "build", "--if-present"])?;
        if native && component.is_native_app() {
            let package = component.package(&config.name);
            run(root, "cargo", &["test", "-p", &package])?;
        }
    }
    Ok(())
}

/// Installs what the clients of a workspace share, if it is not there yet or
/// their manifests have changed since.
pub(super) fn npm_install(root: &Path) -> Result<()> {
    let changed = |path: &Path| path.metadata().and_then(|file| file.modified()).ok();
    let installed = changed(&root.join("node_modules/.package-lock.json"));
    let clients = std::fs::read_dir(root.join("apps/client"))?;
    let newest = clients
        .flatten()
        .filter_map(|client| changed(&client.path().join("package.json")))
        .max();
    if installed.is_some() && installed >= newest {
        return Ok(());
    }
    run(
        root,
        npm(),
        &["install", "--no-fund", "--no-audit", "--loglevel=error"],
    )
}

fn install_client(dir: &Path) -> Result<()> {
    let command = if dir.join("package-lock.json").is_file() {
        "ci"
    } else {
        "install"
    };
    run(dir, npm(), &[command])
}

pub(super) fn run(dir: &Path, command: &str, args: &[&str]) -> Result<()> {
    let status = Command::new(command)
        .args(args)
        .current_dir(dir)
        .status()
        .with_context(|| format!("Starting {command} in {}", dir.display()))?;
    ensure!(
        status.success(),
        "{command} {} failed with {status}",
        args.join(" ")
    );
    Ok(())
}

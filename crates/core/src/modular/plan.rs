use super::{Component, Workspace, valid_target};
use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use std::cell::OnceCell;
use std::path::Path;
use std::process::{Command, Stdio};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Executor {
    #[default]
    Auto,
    Host,
    Container,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Output {
    #[default]
    Artifact,
    Image,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Profile {
    Dev,
    Debug,
    Release,
}

impl Profile {
    pub fn name(self) -> &'static str {
        match self {
            Self::Dev => "dev",
            Self::Debug => "debug",
            Self::Release => "release",
        }
    }
}

#[derive(Default)]
pub struct Request {
    pub component: Option<String>,
    pub target: Vec<String>,
    pub executor: Executor,
    pub output: Output,
    pub release: bool,
    pub profile: Option<Profile>,
}

impl Request {
    pub fn profile(&self) -> Profile {
        if self.release {
            return Profile::Release;
        }
        self.profile.unwrap_or(match self.output {
            Output::Image => Profile::Release,
            Output::Artifact => Profile::Dev,
        })
    }
}

pub(super) struct Plan {
    pub(super) target: String,
    pub(super) jobs: Vec<(Component, Decision)>,
}

pub(super) enum Decision {
    Ready(Executor),
    Skip(&'static str),
    Blocked(&'static str),
    Unknown(&'static str),
}

impl Decision {
    fn render(&self) -> String {
        match self {
            Self::Ready(Executor::Host) => "READY (host)".to_owned(),
            Self::Ready(Executor::Container) => "READY (container)".to_owned(),
            Self::Ready(Executor::Auto) => "READY".to_owned(),
            Self::Skip(reason) => format!("SKIP ({reason})"),
            Self::Blocked(reason) => format!("BLOCKED ({reason})"),
            Self::Unknown(reason) => format!("UNKNOWN ({reason})"),
        }
    }
}

pub(super) struct Tools {
    host: String,
    cargo: bool,
    npm: bool,
    docker: OnceCell<bool>,
    cross: bool,
    ios: bool,
    android: bool,
}

impl Tools {
    pub(super) fn probe(root: &Path) -> Result<Self> {
        let host = Command::new("rustc")
            .arg("-vV")
            .current_dir(root)
            .output()
            .context("Running rustc; install a Rust toolchain")?;
        ensure!(
            host.status.success(),
            "rustc -vV failed: {}",
            String::from_utf8_lossy(&host.stderr)
        );
        let host = String::from_utf8(host.stdout)?;
        let host = host
            .lines()
            .find_map(|line| line.strip_prefix("host: "))
            .context("rustc did not report its host target")?
            .to_owned();
        Ok(Self {
            host,
            cargo: available(root, "cargo", &["--version"]),
            npm: available(root, npm(), &["--version"]),
            docker: OnceCell::new(),
            cross: available(root, "cross", &["--version"]),
            ios: available(root, "xcrun", &["--sdk", "iphoneos", "--show-sdk-path"]),
            android: ["ANDROID_HOME", "ANDROID_SDK_ROOT"]
                .iter()
                .any(|key| std::env::var_os(key).is_some_and(|path| Path::new(&path).is_dir()))
                && available(root, "java", &["-version"])
                && std::env::var_os("NDK_HOME").is_some_and(|path| Path::new(&path).is_dir()),
        })
    }
    fn docker(&self, root: &Path) -> bool {
        *self
            .docker
            .get_or_init(|| available(root, "docker", &["info", "--format", "{{.ServerVersion}}"]))
    }

    fn buildx(&self, root: &Path) -> bool {
        self.docker(root) && available(root, "docker", &["buildx", "version"])
    }
}

pub(super) fn available(root: &Path, binary: &str, args: &[&str]) -> bool {
    Command::new(binary)
        .args(args)
        .current_dir(root)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

pub(super) fn npm() -> &'static str {
    if cfg!(windows) { "npm.cmd" } else { "npm" }
}

fn rust_target_installed(root: &Path, target: &str) -> bool {
    Command::new("rustc")
        .args(["--print", "target-libdir", "--target", target])
        .current_dir(root)
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .is_some_and(|dir| {
            Path::new(dir.trim()).read_dir().is_ok_and(|entries| {
                entries
                    .flatten()
                    .any(|entry| entry.file_name().to_string_lossy().starts_with("libcore-"))
            })
        })
}

fn targets(config: &Workspace, request: &Request, tools: &Tools) -> Result<Vec<String>> {
    let configured = if request.target.is_empty() {
        &config.targets
    } else {
        &request.target
    };
    let mut targets = Vec::new();
    for target in configured {
        let target = match target.as_str() {
            "host" => tools.host.as_str(),
            "ios" => "aarch64-apple-ios",
            "android" => "aarch64-linux-android",
            other => other,
        };
        ensure!(valid_target(target), "Invalid target {target}");
        if !targets.iter().any(|item| item == target) {
            targets.push(target.to_owned());
        }
    }
    if targets.is_empty() {
        let target = if request.output == Output::Image {
            match tools.host.split('-').next() {
                Some("aarch64") => "aarch64-unknown-linux-gnu",
                Some("x86_64") => "x86_64-unknown-linux-gnu",
                _ => bail!("Select a Linux GNU amd64 or arm64 target for the image"),
            }
        } else {
            &tools.host
        };
        targets.push(target.to_owned());
    }
    Ok(targets)
}

fn mobile_target(target: &str) -> bool {
    target.contains("-apple-ios") || target.ends_with("android") || target.ends_with("androideabi")
}

pub(super) fn image_platform(target: &str) -> Option<&'static str> {
    match target {
        "x86_64-unknown-linux-gnu" => Some("linux/amd64"),
        "aarch64-unknown-linux-gnu" => Some("linux/arm64"),
        _ => None,
    }
}

fn selected(component: Component, config: &Workspace, request: &Request) -> bool {
    match request.component.as_deref() {
        None => component != Component::Tests,
        Some(name) => {
            name == component.name()
                || (name == "api"
                    && ((component == Component::Stream && config.stream)
                        || (component == Component::Lib && config.lib)
                        || component == Component::Core))
                || (matches!(name, "stream" | "cli" | "tests") && component == Component::Core)
                || (name == "stream" && config.lib && component == Component::Lib)
        }
    }
}

fn eligible(component: Component, target: &str, tools: &Tools) -> bool {
    match component {
        Component::Mobile => mobile_target(target),
        Component::Desktop => target == tools.host,
        Component::Web => target == tools.host,
        Component::Api | Component::Stream | Component::Cli => {
            !mobile_target(target) && !target.starts_with("wasm")
        }
        _ => true,
    }
}

fn image_decision(
    root: &Path,
    component: Component,
    target: &str,
    request: &Request,
    tools: &Tools,
) -> Decision {
    if !matches!(component, Component::Api | Component::Cli) {
        return Decision::Skip("no OCI image for this component");
    }
    if request.executor == Executor::Host {
        return Decision::Blocked("OCI output requires the container executor");
    }
    if image_platform(target).is_none() {
        return Decision::Blocked("OCI output supports Linux GNU amd64 and arm64");
    }
    if request.profile() != Profile::Release && !supports_image_profiles(root) {
        return Decision::Blocked("Dockerfile needs ARG PROFILE to build development images");
    }
    if !root.join("Dockerfile").is_file() || !tools.buildx(root) {
        return Decision::Blocked("Docker daemon, Buildx and Dockerfile are required");
    }
    Decision::Ready(Executor::Container)
}

pub(super) fn supports_image_profiles(root: &Path) -> bool {
    std::fs::read_to_string(root.join("Dockerfile")).is_ok_and(|content| {
        content.lines().any(|line| {
            line.trim_start()
                .strip_prefix("ARG PROFILE")
                .is_some_and(|rest| {
                    rest.is_empty() || rest.starts_with('=') || rest.starts_with(' ')
                })
        })
    })
}

fn ios_init_tools(root: &Path) -> bool {
    ["xcodegen", "idevicesyslog", "pod"]
        .iter()
        .all(|tool| available(root, tool, &["--version"]))
        && (available(root, "xcrun", &["--find", "devicectl"])
            || available(root, "ios-deploy", &["--version"]))
}

fn native_decision(root: &Path, component: Component, target: &str, tools: &Tools) -> Decision {
    if !tools.npm {
        return Decision::Blocked("npm is missing");
    }
    if component == Component::Mobile {
        let ios = target.contains("-apple-ios");
        if (ios && !tools.ios) || (!ios && !tools.android) {
            return Decision::Blocked("install the mobile SDK and configure its environment");
        }
        if !rust_target_installed(root, target) {
            return Decision::Blocked("the mobile Rust target is missing");
        }
        if ios
            && !root
                .join(component.path())
                .join("src-tauri/gen/apple")
                .is_dir()
            && !ios_init_tools(root)
        {
            return Decision::Blocked(
                "initializing Tauri for iOS requires XcodeGen, libimobiledevice and CocoaPods",
            );
        }
        return Decision::Unknown(
            "SDK detected. Native project and signing are checked at build time",
        );
    }
    if component == Component::Desktop {
        return Decision::Unknown("native system dependencies and bundling checked at build");
    }
    Decision::Ready(Executor::Host)
}

fn decide(
    root: &Path,
    component: Component,
    target: &str,
    request: &Request,
    tools: &Tools,
) -> Decision {
    if request.output == Output::Image {
        return image_decision(root, component, target, request, tools);
    }
    if !eligible(component, target, tools) {
        return Decision::Skip("component is outside this target");
    }
    if !component.is_rust() {
        return if request.executor == Executor::Container {
            Decision::Blocked("this component requires its host tooling")
        } else {
            native_decision(root, component, target, tools)
        };
    }
    let installed = tools.cargo && (target == tools.host || rust_target_installed(root, target));
    let use_container = request.executor == Executor::Container
        || (request.executor == Executor::Auto && !installed && target.contains("-linux-"));
    if use_container {
        return if target.contains("-linux-") && tools.cross && tools.docker(root) {
            Decision::Ready(Executor::Container)
        } else {
            Decision::Blocked("containerized Cargo needs a Linux target, Docker and cross")
        };
    }
    if !installed {
        Decision::Blocked("Cargo or the Rust target is missing")
    } else if target == tools.host {
        Decision::Ready(Executor::Host)
    } else {
        Decision::Unknown("Rust target installed. Linker is checked at build time")
    }
}

#[derive(Deserialize)]
struct CargoMetadata {
    packages: Vec<CargoPackage>,
    workspace_members: Vec<String>,
}

#[derive(Deserialize)]
struct CargoPackage {
    id: String,
    name: String,
}

fn check_workspace(root: &Path, config: &Workspace, components: &[Component]) -> Result<()> {
    let output = Command::new("cargo")
        .args(["metadata", "--format-version", "1", "--no-deps"])
        .current_dir(root)
        .output()
        .context("Running cargo metadata")?;
    ensure!(
        output.status.success(),
        "Cargo workspace is invalid: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let metadata: CargoMetadata =
        serde_json::from_slice(&output.stdout).context("Parsing cargo metadata")?;
    for component in components
        .iter()
        .filter(|&&component| component != Component::Web)
    {
        let name = component.package(&config.name);
        ensure!(
            metadata
                .packages
                .iter()
                .any(|package| package.name == name
                    && metadata.workspace_members.contains(&package.id)),
            "Cargo workspace member {name} is missing"
        );
    }
    Ok(())
}

pub(super) fn plans(
    root: &Path,
    config: &Workspace,
    request: &Request,
    tools: &Tools,
) -> Result<Vec<Plan>> {
    let components = config.components();
    if let Some(name) = &request.component {
        ensure!(
            components.iter().any(|component| component.name() == name),
            "Unknown or unconfigured component {name}"
        );
    }
    if tools.cargo {
        check_workspace(root, config, &components)?;
    }
    let plans = targets(config, request, tools)?
        .into_iter()
        .map(|target| {
            let jobs = components
                .iter()
                .map(|&component| {
                    let decision = if selected(component, config, request) {
                        decide(root, component, &target, request, tools)
                    } else {
                        Decision::Skip("component is outside the selection")
                    };
                    (component, decision)
                })
                .collect();
            Plan { target, jobs }
        })
        .collect();
    Ok(plans)
}

pub fn show_plan(root: &Path, config: &Workspace, request: &Request) -> Result<()> {
    let tools = Tools::probe(root)?;
    for plan in plans(root, config, request, &tools)? {
        println!("{} (profile: {})", plan.target, request.profile().name());
        for (index, (component, decision)) in plan.jobs.iter().enumerate() {
            let connector = if index + 1 == plan.jobs.len() {
                "└──"
            } else {
                "├──"
            };
            println!(
                "  {connector} {:<9} {}",
                component.name(),
                decision.render()
            );
        }
    }
    Ok(())
}

pub fn status(root: &Path, config: &Workspace) -> Result<()> {
    let tools = Tools::probe(root)?;
    let configured = targets(config, &Request::default(), &tools)?;
    let candidates = [
        tools.host.as_str(),
        "x86_64-unknown-linux-gnu",
        "aarch64-unknown-linux-gnu",
        "x86_64-apple-darwin",
        "aarch64-apple-darwin",
        "x86_64-pc-windows-msvc",
        "aarch64-pc-windows-msvc",
        "aarch64-apple-ios",
        "aarch64-linux-android",
        "wasm32-unknown-unknown",
    ];
    let mut rows = configured.iter().map(String::as_str).collect::<Vec<_>>();
    for target in candidates {
        if !rows.contains(&target) {
            rows.push(target);
        }
    }
    let buildx = (config.api || config.cli) && tools.buildx(root);
    println!(
        "{:<29} {:<9} {:<10} {:<10} IMAGE",
        "TARGET", "SELECTED", "HOST", "CONTAINER"
    );
    for target in rows {
        let host = target == tools.host || rust_target_installed(root, target);
        let host = if mobile_target(target) {
            if (target.contains("-apple-ios") && tools.ios)
                || (!target.contains("-apple-ios") && tools.android)
            {
                "SDK"
            } else {
                "BLOCKED"
            }
        } else if tools.cargo && host {
            if target == tools.host {
                "READY"
            } else {
                "UNKNOWN"
            }
        } else {
            "BLOCKED"
        };
        let container = if !target.contains("-linux-") || mobile_target(target) {
            "—"
        } else if tools.cross && tools.docker(root) {
            "READY"
        } else {
            "BLOCKED"
        };
        let selected = if configured.iter().any(|item| item == target) {
            "yes"
        } else {
            "—"
        };
        let image = if !(config.api || config.cli) || image_platform(target).is_none() {
            "—"
        } else if buildx {
            "READY"
        } else {
            "BLOCKED"
        };
        println!("{target:<29} {selected:<9} {host:<10} {container:<10} {image}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tools() -> Tools {
        Tools {
            host: "aarch64-apple-darwin".into(),
            cargo: true,
            npm: true,
            docker: OnceCell::from(true),
            cross: true,
            ios: false,
            android: false,
        }
    }

    #[test]
    fn resolves_aliases_with_stable_order_and_unique_targets() {
        let config = Workspace {
            targets: vec!["host".into(), "android".into(), "ios".into(), "host".into()],
            ..Workspace::default()
        };
        let resolved = targets(&config, &Request::default(), &tools()).unwrap();
        assert_eq!(
            resolved,
            [
                "aarch64-apple-darwin",
                "aarch64-linux-android",
                "aarch64-apple-ios"
            ]
        );
    }

    #[test]
    fn image_output_defaults_to_linux_on_the_host_architecture() {
        let request = Request {
            output: Output::Image,
            ..Request::default()
        };
        let resolved = targets(&Workspace::default(), &request, &tools()).unwrap();
        assert_eq!(resolved, ["aarch64-unknown-linux-gnu"]);
    }

    #[test]
    fn native_artifacts_use_the_platform_host_tools() {
        let root = Path::new(".");
        let tools = tools();
        assert!(matches!(
            decide(
                root,
                Component::Desktop,
                &tools.host,
                &Request::default(),
                &tools
            ),
            Decision::Unknown(_)
        ));
        assert!(matches!(
            decide(
                root,
                Component::Mobile,
                "aarch64-linux-android",
                &Request::default(),
                &tools
            ),
            Decision::Blocked(_)
        ));
        assert!(matches!(
            decide(
                root,
                Component::Web,
                "aarch64-linux-android",
                &Request::default(),
                &tools
            ),
            Decision::Skip(_)
        ));
    }

    #[test]
    fn linux_artifact_can_use_cross_when_container_is_selected() {
        let request = Request {
            executor: Executor::Container,
            ..Request::default()
        };
        assert!(matches!(
            decide(
                Path::new("."),
                Component::Api,
                "aarch64-unknown-linux-gnu",
                &request,
                &tools()
            ),
            Decision::Ready(Executor::Container)
        ));
    }
}

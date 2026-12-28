use anyhow::Result;
use boots_core::modular::{
    self, Backend, Clients, Deployment, Executor, Output, Profile, Request, Web, Workspace,
};
use clap::{Args, ValueEnum};
use std::{env, path::PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum ServerComponent {
    Api,
    /// Records and flows from one YAML file, with sign-in and storage.
    Flow,
    Stream,
    Grpc,
    Graphql,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum WebFramework {
    Vite,
    #[value(alias = "next")]
    Nextjs,
}

#[derive(Debug, Clone, Args)]
pub struct Init {
    /// Project directory name.
    name: String,
    /// Server components. Flow, stream, gRPC and GraphQL include the API.
    #[arg(long, value_delimiter = ',')]
    server: Vec<ServerComponent>,
    /// Browser framework.
    #[arg(long, value_enum)]
    web: Option<WebFramework>,
    /// Generate a desktop Tauri app.
    #[arg(long)]
    desktop: bool,
    /// Generate a mobile Tauri app.
    #[arg(long)]
    mobile: bool,
    /// Generate a CLI.
    #[arg(long)]
    cli: bool,
    /// Generate a shared library.
    #[arg(long)]
    lib: bool,
    /// Default build targets, as Rust triples or host, ios and android.
    #[arg(long, value_delimiter = ',')]
    target: Vec<String>,
}

impl Init {
    pub fn run(self) -> Result<()> {
        let config = Workspace {
            name: self.name,
            api: !self.server.is_empty(),
            flow: self.server.contains(&ServerComponent::Flow),
            stream: self.server.contains(&ServerComponent::Stream),
            grpc: self.server.contains(&ServerComponent::Grpc),
            graphql: self.server.contains(&ServerComponent::Graphql),
            web: self.web.map(|framework| match framework {
                WebFramework::Vite => Web::Vite,
                WebFramework::Nextjs => Web::Nextjs,
            }),
            desktop: self.desktop,
            mobile: self.mobile,
            cli: self.cli,
            lib: self.lib,
            targets: self.target,
            ..Workspace::default()
        };
        let root = modular::generate(&env::current_dir()?, &config)?;
        println!("Created {}", root.display());
        Ok(())
    }
}

#[derive(Debug, Clone, Args)]
pub struct App {
    /// Project directory name.
    name: String,
}

impl App {
    /// A backend of flows, and one UI as a web, desktop and mobile app.
    pub fn run(self) -> Result<()> {
        Init {
            name: self.name,
            server: vec![ServerComponent::Flow],
            web: Some(WebFramework::Vite),
            desktop: true,
            mobile: true,
            cli: false,
            lib: false,
            target: Vec::new(),
        }
        .run()
    }
}

#[derive(Debug, Clone, Args)]
pub struct Dev {
    /// Run the desktop app as well.
    #[arg(long)]
    desktop: bool,
    /// Run the mobile app in the iOS simulator or on a connected device.
    #[arg(long)]
    ios: bool,
    /// Run the mobile app in an Android emulator or on a connected device.
    #[arg(long)]
    android: bool,
}

impl Dev {
    pub fn run(self) -> Result<()> {
        let (root, config) = Workspace::load(&env::current_dir()?)?;
        let clients = Clients {
            desktop: self.desktop,
            ios: self.ios,
            android: self.android,
        };
        modular::dev(&root, &config, clients)
    }
}

pub fn check() -> Result<()> {
    let (root, config) = Workspace::load(&env::current_dir()?)?;
    modular::check(&root, &config)
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum BuildExecutor {
    Auto,
    Host,
    Container,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum BuildOutput {
    #[value(alias = "binary")]
    Artifact,
    Image,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum BuildProfile {
    Dev,
    Debug,
    Release,
}

#[derive(Debug, Clone, Args)]
pub struct Build {
    /// Build a particular component.
    #[arg(long)]
    component: Option<String>,
    /// Rust target triple or host, ios and android. Repeat or separate with commas.
    #[arg(long, value_delimiter = ',')]
    target: Vec<String>,
    /// Environment used to run the build.
    #[arg(long, value_enum, default_value = "auto")]
    executor: BuildExecutor,
    /// Build a native/web artifact or image.
    #[arg(long, value_enum, default_value = "artifact")]
    output: BuildOutput,
    /// Build profile (defaults to dev for artifacts and release for images).
    #[arg(long)]
    profile: Option<BuildProfile>,
    /// Alias for --profile release.
    #[arg(long, conflicts_with = "profile")]
    release: bool,
}

impl Build {
    pub fn run(self, dry_run: bool) -> Result<()> {
        let request = Request {
            component: self.component,
            target: self.target,
            executor: match self.executor {
                BuildExecutor::Auto => Executor::Auto,
                BuildExecutor::Host => Executor::Host,
                BuildExecutor::Container => Executor::Container,
            },
            output: match self.output {
                BuildOutput::Artifact => Output::Artifact,
                BuildOutput::Image => Output::Image,
            },
            release: self.release,
            profile: self.profile.map(|profile| match profile {
                BuildProfile::Dev => Profile::Dev,
                BuildProfile::Debug => Profile::Debug,
                BuildProfile::Release => Profile::Release,
            }),
        };
        let (root, config) = Workspace::load(&env::current_dir()?)?;
        if dry_run {
            modular::show_plan(&root, &config, &request)
        } else {
            modular::build(&root, &config, &request)
        }
    }
}

pub fn status() -> Result<()> {
    let (root, config) = Workspace::load(&env::current_dir()?)?;
    modular::status(&root, &config)
}

pub fn test(native: bool) -> Result<()> {
    let (root, config) = Workspace::load(&env::current_dir()?)?;
    modular::test(&root, &config, native)
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum DeployBackend {
    Helm,
    #[value(alias = "dockercompose", alias = "docker-compose")]
    Compose,
    Kustomize,
    Systemd,
}

#[derive(Debug, Clone, Args)]
pub struct Deploy {
    /// Deployment backend.
    #[arg(long)]
    backend: DeployBackend,
    /// Registry image for Helm or Kustomize.
    #[arg(long)]
    image: Option<String>,
    /// Kubernetes namespace.
    #[arg(long)]
    namespace: Option<String>,
    /// Kubernetes context.
    #[arg(long)]
    context: Option<String>,
    /// Linux API binary for systemd. Relative paths use the workspace root.
    #[arg(long)]
    binary: Option<PathBuf>,
    /// Print the plan without running tools or changing files.
    #[arg(long)]
    dry_run: bool,
}

impl Deploy {
    pub fn run(self) -> Result<()> {
        let (root, config) = Workspace::load(&env::current_dir()?)?;
        modular::deploy(
            &root,
            &config,
            &Deployment {
                backend: match self.backend {
                    DeployBackend::Helm => Backend::Helm,
                    DeployBackend::Compose => Backend::Compose,
                    DeployBackend::Kustomize => Backend::Kustomize,
                    DeployBackend::Systemd => Backend::Systemd,
                },
                image: self.image,
                namespace: self.namespace,
                context: self.context,
                binary: self.binary,
                dry_run: self.dry_run,
            },
        )
    }
}

use anyhow::{Context, Result};
use boots_core::modular::{
    self, Backend, Clients, Deployment, Executor, Output, POSTGRES_VERSIONS, Profile, Request, Web,
    Workspace,
};
use clap::{Args, ValueEnum};
use std::{env, path::PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum ServerComponent {
    Api,
    /// Records and flows defined in a YAML file, with sign-in and storage.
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
    #[command(flatten)]
    place: Place,
}

/// The PostgreSQL version and the deploy target, stored in boots.toml.
#[derive(Debug, Clone, Args)]
struct Place {
    /// Major version of PostgreSQL, 15 to 19 (default 18; 17 with vercel, the version of Supabase).
    #[arg(long, value_name = "VERSION", value_parser = clap::value_parser!(u8).range(postgres_range()))]
    postgres: Option<u8>,
    /// Default target of `boots deploy`: your own containers or a provider's stack.
    #[arg(long, value_enum, value_name = "BACKEND")]
    deploy: Option<DeployBackend>,
}

fn postgres_range() -> std::ops::RangeInclusive<i64> {
    i64::from(*POSTGRES_VERSIONS.start())..=i64::from(*POSTGRES_VERSIONS.end())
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
            postgres: self.place.postgres,
            deploy: self.place.deploy.map(Backend::from),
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
    #[command(flatten)]
    place: Place,
}

impl App {
    /// A flow backend and one UI for web, desktop and mobile.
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
            place: self.place,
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

#[derive(Args, Clone)]
pub struct Upgrade {
    /// List the changes without writing them.
    #[arg(long)]
    dry_run: bool,
    /// Replace edited files too, keeping each as FILE.orig.
    #[arg(long)]
    force: bool,
    /// Skip boots check and the engine tests after the upgrade.
    #[arg(long)]
    no_test: bool,
}

impl Upgrade {
    pub fn run(self) -> Result<()> {
        let (root, config) = Workspace::load(&env::current_dir()?)?;
        let options = modular::Upgrade {
            dry_run: self.dry_run,
            force: self.force,
            no_test: self.no_test,
        };
        modular::upgrade(&root, &config, options)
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
    /// Containers on one machine, built locally, with PostgreSQL.
    #[value(alias = "dockercompose", alias = "docker-compose")]
    Compose,
    /// Containers on Kubernetes, as a Helm release.
    Helm,
    /// Containers on Kubernetes, with kubectl.
    Kustomize,
    /// No container: a Linux binary as a user service.
    Systemd,
    /// AWS: containers on ECS Express Mode, with RDS for PostgreSQL.
    Aws,
    /// Serverless: Vercel runs the web app, the API and a worker, with PostgreSQL on Supabase.
    Vercel,
    /// Cloudflare: Workers for the web app, a container for the server, with your own PostgreSQL.
    Cloudflare,
}

impl From<DeployBackend> for Backend {
    fn from(backend: DeployBackend) -> Self {
        match backend {
            DeployBackend::Compose => Self::Compose,
            DeployBackend::Helm => Self::Helm,
            DeployBackend::Kustomize => Self::Kustomize,
            DeployBackend::Systemd => Self::Systemd,
            DeployBackend::Aws => Self::Aws,
            DeployBackend::Vercel => Self::Vercel,
            DeployBackend::Cloudflare => Self::Cloudflare,
        }
    }
}

const WHERE_TO: &str =
    "Select a target with --backend, or set a default with `deploy = \"...\"` in boots.toml:
  your own containers      compose, helm, kustomize
  a provider's stack       aws         ECS Express Mode and RDS
                           vercel      Vercel, serverless, and Supabase
                           cloudflare  Workers and Containers, with your own PostgreSQL
  no container             systemd";

#[derive(Debug, Clone, Args)]
pub struct Deploy {
    /// Deploy target. Default: `deploy` in boots.toml.
    #[arg(long, value_enum)]
    backend: Option<DeployBackend>,
    /// Registry image for Helm, Kustomize or AWS.
    #[arg(long)]
    image: Option<String>,
    /// Kubernetes namespace.
    #[arg(long)]
    namespace: Option<String>,
    /// Kubernetes context.
    #[arg(long)]
    context: Option<String>,
    /// AWS region. Default: the region of your AWS profile.
    #[arg(long)]
    region: Option<String>,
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
        let backend = self.backend.map(Backend::from).or(config.deploy);
        modular::deploy(
            &root,
            &config,
            &Deployment {
                backend: backend.context(WHERE_TO)?,
                image: self.image,
                namespace: self.namespace,
                context: self.context,
                region: self.region,
                binary: self.binary,
                dry_run: self.dry_run,
            },
        )
    }
}

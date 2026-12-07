use anyhow::Result;
use boots_core::modular::{self, Executor, Output, Request, Web, Workspace};
use clap::{Args, ValueEnum};
use std::env;

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum ServerComponent {
    Api,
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
    /// Server components. Stream, gRPC and GraphQL include the API.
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
    /// Build release artifacts.
    #[arg(long)]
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

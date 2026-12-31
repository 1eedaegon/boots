mod doctor;
mod modular;

use anyhow::Result;
use boots_core::{ProjectGenerator, ProjectType, parse_options};
use clap::{CommandFactory, FromArgMatches, Parser, Subcommand};
use std::env;

fn examples(prefix: &str) -> String {
    format!("Example: {prefix} init my-app --server api,stream,grpc,graphql --web vite")
}

#[derive(Parser)]
#[command(name = "boots", bin_name = "boots")]
#[command(
    author,
    version,
    about = "Scaffold, build, and test modular Rust workspaces"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand, Clone)]
enum Commands {
    /// Create an app with a flow backend and one UI for web, desktop and mobile.
    App(modular::App),
    /// Create a modular workspace with selected components.
    Init(modular::Init),
    /// Run the server and the clients together, rebuilding as files change.
    Dev(modular::Dev),
    /// Check and test everything and print only failures.
    Check,
    /// Replace the engine in crates/flow with the one of this version, then run the tests.
    Upgrade(modular::Upgrade),
    /// Show disk usage for directories below the current directory.
    Doctor,
    /// Show configured targets and local build support.
    Status,
    /// Preview component build readiness.
    Plan(modular::Build),
    /// Build components in a modular workspace.
    Build(modular::Build),
    /// Deploy the workspace API.
    Deploy(modular::Deploy),
    /// Run the modular workspace's Rust and frontend tests.
    Test {
        /// Include native Rust tests for generated Tauri packages.
        #[arg(long)]
        native: bool,
    },

    /// Create a service from the service preset
    Service {
        /// Project name
        #[arg(value_name = "NAME")]
        name: String,

        /// Options: postgres, sqlite, grpc, http, fe:spa, fe:ssr
        #[arg(short, long, value_name = "OPTIONS")]
        options: Option<String>,
    },

    /// Create a project from the CLI preset
    Cli {
        /// Project name
        #[arg(value_name = "NAME")]
        name: String,

        /// Options: client, persistence
        #[arg(short, long, value_name = "OPTIONS")]
        options: Option<String>,
    },

    /// Create a project from the library preset
    Lib {
        /// Library name
        #[arg(value_name = "NAME")]
        name: String,
    },

    /// Generate the sample board application
    Sample {
        /// Project name
        #[arg(value_name = "NAME")]
        name: String,

        /// Comma-separated sample options
        #[arg(short, long, value_name = "OPTIONS")]
        options: Option<String>,
    },
}

fn main() -> Result<()> {
    let args: Vec<String> = env::args().collect();

    // When called via `cargo boots`, cargo passes "boots" as first argument
    // Skip it so clap parses correctly
    let is_cargo_subcommand = args.len() > 1 && args[1] == "boots";
    let bin_name = if is_cargo_subcommand {
        "cargo boots"
    } else {
        "boots"
    };

    // Build command with dynamic bin_name and examples
    let cmd = Cli::command()
        .bin_name(bin_name)
        .after_help(examples(bin_name));

    let cli = if is_cargo_subcommand {
        let matches = cmd.get_matches_from(args.iter().take(1).chain(args.iter().skip(2)));
        Cli::from_arg_matches(&matches)?
    } else {
        let matches = cmd.get_matches();
        Cli::from_arg_matches(&matches)?
    };

    let config = match cli.command {
        Commands::App(options) => return options.run(),
        Commands::Init(options) => return options.run(),
        Commands::Dev(options) => return options.run(),
        Commands::Check => return modular::check(),
        Commands::Upgrade(options) => return options.run(),
        Commands::Doctor => return doctor::run(&env::current_dir()?),
        Commands::Status => return modular::status(),
        Commands::Plan(options) => return options.run(true),
        Commands::Build(options) => return options.run(false),
        Commands::Deploy(options) => return options.run(),
        Commands::Test { native } => return modular::test(native),
        Commands::Service { name, options } => {
            parse_options(ProjectType::Service, &name, options.as_deref())?
        }
        Commands::Cli { name, options } => {
            parse_options(ProjectType::Cli, &name, options.as_deref())?
        }
        Commands::Lib { name } => parse_options(ProjectType::Lib, &name, None)?,
        Commands::Sample { name, options } => {
            // Default to 'sample' option if none provided
            let opts = options.unwrap_or_else(|| "sample".to_string());
            parse_options(ProjectType::Sample, &name, Some(&opts))?
        }
    };

    let generator = ProjectGenerator::new(config.clone());
    generator.generate(&env::current_dir()?)?;

    println!("Project '{}' created successfully!", config.name);
    Ok(())
}

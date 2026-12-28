mod deploy;
mod dev;
mod execute;
mod flow;
mod generate;
mod plan;

pub use deploy::{Backend, Deployment, POSTGRES_VERSIONS, deploy};
pub use dev::{Clients, check, dev};
pub use execute::{build, test};
pub use generate::generate;
pub use plan::{Executor, Output, Profile, Request, show_plan, status};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

const CONFIG_FILE: &str = "boots.toml";

#[derive(Debug, Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Web {
    Vite,
    Nextjs,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Workspace {
    pub version: u8,
    pub name: String,
    pub api: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub flow: bool,
    pub stream: bool,
    pub grpc: bool,
    pub graphql: bool,
    pub web: Option<Web>,
    pub desktop: bool,
    pub mobile: bool,
    pub cli: bool,
    pub lib: bool,
    pub targets: Vec<String>,
    /// The major version of PostgreSQL the app is deployed with.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub postgres: Option<u8>,
    /// Where `boots deploy` puts the app unless told otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deploy: Option<Backend>,
}

impl Default for Workspace {
    fn default() -> Self {
        Self {
            version: 1,
            name: String::new(),
            api: false,
            flow: false,
            stream: false,
            grpc: false,
            graphql: false,
            web: None,
            desktop: false,
            mobile: false,
            cli: false,
            lib: false,
            targets: Vec::new(),
            postgres: None,
            deploy: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Component {
    Core,
    Api,
    Stream,
    Web,
    Desktop,
    Mobile,
    Cli,
    Lib,
    Tests,
}

impl Component {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Core => "core",
            Self::Api => "api",
            Self::Stream => "stream",
            Self::Web => "web",
            Self::Desktop => "desktop",
            Self::Mobile => "mobile",
            Self::Cli => "cli",
            Self::Lib => "lib",
            Self::Tests => "tests",
        }
    }

    pub(crate) fn path(self) -> &'static str {
        match self {
            Self::Api => "crates/server/api",
            Self::Stream => "crates/server/stream",
            Self::Core => "crates/core",
            Self::Cli => "crates/cli",
            Self::Lib => "crates/lib",
            Self::Web => "apps/client/web",
            Self::Desktop => "apps/client/desktop",
            Self::Mobile => "apps/client/mobile",
            Self::Tests => "tests",
        }
    }

    pub(crate) fn package(self, name: &str) -> String {
        format!("{name}-{}", self.name())
    }

    fn is_native_app(self) -> bool {
        matches!(self, Self::Desktop | Self::Mobile)
    }

    fn is_rust(self) -> bool {
        !self.is_native_app() && self != Self::Web
    }
}

impl Workspace {
    pub fn load(start: &Path) -> Result<(PathBuf, Self)> {
        let root = start
            .ancestors()
            .find(|dir| dir.join(CONFIG_FILE).is_file())
            .context("No boots.toml found. Run from a workspace created with boots init.")?;
        let path = root.join(CONFIG_FILE);
        let content = std::fs::read_to_string(&path)
            .with_context(|| format!("Reading {}", path.display()))?;
        let config: Self = toml_edit::de::from_str(&content)
            .with_context(|| format!("Parsing {}", path.display()))?;
        config.validate()?;
        Ok((root.to_owned(), config))
    }

    fn validate(&self) -> Result<()> {
        ensure!(
            self.version == 1,
            "Unsupported boots.toml version {}",
            self.version
        );
        let mut chars = self.name.bytes();
        ensure!(
            chars.next().is_some_and(|c| c.is_ascii_lowercase())
                && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
                && self.name.len() <= 64
                && !self.name.ends_with('-'),
            "Use a project name of up to 64 lowercase letters, digits or hyphens, starting with a letter and ending with a letter or digit"
        );
        ensure!(
            !self.stream || self.api,
            "The stream component requires api"
        );
        ensure!(!self.flow || self.api, "The flow component requires api");
        ensure!(
            !self.flow || !(self.stream || self.grpc || self.graphql || self.cli || self.lib),
            "The flow server stands alone: leave out stream, grpc, graphql, --cli and --lib"
        );
        ensure!(
            !self.flow || !matches!(self.web, Some(Web::Nextjs)),
            "The flow server goes with --web vite, which the desktop and mobile apps share"
        );
        if let Some(version) = self.postgres {
            ensure!(self.flow, "Only the flow server has a PostgreSQL version");
            ensure!(
                POSTGRES_VERSIONS.contains(&version),
                "PostgreSQL {version} is not one of {} to {}",
                POSTGRES_VERSIONS.start(),
                POSTGRES_VERSIONS.end()
            );
        }
        ensure!(
            self.deploy.is_none() || self.api,
            "Deploying requires the API component"
        );
        Ok(())
    }

    fn components(&self) -> Vec<Component> {
        use Component::*;
        [
            (true, Core),
            (self.api, Api),
            (self.stream, Stream),
            (self.web.is_some(), Web),
            (self.desktop, Desktop),
            (self.mobile, Mobile),
            (self.cli, Cli),
            (self.lib, Lib),
            (true, Tests),
        ]
        .into_iter()
        .filter_map(|(selected, component)| selected.then_some(component))
        .collect()
    }
}

fn valid_target(target: &str) -> bool {
    !target.starts_with('-')
        && !target.is_empty()
        && target
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.'))
}

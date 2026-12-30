//! A workspace whose backend is a set of flows: the engine that runs them, a
//! sample app, and one UI that the web, desktop and mobile apps share.

use super::{Component, Workspace, deploy::resource_name, generate::copy_tree, upgrade};
use crate::TemplateEngine;
use anyhow::Result;
use std::path::Path;

/// Where the engine is copied to. `boots upgrade` replaces it with a newer version.
pub(super) const ENGINE_PATH: &str = "crates/flow";

const WEB_STAGE: &str = "FROM node:26-slim AS web
WORKDIR /app
COPY package*.json ./
COPY apps/client apps/client
RUN if [ -f package-lock.json ]; then npm ci -w {{project_name}}-web; else npm install -w {{project_name}}-web; fi \\
    && npm run build -w {{project_name}}-web

";
const WEB_COPY: &str = "COPY --from=web /app/apps/client/web/dist /web
ENV WEB_DIR=/web
";

/// Writes the engine and the files at the root.
pub(super) fn render_base(root: &Path, config: &Workspace, engine: &TemplateEngine) -> Result<()> {
    let mut engine = engine.clone();
    let web = config.web.is_some();
    let stage = engine.render(if web { WEB_STAGE } else { "" });
    engine.set("web_stage", &stage);
    engine.set("deployment_name", &resource_name(&config.name));
    engine.set("web_copy", if web { WEB_COPY } else { "" });
    copy_tree(&root.join(ENGINE_PATH), "modular/flow/engine/", &engine)?;
    copy_tree(root, "modular/flow/base/", &engine)?;
    upgrade::write_sums(root, config)
}

/// Writes over a component what is different in a workspace of flows.
pub(super) fn render_component(
    dest: &Path,
    component: Component,
    engine: &TemplateEngine,
) -> Result<()> {
    let source = match component {
        Component::Desktop | Component::Mobile => "native",
        other => other.name(),
    };
    copy_tree(dest, &format!("modular/flow/{source}/"), engine)
}

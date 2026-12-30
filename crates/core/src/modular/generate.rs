use super::{Backend, CONFIG_FILE, Component, Web, Workspace, deploy::POSTGRES_DEFAULT, flow};
use crate::{TemplateEngine, Templates};
use anyhow::{Context, Result};
use std::fs;
use std::path::{Path, PathBuf};

pub fn generate(base: &Path, config: &Workspace) -> Result<PathBuf> {
    let usual_postgres = || {
        config
            .deploy
            .map_or(POSTGRES_DEFAULT, Backend::usual_postgres)
    };
    let config = Workspace {
        lib: config.lib || config.api && !config.flow,
        // The desktop and mobile apps of flows show the web app.
        web: config
            .web
            .or((config.flow && (config.desktop || config.mobile)).then_some(Web::Vite)),
        postgres: config.postgres.or_else(|| config.flow.then(usual_postgres)),
        ..config.clone()
    };
    config.validate()?;
    let root = base.join(&config.name);
    fs::create_dir(&root).with_context(|| format!("Creating {}", root.display()))?;
    if let Err(error) = render_workspace(&root, &config) {
        if let Err(cleanup) = fs::remove_dir_all(&root) {
            return Err(error.context(format!("Cleaning up {}: {cleanup}", root.display())));
        }
        return Err(error);
    }
    Ok(root)
}

fn render_workspace(root: &Path, config: &Workspace) -> Result<()> {
    let components = config.components();
    let mut engine = TemplateEngine::new();
    engine.set("project_name", &config.name);
    engine.set("project_name_snake", &config.name.replace('-', "_"));
    engine.set("app_identifier", &config.name.replace('-', ""));
    engine.set("modules", &member_list(&components, true));
    engine.set("default_members", &member_list(&components, false));
    engine.set("workspace_dependencies", &workspace_dependencies(config));

    if config.flow {
        for (key, members) in [
            ("modules", member_list(&components, true)),
            ("default_members", member_list(&components, false)),
        ] {
            engine.set(key, &format!("\"{}\", {members}", flow::ENGINE_PATH));
        }
    }
    configure_api(&mut engine, config)?;
    write_workspace(root, config, &engine)?;
    if config.flow {
        flow::render_base(root, config, &engine)?;
    }
    if config.api {
        super::deploy::write_templates(root, config, None)?;
    }
    for component in components {
        render_component(root, config, component, &engine)?;
    }
    Ok(())
}

fn configure_api(engine: &mut TemplateEngine, config: &Workspace) -> Result<()> {
    let stream = if config.stream {
        format!("{}-stream = {{ path = \"../stream\" }}", config.name)
    } else {
        String::new()
    };
    engine.set("stream_dependency", &stream);
    let graphql = if config.graphql {
        "async-graphql = { version = \"7.2.1\", default-features = false }"
    } else {
        ""
    };
    engine.set("graphql_dependency", graphql);
    engine.set(
        "graphql_object",
        if config.graphql {
            "#[derive(async_graphql::SimpleObject)]"
        } else {
            ""
        },
    );
    engine.set(
        "axum_dependency",
        if config.grpc {
            "{ version = \"0.8.9\", features = [\"http2\"] }"
        } else {
            "\"0.8.9\""
        },
    );
    let mut dependencies = String::from(graphql);
    if config.grpc {
        dependencies.push('\n');
        dependencies.push_str(&render("modular/protocol/grpc/dependencies.toml", engine)?);
    }
    engine.set("api_protocol_dependencies", &dependencies);
    configure_api_routes(engine, config);
    Ok(())
}

fn configure_api_routes(engine: &mut TemplateEngine, config: &Workspace) {
    let modules = [
        (config.stream, "\nmod stream;"),
        (config.graphql, "\nmod graphql;"),
        (
            config.grpc,
            "\nmod grpc;\n\npub mod rpc {\n    tonic::include_proto!(\"boots.v1\");\n}",
        ),
    ];
    let modules = modules
        .into_iter()
        .filter_map(|(selected, module)| selected.then_some(module))
        .collect::<String>();
    engine.set("api_protocol_modules", &modules);

    let mut routes = String::new();
    if config.stream {
        routes.push_str("\n        .merge(stream::routes(bus.clone()))");
    }
    if config.graphql {
        routes.push_str("\n        .merge(graphql::routes(bus.clone()))");
    }
    engine.set("api_http_routes", &routes);
    engine.set(
        "api_grpc_routes",
        if config.grpc {
            "\n        .merge(grpc::routes(bus))"
        } else {
            ""
        },
    );
}

fn workspace_dependencies(config: &Workspace) -> String {
    let mut dependencies = Vec::new();
    if config.api || config.lib {
        dependencies.push(r#"serde = { version = "1", features = ["derive"] }"#);
    }
    if config.api {
        dependencies.push(r#"tokio = { version = "1", features = ["macros", "rt-multi-thread", "net", "sync", "time"] }"#);
    }
    if dependencies.is_empty() {
        return String::new();
    }
    format!("\n[workspace.dependencies]\n{}", dependencies.join("\n"))
}

fn write_workspace(root: &Path, config: &Workspace, engine: &TemplateEngine) -> Result<()> {
    write(root, "modular/base/Cargo.toml", "Cargo.toml", engine)?;
    fs::write(
        root.join(CONFIG_FILE),
        toml_edit::ser::to_string_pretty(config)?,
    )?;
    write(
        root,
        "base/rust-toolchain.toml",
        "rust-toolchain.toml",
        engine,
    )?;
    for file in ["README.md", ".gitignore", ".github/workflows/ci.yml"] {
        let source = file.trim_start_matches('.');
        write(root, &format!("modular/base/{source}"), file, engine)?;
    }
    if config.api || config.cli {
        write(root, "modular/base/Dockerfile", "Dockerfile", engine)?;
        write(root, "modular/base/dockerignore", ".dockerignore", engine)?;
    }
    Ok(())
}

fn member_list(components: &[Component], include_native: bool) -> String {
    components
        .iter()
        .filter_map(|component| {
            if component.is_rust() {
                Some(format!("\"{}\"", component.path()))
            } else if include_native && component.is_native_app() {
                Some(format!("\"{}/src-tauri\"", component.path()))
            } else {
                None
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn render_component(
    root: &Path,
    config: &Workspace,
    component: Component,
    engine: &TemplateEngine,
) -> Result<()> {
    let dest = root.join(component.path());
    match component {
        Component::Web => {
            let framework = match config.web.context("Missing web framework")? {
                Web::Vite => "spa",
                Web::Nextjs => "ssr",
            };
            copy_tree(&dest, &format!("frontend/{framework}/"), engine)?;
            if config.flow {
                return flow::render_component(&dest, component, engine);
            }
            if framework == "ssr" {
                fs::create_dir_all(dest.join("public"))?;
                fs::write(dest.join("public/.gitkeep"), "")?;
            }
        }
        Component::Desktop | Component::Mobile => {
            let mut native = TemplateEngine::new();
            native.set("project_name", &config.name);
            native.set("project_name_snake", &config.name.replace('-', "_"));
            native.set("component", component.name());
            native.set("app_identifier", &config.name.replace('-', ""));
            native.set(
                "dev_port",
                if component == Component::Desktop {
                    "1420"
                } else {
                    "1421"
                },
            );
            if config.flow {
                copy_tree(&dest.join("src-tauri"), "modular/tauri/src-tauri/", &native)?;
                return flow::render_component(&dest, component, &native);
            }
            copy_tree(&dest, "modular/tauri/", &native)?;
        }
        _ if config.flow => return flow::render_component(&dest, component, engine),
        _ => copy_tree(&dest, &format!("modular/{}/", component.name()), engine)?,
    }
    if component == Component::Api {
        render_protocols(root, &dest, config, engine)?;
    }
    if component == Component::Tests {
        render_api_tests(&dest, config, engine)?;
    }
    Ok(())
}

fn render_api_tests(dest: &Path, config: &Workspace, engine: &TemplateEngine) -> Result<()> {
    if config.api {
        let mut manifest = fs::read_to_string(dest.join("Cargo.toml"))?;
        manifest.push_str(&format!("\n{}-api = {{ path = \"../crates/server/api\" }}\naxum = \"0.8.9\"\ntokio = {{ workspace = true, features = [\"io-util\"] }}\ntower = {{ version = \"0.5\", features = [\"util\"] }}\nhttp-body-util = \"0.1\"\n", config.name));
        manifest.push_str("serde_json = \"1\"\n");
        if config.grpc {
            manifest.push_str("tonic = \"0.14.9\"\n");
        }
        fs::write(dest.join("Cargo.toml"), manifest)?;
    }
    if !config.stream {
        fs::remove_file(dest.join("tests/events.rs"))?;
    }
    if !config.api {
        fs::remove_file(dest.join("tests/http.rs"))?;
    }
    for (enabled, protocol) in [(config.grpc, "grpc"), (config.graphql, "graphql")] {
        if enabled {
            write(
                dest,
                &format!("modular/protocol/{protocol}/test.rs"),
                &format!("tests/{protocol}.rs"),
                engine,
            )?;
        }
    }
    Ok(())
}

fn render_protocols(
    root: &Path,
    api: &Path,
    config: &Workspace,
    engine: &TemplateEngine,
) -> Result<()> {
    if config.grpc {
        for file in ["build.rs", "proto/service.proto", "src/grpc.rs"] {
            write(api, &format!("modular/protocol/grpc/{file}"), file, engine)?;
        }
    }
    if config.graphql {
        write(
            api,
            "modular/protocol/graphql/src/graphql.rs",
            "src/graphql.rs",
            engine,
        )?;
    }
    for file in ["event.schema.json", "openapi.yaml"] {
        write(
            root,
            &format!("modular/protocol/contracts/{file}"),
            &format!("contracts/{file}"),
            engine,
        )?;
    }
    if config.stream {
        write(
            root,
            "modular/protocol/contracts/asyncapi.yaml",
            "contracts/asyncapi.yaml",
            engine,
        )?;
    } else {
        fs::remove_file(api.join("src/stream.rs"))?;
    }
    Ok(())
}

pub(super) fn copy_tree(dest: &Path, prefix: &str, engine: &TemplateEngine) -> Result<()> {
    let files = Templates::list_templates(prefix);
    anyhow::ensure!(!files.is_empty(), "No files in template {prefix}");
    for source in files {
        let relative = source
            .strip_prefix(prefix)
            .context("Invalid template path")?;
        if prefix.starts_with("frontend/")
            && matches!(
                relative,
                "docker-compose.service.yml" | "Dockerfile" | "dockerignore" | "nginx.conf"
            )
        {
            continue;
        }
        // Named so that neither git nor cargo takes them for its own here.
        let relative = match relative {
            "ignore" | "env.native" => format!(".{relative}"),
            relative => relative.to_owned(),
        };
        write(dest, &source, &relative, engine)?;
    }
    Ok(())
}

fn render(source: &str, engine: &TemplateEngine) -> Result<String> {
    let template =
        Templates::get_template(source).with_context(|| format!("Missing template {source}"))?;
    Ok(engine.render(&template))
}

fn write(root: &Path, source: &str, relative: &str, engine: &TemplateEngine) -> Result<()> {
    let dest = root.join(relative);
    fs::create_dir_all(dest.parent().context("Missing destination directory")?)?;
    if source.ends_with(".png") || source.ends_with(".ico") || source.ends_with(".icns") {
        let asset = Templates::get(source).with_context(|| format!("Missing asset {source}"))?;
        fs::write(&dest, asset.data)?;
    } else {
        fs::write(&dest, render(source, engine)?)?;
    }
    Ok(())
}

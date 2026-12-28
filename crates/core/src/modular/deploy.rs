use super::{
    Workspace,
    execute::{npm_install, run},
    plan::npm,
};
use crate::{TemplateEngine, Templates};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::fs;
#[cfg(target_os = "linux")]
use std::fs::File;
use std::io::{ErrorKind, Write};
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};
use std::process::Command;

/// The major versions of PostgreSQL that the engine is tested with.
pub const POSTGRES_VERSIONS: RangeInclusive<u8> = 15..=19;
pub(super) const POSTGRES_DEFAULT: u8 = 18;
/// The first version whose image keeps its data in a folder for each version.
const POSTGRES_WITH_VERSIONED_DATA: u8 = 18;
/// What Supabase runs, and the newest that RDS has.
const POSTGRES_ON_SUPABASE: u8 = 17;
const POSTGRES_NEWEST_ON_RDS: u8 = 18;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Backend {
    Helm,
    Compose,
    Kustomize,
    Systemd,
    Aws,
    Vercel,
    Cloudflare,
}

impl Backend {
    const ALL: [Self; 7] = [
        Self::Compose,
        Self::Helm,
        Self::Kustomize,
        Self::Systemd,
        Self::Aws,
        Self::Vercel,
        Self::Cloudflare,
    ];

    /// Whether it runs an image from a registry.
    fn takes_image(self) -> bool {
        matches!(self, Self::Helm | Self::Kustomize | Self::Aws)
    }

    /// Whether it is one provider's own, with files that only who chose it has.
    fn is_stack(self) -> bool {
        matches!(self, Self::Aws | Self::Vercel | Self::Cloudflare)
    }

    /// The version of PostgreSQL an app gets here unless another is chosen.
    pub(super) fn usual_postgres(self) -> u8 {
        match self {
            Self::Vercel => POSTGRES_ON_SUPABASE,
            _ => POSTGRES_DEFAULT,
        }
    }

    /// Whether an app such as `config` can run here.
    pub(super) fn check(self, config: &Workspace) -> Result<()> {
        ensure!(config.api, "Deploying requires the API component");
        ensure!(
            config.flow || !self.is_stack(),
            "aws, vercel and cloudflare are for a flow server, such as `boots app` makes"
        );
        ensure!(
            config.web.is_some() || !matches!(self, Self::Vercel | Self::Cloudflare),
            "vercel and cloudflare serve the web app next to the server: add --web vite"
        );
        ensure!(
            self != Self::Aws
                || config.postgres.unwrap_or(POSTGRES_DEFAULT) <= POSTGRES_NEWEST_ON_RDS,
            "The newest PostgreSQL that Amazon RDS has is {POSTGRES_NEWEST_ON_RDS}"
        );
        Ok(())
    }
}

pub struct Deployment {
    pub backend: Backend,
    pub image: Option<String>,
    pub namespace: Option<String>,
    pub context: Option<String>,
    pub region: Option<String>,
    pub binary: Option<PathBuf>,
    pub dry_run: bool,
}

const IMAGE_PLACEHOLDER: &str = "boots-api-placeholder";
/// The longest name of a Helm release, and what fits in the names made of it elsewhere.
const LONGEST_RELEASE: usize = 53;

impl Deployment {
    fn validate(&self) -> Result<()> {
        let kubernetes = matches!(self.backend, Backend::Helm | Backend::Kustomize);
        if self.backend.takes_image() {
            let image = self
                .image
                .as_deref()
                .context("--image is required for Helm, Kustomize and AWS")?;
            ensure!(
                !image.starts_with('-')
                    && !image.is_empty()
                    && image
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || b".:/@_-".contains(&c)),
                "Invalid registry image reference"
            );
        }
        ensure!(
            self.backend.takes_image() || self.image.is_none(),
            "--image applies to Helm, Kustomize and AWS; the others build it"
        );
        ensure!(
            kubernetes || (self.namespace.is_none() && self.context.is_none()),
            "--namespace and --context apply to Helm and Kustomize"
        );
        ensure!(
            self.backend == Backend::Aws || self.region.is_none(),
            "--region applies to AWS; vercel.json and wrangler.jsonc say where the others run"
        );
        ensure!(
            (self.backend == Backend::Systemd) == self.binary.is_some(),
            "--binary is required for systemd and applies only to that backend"
        );
        Ok(())
    }
}

pub fn deploy(root: &Path, config: &Workspace, request: &Deployment) -> Result<()> {
    request.backend.check(config)?;
    request.validate()?;
    if !request.dry_run {
        ensure!(
            request.backend != Backend::Systemd || cfg!(target_os = "linux"),
            "systemd deployment requires a Linux host"
        );
        write_templates(root, config, Some(request.backend))?;
    }
    match request.backend {
        Backend::Compose => compose(root, config, request),
        Backend::Aws => aws(root, config, request),
        Backend::Vercel => vercel(root, config, request),
        Backend::Cloudflare => cloudflare(root, config, request),
        Backend::Helm => helm(root, config, request),
        Backend::Kustomize => kustomize(root, request),
        Backend::Systemd => systemd(root, config, request),
    }
}

/// `project` as the name of a release, a stack or a Worker.
pub(super) fn resource_name(project: &str) -> String {
    if project.len() <= LONGEST_RELEASE {
        return project.to_owned();
    }
    // Keep long workspace names distinct.
    let hash = project.bytes().fold(0x811c9dc5u32, |hash, byte| {
        (hash ^ u32::from(byte)).wrapping_mul(0x01000193)
    });
    let kept = LONGEST_RELEASE - "-00000000".len();
    format!("{}-{hash:08x}", project[..kept].trim_end_matches('-'))
}

fn files(backend: Backend) -> &'static [&'static str] {
    match backend {
        Backend::Compose => &["compose.yaml"],
        Backend::Helm => &[
            "helm/Chart.yaml",
            "helm/values.yaml",
            "helm/templates/api.yaml",
        ],
        Backend::Kustomize => &["kustomize/kustomization.yaml", "kustomize/api.yaml"],
        Backend::Systemd => &["systemd/api.service"],
        Backend::Aws => &["aws/stack.yaml"],
        Backend::Vercel => &["vercel/vercel.json", "vercel/vercelignore"],
        Backend::Cloudflare => &[
            "cloudflare/wrangler.jsonc",
            "cloudflare/worker.ts",
            "cloudflare/headers",
        ],
    }
}

/// Where a template goes in the workspace.
fn place(file: &str) -> PathBuf {
    match file {
        // Vercel looks for it at the root, and builds from there.
        "vercel/vercel.json" => "vercel.json".into(),
        "vercel/vercelignore" => ".vercelignore".into(),
        // The web build copies it next to the pages, where Cloudflare looks for it.
        "cloudflare/headers" => "apps/client/web/public/_headers".into(),
        _ => Path::new("deploy").join(file),
    }
}

pub(super) fn write_templates(
    root: &Path,
    config: &Workspace,
    selected: Option<Backend>,
) -> Result<()> {
    let mut engine = TemplateEngine::new();
    engine.set("project_name", &config.name);
    engine.set("image_placeholder", IMAGE_PLACEHOLDER);
    let postgres = config.postgres.unwrap_or(POSTGRES_DEFAULT);
    engine.set("postgres", &postgres.to_string());
    engine.set("postgres_data", postgres_data(postgres));
    engine.set("deployment_name", &resource_name(&config.name));
    for backend in Backend::ALL {
        let wanted = match selected {
            Some(selected) => selected == backend,
            None => !backend.is_stack() || config.deploy == Some(backend),
        };
        if !wanted {
            continue;
        }
        for file in files(backend) {
            let source = if config.flow { "flow/deploy" } else { "deploy" };
            let template = Templates::get_template(&format!("modular/{source}/{file}"))
                .with_context(|| format!("Missing deployment template {file}"))?;
            let path = root.join(place(file));
            write_if_missing(&path, &engine.render(&template))?;
        }
    }
    Ok(())
}

fn write_if_missing(path: &Path, body: &str) -> Result<()> {
    if path.is_file() {
        return Ok(());
    }
    let parent = path.parent().context("Missing deployment directory")?;
    fs::create_dir_all(parent)?;
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    file.write_all(body.as_bytes())
        .with_context(|| format!("Writing {}", path.display()))?;
    match file.persist_noclobber(path) {
        Ok(_) => Ok(()),
        Err(err) if err.error.kind() == ErrorKind::AlreadyExists && path.is_file() => Ok(()),
        Err(err) => Err(err.error).with_context(|| format!("Creating {}", path.display())),
    }
}

fn invoke(root: &Path, request: &Deployment, tool: &str, args: &[&str]) -> Result<()> {
    if request.dry_run {
        println!("{tool} {}", args.join(" "));
        Ok(())
    } else {
        run(root, tool, args)
    }
}

/// Where the image of this version keeps its data. A volume anywhere else is
/// gone with the container.
fn postgres_data(version: u8) -> &'static str {
    if version < POSTGRES_WITH_VERSIONED_DATA {
        "/var/lib/postgresql/data"
    } else {
        "/var/lib/postgresql"
    }
}

/// The major version of the PostgreSQL image that a Compose file runs, if any.
fn postgres_run_by(compose: &str) -> Option<u8> {
    let tag = compose
        .lines()
        .find_map(|line| line.trim().strip_prefix("image: postgres:"))?;
    let digits = tag.find(|c: char| !c.is_ascii_digit()).unwrap_or(tag.len());
    tag[..digits].parse().ok()
}

/// Whether a volume is where versions on the other side of 18 keep their data.
fn mounts_beside_data(compose: &str, version: u8) -> bool {
    let other = if version < POSTGRES_WITH_VERSIONED_DATA {
        POSTGRES_WITH_VERSIONED_DATA
    } else {
        POSTGRES_WITH_VERSIONED_DATA - 1
    };
    let mount = format!(":{}", postgres_data(other));
    !compose.contains("PGDATA")
        && compose
            .lines()
            .any(|line| line.trim().trim_matches('"').ends_with(&mount))
}

fn compose(root: &Path, config: &Workspace, request: &Deployment) -> Result<()> {
    const FILE: &str = "deploy/compose.yaml";
    let run_now = fs::read_to_string(root.join(FILE)).unwrap_or_default();
    if let (Some(chosen), Some(there)) = (config.postgres, postgres_run_by(&run_now)) {
        ensure!(
            chosen == there,
            "boots.toml says PostgreSQL {chosen} and {FILE} runs {there}. Version {chosen} cannot read the data that {there} wrote: \
             save it with pg_dumpall, then in {FILE} set `image: postgres:{chosen}` and mount a new volume at {}, and load it there. \
             Or set `postgres = {there}` in boots.toml",
            postgres_data(chosen)
        );
    }
    if let Some(there) = postgres_run_by(&run_now) {
        ensure!(
            !mounts_beside_data(&run_now, there),
            "The volume in {FILE} is not where PostgreSQL {there} keeps its data, which would be gone with the container: mount it at {}",
            postgres_data(there)
        );
    }
    invoke(
        root,
        request,
        "docker",
        &["compose", "-f", FILE, "up", "--build", "--wait"],
    )
}

/// What npm runs without having it installed.
fn npx() -> &'static str {
    if cfg!(windows) { "npx.cmd" } else { "npx" }
}

/// Brings the stack to what `deploy/aws/stack.yaml` says, with the image given, and tells its address.
fn aws(root: &Path, config: &Workspace, request: &Deployment) -> Result<()> {
    let image = format!(
        "Image={}",
        request.image.as_deref().context("Missing image")?
    );
    let stack = resource_name(&config.name);
    let region = request.region.as_deref();
    let region: Vec<&str> = region.into_iter().flat_map(|at| ["--region", at]).collect();
    let deploy = [
        "cloudformation",
        "deploy",
        "--template-file",
        "deploy/aws/stack.yaml",
        "--stack-name",
        &stack,
        "--capabilities",
        "CAPABILITY_IAM",
        "--parameter-overrides",
        &image,
    ];
    let tell = [
        "cloudformation",
        "describe-stacks",
        "--stack-name",
        &stack,
        "--query",
        "Stacks[0].Outputs[0].OutputValue",
        "--output",
        "text",
    ];
    invoke(root, request, "aws", &[&deploy[..], &region].concat())?;
    invoke(root, request, "aws", &[&tell[..], &region].concat())
}

/// Sends the workspace to Vercel, which builds the web app and the image itself.
fn vercel(root: &Path, config: &Workspace, request: &Deployment) -> Result<()> {
    let version = config.postgres.unwrap_or(POSTGRES_DEFAULT);
    if version != POSTGRES_ON_SUPABASE {
        eprintln!(
            "note: Supabase runs PostgreSQL {POSTGRES_ON_SUPABASE}, and `postgres = {version}` in boots.toml is only for Compose"
        );
    }
    invoke(
        root,
        request,
        npx(),
        &["--yes", "vercel", "deploy", "--prod"],
    )
}

/// Builds the web app here and sends it with the Worker and the image, which wrangler builds with Docker.
fn cloudflare(root: &Path, config: &Workspace, request: &Deployment) -> Result<()> {
    if !request.dry_run {
        npm_install(root)?;
    }
    let web = format!("{}-web", config.name);
    invoke(root, request, npm(), &["run", "build", "-w", &web])?;
    invoke(
        root,
        request,
        npx(),
        &[
            "--yes",
            "wrangler",
            "deploy",
            "--config",
            "deploy/cloudflare/wrangler.jsonc",
        ],
    )
}

fn cluster_args<'a>(request: &'a Deployment, context_flag: &'static str) -> Vec<&'a str> {
    let mut args = Vec::new();
    if let Some(context) = &request.context {
        args.extend([context_flag, context]);
    }
    if let Some(namespace) = &request.namespace {
        args.extend(["--namespace", namespace]);
    }
    args
}

fn helm(root: &Path, config: &Workspace, request: &Deployment) -> Result<()> {
    let release = resource_name(&config.name);
    let image = format!(
        "image={}",
        request.image.as_deref().context("Missing image")?
    );
    let mut args = cluster_args(request, "--kube-context");
    args.extend([
        "upgrade",
        "--install",
        &release,
        "deploy/helm",
        "--set-string",
        &image,
        "--wait",
    ]);
    invoke(root, request, "helm", &args)
}

fn kustomize(root: &Path, request: &Deployment) -> Result<()> {
    let source = ["kustomize", "deploy/kustomize"];
    if request.dry_run {
        invoke(root, request, "kubectl", &source)?;
        println!(
            "Kustomize image override: {}",
            request.image.as_deref().context("Missing image")?
        );
        let mut args = cluster_args(request, "--context");
        args.extend(["apply", "-k", "<rendered-overlay>"]);
        return invoke(root, request, "kubectl", &args);
    }
    let output = Command::new("kubectl")
        .args(source)
        .current_dir(root)
        .output()
        .context("Rendering Kustomize manifests")?;
    ensure!(
        output.status.success(),
        "kubectl kustomize failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stage = tempfile::tempdir()?;
    fs::write(stage.path().join("api.yaml"), output.stdout)?;
    let image = request.image.as_deref().context("Missing image")?;
    let overlay = serde_json::json!({
        "apiVersion": "kustomize.config.k8s.io/v1beta1",
        "kind": "Kustomization",
        "resources": ["api.yaml"],
        "images": [image_override(image)]
    });
    fs::write(
        stage.path().join("kustomization.yaml"),
        serde_json::to_vec(&overlay)?,
    )?;
    let path = stage
        .path()
        .to_str()
        .context("Expected a UTF-8 path for Kustomize")?;
    let mut args = cluster_args(request, "--context");
    args.extend(["apply", "-k", path]);
    invoke(root, request, "kubectl", &args)
}

fn image_override(image: &str) -> serde_json::Value {
    let (reference, digest) = image
        .split_once('@')
        .map_or((image, None), |(name, digest)| (name, Some(digest)));
    let (name, tag) = reference
        .rsplit_once(':')
        .filter(|(_, tag)| !tag.contains('/'))
        .map_or((reference, None), |(name, tag)| (name, Some(tag)));
    let mut result = serde_json::json!({"name": IMAGE_PLACEHOLDER, "newName": name});
    if let Some(tag) = tag {
        result["newTag"] = tag.into();
    }
    if let Some(digest) = digest {
        result["digest"] = digest.into();
    }
    result
}

fn systemd(root: &Path, config: &Workspace, request: &Deployment) -> Result<()> {
    let binary = root.join(request.binary.as_ref().context("Missing binary")?);
    let unit = format!("{}-api.service", config.name);
    if request.dry_run {
        println!(
            "Install {} as ~/.local/bin/{}-api",
            binary.display(),
            config.name
        );
        println!(
            "Install deploy/systemd/api.service as systemd/user/{unit} in the user config directory"
        );
    } else {
        install_systemd(root, config, &unit, &binary)?;
    }
    for args in [
        &["--user", "daemon-reload"][..],
        &["--user", "enable", &unit][..],
        &["--user", "restart", &unit][..],
    ] {
        invoke(root, request, "systemctl", args)?;
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn install_systemd(root: &Path, config: &Workspace, unit: &str, binary: &Path) -> Result<()> {
    let home = std::env::home_dir().context("No home directory for systemd user service")?;
    let config_dir = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .unwrap_or_else(|| home.join(".config"));
    let bin_dir = home.join(".local/bin");
    let unit_dir = config_dir.join("systemd/user");
    let source = File::open(binary).with_context(|| format!("Opening {}", binary.display()))?;
    ensure!(
        source.metadata()?.is_file(),
        "Expected a regular API binary"
    );
    let unit_source = File::open(root.join("deploy/systemd/api.service"))?;
    install_file(source, &bin_dir, &format!("{}-api", config.name), 0o755)?;
    install_file(unit_source, &unit_dir, unit, 0o644)
}

#[cfg(target_os = "linux")]
fn install_file(mut source: File, dir: &Path, name: &str, mode: u32) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::create_dir_all(dir)?;
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    std::io::copy(&mut source, &mut file)?;
    file.as_file()
        .set_permissions(fs::Permissions::from_mode(mode))?;
    file.persist(dir.join(name))?;
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn install_systemd(_: &Path, _: &Workspace, _: &str, _: &Path) -> Result<()> {
    anyhow::bail!("systemd deployment requires a Linux host")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kustomize_image_override_keeps_the_registry_port_and_digest() {
        let override_image = image_override("registry.test:5000/team/api:v1@sha256:abcdef");
        assert_eq!(override_image["newName"], "registry.test:5000/team/api");
        assert_eq!(override_image["newTag"], "v1");
        assert_eq!(override_image["digest"], "sha256:abcdef");
    }

    #[test]
    fn long_names_fit_where_they_go_and_stay_distinct() {
        let (one, other) = ("a".repeat(63) + "b", "a".repeat(63) + "c");
        assert_eq!(resource_name("short"), "short");
        assert_eq!(resource_name(&one).len(), LONGEST_RELEASE);
        assert_ne!(resource_name(&one), resource_name(&other));
    }

    #[test]
    fn a_volume_beside_the_data_is_noticed() {
        let compose = |mount: &str| format!("    volumes:\n      - \"db:{mount}\"\n");
        let (old, new) = ("/var/lib/postgresql/data", "/var/lib/postgresql");
        for (mount, version, beside) in [
            (old, 17, false),
            (new, 17, true),
            (old, 18, true),
            (new, 18, false),
        ] {
            assert_eq!(
                mounts_beside_data(&compose(mount), version),
                beside,
                "{mount} {version}"
            );
        }
        assert!(!mounts_beside_data(
            &(compose(new) + "PGDATA: /var/lib/postgresql/own"),
            17
        ));
    }

    #[test]
    fn the_postgres_of_a_compose_file_is_known_by_its_tag() {
        for (image, version) in [
            ("postgres:18", Some(18)),
            ("postgres:17.2-alpine", Some(17)),
            ("postgres:latest", None),
            ("example/app:18", None),
        ] {
            let compose = format!("services:\n  db:\n    image: {image}\n");
            assert_eq!(postgres_run_by(&compose), version, "{image}");
        }
    }
}

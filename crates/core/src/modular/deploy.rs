use super::{Workspace, execute::run};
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Backend {
    Helm,
    Compose,
    Kustomize,
    Systemd,
    CloudRun,
}

impl Backend {
    const ALL: [Self; 5] = [
        Self::Compose,
        Self::Helm,
        Self::Kustomize,
        Self::Systemd,
        Self::CloudRun,
    ];

    /// Whether it runs an image from a registry.
    fn takes_image(self) -> bool {
        matches!(self, Self::Helm | Self::Kustomize | Self::CloudRun)
    }
}

pub struct Deployment {
    pub backend: Backend,
    pub image: Option<String>,
    pub namespace: Option<String>,
    pub context: Option<String>,
    pub region: Option<String>,
    pub project: Option<String>,
    pub binary: Option<PathBuf>,
    pub dry_run: bool,
}

const IMAGE_PLACEHOLDER: &str = "boots-api-placeholder";
const GCLOUD: &str = if cfg!(windows) {
    "gcloud.cmd"
} else {
    "gcloud"
};

impl Deployment {
    fn validate(&self) -> Result<()> {
        let kubernetes = matches!(self.backend, Backend::Helm | Backend::Kustomize);
        if self.backend.takes_image() {
            let image = self
                .image
                .as_deref()
                .context("--image is required for Helm, Kustomize and Cloud Run")?;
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
            "--image applies to Helm, Kustomize and Cloud Run"
        );
        ensure!(
            kubernetes || (self.namespace.is_none() && self.context.is_none()),
            "--namespace and --context apply to Helm and Kustomize"
        );
        ensure!(
            self.backend == Backend::CloudRun || (self.region.is_none() && self.project.is_none()),
            "--region and --project apply to Cloud Run"
        );
        ensure!(
            (self.backend == Backend::Systemd) == self.binary.is_some(),
            "--binary is required for systemd and applies only to that backend"
        );
        Ok(())
    }
}

pub fn deploy(root: &Path, config: &Workspace, request: &Deployment) -> Result<()> {
    ensure!(
        config.api,
        "Deploy requires a workspace with the API component"
    );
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
        Backend::CloudRun => cloud_run(root, config, request),
        Backend::Helm => helm(root, config, request),
        Backend::Kustomize => kustomize(root, request),
        Backend::Systemd => systemd(root, config, request),
    }
}

/// The longest name of a Helm release, and of a Cloud Run service.
const LONGEST_RELEASE: usize = 53;
const LONGEST_SERVICE: usize = 49;

fn resource_name(project: &str, longest: usize) -> String {
    if project.len() <= longest {
        return project.to_owned();
    }
    // Keep long workspace names distinct.
    let hash = project.bytes().fold(0x811c9dc5u32, |hash, byte| {
        (hash ^ u32::from(byte)).wrapping_mul(0x01000193)
    });
    let kept = longest - "-00000000".len();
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
        Backend::CloudRun => &["cloud-run/service.yaml"],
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
    for backend in Backend::ALL {
        if selected.is_some_and(|selected| selected != backend) {
            continue;
        }
        let longest = match backend {
            Backend::CloudRun => LONGEST_SERVICE,
            _ => LONGEST_RELEASE,
        };
        engine.set("deployment_name", &resource_name(&config.name, longest));
        for file in files(backend) {
            let source = if config.flow { "flow/deploy" } else { "deploy" };
            let template = Templates::get_template(&format!("modular/{source}/{file}"))
                .with_context(|| format!("Missing deployment template {file}"))?;
            let path = root.join("deploy").join(file);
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

/// Replaces the service as `deploy/cloud-run/service.yaml` describes it, with the image given.
fn cloud_run(root: &Path, config: &Workspace, request: &Deployment) -> Result<()> {
    const FILE: &str = "deploy/cloud-run/service.yaml";
    let image = request.image.as_deref().context("Missing image")?;
    let service = match fs::read_to_string(root.join(FILE)) {
        Ok(text) => text,
        // It would be written now, but not for a dry run.
        Err(error) if error.kind() == ErrorKind::NotFound && request.dry_run => {
            IMAGE_PLACEHOLDER.to_owned()
        }
        Err(error) => return Err(error).with_context(|| format!("Reading {FILE}")),
    };
    ensure!(
        service.contains(IMAGE_PLACEHOLDER),
        "{FILE} names an image of its own; write `image: {IMAGE_PLACEHOLDER}` there, which --image replaces"
    );
    if config.flow && sleeps(&service) && goes_by_time(root) {
        eprintln!(
            "note: app.yaml has flows that go by time, and with minScale \"0\" nothing runs while nobody uses the app: \
             they go on with the next request. Set minScale \"1\" in {FILE} if they must be on time"
        );
    }
    let mut args = vec!["run", "services", "replace"];
    let mut place = Vec::new();
    for (flag, value) in [
        ("--region", &request.region),
        ("--project", &request.project),
    ] {
        if let Some(value) = value {
            place.extend([flag, value.as_str()]);
        }
    }
    if request.dry_run {
        args.push(FILE);
        args.extend(place);
        println!("Cloud Run image: {image}");
        return invoke(root, request, GCLOUD, &args);
    }
    let stage = tempfile::tempdir()?;
    let file = stage.path().join("service.yaml");
    fs::write(&file, service.replace(IMAGE_PLACEHOLDER, image))?;
    args.push(
        file.to_str()
            .context("Expected a UTF-8 path for Cloud Run")?,
    );
    args.extend(place);
    invoke(root, request, GCLOUD, &args)
}

/// Whether the service may have no instance at all.
fn sleeps(service: &str) -> bool {
    service
        .lines()
        .any(|line| line.trim() == "autoscaling.knative.dev/minScale: \"0\"")
}

/// Whether some flow starts or ends a step at a time of its own.
fn goes_by_time(root: &Path) -> bool {
    let yaml = fs::read_to_string(root.join("crates/core/app.yaml")).unwrap_or_default();
    let says = |word: &str| yaml.contains(word);
    says("on: every ") || ((says("wait:") || says("ask:")) && says("timeout:"))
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
    let release = resource_name(&config.name, LONGEST_RELEASE);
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
        for longest in [LONGEST_RELEASE, LONGEST_SERVICE] {
            assert_eq!(resource_name("short", longest), "short");
            assert_eq!(resource_name(&one, longest).len(), longest);
            assert_ne!(resource_name(&one, longest), resource_name(&other, longest));
        }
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

use super::{Workspace, execute::run};
use crate::{TemplateEngine, Templates};
use anyhow::{Context, Result, ensure};
use std::fs;
#[cfg(target_os = "linux")]
use std::fs::File;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    Helm,
    Compose,
    Kustomize,
    Systemd,
}

pub struct Deployment {
    pub backend: Backend,
    pub image: Option<String>,
    pub namespace: Option<String>,
    pub context: Option<String>,
    pub binary: Option<PathBuf>,
    pub dry_run: bool,
}

const IMAGE_PLACEHOLDER: &str = "boots-api-placeholder";

impl Deployment {
    fn validate(&self) -> Result<()> {
        let kubernetes = matches!(self.backend, Backend::Helm | Backend::Kustomize);
        if kubernetes {
            let image = self
                .image
                .as_deref()
                .context("--image is required for Helm and Kustomize")?;
            ensure!(
                !image.starts_with('-')
                    && !image.is_empty()
                    && image
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || b".:/@_-".contains(&c)),
                "Invalid registry image reference"
            );
        } else {
            ensure!(
                self.image.is_none() && self.namespace.is_none() && self.context.is_none(),
                "--image, --namespace and --context apply to Helm and Kustomize"
            );
        }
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
        Backend::Compose => invoke(
            root,
            request,
            "docker",
            &[
                "compose",
                "-f",
                "deploy/compose.yaml",
                "up",
                "--build",
                "--wait",
            ],
        ),
        Backend::Helm => helm(root, config, request),
        Backend::Kustomize => kustomize(root, request),
        Backend::Systemd => systemd(root, config, request),
    }
}

fn resource_name(project: &str) -> String {
    if project.len() <= 53 {
        return project.to_owned();
    }
    // Helm allows 53 characters. Keep long workspace names distinct.
    let hash = project.bytes().fold(0x811c9dc5u32, |hash, byte| {
        (hash ^ u32::from(byte)).wrapping_mul(0x01000193)
    });
    format!("{}-{hash:08x}", project[..44].trim_end_matches('-'))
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
    }
}

pub(super) fn write_templates(
    root: &Path,
    config: &Workspace,
    selected: Option<Backend>,
) -> Result<()> {
    let mut engine = TemplateEngine::new();
    engine.set("project_name", &config.name);
    engine.set("deployment_name", &resource_name(&config.name));
    engine.set("image_placeholder", IMAGE_PLACEHOLDER);
    for backend in [
        Backend::Compose,
        Backend::Helm,
        Backend::Kustomize,
        Backend::Systemd,
    ] {
        if selected.is_some_and(|selected| selected != backend) {
            continue;
        }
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
}

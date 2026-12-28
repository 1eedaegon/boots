use rust_embed::Embed;

/// Cargo leaves directories that hold a `Cargo.toml` out of a package, so the
/// manifests of templates are kept as `Cargo.toml.in`.
const MANIFEST: &str = "Cargo.toml";
const KEPT_AS: &str = "Cargo.toml.in";

#[derive(Embed)]
#[folder = "templates/"]
pub struct Templates;

impl Templates {
    pub fn get_template(path: &str) -> Option<String> {
        let file = match path.strip_suffix(MANIFEST) {
            Some(dir) => Self::get(&format!("{dir}{KEPT_AS}")),
            None => Self::get(path),
        };
        file.map(|f| String::from_utf8_lossy(&f.data).to_string())
    }

    pub fn list_templates(prefix: &str) -> Vec<String> {
        Self::iter()
            .filter(|path| path.starts_with(prefix))
            .map(|path| match path.strip_suffix(KEPT_AS) {
                Some(dir) => format!("{dir}{MANIFEST}"),
                None => path.to_string(),
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::Templates;

    #[test]
    fn no_template_is_left_out_of_the_package() {
        let left_out: Vec<_> = Templates::iter()
            .filter(|path| path.ends_with("/Cargo.toml"))
            .collect();
        assert!(
            left_out.is_empty(),
            "keep these as Cargo.toml.in: {left_out:?}"
        );
    }

    #[test]
    fn a_manifest_is_found_under_its_own_name() {
        let path = "modular/core/Cargo.toml";
        assert!(Templates::list_templates("modular/core/").contains(&path.to_owned()));
        assert!(Templates::get_template(path).is_some_and(|text| text.contains("[package]")));
    }
}

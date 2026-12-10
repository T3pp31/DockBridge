mod model;
mod render;
#[cfg(test)]
mod tests;
mod validate;

use std::fs;
use std::path::{Path, PathBuf};

use model::FeatureMap;

pub(crate) fn execute(check: bool, markdown: Option<PathBuf>) -> Result<(), String> {
    let root = repository_root()?;
    let map_path = root.join("docs/feature-map.toml");
    let content = fs::read_to_string(&map_path)
        .map_err(|error| format!("cannot read {}: {error}", map_path.display()))?;
    let map: FeatureMap = toml::from_str(&content)
        .map_err(|error| format!("cannot parse {}: {error}", map_path.display()))?;

    let mut errors = validate::run(&root, &map);
    if check {
        let markdown_path = root.join("docs/feature-map.md");
        let expected = render::markdown(&map);
        match read_generated_markdown(&markdown_path) {
            Ok(actual)
                if normalized_generated_markdown(&actual)
                    == normalized_generated_markdown(&expected) => {}
            Ok(_) => errors.push(format!(
                "{} is stale; run `cargo xtask feature-map --markdown docs/feature-map.md`",
                markdown_path.display()
            )),
            Err(error) => errors.push(error),
        }
    }
    if !errors.is_empty() {
        return Err(format!(
            "feature map validation failed:\n{}",
            errors.join("\n")
        ));
    }

    let has_markdown = markdown.is_some();
    if let Some(path) = markdown {
        let path = if path.is_absolute() {
            path
        } else {
            root.join(path)
        };
        let rendered = render::markdown(&map);
        write_generated_markdown(&root, &path, &rendered)?;
        println!("wrote {}", path.display());
    }

    if check || !has_markdown {
        println!("feature map valid: {} features", map.features.len());
    }
    Ok(())
}

fn repository_root() -> Result<PathBuf, String> {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    manifest_dir
        .parent()
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .ok_or_else(|| "cannot resolve repository root".to_string())
}

fn normalized_generated_markdown(value: &str) -> String {
    value
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .trim_end_matches('\n')
        .to_string()
}

fn read_generated_markdown(path: &Path) -> Result<String, String> {
    let metadata = fs::symlink_metadata(path).map_err(|error| {
        format!(
            "cannot read generated feature map {}: {error}",
            path.display()
        )
    })?;
    if metadata.file_type().is_symlink() {
        return Err(format!(
            "generated feature map {} is a symlink; refusing to follow it",
            path.display()
        ));
    }
    fs::read_to_string(path).map_err(|error| {
        format!(
            "cannot read generated feature map {}: {error}",
            path.display()
        )
    })
}

fn write_generated_markdown(root: &Path, path: &Path, rendered: &str) -> Result<(), String> {
    let canonical_root = root
        .canonicalize()
        .map_err(|error| format!("cannot canonicalize repository root: {error}"))?;
    let parent = path
        .parent()
        .ok_or_else(|| format!("output path {} has no parent directory", path.display()))?;
    let canonical_parent = parent.canonicalize().map_err(|error| {
        format!(
            "cannot canonicalize output directory {}: {error}",
            parent.display()
        )
    })?;
    if !canonical_parent.starts_with(&canonical_root) {
        return Err(format!(
            "output path {} escapes the repository root",
            path.display()
        ));
    }
    if let Ok(metadata) = fs::symlink_metadata(path) {
        if metadata.file_type().is_symlink() {
            return Err(format!(
                "output path {} is a symlink; refusing to overwrite it",
                path.display()
            ));
        }
    }
    fs::write(path, rendered).map_err(|error| format!("cannot write {}: {error}", path.display()))
}

use std::io::Read;
use std::path::{Path, PathBuf};

pub const MAX_EFFECT_SOURCE_BYTES: usize = 256 * 1024;

#[derive(Debug, Clone)]
pub struct EffectFile {
    pub name: String,
    pub path: PathBuf,
}

#[derive(Debug, Default)]
pub struct EffectDiscovery {
    pub files: Vec<EffectFile>,
    pub diagnostics: Vec<String>,
}

pub fn effects_dir() -> anyhow::Result<PathBuf> {
    let config = dirs::config_dir()
        .ok_or_else(|| anyhow::anyhow!("could not determine the XDG config directory"))?;
    Ok(config.join("wallr").join("effects"))
}

pub fn discover(directory: &Path) -> anyhow::Result<EffectDiscovery> {
    let entries = match std::fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(EffectDiscovery::default());
        }
        Err(error) => {
            return Err(anyhow::anyhow!(
                "could not read effects directory {}: {error}",
                directory.display()
            ));
        }
    };

    let mut paths = Vec::new();
    let mut diagnostics = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| {
            anyhow::anyhow!("could not inspect an effects directory entry: {error}")
        })?;
        let path = entry.path();
        if path.extension().is_none_or(|extension| extension != "wgsl") {
            continue;
        }
        let file_type = entry
            .file_type()
            .map_err(|error| anyhow::anyhow!("could not inspect {}: {error}", path.display()))?;
        if !file_type.is_file() {
            diagnostics.push(format!("{}: expected a regular .wgsl file", path.display()));
            continue;
        }
        paths.push(path);
    }
    paths.sort();

    let mut files = Vec::with_capacity(paths.len());
    let mut names = std::collections::HashSet::new();
    for path in paths {
        let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
            diagnostics.push(format!("{}: filename is not valid UTF-8", path.display()));
            continue;
        };
        if !wallr_common::effect::is_custom_effect_name(stem) {
            diagnostics.push(format!(
                "{}: filename must be a lowercase effect name (letters, numbers, and single hyphens)",
                path.display()
            ));
            continue;
        }
        if !names.insert(stem.to_string()) {
            diagnostics.push(format!(
                "{}: duplicate effect name '{stem}'",
                path.display()
            ));
            continue;
        }
        files.push(EffectFile {
            name: stem.to_string(),
            path,
        });
    }
    Ok(EffectDiscovery { files, diagnostics })
}

pub fn read_source(path: &Path) -> anyhow::Result<String> {
    let mut file = std::fs::File::open(path)
        .map_err(|error| anyhow::anyhow!("could not open {}: {error}", path.display()))?;
    let mut bytes = Vec::with_capacity(8 * 1024);
    file.by_ref()
        .take((MAX_EFFECT_SOURCE_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|error| anyhow::anyhow!("could not read {}: {error}", path.display()))?;
    anyhow::ensure!(
        bytes.len() <= MAX_EFFECT_SOURCE_BYTES,
        "{} exceeds the {} KiB shader source limit",
        path.display(),
        MAX_EFFECT_SOURCE_BYTES / 1024
    );
    String::from_utf8(bytes)
        .map_err(|error| anyhow::anyhow!("{} is not valid UTF-8: {error}", path.display()))
}

pub fn validate_source(source: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        source.len() <= MAX_EFFECT_SOURCE_BYTES,
        "shader source exceeds the {} KiB limit",
        MAX_EFFECT_SOURCE_BYTES / 1024
    );
    let module = naga::front::wgsl::parse_str(source)
        .map_err(|error| anyhow::anyhow!("WGSL parse failed:\n{}", error.emit_to_string(source)))?;
    naga::valid::Validator::new(
        naga::valid::ValidationFlags::all(),
        naga::valid::Capabilities::all(),
    )
    .validate(&module)
    .map_err(|error| anyhow::anyhow!("WGSL validation failed: {error}"))?;

    let has_fragment = module
        .entry_points
        .iter()
        .any(|entry| entry.name == "fs_main" && entry.stage == naga::ShaderStage::Fragment);
    anyhow::ensure!(
        has_fragment,
        "shader must define a fragment entry point named fs_main"
    );
    Ok(())
}

pub fn validate_directory(directory: &Path) -> anyhow::Result<(usize, Vec<String>)> {
    let discovery = discover(directory)?;
    let mut diagnostics = discovery.diagnostics;
    let mut valid = 0;
    for file in discovery.files {
        match read_source(&file.path).and_then(|source| {
            validate_source(&source)
                .map_err(|error| anyhow::anyhow!("{}: {error}", file.path.display()))
        }) {
            Ok(()) => valid += 1,
            Err(error) => diagnostics.push(error.to_string()),
        }
    }
    Ok((valid, diagnostics))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovers_effects_in_filename_order_and_reports_invalid_names() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("zeta.wgsl"), "source").unwrap();
        std::fs::write(directory.path().join("alpha-2.wgsl"), "source").unwrap();
        std::fs::write(directory.path().join("Not Valid.wgsl"), "source").unwrap();
        std::fs::write(directory.path().join("ignored.txt"), "source").unwrap();

        let found = discover(directory.path()).unwrap();

        assert_eq!(
            found
                .files
                .iter()
                .map(|file| file.name.as_str())
                .collect::<Vec<_>>(),
            ["alpha-2", "zeta"]
        );
        assert_eq!(found.diagnostics.len(), 1);
    }

    #[test]
    fn missing_directory_is_an_empty_effect_set() {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path().join("missing");
        assert!(discover(&directory).unwrap().files.is_empty());
    }

    #[test]
    fn rejects_invalid_wgsl_and_missing_entry_point() {
        assert!(validate_source("this is not wgsl").is_err());
        assert!(validate_source("@compute @workgroup_size(1) fn main() {}").is_err());
    }

    #[test]
    fn shipped_examples_validate() {
        for source in [
            include_str!("../../samples/effects/smooth-wipe.wgsl"),
            include_str!("../../samples/effects/pixel-dissolve.wgsl"),
            include_str!("../../samples/effects/aurora-reveal.wgsl"),
        ] {
            validate_source(source)
                .expect("shipped example must validate against the custom interface");
        }
    }

    #[test]
    fn rejects_source_over_the_limit() {
        assert!(validate_source(&" ".repeat(MAX_EFFECT_SOURCE_BYTES + 1)).is_err());
    }
}

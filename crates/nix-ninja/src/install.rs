//! The virtual `install` target: what `meson install` would put under the
//! prefix, as one derivation whose output, named `install`, is that tree.
//!
//! Meson's install plan (`meson-info/intro-install_plan.json`) lists every
//! installed file with its destination. Built targets come from the
//! derivations nix-ninja generates for them; everything else (headers, data,
//! configure-time files such as `.pc` files) is uploaded as is.
//!
//! TODO: This cuts corners; see "The `install` target" in `docs/design.md`
//! for what `meson install` does that this doesn't.

use crate::task::Tools;
use anyhow::{anyhow, Context, Result};
use harmonia_store_content_address::ContentAddressMethodAlgorithm;
use harmonia_store_derivation::derivation::{Derivation, DerivationOutput};
use harmonia_store_derivation::derived_path::SingleDerivedPath;
use harmonia_store_derivation::placeholder::Placeholder;
use harmonia_store_path::StoreDir;
use nix_builder_rpc_client::BuilderRpcClient;
use nix_ninja_task::derived_file::DerivedFile;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The name of the virtual target, and of the installing derivation's output.
pub const TARGET: &str = "install";

#[derive(Deserialize)]
struct Entry {
    destination: String,
}

#[derive(Deserialize)]
struct BuildOption {
    name: String,
    section: String,
    value: serde_json::Value,
}

/// Meson's install plan, with destinations resolved relative to the prefix.
pub struct Plan {
    /// Built files, by path relative to the build directory.
    pub targets: Vec<(String, PathBuf)>,
    /// Files and directories meson installs as they are.
    pub files: Vec<(PathBuf, PathBuf)>,
}

impl Plan {
    pub fn read(build_dir: &Path) -> Result<Self> {
        let info = build_dir.join("meson-info");
        let plan: BTreeMap<String, BTreeMap<PathBuf, Entry>> =
            read_json(&info.join("intro-install_plan.json"))?;
        let options: Vec<BuildOption> = read_json(&info.join("intro-buildoptions.json"))?;

        // Destinations name meson's directory options, and also a project's
        // own options (e.g. Nix's `{profile-dir}`), which a subproject's are
        // listed as `<subproject>:<name>`; index those by bare name too.
        let mut dirs: BTreeMap<String, String> = BTreeMap::new();
        for option in options {
            let Some(value) = option.value.as_str() else {
                continue;
            };
            if option.section != "directory" && option.section != "user" {
                continue;
            }
            if let Some((_, bare)) = option.name.rsplit_once(':') {
                dirs.entry(bare.to_owned())
                    .or_insert_with(|| value.to_owned());
            }
            dirs.insert(option.name, value.to_owned());
        }
        let prefix = dirs.remove("prefix").unwrap_or_default();
        // Absolute directories under the prefix become relative to it.
        for value in dirs.values_mut() {
            if let Some(rel) = value.strip_prefix(&prefix) {
                *value = rel.trim_start_matches('/').to_owned();
            }
        }
        let libdir = dirs.get("libdir").cloned().unwrap_or_else(|| "lib".into());
        dirs.insert("libdir_shared".into(), libdir.clone());
        dirs.insert("libdir_static".into(), libdir);
        dirs.insert("prefix".into(), String::new());

        let resolve = |dest: &str| -> Result<PathBuf> {
            let mut out = dest.to_owned();
            for (name, value) in &dirs {
                out = out.replace(&format!("{{{name}}}"), value);
            }
            if out.contains('{') {
                return Err(anyhow!("unknown placeholder in install destination {dest}"));
            }
            Ok(PathBuf::from(out.trim_start_matches('/')))
        };

        let mut targets = Vec::new();
        let mut files = Vec::new();
        for (section, entries) in plan {
            for (path, entry) in entries {
                let dest = resolve(&entry.destination)?;
                if section == "targets" {
                    let rel = path.strip_prefix(build_dir).with_context(|| {
                        format!("install target {} outside the build dir", path.display())
                    })?;
                    let rel = rel.to_str().context("non-UTF-8 target path")?.to_owned();
                    targets.push((rel, dest));
                } else {
                    files.push((path, dest));
                }
            }
        }
        Ok(Plan { targets, files })
    }

    /// Upload the files installed as they are, placed at their destinations.
    pub fn upload_files(&self, rpc_client: &Arc<BuilderRpcClient>) -> Result<Vec<DerivedFile>> {
        self.files
            .iter()
            .map(|(path, dest)| {
                let name = path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "source".into());
                let store_path = rpc_client
                    .add_to_store_nar(&name, path)
                    .with_context(|| format!("uploading {}", path.display()))?;
                Ok(DerivedFile {
                    derived_path: SingleDerivedPath::Opaque(store_path),
                    build_path: dest.clone(),
                    rel_path: None,
                })
            })
            .collect()
    }
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T> {
    let bytes = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    serde_json::from_slice(&bytes).with_context(|| format!("parsing {}", path.display()))
}

/// The derivation installing `inputs`, each already placed at its
/// destination by its `build_path`. `nix-ninja-task` symlinks them into its
/// working directory, which is then copied, dereferenced, to `$install`.
pub fn derivation(
    tools: &Tools,
    store_dir: &StoreDir,
    system: &str,
    inputs: &[DerivedFile],
) -> Result<Derivation> {
    let mut drv = Derivation::new(
        "ninja-install".parse()?,
        system.as_bytes().to_vec().into(),
        format!(
            "{}/bin/nix-ninja-task",
            store_dir.display(&tools.nix_ninja_task)
        )
        .into_bytes()
        .into(),
    );
    // Nix only sets the output variables a derivation's env names, so name
    // ours, as stdenv would.
    let output = Placeholder::standard_output(&TARGET.parse()?)
        .render()
        .display()
        .to_string();
    drv.env
        .insert(TARGET.as_bytes().into(), output.into_bytes().into());
    drv.args.push(b"--outputs="[..].into());
    drv.args.push(
        format!("mkdir -p ${TARGET} && cp -rL --no-preserve=ownership . ${TARGET}/")
            .into_bytes()
            .into(),
    );

    drv.inputs
        .insert(SingleDerivedPath::Opaque(tools.coreutils.clone()));
    drv.inputs
        .insert(SingleDerivedPath::Opaque(tools.nix_ninja_task.clone()));
    let mut encoded: Vec<String> = inputs
        .iter()
        .map(|input| {
            drv.inputs.insert(input.derived_path.clone());
            input.to_encoded(store_dir)
        })
        .collect();
    encoded.sort();
    drv.env.insert(
        b"NIX_NINJA_INPUTS"[..].into(),
        encoded.join(" ").into_bytes().into(),
    );
    drv.env.insert(
        b"PATH"[..].into(),
        format!("{}/bin", store_dir.display(&tools.coreutils))
            .into_bytes()
            .into(),
    );

    drv.outputs.insert(
        TARGET.parse()?,
        DerivationOutput::CAFloating(ContentAddressMethodAlgorithm::NixArchive(
            harmonia_utils_hash::Algorithm::SHA256,
        )),
    );
    Ok(drv)
}

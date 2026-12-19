//! The Bazel files that snekpm writes, and how it runs Bazel.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, ensure};

use crate::manifest::{Kind, Manifest};
use crate::store::Resolved;

pub const DEFS: &str = "snekpm.bzl";
pub const MODULE: &str = "MODULE.bazel";
const MARK: &str = "# Written by snekpm from snekpm.toml. Don't edit it.\n";
/// The version that Rattle pins.
pub const BAZEL_VERSION: &str = "9.3.1";

/// Overrides go by a module's name, so a package with a bare name could replace a module that Rattle
/// uses, such as rules_rust. With the prefix, it can't.
pub fn module_name(package: &str) -> String {
    format!("snekpm_{package}")
}

pub fn label(package: &str) -> String {
    format!("@{}//:{package}", module_name(package))
}

/// Writes one of the package's own files, but never through a symlink, which could lead out of it.
pub fn write_file(path: &Path, text: &str) -> Result<()> {
    let is_symlink = fs::symlink_metadata(path).is_ok_and(|it| it.is_symlink());
    ensure!(!is_symlink, "{} is a symlink, so snekpm won't write to it", path.display());
    fs::write(path, text).with_context(|| format!("cannot write {}", path.display()))
}

fn list(items: impl Iterator<Item = String>) -> String {
    let items: String = items.map(|it| format!("    \"{it}\",\n")).collect();
    if items.is_empty() { "[]".to_owned() } else { format!("[\n{items}]") }
}

/// `snekpm.bzl`, which depends only on the package's own manifest. The audit compares it with this.
pub fn render_defs(manifest: &Manifest) -> String {
    let labels = manifest.dependencies.keys().map(|it| label(it));
    let deps = list(std::iter::once("@rattle//library/std".to_owned()).chain(labels));
    let axioms = list(manifest.audit.allow_axioms.iter().cloned());
    format!("{MARK}\nDEPS = {deps}\n\n# Rattle needs each crate to list its dependencies' axioms.\nAXIOMS = {axioms}\n")
}

/// Bazel uses only the root module's overrides, so this has one for every package, however deep.
pub fn render_module(manifest: &Manifest, packages: &[Resolved]) -> String {
    let package = &manifest.package;
    let mut text = format!(
        "{MARK}\nmodule(\n    name = \"{}\",\n    version = \"{}\",\n)\n\n# snekpm finds it through RATTLE_HOME.\nbazel_dep(name = \"rattle\")\n",
        module_name(&package.name),
        package.version
    );
    for name in manifest.dependencies.keys() {
        text += &format!("bazel_dep(name = \"{}\")\n", module_name(name));
    }
    for it in packages {
        text += &format!(
            "\nlocal_path_override(\n    module_name = \"{}\",\n    path = \"{}\",\n)\n",
            module_name(&it.locked.name),
            it.relative
        );
    }
    text
}

pub fn render_build(manifest: &Manifest) -> String {
    let rule = if manifest.package.kind == Kind::Bin { "rattle_binary" } else { "rattle_library" };
    format!(
        "load(\"@rattle//bazel:rules.bzl\", \"{rule}\")\nload(\"//:snekpm.bzl\", \"AXIOMS\", \"DEPS\")\n\n{rule}(\n    name = \"{}\",\n    axioms = AXIOMS,\n    deps = DEPS,\n)\n",
        manifest.package.name
    )
}

/// Fails if a file that snekpm would replace was written by someone else.
pub fn check_ours(root: &Path) -> Result<()> {
    for name in [MODULE, DEFS] {
        if let Ok(text) = fs::read_to_string(root.join(name)) {
            ensure!(text.starts_with(MARK), "snekpm writes {name}, but this one isn't its own, so move it away first");
        }
    }
    Ok(())
}

/// Whether a `.bazelignore` has the store's folder, spelled just as Bazel needs it.
pub fn ignores_store(text: &str) -> bool {
    text.split('\n').any(|it| it == ".snekpm")
}

pub fn write(root: &Path, manifest: &Manifest, packages: &[Resolved]) -> Result<()> {
    check_ours(root)?;
    write_file(&root.join(MODULE), &render_module(manifest, packages))?;
    write_file(&root.join(DEFS), &render_defs(manifest))?;
    if !root.join(".bazelversion").exists() {
        write_file(&root.join(".bazelversion"), &format!("{BAZEL_VERSION}\n"))?;
    }
    // Otherwise `//...` would also build what is in the store.
    let ignored = fs::read_to_string(root.join(".bazelignore")).unwrap_or_default();
    if !ignores_store(&ignored) {
        write_file(&root.join(".bazelignore"), &format!(".snekpm\n{ignored}"))?;
    }
    Ok(())
}

/// A Bazel command that ignores every `.bazelrc`, since one could turn off proof checking.
pub fn command(root: &Path, verb: &str, package: &str, extra: &[String]) -> Result<Command> {
    let home = std::env::var_os("RATTLE_HOME").map(PathBuf::from).context(
        "set RATTLE_HOME to a checkout of https://github.com/anthropics/rattle where you have run rattle/bootstrap.sh",
    )?;
    let module = home.join("rattle").canonicalize().context("RATTLE_HOME has no rattle folder")?;
    ensure!(module.join(MODULE).is_file(), "{} isn't Rattle's Bazel module", module.display());
    let mut command = Command::new(std::env::var_os("SNEKPM_BAZEL").unwrap_or_else(|| "bazel".into()));
    command
        .current_dir(root)
        // Bazelisk would otherwise run the package's own tools/bazel, or a Bazel that it names.
        .env("BAZELISK_SKIP_WRAPPER", "1")
        .env("USE_BAZEL_VERSION", BAZEL_VERSION)
        .args(["--nosystem_rc", "--nohome_rc", "--noworkspace_rc", verb]);
    // These follow the user's options, so that they win. Bazel's own lock can hold commands that it runs
    // while fetching, so a cloned project's is never used.
    let ours = [
        format!("--override_module=rattle={}", module.display()),
        "--lockfile_mode=off".to_owned(),
        // Its links to what it built go where the audit and `//...` don't look, so any other link is refused.
        "--symlink_prefix=.snekpm/bazel-".to_owned(),
    ];
    let target = format!("//:{package}");
    // For `run`, what follows `--` goes to the program.
    if verb == "run" {
        command.args(ours).arg(target).arg("--").args(extra);
    } else {
        // `//...` leaves out what is tagged `manual`, which the package itself could be.
        command.args(extra).args(ours).args([target.as_str(), "//..."]);
    }
    Ok(command)
}

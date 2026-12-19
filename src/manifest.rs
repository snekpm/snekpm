//! `snekpm.toml`, the file that a person edits.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;

pub const FILE: &str = "snekpm.toml";

/// Names that would collide with Rattle's own module or library crates.
const RESERVED: [&str; 8] = ["rattle", "core", "os", "access", "heap", "global", "alloc", "std"];

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub package: Package,
    #[serde(default)]
    pub dependencies: BTreeMap<String, Dependency>,
    #[serde(default)]
    pub audit: Policy,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Package {
    pub name: String,
    pub version: semver::Version,
    #[serde(default)]
    pub kind: Kind,
    #[serde(default, rename = "description")]
    pub _description: String,
    #[serde(default, rename = "license")]
    pub _license: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    #[default]
    Lib,
    Bin,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Dependency {
    pub git: Option<String>,
    pub tag: Option<String>,
    pub rev: Option<String>,
    pub path: Option<String>,
}

/// What the root package accepts. A dependency's own policy is never used.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case", default)]
pub struct Policy {
    /// Logic axioms, which also become `AXIOMS` in `snekpm.bzl`.
    pub allow_axioms: Vec<String>,
    /// Packages that may call foreign code or assume its contracts.
    pub allow_foreign: Vec<String>,
    /// Packages that may build with `proved = False`.
    pub allow_unproved: Vec<String>,
    /// Packages whose build files may hold things that the audit can't read.
    pub allow_unknown: Vec<String>,
}

impl Manifest {
    pub fn load(dir: &Path) -> Result<Self> {
        let path = dir.join(FILE);
        let text = fs::read_to_string(&path).with_context(|| format!("cannot read {}", path.display()))?;
        Self::parse(&text).with_context(|| format!("in {}", path.display()))
    }

    pub fn parse(text: &str) -> Result<Self> {
        let manifest: Self = toml::from_str(text)?;
        check_name(&manifest.package.name)?;
        for (name, dependency) in &manifest.dependencies {
            check_name(name)?;
            ensure!(*name != manifest.package.name, "`{name}` depends on itself");
            dependency.check().with_context(|| format!("dependency `{name}`"))?;
        }
        for axiom in &manifest.audit.allow_axioms {
            let valid = |c: char| c.is_alphanumeric() || "._'".contains(c);
            ensure!(
                axiom.contains('.') && axiom.chars().all(valid),
                "`{axiom}` in allow-axioms isn't a logic axiom such as `Prim.Axiom.lem`"
            );
        }
        Ok(manifest)
    }
}

impl Dependency {
    fn check(&self) -> Result<()> {
        match (&self.git, &self.tag, &self.rev, &self.path) {
            (Some(url), Some(tag), None, None) => {
                check_url(url)?;
                check_tag(tag)
            }
            (Some(url), None, Some(rev), None) => {
                check_url(url)?;
                check_rev(rev)
            }
            (None, None, None, Some(path)) => {
                ensure!(!path.is_empty() && !path.chars().any(char::is_control), "bad path");
                Ok(())
            }
            _ => bail!("needs `git` with one of `tag` or `rev`, or else only `path`"),
        }
    }
}

/// Names become Rattle crates, Bazel modules, labels and folders, so this is what all four accept.
pub fn check_name(name: &str) -> Result<()> {
    let shape = name.len() <= 64
        && name.starts_with(|c: char| c.is_ascii_lowercase())
        && !name.ends_with('_')
        && name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
    ensure!(shape, "`{}` isn't a package name: use a-z, 0-9 and _, such as `fixed_point`", name.escape_debug());
    ensure!(!RESERVED.contains(&name), "`{name}` is one of Rattle's own names");
    Ok(())
}

/// Git runs a program for some URLs, such as `ext::`, so only plain transports are accepted.
fn check_url(url: &str) -> Result<()> {
    let known = ["https://", "ssh://", "file://"].iter().any(|it| url.starts_with(it)) || url.starts_with("git@");
    ensure!(known, "git URLs start with https://, ssh://, file:// or git@");
    ensure!(!url.chars().any(|c| c.is_control() || c.is_whitespace()), "the git URL has a space or control character");
    Ok(())
}

fn check_tag(tag: &str) -> Result<()> {
    let valid = |c: char| c.is_ascii_alphanumeric() || "._/+-".contains(c);
    ensure!(
        !tag.is_empty() && !tag.starts_with('-') && !tag.contains("..") && tag.chars().all(valid),
        "`{}` isn't a tag",
        tag.escape_debug()
    );
    Ok(())
}

pub fn check_rev(rev: &str) -> Result<()> {
    let hex = rev.len() == 40 && rev.chars().all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c));
    ensure!(hex, "`rev` is a full commit: 40 lowercase hex digits");
    Ok(())
}

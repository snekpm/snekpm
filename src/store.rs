//! Resolves dependencies into `.snekpm/store`, and keeps `snekpm.lock`.

use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::git::{self, Want};
use crate::manifest::{self, Dependency, Kind, Manifest};

pub const LOCK: &str = "snekpm.lock";
const STORE: &str = ".snekpm/store";

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Lock {
    version: u32,
    #[serde(default, rename = "package")]
    pub packages: Vec<Locked>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Locked {
    pub name: String,
    pub version: String,
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rev: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hash: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Resolved {
    pub locked: Locked,
    pub manifest: Manifest,
    pub dir: PathBuf,
    /// From the root package's folder, for Bazel.
    pub relative: String,
}

impl Lock {
    pub fn load(root: &Path) -> Result<Option<Self>> {
        let text = match fs::read_to_string(root.join(LOCK)) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error).context("cannot read snekpm.lock"),
        };
        let lock: Self = toml::from_str(&text).context("in snekpm.lock")?;
        ensure!(lock.version == 1, "snekpm.lock has version {}, which this snekpm doesn't know", lock.version);
        for it in &lock.packages {
            manifest::check_name(&it.name).context("in snekpm.lock")?;
            if let Some(rev) = &it.rev {
                manifest::check_rev(rev).context("in snekpm.lock")?;
            }
        }
        Ok(Some(lock))
    }

    pub fn of(packages: &[Resolved]) -> Self {
        Self { version: 1, packages: packages.iter().map(|it| it.locked.clone()).collect() }
    }

    pub fn render(&self) -> Result<String> {
        Ok(format!("# Written by snekpm. Commit it, and don't edit it.\n{}", toml::to_string(self)?))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Fetches what is missing.
    Fetch,
    /// Fails if anything that the lock names is missing or changed.
    Offline,
}

/// Where a package came from, which limits what it may name.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Origin {
    Local,
    File,
    Remote,
}

/// The store's folder. A cloned project could have a symlink there, and snekpm deletes things in it.
fn store(root: &Path) -> Result<PathBuf> {
    let store = root.join(STORE);
    for path in [root.join(".snekpm"), store.clone()] {
        if let Ok(it) = fs::symlink_metadata(&path) {
            ensure!(it.is_dir(), "{} isn't a plain folder, so delete it first", path.display());
        }
    }
    Ok(store)
}

/// Finds every package that the root needs, in order of name. There is one version of each.
pub fn resolve(root: &Path, manifest: &Manifest, lock: &Lock, mode: Mode) -> Result<Vec<Resolved>> {
    let root = root.canonicalize()?;
    let mut found: BTreeMap<String, (Resolved, String)> = BTreeMap::new();
    let mut queue = VecDeque::from([(manifest.clone(), root.clone(), Origin::Local)]);
    while let Some((parent, parent_dir, origin)) = queue.pop_front() {
        for (name, dependency) in &parent.dependencies {
            let wanted_by = &parent.package.name;
            ensure!(*name != manifest.package.name, "`{wanted_by}` depends on the root package, `{name}`");
            ensure!(
                origin == Origin::Local || dependency.path.is_none(),
                "`{wanted_by}` comes from Git, so its dependency `{name}` can't be a path"
            );
            let is_file = dependency.git.as_ref().is_some_and(|it| it.starts_with("file://"));
            ensure!(
                origin != Origin::Remote || !is_file,
                "`{wanted_by}` comes from the network, so its dependency `{name}` can't be on this machine"
            );
            let source = source(&root, &parent_dir, dependency)?;
            if let Some((other, first)) = found.get(name) {
                ensure!(
                    other.locked.source == source,
                    "`{first}` and `{wanted_by}` need different versions of `{name}`:\n  {}\n  {source}",
                    other.locked.source
                );
                continue;
            }
            let pinned = lock.packages.iter().find(|it| it.name == *name && it.source == source);
            let package = load(&root, &parent_dir, name, dependency, source, pinned, mode)
                .with_context(|| format!("`{name}`, which `{wanted_by}` needs"))?;
            let next = match dependency {
                Dependency { path: Some(_), .. } => Origin::Local,
                _ if is_file => Origin::File,
                _ => Origin::Remote,
            };
            queue.push_back((package.manifest.clone(), package.dir.clone(), next));
            found.insert(name.clone(), (package, wanted_by.clone()));
        }
    }
    Ok(found.into_values().map(|(package, _)| package).collect())
}

fn source(root: &Path, parent_dir: &Path, dependency: &Dependency) -> Result<String> {
    Ok(match dependency {
        Dependency { git: Some(url), tag: Some(tag), .. } => format!("git+{url}?tag={tag}"),
        Dependency { git: Some(url), rev: Some(rev), .. } => format!("git+{url}?rev={rev}"),
        Dependency { path: Some(path), .. } => {
            let dir = parent_dir.join(path);
            let dir = dir.canonicalize().with_context(|| format!("no folder {}", dir.display()))?;
            format!("path+{}", relative(root, &dir)?)
        }
        _ => bail!("a dependency with no source"),
    })
}

fn load(
    root: &Path,
    parent_dir: &Path,
    name: &str,
    dependency: &Dependency,
    source: String,
    pinned: Option<&Locked>,
    mode: Mode,
) -> Result<Resolved> {
    let (dir, rev, hash) = if let Some(path) = &dependency.path {
        (parent_dir.join(path).canonicalize()?, None, None)
    } else {
        let (dir, rev, hash) = load_git(root, name, dependency, pinned, mode)?;
        (dir, Some(rev), Some(hash))
    };
    let manifest = Manifest::load(&dir)?;
    ensure!(manifest.package.name == name, "its {} says that it is `{}`", manifest::FILE, manifest.package.name);
    ensure!(manifest.package.kind == Kind::Lib, "it is a program, and only libraries can be dependencies");
    let locked = Locked { name: name.to_owned(), version: manifest.package.version.to_string(), source, rev, hash };
    Ok(Resolved { locked, manifest, relative: relative(root, &dir)?, dir })
}

fn load_git(
    root: &Path,
    name: &str,
    dependency: &Dependency,
    pinned: Option<&Locked>,
    mode: Mode,
) -> Result<(PathBuf, String, String)> {
    let store = store(root)?;
    let folder = |rev: &str| store.join(format!("{name}-{}", &rev[..12]));
    let pinned = match pinned {
        Some(Locked { rev: Some(rev), hash: Some(hash), .. }) => Some((rev, hash)),
        _ => None,
    };
    if let (Some((locked, _)), Some(rev)) = (pinned, &dependency.rev) {
        ensure!(locked == rev, "snekpm.lock has commit {locked}, but {rev} is wanted");
    }
    if let Some((rev, hash)) = pinned {
        let dir = folder(rev);
        let is_dir = fs::symlink_metadata(&dir).is_ok_and(|it| it.is_dir());
        if is_dir && hash_tree(&dir).is_ok_and(|it| it == *hash) {
            return Ok((dir, rev.clone(), hash.clone()));
        }
        ensure!(mode == Mode::Fetch, "its files are missing or were changed, so run `snekpm install`");
    }
    ensure!(mode == Mode::Fetch, "it isn't in snekpm.lock, so run `snekpm install`");

    let url = dependency.git.as_deref().context("no URL")?;
    let tag = dependency.tag.as_deref();
    let want = match (pinned, tag, dependency.rev.as_deref()) {
        (Some((rev, _)), ..) => Want::Locked { rev, tag },
        (None, Some(tag), _) => Want::Tag(tag),
        (None, None, Some(rev)) => Want::Rev(rev),
        (None, None, None) => bail!("no tag or commit"),
    };
    fs::create_dir_all(&store)?;
    let staged = tempfile::tempdir_in(&store)?;
    let rev = git::export(url, &want, staged.path())?;
    let hash = hash_tree(staged.path())?;
    if let Some((_, expected)) = pinned {
        ensure!(hash == *expected, "its files have the hash {hash}, but snekpm.lock has {expected}");
    }
    let dir = folder(&rev);
    if dir.exists() {
        fs::remove_dir_all(&dir)?;
    }
    fs::rename(staged.keep(), &dir)?;
    Ok((dir, rev, hash))
}

/// Deletes what no locked package uses.
pub fn prune(root: &Path, packages: &[Resolved]) -> Result<()> {
    let store = store(&root.canonicalize()?)?;
    if !store.is_dir() {
        return Ok(());
    }
    for entry in fs::read_dir(&store)? {
        let entry = entry?;
        let path = entry.path();
        let is_ours = entry.file_type()?.is_dir() && entry.file_name().to_str().is_some_and(is_folder_name);
        if is_ours && !packages.iter().any(|it| it.dir == path) {
            fs::remove_dir_all(&path)?;
        }
    }
    Ok(())
}

/// Whether it is like `name-0123456789ab`.
fn is_folder_name(name: &str) -> bool {
    name.rsplit_once('-').is_some_and(|(name, rev)| {
        manifest::check_name(name).is_ok() && rev.len() == 12 && rev.bytes().all(|it| it.is_ascii_hexdigit())
    })
}

/// Every file below a folder, in order. It refuses symlinks, which could lead out of the package.
pub fn files(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    let mut folders = vec![dir.to_owned()];
    while let Some(folder) = folders.pop() {
        for entry in fs::read_dir(&folder)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_dir() {
                folders.push(entry.path());
            } else {
                ensure!(kind.is_file(), "{} isn't a plain file", entry.path().display());
                found.push(entry.path());
            }
        }
    }
    found.sort();
    Ok(found)
}

pub fn hash_tree(dir: &Path) -> Result<String> {
    let mut hash = Sha256::new();
    for file in files(dir)? {
        let path = file.strip_prefix(dir)?.to_str().context("a file's name isn't UTF-8")?;
        let bytes = fs::read(&file)?;
        #[cfg(unix)]
        let executable = std::os::unix::fs::PermissionsExt::mode(&fs::metadata(&file)?.permissions()) & 0o111 != 0;
        #[cfg(not(unix))]
        let executable = false;
        hash.update((path.len() as u64).to_le_bytes());
        hash.update(path);
        hash.update([u8::from(executable)]);
        hash.update((bytes.len() as u64).to_le_bytes());
        hash.update(&bytes);
    }
    Ok(format!("sha256:{:x}", hash.finalize()))
}

fn relative(from: &Path, to: &Path) -> Result<String> {
    let (from, to): (Vec<Component>, Vec<Component>) = (from.components().collect(), to.components().collect());
    let shared = from.iter().zip(&to).take_while(|(a, b)| a == b).count();
    let mut path = PathBuf::new();
    path.extend(from[shared..].iter().map(|_| ".."));
    path.extend(&to[shared..]);
    let path = path.to_str().context("a folder's name isn't UTF-8")?;
    ensure!(!path.is_empty(), "a package can't be in the root package's own folder");
    ensure!(!path.contains(['"', '\\']) && !path.chars().any(char::is_control), "unusable path {path:?}");
    Ok(path.to_owned())
}

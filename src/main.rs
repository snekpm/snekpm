//! snekpm, an unofficial package manager for the Rattle language.

mod audit;
mod bazel;
mod git;
mod manifest;
mod starlark;
mod store;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result, bail, ensure};
use clap::{Args, Parser, Subcommand};

use audit::{Report, Status, Subject};
use manifest::{Kind, Manifest};
use store::{Lock, Mode, Resolved};

/// A package manager for Rattle that shows what each package asks you to trust.
#[derive(Parser)]
#[command(version)]
struct Cli {
    /// The package's folder.
    #[arg(short = 'C', long, global = true, default_value = ".")]
    dir: PathBuf,
    #[command(subcommand)]
    command: Action,
}

#[derive(Subcommand)]
enum Action {
    /// Make a new package in a new folder.
    New {
        path: PathBuf,
        /// Make a program rather than a library.
        #[arg(long)]
        bin: bool,
    },
    /// Add a dependency, if the audit accepts it.
    Add(Add),
    /// Remove a dependency.
    Remove { name: String },
    /// Fetch what snekpm.lock names, and write the Bazel files.
    Install {
        /// Fail, rather than change snekpm.lock.
        #[arg(long)]
        frozen: bool,
    },
    /// Fetch every tag again, and lock what it points to now.
    Update,
    /// List what the package and its dependencies ask you to trust. It runs none of their code.
    Audit {
        #[arg(long)]
        json: bool,
    },
    /// Audit, then build and check proofs with Bazel.
    Build(Run),
    /// Audit, then run the tests with Bazel.
    Test(Run),
    /// Audit, then build and run the program with Bazel.
    Run(Run),
}

#[derive(Args)]
struct Add {
    /// A Git URL.
    #[arg(required_unless_present = "path", conflicts_with = "path")]
    git: Option<String>,
    #[arg(long, requires = "git", conflicts_with = "rev")]
    tag: Option<String>,
    /// A full commit id.
    #[arg(long, requires = "git")]
    rev: Option<String>,
    /// A folder, rather than a Git URL.
    #[arg(long)]
    path: Option<String>,
    /// Add it even if the audit doesn't accept it.
    #[arg(long)]
    force: bool,
}

#[derive(Args)]
struct Run {
    /// Go on even if the audit doesn't accept a package. Its build files can run any code.
    #[arg(long)]
    no_audit: bool,
    /// Options for Bazel, or for `run`, the program's arguments.
    #[arg(last = true)]
    extra: Vec<String>,
}

fn main() -> ExitCode {
    match run(Cli::parse()) {
        Ok(code) => code,
        Err(error) => {
            // It can quote a package's files, so it is escaped, apart from our own line breaks.
            let text = format!("error: {error:#}");
            eprintln!("{}", text.lines().map(audit::plain).collect::<Vec<_>>().join("\n"));
            ExitCode::from(2)
        }
    }
}

fn run(cli: Cli) -> Result<ExitCode> {
    let root = &cli.dir;
    match cli.command {
        Action::New { path, bin } => new(&root.join(path), bin)?,
        Action::Add(options) => return add(root, &options),
        Action::Remove { name } => {
            let mut document = edit(root)?;
            let removed =
                document.get_mut("dependencies").and_then(|it| it.as_table_like_mut()).and_then(|it| it.remove(&name));
            ensure!(removed.is_some(), "`{name}` isn't a dependency");
            let text = document.to_string();
            let manifest = Manifest::parse(&text)?;
            let packages = store::resolve(root, &manifest, &Lock::load(root)?.unwrap_or_default(), Mode::Fetch)?;
            save(root, Some(&text), &manifest, &packages)?;
            println!("removed {name}");
        }
        Action::Install { frozen } => {
            let manifest = Manifest::load(root)?;
            let lock = Lock::load(root)?;
            ensure!(!frozen || lock.is_some(), "there is no snekpm.lock");
            let lock = lock.unwrap_or_default();
            let packages = store::resolve(root, &manifest, &lock, Mode::Fetch)?;
            if frozen {
                ensure!(Lock::of(&packages).packages == lock.packages, "snekpm.lock is out of date");
            }
            save(root, None, &manifest, &packages)?;
            println!("installed {} packages", packages.len());
            summarize(&check(root, &manifest, &packages)?);
        }
        Action::Update => {
            let manifest = Manifest::load(root)?;
            let old = Lock::load(root)?.unwrap_or_default();
            let packages = store::resolve(root, &manifest, &Lock::default(), Mode::Fetch)?;
            for it in &packages {
                let before =
                    old.packages.iter().find(|old| old.name == it.locked.name && old.source == it.locked.source);
                if before.is_some_and(|old| old.rev != it.locked.rev) {
                    println!(
                        "warning: the tag of `{}` was moved, to commit {}",
                        it.locked.name,
                        it.locked.rev.as_deref().unwrap_or("?")
                    );
                }
            }
            save(root, None, &manifest, &packages)?;
            println!("locked {} packages", packages.len());
            summarize(&check(root, &manifest, &packages)?);
        }
        Action::Audit { json } => {
            let report = audit_installed(root)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                report.print();
            }
            return Ok(ExitCode::from(u8::from(!report.passed)));
        }
        Action::Build(options) => return bazel(root, "build", options),
        Action::Test(options) => return bazel(root, "test", options),
        Action::Run(options) => return bazel(root, "run", options),
    }
    Ok(ExitCode::SUCCESS)
}

fn new(path: &Path, bin: bool) -> Result<()> {
    let name = path.file_name().and_then(|it| it.to_str()).context("the path needs a name")?;
    manifest::check_name(name)?;
    ensure!(!path.exists(), "{} already exists", path.display());
    let kind = if bin { "bin" } else { "lib" };
    let text = format!(
        "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nkind = \"{kind}\"\n\n[dependencies]\n\n# What you accept from this package and its dependencies. See `snekpm audit`.\n[audit]\nallow-axioms = []\nallow-foreign = []\nallow-unproved = []\nallow-unknown = []\n"
    );
    let manifest = Manifest::parse(&text)?;
    fs::create_dir_all(path.join("src"))?;
    let (file, source) = if bin { ("src/main.rt", "fn main() {}\n") } else { ("src/lib.rt", "") };
    fs::write(path.join(file), source)?;
    fs::write(path.join(".gitignore"), "/.snekpm/\n/bazel-*\n")?;
    fs::write(path.join("BUILD.bazel"), bazel::render_build(&manifest))?;
    save(path, Some(&text), &manifest, &[])?;
    println!("made {}", path.display());
    Ok(())
}

fn edit(root: &Path) -> Result<toml_edit::DocumentMut> {
    let path = root.join(manifest::FILE);
    let text = fs::read_to_string(&path).with_context(|| format!("cannot read {}", path.display()))?;
    Ok(text.parse()?)
}

fn add(root: &Path, options: &Add) -> Result<ExitCode> {
    let mut entry = toml_edit::InlineTable::new();
    let fields = [("git", &options.git), ("tag", &options.tag), ("rev", &options.rev), ("path", &options.path)];
    for (key, value) in fields {
        if let Some(value) = value {
            entry.insert(key, value.as_str().into());
        }
    }
    let name = match (&options.path, &options.git) {
        (Some(path), _) => Manifest::load(&root.join(path))?.package.name,
        (None, Some(url)) => {
            let want = match (&options.tag, &options.rev) {
                (Some(tag), _) => git::Want::Tag(tag),
                (None, Some(rev)) => git::Want::Rev(rev),
                (None, None) => bail!("say which version, with --tag or --rev"),
            };
            // Checks the URL and the tag before Git sees them.
            let probe = format!("[package]\nname = \"probe\"\nversion = \"0.0.0\"\n[dependencies]\nit = {entry}\n");
            Manifest::parse(&probe)?;
            let peek = tempfile::tempdir()?;
            git::export(url, &want, peek.path())?;
            Manifest::load(peek.path()).context("it isn't a snekpm package")?.package.name
        }
        (None, None) => bail!("give a Git URL or --path"),
    };

    let mut document = edit(root)?;
    let dependencies = document.entry("dependencies").or_insert(toml_edit::table());
    dependencies.as_table_like_mut().context("`dependencies` isn't a table")?.insert(&name, toml_edit::value(entry));
    let text = document.to_string();
    let manifest = Manifest::parse(&text)?;
    let packages = store::resolve(root, &manifest, &Lock::load(root)?.unwrap_or_default(), Mode::Fetch)?;

    // Your own package's build file may not list a new axiom yet, so this looks only at the others.
    let subjects: Vec<_> = packages.iter().map(subject).collect();
    let report = audit::audit(&subjects, &manifest.audit)?;
    if !report.passed && !options.force {
        report.print();
        println!("\n`{name}` was not added. Change [audit] in snekpm.toml first, or use --force.");
        return Ok(ExitCode::from(1));
    }
    save(root, Some(&text), &manifest, &packages)?;
    println!("added {name}");
    summarize(&report);
    Ok(ExitCode::SUCCESS)
}

/// Writes everything that follows from the manifest.
fn save(root: &Path, text: Option<&str>, manifest: &Manifest, packages: &[Resolved]) -> Result<()> {
    bazel::check_ours(root)?;
    if let Some(text) = text {
        bazel::write_file(&root.join(manifest::FILE), text)?;
    }
    bazel::write_file(&root.join(store::LOCK), &Lock::of(packages).render()?)?;
    bazel::write(root, manifest, packages)?;
    store::prune(root, packages)
}

fn subject(package: &Resolved) -> Subject<'_> {
    Subject { dir: &package.dir, manifest: &package.manifest, is_local: package.locked.rev.is_none() }
}

fn check(root: &Path, manifest: &Manifest, packages: &[Resolved]) -> Result<Report> {
    let mut subjects = vec![Subject { dir: root, manifest, is_local: true }];
    subjects.extend(packages.iter().map(subject));
    audit::audit(&subjects, &manifest.audit)
}

fn summarize(report: &Report) {
    let mut counts: BTreeMap<_, usize> = BTreeMap::new();
    for it in report.findings.iter().filter(|it| it.status == Status::Denied) {
        *counts.entry(it.category).or_default() += 1;
    }
    if counts.is_empty() {
        println!("audit: nothing outside your policy (build files only, no proofs checked)");
    } else {
        let counts: Vec<_> =
            counts.iter().map(|(it, count)| format!("{count} {}", format!("{it:?}").to_lowercase())).collect();
        println!("audit: not allowed: {}. Run `snekpm audit` for details.", counts.join(", "));
    }
}

/// Audits exactly the files that snekpm.lock names, so it fails if they aren't what is installed.
fn audit_installed(root: &Path) -> Result<Report> {
    let manifest = Manifest::load(root)?;
    let lock = Lock::load(root)?.context("there is no snekpm.lock, so run `snekpm install`")?;
    let packages = store::resolve(root, &manifest, &lock, Mode::Offline)?;
    ensure!(Lock::of(&packages).packages == lock.packages, "snekpm.lock is out of date, so run `snekpm install`");
    let current = |name: &str, text: String| fs::read_to_string(root.join(name)).is_ok_and(|it| it == text);
    ensure!(
        current(bazel::MODULE, bazel::render_module(&manifest, &packages))
            && current(bazel::DEFS, bazel::render_defs(&manifest)),
        "the Bazel files are out of date, so run `snekpm install`"
    );
    check(root, &manifest, &packages)
}

fn bazel(root: &Path, verb: &str, options: Run) -> Result<ExitCode> {
    let manifest = Manifest::load(root)?;
    ensure!(verb != "run" || manifest.package.kind == Kind::Bin, "this package is a library");
    let report = audit_installed(root)?;
    if !report.passed && !options.no_audit {
        report.print();
        println!("\nNothing was built, since build files can run any code.");
        return Ok(ExitCode::from(1));
    }

    let status =
        bazel::command(root, verb, &manifest.package.name, &options.extra)?.status().context("cannot run bazel")?;
    Ok(ExitCode::from(status.code().and_then(|it| u8::try_from(it).ok()).unwrap_or(2)))
}

//! Reports what a package asks you to trust, from its build files.
//!
//! It runs nothing and checks no proofs. It says what the build files declare, and reports anything
//! that it can't read as unknown.

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use anyhow::Result;
use serde::Serialize;

use crate::bazel;
use crate::manifest::{self, Manifest, Policy};
use crate::starlark::{self, Argument, Expr, Statement};
use crate::store;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Category {
    /// Its proofs aren't checked at all.
    Unproved,
    /// It calls foreign code, or assumes a foreign function's contract.
    Foreign,
    /// Its proofs may assume this.
    Axiom,
    /// The audit can't tell.
    Unknown,
    /// Worth knowing, but Rattle refuses a verified program that relies on it.
    Note,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Denied,
    Allowed,
    Info,
}

#[derive(Debug, Clone, Serialize)]
pub struct Finding {
    pub category: Category,
    pub status: Status,
    pub package: String,
    pub version: String,
    pub file: String,
    pub line: usize,
    pub detail: String,
    /// The axiom's name, for the policy.
    #[serde(skip)]
    axiom: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct Report {
    /// Always `source`, since no proof was checked.
    pub evidence: &'static str,
    pub passed: bool,
    pub packages: usize,
    pub findings: Vec<Finding>,
}

pub struct Subject<'a> {
    pub dir: &'a Path,
    pub manifest: &'a Manifest,
    /// Whether it is a working folder, which also has Git's and Bazel's files.
    pub is_local: bool,
}

pub fn audit(subjects: &[Subject], policy: &Policy) -> Result<Report> {
    let mut findings = Vec::new();
    for subject in subjects {
        let mut found = Scan::new(subject).run()?;
        found.sort_by(|a, b| (a.category, &a.file, a.line, &a.detail).cmp(&(b.category, &b.file, b.line, &b.detail)));
        findings.extend(found);
    }
    for it in &mut findings {
        let allowed = match it.category {
            Category::Unproved => policy.allow_unproved.contains(&it.package),
            Category::Foreign => policy.allow_foreign.contains(&it.package),
            Category::Unknown => policy.allow_unknown.contains(&it.package),
            Category::Axiom => it.axiom.as_ref().is_some_and(|axiom| policy.allow_axioms.contains(axiom)),
            Category::Note => {
                it.status = Status::Info;
                continue;
            }
        };
        it.status = if allowed { Status::Allowed } else { Status::Denied };
    }
    let passed = findings.iter().all(|it| it.status != Status::Denied);
    Ok(Report { evidence: "source", passed, packages: subjects.len(), findings })
}

const RULES: &str = "@rattle//bazel:rules.bzl";
/// The macros that the audit understands, and where they are from.
const MACROS: [(&str, &str); 5] = [
    (RULES, "rattle_library"),
    (RULES, "rattle_binary"),
    (RULES, "rattle_test"),
    ("@rattle//bazel:antt.bzl", "antt_library"),
    ("@rattle//bazel:proofs.bzl", "rattle_logic"),
];

/// Arguments that don't change what you trust. Any that is in no list here is reported.
const HARMLESS: [&str; 32] = [
    "args",
    "const_eval",
    "crate",
    "crate_edition",
    "crate_env",
    "crate_features",
    "debug_assertions",
    "fallback",
    "flaky",
    "foreign_stack",
    "fuel",
    "large",
    "name",
    "needs_type_depth",
    "o3",
    "processor",
    "profile",
    "proof_megabytes",
    "size",
    "sliced",
    "stack_size",
    "table_space",
    "tags",
    "testonly",
    "threads",
    "timeout",
    "uses_core",
    "visibility",
    "whole_program",
    "baseline",
    "libraries",
    "folder",
];

/// Bazel's own functions that neither build nor run anything, and their arguments. An empty name is a
/// positional one.
const INERT: [(&str, &[&str]); 5] = [
    ("package", &["default_visibility", "default_testonly"]),
    ("filegroup", &["name", "srcs", "data", "visibility", "testonly"]),
    ("exports_files", &["", "srcs", "visibility"]),
    ("licenses", &["", "license_types"]),
    ("test_suite", &["name", "tests", "visibility"]),
];

/// Files that Bazel reads by name. On some file systems it also finds them with other capitals.
const SPECIAL: [&str; 5] = ["BUILD", "BUILD.bazel", bazel::MODULE, "REPO.bazel", bazel::DEFS];

/// The most strings and file bytes that one build file can make the audit handle.
const MAX_STRINGS: usize = 100_000;
const MAX_TEXT: usize = 1_000;
const MAX_BYTES: usize = 1 << 20;

/// Arguments that replace the files a crate is made of.
const FILES: [&str; 4] = ["root", "srcs", "specs", "proofs"];

#[derive(Clone)]
enum Value {
    List(Vec<String>),
    Text(String),
    Bool(bool),
    None,
    Number,
    Dict(Vec<(String, Value)>),
}

impl Value {
    fn strings(&self) -> Vec<&str> {
        match self {
            Self::List(items) => items.iter().map(String::as_str).collect(),
            Self::Text(text) => vec![text],
            Self::Bool(_) | Self::None | Self::Number => Vec::new(),
            Self::Dict(items) => {
                items.iter().flat_map(|(key, value)| [vec![key.as_str()], value.strings()].concat()).collect()
            }
        }
    }
}

struct Scan<'a> {
    subject: &'a Subject<'a>,
    file: String,
    values: BTreeMap<String, Value>,
    macros: BTreeMap<String, &'static str>,
    /// The folders that have a build file, which are all read.
    folders: BTreeSet<String>,
    strings_left: Cell<usize>,
    findings: Vec<Finding>,
}

impl<'a> Scan<'a> {
    fn new(subject: &'a Subject) -> Self {
        Self {
            subject,
            file: String::new(),
            values: BTreeMap::new(),
            macros: BTreeMap::new(),
            folders: BTreeSet::new(),
            strings_left: Cell::new(0),
            findings: Vec::new(),
        }
    }

    fn run(mut self) -> Result<Vec<Finding>> {
        let mut crates = BTreeSet::new();
        let mut has_module = false;
        let files = self.files()?;
        for path in &files {
            let (folder, name) = path.rsplit_once('/').unwrap_or(("", path));
            if matches!(name, "BUILD" | "BUILD.bazel") {
                self.folders.insert(folder.to_owned());
            }
        }
        for path in files {
            let name = path.rsplit('/').next().unwrap_or(&path).to_owned();
            self.file = path;
            self.special(&name)?;
            if !matches!(name.as_str(), "BUILD" | "BUILD.bazel") && self.file != bazel::MODULE {
                continue;
            }
            self.strings_left.set(MAX_STRINGS);
            self.values.clear();
            self.macros.clear();
            let bytes = fs::read(self.subject.dir.join(&self.file))?;
            let parsed = match std::str::from_utf8(&bytes) {
                Ok(_) if bytes.len() > MAX_BYTES => Err("it is too large".to_owned()),
                Ok(text) => starlark::parse(text).map_err(|error| error.to_string()),
                Err(_) => Err("it isn't UTF-8".to_owned()),
            };
            let statements = match parsed {
                Ok(statements) => statements,
                Err(error) => {
                    self.unknown(1, format!("can't read this file: {error}"));
                    continue;
                }
            };
            if self.file == bazel::MODULE {
                has_module = true;
                self.module(&statements);
            } else {
                let in_root = !self.file.contains('/');
                let found = self.build(&statements);
                crates.extend(found.into_iter().filter(|_| in_root));
            }
        }
        let name = &self.subject.manifest.package.name;
        if !crates.contains(name) {
            self.file = "BUILD.bazel".to_owned();
            self.unknown(1, format!("no rattle_library or rattle_binary here is named `{name}`"));
        }
        let ignored = fs::read_to_string(self.subject.dir.join(".bazelignore")).unwrap_or_default();
        if self.subject.is_local && !bazel::ignores_store(&ignored) {
            self.file = ".bazelignore".to_owned();
            self.unknown(1, "this has to list .rtpm, so run `rtpm install` in the package".to_owned());
        }
        if !has_module {
            self.file = bazel::MODULE.to_owned();
            self.unknown(1, "this file is missing, so run `rtpm install` in the package".to_owned());
        }
        Ok(self.findings)
    }

    /// Reports files that change what Bazel does without being a build file.
    fn special(&mut self, name: &str) -> Result<()> {
        if let Some(real) = SPECIAL.iter().find(|it| it.eq_ignore_ascii_case(name) && **it != name) {
            let detail = format!("some file systems would read this as {real}");
            if *real != "BUILD" {
                self.unknown(1, detail);
            } else if self.subject.is_local {
                // Scripts are often called `build`. In a dependency, no label can reach one, since its folder
                // isn't known. Here `//...` would, but only if capitals don't matter and no BUILD.bazel wins.
                let folder = self.subject.dir.join(&self.file).with_file_name("");
                if folder.join("BUILD").exists() && !folder.join("BUILD.bazel").exists() {
                    self.unknown(1, format!("{detail}, and this is one, so rename it"));
                }
            }
        }
        let path = self.file.to_ascii_lowercase();
        match path.as_str() {
            "tools/build_rules/prelude_bazel" => {
                self.unknown(1, "Bazel adds this file to every build file".into());
            }
            "repo.bazel" => self.unknown(1, "this file changes how Bazel treats the package".into()),
            "tools/bazel" | ".bazeliskrc" if self.subject.is_local => {
                self.unknown(1, "this file can replace Bazel itself".into());
            }
            ".bazelignore" if self.subject.is_local => {
                let text = fs::read_to_string(self.subject.dir.join(&self.file)).unwrap_or_default();
                if text.split('\n').any(|it| !matches!(it, "" | ".rtpm")) {
                    self.unknown(1, "this hides folders from the build, so their proofs aren't checked".into());
                }
            }
            ".bazelversion" if self.subject.is_local => {
                let text = fs::read_to_string(self.subject.dir.join(&self.file)).unwrap_or_default();
                if text.trim() != bazel::BAZEL_VERSION {
                    self.unknown(1, format!("this asks for a Bazel other than {}", bazel::BAZEL_VERSION));
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn files(&mut self) -> Result<Vec<String>> {
        let dir = self.subject.dir;
        if !self.subject.is_local {
            let files = store::files(dir)?;
            return Ok(files.iter().filter_map(|it| Some(it.strip_prefix(dir).ok()?.to_str()?.to_owned())).collect());
        }
        let mut found = Vec::new();
        let mut folders = vec![String::new()];
        while let Some(folder) = folders.pop() {
            for entry in fs::read_dir(dir.join(&folder))? {
                let entry = entry?;
                let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                    self.file = folder.clone();
                    self.unknown(1, "a name here isn't UTF-8".into());
                    continue;
                };
                let path = if folder.is_empty() { name } else { format!("{folder}/{name}") };
                let kind = entry.file_type()?;
                if kind.is_dir() && path != ".git" && path != ".rtpm" {
                    folders.push(path);
                } else if kind.is_file() {
                    found.push(path);
                } else if kind.is_symlink() && !self.is_bazels_link(&path) {
                    self.file = path;
                    self.unknown(
                        1,
                        "a symlink, which the audit doesn't follow. If an old Bazel run left it, delete it".into(),
                    );
                }
            }
        }
        found.sort();
        Ok(found)
    }

    /// Whether it is a link that Bazel makes to its output. One that a project brought along could lead
    /// to build files, so the name isn't enough.
    fn is_bazels_link(&self, path: &str) -> bool {
        let Ok(root) = self.subject.dir.canonicalize() else { return false };
        let workspace = root.file_name().and_then(|it| it.to_str()).unwrap_or_default();
        let is_named =
            path.strip_prefix("bazel-").is_some_and(|it| ["bin", "out", "testlogs", workspace].contains(&it));
        let Ok(target) = fs::read_link(root.join(path)) else { return false };
        let is_inside = target.canonicalize().is_ok_and(|it| it.starts_with(&root));
        is_named && target.is_absolute() && target.components().any(|it| it.as_os_str() == "execroot") && !is_inside
    }

    fn add(&mut self, category: Category, line: usize, detail: String) {
        self.findings.push(Finding {
            category,
            status: Status::Info,
            package: self.subject.manifest.package.name.clone(),
            version: self.subject.manifest.package.version.to_string(),
            file: self.file.clone(),
            line,
            detail,
            axiom: None,
        });
    }

    fn unknown(&mut self, line: usize, detail: String) {
        self.add(Category::Unknown, line, detail);
    }

    /// A module can run code as soon as Bazel loads it, so only plain declarations are known.
    fn module(&mut self, statements: &[Statement]) {
        for statement in statements {
            let (line, function, arguments) = match statement {
                Statement::Docstring => continue,
                Statement::Call { line, function, arguments } => (*line, function.as_str(), arguments),
                Statement::Assign { line, .. } | Statement::Opaque { line } => {
                    self.unknown(
                        *line,
                        "this module does more than list dependencies, so loading it may run code".into(),
                    );
                    continue;
                }
            };
            let known: &[&str] = match function {
                "module" => &["name", "version"],
                "bazel_dep" => &["name"],
                // Bazel uses only the root's, and rtpm writes that one.
                "local_path_override" => &["module_name", "path"],
                _ => {
                    self.unknown(line, format!("`{function}` in a module may run code as soon as Bazel loads it"));
                    continue;
                }
            };
            for it in arguments {
                let is_known = it.name.as_deref().is_some_and(|name| known.contains(&name));
                if !is_known || !matches!(it.value, Expr::Text(_)) {
                    self.unknown(it.line, format!("`{function}` has an argument that the audit can't read"));
                }
            }
            let name = arguments.iter().find_map(|it| match (&it.name, &it.value) {
                (Some(key), Expr::Text(text)) if key == "name" => Some(text.as_str()),
                _ => None,
            });
            let manifest = self.subject.manifest;
            let is_dependency =
                |name: &str| name == "rattle" || manifest.dependencies.keys().any(|it| bazel::module_name(it) == name);
            if function == "bazel_dep" && !name.is_some_and(is_dependency) {
                self.unknown(line, format!("a Bazel module that isn't in {}", manifest::FILE));
            }
            if function == "module" && name != Some(bazel::module_name(&manifest.package.name).as_str()) {
                self.unknown(line, "this module doesn't have the package's name".into());
            }
        }
    }

    /// Returns the crates that it declares.
    fn build(&mut self, statements: &[Statement]) -> Vec<String> {
        let mut crates = Vec::new();
        for statement in statements {
            match statement {
                Statement::Docstring => {}
                Statement::Opaque { line } => self.unknown(*line, "code that the audit can't read".into()),
                Statement::Assign { line, name, value } => {
                    // Working a value out can itself declare a target, so one that can't be read is
                    // reported even if nothing uses it. This also covers `filegroup = rattle_library`.
                    self.macros.remove(name);
                    match self.value(value) {
                        Some(value) => {
                            self.values.insert(name.clone(), value);
                        }
                        None => {
                            self.values.remove(name);
                            self.unknown(*line, format!("`{name}` has a value that the audit can't read"));
                        }
                    }
                }
                Statement::Call { line, function, arguments } if function == "load" => self.load(*line, arguments),
                Statement::Call { line, function, arguments } => match self.macros.get(function.as_str()).copied() {
                    Some(rule) => crates.extend(self.rule(*line, rule, arguments)),
                    None if INERT.iter().any(|(name, _)| name == function) => self.inert(function, arguments),
                    None => self.unknown(*line, format!("`{function}` isn't a rule that the audit knows")),
                },
            }
        }
        crates
    }

    fn load(&mut self, line: usize, arguments: &[Argument]) {
        let mut items = Vec::new();
        for it in arguments {
            let Expr::Text(text) = &it.value else {
                return self.unknown(it.line, "a `load` that the audit can't read".into());
            };
            items.push((it.name.clone().unwrap_or_else(|| text.clone()), text.as_str()));
        }
        let Some((_, from)) = items.first().cloned() else { return };
        for (local, name) in &items[1..] {
            self.values.remove(local);
            self.macros.remove(local);
            if let Some((_, rule)) = MACROS.iter().find(|it| **it == (from, *name)) {
                self.macros.insert(local.clone(), rule);
            } else if from == "//:rtpm.bzl" && matches!(*name, "DEPS" | "AXIOMS") {
                let manifest = self.subject.manifest;
                let text = fs::read_to_string(self.subject.dir.join(bazel::DEFS)).unwrap_or_default();
                if text != bazel::render_defs(manifest) {
                    self.unknown(line, format!("{} doesn't match {}", bazel::DEFS, manifest::FILE));
                    continue;
                }
                let value = if *name == "AXIOMS" {
                    manifest.audit.allow_axioms.clone()
                } else {
                    manifest.dependencies.keys().map(|it| bazel::label(it)).collect()
                };
                self.values.insert(local.clone(), Value::List(value));
            } else {
                self.unknown(line, format!("`{name}` from {from} isn't something that the audit knows"));
            }
        }
    }

    fn inert(&mut self, function: &str, arguments: &[Argument]) {
        let known = INERT.iter().find(|(name, _)| *name == function).map_or(&[][..], |(_, known)| known);
        for it in arguments {
            let key = it.name.as_deref().unwrap_or_default();
            if it.value == Expr::Glob && matches!((function, key), ("filegroup", "srcs") | ("exports_files", "")) {
                continue;
            }
            match self.value(&it.value) {
                Some(value) if known.contains(&key) => self.strings(it.line, key, &value),
                _ => self.unknown(it.line, format!("`{function}` has an argument that the audit can't read")),
            }
        }
    }

    /// Checks every string in an argument, whatever the argument is.
    ///
    /// Some of Rattle's rules put names into shell commands without quotes, and pass strings as options.
    fn strings(&mut self, line: usize, key: &str, value: &Value) {
        for text in value.strings() {
            // An axiom's name can have a prime.
            let plain = |c: char| c.is_alphanumeric() || "_./:@+=,*-".contains(c) || (c == '\'' && key == "axioms");
            if text.starts_with('-') || !text.chars().all(plain) {
                self.unknown(
                    line,
                    format!("`{key}` has text that a shell or the compiler could run or misread: {text}"),
                );
            } else if key == "name" && text.contains(['/', ':', '@', '*', '=', ',', '+']) {
                self.unknown(line, format!("{text} isn't a plain target name"));
            } else if key == "tags" && text != "manual" {
                self.unknown(line, format!("the tag {text} can change how Bazel isolates a build"));
            } else if key == "tags" {
                self.add(Category::Note, line, "tagged `manual`, so it is built only if something needs it".into());
            } else if text.starts_with(['@', ':']) || text.starts_with("//") {
                self.label(line, text);
            }
        }
    }

    fn rule(&mut self, line: usize, rule: &'static str, arguments: &[Argument]) -> Option<String> {
        let is_test = rule == "rattle_test";
        let mut name = None;
        for argument in arguments {
            let line = argument.line;
            let Some(key) = argument.name.as_deref() else {
                self.unknown(line, format!("`{rule}` has an argument with no name"));
                continue;
            };
            let value = self.value(&argument.value);
            if let Some(value) = &value {
                self.strings(line, key, value);
            }
            match (key, value) {
                ("name", Some(Value::Text(text))) => name = Some(text),
                ("name", _) => self.unknown(line, "a target's name".into()),
                (_, Some(_)) if HARMLESS.contains(&key) => {}
                // A default, which is the same as leaving it out.
                ("cc_deps" | "rust_deps" | "logic", Some(Value::None)) => {}
                ("cc_deps" | "rust_deps", _) => {
                    self.add(
                        Category::Foreign,
                        line,
                        format!("calls foreign code (`{key}`), so no theorem covers the executable"),
                    );
                }
                ("logic", Some(Value::Text(_))) => {
                    // Its axioms are in the rattle_logic's own rule, if that is in this package.
                    self.add(Category::Note, line, "its proofs import more AnTT libraries".into());
                }
                ("axioms", Some(Value::List(axioms))) => axioms.into_iter().for_each(|it| self.axiom(line, it)),
                ("unproved" | "unproved_tests", Some(Value::List(modules))) => {
                    for module in modules {
                        let what = if key == "unproved" { "module" } else { "test module" };
                        self.add(Category::Note, line, format!("{what} `{module}` is left out of its theorem"));
                    }
                }
                ("proved" | "proves_on_build", Some(Value::Bool(true))) => {}
                ("proved", Some(Value::Bool(false))) if is_test => {
                    self.add(Category::Note, line, "its tests run without proofs".into());
                }
                ("proved", Some(Value::Bool(false))) => {
                    self.add(
                        Category::Unproved,
                        line,
                        "`proved = False` turns off its proofs, so even safe code can corrupt memory".into(),
                    );
                }
                ("proves_on_build", Some(Value::Bool(false))) => {
                    self.add(
                        Category::Note,
                        line,
                        "building it doesn't check its proofs, though a verified program does".into(),
                    );
                }
                ("deps" | "test_deps", Some(Value::List(labels))) => {
                    // The others were checked with the rest of the strings.
                    for it in labels.iter().filter(|it| !it.starts_with(['@', ':', '/'])) {
                        self.unknown(line, format!("{it} isn't a label that the audit can read"));
                    }
                }
                (_, _) if FILES.contains(&key) => {
                    self.unknown(line, format!("`{key}` replaces the files that the crate is made of"));
                }
                _ => self.unknown(line, format!("`{key}` of `{rule}` has a value that the audit can't read")),
            }
        }
        if name.is_none() && !arguments.iter().any(|it| it.name.as_deref() == Some("name")) {
            self.unknown(line, format!("a `{rule}` with no name"));
        }
        name.filter(|_| matches!(rule, "rattle_library" | "rattle_binary"))
    }

    /// Rattle's rules tell the two kinds apart by whether there is a dot, so this does too.
    fn axiom(&mut self, line: usize, axiom: String) {
        if !axiom.contains('.') {
            return self.add(Category::Foreign, line, format!("assumes the contract of foreign `{axiom}`"));
        }
        let detail = match axiom.as_str() {
            "Prim.Axiom.lem" => "Prim.Axiom.lem (excluded middle)".to_owned(),
            "Prim.Axiom.ac" => "Prim.Axiom.ac (choice)".to_owned(),
            _ => format!("{axiom} (custom: if it is false, it can prove anything)"),
        };
        self.add(Category::Axiom, line, detail);
        self.findings.last_mut().expect("it was just added").axiom = Some(axiom);
    }

    fn label(&mut self, line: usize, label: &str) {
        let manifest = self.subject.manifest;
        let is_word = |it: &str| !it.is_empty() && it.chars().all(|c| c.is_ascii_lowercase() || c == '_');
        let known = if let Some(rest) = label.strip_prefix("@rattle//") {
            let library = rest.strip_prefix("library/").map(|it| match it.split_once(':') {
                Some((folder, target)) if folder == target => folder,
                _ => it,
            });
            library.or(rest.strip_prefix("antt:")).is_some_and(is_word)
        } else if label.starts_with('@') {
            manifest.dependencies.keys().any(|it| bazel::label(it) == label)
        } else if let Some(rest) = label.strip_prefix("//") {
            // Every build file in the package is read, but only under its exact name.
            let folder = rest.split(':').next().unwrap_or(rest);
            matches!(label, "//visibility:public" | "//visibility:private") || self.folders.contains(folder)
        } else {
            label.starts_with(':')
        };
        if !known {
            self.unknown(line, format!("{label} isn't in this package or {}", manifest::FILE));
        }
    }

    /// `None` if any part of it can't be read, or it is too large.
    fn value(&self, value: &Expr) -> Option<Value> {
        let value = self.evaluate(value)?;
        let strings = value.strings();
        let left = self.strings_left.get().checked_sub(strings.len() + 1)?;
        self.strings_left.set(left);
        strings.iter().all(|it| it.len() <= MAX_TEXT).then_some(value)
    }

    fn evaluate(&self, value: &Expr) -> Option<Value> {
        Some(match value {
            Expr::Number => Value::Number,
            Expr::Dict(items) => {
                let items = items.iter().map(|(key, value)| match self.value(key)? {
                    Value::Text(key) => Some((key, self.value(value)?)),
                    _ => None,
                });
                Value::Dict(items.collect::<Option<_>>()?)
            }
            Expr::Text(text) => Value::Text(text.clone()),
            Expr::Bool(it) => Value::Bool(*it),
            Expr::None => Value::None,
            Expr::Name(name) => self.values.get(name)?.clone(),
            Expr::List(items) => {
                let items = items.iter().map(|it| match self.value(it)? {
                    Value::Text(text) => Some(text),
                    _ => None,
                });
                Value::List(items.collect::<Option<_>>()?)
            }
            Expr::Sum(left, right) => match (self.value(left)?, self.value(right)?) {
                (Value::List(a), Value::List(b)) => Value::List([a, b].concat()),
                (Value::Text(a), Value::Text(b)) => Value::Text(a + &b),
                _ => return None,
            },
            Expr::Glob | Expr::Opaque => return None,
        })
    }
}

/// Build files can hold anything, so nothing from them reaches the terminal unescaped.
pub fn plain(text: &str) -> String {
    text.chars().flat_map(|c| if c == '"' || c == '\'' { vec![c] } else { c.escape_debug().collect() }).collect()
}

impl Report {
    pub fn print(&self) {
        for (title, status) in
            [("NOT ALLOWED", Status::Denied), ("Allowed by your policy", Status::Allowed), ("Notes", Status::Info)]
        {
            let found: Vec<_> = self.findings.iter().filter(|it| it.status == status).collect();
            if found.is_empty() {
                continue;
            }
            println!("{title}");
            for it in found {
                let category = format!("{:?}", it.category).to_lowercase();
                println!("  {category:<9} {} {}  {}:{}", it.package, it.version, plain(&it.file), it.line);
                println!("            {}", plain(&it.detail));
            }
            println!();
        }
        let denied = self.findings.iter().filter(|it| it.status == Status::Denied).count();
        let packages = if self.packages == 1 { "1 package".to_owned() } else { format!("{} packages", self.packages) };
        if denied == 0 {
            println!("{packages} audited: the build files declare nothing outside your policy.");
        } else {
            println!("{packages} audited: {denied} not allowed. To accept one, add it to [audit] in rtpm.toml.");
        }
        println!("This read build files only. It checked no proofs, and Rattle's own toolchain is trusted.");
    }
}

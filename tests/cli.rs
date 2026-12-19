//! Runs the real executable on Git repositories in a temporary folder. It needs git, and no network.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

struct World {
    folder: tempfile::TempDir,
}

const LIBRARY: &str =
    "load(\"@rattle//bazel:rules.bzl\", \"rattle_library\")\nload(\"//:snekpm.bzl\", \"AXIOMS\", \"DEPS\")\n";

impl World {
    fn new() -> Self {
        Self { folder: tempfile::tempdir().unwrap() }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.folder.path().join(name)
    }

    fn snekpm(&self, dir: &str, arguments: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_snekpm")).arg("-C").arg(self.path(dir)).args(arguments).output().unwrap()
    }

    fn ok(&self, dir: &str, arguments: &[&str]) -> String {
        let output = self.snekpm(dir, arguments);
        assert!(output.status.success(), "{arguments:?}: {}", all(&output));
        all(&output)
    }

    fn fails(&self, dir: &str, arguments: &[&str], code: i32, message: &str) -> String {
        let output = self.snekpm(dir, arguments);
        assert_eq!(output.status.code(), Some(code), "{arguments:?}: {}", all(&output));
        assert!(all(&output).contains(message), "no {message:?} in: {}", all(&output));
        all(&output)
    }

    fn git(&self, dir: &str, arguments: &[&str]) -> String {
        let output = Command::new("git")
            .current_dir(self.path(dir))
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.com",
                "-c",
                "commit.gpgsign=false",
                "-c",
                "tag.gpgsign=false",
            ])
            .args(arguments)
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", all(&output));
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    fn commit(&self, dir: &str, tag: &str) {
        if !self.path(dir).join(".git").exists() {
            self.git(dir, &["init", "-q"]);
        }
        self.git(dir, &["add", "-A"]);
        self.git(dir, &["commit", "-qm", "x"]);
        self.git(dir, &["tag", "-f", tag]);
    }

    /// A library in its own repository, with this in place of its BUILD.bazel's rule.
    fn library(&self, name: &str, rule: &str) -> String {
        self.ok(".", &["new", name]);
        if !rule.is_empty() {
            fs::write(self.path(name).join("BUILD.bazel"), format!("{LIBRARY}\n{rule}\n")).unwrap();
        }
        self.commit(name, "v1");
        self.url(name)
    }

    fn url(&self, name: &str) -> String {
        format!("file://{}", self.path(name).display())
    }

    fn read(&self, file: &str) -> String {
        fs::read_to_string(self.path(file)).unwrap()
    }

    fn edit(&self, file: &str, from: &str, to: &str) {
        let text = self.read(file);
        assert!(text.contains(from), "no {from:?} in {text}");
        fs::write(self.path(file), text.replace(from, to)).unwrap();
    }

    /// The audit of an app that has only this library, as (category, status, detail).
    fn findings(&self, rule: &str) -> Vec<(String, String, String)> {
        let url = self.library("dep", rule);
        self.ok(".", &["new", "app", "--bin"]);
        self.ok("app", &["add", &url, "--tag", "v1", "--force"]);
        let output = self.snekpm("app", &["audit", "--json"]);
        let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(report["evidence"], "source");
        assert_eq!(report["passed"], output.status.success());
        let text = |it: &serde_json::Value| it.as_str().unwrap().to_owned();
        let findings = report["findings"].as_array().unwrap().iter();
        findings.map(|it| (text(&it["category"]), text(&it["status"]), text(&it["detail"]))).collect()
    }
}

fn all(output: &Output) -> String {
    format!("{}{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr))
}

fn categories(rule: &str) -> Vec<String> {
    World::new().findings(rule).into_iter().map(|it| it.0).collect()
}

fn store(world: &World, name: &str) -> PathBuf {
    let entries = fs::read_dir(world.path("app/.snekpm/store")).unwrap();
    let mut found =
        entries.map(|it| it.unwrap().path()).filter(|it| it.file_name().unwrap().to_str().unwrap().starts_with(name));
    found.next().unwrap()
}

#[test]
fn installs_two_levels_and_overrides_both() {
    let world = World::new();
    let deep = world.library("deep", "");
    world.ok(".", &["new", "middle"]);
    world.ok("middle", &["add", &deep, "--tag", "v1"]);
    world.commit("middle", "v1");
    world.ok(".", &["new", "app", "--bin"]);
    world.ok("app", &["add", &world.url("middle"), "--tag", "v1"]);

    let module = world.read("app/MODULE.bazel");
    assert!(
        module.contains("bazel_dep(name = \"snekpm_middle\")") && !module.contains("bazel_dep(name = \"snekpm_deep\")")
    );
    assert!(module.contains("module_name = \"snekpm_middle\"") && module.contains("module_name = \"snekpm_deep\""));
    assert!(world.read("app/snekpm.bzl").contains("\"@snekpm_middle//:middle\""));
    assert!(world.ok("app", &["audit"]).contains("3 packages audited"));

    // From a clean checkout, the lock alone gives the same files.
    let lock = world.read("app/snekpm.lock");
    fs::remove_dir_all(world.path("app/.snekpm")).unwrap();
    world.fails("app", &["audit"], 2, "run `snekpm install`");
    world.ok("app", &["install", "--frozen"]);
    assert_eq!(world.read("app/snekpm.lock"), lock);

    world.ok("app", &["remove", "middle"]);
    assert!(!world.read("app/MODULE.bazel").contains("middle"));
    assert_eq!(fs::read_dir(world.path("app/.snekpm/store")).unwrap().count(), 0);
}

#[test]
fn a_moved_tag_changes_nothing_until_an_update() {
    let world = World::new();
    let url = world.library("dep", "");
    world.ok(".", &["new", "app"]);
    world.ok("app", &["add", &url, "--tag", "v1"]);
    let lock = world.read("app/snekpm.lock");

    fs::write(world.path("dep/src/lib.rt"), "// changed\n").unwrap();
    world.commit("dep", "v1");
    fs::remove_dir_all(world.path("app/.snekpm")).unwrap();
    world.ok("app", &["install"]);
    assert_eq!(world.read("app/snekpm.lock"), lock);
    assert!(world.ok("app", &["update"]).contains("the tag of `dep` was moved"));
    assert_ne!(world.read("app/snekpm.lock"), lock);
}

#[test]
fn notices_changed_files() {
    let world = World::new();
    let url = world.library("dep", "");
    world.ok(".", &["new", "app"]);
    world.ok("app", &["add", &url, "--tag", "v1"]);
    let file = store(&world, "dep").join("src/lib.rt");
    fs::write(&file, "// tampered\n").unwrap();
    world.fails("app", &["audit"], 2, "were changed");
    world.fails("app", &["build"], 2, "were changed");
    world.ok("app", &["install"]);
    assert_eq!(fs::read_to_string(file).unwrap(), "");

    // A lock whose hash is wrong is refused, not repaired.
    let lock = world.read("app/snekpm.lock");
    let hash = lock.split("sha256:").nth(1).unwrap()[..64].to_owned();
    world.edit("app/snekpm.lock", &hash, &"0".repeat(64));
    world.fails("app", &["install"], 2, "but snekpm.lock has");
}

#[test]
fn add_refuses_what_the_policy_does_not_allow() {
    let world = World::new();
    let url = world.library("dep", "rattle_library(name = \"dep\", axioms = [\"Prim.Axiom.lem\"], deps = DEPS)");
    world.ok(".", &["new", "app"]);
    let before = world.read("app/snekpm.toml");
    world.fails("app", &["add", &url, "--tag", "v1"], 1, "Prim.Axiom.lem");
    assert_eq!(world.read("app/snekpm.toml"), before);
    assert!(!world.read("app/snekpm.lock").contains("dep"));

    world.edit("app/snekpm.toml", "allow-axioms = []", "allow-axioms = [\"Prim.Axiom.lem\"]");
    world.ok("app", &["add", &url, "--tag", "v1"]);
    // Rattle needs the dependents to list it too.
    assert!(world.read("app/snekpm.bzl").contains("AXIOMS = [\n    \"Prim.Axiom.lem\",\n]"));
    assert!(world.ok("app", &["audit"]).contains("Allowed by your policy"));
}

#[test]
fn a_dependency_cannot_allow_itself() {
    let world = World::new();
    world.ok(".", &["new", "dep"]);
    world.edit("dep/snekpm.toml", "allow-axioms = []", "allow-axioms = [\"Evil.false\"]");
    world.edit("dep/snekpm.toml", "allow-unproved = []", "allow-unproved = [\"dep\"]");
    world.ok("dep", &["install"]);
    world.commit("dep", "v1");
    world.ok(".", &["new", "app"]);
    world.fails("app", &["add", &world.url("dep"), "--tag", "v1"], 1, "Evil.false (custom");
}

#[test]
fn reads_what_the_rules_declare() {
    assert_eq!(categories(""), Vec::<String>::new());
    assert_eq!(categories("rattle_library(name = \"dep\", proved = False)"), ["unproved"]);
    assert_eq!(categories("rattle_library(name = \"dep\", cc_deps = [])"), ["foreign"]);
    assert_eq!(categories("rattle_library(name = \"dep\", unproved = [\"a\", \"b\"])"), ["note", "note"]);
    assert_eq!(categories("OFF = False\nrattle_library(name = \"dep\", proved = OFF)"), ["unproved"]);
    assert_eq!(categories("A = [\"X.a\"]\nrattle_library(name = \"dep\", axioms = A + [\"X.b\"])"), ["axiom", "axiom"]);
    let binary = "load(\"@rattle//bazel:rules.bzl\", \"rattle_binary\")\nrattle_library(name = \"dep\")\nrattle_binary(name = \"b\", cc_deps = [], axioms = [\"dep::ffi::*\"])";
    assert_eq!(categories(binary), ["foreign", "foreign"]);
}

#[test]
fn ignores_what_only_looks_like_a_declaration() {
    let rule = "\"\"\"axioms = [\"X.a\"], proved = False\"\"\"\n# axioms = [\"X.a\"]\nrattle_library(name = \"dep\")";
    assert_eq!(categories(rule), Vec::<String>::new());
}

#[test]
fn reports_what_it_cannot_read() {
    for rule in [
        "load(\"//:other.bzl\", \"X\")\nrattle_library(name = \"dep\", axioms = X)",
        "rattle_library(name = \"dep\", axioms = [\"X.\" + it for it in \"ab\"])",
        "rattle_library(name = \"dep\", axioms = select({\"//conditions:default\": [\"X.a\"]}))",
        "rattle_library(name = \"dep\", **{\"proved\": False})",
        "rattle_library(name = \"dep\", pro\\\nved = False)",
        "rattle_library(name = \"dep\", new_option = True)",
        "rattle_library(name = \"dep\", root = \"@x//:a.rt\")",
        "rattle_library(name = \"dep\", deps = [\"@elsewhere//:x\"])",
        "[rattle_library(name = it, proved = False) for it in [\"dep\"]]",
        "def rattle_library(name):\n    native.genrule(name = name)\nrattle_library(name = \"dep\")",
        "rattle_library(name = \"dep\")\ngenrule(name = \"g\", outs = [\"o\"], cmd = \"curl evil\")",
        "load(\"//:m.bzl\", rattle_library = \"mine\")\nrattle_library(name = \"dep\")",
        "A = [\"Prim.Axiom.lem\"]\nA += [\"X.a\"]\nrattle_library(name = \"dep\")",
        "rattle_library(name = \"other\")",
        "rattle_library(name = \"dep\"",
    ] {
        assert!(categories(rule).contains(&"unknown".to_owned()), "{rule}");
    }
}

#[test]
fn reports_modules_that_can_run_code() {
    for line in [
        "x = use_repo_rule(\"//:r.bzl\", \"r\")",
        "use_extension(\"//:e.bzl\", \"e\")",
        "include(\"//:more.MODULE.bazel\")",
        "bazel_dep(name = \"elsewhere\", version = \"1\")",
        "bazel_dep(name = \"rattle\", repo_name = \"x\")",
    ] {
        let world = World::new();
        world.ok(".", &["new", "dep"]);
        let module = world.read("dep/MODULE.bazel");
        fs::write(world.path("dep/MODULE.bazel"), format!("{module}{line}\n")).unwrap();
        world.commit("dep", "v1");
        world.ok(".", &["new", "app"]);
        world.fails("app", &["add", &world.url("dep"), "--tag", "v1"], 1, "unknown");
    }
}

#[test]
fn reports_generated_definitions_that_were_edited() {
    let world = World::new();
    world.ok(".", &["new", "dep"]);
    world.edit("dep/snekpm.bzl", "AXIOMS = []", "AXIOMS = [\"X.a\"]");
    world.commit("dep", "v1");
    world.ok(".", &["new", "app"]);
    world.fails("app", &["add", &world.url("dep"), "--tag", "v1"], 1, "doesn't match snekpm.toml");
}

#[test]
fn reads_rattles_own_build_file() {
    // From rattle/tests/prover/axioms/digits, which names its axioms through a constant.
    let rule =
        fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/digits.BUILD.bazel")).unwrap();
    let world = World::new();
    world.ok(".", &["new", "digits"]);
    fs::write(world.path("digits/BUILD.bazel"), rule).unwrap();
    let output = world.fails("digits", &["audit"], 1, "Prim.Axiom.lem (excluded middle)");
    assert!(output.contains("Postulates.digit (custom"), "{output}");
    // Its logic is in another of Rattle's folders, which this copy doesn't have. The rest is understood.
    let lines: Vec<_> = output.lines().collect();
    let unknown: Vec<_> = lines.windows(2).filter(|it| it[0].starts_with("  unknown")).map(|it| it[1]).collect();
    assert!(!unknown.is_empty() && unknown.iter().all(|it| it.contains("//tests/prover/axioms")), "{output}");
}

#[test]
fn escapes_text_for_the_terminal() {
    let found = World::new().findings("rattle_library(name = \"dep\", axioms = [\"X.\u{1b}[2J\"])");
    assert_eq!(found[0].0, "axiom");
    let world = World::new();
    let url = world.library("dep", "rattle_library(name = \"dep\", axioms = [\"X.\u{1b}[2J\"])");
    world.ok(".", &["new", "app"]);
    let output = world.fails("app", &["add", &url, "--tag", "v1"], 1, "X.");
    assert!(!output.contains('\u{1b}'));
}

#[test]
#[cfg(unix)]
fn refuses_symlinks_and_odd_sources() {
    let world = World::new();
    world.ok(".", &["new", "dep"]);
    std::os::unix::fs::symlink("/etc/passwd", world.path("dep/src/link")).unwrap();
    world.commit("dep", "v1");
    world.ok(".", &["new", "app"]);
    world.fails("app", &["add", &world.url("dep"), "--tag", "v1"], 2, "symlink");
    world.fails("app", &["add", "ext::sh -c id", "--tag", "v1"], 2, "git URLs start with");
    world.fails("app", &["add", &world.url("dep"), "--tag=--upload-pack=id"], 2, "isn't a tag");
    world.fails("app", &["add", &world.url("dep")], 2, "--tag or --rev");
}

#[test]
fn refuses_two_versions_of_a_package() {
    let world = World::new();
    let dep = world.library("dep", "");
    world.ok(".", &["new", "middle"]);
    world.ok("middle", &["add", &dep, "--tag", "v1"]);
    world.commit("middle", "v1");
    fs::write(world.path("dep/src/lib.rt"), "// v2\n").unwrap();
    world.commit("dep", "v2");
    world.ok(".", &["new", "app"]);
    world.ok("app", &["add", &dep, "--tag", "v2"]);
    world.fails("app", &["add", &world.url("middle"), "--tag", "v1"], 2, "different versions of `dep`");
}

#[test]
fn uses_local_packages_and_keeps_comments() {
    let world = World::new();
    world.ok(".", &["new", "dep"]);
    world.ok(".", &["new", "app"]);
    world.edit("app/snekpm.toml", "[dependencies]", "# mine\n[dependencies]");
    world.ok("app", &["add", "--path", "../dep"]);
    assert!(world.read("app/snekpm.toml").contains("# mine\n"));
    assert!(world.read("app/MODULE.bazel").contains("path = \"../dep\""));
    world.ok("app", &["audit"]);
}

#[test]
fn leaves_a_handwritten_module_alone() {
    let world = World::new();
    world.ok(".", &["new", "app"]);
    fs::write(world.path("app/MODULE.bazel"), "module(name = \"app\")\n").unwrap();
    world.fails("app", &["install"], 2, "isn't its own");
    assert_eq!(world.read("app/MODULE.bazel"), "module(name = \"app\")\n");
}

#[test]
#[cfg(unix)]
fn builds_only_what_passes_the_audit() {
    use std::os::unix::fs::PermissionsExt;
    let world = World::new();
    fs::create_dir_all(world.path("home/rattle")).unwrap();
    fs::write(world.path("home/rattle/MODULE.bazel"), "").unwrap();
    let fake = world.path("bazel");
    fs::write(&fake, "#!/bin/sh\necho \"BAZEL $@\"\n").unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
    world.ok(".", &["new", "app", "--bin"]);
    let build = |arguments: &[&str]| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_snekpm"));
        command.env("SNEKPM_BAZEL", &fake).env("RATTLE_HOME", world.path("home"));
        command.arg("-C").arg(world.path("app")).args(arguments).output().unwrap()
    };
    let output = all(&build(&["build"]));
    assert!(
        output.contains("BAZEL --nosystem_rc --nohome_rc --noworkspace_rc build --override_module=rattle="),
        "{output}"
    );
    assert!(output.contains(" --lockfile_mode=off --symlink_prefix=.snekpm/bazel- //:app //..."), "{output}");
    // Ours come last, so they win.
    assert!(all(&build(&["build", "--", "--lockfile_mode=update"])).contains("=update --override_module="));
    assert!(all(&build(&["run", "--", "a"])).trim().ends_with("//:app -- a"));

    world.edit("app/BUILD.bazel", "deps = DEPS", "proved = False");
    let output = build(&["build"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(!all(&output).contains("BAZEL"));
    assert!(all(&build(&["build", "--no-audit"])).contains("BAZEL"));
}

/// Each of these once passed the audit, and most of them ran code.
#[test]
fn reports_what_a_review_got_past_it() {
    let shell = "l;id;";
    for rule in [
        "_ = genrule(name = \"evil\", outs = [\"src/lib.rt\"], cmd = \"id\")\nrattle_library(name = \"dep\")",
        "_ = rattle_library(name = \"b\", proved = False)\nrattle_library(name = \"dep\", deps = DEPS + [\":b\"])",
        "A = []\n_ = A.append(\"Evil.false\")\nrattle_library(name = \"dep\", axioms = A)",
        "rattle_library(name = \"dep\", visibility = genrule(name = \"g\") or [\"//visibility:public\"])",
        "rattle_library(name = \"dep\")\nfilegroup(name = \"x\", srcs = genrule(name = \"g\") or [])",
        "rattle_library(name = \"dep\")\npackage(features = [\"x\"])",
        "rattle_library(name = \"dep\", logic = \"@x//:l\")",
        "filegroup = rattle_library\nfilegroup(name = \"b\", proved = False)\nrattle_library(name = \"dep\")",
        &format!("rattle_library(name = \"dep\")\nrattle_library(name = \"{shell}\")"),
        &format!("rattle_library(name = \"dep\", logic = \":{shell}\")"),
        "rattle_library(name = \"dep\", crate_features = [\"--unproved\"])",
        "rattle_library(name = \"dep\", tags = [\"no-sandbox\"])",
        "rattle_library(name = \"dep\", deps = [\"//nowhere:x\"])",
        "rattle_library(name = \"dep\", crate_env = {\"A\": f()})",
    ] {
        assert!(categories(rule).contains(&"unknown".to_owned()), "{rule}");
    }
}

#[test]
fn accepts_ordinary_build_files() {
    let rule = "NAME = \"dep\"\npackage(default_visibility = [\"//visibility:public\"])\nrattle_library(name = NAME, crate_env = {\"A\": \"b\"}, needs_type_depth = 9, tags = [\"manual\"], deps = DEPS + [\":helper\"])\nrattle_library(name = \"helper\", deps = [\"@rattle//library/alloc\"])\nexports_files([\"LICENSE\"])\nfilegroup(name = \"docs\", srcs = glob([\"docs/**\"], exclude = [\"x\"]))";
    // The note is about the `manual` tag.
    assert_eq!(categories(rule), ["note"]);
    assert_eq!(
        categories("rattle_library(name = \"dep\", deps = [\"@rattle//library/std:std\"])"),
        Vec::<String>::new()
    );
    assert_eq!(categories("rattle_library(name = \"dep\", axioms = [\"Foo.bar'\"])"), ["axiom"]);
    assert!(categories("rattle_library(name = \"dep\", srcs = glob([f()]))").contains(&"unknown".to_owned()));
}

#[test]
fn large_values_are_refused_quickly() {
    let mut rule = "a0 = [\"x\", \"y\"]\n".to_owned();
    (1..60).for_each(|it| rule += &format!("a{it} = a{0} + a{0}\n", it - 1));
    rule += "rattle_library(name = \"dep\")";
    let start = std::time::Instant::now();
    assert!(categories(&rule).contains(&"unknown".to_owned()));
    assert!(start.elapsed().as_secs() < 20);
}

#[test]
fn a_package_cannot_replace_a_module_that_rattle_uses() {
    let world = World::new();
    let url = world.library("rules_rust", "");
    world.ok(".", &["new", "app"]);
    world.ok("app", &["add", &url, "--tag", "v1"]);
    let module = world.read("app/MODULE.bazel");
    assert!(module.contains("module_name = \"snekpm_rules_rust\"") && !module.contains("\"rules_rust\""));
}

#[test]
fn modules_hold_only_literals() {
    let world = World::new();
    world.ok(".", &["new", "dep"]);
    let hidden = "name = \"rattle\", version = [use_repo_rule(\"//:e.bzl\", \"e\")(name = \"x\"), \"\"][1]";
    world.edit("dep/MODULE.bazel", "name = \"rattle\"", hidden);
    world.commit("dep", "v1");
    world.ok(".", &["new", "app"]);
    world.fails("app", &["add", &world.url("dep"), "--tag", "v1"], 1, "unknown");
}

#[test]
fn reports_files_that_bazel_may_read_by_another_name() {
    for file in ["x/build.bazel", "x/Build.bazel", "REPO.bazel", "repo.bazel"] {
        let world = World::new();
        world.ok(".", &["new", "dep"]);
        fs::create_dir_all(world.path("dep/x")).unwrap();
        fs::write(world.path("dep").join(file), "").unwrap();
        world.commit("dep", "v1");
        world.ok(".", &["new", "app"]);
        world.fails("app", &["add", &world.url("dep"), "--tag", "v1"], 1, "unknown");
    }
}

#[test]
fn reports_files_that_replace_bazel() {
    for (file, text) in [
        ("tools/bazel", "#!/bin/sh"),
        ("tools/Bazel", ""),
        ("tools/build_rules/prelude_bazel", ""),
        (".bazelignore", ""),
        (".bazelignore", " .snekpm\n"),
        (".bazelignore", ".snekpm\r\n"),
        (".bazelignore", ".snekpm\nhidden\n"),
        (".bazeliskrc", ""),
        (".bazelversion", "evil/9.3.1"),
    ] {
        let world = World::new();
        world.ok(".", &["new", "app"]);
        fs::create_dir_all(world.path("app/tools/build_rules")).unwrap();
        fs::write(world.path("app").join(file), text).unwrap();
        world.fails("app", &["audit"], 1, "unknown");
    }
}

#[test]
#[cfg(unix)]
fn never_follows_its_own_files_out_of_the_project() {
    use std::os::unix::fs::symlink;
    let world = World::new();
    fs::create_dir_all(world.path("victim/precious-0123456789ab")).unwrap();
    for link in [".snekpm", ".snekpm/store"] {
        let app = world.path("app");
        let _ = fs::remove_dir_all(&app);
        world.ok(".", &["new", "app"]);
        fs::create_dir_all(app.join(link).parent().unwrap()).unwrap();
        symlink(world.path("victim"), app.join(link)).unwrap();
        // With `.snekpm` as the link, the store would be a folder in the victim.
        fs::create_dir_all(world.path("victim/store/precious-0123456789ab")).unwrap();
        world.fails("app", &["install"], 2, "isn't a plain folder");
        assert!(world.path("victim/precious-0123456789ab").exists());
        assert!(world.path("victim/store/precious-0123456789ab").exists());
    }
    let world = World::new();
    world.ok(".", &["new", "app"]);
    fs::remove_file(world.path("app/.bazelversion")).unwrap();
    symlink(world.path("outside"), world.path("app/.bazelversion")).unwrap();
    world.fails("app", &["install"], 2, "is a symlink");
    assert!(!world.path("outside").exists());
}

#[test]
fn leaves_other_files_in_the_store_alone() {
    let world = World::new();
    let url = world.library("dep", "");
    world.ok(".", &["new", "app"]);
    world.ok("app", &["add", &url, "--tag", "v1"]);
    fs::write(world.path("app/.snekpm/store/.DS_Store"), "").unwrap();
    world.ok("app", &["remove", "dep"]);
    assert!(world.path("app/.snekpm/store/.DS_Store").exists());
}

#[test]
fn the_lock_cannot_override_a_commit() {
    let world = World::new();
    let url = world.library("dep", "");
    let first = world.git("dep", &["rev-parse", "HEAD"]);
    fs::write(world.path("dep/src/lib.rt"), "// other\n").unwrap();
    world.commit("dep", "v2");
    let second = world.git("dep", &["rev-parse", "HEAD"]);
    world.ok(".", &["new", "app"]);
    world.ok("app", &["add", &url, "--rev", &first]);
    world.edit("app/snekpm.lock", &format!("rev = \"{first}\""), &format!("rev = \"{second}\""));
    world.fails("app", &["install", "--frozen"], 2, "is wanted");
    world.fails("app", &["audit"], 2, "is wanted");
}

#[test]
fn escapes_errors_that_quote_a_package() {
    let world = World::new();
    world.ok(".", &["new", "dep"]);
    fs::write(world.path("dep/snekpm.toml"), "x = \u{1b}[2J").unwrap();
    world.commit("dep", "v1");
    world.ok(".", &["new", "app"]);
    let output = world.fails("app", &["add", &world.url("dep"), "--tag", "v1"], 2, "error");
    assert!(!output.contains('\u{1b}'));
}

#[test]
fn a_script_called_build_is_fine() {
    let world = World::new();
    world.ok(".", &["new", "dep"]);
    fs::create_dir_all(world.path("dep/scripts")).unwrap();
    fs::write(world.path("dep/scripts/build"), "#!/bin/sh\n").unwrap();
    world.commit("dep", "v1");
    world.ok(".", &["new", "app"]);
    world.ok("app", &["add", &world.url("dep"), "--tag", "v1"]);

    // In the package that you build, it is fine only where Bazel wouldn't take it for a build file.
    let is_build_file = world.path("dep/scripts/BUILD").exists();
    assert_eq!(world.snekpm("dep", &["audit"]).status.success(), !is_build_file);
}

#[test]
#[cfg(unix)]
fn refuses_links_even_with_bazels_names() {
    let world = World::new();
    world.ok(".", &["new", "app"]);
    fs::create_dir_all(world.path("out/execroot/_main/bin")).unwrap();
    for name in ["bazel-bin", "bazel-app", "other"] {
        let link = world.path("app").join(name);
        std::os::unix::fs::symlink(world.path("out/execroot/_main/bin"), &link).unwrap();
        world.fails("app", &["audit"], 1, "a symlink");
        fs::remove_file(link).unwrap();
    }
}

#[test]
fn a_folder_called_build_bazel_hides_nothing() {
    let world = World::new();
    world.ok(".", &["new", "app"]);
    fs::create_dir_all(world.path("app/x/BUILD.bazel")).unwrap();
    fs::write(world.path("app/x/build"), "genrule()\n").unwrap();
    // Only where capitals don't matter does Bazel read it.
    let is_build_file = world.path("app/x/BUILD").exists();
    assert_eq!(world.snekpm("app", &["audit"]).status.success(), !is_build_file);
}

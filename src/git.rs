//! Reads a commit's files out of a Git repository without checking it out.
//!
//! A checkout would run the filters and hooks that the user's configuration names, and could make
//! symlinks, so the files are read as raw blobs instead.

use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Component, Path};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail, ensure};

use crate::manifest::check_rev;

pub enum Want<'a> {
    Tag(&'a str),
    Rev(&'a str),
    /// A commit that the lock has for a tag. The tag is used only if the server won't give commits by id.
    Locked {
        rev: &'a str,
        tag: Option<&'a str>,
    },
}

fn git(dir: &Path) -> Command {
    let mut command = Command::new("git");
    for name in ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE", "GIT_OBJECT_DIRECTORY", "GIT_COMMON_DIR"] {
        command.env_remove(name);
    }
    command.env("GIT_ALLOW_PROTOCOL", "https:ssh:file").env("GIT_TERMINAL_PROMPT", "0").arg("--git-dir").arg(dir);
    command
}

fn run(command: &mut Command) -> Result<Vec<u8>> {
    let output = command.output().context("cannot run git")?;
    if !output.status.success() {
        bail!("git failed: {}", String::from_utf8_lossy(&output.stderr).trim().escape_debug());
    }
    Ok(output.stdout)
}

/// Writes the files of a commit into `target`, an empty folder, and returns the commit's id.
pub fn export(url: &str, want: &Want, target: &Path) -> Result<String> {
    let scratch = tempfile::tempdir()?;
    let dir = scratch.path();
    run(Command::new("git").args(["init", "--quiet", "--bare", "--template="]).arg(dir))?;

    let fetch = |what: &str| -> Result<String> {
        run(git(dir).args(["fetch", "--quiet", "--depth=1", "--no-tags", "--no-recurse-submodules", "--", url, what]))?;
        let id = run(git(dir).args(["rev-parse", "--verify", "FETCH_HEAD^{commit}"]))?;
        Ok(String::from_utf8(id)?.trim().to_owned())
    };
    let tagged = |tag: &str| fetch(&format!("refs/tags/{tag}"));
    let rev = match want {
        Want::Tag(tag) => tagged(tag),
        Want::Rev(rev) => fetch(rev),
        Want::Locked { rev, tag: None } => fetch(rev),
        Want::Locked { rev, tag: Some(tag) } => fetch(rev).or_else(|_| tagged(tag)),
    }
    .with_context(|| format!("cannot fetch {url}"))?;
    check_rev(&rev)?;
    if let Want::Rev(expected) | Want::Locked { rev: expected, .. } = want {
        ensure!(rev == *expected, "{url} gave commit {rev}, but {expected} is wanted: was a tag moved?");
    }

    let listing = run(git(dir).args(["ls-tree", "-r", "-z", "--full-tree", &rev]))?;
    let mut files = BTreeMap::new();
    for entry in listing.split(|byte| *byte == 0).filter(|it| !it.is_empty()) {
        let entry = std::str::from_utf8(entry).context("a file's name isn't UTF-8")?;
        let (head, path) = entry.split_once('\t').context("unexpected output of git ls-tree")?;
        let [mode, _, id] = head.split(' ').collect::<Vec<_>>()[..] else { bail!("unexpected output of git ls-tree") };
        check_path(path)?;
        match mode {
            "100644" | "100664" => files.insert(path.to_owned(), (id.to_owned(), false)),
            "100755" => files.insert(path.to_owned(), (id.to_owned(), true)),
            "120000" => bail!("`{}` is a symlink, which packages can't have", path.escape_debug()),
            _ => bail!("`{}` is a submodule, which packages can't have", path.escape_debug()),
        };
    }
    write_files(dir, &files, target)?;
    Ok(rev)
}

fn write_files(dir: &Path, files: &BTreeMap<String, (String, bool)>, target: &Path) -> Result<()> {
    let mut child = git(dir)
        .args(["cat-file", "--batch"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .context("cannot run git")?;
    let mut input = child.stdin.take().expect("stdin is piped");
    let mut output = BufReader::new(child.stdout.take().expect("stdout is piped"));
    for (path, (id, executable)) in files {
        writeln!(input, "{id}")?;
        input.flush()?;
        let mut head = String::new();
        output.read_line(&mut head)?;
        let size: usize = match head.split_whitespace().collect::<Vec<_>>()[..] {
            [_, "blob", size] => size.parse()?,
            _ => bail!("git has no blob for `{}`", path.escape_debug()),
        };
        let mut bytes = vec![0; size + 1]; // A newline follows each blob.
        output.read_exact(&mut bytes)?;
        bytes.pop();

        let file = target.join(path);
        fs::create_dir_all(file.parent().expect("it is inside target"))?;
        // `create_new` refuses two names that differ only in case, on a file system that merges them.
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, if *executable { 0o755 } else { 0o644 });
        options.open(&file).with_context(|| format!("cannot create `{}`", path.escape_debug()))?.write_all(&bytes)?;
    }
    drop(input);
    ensure!(child.wait()?.success(), "git cat-file failed");
    Ok(())
}

fn check_path(path: &str) -> Result<()> {
    let plain = Path::new(path).components().all(|it| match it {
        Component::Normal(name) => !name.eq_ignore_ascii_case(".git"),
        _ => false,
    });
    ensure!(
        plain && !path.contains('\\') && !path.chars().any(char::is_control),
        "`{}` isn't a path that a package can have",
        path.escape_debug()
    );
    Ok(())
}

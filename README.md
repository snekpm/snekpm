# <picture><source media="(prefers-color-scheme: dark)" srcset="assets/logo/lockup-dark.svg"><img src="assets/logo/lockup.svg" alt="snekpm" height="72"></picture>

A package manager for the [Rattle](https://github.com/anthropics/rattle) language that shows what each package asks you to trust.

> [!WARNING]
> This is an early, unofficial project. It isn't affiliated with Anthropic. Rattle is itself a research preview with known holes, and it says not to use it for untrusted code. `snekpm audit` doesn't change that.
>
> It hasn't been tried with a real, proof-checked Rattle build yet. The generated projects load in Bazel with Rattle's own rules, and the rest is tested with stand-ins.

## Use it

```sh
cargo install --path .

snekpm new fixed_point            # a library, or a program with --bin
cd fixed_point
snekpm add https://github.com/you/wide_mul --tag v0.1.0
snekpm audit
```

A package is a Git repository with a `snekpm.toml`. There is no registry yet.

| Command | What it does |
|---|---|
| `new PATH [--bin]` | Makes a package |
| `add URL --tag TAG` | Adds a dependency, unless the audit refuses it. `--rev` and `--path` work too. |
| `remove NAME` | Removes one |
| `install [--frozen]` | Fetches what `snekpm.lock` names, and writes the Bazel files |
| `update` | Fetches the tags again, and warns about any that moved |
| `audit [--json]` | Lists what you are asked to trust. It exits with 1 if your policy doesn't allow something. |
| `build`, `test`, `run` | Audits, and then runs Bazel |

Building needs x86-64 Linux, Bazelisk installed as `bazel`, and `RATTLE_HOME` set to a checkout of Rattle that you have [bootstrapped](https://github.com/anthropics/rattle/blob/main/rattle/README.md#building-from-source). The other commands need only Git, and work on macOS.

## What the audit says

| Category | Meaning |
|---|---|
| `unproved` | `proved = False`: its proofs aren't checked |
| `foreign` | It calls foreign code, or assumes a foreign function's contract |
| `axiom` | Its proofs may assume this without proof |
| `unknown` | Its build files have something that the audit can't read, which could be any of these, or code that Bazel would run |
| `note` | Modules left out of a theorem, and the like. Rattle refuses a verified program that needs them at run time. |

All but `note` are refused unless your `snekpm.toml` allows them. A dependency's own policy is ignored.

```toml
[audit]
allow-axioms = ["Prim.Axiom.lem"]   # also becomes AXIOMS in snekpm.bzl
allow-foreign = ["zlib_sys"]        # package names
allow-unproved = []
allow-unknown = []
```

**What it doesn't say.** The audit reads build files. It doesn't check proofs, judge whether a contract says what you think, look for malicious source code, or know of reported vulnerabilities. Only Rattle's own build checks proofs.

It also refuses honest build files that do something unusual, such as calling `select`. And `allow-axioms` goes by name, so it won't notice if an update changes what a custom axiom says.

## Files

Commit all of these but `.snekpm/`.

| File | Written by |
|---|---|
| `snekpm.toml`, `BUILD.bazel`, `src/`, `specs/`, `proofs/` | you |
| `snekpm.lock`, `MODULE.bazel`, `snekpm.bzl` | snekpm |
| `.snekpm/` | snekpm: the fetched packages, and Bazel's links to what it built, such as `.snekpm/bazel-bin` |

In `BUILD.bazel`, use `deps = DEPS` and `axioms = AXIOMS` from `snekpm.bzl`, so that they follow `snekpm.toml`.

## License

[Apache 2.0](LICENSE). See [NOTICE](NOTICE).

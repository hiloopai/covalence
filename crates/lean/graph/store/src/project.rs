//! A Lean project at a commit: a worktree, its `.olean` files, its search
//! path and its toolchain.
//!
//! [`prepare`] turns `--project PATH [--rev REV]` into search-path
//! [`Root`]s:
//!
//! 1. with a revision, it makes (or reuses) a detached `git worktree` of the
//!    project at that commit under the worktrees directory; without one it
//!    reads the checkout as it is;
//! 2. it reads `lean-toolchain` and refuses toolchains whose `.olean` layout
//!    the reader does not support, before building anything;
//! 3. it builds the `.olean` files, niced, **only in worktrees it owns**
//!    (or when asked to): `lake exe cache get` first for projects that
//!    depend on Mathlib, then `lake build`. A checkout given without a
//!    revision is never built unless `build` is [`Build::Always`];
//! 4. the roots are the project's `.lake/build/lib/lean`, each package's,
//!    and the toolchain's `lib/lean`.

use crate::{Error, Result, scan::Root};
use std::{
    path::{Path, PathBuf},
    process::Command,
};

/// When to run the project's build.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Build {
    /// Never build; read the `.olean` files that exist.
    Never,
    /// Build in worktrees this tool made (the default).
    Owned,
    /// Build wherever the project is (only for checkouts you own).
    Always,
}

/// What to prepare.
pub struct Spec {
    #[doc = "The path of the input or output file."]
    pub path: PathBuf,
    #[doc = "The rev recorded for this value."]
    pub rev: Option<String>,
    /// Where worktrees go (`<dir>/<project>-<short commit>`).
    pub worktrees: PathBuf,
    #[doc = "The build recorded for this value."]
    pub build: Build,
}

/// A prepared project.
#[derive(Clone, Debug, serde::Serialize)]
pub struct Project {
    /// The project's name (from `lake-manifest.json`, else its directory).
    pub name: String,
    /// The checkout the project was given as.
    pub origin: PathBuf,
    /// The directory read: the worktree, or the checkout itself.
    pub dir: PathBuf,
    #[doc = "The commit recorded for this value."]
    pub commit: Option<String>,
    /// Whether the checkout has uncommitted changes (without a revision).
    pub dirty: bool,
    /// `lean-toolchain`, e.g. `leanprover/lean4:v4.35.0-rc4`.
    pub toolchain: Option<String>,
    /// The toolchain's prefix (where `lib/lean` is), if installed.
    pub toolchain_dir: Option<PathBuf>,
    #[doc = "The built recorded for this value."]
    pub built: bool,
    #[serde(skip)]
    #[doc = "The root declaration indices."]
    pub roots: Vec<Root>,
}

fn run(cmd: &mut Command) -> Result<String> {
    let shown = format!("{cmd:?}");
    let out = cmd
        .output()
        .map_err(|e| Error::other(format!("{shown}: {e}")))?;
    if !out.status.success() {
        return Err(Error::other(format!(
            "{shown} failed ({}): {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

fn git(dir: &Path) -> Command {
    let mut c = Command::new("git");
    c.arg("-C").arg(dir);
    c
}

/// The elan toolchain directory of a `lean-toolchain` line:
/// `leanprover/lean4:v4.35.0-rc4` → `~/.elan/toolchains/leanprover--lean4---v4.35.0-rc4`.
pub fn elan_toolchain_dir(toolchain: &str) -> Option<PathBuf> {
    let home = std::env::var_os("ELAN_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| Path::new(&h).join(".elan")))?;
    let dir = toolchain.replace('/', "--").replace(':', "---");
    let p = home.join("toolchains").join(dir);
    p.is_dir().then_some(p)
}

/// The Lean version of a toolchain line (`…:v4.35.0-rc4` → `4.35.0-rc4`).
pub fn toolchain_version(toolchain: &str) -> &str {
    let v = toolchain.rsplit(':').next().unwrap_or(toolchain);
    v.strip_prefix('v').unwrap_or(v)
}

/// The package name from `lake-manifest.json`, else `lakefile.toml`'s
/// `name`, else the checkout's directory name.
fn project_name(dir: &Path, origin: &Path) -> String {
    let manifest = std::fs::read_to_string(dir.join("lake-manifest.json"))
        .ok()
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        .and_then(|v| v.get("name")?.as_str().map(str::to_owned));
    let lakefile = || {
        std::fs::read_to_string(dir.join("lakefile.toml"))
            .ok()?
            .lines()
            .find_map(|l| {
                let (k, v) = l.split_once('=')?;
                (k.trim() == "name").then(|| v.trim().trim_matches('"').to_owned())
            })
    };
    manifest.or_else(lakefile).unwrap_or_else(|| {
        origin
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "project".into())
    })
}

fn uses_mathlib(dir: &Path) -> bool {
    std::fs::read_to_string(dir.join("lake-manifest.json"))
        .is_ok_and(|t| t.contains("\"name\": \"mathlib\"") || t.contains("\"name\":\"mathlib\""))
}

/// Prepares a project; `log` receives progress lines.
pub fn prepare(spec: &Spec, log: &mut dyn FnMut(&str)) -> Result<Project> {
    let origin = spec.path.canonicalize().map_err(|e| Error::Io {
        path: spec.path.clone(),
        source: e,
    })?;
    let is_git = git(&origin)
        .args(["rev-parse", "--git-dir"])
        .output()
        .is_ok_and(|o| o.status.success());
    let (dir, commit, dirty, owned) = match &spec.rev {
        Some(rev) => {
            if !is_git {
                return Err(Error::other(format!(
                    "{}: --rev needs a git checkout",
                    origin.display()
                )));
            }
            let commit =
                run(git(&origin).args(["rev-parse", "--verify", &format!("{rev}^{{commit}}")]))?;
            let dir = spec.worktrees.join(format!(
                "{}-{}",
                project_name(&origin, &origin),
                &commit[..12.min(commit.len())]
            ));
            if dir.join(".git").exists() {
                log(&format!("reusing worktree {}", dir.display()));
            } else {
                std::fs::create_dir_all(&spec.worktrees).map_err(|e| Error::Io {
                    path: spec.worktrees.clone(),
                    source: e,
                })?;
                log(&format!("creating worktree {} at {commit}", dir.display()));
                run(git(&origin)
                    .args(["worktree", "add", "--detach"])
                    .arg(&dir)
                    .arg(&commit))?;
            }
            (dir, Some(commit), false, true)
        }
        None => {
            let (commit, dirty) = if is_git {
                let c = run(git(&origin).args(["rev-parse", "HEAD"])).ok();
                let d = run(git(&origin).args(["status", "--porcelain", "--untracked-files=no"]))
                    .is_ok_and(|s| !s.is_empty());
                (c, d)
            } else {
                (None, false)
            };
            (origin.clone(), commit, dirty, false)
        }
    };
    let name = project_name(&dir, &origin);
    let toolchain = std::fs::read_to_string(dir.join("lean-toolchain"))
        .ok()
        .map(|t| t.trim().to_owned());
    if let Some(t) = &toolchain {
        let v = toolchain_version(t);
        if !olean::format::supports_lean_version(v) {
            return Err(Error::other(format!(
                "{} uses {t}: this reader supports .olean files of Lean {} \
                 (set OLEAN_ALLOW_ANY_VERSION=1 to try anyway: every layout is checked)",
                dir.display(),
                olean::layout::SUPPORTED_LEAN_VERSIONS.join(", ")
            )));
        }
    }
    let toolchain_dir = toolchain.as_deref().and_then(elan_toolchain_dir);
    let build = match spec.build {
        Build::Never => false,
        Build::Owned => owned,
        Build::Always => true,
    };
    if build {
        if uses_mathlib(&dir) {
            log("lake exe cache get (Mathlib's prebuilt .olean files)");
            run(Command::new("nice")
                .args(["-n", "10", "lake", "exe", "cache", "get"])
                .current_dir(&dir))?;
        }
        log("lake build (niced)");
        run(Command::new("nice")
            .args(["-n", "10", "lake", "build"])
            .current_dir(&dir))?;
    }
    let mut roots = Vec::new();
    let own = dir.join(".lake/build/lib/lean");
    if own.is_dir() {
        roots.push(Root::new(own, name.clone()));
    }
    if let Ok(rd) = std::fs::read_dir(dir.join(".lake/packages")) {
        let mut pkgs: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
        pkgs.sort();
        for p in pkgs {
            let lib = p.join(".lake/build/lib/lean");
            if lib.is_dir() {
                let pkg = p
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                roots.push(Root::new(lib, pkg));
            }
        }
    }
    if let Some(t) = &toolchain_dir {
        roots.push(Root::new(t.join("lib/lean"), "lean4".into()));
    }
    if roots.iter().all(|r| r.package == "lean4") {
        return Err(Error::other(format!(
            "{}: no .olean files (no .lake/build/lib/lean); build the project, \
             or pass a revision so that lean-graph builds it in its own worktree",
            dir.display()
        )));
    }
    Ok(Project {
        name,
        origin,
        dir,
        commit,
        dirty,
        toolchain,
        toolchain_dir,
        built: build,
        roots,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toolchain_lines() {
        assert_eq!(
            toolchain_version("leanprover/lean4:v4.35.0-rc4"),
            "4.35.0-rc4"
        );
        assert_eq!(toolchain_version("v4.9.0"), "4.9.0");
    }
}

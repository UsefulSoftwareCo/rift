use crate::{Result, git, git_copy};
use std::collections::HashSet;
use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};

/// Skips regenerable artifacts by name, except files Git tracks: those are
/// source whatever their directory is called, and dropping them leaves the
/// copy with uncommitted deletions.
#[derive(Clone, Debug, Default)]
pub(crate) struct CopyFilter {
    /// Tracked paths that look like artifacts, with their artifact ancestors.
    tracked: HashSet<PathBuf>,
    /// `git_copy` copies the `.git` directory of the source.
    without_git: bool,
    with_artifacts: bool,
    leave_out: Vec<PathBuf>,
}

impl CopyFilter {
    pub(crate) fn for_source(source: &Path, leave_out: &[PathBuf]) -> Result<Self> {
        let mut tracked = HashSet::new();
        for path in git::tracked_files(source)? {
            tracked.extend(
                path.ancestors()
                    .take_while(|path| is_artifact(path))
                    .map(Path::to_path_buf),
            );
        }
        Ok(Self {
            tracked,
            without_git: git_copy::applies_to(source),
            with_artifacts: false,
            leave_out: leave_out.to_vec(),
        })
    }

    /// For a copy of everything.
    pub(crate) fn only_git(source: &Path) -> Self {
        Self {
            without_git: git_copy::applies_to(source),
            with_artifacts: true,
            ..Self::default()
        }
    }

    pub(crate) fn excludes(&self, path: &Path) -> bool {
        (self.without_git && path.starts_with(".git"))
            || self.leave_out.iter().any(|left| path.starts_with(left))
            || (!self.with_artifacts && is_artifact(path) && !self.tracked.contains(path))
    }
}

pub(crate) fn is_artifact(path: &Path) -> bool {
    // What a repository keeps for itself is no artifact: a branch may be called
    // `build/linux`, and its ref then lies in a folder of that name.
    let parts = path
        .components()
        .take_while(|component| component.as_os_str() != ".git")
        .filter_map(|component| match component {
            Component::Normal(part) => Some(part),
            _ => None,
        })
        .collect::<Vec<_>>();

    parts.iter().any(|part| excludes_component(part))
        || parts
            .windows(2)
            .any(|parts| matches_yarn_artifact(parts[0], parts[1]))
}

fn excludes_component(part: &OsStr) -> bool {
    [
        "node_modules",
        ".pnpm-store",
        "target",
        ".venv",
        "venv",
        ".tox",
        ".nox",
        "__pycache__",
        ".pytest_cache",
        ".mypy_cache",
        ".ruff_cache",
        ".next",
        ".nuxt",
        ".svelte-kit",
        ".turbo",
        ".vite",
        ".parcel-cache",
        ".cache",
        "dist",
        "build",
        "coverage",
    ]
    .into_iter()
    .any(|excluded| part == excluded)
}

fn matches_yarn_artifact(first: &OsStr, second: &OsStr) -> bool {
    first == ".yarn"
        && ["cache", "unplugged", "install-state.gz", "build-state.yml"]
            .into_iter()
            .any(|artifact| second == artifact)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn excludes_artifacts_at_any_depth() {
        let filter = CopyFilter::default();

        assert!(filter.excludes(Path::new("packages/app/node_modules/react/index.js")));
        assert!(filter.excludes(Path::new("packages/app/.yarn/cache/react.zip")));
        assert!(!filter.excludes(Path::new("packages/app/package-lock.json")));
        assert!(!filter.excludes(Path::new(".git/refs/heads/build/linux")));
        assert!(!filter.excludes(Path::new("vendor/lib/.git/refs/remotes/origin/dist")));
        assert!(filter.excludes(Path::new("node_modules/lib/.git/HEAD")));
    }
}

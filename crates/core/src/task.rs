use crate::{Error, Manager, Result, git};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

#[derive(Serialize, Deserialize)]
struct Task {
    branch: String,
    target: String,
    start: String,
    publish: bool,
}

fn refuse(message: &str) -> Error {
    Error::UnsafeGit(message.into())
}

fn run(dir: &Path, args: &[&str]) -> Result<String> {
    let result = Command::new("git")
        .current_dir(dir)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_COMMON_DIR")
        .args(args)
        .output()?;
    if !result.status.success() {
        return Err(refuse(&format!(
            "git {} in {} failed\n{}{}",
            args[0],
            dir.display(),
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        )));
    }
    String::from_utf8(result.stdout)
        .map(|s| s.trim_end().to_owned())
        .map_err(|_| refuse("Git returned non-UTF-8 output"))
}

fn head(dir: &Path) -> Result<String> {
    run(dir, &["rev-parse", "--verify", "HEAD"])
}

fn branch(dir: &Path) -> Result<String> {
    run(dir, &["symbolic-ref", "--short", "HEAD"])
}

fn has_origin(dir: &Path) -> Result<bool> {
    let remotes = run(dir, &["remote"])?;
    if remotes.is_empty() {
        return Ok(false);
    }
    if !remotes.lines().any(|name| name == "origin") {
        return Err(refuse("expected origin or a local-only repository"));
    }
    Ok(true)
}

fn clean(dir: &Path, expected: &str) -> Result<()> {
    if !git::check_source(dir)?.is_repository()
        || fs::canonicalize(run(dir, &["rev-parse", "--show-toplevel"])?)? != dir
        || branch(dir)? != expected
    {
        return Err(refuse(&format!(
            "expected branch {expected} in {}",
            dir.display()
        )));
    }
    if !run(
        dir,
        &[
            "status",
            "--porcelain",
            "--untracked-files=normal",
            "--ignore-submodules=none",
        ],
    )?
    .is_empty()
    {
        return Err(refuse(&format!("uncommitted changes in {}", dir.display())));
    }
    Ok(())
}

pub(super) fn start(dir: &Path, name: &str) -> Result<()> {
    let task = Task {
        branch: name.to_owned(),
        target: branch(dir)?,
        start: head(dir)?,
        publish: has_origin(dir)?,
    };
    clean(dir, &task.target)?;
    run(dir, &["switch", "--no-track", "-c", name])?;
    let data = toml::to_string(&task).map_err(|e| refuse(&e.to_string()))?;
    fs::write(dir.join(".git/rift-task"), data)?;
    Ok(())
}

fn import(dir: &Path, source: &Path, commit: &str) -> Result<()> {
    let path = source
        .to_str()
        .ok_or_else(|| refuse("Git path must be UTF-8"))?;
    run(
        dir,
        &["fetch", "--no-tags", "--no-write-fetch-head", path, commit],
    )?;
    Ok(())
}

fn latest(root: &Path, task: &Task, local: &str) -> Result<String> {
    if !task.publish {
        return Ok(local.to_owned());
    }
    let target = format!("refs/heads/{}", task.target);
    let advertised = run(root, &["ls-remote", "--symref", "origin", "HEAD"])?;
    if !advertised
        .lines()
        .any(|line| line == format!("ref: {target}\tHEAD"))
    {
        return Err(refuse(
            "the root branch is not the default branch of origin",
        ));
    }
    // FETCH_HEAD is shared with unrelated fetches in the main checkout.
    let tracking = format!("refs/remotes/origin/{}", task.target);
    run(
        root,
        &[
            "fetch",
            "--no-tags",
            "--no-write-fetch-head",
            "origin",
            &format!("{target}:{tracking}"),
        ],
    )?;
    let tip = run(root, &["rev-parse", "--verify", &tracking])?;
    if run(root, &["merge-base", local, &tip])? != local {
        return Err(refuse("root contains unpushed or divergent commits"));
    }
    Ok(tip)
}

impl Manager {
    /// Publish only a committed task. The original checkout only ever fast-forwards.
    pub fn land(&mut self, at: &Path, check: Option<&str>) -> Result<PathBuf> {
        let dir = self.workspace(at)?;
        let parents = self.ancestors(&dir)?;
        let [root] = parents.as_slice() else {
            return Err(refuse("land requires a direct child of the root workspace"));
        };
        let data = fs::read_to_string(dir.join(".git/rift-task"))
            .map_err(|_| refuse("land requires a task started with `rift create <name>`"))?;
        let task: Task = toml::from_str(&data).map_err(|e| refuse(&e.to_string()))?;
        let lock = fs::File::options()
            .write(true)
            .create(true)
            .truncate(false)
            .open(root.join(".git/rift-land.lock"))?;
        lock.try_lock()
            .map_err(|_| refuse("another task is landing in this root"))?;

        let validate = |manager: &Self| -> Result<()> {
            if manager.workspace(root)? != *root {
                return Err(refuse("root workspace has changed"));
            }
            if !manager.list(&dir)?.is_empty() {
                return Err(refuse("land would remove child rifts"));
            }
            clean(&dir, &task.branch)?;
            clean(root, &task.target)?;
            if has_origin(root)? != task.publish {
                return Err(refuse("origin changed since task creation"));
            }
            if task.publish {
                let origin = run(&dir, &["remote", "get-url", "origin"])?;
                if run(root, &["remote", "get-url", "origin"])? != origin
                    || run(root, &["remote", "get-url", "--push", "--all", "origin"])? != origin
                {
                    return Err(refuse("expected one matching origin for fetch and push"));
                }
            }
            Ok(())
        };
        validate(self)?;
        let original = head(&dir)?;
        if original == task.start
            || run(&dir, &["merge-base", &original, &task.start])? != task.start
        {
            return Err(refuse(
                "expected new commits based on the original checkout",
            ));
        }
        let before = head(root)?;
        if run(root, &["merge-base", &before, &task.start])? != task.start {
            return Err(refuse("the root no longer contains the starting commit"));
        }
        let tip = latest(root, &task, &before)?;
        import(&dir, root, &tip)?;
        // Keep both histories. A conflict is resolved and committed in the task.
        run(
            &dir,
            &[
                "merge",
                "--ff",
                "--no-edit",
                "--no-autostash",
                "--no-overwrite-ignore",
                &tip,
            ],
        )?;
        let candidate = head(&dir)?;
        if run(&dir, &["merge-base", &candidate, &tip])? != tip {
            return Err(refuse(
                "the task does not contain the latest default branch",
            ));
        }
        if let Some(command) = check {
            let result = Command::new("sh")
                .arg("-c")
                .arg(command)
                .current_dir(&dir)
                .stdout(Stdio::from(std::io::stderr()))
                .status()?;
            if !result.success() {
                return Err(refuse("land check failed; task retained"));
            }
        }
        validate(self)?;
        if head(&dir)? != candidate || head(root)? != before {
            return Err(refuse("checkout changed during verification"));
        }
        import(root, &dir, &candidate)?;
        if task.publish && candidate != tip {
            let spec = format!("{candidate}:refs/heads/{}", task.target);
            run(root, &["push", "--no-follow-tags", "origin", &spec])?;
            eprintln!("Pushed {candidate} to origin/{}", task.target);
        }
        clean(root, &task.target)?;
        run(
            root,
            &[
                "merge",
                "--ff-only",
                "--no-autostash",
                "--no-overwrite-ignore",
                &candidate,
            ],
        )?;
        validate(self)?;
        if head(&dir)? != candidate || head(root)? != candidate {
            return Err(refuse("checkout changed during landing; task retained"));
        }
        eprintln!(
            "Landed {candidate} on {} in {}",
            task.target,
            root.display()
        );
        self.remove(&dir)?;
        Ok(root.clone())
    }
}

use crate::config::Config;
use crate::newest::{self, Newest, Running};
use crate::{Error, Manager, Result, filter, git};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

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

pub(super) fn run(dir: &Path, args: &[&str]) -> Result<String> {
    let result = Command::new("git")
        .current_dir(dir)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_COMMON_DIR")
        // Looking at the root must not be in the way of others who use it.
        .env("GIT_OPTIONAL_LOCKS", "0")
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

pub(super) fn branch(dir: &Path) -> Result<String> {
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

/// What the checkout has beside its commit, as Git's paths with their state.
fn changes(dir: &Path) -> Result<Vec<String>> {
    let args = ["status", "--porcelain", "-z", "--no-renames"];
    let untracked = ["--untracked-files=normal", "--ignore-submodules=none"];
    let changes = run(dir, &[&args[..], &untracked].concat())?;
    let changes = changes.split('\0').filter(|change| !change.is_empty());
    Ok(changes.map(str::to_owned).collect())
}

/// Git works where its files say, and a copy has those from its source. So this
/// comes before anything that writes to the copy.
pub(super) fn check_independent(dir: &Path) -> Result<()> {
    let git_dir = dir.join(".git");
    let args = ["rev-parse", "--path-format=absolute", "--show-toplevel"];
    let directories = ["--absolute-git-dir", "--git-common-dir"];
    let found = run(dir, &[&args[..], &directories].concat())?;
    if !found.lines().map(Path::new).eq([dir, &git_dir, &git_dir])
        || fs::canonicalize(&git_dir)? != git_dir
    {
        return Err(refuse(
            "a copy of this repository would work on its files; see core.worktree and .git",
        ));
    }
    for entry in walkdir::WalkDir::new(&git_dir) {
        let entry = entry?;
        if entry.path_is_symlink() && !entry.path().starts_with(git_dir.join("hooks")) {
            let name = entry.path().strip_prefix(dir).unwrap_or(entry.path());
            return Err(refuse(&format!("{} is a symbolic link", name.display())));
        }
    }
    Ok(())
}

fn at_branch(dir: &Path, expected: &str) -> Result<()> {
    if !git::check_source(dir)?.is_repository()
        || fs::canonicalize(run(dir, &["rev-parse", "--show-toplevel"])?)? != dir
        || branch(dir)? != expected
    {
        return Err(refuse(&format!(
            "expected branch {expected} in {}",
            dir.display()
        )));
    }
    Ok(())
}

fn clean(dir: &Path, expected: &str) -> Result<()> {
    at_branch(dir, expected)?;
    if !changes(dir)?.is_empty() {
        return Err(refuse(&format!("uncommitted changes in {}", dir.display())));
    }
    Ok(())
}

/// A task starts from a commit, so the root must have no other changes, except
/// new artifacts if the task does not get them.
pub(super) fn check_root(root: &Path, without_artifacts: bool) -> Result<()> {
    at_branch(root, &branch(root)?)?;
    let is_artifact = |change: &String| {
        without_artifacts
            && change
                .strip_prefix("?? ")
                .is_some_and(|path| filter::is_artifact(Path::new(path)))
    };
    if !changes(root)?.iter().all(is_artifact) {
        return Err(refuse(&format!(
            "uncommitted changes in {}",
            root.display()
        )));
    }
    Ok(())
}

/// Whether somebody chose already which files are checked out here.
pub(super) fn is_sparse(root: &Path) -> Result<bool> {
    let sparse = ["config", "--type=bool", "--default=false", "--get"];
    Ok(run(root, &[&sparse[..], &["core.sparseCheckout"]].concat())? == "true")
}

/// Which newer commit the task gets, and what to tell the user about it.
fn choose(dir: &Path, target: &str, here: &str, newest: &Newest) -> (Option<String>, String) {
    let stay = |reason: &str| {
        let note = format!("{reason}; the task starts from the main checkout's commit");
        (None, note)
    };
    let (branch, label, problem) = match newest {
        Newest::Root(None) => return (None, String::new()),
        Newest::Root(Some(reason)) => return stay(reason),
        Newest::Remote {
            branch,
            label,
            problem,
            ..
        } => (branch, label, problem),
    };
    // Somebody may have switched the root after the fetch began.
    if target != branch {
        return stay(&newest::elsewhere(target, branch));
    }
    let count = |from: &str, to: &str| {
        let range = format!("{from}..{to}");
        run(dir, &["rev-list", "--count", &range]).map(|count| count.parse().unwrap_or(0))
    };
    let tracking = format!("refs/remotes/{label}");
    // The copy's own record belongs to the same moment as its other branches.
    let found = run(dir, &["rev-parse", "--verify", &tracking])
        .and_then(|tip| Ok((count(&tip, here)?, count(here, &tip)?, tip)));
    let (own, new, tip): (u64, u64, String) = match found {
        Ok(found) => found,
        Err(_) => return stay(&format!("the history of {label} could not be read")),
    };
    if own > 0 {
        return stay(&format!(
            "the main checkout has commits that {label} lacks ({own})"
        ));
    }
    let known = problem
        .as_ref()
        .map(|problem| format!("{problem}; the task starts from the last known {label}"));
    if new == 0 {
        return (None, known.unwrap_or_default());
    }
    let from = known.unwrap_or_else(|| format!("the task starts from the newest {label}"));
    let commits = if new == 1 { "commit" } else { "commits" };
    let note = format!("{from}, {new} {commits} after the main checkout");
    (Some(tip), note)
}

/// How long the files of a newer commit may take. A partial clone gets them from
/// the remote only now, and a filter may have reasons of its own to wait.
fn patience(dir: &Path) -> Duration {
    let partial = ["config", "--get-regexp", r"^remote\..*\.promisor$"];
    Duration::from_secs(if run(dir, &partial).is_ok() { 5 } else { 60 })
}

/// Makes `dir` what `commit` says, and nothing else.
fn check_out(dir: &Path, commit: &str) -> Result<()> {
    let mut reset = newest::git_with_remote(dir);
    // Nobody reads what a filter may write there, however much it is.
    reset.stderr(Stdio::null());
    reset.args(["reset", "--quiet", "--hard", commit]);
    let deadline = Instant::now() + patience(dir);
    if Running::start(reset)?.succeeds_by(deadline) != Some(true) {
        return Err(refuse(&format!("{commit} could not be checked out")));
    }
    run(dir, &["clean", "--quiet", "-ffd"])?;
    if !changes(dir)?.is_empty() {
        return Err(refuse(&format!("{commit} does not check out cleanly")));
    }
    Ok(())
}

/// Which directories the next checkout leaves out.
fn set_left_out(dir: &Path, leave_out: &[PathBuf]) -> Result<()> {
    let patterns = leave_out
        .iter()
        .map(|directory| format!("!/{}/\n", directory.display()))
        .collect::<String>();
    fs::write(
        dir.join(".git/info/sparse-checkout"),
        format!("/*\n{patterns}"),
    )?;
    run(dir, &["config", "core.sparseCheckoutCone", "false"])?;
    run(dir, &["config", "core.sparseCheckout", "true"])?;
    Ok(())
}

/// Brings the task from the root's commit to `tip`, with what `tip` itself says
/// about tasks. Returns that, if the project's settings count.
fn advance(dir: &Path, tip: &str, settings: Option<Settings>) -> Result<Option<Config>> {
    check_out(dir, tip)?;
    let Some(settings) = settings else {
        return Ok(None);
    };
    let config = Config::load(dir)?;
    if settings
        .leave_out
        .is_some_and(|before| before != config.leave_out())
    {
        set_left_out(dir, config.leave_out())?;
        check_out(dir, tip)?;
        // The copy may have ignored files in there, from the root. A path that
        // leads elsewhere through a symbolic link stays.
        for directory in config.leave_out() {
            let directory = dir.join(directory);
            if directory.is_dir() && fs::canonicalize(&directory)? == directory {
                fs::remove_dir_all(directory)?;
            }
        }
    }
    Ok(Some(config))
}

/// What the root's `.rift.toml` says, where it counts.
#[derive(Clone, Copy)]
pub(super) struct Settings<'a> {
    /// Nothing if the root is a sparse checkout with its own choice.
    pub leave_out: Option<&'a [PathBuf]>,
}

pub(super) struct Started {
    /// The settings of the commit, if that is not the root's.
    pub config: Option<Config>,
    /// One line for the user, or nothing.
    pub note: String,
}

/// `dir` is a copy of a root that was clean before, without what `settings`
/// leave out.
pub(super) fn start(
    dir: &Path,
    name: &str,
    settings: Option<Settings>,
    shares_objects: bool,
    newest: &Newest,
) -> Result<Started> {
    let mut task = Task {
        branch: name.to_owned(),
        target: branch(dir)?,
        start: head(dir)?,
        // A clone may have another remote only. Then `land` refuses.
        publish: run(dir, &["remote"])?.lines().any(|name| name == "origin"),
    };
    let leave_out = settings.and_then(|settings| settings.leave_out);
    let leave_out = leave_out.unwrap_or_default();
    if !leave_out.is_empty() {
        set_left_out(dir, leave_out)?;
    }
    if shares_objects {
        // Tidying up is for the root. Here it would write all objects again,
        // instead of sharing the root's files.
        run(dir, &["config", "maintenance.auto", "false"])?;
    }
    // This also marks in the index what is left out.
    run(dir, &["switch", "--no-track", "-c", name])?;
    let (tip, mut note) = choose(dir, &task.target, &task.start, newest);
    let mut moved = false;
    let mut config = None;
    if let Some(tip) = tip {
        match advance(dir, &tip, settings) {
            Ok(found) => {
                // As in a root that somebody has just updated.
                let target = format!("refs/heads/{}", task.target);
                run(dir, &["update-ref", &target, &tip])?;
                task.start = tip;
                moved = true;
                config = found;
            }
            Err(error) => {
                let error = error.to_string();
                let reason = error.lines().next().unwrap_or_default();
                note = format!(
                    "the newest commit cannot be used ({reason}); the task starts from the main checkout's commit"
                );
                // Nobody else is in the copy: that lock is from the attempt.
                let _ = fs::remove_file(dir.join(".git/index.lock"));
                if settings.is_some_and(|settings| settings.leave_out.is_some()) && is_sparse(dir)?
                {
                    set_left_out(dir, leave_out)?;
                }
                run(dir, &["reset", "--quiet", "--hard", &task.start])?;
            }
        }
    }
    if !moved && !changes(dir)?.is_empty() {
        // Somebody committed or pulled in the root while it was copied: some
        // files are older or newer than the commit.
        run(dir, &["reset", "--quiet", "--hard"])?;
        run(dir, &["clean", "--quiet", "-ffd"])?;
    }
    clean(dir, name)?;
    let data = toml::to_string(&task).map_err(|e| refuse(&e.to_string()))?;
    fs::write(dir.join(".git/rift-task"), data)?;
    Ok(Started { config, note })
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
            if task.publish && newest::remote(root) != "origin" {
                return Err(refuse(
                    "land publishes to origin, but `git config rift.remote` names another remote",
                ));
            }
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
        let tip = latest(root, &task, &before)?;
        // The task may have started from a newer commit than the root's.
        if run(root, &["merge-base", &tip, &task.start])? != task.start {
            return Err(refuse(
                "the default branch no longer contains the starting commit",
            ));
        }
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

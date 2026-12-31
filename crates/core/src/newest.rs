//! New tasks start from the newest default branch, also where nobody has
//! updated the root for days. The remote is asked while the files are copied,
//! so that this costs little time. In the root only Git's own record of the
//! remote branch changes (`refs/remotes/`), as with any `git fetch`: its files
//! and branches are what others work with, and copy at this moment.

use crate::task::{branch, run};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// How long a task may wait for the remote, counted from the start of the copy.
const PATIENCE: Duration = Duration::from_secs(5);

/// Give up on a connection that stands still, instead of waiting for it.
pub(crate) const NO_STALLING: [&str; 4] =
    ["-c", "http.lowSpeedLimit=1000", "-c", "http.lowSpeedTime=5"];

/// Where a task is to start.
pub(crate) enum Newest {
    /// At the root's commit. The reason is for the user, if there is one.
    Root(Option<String>),
    /// At the commit that the copy has for this branch of the remote.
    Remote {
        /// Its name in the root, such as `main`.
        branch: String,
        /// Its name for the user, such as `origin/main`.
        label: String,
        /// Why that commit may not be the newest one.
        problem: Option<String>,
        /// Whether the root got new objects.
        changed: bool,
    },
}

pub(crate) struct Fetch {
    root: PathBuf,
    branch: String,
    label: String,
    known: Option<String>,
    child: Child,
    started: Instant,
}

/// The remote's branch as Git recorded it last.
fn recorded(dir: &Path, label: &str) -> Option<String> {
    let name = format!("refs/remotes/{label}");
    run(dir, &["rev-parse", "--verify", "--quiet", &name]).ok()
}

/// Asks the remote for its newest commits, without waiting for them.
pub(crate) fn fetch(root: &Path) -> Result<Fetch, Newest> {
    let stay = |reason: String| Err(Newest::Root(Some(reason)));
    let Ok(remotes) = run(root, &["remote"]) else {
        return Err(Newest::Root(None));
    };
    if remotes.is_empty() {
        return Err(Newest::Root(None));
    }
    let remote =
        run(root, &["config", "--get", "rift.remote"]).unwrap_or_else(|_| "origin".to_owned());
    if !remotes.lines().any(|name| name == remote) {
        return stay(format!(
            "there is no remote {remote}; name the right one with `git config rift.remote NAME` in the main checkout"
        ));
    }
    let Ok(branch) = branch(root) else {
        return Err(Newest::Root(None));
    };
    // What the remote called its default branch when it was cloned.
    let head = format!("refs/remotes/{remote}/HEAD");
    let default = run(root, &["symbolic-ref", "--quiet", &head]).ok();
    let default = default
        .as_deref()
        .and_then(|name| name.strip_prefix(&format!("refs/remotes/{remote}/")));
    if let Some(default) = default.filter(|default| *default != branch) {
        return stay(format!(
            "the main checkout is on {branch}, not on {default}"
        ));
    }
    let label = format!("{remote}/{branch}");
    let known = recorded(root, &label);
    let mut command = Command::new("git");
    command
        .current_dir(root)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_COMMON_DIR")
        // Nobody sits here to answer a question.
        .env("GIT_TERMINAL_PROMPT", "0")
        .env_remove("GIT_ASKPASS")
        .env_remove("SSH_ASKPASS")
        .args(["-c", "core.askPass="])
        .args(NO_STALLING)
        // Others may record the same branch at the same moment.
        .args(["-c", "core.filesRefLockTimeout=2000"])
        .args(["fetch", "--quiet", "--no-tags", "--no-write-fetch-head"])
        .args(["--no-recurse-submodules", "--no-auto-maintenance"])
        .arg(&remote)
        .arg(format!("+refs/heads/{branch}:refs/remotes/{label}"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    end_with_us(&mut command);
    match command.spawn() {
        Ok(child) => Ok(Fetch {
            root: root.to_owned(),
            branch,
            label,
            known,
            child,
            started: Instant::now(),
        }),
        Err(error) => stay(format!("Git did not start: {error}")),
    }
}

impl Fetch {
    /// Waits for the rest of the answer, if [`PATIENCE`] allows.
    pub(crate) fn finish(mut self) -> Newest {
        let status = loop {
            match self.child.try_wait() {
                Ok(None) if self.started.elapsed() < PATIENCE => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Ok(status) => break status,
                Err(_) => break None,
            }
        };
        let recorded = recorded(&self.root, &self.label);
        let changed = recorded != self.known;
        // If the record changed meanwhile, somebody else's fetch was quicker,
        // and Git refused to write over it. That one is as new.
        let problem = match status {
            _ if changed => None,
            Some(status) if status.success() => None,
            Some(_) => {
                let reason = self.complaint();
                Some(format!("{} could not be fetched ({reason})", self.label))
            }
            None => Some(format!(
                "{} did not answer within {} s",
                self.label,
                PATIENCE.as_secs()
            )),
        };
        match recorded {
            None => Newest::Root(problem),
            Some(_) => Newest::Remote {
                branch: std::mem::take(&mut self.branch),
                label: std::mem::take(&mut self.label),
                problem,
                changed,
            },
        }
    }

    /// The last thing Git said, for a process that has ended.
    fn complaint(&mut self) -> String {
        let mut said = String::new();
        if let Some(mut stderr) = self.child.stderr.take() {
            let _ = std::io::Read::read_to_string(&mut stderr, &mut said);
        }
        let last = said.lines().rev().find(|line| !line.trim().is_empty());
        last.unwrap_or("Git gave no reason").trim().to_owned()
    }
}

impl Drop for Fetch {
    /// Nothing goes on after the task exists, or could not be created.
    fn drop(&mut self) {
        if !matches!(self.child.try_wait(), Ok(None)) {
            return;
        }
        #[cfg(unix)]
        // SAFETY: the child is not reaped yet, so this is still its group.
        unsafe {
            // With this signal Git removes its unfinished files and locks.
            libc::kill(-(self.child.id() as libc::pid_t), libc::SIGTERM);
        }
        #[cfg(not(unix))]
        let _ = self.child.kill();
    }
}

/// Git starts helpers, which a group of its own ends together with it.
fn end_with_us(command: &mut Command) {
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(command, 0);
    #[cfg(target_os = "linux")]
    // SAFETY: between fork and exec it only sets a flag of the new process.
    unsafe {
        std::os::unix::process::CommandExt::pre_exec(command, || {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
            Ok(())
        });
    }
    #[cfg(not(unix))]
    let _ = command;
}

/// New commits come in small files. Git tidies them up after a fetch when there
/// are many, in the background. The fetch above leaves that out: it would go on
/// with this program's priority, while the root is copied.
pub(crate) fn tidy(root: &Path) {
    let auto = ["config", "--type=bool", "--get", "maintenance.auto"];
    if run(root, &auto).is_ok_and(|value| value == "false") {
        return;
    }
    crate::priority::restore();
    let _ = Command::new("git")
        .current_dir(root)
        .env_remove("GIT_DIR")
        .args(["-c", "gc.autoDetach=true", "gc", "--auto", "--quiet"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

//! New tasks start from the newest default branch, also where nobody has
//! updated the root for days. The remote is asked while the files are copied,
//! so that this costs little time. In the root only Git's own record of the
//! remote branch changes (`refs/remotes/`): its files and branches are what
//! others work with, and copy at this moment.

use crate::task::{branch, run};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// How long a task may wait for the remote, counted from the start of the copy.
const PATIENCE: Duration = Duration::from_secs(5);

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
    remote: String,
    branch: String,
    known: Option<String>,
    fetch: Running,
    /// Asks which branch is the default one, if Git has not recorded it.
    ask: Option<Running>,
    started: Instant,
}

/// The remote that new work comes from and goes to: a setting of the clone.
pub(crate) fn remote(dir: &Path) -> String {
    run(dir, &["config", "--get", "rift.remote"]).unwrap_or_else(|_| "origin".to_owned())
}

/// What the remote called its default branch when Git last asked for it.
fn default_branch(dir: &Path, remote: &str) -> Option<String> {
    let start = format!("refs/remotes/{remote}/");
    let head = run(dir, &["symbolic-ref", "--quiet", &format!("{start}HEAD")]).ok()?;
    Some(head.strip_prefix(&start)?.to_owned())
}

/// The branch in what `git ls-remote --symref REMOTE HEAD` prints.
fn advertised_branch(answer: &str) -> Option<String> {
    let mut lines = answer.lines();
    let name = lines.find_map(|line| line.strip_prefix("ref: ")?.strip_suffix("\tHEAD"))?;
    Some(name.strip_prefix("refs/heads/")?.to_owned())
}

/// The remote's branch as Git recorded it last.
fn recorded(dir: &Path, label: &str) -> Option<String> {
    let name = format!("refs/remotes/{label}");
    run(dir, &["rev-parse", "--verify", "--quiet", &name]).ok()
}

/// The reason for a root that is not on the default branch.
pub(crate) fn elsewhere(branch: &str, default: &str) -> String {
    format!("the main checkout is on {branch}, not on {default}")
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
    let remote = remote(root);
    if !remotes.lines().any(|name| name == remote) {
        return stay(format!(
            "there is no remote {remote}; name the right one with `git config rift.remote NAME` in the main checkout"
        ));
    }
    let Ok(branch) = branch(root) else {
        return Err(Newest::Root(None));
    };
    let default = default_branch(root, &remote);
    if let Some(default) = default.as_ref().filter(|default| **default != branch) {
        return stay(elsewhere(&branch, default));
    }
    let label = format!("{remote}/{branch}");
    let known = recorded(root, &label);
    let mut fetch = git_with_remote(root);
    fetch
        // Others may record the same branch at the same moment.
        .args(["-c", "core.filesRefLockTimeout=2000"])
        .args(["fetch", "--quiet", "--no-tags", "--no-write-fetch-head"])
        .args(["--no-recurse-submodules", "--no-auto-maintenance"])
        // Only the ref below: the clone's settings may name branches of ours.
        .args(["--refmap=", "--no-prune"])
        .arg(&remote)
        .arg(format!("+refs/heads/{branch}:refs/remotes/{label}"));
    let mut ask = git_with_remote(root);
    ask.args(["ls-remote", "--quiet", "--symref", &remote, "HEAD"]);
    ask.stdout(Stdio::piped());
    let started = (|| {
        let ask = default.is_none().then(|| Running::start(ask)).transpose()?;
        Ok::<_, std::io::Error>((Running::start(fetch)?, ask))
    })();
    match started {
        Ok((fetch, ask)) => Ok(Fetch {
            root: root.to_owned(),
            remote,
            branch,
            known,
            fetch,
            ask,
            started: Instant::now(),
        }),
        Err(error) => stay(format!("Git did not start: {error}")),
    }
}

impl Fetch {
    /// Waits for the rest of the answer, if [`PATIENCE`] allows.
    pub(crate) fn finish(mut self) -> Newest {
        let deadline = self.started + PATIENCE;
        let label = format!("{}/{}", self.remote, self.branch);
        let fetched = self.fetch.succeeds_by(deadline);
        let advertised = self.ask.as_mut().and_then(|ask| {
            ask.succeeds_by(deadline)?;
            advertised_branch(&ask.answer())
        });
        let recorded = recorded(&self.root, &label);
        let changed = recorded != self.known;
        // If the record changed meanwhile, somebody else's fetch was quicker,
        // and Git refused to write over it. That one is as new.
        let problem = match fetched {
            _ if changed => None,
            Some(true) => None,
            Some(false) => {
                let reason = self.fetch.complaint();
                Some(format!("{label} could not be fetched ({reason})"))
            }
            None => Some(format!(
                "{label} did not answer within {} s",
                PATIENCE.as_secs()
            )),
        };
        if let Some(default) = &advertised {
            // As `git clone` does, so that the next task need not ask again.
            let start = format!("refs/remotes/{}/", self.remote);
            let (head, name) = (format!("{start}HEAD"), format!("{start}{default}"));
            let _ = run(&self.root, &["symbolic-ref", &head, &name]);
        }
        match advertised.or_else(|| default_branch(&self.root, &self.remote)) {
            Some(default) if default != self.branch => {
                Newest::Root(Some(elsewhere(&self.branch, &default)))
            }
            None => Newest::Root(Some(problem.unwrap_or_else(|| {
                format!("{} did not name its default branch", self.remote)
            }))),
            Some(_) if recorded.is_none() => Newest::Root(problem),
            Some(_) => Newest::Remote {
                branch: self.branch,
                label,
                problem,
                changed,
            },
        }
    }
}

/// Git for work that may need the remote: here nobody answers a question.
pub(crate) fn git_with_remote(dir: &Path) -> Command {
    let mut command = Command::new("git");
    command
        .current_dir(dir)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_COMMON_DIR")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env_remove("GIT_ASKPASS")
        .env_remove("SSH_ASKPASS")
        .args(["-c", "core.askPass="])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    command
}

/// A process that ends together with its helpers when this value goes away,
/// unless it succeeded. Until then its process group is certainly its own.
pub(crate) struct Running {
    child: Child,
    succeeded: Option<bool>,
}

impl Running {
    pub(crate) fn start(mut command: Command) -> std::io::Result<Self> {
        end_with_us(&mut command);
        let child = command.spawn()?;
        Ok(Self {
            child,
            succeeded: None,
        })
    }

    /// Nothing if it is not done in time.
    pub(crate) fn succeeds_by(&mut self, deadline: Instant) -> Option<bool> {
        loop {
            self.succeeded = self.result();
            if self.succeeded.is_some() || Instant::now() >= deadline {
                return self.succeeded;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Looks, but lets the system keep the process: as long as it does, nobody
    /// else gets the number of its group.
    #[cfg(unix)]
    fn result(&mut self) -> Option<bool> {
        // SAFETY: `info` is plain data that the call fills in. It stays zero
        // while the process runs.
        unsafe {
            let mut info: libc::siginfo_t = std::mem::zeroed();
            let how = libc::WEXITED | libc::WNOHANG | libc::WNOWAIT;
            if libc::waitid(libc::P_PID, self.child.id(), &mut info, how) != 0 {
                return Some(false);
            }
            (info.si_signo != 0).then(|| info.si_code == libc::CLD_EXITED && info.si_status() == 0)
        }
    }

    #[cfg(not(unix))]
    fn result(&mut self) -> Option<bool> {
        match self.child.try_wait() {
            Ok(status) => status.map(|status| status.success()),
            Err(_) => Some(false),
        }
    }

    fn answer(&mut self) -> String {
        self.child.stdout.take().map(until_now).unwrap_or_default()
    }

    /// The last thing it said.
    fn complaint(&mut self) -> String {
        let said = self.child.stderr.take().map(until_now).unwrap_or_default();
        let last = said.lines().rev().find(|line| !line.trim().is_empty());
        last.unwrap_or("Git gave no reason").trim().to_owned()
    }
}

/// What a process has written. A helper may still hold the pipe open, so this
/// never waits for the end of it.
#[cfg(unix)]
fn until_now(mut pipe: impl std::io::Read + std::os::fd::AsRawFd) -> String {
    let mut said = Vec::new();
    // SAFETY: it only sets a flag of a descriptor that is open here.
    unsafe { libc::fcntl(pipe.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) };
    let _ = pipe.read_to_end(&mut said);
    String::from_utf8_lossy(&said).into_owned()
}

#[cfg(not(unix))]
fn until_now(_: impl std::io::Read) -> String {
    String::new()
}

impl Drop for Running {
    fn drop(&mut self) {
        #[cfg(unix)]
        if self.succeeded != Some(true) {
            let group = -(self.child.id() as libc::pid_t);
            // With the first signal Git removes its unfinished files and locks.
            // The second one is for helpers that do not listen.
            // SAFETY: the child is not reaped yet, so this is still its group.
            unsafe { libc::kill(group, libc::SIGTERM) };
            self.succeeds_by(Instant::now() + Duration::from_secs(1));
            unsafe { libc::kill(group, libc::SIGKILL) };
            self.succeeds_by(Instant::now() + Duration::from_secs(1));
        }
        #[cfg(not(unix))]
        if self.succeeded.is_none() {
            let _ = self.child.kill();
        }
        let _ = self.child.try_wait();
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

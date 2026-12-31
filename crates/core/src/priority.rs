//! Creating a workspace takes a second or two of processor time in thousands
//! of small pieces, and on a loaded machine each piece waits for its turn. So
//! `rift create` moves into a control group with more weight, if the machine
//! has one: a systemd user service called [`GROUP`] that does nothing itself.

/// Where the process came from, while it is in the other group.
#[cfg(target_os = "linux")]
static CAME_FROM: std::sync::Mutex<Option<std::path::PathBuf>> = std::sync::Mutex::new(None);

#[cfg(target_os = "linux")]
const GROUP: &str = "app.slice/rift-create.service";

/// For the program `rift` only: it moves the whole process. Without such a
/// group nothing happens.
#[cfg(target_os = "linux")]
pub fn raise() {
    use std::fs;
    use std::path::Path;

    let root = Path::new("/sys/fs/cgroup");
    // SAFETY: these only read identifiers of this process.
    let (user, parent) = unsafe { (libc::getuid(), libc::getppid()) };
    let manager = format!("user.slice/user-{user}.slice/user@{user}.service");
    let Ok(groups) = fs::read_to_string("/proc/self/cgroup") else {
        return;
    };
    let Some(own) = groups.lines().find_map(|line| line.strip_prefix("0::/")) else {
        return;
    };
    let id = std::process::id().to_string();
    let group = root.join(manager).join(GROUP).join("cgroup.procs");
    if !group.exists() || fs::write(group, &id).is_err() {
        return;
    }
    *CAME_FROM.lock().unwrap() = Some(root.join(own).join("cgroup.procs"));
    // Whoever stops an agent ends its control group, which this is not in now.
    // SAFETY: the first call only sets a flag of this process, and the second
    // one only reads an identifier.
    let orphan = unsafe {
        libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
        libc::getppid() != parent
    };
    if orphan {
        std::process::exit(143);
    }
}

/// Back to where it came from, before anything runs that is not `rift`'s work.
#[cfg(target_os = "linux")]
pub fn restore() {
    let Some(group) = CAME_FROM.lock().unwrap().take() else {
        return;
    };
    // If that group is gone, so is whoever waits for this process.
    let _ = std::fs::write(group, std::process::id().to_string());
    // SAFETY: it only clears the flag that `raise` set.
    unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, 0) };
}

#[cfg(not(target_os = "linux"))]
pub fn raise() {}

#[cfg(not(target_os = "linux"))]
pub fn restore() {}

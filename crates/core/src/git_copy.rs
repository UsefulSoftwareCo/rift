//! Copying a `.git` directory while others fetch, commit or repack in it.
//!
//! Files copied one after another can come from before and after a change, and
//! then a branch lacks its objects without anybody noticing. So this lists the
//! directory, copies what is new in the list, and does so again until two lists
//! in a row are the same. Between those two nothing changed, and the copy is
//! what the source was at that moment. It needs no knowledge of Git's files,
//! except that a lock belongs to a process that works in the source.
//!
//! A copy for new work ([`Scope::Work`]) takes less: see [`Scope::leaves_out`].
//! It still has every object, and shares each as a hard link where it can.

use crate::{Error, Result, parallel};
use std::collections::{BTreeMap, HashMap};
use std::fs::{self, Metadata};
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

const MAX_ROUNDS: u32 = 200;
/// Longer than a filesystem's clock stands still or is behind. Two changes within that time
/// can look like one.
pub(crate) const TICK: Duration = Duration::from_millis(10);
/// Git's locks outside its refs. The last one would keep Git from ever tidying
/// up the copy.
const LOCKS: [&str; 6] = [
    "HEAD.lock",
    "config.lock",
    "index.lock",
    "packed-refs.lock",
    "shallow.lock",
    "objects/maintenance.lock",
];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Scope {
    Everything,
    Work,
}

impl Scope {
    /// Nobody would ever remove a lock from the copy. Without it, the copy is
    /// what Git finds after the process that held it has died. No ref ends in
    /// `.lock`.
    ///
    /// New work needs neither where the refs of the source once were, nor its
    /// linked worktrees, stashes and T3 Code's snapshots, nor the unfinished
    /// files of processes that write objects.
    fn leaves_out(self, path: &Path) -> bool {
        let lock = LOCKS.iter().any(|name| path == Path::new(name))
            || (path.starts_with("refs") && path.extension().is_some_and(|end| end == "lock"));
        lock || (self == Self::Work
            && (["logs", "worktrees", "t3-checkpoint-indexes"]
                .iter()
                .any(|name| path == Path::new(name))
                || path.to_str().is_some_and(leaves_out_ref)
                || is_unfinished_object(path)))
    }
}

fn leaves_out_ref(name: &str) -> bool {
    name == "refs/stash" || name == "refs/t3" || name.starts_with("refs/t3/")
}

fn is_unfinished_object(path: &Path) -> bool {
    path.starts_with("objects")
        && path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("tmp_") || name.starts_with(".tmp-"))
}

/// Git names these after their contents and never writes to them again.
fn is_object(path: &Path) -> bool {
    let Ok(path) = path.strip_prefix("objects") else {
        return false;
    };
    let hex = |text: &str| text.bytes().all(|byte| byte.is_ascii_hexdigit());
    let parts = path.iter().map(|part| part.to_str()).collect::<Vec<_>>();
    match parts[..] {
        [Some("pack"), Some(name)] => name
            .strip_prefix("pack-")
            .and_then(|name| name.split_once('.'))
            .is_some_and(|(id, kind)| hex(id) && ["pack", "idx", "rev", "bitmap"].contains(&kind)),
        [Some(start), Some(rest)] => {
            start.len() == 2 && hex(start) && [38, 62].contains(&rest.len()) && hex(rest)
        }
        _ => false,
    }
}

type Listing = BTreeMap<PathBuf, Entry>;

#[derive(Clone, Debug, PartialEq)]
struct Entry {
    kind: Kind,
    owner: (u32, u32),
    mode: u32,
}

impl Entry {
    fn is_directory(&self) -> bool {
        matches!(self.kind, Kind::Directory(_))
    }
}

#[derive(Clone, Debug, PartialEq)]
enum Kind {
    /// Its state changes with the names in it, also with one that came and went.
    Directory(FileState),
    File(FileState),
    Symlink(PathBuf),
}

/// Whether `source` has a `.git` directory of its own, which [`copy`] copies.
pub(crate) fn applies_to(source: &Path) -> bool {
    fs::symlink_metadata(source.join(".git")).is_ok_and(|metadata| metadata.is_dir())
}

/// Copies the directory `from` to `to`, which must not exist.
pub(crate) fn copy(from: &Path, to: &Path, scope: Scope) -> Result<()> {
    copy_observed(from, to, scope, None)
}

/// `step` runs between any two steps in which the source could change. With it
/// they come one after another, without it several at a time.
fn copy_observed(
    from: &Path,
    to: &Path,
    scope: Scope,
    mut step: Option<&mut dyn FnMut()>,
) -> Result<()> {
    create_in_read_only(to)?;
    let ours = owner(&fs::symlink_metadata(to)?);
    let mut copied = Listing::new();
    for _ in 0..MAX_ROUNDS {
        let start = SystemTime::now();
        let current = list(from, scope, &mut step)?;
        if just_changed(&current, start) {
            std::thread::sleep(TICK);
        } else if current == copied {
            return finish(to, ours, scope, &copied);
        } else {
            copied = update(from, to, ours, scope, copied, current, &mut step)?;
        }
    }
    Err(Error::UnsafeGit(format!(
        "{} kept changing while it was copied; try again",
        from.display()
    )))
}

/// The workspace has the mode of its source already, which may be read-only.
fn create_in_read_only(directory: &Path) -> io::Result<()> {
    let created = fs::create_dir(directory);
    let (Err(error), Some(parent)) = (&created, directory.parent()) else {
        return created;
    };
    if error.kind() != ErrorKind::PermissionDenied {
        return created;
    }
    let before = mode(&fs::metadata(parent)?);
    set_mode(parent, before | 0o300)?;
    let created = fs::create_dir(directory);
    set_mode(parent, before)?;
    created
}

/// Whether something changed so shortly before `start`, or after it, that its
/// next change might have the same time. A time in the future is a wrong clock.
fn just_changed(listing: &Listing, start: SystemTime) -> bool {
    let now = SystemTime::now();
    listing
        .values()
        .filter_map(|entry| match &entry.kind {
            Kind::Directory(state) | Kind::File(state) => state.changed(),
            Kind::Symlink(_) => None,
        })
        .any(|changed| changed + TICK >= start && changed <= now)
}

/// Has `from` itself under the empty path.
fn list(from: &Path, scope: Scope, step: &mut Option<&mut dyn FnMut()>) -> Result<Listing> {
    let mut listing = Listing::from([(PathBuf::new(), read_entry(from, false)?)]);
    let mut directories = vec![PathBuf::new()];
    while let Some(directory) = directories.pop() {
        step.iter_mut().for_each(|step| step());
        let entries = match fs::read_dir(from.join(&directory)) {
            // What goes away meanwhile makes this list differ from the next.
            Err(error) if gone(&error) && !directory.as_os_str().is_empty() => continue,
            entries => entries?,
        };
        for entry in entries {
            let entry = entry?;
            let path = directory.join(entry.file_name());
            if scope.leaves_out(&path) {
                continue;
            }
            let entry = match read_entry(&entry.path(), shares(scope, &path)) {
                Err(Error::Io(error)) if gone(&error) => continue,
                entry => entry?,
            };
            if entry.is_directory() {
                directories.push(path.clone());
            }
            // What the task then writes there would change the source.
            if scope == Scope::Work
                && matches!(entry.kind, Kind::Symlink(_))
                && !path.starts_with("hooks")
            {
                return Err(Error::UnsafeGit(format!(
                    "{} is a symbolic link",
                    from.join(path).display()
                )));
            }
            listing.insert(path, entry);
        }
    }
    Ok(listing)
}

/// Whether the copy has a hard link to the source's file. A filesystem that
/// clones files has no use for that on macOS.
fn shares(scope: Scope, path: &Path) -> bool {
    cfg!(target_os = "linux") && scope == Scope::Work && is_object(path)
}

/// Another link to a shared file changes its change time, not the file.
fn read_entry(path: &Path, shared: bool) -> Result<Entry> {
    let metadata = fs::symlink_metadata(path)?;
    let file_type = metadata.file_type();
    let kind = if file_type.is_dir() {
        Kind::Directory(FileState::of(&metadata))
    } else if file_type.is_file() {
        let state = FileState::of(&metadata);
        Kind::File(if shared {
            state.without_change_time()
        } else {
            state
        })
    } else if file_type.is_symlink() {
        Kind::Symlink(fs::read_link(path)?)
    } else {
        return Err(Error::UnsupportedEntry(path.to_path_buf()));
    };
    Ok(Entry {
        kind,
        owner: owner(&metadata),
        mode: mode(&metadata),
    })
}

/// Turns the copy of `copied` into one of `wanted`. Returns what it holds now:
/// all of `wanted`, except what the source no longer had.
fn update(
    from: &Path,
    to: &Path,
    ours: (u32, u32),
    scope: Scope,
    copied: Listing,
    mut wanted: Listing,
    step: &mut Option<&mut dyn FnMut()>,
) -> Result<Listing> {
    // Children sort after their parents.
    for (path, old) in copied.iter().rev() {
        let new = wanted.get(path);
        let destination = to.join(path);
        if old.is_directory() {
            if !new.is_some_and(Entry::is_directory) {
                fs::remove_dir(destination)?;
            }
        } else if new != Some(old) {
            fs::remove_file(destination)?;
        }
    }
    let vanished = Mutex::new(Vec::new());
    // False if the source no longer has it.
    let copy_one = |path: &PathBuf, new: &Entry| -> Result<bool> {
        let (source, destination) = (from.join(path), to.join(path));
        // Some filesystems and owners allow no link: then it is a copy.
        if shares(scope, path) && fs::hard_link(&source, &destination).is_ok() {
            return Ok(true);
        }
        if let Err(error) = copy_file(&source, &destination) {
            let source_is_gone =
                gone(&error) && fs::symlink_metadata(&source).is_err_and(|e| gone(&e));
            if !source_is_gone {
                return Err(error.into());
            }
            match fs::remove_file(&destination) {
                Err(error) if !gone(&error) => return Err(error.into()),
                _ => {}
            }
            vanished.lock().unwrap().push(path.clone());
            return Ok(false);
        }
        set_owner(&destination, ours, new.owner)?;
        Ok(true)
    };
    let mut objects = Vec::new();
    // Hard links to one file stay that.
    let mut links = HashMap::new();
    for (path, new) in &wanted {
        let old = copied.get(path);
        let inode = match &new.kind {
            Kind::File(state) => state.inode(),
            _ => None,
        };
        if old == Some(new) {
            inode.map(|inode| links.insert(inode, path));
            continue;
        }
        let (source, destination) = (from.join(path), to.join(path));
        match &new.kind {
            Kind::Directory(_) => {
                // The first one is there already.
                if !old.is_some_and(Entry::is_directory) && !path.as_os_str().is_empty() {
                    fs::create_dir(&destination)?;
                }
                // `finish` sets the rest.
                continue;
            }
            Kind::File(_) => {
                if shares(scope, path) && step.is_none() {
                    objects.push((path, new));
                    continue;
                }
                step.iter_mut().for_each(|step| step());
                if let Some(twin) = inode.and_then(|inode| links.get(&inode)) {
                    fs::hard_link(to.join(twin), &destination)?;
                } else if copy_one(path, new)? {
                    inode.map(|inode| links.insert(inode, path));
                }
            }
            Kind::Symlink(target) => {
                copy_symlink(target, &source, &destination)?;
                set_owner(&destination, ours, new.owner)?;
            }
        }
    }
    parallel::each(&objects, |(path, new)| copy_one(path, new).map(drop))?;
    drop(objects);
    for path in vanished.into_inner().unwrap() {
        wanted.remove(&path);
    }
    Ok(wanted)
}

/// Directories last, because one may be read-only.
fn finish(to: &Path, ours: (u32, u32), scope: Scope, copied: &Listing) -> Result<()> {
    if scope == Scope::Work {
        leave_out_packed_refs(&to.join("packed-refs"))?;
    }
    for (path, entry) in copied.iter().rev() {
        if entry.is_directory() {
            let path = to.join(path);
            set_owner(&path, ours, entry.owner)?;
            if mode(&fs::symlink_metadata(&path)?) != entry.mode {
                set_mode(&path, entry.mode)?;
            }
        }
    }
    Ok(())
}

/// A line names an object and its ref. One that starts with `^` belongs to the
/// ref before it.
fn leave_out_packed_refs(path: &Path) -> io::Result<()> {
    let refs = match fs::read(path) {
        Err(error) if gone(&error) => return Ok(()),
        refs => refs?,
    };
    let mut leaves_out = false;
    let kept = refs
        .split_inclusive(|byte| *byte == b'\n')
        .filter(|line| {
            if !line.starts_with(b"^") {
                leaves_out = std::str::from_utf8(line)
                    .ok()
                    .and_then(|line| line.trim_end().split_once(' '))
                    .is_some_and(|(_, name)| leaves_out_ref(name));
            }
            !leaves_out
        })
        .collect::<Vec<_>>()
        .concat();
    if kept.len() != refs.len() {
        fs::write(path, kept)?;
    }
    Ok(())
}

fn gone(error: &io::Error) -> bool {
    error.kind() == ErrorKind::NotFound
}

/// `fs::copy` shares the blocks where the filesystem can.
fn copy_file(from: &Path, to: &Path) -> io::Result<()> {
    fs::copy(from, to)?;
    // Git compares the time of its index with those of the files. A clone on
    // macOS has the time already.
    #[cfg(all(unix, not(target_os = "macos")))]
    fs::File::open(to)?.set_modified(fs::symlink_metadata(from)?.modified()?)?;
    Ok(())
}

#[cfg(unix)]
mod platform {
    use super::*;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    #[derive(Clone, Debug, PartialEq)]
    pub(super) struct FileState([i64; 7]);

    impl FileState {
        pub(super) fn of(metadata: &Metadata) -> Self {
            Self([
                metadata.dev() as i64,
                metadata.ino() as i64,
                metadata.size() as i64,
                metadata.mtime(),
                metadata.mtime_nsec(),
                metadata.ctime(),
                metadata.ctime_nsec(),
            ])
        }

        pub(super) fn without_change_time(mut self) -> Self {
            self.0.copy_within(3..5, 5);
            self
        }

        pub(super) fn inode(&self) -> Option<(i64, i64)> {
            Some((self.0[0], self.0[1]))
        }

        pub(super) fn changed(&self) -> Option<SystemTime> {
            let [.., seconds, nanoseconds] = self.0;
            let since_epoch = Duration::new(seconds.try_into().ok()?, nanoseconds as u32);
            Some(SystemTime::UNIX_EPOCH + since_epoch)
        }
    }

    pub(super) fn owner(metadata: &Metadata) -> (u32, u32) {
        (metadata.uid(), metadata.gid())
    }

    pub(super) fn mode(metadata: &Metadata) -> u32 {
        metadata.mode()
    }

    pub(super) fn set_owner(path: &Path, ours: (u32, u32), owner: (u32, u32)) -> io::Result<()> {
        if ours == owner {
            return Ok(());
        }
        std::os::unix::fs::lchown(path, Some(owner.0), Some(owner.1))
    }

    pub(super) fn set_mode(path: &Path, mode: u32) -> io::Result<()> {
        fs::set_permissions(path, fs::Permissions::from_mode(mode))
    }

    pub(super) fn copy_symlink(target: &Path, _from: &Path, to: &Path) -> io::Result<()> {
        std::os::unix::fs::symlink(target, to)
    }
}

#[cfg(not(unix))]
mod platform {
    use super::*;

    #[derive(Clone, Debug, PartialEq)]
    pub(super) struct FileState(u64, Option<SystemTime>);

    impl FileState {
        pub(super) fn of(metadata: &Metadata) -> Self {
            Self(metadata.len(), metadata.modified().ok())
        }

        pub(super) fn without_change_time(self) -> Self {
            self
        }

        pub(super) fn inode(&self) -> Option<(i64, i64)> {
            None
        }

        pub(super) fn changed(&self) -> Option<SystemTime> {
            self.1
        }
    }

    pub(super) fn owner(_: &Metadata) -> (u32, u32) {
        (0, 0)
    }

    pub(super) fn mode(_: &Metadata) -> u32 {
        0
    }

    pub(super) fn set_owner(_: &Path, _: (u32, u32), _: (u32, u32)) -> io::Result<()> {
        Ok(())
    }

    pub(super) fn set_mode(_: &Path, _: u32) -> io::Result<()> {
        Ok(())
    }

    pub(super) fn copy_symlink(target: &Path, from: &Path, to: &Path) -> io::Result<()> {
        #[cfg(windows)]
        return if fs::metadata(from).is_ok_and(|metadata| metadata.is_dir()) {
            std::os::windows::fs::symlink_dir(target, to)
        } else {
            std::os::windows::fs::symlink_file(target, to)
        };
        #[cfg(not(windows))]
        {
            let _ = (target, from, to);
            Err(ErrorKind::Unsupported.into())
        }
    }
}

use platform::{FileState, copy_symlink, mode, owner, set_mode, set_owner};

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::process::Command;
    use tempfile::TempDir;

    fn git(dir: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(["-c", "gc.auto=0", "-c", "maintenance.auto=false"])
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }

    fn commit(dir: &Path, text: &str) {
        fs::write(dir.join("file.txt"), text).unwrap();
        git(dir, &["add", "file.txt"]);
        git(dir, &["commit", "-qm", text]);
    }

    /// A repository with loose refs only, a loose and a packed commit, an
    /// object that only the index names, one that only a tag names, and names
    /// that look like Git's own.
    fn repository(temp: &TempDir) -> PathBuf {
        let source = temp.path().join("original");
        fs::create_dir(&source).unwrap();
        git(&source, &["init", "-q", "-b", "main", "--template="]);
        commit(&source, "one");
        fs::write(source.join("staged.txt"), "staged").unwrap();
        git(&source, &["add", "staged.txt"]);
        git(&source, &["tag", "-a", "-m", "only here", "note"]);
        git(&source, &["repack", "-dq"]);
        commit(&source, "two");
        fs::write(source.join("staged.txt"), "staged later").unwrap();
        git(&source, &["add", "staged.txt"]);
        for branch in ["gc.pid", "objects/tmp_x", "objects/pack", "build/x"] {
            git(&source, &["branch", branch]);
        }
        let git_dir = source.join(".git");
        fs::create_dir(git_dir.join("hooks")).unwrap();
        fs::write(git_dir.join("hooks/deps.lock"), "mine").unwrap();
        std::os::unix::fs::symlink("deps.lock", git_dir.join("hooks/link")).unwrap();
        fs::hard_link(git_dir.join("hooks/deps.lock"), git_dir.join("hooks/hard")).unwrap();
        std::os::unix::fs::symlink("nowhere", git_dir.join("hooks/dangling")).unwrap();
        source
    }

    /// Paths, modes and contents.
    fn contents(git_dir: &Path, scope: Scope) -> BTreeMap<PathBuf, (u32, Vec<u8>)> {
        list(git_dir, scope, &mut None)
            .unwrap()
            .into_iter()
            .map(|(path, entry)| {
                let bytes = match entry.kind {
                    Kind::Directory(_) => Vec::new(),
                    Kind::File(_) => fs::read(git_dir.join(&path)).unwrap(),
                    Kind::Symlink(target) => target.to_str().unwrap().into(),
                };
                (path, (entry.mode, bytes))
            })
            .collect()
    }

    /// Others change the source at every possible moment of the copy.
    #[test]
    fn copy_is_one_state_of_a_repository_that_changes_meanwhile() {
        type Work = fn(&Path);
        let works: [(&str, Work); 4] = [
            ("commit", |dir| commit(dir, "meanwhile")),
            ("gc", |dir| drop(git(dir, &["gc", "-q"]))),
            ("object moves from the pack to a loose one", |dir| {
                git(dir, &["repack", "-dq"]);
                git(dir, &["reset", "-q", "--hard"]);
                git(dir, &["repack", "-Adq"]);
            }),
            ("tag goes, with its object", |dir| {
                git(dir, &["tag", "-d", "note"]);
                git(dir, &["repack", "-adq"]);
                git(dir, &["prune-packed"]);
            }),
        ];
        let temp = TempDir::new().unwrap();
        let original = repository(&temp).join(".git");
        for ((name, work), scope) in works
            .into_iter()
            .flat_map(|work| [(work, Scope::Everything), (work, Scope::Work)])
        {
            for at in 1.. {
                let round = TempDir::new_in(temp.path()).unwrap();
                let source = round.path().join("source");
                let target = round.path().join("target");
                fs::create_dir(&source).unwrap();
                fs::create_dir(&target).unwrap();
                copy(&original, &source.join(".git"), Scope::Everything).unwrap();
                let before = contents(&source.join(".git"), scope);

                let mut steps = 0;
                copy_observed(
                    &source.join(".git"),
                    &target.join(".git"),
                    scope,
                    Some(&mut || {
                        steps += 1;
                        if steps == at {
                            work(&source);
                        }
                    }),
                )
                .unwrap_or_else(|error| panic!("{name} at step {at}: {error}"));

                let copied = contents(&target.join(".git"), scope);
                assert!(
                    copied == before || copied == contents(&source.join(".git"), scope),
                    "{name}, {scope:?} at step {at}: neither the state before nor the one after"
                );
                git(&target, &["fsck", "--connectivity-only", "--no-dangling"]);
                if steps < at {
                    assert!(at > 40, "{name}: only {steps} steps");
                    break;
                }
            }
        }
    }

    #[test]
    fn copy_keeps_times_and_hard_links_and_leaves_the_source_alone() {
        let temp = TempDir::new().unwrap();
        let from = repository(&temp).join(".git");
        let before = list(&from, Scope::Everything, &mut None).unwrap();
        let to = temp.path().join("copy");
        copy(&from, &to, Scope::Everything).unwrap();

        assert_eq!(before, list(&from, Scope::Everything, &mut None).unwrap());
        let inode = |name: &str| {
            read_entry(&to.join("hooks").join(name), false)
                .unwrap()
                .kind
        };
        assert_eq!(inode("deps.lock"), inode("hard"));
        let time = |dir: &Path| fs::metadata(dir.join("index")).unwrap().modified().unwrap();
        assert_eq!(time(&from), time(&to));
    }

    #[test]
    fn copy_goes_into_a_read_only_workspace() {
        let temp = TempDir::new().unwrap();
        let from = repository(&temp).join(".git");
        let target = temp.path().join("target");
        fs::create_dir(&target).unwrap();
        set_mode(&target, 0o555).unwrap();
        copy(&from, &target.join(".git"), Scope::Everything).unwrap();

        let after = mode(&fs::metadata(&target).unwrap());
        set_mode(&target, 0o755).unwrap();
        assert_eq!(after & 0o777, 0o555);
        assert!(
            contents(&from, Scope::Everything) == contents(&target.join(".git"), Scope::Everything)
        );
    }

    #[test]
    fn copy_leaves_out_locks_but_no_other_names() {
        let temp = TempDir::new().unwrap();
        let source = repository(&temp);
        let from = source.join(".git");
        fs::write(from.join("index.lock"), "half").unwrap();
        fs::write(from.join("refs/heads/main.lock"), "half").unwrap();
        fs::write(from.join("objects/maintenance.lock"), "").unwrap();
        let target = temp.path().join("target");
        fs::create_dir(&target).unwrap();
        copy(&from, &target.join(".git"), Scope::Everything).unwrap();

        assert!(target.join(".git/hooks/deps.lock").exists());
        assert!(!target.join(".git/objects/maintenance.lock").exists());
        commit(&target, "works");
    }

    /// An object is loose, then packed, then loose, and each list looks for it
    /// where it is not.
    #[test]
    fn copy_notices_a_file_that_was_there_only_between_two_lists() {
        // Also many times within one tick of the filesystem's clock.
        for (pause, tries) in [(0, 50), (12, 1)] {
            for _ in 0..tries {
                let temp = TempDir::new().unwrap();
                let from = temp.path().join("from");
                fs::create_dir_all(from.join("a")).unwrap();
                fs::create_dir_all(from.join("b")).unwrap();
                fs::write(from.join("a/object"), "x").unwrap();
                let to = temp.path().join("to");
                let mut steps = 0;
                copy_observed(
                    &from,
                    &to,
                    Scope::Everything,
                    Some(&mut || {
                        steps += 1;
                        // Moves it ahead of the list for the first few of them.
                        if (2..12).contains(&steps) {
                            std::thread::sleep(Duration::from_millis(pause));
                            let (now, next) = if from.join("a/object").exists() {
                                ("a/object", "b/object")
                            } else {
                                ("b/object", "a/object")
                            };
                            fs::copy(from.join(now), from.join(next)).unwrap();
                            fs::remove_file(from.join(now)).unwrap();
                        }
                    }),
                )
                .unwrap();
                assert!(to.join("a/object").exists() != to.join("b/object").exists());
            }
        }
    }

    /// A ref points elsewhere for a moment, and then the old file is back.
    #[test]
    fn copy_notices_a_file_that_was_another_one_for_a_moment() {
        for _ in 0..50 {
            let temp = TempDir::new().unwrap();
            let from = temp.path().join("from");
            fs::create_dir(&from).unwrap();
            fs::write(from.join("ref"), "right").unwrap();
            let to = temp.path().join("to");
            let mut steps = 0;
            copy_observed(
                &from,
                &to,
                Scope::Everything,
                Some(&mut || {
                    steps += 1;
                    match steps {
                        1 => {
                            fs::rename(from.join("ref"), temp.path().join("aside")).unwrap();
                            fs::rename(temp.path().join("aside"), from.join("ref")).unwrap();
                        }
                        2 => {
                            fs::rename(from.join("ref"), temp.path().join("aside")).unwrap();
                            fs::write(from.join("ref"), "wrong").unwrap();
                        }
                        3 => fs::rename(temp.path().join("aside"), from.join("ref")).unwrap(),
                        _ => {}
                    }
                }),
            )
            .unwrap();
            assert_eq!(fs::read_to_string(to.join("ref")).unwrap(), "right");
        }
    }

    #[test]
    fn copy_gives_up_on_a_source_that_never_rests() {
        let temp = TempDir::new().unwrap();
        let from = repository(&temp).join(".git");
        let mut writes = 0;
        let error = copy_observed(
            &from,
            &temp.path().join("copy"),
            Scope::Everything,
            Some(&mut || {
                writes += 1;
                fs::write(from.join("description"), "x".repeat(writes)).unwrap();
            }),
        )
        .unwrap_err();
        assert!(matches!(error, Error::UnsafeGit(message) if message.contains("kept changing")));
    }

    /// New work has all objects, also those of refs that it does not have.
    #[test]
    fn copy_for_work_shares_objects_and_leaves_out_what_is_not_for_it() {
        let temp = TempDir::new().unwrap();
        let source = repository(&temp);
        let from = source.join(".git");
        git(&source, &["update-ref", "refs/t3/one", "HEAD"]);
        git(&source, &["tag", "-a", "-m", "peeled", "t3", "HEAD~1"]);
        git(&source, &["update-ref", "refs/t3/tag", "t3"]);
        git(&source, &["tag", "-d", "t3"]);
        git(&source, &["branch", "t3/mine"]);
        git(&source, &["stash"]);
        let other = temp.path().join("other");
        git(&source, &["worktree", "add", "-q", other.to_str().unwrap()]);
        git(&source, &["pack-refs", "--all"]);
        git(&source, &["update-ref", "refs/t3/loose", "HEAD~1"]);
        fs::write(from.join("objects/pack/tmp_pack_x"), "half").unwrap();
        fs::create_dir(from.join("t3-checkpoint-indexes")).unwrap();
        let before = list(&from, Scope::Everything, &mut None).unwrap();
        let refs = |dir: &Path| git(dir, &["for-each-ref", "--format=%(refname) %(objectname)"]);
        let all = refs(&source);
        let objects = |dir: &Path| {
            git(
                dir,
                &[
                    "cat-file",
                    "--batch-all-objects",
                    "--batch-check",
                    "--unordered",
                ],
            )
            .lines()
            .map(str::to_owned)
            .collect::<std::collections::BTreeSet<_>>()
        };

        let target = temp.path().join("target");
        fs::create_dir(&target).unwrap();
        copy(&from, &target.join(".git"), Scope::Work).unwrap();

        let kept = all
            .lines()
            .filter(|line| !line.starts_with("refs/t3/") && !line.starts_with("refs/stash "))
            .collect::<Vec<_>>();
        assert_eq!(kept.len() + 4, all.lines().count());
        assert_eq!(refs(&target).lines().collect::<Vec<_>>(), kept);
        assert_eq!(objects(&source), objects(&target));
        for name in ["logs", "worktrees", "t3-checkpoint-indexes"] {
            assert!(from.join(name).exists() && !target.join(".git").join(name).exists());
        }
        assert!(!target.join(".git/objects/pack/tmp_pack_x").exists());
        // Links change only when the source's files last changed in name.
        let after = list(&from, Scope::Everything, &mut None).unwrap();
        assert!(before.keys().eq(after.keys()));
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::MetadataExt;
            for path in after.keys().filter(|path| is_object(path)) {
                let inode = |dir: &Path| fs::metadata(dir.join(path)).unwrap().ino();
                assert_eq!(inode(&from), inode(&target.join(".git")), "{path:?}");
            }
        }

        // Neither side loses anything when the other one cleans up.
        git(&source, &["reflog", "expire", "--expire=now", "--all"]);
        git(&source, &["gc", "-q", "--prune=now"]);
        git(&target, &["fsck", "--no-dangling"]);
        git(&target, &["checkout", "-q", "main"]);
        commit(&target, "goes on");
        git(&target, &["gc", "-q", "--prune=now"]);
        git(&source, &["fsck", "--no-dangling"]);
    }

    #[test]
    fn only_files_that_git_never_writes_again_are_shared() {
        let id = "0123456789abcdef0123456789abcdef01234567";
        for path in [
            format!("objects/{}/{}", &id[..2], &id[2..]),
            format!("objects/pack/pack-{id}.pack"),
            format!("objects/pack/pack-{id}.idx"),
        ] {
            assert!(is_object(Path::new(&path)), "{path}");
        }
        for path in [
            format!("objects/pack/pack-{id}.keep"),
            format!("objects/pack/pack-{id}.promisor"),
            "objects/pack/multi-pack-index".into(),
            "objects/info/packs".into(),
            "objects/info/alternates".into(),
            "objects/ab/tmp_obj_x".into(),
            format!("refs/heads/objects/{}/{}", &id[..2], &id[2..]),
            "index".into(),
        ] {
            assert!(!is_object(Path::new(&path)), "{path}");
        }
    }
}

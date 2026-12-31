use super::{Contents, CopiedFiles, Strategy, StrategyInit};
use crate::{Error, InitProgress, Result, filter::CopyFilter, parallel};
use std::fs::{self, Metadata};
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use walkdir::WalkDir;

pub(super) struct LinuxReflinkStrategy;

impl Strategy for LinuxReflinkStrategy {
    fn copy_directory(&self, from: &Path, to: &Path, what: Contents) -> Result<CopiedFiles> {
        let destination_parent = same_filesystem_parent(from, to)?;
        verify_reflinks_linux(destination_parent)?;
        match what {
            Contents::All => clone_tree(from, to, &CopyFilter::only_git(from), Small::Share),
            Contents::Filtered { leave_out } => clone_tree(
                from,
                to,
                &CopyFilter::for_source(from, leave_out)?,
                Small::Write,
            ),
        }
    }

    fn initialize_directory(
        &self,
        path: &Path,
        _progress: &mut dyn FnMut(InitProgress),
    ) -> Result<StrategyInit> {
        verify_reflinks_linux(path)?;
        Ok(StrategyInit::AlreadyNative)
    }
}

fn same_filesystem_parent<'a>(from: &Path, to: &'a Path) -> Result<&'a Path> {
    use std::os::unix::fs::MetadataExt;

    let destination_parent = to
        .parent()
        .ok_or_else(|| Error::Path(format!("destination has no parent: {}", to.display())))?;
    if fs::metadata(from)?.dev() == fs::metadata(destination_parent)?.dev() {
        Ok(destination_parent)
    } else {
        Err(Error::CowUnavailable(format!(
            "Linux reflinks require source and destination on the same filesystem: {}",
            to.display()
        )))
    }
}

/// A shared block costs the filesystem more work than a small file has: it
/// counts the owners of each, and all copies of one source queue for the locks
/// of its counters.
const SMALL: u64 = 64 * 1024;

/// What to do with files up to [`SMALL`].
#[derive(Clone, Copy, PartialEq)]
enum Small {
    Write,
    Share,
}

struct Source {
    path: PathBuf,
    metadata: Metadata,
}

/// Others may remove files from the source while it is copied. Then the copy
/// does not have them either.
fn is_gone(path: &Path) -> bool {
    fs::symlink_metadata(path).is_err_and(|error| error.kind() == ErrorKind::NotFound)
}

/// Lists the source first. What the copy then makes of it needs no order,
/// except that a directory comes before its contents, and has its mode and
/// times when it is complete.
fn clone_tree(from: &Path, to: &Path, filter: &CopyFilter, small: Small) -> Result<CopiedFiles> {
    use std::collections::HashMap;
    use std::os::unix::fs::MetadataExt;

    let mut directories = vec![vec![Source {
        path: PathBuf::new(),
        metadata: fs::symlink_metadata(from)?,
    }]];
    let mut files = Vec::new();
    let mut first_links = HashMap::new();
    let mut other_links = Vec::new();
    let relative = |path: &Path| path.strip_prefix(from).map(Path::to_path_buf);
    for entry in WalkDir::new(from)
        .min_depth(1)
        .follow_links(false)
        .into_iter()
        .filter_entry(|entry| relative(entry.path()).map_or(true, |path| !filter.excludes(&path)))
    {
        let entry = match entry {
            Err(error) if error.path().is_some_and(is_gone) => continue,
            entry => entry?,
        };
        let metadata = match fs::symlink_metadata(entry.path()) {
            Err(_) if is_gone(entry.path()) => continue,
            metadata => metadata?,
        };
        let path = relative(entry.path()).map_err(|error| Error::Path(error.to_string()))?;
        if metadata.is_dir() {
            directories.resize_with(directories.len().max(entry.depth() + 1), Vec::new);
            directories[entry.depth()].push(Source { path, metadata });
        } else if metadata.is_file() || metadata.is_symlink() {
            if metadata.is_file() && metadata.nlink() > 1 {
                let key = (metadata.dev(), metadata.ino());
                if let Some(first) = first_links.get(&key) {
                    other_links.push((PathBuf::clone(first), path));
                    continue;
                }
                first_links.insert(key, path.clone());
            }
            files.push(Source { path, metadata });
        } else {
            return Err(Error::UnsupportedEntry(entry.path().to_path_buf()));
        }
    }

    for level in &directories {
        parallel::each(level, |directory| {
            Ok(fs::create_dir(to.join(&directory.path))?)
        })?;
    }
    // A directory takes one new file at a time. So the first file of each comes
    // first, then the second of each, and so on.
    let mut in_directory = HashMap::new();
    let mut turns = files
        .into_iter()
        .map(|file| {
            let next = in_directory
                .entry(file.path.parent().map(Path::to_path_buf))
                .or_insert(0);
            *next += 1;
            (*next, file)
        })
        .collect::<Vec<_>>();
    turns.sort_by_key(|(turn, _)| *turn);
    let files = turns.into_iter().map(|(_, file)| file).collect::<Vec<_>>();

    let copied = Mutex::new(CopiedFiles::new());
    parallel::each(&files, |file| {
        let (source, copy) = (from.join(&file.path), to.join(&file.path));
        match clone_entry(&source, &copy, &file.metadata, small) {
            Err(_) if is_gone(&source) => match fs::remove_file(copy) {
                Err(error) if error.kind() != ErrorKind::NotFound => Err(error.into()),
                _ => Ok(()),
            },
            Err(error) => Err(error),
            Ok(read) => {
                read.map(|read| copied.lock().unwrap().insert(file.path.clone(), read));
                Ok(())
            }
        }
    })?;
    for (first, other) in other_links {
        let (first, copy) = (to.join(first), to.join(&other));
        // The first may have gone, or be another file by now.
        if !is_gone(&first) {
            fs::hard_link(first, copy)?;
        } else if !is_gone(&from.join(&other)) {
            let source = from.join(other);
            clone_entry(&source, &copy, &fs::symlink_metadata(&source)?, small)?;
        }
    }
    for level in directories.iter().rev() {
        parallel::each(level, |directory| {
            let (source, copy) = (from.join(&directory.path), to.join(&directory.path));
            match copy_metadata_linux(&source, &copy, MetadataTarget::FileOrDirectory) {
                Err(_) if is_gone(&source) => Ok(()),
                result => result,
            }
        })?;
    }
    Ok(copied.into_inner().unwrap())
}

/// Returns the file that was read, unless it is a symlink.
fn clone_entry(
    from: &Path,
    to: &Path,
    metadata: &Metadata,
    small: Small,
) -> Result<Option<Metadata>> {
    if metadata.is_symlink() {
        std::os::unix::fs::symlink(fs::read_link(from)?, to)?;
        copy_metadata_linux(from, to, MetadataTarget::Symlink)?;
        return Ok(None);
    }
    let mut source = fs::File::open(from)?;
    let mut copy = fs::File::options().write(true).create_new(true).open(to)?;
    if small == Small::Write && metadata.len() <= SMALL {
        // Not `io::copy`, which shares the blocks.
        let mut contents = Vec::new();
        source.read_to_end(&mut contents)?;
        copy.write_all(&contents)?;
    } else {
        reflink_linux(&source, &copy, from)?;
    }
    let read = source.metadata()?;
    copy_metadata_linux(from, to, MetadataTarget::FileOrDirectory)?;
    Ok(Some(read))
}

pub(super) fn import_directory_linux(
    from: &Path,
    to: &Path,
    progress: &mut dyn FnMut(InitProgress),
) -> Result<()> {
    import_directory_linux_with_filter(from, to, progress, None)
}

pub(super) fn import_directory_linux_filtered(
    from: &Path,
    to: &Path,
    leave_out: &[PathBuf],
) -> Result<()> {
    let filter = CopyFilter::for_source(from, leave_out)?;
    import_directory_linux_with_filter(from, to, &mut |_| {}, Some(filter))
}

fn import_directory_linux_with_filter(
    from: &Path,
    to: &Path,
    progress: &mut dyn FnMut(InitProgress),
    filter: Option<CopyFilter>,
) -> Result<()> {
    use std::collections::HashMap;
    use std::os::unix::fs::MetadataExt;

    let mut hard_links = HashMap::new();
    let mut directories = Vec::new();
    for (entry, entries) in WalkDir::new(from)
        .min_depth(1)
        .follow_links(false)
        .into_iter()
        .filter_entry(|entry| {
            filter.as_ref().map_or(true, |filter| {
                entry
                    .path()
                    .strip_prefix(from)
                    .map_or(true, |path| !filter.excludes(path))
            })
        })
        .zip(1..)
    {
        let entry = entry?;
        let source = entry.path();
        let destination = to.join(
            source
                .strip_prefix(from)
                .map_err(|error| Error::Path(error.to_string()))?,
        );
        let metadata = fs::symlink_metadata(source)?;
        let file_type = metadata.file_type();
        if file_type.is_dir() {
            fs::create_dir(&destination)?;
            directories.push((source.to_path_buf(), destination));
        } else if file_type.is_file() {
            let key = (metadata.dev(), metadata.ino());
            if metadata.nlink() > 1 {
                if let Some(existing) = hard_links.get(&key) {
                    fs::hard_link(existing, &destination)?;
                } else {
                    reflink_file_linux(source, &destination)?;
                    hard_links.insert(key, destination.clone());
                }
            } else {
                reflink_file_linux(source, &destination)?;
            }
            copy_metadata_linux(source, &destination, MetadataTarget::FileOrDirectory)?;
        } else if file_type.is_symlink() {
            std::os::unix::fs::symlink(fs::read_link(source)?, &destination)?;
            copy_metadata_linux(source, &destination, MetadataTarget::Symlink)?;
        } else {
            return Err(Error::UnsupportedEntry(source.to_path_buf()));
        }
        progress(InitProgress::ImportedEntries { entries });
    }
    for (source, destination) in directories.into_iter().rev() {
        copy_metadata_linux(&source, &destination, MetadataTarget::FileOrDirectory)?;
    }
    Ok(())
}

pub(super) fn reflink_file_linux(from: &Path, to: &Path) -> Result<()> {
    let source = fs::File::open(from)?;
    let destination = fs::File::options().write(true).create_new(true).open(to)?;
    reflink_linux(&source, &destination, from)
}

fn reflink_linux(source: &fs::File, destination: &fs::File, from: &Path) -> Result<()> {
    use std::os::fd::AsRawFd;

    const FICLONE: libc::c_ulong = 0x4004_9409;
    // SAFETY: both file descriptors come from live `File` values, and FICLONE
    // only reads the source fd while mutating the destination file.
    if unsafe { libc::ioctl(destination.as_raw_fd(), FICLONE, source.as_raw_fd()) } == 0 {
        return Ok(());
    }
    Err(Error::CowUnavailable(format!(
        "failed to reflink {}: {}",
        from.display(),
        std::io::Error::last_os_error()
    )))
}

pub(super) fn verify_reflinks_linux(path: &Path) -> Result<()> {
    let operation_id = ulid::Ulid::new();
    let source = path.join(format!(".rift-reflink-probe-{operation_id}"));
    let destination = path.join(format!(".rift-reflink-probe-copy-{operation_id}"));
    fs::write(&source, b"rift")?;
    let result = reflink_file_linux(&source, &destination).map_err(|error| match error {
        Error::CowUnavailable(message) => Error::CowUnavailable(format!(
            "{} does not support Linux copy-on-write reflinks: {message}",
            path.display()
        )),
        error => error,
    });
    let cleanup = [&source, &destination]
        .into_iter()
        .filter(|path| path.exists())
        .try_for_each(fs::remove_file);
    result.and(cleanup.map_err(Error::from))
}

#[derive(Clone, Copy)]
pub(super) enum MetadataTarget {
    FileOrDirectory,
    Symlink,
}

pub(super) fn copy_metadata_linux(from: &Path, to: &Path, target: MetadataTarget) -> Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let metadata = fs::symlink_metadata(from)?;
    let ours = fs::symlink_metadata(to)?;
    let destination = c_path(to)?;
    // Each change that is none would still wait for the filesystem's log.
    let same_owner = (ours.uid(), ours.gid()) == (metadata.uid(), metadata.gid());
    // SAFETY: `destination` is a valid null-terminated path, and uid/gid come
    // from filesystem metadata for `from`.
    if !same_owner
        && unsafe { libc::lchown(destination.as_ptr(), metadata.uid(), metadata.gid()) } != 0
    {
        return Err(std::io::Error::last_os_error().into());
    }
    if matches!(target, MetadataTarget::FileOrDirectory)
        && (!same_owner || ours.mode() != metadata.mode())
    {
        fs::set_permissions(to, fs::Permissions::from_mode(metadata.mode()))?;
    }
    copy_xattrs_linux(from, to)?;
    let times = [
        libc::timespec {
            tv_sec: metadata.atime(),
            tv_nsec: metadata.atime_nsec(),
        },
        libc::timespec {
            tv_sec: metadata.mtime(),
            tv_nsec: metadata.mtime_nsec(),
        },
    ];
    // SAFETY: `destination` is a live C string and `times` contains exactly the
    // two timestamps expected by `utimensat`.
    if unsafe {
        libc::utimensat(
            libc::AT_FDCWD,
            destination.as_ptr(),
            times.as_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } != 0
    {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}

fn copy_xattrs_linux(from: &Path, to: &Path) -> Result<()> {
    let from = c_path(from)?;
    let to = c_path(to)?;
    // SAFETY: `from` is a valid C path. A null buffer with size 0 asks the
    // kernel for the required list size.
    let size = unsafe { libc::llistxattr(from.as_ptr(), std::ptr::null_mut(), 0) };
    if size < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let mut names = vec![0_u8; size as usize];
    // SAFETY: `names` was allocated with the size reported by the previous
    // `llistxattr` call, and its pointer is valid for writes of that length.
    if size > 0
        && unsafe { libc::llistxattr(from.as_ptr(), names.as_mut_ptr().cast(), names.len()) } < 0
    {
        return Err(std::io::Error::last_os_error().into());
    }
    for name in names
        .split(|byte| *byte == 0)
        .filter(|name| !name.is_empty())
    {
        let name = std::ffi::CString::new(name)
            .map_err(|_| Error::Path("extended attribute name contains a null byte".into()))?;
        // SAFETY: `from` and `name` are valid C strings. A null buffer with
        // size 0 asks the kernel for this attribute's value length.
        let size =
            unsafe { libc::lgetxattr(from.as_ptr(), name.as_ptr(), std::ptr::null_mut(), 0) };
        if size < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        let mut value = vec![0_u8; size as usize];
        // SAFETY: `value` was allocated with the exact size reported by
        // `lgetxattr`, and the path and attribute name are valid C strings.
        if size > 0
            && unsafe {
                libc::lgetxattr(
                    from.as_ptr(),
                    name.as_ptr(),
                    value.as_mut_ptr().cast(),
                    value.len(),
                )
            } < 0
        {
            return Err(std::io::Error::last_os_error().into());
        }
        // SAFETY: `to` and `name` are valid C strings, and `value` points to
        // an initialized byte buffer of the supplied length.
        if unsafe {
            libc::lsetxattr(
                to.as_ptr(),
                name.as_ptr(),
                value.as_ptr().cast(),
                value.len(),
                0,
            )
        } != 0
        {
            return Err(std::io::Error::last_os_error().into());
        }
    }
    Ok(())
}

pub(super) fn c_path(path: &Path) -> Result<std::ffi::CString> {
    use std::os::unix::ffi::OsStrExt;

    std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|_| Error::Path(format!("path contains a null byte: {}", path.display())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::strategy::linux::{Filesystem, LinuxStrategy, filesystem};
    use crate::test_support::linux_extents::assert_shared_extents_when_reliable;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use tempfile::{Builder, TempDir};

    fn reflink_temp() -> Option<TempDir> {
        let temp = Builder::new()
            .prefix(".rift-core-test-")
            .tempdir_in(std::env::current_dir().unwrap())
            .unwrap();
        (!matches!(filesystem(temp.path()).unwrap(), Filesystem::Btrfs)
            && verify_reflinks_linux(temp.path()).is_ok())
        .then_some(temp)
    }

    fn non_reflink_temp() -> Option<TempDir> {
        let temp = Builder::new()
            .prefix(".rift-core-test-")
            .tempdir_in(std::env::current_dir().unwrap())
            .unwrap();
        (!matches!(filesystem(temp.path()).unwrap(), Filesystem::Btrfs)
            && verify_reflinks_linux(temp.path()).is_err())
        .then_some(temp)
    }

    #[test]
    fn linux_reflink_integration_environment_is_available() {
        if std::env::var_os("RIFT_REQUIRE_REFLINK_TESTS").is_some() {
            assert!(
                reflink_temp().is_some(),
                "RIFT_REQUIRE_REFLINK_TESTS requires a non-btrfs Linux filesystem with reflinks"
            );
        }
    }

    #[test]
    fn native_init_verifies_reflink_support() {
        let Some(temp) = reflink_temp() else {
            return;
        };
        assert_eq!(
            LinuxStrategy
                .initialize_directory(temp.path(), &mut |_| {})
                .unwrap(),
            StrategyInit::AlreadyNative
        );
    }

    #[test]
    fn native_copy_preserves_files_links_and_metadata() {
        let Some(temp) = reflink_temp() else {
            return;
        };
        let source = temp.path().join("source");
        let destination = temp.path().join("destination");
        let nested = source.join("nested");
        fs::create_dir(&source).unwrap();
        fs::set_permissions(&source, fs::Permissions::from_mode(0o750)).unwrap();
        fs::create_dir(&nested).unwrap();
        let file = nested.join("file.txt");
        let cow = nested.join("cow.txt");
        fs::write(&file, "hello").unwrap();
        fs::write(&cow, "shared before mutation").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o640)).unwrap();
        fs::hard_link(&file, nested.join("hard.txt")).unwrap();
        std::os::unix::fs::symlink("file.txt", nested.join("link.txt")).unwrap();

        LinuxStrategy
            .copy_directory(&source, &destination, Contents::All)
            .unwrap();

        assert_eq!(
            fs::read_to_string(destination.join("nested/file.txt")).unwrap(),
            "hello"
        );
        assert_eq!(
            fs::read_link(destination.join("nested/link.txt")).unwrap(),
            Path::new("file.txt")
        );
        assert_eq!(
            fs::metadata(destination.join("nested/file.txt"))
                .unwrap()
                .ino(),
            fs::metadata(destination.join("nested/hard.txt"))
                .unwrap()
                .ino()
        );
        assert_eq!(
            fs::metadata(destination.join("nested/file.txt"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o640
        );
        assert_eq!(
            fs::metadata(&destination).unwrap().permissions().mode() & 0o777,
            0o750
        );
        assert_shared_extents_when_reliable(&cow, &destination.join("nested/cow.txt"));
        assert_copy_diverges_after_mutation(&cow, &destination.join("nested/cow.txt"));
        LinuxStrategy.remove_directory(&destination).unwrap();
        assert!(!destination.exists());
    }

    #[test]
    fn native_copy_rejects_storage_on_another_filesystem() {
        let Some(temp) = reflink_temp() else {
            return;
        };
        let source = temp.path().join("source");
        fs::create_dir(&source).unwrap();
        let other = TempDir::new().unwrap();
        if fs::metadata(&source).unwrap().dev() == fs::metadata(other.path()).unwrap().dev() {
            return;
        }

        assert!(matches!(
            LinuxStrategy.copy_directory(&source, &other.path().join("destination"), Contents::All),
            Err(Error::CowUnavailable(_))
        ));
    }

    #[test]
    fn native_copy_rejects_empty_trees_without_reflink_support() {
        let Some(temp) = non_reflink_temp() else {
            return;
        };
        let source = temp.path().join("source");
        let destination = temp.path().join("destination");
        fs::create_dir(&source).unwrap();

        assert!(matches!(
            LinuxStrategy.copy_directory(&source, &destination, Contents::All),
            Err(Error::CowUnavailable(_))
        ));
        assert!(!destination.exists());
    }

    fn assert_copy_diverges_after_mutation(source: &Path, clone: &Path) {
        let original = fs::read_to_string(source).unwrap();
        assert_eq!(fs::read_to_string(clone).unwrap(), original);
        fs::write(source, "parent mutation").unwrap();
        assert_eq!(fs::read_to_string(clone).unwrap(), original);
        fs::write(clone, "child mutation").unwrap();
        assert_eq!(fs::read_to_string(source).unwrap(), "parent mutation");
        assert_eq!(fs::read_to_string(clone).unwrap(), "child mutation");
    }
}

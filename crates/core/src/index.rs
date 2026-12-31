//! Saves Git from reading every file of a new copy.
//!
//! Git's index says for each file what it was like when Git last read it. The
//! files of a copy have other inode numbers and change times, so Git would
//! read them all. This writes the new values into the copy's index, for each
//! file whose contents came from exactly the file that Git had read.

use crate::{Result, git_copy::TICK, parallel, strategy::CopiedFiles};
use std::fs::{self, Metadata};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::Mutex;
use std::time::SystemTime;

const HEADER: usize = 12;
/// Of an entry, before its object id.
const STAT: usize = 40;
const HASH: usize = 20;

/// Where an entry begins, and its path.
type Entry = (usize, Vec<u8>);

/// `copied` was read after `before`. The time of the index stays: Git reads
/// files again that changed at that time or later.
pub(crate) fn refresh(to: &Path, copied: &CopiedFiles, before: SystemTime) -> Result<()> {
    let path = to.join(".git/index");
    let is = |path: &Path, kind: fn(&Metadata) -> bool| {
        fs::symlink_metadata(path).is_ok_and(|metadata| kind(&metadata))
    };
    if copied.is_empty() || !is(&to.join(".git"), Metadata::is_dir) || !is(&path, Metadata::is_file)
    {
        return Ok(());
    }
    let Ok(mut index) = fs::read(&path) else {
        return Ok(());
    };
    let Some(entries) = entries(&index) else {
        return Ok(());
    };
    let Ok(before) = (before - TICK).duration_since(SystemTime::UNIX_EPOCH) else {
        return Ok(());
    };
    let before = (before.as_secs(), before.subsec_nanos());
    let fresh = Mutex::new(Vec::new());
    let chunks = entries.chunks(256).collect::<Vec<_>>();
    parallel::each(&chunks, |chunk| {
        let found = chunk.iter().filter_map(|(start, name)| {
            let name = Path::new(std::ffi::OsStr::from_bytes(name));
            let source = copied.get(name)?;
            let copy = fs::symlink_metadata(to.join(name)).ok()?;
            let known = &index[*start..*start + STAT];
            let changed = (source.ctime() as u64, source.ctime_nsec() as u32);
            // It did not change while it was read either.
            let same = changed < before
                && stat(source) == known
                && source.mode() == copy.mode()
                && source.size() == copy.size()
                && (source.mtime(), source.mtime_nsec()) == (copy.mtime(), copy.mtime_nsec());
            same.then(|| (*start, stat(&copy)))
        });
        let found = found.collect::<Vec<_>>();
        fresh.lock().unwrap().extend(found);
        Ok(())
    })?;
    for (start, stat) in fresh.into_inner().unwrap() {
        index[start..start + STAT].copy_from_slice(&stat);
    }
    let end = index.len() - HASH;
    let hash = hash(&index[..end]);
    index[end..].copy_from_slice(&hash);
    let written = fs::symlink_metadata(&path)?.modified()?;
    fs::write(&path, index)?;
    fs::File::options()
        .write(true)
        .open(&path)?
        .set_modified(written)?;
    Ok(())
}

fn hash(bytes: &[u8]) -> [u8; HASH] {
    sha1_smol::Sha1::from(bytes).digest().bytes()
}

/// What Git keeps of a file's state, in its order. It cuts numbers to 32 bits.
fn stat(metadata: &Metadata) -> [u8; STAT] {
    let mut stat = [0; STAT];
    // Git keeps no other permission than that to execute.
    let mode = match metadata.mode() & 0o170000 {
        0o100000 if metadata.mode() & 0o100 != 0 => 0o100755,
        0o100000 => 0o100644,
        kind => kind,
    };
    let fields = [
        metadata.ctime() as u32,
        metadata.ctime_nsec() as u32,
        metadata.mtime() as u32,
        metadata.mtime_nsec() as u32,
        metadata.dev() as u32,
        metadata.ino() as u32,
        mode,
        metadata.uid(),
        metadata.gid(),
        metadata.size() as u32,
    ];
    for (bytes, field) in stat.chunks_exact_mut(4).zip(fields) {
        bytes.copy_from_slice(&field.to_be_bytes());
    }
    stat
}

/// None for an index that this does not know, which then stays as it is. Git
/// can read that, too, but not without reading the files.
fn entries(index: &[u8]) -> Option<Vec<Entry>> {
    let number = |at: usize| Some(u32::from_be_bytes(index.get(at..at + 4)?.try_into().ok()?));
    let end = index.len().checked_sub(HASH)?;
    let version = number(4)?;
    if !index.starts_with(b"DIRC")
        || !(2..=4).contains(&version)
        || hash(&index[..end]) != index[end..]
    {
        return None;
    }
    let count = number(8)? as usize;
    let mut entries = Vec::with_capacity(count.min(end / STAT));
    let mut start = HEADER;
    let mut name = Vec::new();
    for _ in 0..count {
        let flags = start + STAT + HASH;
        let extended = index.get(flags)? & 0x40 != 0;
        let mut at = flags + if extended { 4 } else { 2 };
        if version == 4 {
            // The path takes over the start of the one before it.
            let mut dropped = 0_usize;
            loop {
                let byte = *index.get(at)?;
                at += 1;
                dropped = dropped.checked_mul(128)? | usize::from(byte & 0x7f);
                if byte & 0x80 == 0 {
                    break;
                }
                dropped += 1;
            }
            name.truncate(name.len().checked_sub(dropped)?);
        } else {
            name.clear();
        }
        let length = index.get(at..end)?.iter().position(|byte| *byte == 0)?;
        name.extend_from_slice(&index[at..at + length]);
        at += length;
        entries.push((start, name.clone()));
        start = if version == 4 {
            at + 1
        } else {
            // One to eight zero bytes end it.
            start + (at - start + 8) / 8 * 8
        };
    }
    (start <= end).then_some(entries)
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::collections::BTreeSet;
    use std::process::Command;
    use std::time::Duration;
    use tempfile::TempDir;

    fn run(program: &str, dir: &Path, args: &[&str]) -> String {
        let output = Command::new(program)
            .current_dir(dir)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }

    fn files(dir: &Path) -> CopiedFiles {
        walkdir::WalkDir::new(dir)
            .into_iter()
            .map(|entry| entry.unwrap())
            .filter(|entry| entry.file_type().is_file())
            .map(|entry| {
                let path = entry.path().strip_prefix(dir).unwrap();
                (path.to_path_buf(), entry.metadata().unwrap())
            })
            .collect()
    }

    /// What Git would have to read again. Unlike `git status`, it does not.
    fn unknown(dir: &Path) -> BTreeSet<String> {
        run("git", dir, &["diff-files", "--name-only"])
            .lines()
            .map(str::to_owned)
            .collect()
    }

    #[test]
    fn git_knows_the_copied_files_but_still_sees_each_change() {
        for version in ["2", "3", "4"] {
            let temp = TempDir::new().unwrap();
            let source = temp.path().join("source");
            fs::create_dir_all(source.join("some/directory")).unwrap();
            let unchanged = (0..600)
                .map(|n| {
                    format!(
                        "some/directory/file-{}",
                        "x".repeat(n % 19) + &n.to_string()
                    )
                })
                .collect::<Vec<_>>();
            for name in unchanged.iter().map(String::as_str).chain([
                "before",
                "during",
                "hidden",
                "program",
                "stale",
                "other-copy",
            ]) {
                fs::write(source.join(name), "text").unwrap();
            }
            std::os::unix::fs::symlink("before", source.join("link")).unwrap();
            run("chmod", &source, &["+x", "program"]);
            run("git", &source, &["init", "-q"]);
            run("git", &source, &["add", "."]);
            if version == "3" {
                fs::write(source.join("later"), "text").unwrap();
                run("git", &source, &["add", "--intent-to-add", "later"]);
            }
            run(
                "git",
                &source,
                &["update-index", "--index-version", version],
            );
            let index = fs::read(source.join(".git/index")).unwrap();
            assert_eq!(index[7].to_string(), version);

            std::thread::sleep(TICK * 2);
            fs::write(source.join("before"), "TEXT").unwrap();
            // Only the change time shows this one.
            run("cp", &source, &["-p", "hidden", "../time"]);
            fs::write(source.join("hidden"), "TEXT").unwrap();
            run("touch", &source, &["-r", "../time", "hidden"]);
            run("touch", &source, &["stale"]);

            std::thread::sleep(TICK * 2);
            let started = SystemTime::now();
            run("cp", temp.path(), &["-a", "source", "copy"]);
            let copy = temp.path().join("copy");
            fs::write(copy.join("other-copy"), "TEXT").unwrap();
            // As if it had been read just after this change.
            fs::write(source.join("during"), "text").unwrap();
            run("touch", &source, &["-r", "../time", "during"]);
            let copied = files(&source);
            assert!(unknown(&copy).len() > 600);
            let written = fs::metadata(copy.join(".git/index")).unwrap().modified();
            refresh(&copy, &copied, started).unwrap();

            let mut expected = ["before", "during", "hidden", "stale", "other-copy", "link"]
                .map(str::to_owned)
                .to_vec();
            if version == "3" {
                expected.push("later".into());
            }
            assert_eq!(unknown(&copy), expected.into_iter().collect(), "{version}");
            let after = fs::metadata(copy.join(".git/index")).unwrap().modified();
            assert_eq!(written.unwrap(), after.unwrap());
            run("git", &copy, &["fsck"]);
            let status = run("git", &copy, &["diff", "--name-only"]);
            for name in ["before", "hidden", "other-copy"] {
                assert!(status.lines().any(|line| line == name), "{name}: {status}");
            }
            assert!(
                !status.contains("file-") && !status.contains("stale"),
                "{status}"
            );
        }
    }

    /// A pull in the source after its files were copied and before its index was.
    #[test]
    fn git_does_not_take_an_older_file_for_the_newer_one() {
        let temp = TempDir::new().unwrap();
        let source = temp.path().join("source");
        fs::create_dir(&source).unwrap();
        fs::write(source.join("file"), "older").unwrap();
        run("git", &source, &["init", "-q"]);
        run("git", &source, &["add", "."]);
        std::thread::sleep(TICK * 2);
        let started = SystemTime::now();
        run("cp", temp.path(), &["-a", "source", "copy"]);
        let copy = temp.path().join("copy");
        let copied = files(&source);
        fs::write(source.join("file"), "newer").unwrap();
        // The worst case: nothing but the change time tells the two apart.
        run("touch", &source, &["-r", "../copy/file", "file"]);
        std::thread::sleep(Duration::from_millis(1100));
        run("git", &source, &["add", "."]);
        run("cp", &source, &["-p", ".git/index", "../copy/.git/index"]);
        run(
            "cp",
            &source,
            &["-an", ".git/objects/.", "../copy/.git/objects"],
        );
        refresh(&copy, &copied, started).unwrap();
        assert_eq!(run("git", &copy, &["diff", "--name-only"]), "file\n");
    }

    /// Another directory is there while the file is read, and then the first
    /// one again.
    #[test]
    fn git_sees_a_file_that_was_read_from_another_directory() {
        let temp = TempDir::new().unwrap();
        let source = temp.path().join("source");
        fs::create_dir_all(source.join("dir")).unwrap();
        fs::write(source.join("dir/file"), "regular").unwrap();
        run("git", &source, &["init", "-q"]);
        run("git", &source, &["add", "."]);
        fs::create_dir(temp.path().join("other")).unwrap();
        fs::write(temp.path().join("other/file"), "changed").unwrap();
        run("touch", &source, &["-r", "dir/file", "../other/file"]);
        std::thread::sleep(TICK * 2);
        let started = SystemTime::now();
        run("cp", temp.path(), &["-a", "source", "copy"]);
        run("cp", temp.path(), &["-p", "other/file", "copy/dir/file"]);
        let mut copied = files(&source);
        let read = fs::metadata(temp.path().join("other/file")).unwrap();
        copied.insert("dir/file".into(), read);
        let copy = temp.path().join("copy");
        refresh(&copy, &copied, started).unwrap();
        assert_eq!(run("git", &copy, &["diff", "--name-only"]), "dir/file\n");
    }

    #[test]
    fn an_index_it_does_not_know_stays_as_it_is() {
        let temp = TempDir::new().unwrap();
        let dir = temp.path();
        run("git", dir, &["init", "-q"]);
        fs::write(dir.join("file"), "text").unwrap();
        run("git", dir, &["add", "."]);
        let index = fs::read(dir.join(".git/index")).unwrap();
        for end in 0..index.len() {
            assert!(entries(&index[..end]).is_none());
        }
        let mut damaged = index;
        damaged[30] ^= 1;
        fs::write(dir.join(".git/index"), &damaged).unwrap();
        refresh(dir, &files(dir), SystemTime::now()).unwrap();
        assert_eq!(fs::read(dir.join(".git/index")).unwrap(), damaged);
    }
}

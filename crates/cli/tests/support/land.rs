use super::support::filesystem::CliFixture;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

fn commit(dir: &Path, file: &str, text: &str) -> String {
    fs::write(dir.join(file), text).unwrap();
    git(dir, &["add", file]);
    git(dir, &["commit", "-qm", text]);
    git(dir, &["rev-parse", "HEAD"])
}

struct Project {
    fixture: CliFixture,
    root: PathBuf,
    remote: PathBuf,
}

impl Project {
    fn new(remote: bool) -> Self {
        let fixture = CliFixture::current_filesystem(".rift-land-");
        let root = fixture.root().join("my project");
        let origin = fixture.root().join("origin.git");
        git(fixture.root(), &["init", "-q", "-b", "dev", "my project"]);
        git(&root, &["config", "user.name", "Test"]);
        git(&root, &["config", "user.email", "test@example.org"]);
        commit(&root, "base", "original");
        if remote {
            git(
                fixture.root(),
                &["init", "--bare", "-b", "dev", "origin.git"],
            );
            git(
                &root,
                &["remote", "add", "origin", origin.to_str().unwrap()],
            );
            git(&root, &["push", "-u", "origin", "dev"]);
        }
        let p = Self {
            fixture,
            root,
            remote: origin,
        };
        p.run(&p.root, &["init", "--here"], true);
        p
    }
    fn run(&self, dir: &Path, args: &[&str], ok: bool) -> String {
        if ok {
            self.fixture.success(dir, args).stdout.trim().to_string()
        } else {
            self.fixture.failure(dir, args).stderr
        }
    }

    fn task(&self, name: &str) -> PathBuf {
        let task = PathBuf::from(self.run(&self.root, &["create", name], true));
        assert_eq!(git(&task, &["branch", "--show-current"]), name);
        task
    }
}

#[cfg_attr(target_os = "macos", test)]
pub fn workflows() {
    local_land_and_legacy_snapshot();
    integrates_parallel_changes_checks_and_pushes_only_the_default();
    refuses_dirty_work_wrong_branches_and_descendants();
    merge_conflicts_stay_in_the_task();
    rejected_push_keeps_both_checkouts();
    protects_unpublished_commits_and_other_targets();
    remote_race_keeps_the_task();
}

fn local_land_and_legacy_snapshot() {
    let p = Project::new(false);
    let old = PathBuf::from(p.run(&p.root, &["create", "--name", "legacy"], true));
    assert_eq!(git(&old, &["branch", "--show-current"]), "");
    p.run(&old, &["land"], false);
    p.run(&p.root, &["land"], false);
    let task = p.task("parser");
    p.run(&task, &["land"], false);
    let id = commit(&task, "result", "works");
    let out = p.run(&task, &["--shell-cwd", "land"], true);
    assert_eq!(PathBuf::from(out), p.root);
    assert_eq!(git(&p.root, &["rev-parse", "dev"]), id);
    assert!(old.exists() && !task.exists());
}

fn integrates_parallel_changes_checks_and_pushes_only_the_default() {
    let p = Project::new(true);
    let a = p.task("first");
    let b = p.task("second");
    commit(&a, "one", "first");
    commit(&b, "two", "second");
    p.run(&a, &["land"], true);
    let before = git(&p.remote, &["rev-parse", "HEAD"]);
    p.run(&b, &["land", "--check", "exit 1"], false);
    assert_eq!(git(&p.remote, &["rev-parse", "HEAD"]), before);
    p.run(&b, &["land", "--check", "test -f one && test -f two"], true);
    assert_eq!(
        git(&p.root, &["rev-parse", "HEAD"]),
        git(&p.remote, &["rev-parse", "HEAD"])
    );
    assert_eq!(
        git(&p.remote, &["branch", "--format=%(refname:short)"]),
        "dev"
    );
    assert!(p.root.join("one").exists() && p.root.join("two").exists());
    assert!(!b.exists());
}

fn refuses_dirty_work_wrong_branches_and_descendants() {
    let p = Project::new(false);
    let t = p.task("work");
    commit(&t, "file", "work");
    for dir in [&t, &p.root] {
        fs::write(dir.join("unsaved"), "keep").unwrap();
        p.run(&t, &["land"], false);
        assert_eq!(fs::read_to_string(dir.join("unsaved")).unwrap(), "keep");
        fs::remove_file(dir.join("unsaved")).unwrap();
        git(dir, &["switch", "-c", "other"]);
        p.run(&t, &["land"], false);
        git(dir, &["switch", "-"]);
    }
    let child = PathBuf::from(p.run(&t, &["create", "--name", "child"], true));
    p.run(&t, &["land"], false);
    assert!(child.exists() && !p.root.join("file").exists());
}

fn merge_conflicts_stay_in_the_task() {
    let p = Project::new(false);
    let t = p.task("conflict");
    commit(&t, "base", "ours");
    let latest = commit(&p.root, "base", "theirs");
    p.run(&t, &["land"], false);
    assert_eq!(git(&p.root, &["rev-parse", "HEAD"]), latest);
    assert!(git(&t, &["status", "--porcelain"]).contains("UU base"));
    commit(&t, "base", "resolved");
    p.run(&t, &["land"], true);
    assert_eq!(fs::read_to_string(p.root.join("base")).unwrap(), "resolved");
}

fn rejected_push_keeps_both_checkouts() {
    let p = Project::new(true);
    let t = p.task("blocked");
    let id = commit(&t, "file", "work");
    let before = git(&p.root, &["rev-parse", "HEAD"]);
    git(&p.remote, &["config", "receive.hideRefs", "refs/heads/dev"]);
    assert!(p.run(&t, &["land"], false).contains("push"));
    assert_eq!(git(&t, &["rev-parse", "HEAD"]), id);
    assert_eq!(git(&p.root, &["rev-parse", "HEAD"]), before);
    assert_eq!(git(&p.remote, &["rev-parse", "HEAD"]), before);
}

fn protects_unpublished_commits_and_other_targets() {
    let p = Project::new(true);
    let t = p.task("work");
    let original = git(&p.remote, &["rev-parse", "dev"]);
    commit(&t, "file", "mine");
    git(&p.remote, &["branch", "stable"]);
    git(&p.remote, &["symbolic-ref", "HEAD", "refs/heads/stable"]);
    assert!(p.run(&t, &["land"], false).contains("default branch"));
    git(&p.remote, &["symbolic-ref", "HEAD", "refs/heads/dev"]);
    commit(&p.root, "private", "local");
    assert!(p.run(&t, &["land"], false).contains("unpushed"));
    assert_eq!(git(&p.remote, &["rev-parse", "dev"]), original);
    assert!(t.exists());
}

fn remote_race_keeps_the_task() {
    let p = Project::new(true);
    let t = p.task("work");
    let original = git(&p.root, &["rev-parse", "HEAD"]);
    let id = commit(&t, "file", "work");
    // Advance origin from an independent checkout during the pre-push check.
    let other = p.task("other");
    let theirs = commit(&other, "other", "theirs");
    let check = "git -C ../other push origin HEAD:refs/heads/dev";
    let error = p.run(&t, &["land", "--check", check], false);
    assert!(error.contains("git push"), "{error}");
    assert_eq!(git(&p.remote, &["rev-parse", "dev"]), theirs);
    assert_eq!(git(&p.root, &["rev-parse", "HEAD"]), original);
    assert_eq!(git(&t, &["rev-parse", "HEAD"]), id);
    p.run(&t, &["land"], true);
    assert!(other.exists() && p.root.join("other").exists() && p.root.join("file").exists());
}

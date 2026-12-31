use super::*;
use crate::strategy::{CopiedFiles, FailureStrategy, Strategy, TestStrategy};
use std::cell::Cell;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::process::Command;
use std::rc::Rc;
use tempfile::TempDir;
use ulid::Ulid;

fn manager(temp: &TempDir) -> Manager {
    Manager::with_strategy(temp.path().join("registry.sqlite"), Box::new(TestStrategy)).unwrap()
}

fn source(temp: &TempDir) -> PathBuf {
    let source = temp.path().join("app");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("file.txt"), "hello").unwrap();
    fs::canonicalize(source).unwrap()
}

fn marker_id(path: &Path) -> RiftId {
    marker::read(path).unwrap().unwrap()
}

fn create_input(from: PathBuf, name: &str) -> Create {
    Create::new(from).named(name)
}

fn create_options(copy_mode: CopyMode, hook_mode: HookMode) -> CreateOptions {
    CreateOptions::default()
        .copy_mode(copy_mode)
        .hook_mode(hook_mode)
}

fn child_path(source: &Path, name: &str) -> PathBuf {
    source.parent().unwrap().join(".rifts/app").join(name)
}

#[test]
fn create_tracks_parentage_and_default_storage() {
    let temp = TempDir::new().unwrap();
    let source = source(&temp);
    let mut manager = manager(&temp);
    manager.init(&source).unwrap();
    let first = manager
        .create(Create::new(source.clone()).named("first"))
        .unwrap();
    let second = manager
        .create(Create::new(first.clone()).named("second"))
        .unwrap();

    let parent = source.parent().unwrap();
    assert_eq!(first, parent.join(".rifts/app/first"));
    assert_eq!(second, parent.join(".rifts/app/second"));
    assert_ne!(
        fs::read_to_string(source.join(".rift")).unwrap(),
        fs::read_to_string(first.join(".rift")).unwrap()
    );
    assert_eq!(manager.list(&source).unwrap(), vec![first.clone()]);
    assert_eq!(manager.ancestors(&second).unwrap(), vec![first, source]);
}

#[test]
fn init_registers_a_root_workspace_without_creating_a_child() {
    let temp = TempDir::new().unwrap();
    let source = source(&temp);
    let mut manager = manager(&temp);

    assert_eq!(manager.init(&source).unwrap(), InitOutcome::Registered);
    assert!(source.join(".rift").exists());
    assert!(manager.list(&source).unwrap().is_empty());
    assert_eq!(
        manager.init(&source).unwrap(),
        InitOutcome::AlreadyInitialized
    );
}

#[test]
fn init_reports_structured_registration_progress_when_requested() {
    let temp = TempDir::new().unwrap();
    let source = source(&temp);
    let mut manager = manager(&temp);
    let mut progress = Vec::new();

    manager
        .init_with_progress(&source, |event| progress.push(event))
        .unwrap();

    assert_eq!(progress, vec![InitProgress::RegisteringWorkspace]);
}

#[test]
fn create_supports_custom_storage_and_rejects_invalid_destinations() {
    let temp = TempDir::new().unwrap();
    let source = source(&temp);
    let mut manager = manager(&temp);
    manager.init(&source).unwrap();
    let custom = temp.path().join("custom");
    let child = manager
        .create(
            Create::new(source.clone())
                .named("custom")
                .with_storage(Some(custom.clone())),
        )
        .unwrap();
    assert_eq!(child, fs::canonicalize(&custom).unwrap().join("custom"));
    assert!(matches!(
        manager.create(
            Create::new(source.clone())
                .named("custom")
                .with_storage(Some(custom))
        ),
        Err(Error::AlreadyExists(_))
    ));
    assert!(matches!(
        manager.create(Create::new(source.clone()).named("..")),
        Err(Error::Path(_))
    ));
    assert!(matches!(
        manager.create(
            Create::new(source.clone())
                .named("inside")
                .with_storage(Some(source.join("nested")))
        ),
        Err(Error::InsideSource(_))
    ));
    assert!(matches!(
        manager.create(Create::new(source.join("file.txt")).named("file")),
        Err(Error::Path(_))
    ));
}

#[test]
fn create_filters_regenerable_artifacts_by_default() {
    let temp = TempDir::new().unwrap();
    let source = source(&temp);
    fs::create_dir_all(source.join("node_modules/pkg")).unwrap();
    fs::write(source.join("node_modules/pkg/index.js"), "module").unwrap();
    fs::create_dir_all(source.join("target/debug")).unwrap();
    fs::write(source.join("target/debug/app"), "binary").unwrap();
    fs::create_dir_all(source.join(".yarn/cache")).unwrap();
    fs::write(source.join(".yarn/cache/pkg.zip"), "cache").unwrap();
    fs::write(source.join("package.json"), "{}").unwrap();
    fs::write(source.join("Cargo.lock"), "lock").unwrap();
    let mut manager = manager(&temp);
    manager.init(&source).unwrap();

    let child = manager
        .create(create_input(source.clone(), "filtered"))
        .unwrap();

    assert!(!child.join("node_modules").exists());
    assert!(!child.join("target").exists());
    assert!(!child.join(".yarn/cache").exists());
    assert_eq!(
        fs::read_to_string(child.join("package.json")).unwrap(),
        "{}"
    );
    assert_eq!(
        fs::read_to_string(child.join("Cargo.lock")).unwrap(),
        "lock"
    );
}

#[test]
fn create_task_keeps_tracked_files_in_artifact_directories() {
    let temp = TempDir::new().unwrap();
    let source = source(&temp);
    let fixture = "fixtures/node_modules/pkg/index.js";
    fs::create_dir_all(source.join("fixtures/node_modules/pkg/dist")).unwrap();
    fs::write(source.join(fixture), "tracked").unwrap();
    fs::write(source.join(".gitignore"), "node_modules\n").unwrap();
    for args in [
        &["init", "-q"][..],
        &["add", "-f", "."],
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.org",
            "commit",
            "-qm",
            "base",
        ],
    ] {
        let status = Command::new("git").current_dir(&source).args(args).status();
        assert!(status.unwrap().success());
    }
    // Untracked neighbours are still regenerable.
    fs::write(source.join("fixtures/node_modules/pkg/dist/out.js"), "").unwrap();
    fs::create_dir_all(source.join("fixtures/node_modules/other")).unwrap();
    fs::create_dir_all(source.join("node_modules/pkg")).unwrap();
    let mut manager = manager(&temp);
    manager.init(&source).unwrap();

    let child = manager
        .create_task(
            create_input(source.clone(), "feature"),
            CreateOptions::default(),
        )
        .unwrap();

    assert_eq!(fs::read_to_string(child.join(fixture)).unwrap(), "tracked");
    assert!(!child.join("fixtures/node_modules/pkg/dist").exists());
    assert!(!child.join("fixtures/node_modules/other").exists());
    assert!(!child.join("node_modules").exists());
}

#[test]
fn create_copies_a_git_directory_without_an_index() {
    let temp = TempDir::new().unwrap();
    let source = source(&temp);
    fs::create_dir_all(source.join(".git/objects")).unwrap();
    fs::create_dir(source.join("dist")).unwrap();
    let mut manager = manager(&temp);
    manager.init(&source).unwrap();

    let child = manager
        .create(create_input(source.clone(), "no-index"))
        .unwrap();

    assert!(child.join(".git/objects").exists());
    assert!(!child.join("dist").exists());
}

#[test]
fn create_copy_all_preserves_regenerable_artifacts() {
    let temp = TempDir::new().unwrap();
    let source = source(&temp);
    fs::create_dir_all(source.join("node_modules/pkg")).unwrap();
    fs::write(source.join("node_modules/pkg/index.js"), "module").unwrap();
    let mut manager = manager(&temp);
    manager.init(&source).unwrap();

    let child = manager
        .create_with_options(
            create_input(source.clone(), "copy-all"),
            create_options(CopyMode::All, HookMode::Run),
        )
        .unwrap();

    assert_eq!(
        fs::read_to_string(child.join("node_modules/pkg/index.js")).unwrap(),
        "module"
    );
}

#[test]
fn create_runs_postcreate_hooks_in_destination_order() {
    let temp = TempDir::new().unwrap();
    let source = source(&temp);
    fs::write(
        source.join(".rift.toml"),
        r#"
version = 1

[[hooks.postcreate]]
run = "echo first >> hook.log"

[[hooks.postcreate]]
run = "echo second >> hook.log"
"#,
    )
    .unwrap();
    let mut manager = manager(&temp);
    manager.init(&source).unwrap();

    let child = manager.create(create_input(source, "hooks")).unwrap();
    let log = fs::read_to_string(child.join("hook.log")).unwrap();

    assert!(log.find("first").unwrap() < log.find("second").unwrap());
}

#[test]
fn postcreate_failure_leaves_registered_workspace() {
    let temp = TempDir::new().unwrap();
    let source = source(&temp);
    fs::write(
        source.join(".rift.toml"),
        r#"
version = 1

[[hooks.postcreate]]
run = "echo before >> hook.log"

[[hooks.postcreate]]
run = "exit 7"

[[hooks.postcreate]]
run = "echo after >> hook.log"
"#,
    )
    .unwrap();
    let mut manager = manager(&temp);
    manager.init(&source).unwrap();
    let expected = child_path(&source, "hook-failure");

    let error = manager
        .create(create_input(source.clone(), "hook-failure"))
        .unwrap_err();

    assert!(matches!(
        error,
        Error::HookFailed { path, .. } if path == expected
    ));
    assert!(expected.exists());
    assert_eq!(manager.list(&source).unwrap(), vec![expected.clone()]);
    let log = fs::read_to_string(expected.join("hook.log")).unwrap();
    assert!(log.contains("before"));
    assert!(!log.contains("after"));
}

#[test]
fn hook_skip_ignores_invalid_config() {
    let temp = TempDir::new().unwrap();
    let source = source(&temp);
    fs::write(source.join(".rift.toml"), "version = 2\n").unwrap();
    let mut manager = manager(&temp);
    manager.init(&source).unwrap();

    let child = manager
        .create_with_options(
            create_input(source, "skip-hooks"),
            create_options(CopyMode::Filtered, HookMode::Skip),
        )
        .unwrap();

    assert!(child.join(".rift.toml").exists());
}

#[test]
fn invalid_hook_config_fails_before_copying() {
    let temp = TempDir::new().unwrap();
    let source = source(&temp);
    fs::write(source.join(".rift.toml"), "version = 2\n").unwrap();
    let mut manager = manager(&temp);
    manager.init(&source).unwrap();
    let expected = child_path(&source, "invalid-config");

    let error = manager
        .create(create_input(source, "invalid-config"))
        .unwrap_err();

    assert!(matches!(error, Error::InvalidConfig { .. }));
    assert!(!expected.exists());
}

#[test]
fn corrupt_and_unknown_markers_are_rejected() {
    let temp = TempDir::new().unwrap();
    let source = source(&temp);
    let nested = source.join("nested");
    fs::create_dir(&nested).unwrap();
    let mut manager = manager(&temp);
    manager.init(&source).unwrap();
    fs::write(source.join(".rift"), "unknown\n").unwrap();
    assert!(matches!(
        manager.list(&nested),
        Err(Error::UnknownMarker(_))
    ));

    let id = manager.registry.record_at(&source).unwrap().unwrap().id;
    fs::write(source.join(".rift"), format!("{id}\n")).unwrap();
    let other = temp.path().join("other");
    fs::create_dir(&other).unwrap();
    fs::write(other.join(".rift"), format!("{id}\n")).unwrap();
    assert!(matches!(
        manager.list(&other),
        Err(Error::MarkerMismatch(_))
    ));
}

#[test]
fn removal_rejects_marker_mismatch_and_existing_trash_target() {
    let temp = TempDir::new().unwrap();
    let source = source(&temp);
    let mut manager = manager(&temp);
    manager.init(&source).unwrap();
    let child = manager
        .create(Create::new(source.clone()).named("child"))
        .unwrap();
    let id = marker_id(&child);
    fs::write(child.join(".rift"), "wrong\n").unwrap();
    assert!(matches!(
        manager.remove(&child),
        Err(Error::UnknownMarker(_))
    ));
    fs::write(
        child.join(".rift"),
        fs::read_to_string(source.join(".rift")).unwrap(),
    )
    .unwrap();
    assert!(matches!(
        manager.remove(&child),
        Err(Error::MarkerMismatch(_))
    ));
    fs::write(child.join(".rift"), format!("{id}\n")).unwrap();
    let trash = trash_path(&id, &child).unwrap();
    fs::create_dir_all(&trash).unwrap();
    assert!(matches!(
        manager.remove(&child),
        Err(Error::AlreadyExists(_))
    ));
}

#[test]
fn gc_forgets_a_trashed_path_already_removed_on_disk() {
    let temp = TempDir::new().unwrap();
    let source = source(&temp);
    let mut manager = manager(&temp);
    manager.init(&source).unwrap();
    let child = manager.create(Create::new(source).named("child")).unwrap();
    let id = marker_id(&child);
    let trash = trash_path(&id, &child).unwrap();
    manager.remove(&child).unwrap();
    fs::remove_dir_all(&trash).unwrap();

    assert_eq!(manager.gc().unwrap(), vec![trash]);
}

#[test]
fn operations_use_the_nearest_ancestor_marker() {
    let temp = TempDir::new().unwrap();
    let source = source(&temp);
    let nested = source.join("packages/app");
    fs::create_dir_all(&nested).unwrap();
    let mut manager = manager(&temp);
    manager.init(&source).unwrap();

    let child = manager.create(Create::new(nested).named("nested")).unwrap();
    fs::create_dir(child.join("deep")).unwrap();

    assert_eq!(
        manager.list(source.join("packages")).unwrap(),
        vec![child.clone()]
    );
    assert_eq!(manager.ancestors(child.join("deep")).unwrap(), vec![source]);
}

#[test]
fn operations_without_a_marker_explain_how_to_initialize() {
    let temp = TempDir::new().unwrap();
    let source = source(&temp);
    let nested = source.join("nested");
    fs::create_dir(&nested).unwrap();
    let manager = manager(&temp);

    assert!(matches!(
        manager.list(&nested),
        Err(Error::WorkspaceNotInitialized(path)) if path == nested
    ));
}

#[test]
fn init_restores_a_deleted_marker_for_an_existing_workspace() {
    let temp = TempDir::new().unwrap();
    let source = source(&temp);
    let nested = source.join("nested");
    fs::create_dir(&nested).unwrap();
    let mut manager = manager(&temp);
    manager.init(&source).unwrap();
    let id = fs::read_to_string(source.join(".rift")).unwrap();
    fs::remove_file(source.join(".rift")).unwrap();

    assert!(matches!(
        manager.list(&nested),
        Err(Error::MissingMarker(path)) if path == source
    ));

    manager.init(&source).unwrap();
    assert_eq!(fs::read_to_string(source.join(".rift")).unwrap(), id);
    assert!(manager.list(&nested).unwrap().is_empty());
}

struct InitializingStrategy {
    initialized: Rc<Cell<bool>>,
}

impl Strategy for InitializingStrategy {
    fn copy_directory(&self, _from: &Path, _to: &Path, _what: Contents) -> Result<CopiedFiles> {
        unreachable!()
    }

    fn initialize_directory(
        &self,
        _path: &Path,
        _progress: &mut dyn FnMut(InitProgress),
    ) -> Result<StrategyInit> {
        self.initialized.set(true);
        Ok(StrategyInit::Converted)
    }
}

#[test]
fn init_continues_initialization_after_restoring_a_marker() {
    let temp = TempDir::new().unwrap();
    let source = source(&temp);
    let mut registered = manager(&temp);
    registered.init(&source).unwrap();
    fs::remove_file(source.join(".rift")).unwrap();
    drop(registered);
    let initialized = Rc::new(Cell::new(false));
    let mut manager = Manager::with_strategy(
        temp.path().join("registry.sqlite"),
        Box::new(InitializingStrategy {
            initialized: initialized.clone(),
        }),
    )
    .unwrap();

    assert_eq!(manager.init(&source).unwrap(), InitOutcome::Converted);
    assert!(initialized.get());
    assert!(source.join(".rift").exists());
}

#[test]
fn init_registers_exactly_the_requested_directory() {
    let temp = TempDir::new().unwrap();
    let source = source(&temp);
    let nested = source.join("nested");
    fs::create_dir(&nested).unwrap();
    run(&source, &["init"]);
    let mut manager = manager(&temp);

    manager.init(&nested).unwrap();
    assert!(!source.join(".rift").exists());
    assert!(nested.join(".rift").exists());
}

#[test]
fn create_generates_readable_names_independent_of_ulid_identity() {
    let temp = TempDir::new().unwrap();
    let source = source(&temp);
    let mut manager = manager(&temp);
    manager.init(&source).unwrap();

    let destination = manager.create(Create::new(source)).unwrap();
    let name = destination.file_name().unwrap().to_str().unwrap();
    let parts = name.split('-').collect::<Vec<_>>();
    let id = fs::read_to_string(destination.join(".rift")).unwrap();
    let id = id.trim();

    assert_eq!(parts.len(), 2);
    assert!(
        parts[0]
            .chars()
            .all(|character| character.is_ascii_lowercase())
    );
    assert!(
        parts[1]
            .chars()
            .all(|character| character.is_ascii_lowercase())
    );
    assert!(Ulid::from_string(id).is_ok());
    assert_ne!(name, id);
}

#[test]
fn remove_trashes_a_full_subtree_and_gc_deletes_it() {
    let temp = TempDir::new().unwrap();
    let source = source(&temp);
    let mut manager = manager(&temp);
    manager.init(&source).unwrap();
    let first = manager
        .create(Create::new(source.clone()).named("first"))
        .unwrap();
    let second = manager
        .create(Create::new(first.clone()).named("second"))
        .unwrap();

    let first_id = marker_id(&first);
    let first_trash = trash_path(&first_id, &first).unwrap();
    let second_id = marker_id(&second);
    let second_trash = trash_path(&second_id, &second).unwrap();

    manager.remove(&first).unwrap();

    assert!(!first.exists());
    assert!(!second.exists());
    assert!(first_trash.exists());
    assert!(second_trash.exists());
    assert!(manager.list(&source).unwrap().is_empty());
    let deleted = manager.gc().unwrap();
    assert!(deleted.contains(&second_trash));
    assert!(deleted.contains(&first_trash));
    assert_eq!(deleted.len(), 2);
    assert!(!first_trash.exists());
    assert!(!second_trash.exists());
}

#[test]
fn remove_on_a_registered_root_unregisters_it_and_trashes_descendants() {
    let temp = TempDir::new().unwrap();
    let source = source(&temp);
    let mut manager = manager(&temp);
    manager.init(&source).unwrap();
    let first = manager
        .create(Create::new(source.clone()).named("first"))
        .unwrap();
    let second = manager
        .create(Create::new(first.clone()).named("second"))
        .unwrap();
    let first_id = marker_id(&first);
    let first_trash = trash_path(&first_id, &first).unwrap();
    let second_id = marker_id(&second);
    let second_trash = trash_path(&second_id, &second).unwrap();

    manager.remove(&source).unwrap();

    assert!(source.exists());
    assert!(!source.join(".rift").exists());
    assert!(!first.exists());
    assert!(!second.exists());
    assert!(first_trash.exists());
    assert!(second_trash.exists());
    assert!(matches!(
        manager.list(&source),
        Err(Error::WorkspaceNotInitialized(_))
    ));
    let deleted = manager.gc().unwrap();
    assert!(deleted.contains(&first_trash));
    assert!(deleted.contains(&second_trash));
}

#[test]
fn remove_on_a_registered_root_tolerates_missing_descendants() {
    let temp = TempDir::new().unwrap();
    let source = source(&temp);
    let mut manager = manager(&temp);
    manager.init(&source).unwrap();
    let first = manager
        .create(Create::new(source.clone()).named("first"))
        .unwrap();
    fs::remove_dir_all(&first).unwrap();

    manager.remove(&source).unwrap();

    assert!(source.exists());
    assert!(!source.join(".rift").exists());
    assert!(matches!(
        manager.list(&source),
        Err(Error::WorkspaceNotInitialized(_))
    ));
}

#[test]
fn remove_all_deletes_descendants_and_preserves_the_selected_workspace() {
    let temp = TempDir::new().unwrap();
    let source = source(&temp);
    let mut manager = manager(&temp);
    manager.init(&source).unwrap();
    let first = manager
        .create(Create::new(source.clone()).named("first"))
        .unwrap();
    let second = manager
        .create(Create::new(first.clone()).named("second"))
        .unwrap();
    let sibling = manager
        .create(Create::new(source.clone()).named("sibling"))
        .unwrap();
    let first_id = marker_id(&first);
    let first_trash = trash_path(&first_id, &first).unwrap();

    let removed = manager.remove_all(&source).unwrap();
    assert_eq!(removed[0], second);
    assert!(removed.contains(&first));
    assert!(removed.contains(&sibling));
    assert_eq!(removed.len(), 3);
    assert!(source.exists());
    assert!(!first.exists());
    assert!(first_trash.exists());
    assert!(manager.list(&source).unwrap().is_empty());
}

#[test]
fn remove_all_preserves_a_nested_selected_rift() {
    let temp = TempDir::new().unwrap();
    let source = source(&temp);
    let mut manager = manager(&temp);
    manager.init(&source).unwrap();
    let first = manager.create(Create::new(source).named("first")).unwrap();
    let second = manager
        .create(Create::new(first.clone()).named("second"))
        .unwrap();

    assert_eq!(manager.remove_all(&first).unwrap(), vec![second]);
    assert!(first.exists());
    assert!(manager.list(&first).unwrap().is_empty());
}

#[test]
fn remove_refuses_a_subtree_with_an_unlinked_move() {
    let temp = TempDir::new().unwrap();
    let source = source(&temp);
    let mut manager = manager(&temp);
    manager.init(&source).unwrap();
    let first = manager
        .create(Create::new(source.clone()).named("first"))
        .unwrap();
    let second = manager
        .create(Create::new(first.clone()).named("second"))
        .unwrap();
    fs::rename(&second, temp.path().join("moved")).unwrap();

    assert!(matches!(manager.remove(&first), Err(Error::MissingRift(_))));
    assert!(first.exists());
}

#[test]
fn gc_removes_trashed_entries() {
    let temp = TempDir::new().unwrap();
    let source = source(&temp);
    let mut manager = manager(&temp);
    manager.init(&source).unwrap();
    let first = manager
        .create(Create::new(source.clone()).named("first"))
        .unwrap();
    let second = manager
        .create(Create::new(first.clone()).named("second"))
        .unwrap();
    let first_id = marker_id(&first);
    let second_id = marker_id(&second);
    let first_trash = trash_path(&first_id, &first).unwrap();
    let second_trash = trash_path(&second_id, &second).unwrap();
    manager.remove(&first).unwrap();

    let deleted = manager.gc().unwrap();
    assert!(deleted.contains(&second_trash));
    assert!(deleted.contains(&first_trash));
    assert_eq!(deleted.len(), 2);
    assert!(manager.list(&source).unwrap().is_empty());
}

#[test]
fn gc_has_no_effect_on_active_rifts() {
    let temp = TempDir::new().unwrap();
    let source = source(&temp);
    let mut manager = manager(&temp);
    manager.init(&source).unwrap();
    let first = manager
        .create(Create::new(source.clone()).named("first"))
        .unwrap();
    let second = manager
        .create(Create::new(first.clone()).named("second"))
        .unwrap();
    assert!(manager.gc().unwrap().is_empty());
    assert_eq!(manager.ancestors(&second).unwrap(), vec![first, source]);
}

#[test]
fn gc_prunes_active_entries_deleted_outside_rift() {
    let temp = TempDir::new().unwrap();
    let source = source(&temp);
    let mut manager = manager(&temp);
    manager.init(&source).unwrap();
    let first = manager
        .create(Create::new(source.clone()).named("first"))
        .unwrap();
    let second = manager
        .create(Create::new(first.clone()).named("second"))
        .unwrap();
    fs::remove_dir_all(&first).unwrap();
    fs::remove_dir_all(&second).unwrap();

    let removed = manager.gc().unwrap();
    assert!(removed.contains(&first));
    assert!(removed.contains(&second));
    assert!(manager.list(&source).unwrap().is_empty());
}

#[test]
fn gc_preserves_missing_active_parent_with_an_existing_descendant() {
    let temp = TempDir::new().unwrap();
    let source = source(&temp);
    let mut manager = manager(&temp);
    manager.init(&source).unwrap();
    let first = manager
        .create(Create::new(source.clone()).named("first"))
        .unwrap();
    let second = manager
        .create(Create::new(first.clone()).named("second"))
        .unwrap();
    fs::remove_dir_all(&first).unwrap();

    assert!(manager.gc().unwrap().is_empty());
    assert_eq!(manager.list(&source).unwrap(), vec![first]);
    assert_eq!(
        manager.ancestors(&second).unwrap(),
        vec![source.parent().unwrap().join(".rifts/app/first"), source]
    );
}

#[test]
fn git_copy_detaches_head_and_preserves_dirty_state() {
    let temp = TempDir::new().unwrap();
    let source = source(&temp);
    run(&source, &["init"]);
    run(&source, &["config", "user.email", "test@example.com"]);
    run(&source, &["config", "user.name", "Test"]);
    run(&source, &["add", "file.txt"]);
    run(&source, &["commit", "-m", "initial"]);
    fs::write(source.join("file.txt"), "changed").unwrap();
    run(&source, &["add", "file.txt"]);
    fs::write(source.join("untracked.txt"), "new").unwrap();
    let mut manager = manager(&temp);
    manager.init(&source).unwrap();

    let destination = manager
        .create(Create::new(source.clone()).named("git"))
        .unwrap();

    let source_commit = Command::new("git")
        .arg("-C")
        .arg(&source)
        .args(["rev-parse", "--verify", "HEAD^{commit}"])
        .output()
        .unwrap();
    assert!(
        !Command::new("git")
            .arg("-C")
            .arg(&destination)
            .args(["symbolic-ref", "-q", "HEAD"])
            .status()
            .unwrap()
            .success()
    );
    assert_eq!(
        fs::read_to_string(destination.join(".git/HEAD")).unwrap(),
        format!(
            "{}\n",
            String::from_utf8_lossy(&source_commit.stdout).trim()
        )
    );
    let staged = Command::new("git")
        .arg("-C")
        .arg(&destination)
        .args(["diff", "--cached", "--name-only"])
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&staged.stdout).contains("file.txt"));
    assert!(destination.join("untracked.txt").exists());
    let status = Command::new("git")
        .arg("-C")
        .arg(&destination)
        .args(["status", "--porcelain", "--", ".rift"])
        .output()
        .unwrap();
    assert!(status.stdout.is_empty());
}

#[test]
fn git_copy_peels_symbolic_tag_heads_to_commits() {
    let temp = TempDir::new().unwrap();
    let source = source(&temp);
    run(&source, &["init"]);
    run(&source, &["config", "user.email", "test@example.com"]);
    run(&source, &["config", "user.name", "Test"]);
    run(&source, &["add", "file.txt"]);
    run(&source, &["commit", "-m", "initial"]);
    run(&source, &["tag", "-a", "release", "-m", "release"]);
    run(&source, &["symbolic-ref", "HEAD", "refs/tags/release"]);
    let expected = Command::new("git")
        .arg("-C")
        .arg(&source)
        .args(["rev-parse", "--verify", "HEAD^{commit}"])
        .output()
        .unwrap();
    let mut manager = manager(&temp);
    manager.init(&source).unwrap();

    let destination = manager
        .create(Create::new(source).named("tag-head"))
        .unwrap();

    assert_eq!(
        fs::read_to_string(destination.join(".git/HEAD")).unwrap(),
        format!("{}\n", String::from_utf8_lossy(&expected.stdout).trim())
    );
}

#[test]
fn create_requires_an_initialized_workspace() {
    let temp = TempDir::new().unwrap();
    let source = source(&temp);
    let mut manager = manager(&temp);

    assert!(matches!(
        manager.create(Create::new(source.clone()).named("unsafe")),
        Err(Error::WorkspaceNotInitialized(_))
    ));
    assert!(!source.join(".rift").exists());
}

#[test]
fn unsafe_git_states_are_rejected_after_initialization() {
    let temp = TempDir::new().unwrap();
    let source = source(&temp);
    run(&source, &["init"]);
    let mut manager = manager(&temp);
    manager.init(&source).unwrap();

    for state in [
        "MERGE_HEAD",
        "CHERRY_PICK_HEAD",
        "REVERT_HEAD",
        "BISECT_LOG",
        "rebase-merge",
        "rebase-apply",
        "index.lock",
        "HEAD.lock",
    ] {
        let marker = source.join(".git").join(state);
        if state.starts_with("rebase-") {
            fs::create_dir(&marker).unwrap();
        } else {
            fs::write(&marker, "commit").unwrap();
        }
        let name = format!("unsafe-{state}");
        let expected = child_path(&source, &name);

        let error = manager
            .create(Create::new(source.clone()).named(name))
            .unwrap_err();

        assert!(matches!(error, Error::UnsafeGit(message) if message.contains(state)));
        assert!(!expected.exists());
        assert!(manager.list(&source).unwrap().is_empty());
        if marker.is_dir() {
            fs::remove_dir(&marker).unwrap();
        } else {
            fs::remove_file(&marker).unwrap();
        }
    }
}

#[test]
fn linked_git_worktree_source_is_rejected_after_initialization() {
    let temp = TempDir::new().unwrap();
    let source = source(&temp);
    run(&source, &["init"]);
    let mut manager = manager(&temp);
    manager.init(&source).unwrap();
    fs::remove_dir_all(source.join(".git")).unwrap();
    fs::write(source.join(".git"), "gitdir: ../linked/.git").unwrap();

    let error = manager
        .create(Create::new(source.clone()).named("linked-worktree"))
        .unwrap_err();

    assert!(matches!(error, Error::UnsafeGit(message) if message.contains("linked")));
    assert!(!child_path(&source, "linked-worktree").exists());
    assert!(manager.list(&source).unwrap().is_empty());
}

struct PartialFailureStrategy;

impl Strategy for PartialFailureStrategy {
    fn copy_directory(&self, _from: &Path, to: &Path, _what: Contents) -> Result<CopiedFiles> {
        // Were this killed here, nobody would take what is left for a workspace.
        let name = to.file_name().unwrap().to_str().unwrap();
        assert!(name.starts_with(".rift-") && name.ends_with(".partial"));
        fs::create_dir(to)?;
        fs::write(to.join("copied-before-failure.txt"), "partial")?;
        fs::create_dir(to.join("nested"))?;
        fs::write(to.join("nested/file.txt"), "partial")?;
        Err(Error::CowUnavailable("partial failure".into()))
    }
}

#[test]
fn partial_copy_failure_removes_child_and_registry_row() {
    let temp = TempDir::new().unwrap();
    let source = source(&temp);
    let mut manager = Manager::with_strategy(
        temp.path().join("registry.sqlite"),
        Box::new(PartialFailureStrategy),
    )
    .unwrap();
    manager.init(&source).unwrap();
    let expected = child_path(&source, "partial");

    let error = manager
        .create(Create::new(source.clone()).named("partial"))
        .unwrap_err();

    assert!(matches!(error, Error::CowUnavailable(message) if message == "partial failure"));
    assert!(source.join(".rift").exists());
    assert!(!expected.exists());
    assert!(manager.list(&source).unwrap().is_empty());
}

#[cfg(unix)]
#[test]
fn unreadable_source_file_failure_removes_child_and_registry_row() {
    if running_as_root() {
        return;
    }
    let temp = TempDir::new().unwrap();
    let source = source(&temp);
    let secret = source.join("secret.txt");
    fs::write(&secret, "secret").unwrap();
    let mut manager = manager(&temp);
    manager.init(&source).unwrap();
    fs::set_permissions(&secret, fs::Permissions::from_mode(0o000)).unwrap();

    let result = manager.create(Create::new(source.clone()).named("unreadable-file"));
    fs::set_permissions(&secret, fs::Permissions::from_mode(0o600)).unwrap();
    let error = result.unwrap_err();

    assert!(matches!(error, Error::Io(_)));
    assert!(source.join(".rift").exists());
    assert!(!child_path(&source, "unreadable-file").exists());
    assert!(manager.list(&source).unwrap().is_empty());
}

#[cfg(unix)]
#[test]
fn unreadable_source_directory_failure_removes_child_and_registry_row() {
    if running_as_root() {
        return;
    }
    let temp = TempDir::new().unwrap();
    let source = source(&temp);
    let secret = source.join("secret");
    fs::create_dir(&secret).unwrap();
    fs::write(secret.join("file.txt"), "secret").unwrap();
    let mut manager = manager(&temp);
    manager.init(&source).unwrap();
    fs::set_permissions(&secret, fs::Permissions::from_mode(0o000)).unwrap();

    let result = manager.create(Create::new(source.clone()).named("unreadable-directory"));
    fs::set_permissions(&secret, fs::Permissions::from_mode(0o700)).unwrap();
    let error = result.unwrap_err();

    assert!(matches!(error, Error::Walk(_) | Error::Io(_)));
    assert!(source.join(".rift").exists());
    assert!(!child_path(&source, "unreadable-directory").exists());
    assert!(manager.list(&source).unwrap().is_empty());
}

#[cfg(unix)]
#[test]
fn unwritable_destination_parent_failure_leaves_no_child_or_registry_row() {
    if running_as_root() {
        return;
    }
    let temp = TempDir::new().unwrap();
    let source = source(&temp);
    let parent = temp.path().join("readonly");
    fs::create_dir(&parent).unwrap();
    let mut manager = manager(&temp);
    manager.init(&source).unwrap();
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o500)).unwrap();

    let result = manager.create(
        Create::new(source.clone())
            .named("blocked")
            .with_storage(Some(parent.clone())),
    );
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o700)).unwrap();
    let error = result.unwrap_err();

    assert!(matches!(error, Error::Io(_)));
    assert!(source.join(".rift").exists());
    assert!(!parent.join("blocked").exists());
    assert!(manager.list(&source).unwrap().is_empty());
}

#[test]
fn unavailable_cow_does_not_create_a_child() {
    let temp = TempDir::new().unwrap();
    let source = source(&temp);
    let mut manager = Manager::with_strategy(
        temp.path().join("registry.sqlite"),
        Box::new(FailureStrategy),
    )
    .unwrap();
    manager.init(&source).unwrap();

    assert!(matches!(
        manager.create(Create::new(source.clone()).named("failure")),
        Err(Error::CowUnavailable(_))
    ));
    assert!(source.join(".rift").exists());
    assert!(manager.list(&source).unwrap().is_empty());
}

#[cfg(unix)]
fn running_as_root() -> bool {
    // SAFETY: geteuid has no preconditions and only reads the process identity.
    unsafe { libc::geteuid() == 0 }
}

fn run(path: &Path, args: &[&str]) {
    assert!(
        Command::new("git")
            .arg("-C")
            .arg(path)
            .args(args)
            .status()
            .unwrap()
            .success()
    );
}

fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(dir)
        .args(["-c", "user.name=Test", "-c", "user.email=test@example.org"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

/// Copies one half of the source before `meanwhile`, and the other after it.
struct BusySourceStrategy {
    meanwhile: fn(&Path),
}

impl Strategy for BusySourceStrategy {
    fn copy_directory(&self, from: &Path, to: &Path, what: Contents) -> Result<CopiedFiles> {
        TestStrategy.copy_directory(from, to, what)?;
        (self.meanwhile)(from);
        fs::copy(from.join("two.txt"), to.join("two.txt"))?;
        let _ = fs::copy(from.join("new.txt"), to.join("new.txt"));
        Ok(CopiedFiles::new())
    }
}

#[test]
fn a_task_starts_from_a_commit_whatever_happens_in_the_root_meanwhile() {
    fn pull(root: &Path) {
        for name in ["one.txt", "two.txt", "new.txt"] {
            fs::write(root.join(name), "newer").unwrap();
        }
        git(root, &["add", "."]);
        git(root, &["commit", "-qm", "newer"]);
    }
    fn edit(root: &Path) {
        for name in ["one.txt", "two.txt", "new.txt"] {
            fs::write(root.join(name), "unsaved").unwrap();
        }
    }
    for (meanwhile, expected) in [(pull as fn(&Path), "newer"), (edit, "older")] {
        let temp = TempDir::new().unwrap();
        let source = source(&temp);
        git(&source, &["init", "-q"]);
        for name in ["one.txt", "two.txt"] {
            fs::write(source.join(name), "older").unwrap();
        }
        git(&source, &["add", "."]);
        git(&source, &["commit", "-qm", "older"]);
        let mut manager = Manager::with_strategy(
            temp.path().join("registry.sqlite"),
            Box::new(BusySourceStrategy { meanwhile }),
        )
        .unwrap();
        manager.init(&source).unwrap();

        let task = manager
            .create_task(
                create_input(source.clone(), "task"),
                CreateOptions::default(),
            )
            .unwrap();

        assert_eq!(git(&task, &["status", "--porcelain"]), "");
        for name in ["one.txt", "two.txt"] {
            assert_eq!(fs::read_to_string(task.join(name)).unwrap(), expected);
        }
        assert_eq!(task.join("new.txt").exists(), expected == "newer");
        // What was not committed is where it was written.
        let root = fs::read_to_string(source.join("one.txt")).unwrap();
        assert_eq!(
            root,
            if expected == "newer" {
                "newer"
            } else {
                "unsaved"
            }
        );
    }
}

#[test]
fn a_task_from_a_changed_root_is_refused_before_anything_is_copied() {
    let temp = TempDir::new().unwrap();
    let source = source(&temp);
    git(&source, &["init", "-q"]);
    git(&source, &["add", "."]);
    git(&source, &["commit", "-qm", "base"]);
    fs::create_dir(source.join("dist")).unwrap();
    fs::write(source.join("dist/new"), "ignored by nobody").unwrap();
    assert!(task::check_root(&source, true).is_ok());
    assert!(task::check_root(&source, false).is_err());
    fs::write(source.join("file.txt"), "unsaved").unwrap();
    // That one would fail in another way.
    let mut manager = Manager::with_strategy(
        temp.path().join("registry.sqlite"),
        Box::new(FailureStrategy),
    )
    .unwrap();
    manager.init(&source).unwrap();
    let error = manager
        .create_task(
            create_input(source.clone(), "task"),
            CreateOptions::default(),
        )
        .unwrap_err();
    assert!(error.to_string().contains("uncommitted changes"), "{error}");
}

#[test]
fn a_task_starts_without_the_directories_that_the_project_leaves_out() {
    let temp = TempDir::new().unwrap();
    let source = source(&temp);
    git(&source, &["init", "-q", "-b", "main"]);
    let left_out = "vendor/.repos/one.txt";
    for name in [left_out, "vendor/kept.txt", "src/vendor/.repos/kept.txt"] {
        fs::create_dir_all(source.join(name).parent().unwrap()).unwrap();
        fs::write(source.join(name), "text").unwrap();
    }
    let config = "version = 1\n[tasks]\nleave_out = [\"vendor/.repos\"]\n";
    fs::write(source.join(".rift.toml"), config).unwrap();
    git(&source, &["add", "."]);
    git(&source, &["commit", "-qm", "base"]);
    let mut manager = manager(&temp);
    manager.init(&source).unwrap();

    let input = || create_input(source.clone(), "task");
    let task = manager
        .create_task(input(), CreateOptions::default())
        .unwrap();
    assert!(!task.join("vendor/.repos").exists());
    assert!(task.join("vendor/kept.txt").exists());
    assert!(task.join("src/vendor/.repos/kept.txt").exists());
    assert_eq!(git(&task, &["status", "--porcelain"]), "");
    assert_eq!(git(&task, &["show", &format!("HEAD:{left_out}")]), "text");

    // Commits of either side keep it, and so does what the root changes there.
    fs::write(task.join("file.txt"), "mine").unwrap();
    git(&task, &["commit", "-qam", "mine"]);
    fs::write(source.join(left_out), "newer").unwrap();
    git(&source, &["commit", "-qam", "newer"]);
    git(
        &task,
        &[
            "pull",
            "-q",
            "--no-rebase",
            "--no-edit",
            source.to_str().unwrap(),
            "main",
        ],
    );
    assert_eq!(git(&task, &["show", &format!("HEAD:{left_out}")]), "newer");
    assert!(!task.join("vendor/.repos").exists());
    git(&task, &["sparse-checkout", "disable"]);
    assert_eq!(fs::read_to_string(task.join(left_out)).unwrap(), "newer");
    assert_eq!(git(&task, &["status", "--porcelain"]), "");

    // A copy that is no task, or a full one, has it.
    let options = create_options(CopyMode::All, HookMode::Run);
    let full = Create::new(source.clone()).named("full");
    let full = manager.create_task(full, options).unwrap();
    let snapshot = manager
        .create(create_input(source.clone(), "snapshot"))
        .unwrap();
    for copy in [full, snapshot] {
        assert!(copy.join(left_out).exists());
        assert_eq!(git(&copy, &["status", "--porcelain"]), "");
    }
}

/// Git in the copy would work on the source's files.
#[cfg(unix)]
#[test]
fn a_task_that_would_change_the_root_is_refused() {
    fn worktree(root: &Path) {
        git(root, &["config", "core.worktree", root.to_str().unwrap()]);
    }
    fn packed_refs(root: &Path) {
        git(root, &["update-ref", "refs/t3/one", "HEAD"]);
        git(root, &["pack-refs", "--all"]);
        move_out(root, ".git/packed-refs");
    }
    fn index(root: &Path) {
        move_out(root, ".git/index");
    }
    fn git_directory(root: &Path) {
        move_out(root, ".git");
    }
    fn common_directory(root: &Path) {
        let git_directory = root.join(".git");
        fs::write(
            git_directory.join("commondir"),
            git_directory.to_str().unwrap(),
        )
        .unwrap();
    }
    fn task_file(root: &Path) {
        fs::write(root.join(".git/rift-task"), "mine").unwrap();
        move_out(root, ".git/rift-task");
    }
    fn move_out(root: &Path, name: &str) {
        let moved = root.parent().unwrap().join("moved");
        fs::rename(root.join(name), &moved).unwrap();
        std::os::unix::fs::symlink(moved, root.join(name)).unwrap();
    }
    fn state(root: &Path) -> (String, String, Vec<u8>) {
        (
            git(root, &["for-each-ref"]) + &git(root, &["symbolic-ref", "HEAD"]),
            git(root, &["config", "--list", "--local"]),
            fs::read(root.join(".git/index")).unwrap(),
        )
    }
    /// A file appears in the root when its files are copied already.
    struct NewFileStrategy;
    impl Strategy for NewFileStrategy {
        fn copy_directory(&self, from: &Path, to: &Path, what: Contents) -> Result<CopiedFiles> {
            let copied = TestStrategy.copy_directory(from, to, what)?;
            fs::write(from.join("new.txt"), "unsaved")?;
            Ok(copied)
        }
    }
    let sources = [
        worktree as fn(&Path),
        packed_refs,
        index,
        git_directory,
        common_directory,
        task_file,
    ];
    for (prepare, copy_mode) in sources
        .into_iter()
        .flat_map(|source| [(source, CopyMode::Filtered), (source, CopyMode::All)])
    {
        let temp = TempDir::new().unwrap();
        let source = source(&temp);
        git(&source, &["init", "-q"]);
        git(&source, &["add", "."]);
        git(&source, &["commit", "-qm", "base"]);
        prepare(&source);
        let mut manager = Manager::with_strategy(
            temp.path().join("registry.sqlite"),
            Box::new(NewFileStrategy),
        )
        .unwrap();
        manager.init(&source).unwrap();
        let before = state(&source);
        let input = create_input(source.clone(), "task");
        let error = manager
            .create_task(input, create_options(copy_mode, HookMode::Run))
            .unwrap_err();
        assert!(matches!(error, Error::UnsafeGit(_)), "{error}");
        assert!(before == state(&source));
        assert_eq!(
            fs::read_to_string(source.join("new.txt")).unwrap(),
            "unsaved"
        );
    }
}

/// A root whose remote `origin` got another commit since, by somebody else.
fn behind(temp: &TempDir) -> (PathBuf, PathBuf, Manager) {
    let source = source(temp);
    git(&source, &["init", "-q", "-b", "main"]);
    git(&source, &["add", "."]);
    git(&source, &["commit", "-qm", "old"]);
    let remote = temp.path().join("remote.git");
    let (from, to) = (source.to_str().unwrap(), remote.to_str().unwrap());
    git(temp.path(), &["clone", "-q", "--bare", from, to]);
    git(&source, &["remote", "add", "origin", to]);
    git(&source, &["fetch", "-q", "origin"]);
    git(&source, &["remote", "set-head", "origin", "main"]);
    let mut manager = manager(temp);
    manager.init(&source).unwrap();
    advance(temp, "newer");
    (source, remote, manager)
}

fn advance(temp: &TempDir, contents: &str) {
    let other = temp.path().join("other");
    if !other.exists() {
        let remote = temp.path().join("remote.git");
        let (from, to) = (remote.to_str().unwrap(), other.to_str().unwrap());
        git(temp.path(), &["clone", "-q", from, to]);
    }
    fs::write(other.join("file.txt"), contents).unwrap();
    fs::write(other.join("added.txt"), contents).unwrap();
    git(&other, &["add", "."]);
    git(&other, &["commit", "-qm", contents]);
    git(&other, &["push", "-q", "origin", "HEAD:main"]);
}

fn task(manager: &mut Manager, root: &Path, name: &str) -> PathBuf {
    let input = create_input(root.to_owned(), name);
    let task = manager
        .create_task(input, CreateOptions::default())
        .unwrap();
    assert_eq!(git(&task, &["status", "--porcelain"]), "");
    assert_eq!(
        git(&task, &["branch", "--show-current"]).trim(),
        name,
        "a task is on its own branch"
    );
    task
}

fn commit_of(dir: &Path, name: &str) -> String {
    git(dir, &["rev-parse", name]).trim().to_owned()
}

#[test]
fn a_task_starts_from_the_newest_default_branch_and_lands_from_there() {
    let temp = TempDir::new().unwrap();
    let (root, remote, mut manager) = behind(&temp);
    let old = commit_of(&root, "HEAD");
    let newest = commit_of(&remote, "main");

    let first = task(&mut manager, &root, "first");

    assert_eq!(commit_of(&first, "HEAD"), newest);
    assert_eq!(commit_of(&first, "main"), newest);
    assert_eq!(fs::read_to_string(first.join("file.txt")).unwrap(), "newer");
    assert!(first.join("added.txt").exists());
    // Others work in the root and copy it at this moment.
    assert_eq!(commit_of(&root, "HEAD"), old);
    assert_eq!(fs::read_to_string(root.join("file.txt")).unwrap(), "hello");
    assert_eq!(git(&root, &["status", "--porcelain"]), "");

    fs::write(first.join("mine.txt"), "mine").unwrap();
    git(&first, &["config", "user.name", "Test"]);
    git(&first, &["config", "user.email", "test@example.org"]);
    git(&first, &["add", "."]);
    git(&first, &["commit", "-qm", "mine"]);
    let mine = commit_of(&first, "HEAD");
    manager.land(&first, None).unwrap();
    assert_eq!(commit_of(&remote, "main"), mine);
    assert_eq!(commit_of(&root, "HEAD"), mine);
}

#[test]
fn a_task_takes_the_remote_that_the_clone_names() {
    let temp = TempDir::new().unwrap();
    let (root, remote, mut manager) = behind(&temp);
    // As in a fork: `origin` has newer commits too, but they are not ours.
    let upstream = temp.path().join("upstream.git");
    git(&root, &["remote", "rename", "origin", "fork"]);
    let (from, to) = (remote.to_str().unwrap(), upstream.to_str().unwrap());
    git(temp.path(), &["clone", "-q", "--bare", from, to]);
    git(&root, &["remote", "add", "origin", to]);
    git(&root, &["config", "rift.remote", "fork"]);
    advance(&temp, "ours");

    let created = task(&mut manager, &root, "task");
    assert_eq!(commit_of(&created, "HEAD"), commit_of(&remote, "main"));
    assert_ne!(commit_of(&created, "HEAD"), commit_of(&upstream, "main"));

    // `land` knows only origin, which is somebody else's here, even while both
    // remotes have the same commits.
    git(&upstream, &["fetch", "-q", from, "+main:main"]);
    git(&created, &["config", "user.name", "Test"]);
    git(&created, &["config", "user.email", "test@example.org"]);
    git(&created, &["commit", "-qm", "mine", "--allow-empty"]);
    let error = manager.land(&created, None).unwrap_err().to_string();
    assert!(error.contains("rift.remote"), "{error}");
    assert_eq!(commit_of(&upstream, "main"), commit_of(&remote, "main"));

    // It may be the only one.
    git(&root, &["remote", "remove", "origin"]);
    let created = task(&mut manager, &root, "without-origin");
    assert_eq!(commit_of(&created, "HEAD"), commit_of(&remote, "main"));
    git(&created, &["config", "user.name", "Test"]);
    git(&created, &["config", "user.email", "test@example.org"]);
    git(&created, &["commit", "-qm", "mine", "--allow-empty"]);
    assert!(manager.land(&created, None).is_err());
    assert!(created.exists());

    // A name that is wrong is no reason to take another remote.
    git(&root, &["config", "rift.remote", "gone"]);
    let created = task(&mut manager, &root, "other");
    assert_eq!(commit_of(&created, "HEAD"), commit_of(&root, "HEAD"));
}

#[test]
fn a_task_from_a_root_with_work_of_its_own_starts_there() {
    let temp = TempDir::new().unwrap();
    let (root, _, mut manager) = behind(&temp);
    git(&root, &["switch", "-q", "-c", "feature"]);
    let created = task(&mut manager, &root, "from-feature");
    assert_eq!(commit_of(&created, "HEAD"), commit_of(&root, "feature"));

    git(&root, &["switch", "-q", "main"]);
    fs::write(root.join("own.txt"), "own").unwrap();
    git(&root, &["add", "."]);
    git(&root, &["commit", "-qm", "own"]);
    let own = commit_of(&root, "HEAD");
    let created = task(&mut manager, &root, "from-own");
    assert_eq!(commit_of(&created, "HEAD"), own);
    assert_eq!(commit_of(&root, "HEAD"), own);
    assert!(!root.join("added.txt").exists());
}

#[test]
fn asking_the_remote_changes_no_branch_of_ours() {
    let temp = TempDir::new().unwrap();
    let (root, remote, mut manager) = behind(&temp);
    git(&root, &["branch", "own"]);
    git(&root, &["branch", "only-here"]);
    let own = commit_of(&root, "own");
    let key = "remote.origin.fetch";
    git(&root, &["config", key, "+refs/heads/main:refs/heads/own"]);
    git(
        &root,
        &["config", "--add", key, "+refs/heads/*:refs/heads/*"],
    );
    git(&root, &["config", "fetch.prune", "true"]);
    let created = task(&mut manager, &root, "task");
    assert_eq!(commit_of(&created, "HEAD"), commit_of(&remote, "main"));
    for name in ["own", "only-here", "main"] {
        assert_eq!(commit_of(&root, name), own);
    }
}

#[test]
fn a_task_asks_which_branch_is_the_default_one() {
    let temp = TempDir::new().unwrap();
    let (root, remote, mut manager) = behind(&temp);
    let newest = commit_of(&remote, "main");
    git(&remote, &["branch", "feature", "main"]);
    let forget = || git(&root, &["remote", "set-head", "origin", "--delete"]);

    forget();
    let created = task(&mut manager, &root, "from-main");
    assert_eq!(commit_of(&created, "HEAD"), newest);

    // Nothing of this remote is known yet, as after `git remote add`.
    git(&root, &["remote", "rename", "origin", "fork"]);
    let refs = git(
        &root,
        &["for-each-ref", "--format=%(refname)", "refs/remotes"],
    );
    for name in refs.lines() {
        git(&root, &["update-ref", "--no-deref", "-d", name]);
    }
    git(&root, &["config", "rift.remote", "fork"]);
    let created = task(&mut manager, &root, "first-fetch");
    assert_eq!(commit_of(&created, "HEAD"), newest);
    let head = git(&root, &["symbolic-ref", "refs/remotes/fork/HEAD"]);
    assert_eq!(head.trim(), "refs/remotes/fork/main");
    git(&root, &["config", "--unset", "rift.remote"]);
    git(&root, &["remote", "rename", "fork", "origin"]);

    forget();
    git(&root, &["switch", "-q", "-c", "feature"]);
    let created = task(&mut manager, &root, "from-feature");
    assert_eq!(commit_of(&created, "HEAD"), commit_of(&root, "HEAD"));
}

/// As `core.sshCommand`: runs what Git asks for here, but only `limit` times.
#[cfg(unix)]
fn answers(temp: &TempDir, limit: u32) -> String {
    let calls = temp.path().join("calls");
    fs::write(&calls, "").unwrap();
    let calls = calls.display();
    format!(
        "f() {{ echo x >>'{calls}'; [ $(wc -l <'{calls}') -le {limit} ] || exec sleep 600; \
         for last; do :; done; eval \"$last\"; }}; f"
    )
}

#[cfg(unix)]
#[test]
fn a_partial_clone_does_not_wait_for_files_that_do_not_come() {
    let temp = TempDir::new().unwrap();
    let (root, remote, manager) = behind(&temp);
    drop(manager);
    fs::remove_dir_all(&root).unwrap();
    git(&remote, &["config", "uploadpack.allowFilter", "true"]);
    git(
        &remote,
        &["config", "uploadpack.allowAnySHA1InWant", "true"],
    );
    let url = format!("ssh://nowhere{}", remote.display());
    fs::create_dir(&root).unwrap();
    git(&root, &["init", "-q", "-b", "main"]);
    git(&root, &["config", "ssh.variant", "ssh"]);
    git(&root, &["config", "core.sshCommand", &answers(&temp, 99)]);
    git(&root, &["remote", "add", "origin", &url]);
    let filter = ["fetch", "-q", "--filter=blob:none", "origin"];
    git(&root, &filter);
    git(&root, &["remote", "set-head", "origin", "main"]);
    git(&root, &["reset", "-q", "--hard", "origin/main~1"]);
    let registry = temp.path().join("partial.sqlite");
    let mut manager = Manager::with_strategy(registry, Box::new(TestStrategy)).unwrap();
    manager.init(&root).unwrap();

    // It says which commit is the newest, but not what is in it.
    git(&root, &["config", "core.sshCommand", &answers(&temp, 1)]);
    let started = std::time::Instant::now();
    let created = task(&mut manager, &root, "task");
    let took = started.elapsed().as_secs();
    assert!((4..30).contains(&took), "{took} s");
    let calls = fs::read_to_string(temp.path().join("calls")).unwrap();
    assert_eq!(calls.lines().count(), 2);
    assert_eq!(commit_of(&created, "HEAD"), commit_of(&root, "HEAD"));

    git(&root, &["config", "core.sshCommand", &answers(&temp, 99)]);
    let created = task(&mut manager, &root, "other");
    assert_eq!(commit_of(&created, "HEAD"), commit_of(&remote, "main"));
}

#[cfg(unix)]
#[test]
fn helpers_of_a_failed_fetch_neither_delay_a_task_nor_go_on() {
    let temp = TempDir::new().unwrap();
    let (root, _, mut manager) = behind(&temp);
    let pid = temp.path().join("pid");
    let helper = "trap '' TERM; while :; do sleep 1; done";
    // Once it fails at once, once it never answers. The helper ignores both.
    for (name, then) in [("fails", "exit 1"), ("hangs", "wait")] {
        let ssh = format!(
            "sh -c \"{helper}\" & echo $! >'{}'; {then} #",
            pid.display()
        );
        git(&root, &["config", "core.sshCommand", &ssh]);
        git(&root, &["remote", "set-url", "origin", "ssh://nowhere/x"]);
        let started = std::time::Instant::now();
        let created = task(&mut manager, &root, name);
        assert_eq!(commit_of(&created, "HEAD"), commit_of(&root, "HEAD"));
        assert!(started.elapsed().as_secs() < 30);
        assert_ends(&pid);
    }
}

/// The process whose number is in the file is gone, or goes now.
#[cfg(unix)]
fn assert_ends(pid: &Path) {
    let pid = fs::read_to_string(pid).unwrap().trim().parse().unwrap();
    // SAFETY: signal 0 only asks whether the process is there.
    let is_there = || unsafe { libc::kill(pid, 0) == 0 };
    for _ in 0..500 {
        if !is_there() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    panic!("a helper goes on after its task exists");
}

#[test]
fn a_task_leaves_out_what_the_commit_it_starts_from_names() {
    let temp = TempDir::new().unwrap();
    let (root, _, mut manager) = behind(&temp);
    let other = temp.path().join("other");
    let names = |name: &str| format!("version = 1\n[tasks]\nleave_out = [\"{name}\"]\n");
    for name in ["one", "two"] {
        fs::create_dir(other.join(name)).unwrap();
        fs::write(other.join(name).join("file"), name).unwrap();
    }
    fs::write(other.join(".rift.toml"), names("one")).unwrap();
    advance(&temp, "leaves out one");
    let created = task(&mut manager, &root, "first");
    assert!(!created.join("one").exists());
    assert!(created.join("two/file").exists());

    // The root leaves out one, and the newest commit the other.
    git(&root, &["merge", "-q", "--ff-only", "origin/main"]);
    fs::write(root.join(".git/info/exclude"), "/.rift\n*.local\n").unwrap();
    fs::write(root.join("two/data.local"), "ignored").unwrap();
    fs::create_dir_all(root.join("two/deeper/still")).unwrap();
    fs::write(root.join("two/deeper/still/data.local"), "ignored").unwrap();
    fs::write(root.join("data.local"), "ignored").unwrap();
    fs::write(other.join(".rift.toml"), names("two")).unwrap();
    advance(&temp, "leaves out two");
    let created = task(&mut manager, &root, "second");
    assert!(created.join("one/file").exists());
    assert!(!created.join("two").exists());
    assert!(created.join("data.local").exists());
    assert!(root.join("two/data.local").exists());

    // Settings that cannot be read are no reason to fail either.
    fs::write(other.join(".rift.toml"), "version = 99").unwrap();
    advance(&temp, "wrong settings");
    let created = task(&mut manager, &root, "third");
    assert_eq!(commit_of(&created, "HEAD"), commit_of(&root, "HEAD"));
    assert!(!created.join("one").exists());
    assert!(created.join("two/file").exists());
}

#[test]
fn a_task_does_not_need_the_remote() {
    let temp = TempDir::new().unwrap();
    let (root, remote, mut manager) = behind(&temp);
    let known = commit_of(&remote, "main");
    let address = remote.to_str().unwrap().to_owned();
    let away = temp.path().join("away.git");

    // Nothing is known of a newer commit yet.
    fs::rename(&remote, &away).unwrap();
    let created = task(&mut manager, &root, "down");
    assert_eq!(commit_of(&created, "HEAD"), commit_of(&root, "HEAD"));

    // The root's record of the remote is as new as it gets.
    fs::rename(&away, &remote).unwrap();
    git(&root, &["fetch", "-q", "origin"]);
    fs::rename(&remote, &away).unwrap();
    let created = task(&mut manager, &root, "down-again");
    assert_eq!(commit_of(&created, "HEAD"), known);

    // A remote that never answers.
    fs::rename(&away, &remote).unwrap();
    let pid = temp.path().join("pid");
    let ssh = format!("echo $$ >'{}'; exec sleep 600 #", pid.display());
    git(&root, &["config", "core.sshCommand", &ssh]);
    git(&root, &["remote", "set-url", "origin", "ssh://nowhere/x"]);
    let started = std::time::Instant::now();
    let created = task(&mut manager, &root, "silent");
    let took = started.elapsed().as_secs();
    assert!((4..30).contains(&took), "{took} s");
    assert_eq!(commit_of(&created, "HEAD"), known);
    #[cfg(unix)]
    assert_ends(&pid);
    git(&root, &["remote", "set-url", "origin", &address]);
}

#[test]
fn a_snapshot_or_an_exact_copy_stays_at_the_commit_of_its_source() {
    let temp = TempDir::new().unwrap();
    let (root, _, mut manager) = behind(&temp);
    let state = |root: &Path| git(root, &["for-each-ref"]);
    let before = state(&root);
    let snapshot = manager
        .create(create_input(root.clone(), "snapshot"))
        .unwrap();
    let exact = create_options(CopyMode::All, HookMode::Run);
    let exact = manager
        .create_task(create_input(root.clone(), "exact"), exact)
        .unwrap();
    for copy in [snapshot, exact] {
        assert_eq!(commit_of(&copy, "HEAD"), commit_of(&root, "HEAD"));
    }
    assert_eq!(state(&root), before, "nobody asked the remote");
}

#[test]
fn a_task_runs_the_hooks_of_the_commit_it_starts_from() {
    let temp = TempDir::new().unwrap();
    let (root, _, mut manager) = behind(&temp);
    let hook = "version = 1\n[[hooks.postcreate]]\nrun = \"echo ran > hook.out\"\n";
    fs::write(temp.path().join("other/.rift.toml"), hook).unwrap();
    fs::write(temp.path().join("other/.gitignore"), "hook.out\n").unwrap();
    advance(&temp, "with a hook");
    let created = task(&mut manager, &root, "task");
    assert!(created.join("hook.out").exists());
}

#[test]
fn a_commit_that_does_not_check_out_is_no_reason_to_fail() {
    let temp = TempDir::new().unwrap();
    let (root, _, mut manager) = behind(&temp);
    // The program that this file needs is broken here.
    let other = temp.path().join("other");
    fs::write(other.join(".gitattributes"), "added.txt filter=broken\n").unwrap();
    git(&root, &["config", "filter.broken.smudge", "exit 1"]);
    git(&root, &["config", "filter.broken.required", "true"]);
    advance(&temp, "needs a filter");
    let created = task(&mut manager, &root, "task");
    assert_eq!(commit_of(&created, "HEAD"), commit_of(&root, "HEAD"));
    assert!(!created.join("added.txt").exists());
}

#[test]
fn tasks_created_at_the_same_moment_all_start_from_the_newest_commit() {
    let temp = TempDir::new().unwrap();
    let (root, remote, manager) = behind(&temp);
    drop(manager);
    let registry = temp.path().join("registry.sqlite");
    std::thread::scope(|scope| {
        for number in 0..8 {
            let (root, registry) = (&root, &registry);
            scope.spawn(move || {
                let mut manager = Manager::with_strategy(registry, Box::new(TestStrategy)).unwrap();
                task(&mut manager, root, &format!("task-{number}"));
            });
        }
    });
    let newest = commit_of(&remote, "main");
    for number in 0..8 {
        let created = child_path(&root, &format!("task-{number}"));
        assert_eq!(commit_of(&created, "HEAD"), newest);
    }
}

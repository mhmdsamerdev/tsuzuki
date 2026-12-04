//! The shared throwaway-directory helper the other tests build on.

#[path = "../src/testutil.rs"]
mod testutil;

use std::fs;

#[test]
fn tempdir_creates_an_empty_directory_that_drop_removes_with_its_contents() {
    let dir = testutil::tempdir().unwrap();
    let path = dir.path().to_path_buf();
    assert_eq!(fs::read_dir(&path).unwrap().count(), 0);
    fs::create_dir_all(path.join("a/b")).unwrap();
    fs::write(path.join("a/b/f"), b"x").unwrap();

    drop(dir);

    assert!(!path.exists());
}

#[test]
fn tempdir_gives_distinct_directories_that_dropping_one_leaves_alone() {
    let a = testutil::tempdir().unwrap();
    let b = testutil::tempdir().unwrap();
    let b_path = b.path().to_path_buf();
    assert_ne!(a.path(), b.path());

    drop(a);

    assert!(b_path.is_dir());
}

#[test]
fn tempdir_in_creates_the_directory_under_the_given_base() {
    let base = testutil::tempdir().unwrap();

    let child = testutil::tempdir_in(base.path()).unwrap();

    assert_eq!(child.path().parent().unwrap(), base.path());
}

#[test]
fn tempdir_in_missing_base_returns_not_found() {
    let base = testutil::tempdir().unwrap();

    let err = testutil::tempdir_in(base.path().join("nope"))
        .err()
        .unwrap();

    assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
}

#[test]
fn make_dir_skips_stale_directories_and_takes_the_next_free_name() {
    let base = testutil::tempdir().unwrap();
    let pid = std::process::id();
    for n in [5, 6] {
        fs::create_dir(base.path().join(format!(".tsuzuki-test-{pid}-{n}"))).unwrap();
    }

    let dir = testutil::make_dir(base.path(), 5).unwrap();

    assert_eq!(
        dir.path(),
        base.path().join(format!(".tsuzuki-test-{pid}-7"))
    );
}

#[test]
fn make_dir_gives_up_after_sixteen_stale_names_with_already_exists() {
    let base = testutil::tempdir().unwrap();
    let pid = std::process::id();
    for n in 5..21 {
        fs::create_dir(base.path().join(format!(".tsuzuki-test-{pid}-{n}"))).unwrap();
    }

    let err = testutil::make_dir(base.path(), 5).err().unwrap();

    assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
}

#[test]
fn make_dir_uses_the_sixteenth_name_when_only_fifteen_are_stale() {
    let base = testutil::tempdir().unwrap();
    let pid = std::process::id();
    for n in 5..20 {
        fs::create_dir(base.path().join(format!(".tsuzuki-test-{pid}-{n}"))).unwrap();
    }

    let dir = testutil::make_dir(base.path(), 5).unwrap();

    assert_eq!(
        dir.path(),
        base.path().join(format!(".tsuzuki-test-{pid}-20"))
    );
}

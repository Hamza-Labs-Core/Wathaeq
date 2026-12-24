// SPDX-License-Identifier: MPL-2.0
//! Files that are cut off when the app ends. That is for good, so this program has one test.
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Sender};
use std::thread::JoinHandle;
use std::time::Duration;
use wathaeq_core::{
    abandon_unfinished_files, write_atomic, write_atomic_create_new_with, write_by_taking_name,
};

/// Start to write `path` and hang before the file gets its name.
fn hang(path: PathBuf, named: bool) -> (Sender<()>, JoinHandle<std::io::Result<()>>) {
    let (go, wait) = channel::<()>();
    let (there, came) = channel();
    let writer = std::thread::spawn(move || {
        let ready = move |_: &Path| {
            there.send(()).unwrap();
            let _ = wait.recv();
        };
        if named {
            write_by_taking_name(&path, b"new", ready)
        } else {
            write_atomic_create_new_with(&path, b"new", ready)
        }
    });
    came.recv().unwrap();
    (go, writer)
}

#[test]
fn only_what_this_run_did_not_finish_goes_away() {
    let dir = std::env::temp_dir().join(format!("wathaeq-unfinished-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let names = || {
        let files = std::fs::read_dir(&dir).unwrap();
        let mut names: Vec<_> = files.map(|file| file.unwrap().file_name()).collect();
        names.sort();
        names
    };
    write_atomic(&dir.join("done"), b"whole").unwrap();
    let hanging = [
        hang(dir.join("linked"), false),
        hang(dir.join("named"), true),
        hang(dir.join("theirs"), true),
    ];
    // Another program takes one of the names for an empty file of its own.
    std::thread::sleep(Duration::from_millis(50));
    std::fs::remove_file(dir.join("theirs")).unwrap();
    std::fs::write(dir.join("theirs"), b"").unwrap();
    // Three work files, the empty one, and two files that are not ours.
    assert_eq!(names().len(), 6);

    abandon_unfinished_files(Duration::from_secs(20));
    assert_eq!(names(), ["done", "theirs"]);
    for (go, writer) in hanging {
        go.send(()).unwrap();
        assert!(writer.join().unwrap().is_err());
    }
    // Nothing new is begun either.
    assert!(write_atomic(&dir.join("late"), b"late").is_err());
    assert_eq!(names(), ["done", "theirs"]);
    assert_eq!(std::fs::read(dir.join("done")).unwrap(), b"whole");
    std::fs::remove_dir_all(dir).unwrap();
}

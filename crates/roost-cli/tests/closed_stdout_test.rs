//! `roostctl` writing into a pipe whose reader has already gone (#733):
//! the output stops, nothing panics, and the verb exits with its own
//! status. Each run gets a throwaway `HOME` and an otherwise empty
//! environment, so nothing here reads the real home or dials a Roost.

use std::fs::File;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

fn into_a_closed_pipe(args: &[&str]) {
    let home = tempfile::tempdir().expect("home");
    let stderr_path = home.path().join("stderr");
    let (reader, writer) = std::io::pipe().expect("pipe");
    drop(reader);
    let mut child = Command::new(env!("CARGO_BIN_EXE_roostctl"))
        .args(args)
        .current_dir(home.path())
        .env_clear()
        .env("HOME", home.path())
        .stdin(Stdio::null())
        .stdout(writer)
        .stderr(File::create(&stderr_path).expect("stderr file"))
        .spawn()
        .expect("run roostctl");
    let deadline = Instant::now() + Duration::from_secs(30);
    let status = loop {
        if let Some(status) = child.try_wait().expect("poll roostctl") {
            break status;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("{args:?} still running after 30 s");
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let stderr = std::fs::read_to_string(&stderr_path).expect("stderr");
    assert!(!stderr.contains("panicked"), "{args:?}: {stderr}");
    assert_eq!(status.code(), Some(0), "{args:?}: {stderr}");
}

#[test]
fn a_verb_printing_lines_into_a_closed_pipe_exits_zero() {
    into_a_closed_pipe(&["agent", "status"]);
}

#[test]
fn a_verb_printing_json_into_a_closed_pipe_exits_zero() {
    into_a_closed_pipe(&["--json", "agent", "status"]);
}

#[test]
fn skill_show_into_a_closed_pipe_exits_zero() {
    into_a_closed_pipe(&["skill", "show"]);
}

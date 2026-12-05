//! An engine a client starts (skwir's provider, step B): it runs from
//! `/`, so it holds no folder of the client's busy; it is given the
//! folders the client names, and the client's environment but what it
//! leaves out; and it is reaped once it ends, no zombie of the client's.
//! A program of the test's own stands for the engine: it says what it was
//! started with, and ends.

#![cfg(target_os = "linux")]

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use skwird_client::{Client, Error, Find};

/// Wait until `done` holds, up to 5 s.
fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !done() {
        assert!(Instant::now() < deadline, "{what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

mod common;

/// A program in `dir`'s `bin` that stands for the engine: it writes what
/// the shell commands `says` print to `bin/said`, whole, and ends.
fn stand_in(dir: &Path, says: &str) -> PathBuf {
    std::fs::create_dir_all(dir.join("bin")).unwrap();
    let program = dir.join("bin/engine");
    std::fs::write(
        &program,
        format!(
            "#!/bin/sh\n\
             here=$(dirname \"$0\")\n\
             {{ {says}; }} > \"$here/said.tmp\"\n\
             mv \"$here/said.tmp\" \"$here/said\"\n"
        ),
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    program
}

/// What the program in `dir` said, once it has.
fn said(dir: &Path) -> String {
    let said = dir.join("bin/said");
    wait_for("the program never ran", || said.exists());
    std::fs::read_to_string(said).unwrap()
}

#[test]
fn an_engine_started_runs_from_the_root_with_the_folders_given_and_is_reaped() {
    let scratch = common::Scratch::new("start");
    let dir = &scratch.0;
    let program = stand_in(
        dir,
        r#"echo $$; pwd; echo "$XDG_RUNTIME_DIR"; echo "$XDG_STATE_HOME"; echo "$1""#,
    );
    let (run, state) = (dir.join("run"), dir.join("state"));
    let find = Find {
        start: Some(program),
        // Its socket alone: no other engine is asked.
        socket: Some(run.join("skwird/socket")),
        runtime: Some(run.clone()),
        state: Some(state.clone()),
        wait: Duration::from_millis(300),
        ..Find::new("a test")
    };
    let e = Client::connect(&find).err().unwrap();
    assert!(matches!(e, Error::NoEngine(_)), "{e}");

    let said = said(dir);
    let lines: Vec<&str> = said.lines().collect();
    let [pid, cwd, runtime, state_home, arg] = lines[..] else {
        panic!("{said}")
    };
    assert_eq!(cwd, "/", "it runs from the root");
    assert_eq!(Path::new(runtime), run);
    assert_eq!(Path::new(state_home), state);
    assert_eq!(arg, "serve");
    assert!(state.join("skwird/engine.log").exists(), "its log");
    // Reaped: gone, not a zombie of this process's.
    let proc = PathBuf::from(format!("/proc/{pid}"));
    wait_for("the program ended a zombie of the client's", || {
        !proc.exists()
    });
}

/// A variable the client leaves out (`Find::leave_out`) is not given to
/// the engine it starts, though it is in the client's environment; every
/// other is, and so is a folder the client names, its variable left out
/// or not. skwir leaves out its GPU driver filter, set for itself alone.
/// The client is this test run again, the variables in its environment
/// from its start, as a client's are: a test sets no variable of its own
/// process, which every thread of it reads.
#[test]
fn an_engine_started_is_not_given_what_the_client_leaves_out() {
    const CLIENT: &str = "SKWIRD_TEST_CLIENT";
    let Some(dir) = std::env::var_os(CLIENT).map(PathBuf::from) else {
        let scratch = common::Scratch::new("leave-out");
        let current = std::thread::current();
        let test = current.name().expect("a test's thread is named after it");
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test, "--nocapture", "--test-threads=1"])
            .env(CLIENT, &scratch.0)
            .env("SKWIRD_TEST_FILTER", "the client's alone")
            .env("SKWIRD_TEST_KEPT", "given")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success() && stdout.contains("1 passed"),
            "{stdout}{stderr}"
        );
        return;
    };
    let program = stand_in(
        &dir,
        r#"echo "${SKWIRD_TEST_FILTER-left out}"; echo "${SKWIRD_TEST_KEPT-left out}"; echo "$XDG_RUNTIME_DIR""#,
    );
    let run = dir.join("run");
    let find = Find {
        start: Some(program),
        socket: Some(run.join("skwird/socket")),
        runtime: Some(run.clone()),
        state: Some(dir.join("state")),
        wait: Duration::from_millis(300),
        leave_out: ["SKWIRD_TEST_FILTER", "XDG_RUNTIME_DIR"]
            .map(Into::into)
            .into(),
        ..Find::new("a test")
    };
    let e = Client::connect(&find).err().unwrap();
    assert!(matches!(e, Error::NoEngine(_)), "{e}");
    let said = said(&dir);
    let lines: Vec<&str> = said.lines().collect();
    assert_eq!(
        lines,
        ["left out", "given", run.to_str().unwrap()],
        "{said}"
    );
}

// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! `anyway-route run` as a supervisor sees it: waiting for an address that is not there ends
//! with an error once the wait is over; a pinned engine needs its file; a damaged patch file is
//! read from its previous copy, said on stderr, and set aside; an interface whose address changes
//! is followed, and each engine let go (no thread or open file kept, where the system says).
//! Loopback and addresses of the documentation range only; no sound device is needed to get as
//! far as these.

use std::process::{Command, Output};

fn dir(tag: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("anyway-route-sup-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn run(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_anyway-route"))
        .arg("run")
        .args(args)
        .output()
        .expect("the program runs")
}

#[test]
fn an_address_that_does_not_come_is_waited_for_then_an_error() {
    let d = dir("wait");
    let patch = d.join("patch.toml");
    // 192.0.2.1 (the documentation range) is on no machine.
    let out = run(&[
        "--interface",
        "192.0.2.1",
        "--wait-interface",
        "1",
        "--no-announce",
        "--patch",
        patch.to_str().unwrap(),
    ]);
    let (stdout, stderr) = (
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    assert_eq!(out.status.code(), Some(1), "{stdout}{stderr}");
    assert!(stdout.contains("waiting up to 1 s"), "{stdout}");
    assert!(stderr.contains("--wait-interface"), "{stderr}");
    assert!(!patch.exists(), "nothing was started");
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn an_interface_name_with_no_address_is_waited_for_then_an_error() {
    let d = dir("name");
    let patch = d.join("patch.toml");
    let out = run(&[
        "--interface",
        "no-such-interface-here",
        "--wait-interface",
        "1",
        "--no-announce",
        "--patch",
        patch.to_str().unwrap(),
    ]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("the interface no-such-interface-here has no IPv4 address"),
        "{stderr}"
    );
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn a_pinned_engine_needs_its_patch_file() {
    let d = dir("pinned");
    let out = run(&[
        "--interface",
        "127.0.0.1",
        "--no-announce",
        "--pinned",
        "--state-dir",
        d.to_str().unwrap(),
    ]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("--pinned: there is no patch file"),
        "{stderr}"
    );
    assert_eq!(std::fs::read_dir(&d).unwrap().count(), 0, "nothing written");
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn a_damaged_patch_file_is_read_from_its_previous_copy_and_said_on_stderr() {
    let d = dir("recover");
    let patch = d.join("patch.toml");
    std::fs::write(&patch, b"version = 2\n[[damaged").unwrap();
    std::fs::write(
        d.join("patch.toml.previous"),
        b"version = 2\nname = \"Example Engine\"\noutputs = [\"Out 1\"]\n",
    )
    .unwrap();
    // A taken port ends the run right after the start lines.
    let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = taken.local_addr().unwrap().port().to_string();
    let out = run(&[
        "--interface",
        "127.0.0.1",
        "--no-announce",
        "--no-web",
        "--port",
        &port,
        "--state-dir",
        d.to_str().unwrap(),
    ]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    let said = stderr
        .lines()
        .find(|l| l.contains("the patch file could not be read"))
        .unwrap_or_else(|| panic!("not said: {stderr}"));
    assert!(said.contains("patch.toml.previous"), "{said}");
    assert_eq!(
        std::fs::read(d.join("patch.toml.damaged")).unwrap(),
        b"version = 2\n[[damaged"
    );
    let saved = std::fs::read_to_string(&patch).unwrap();
    assert!(saved.contains("Example Engine"), "{saved}");
    let _ = std::fs::remove_dir_all(&d);
}

/// How many threads and open files the process `pid` has, where the system says (Linux).
#[cfg(target_os = "linux")]
fn held(pid: u32) -> Option<(usize, usize)> {
    let count = |what: &str| {
        Some(
            std::fs::read_dir(format!("/proc/{pid}/{what}"))
                .ok()?
                .count(),
        )
    };
    Some((count("task")?, count("fd")?))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn held(_pid: u32) -> Option<(usize, usize)> {
    None
}

// macOS holds only 127.0.0.1 on its loopback, so there is no second address to move to.
#[cfg(not(target_os = "macos"))]
#[test]
fn an_interface_whose_address_changes_is_followed_and_each_engine_is_let_go() {
    use std::io::BufRead;
    use std::time::{Duration, Instant};
    let d = dir("readdress");
    let list = d.join("interfaces");
    let state = d.join("state");
    std::fs::write(&list, "test0 127.0.0.1\n").unwrap();
    // A patch that names its outputs: a new one needs a sound device to learn them from.
    std::fs::create_dir_all(&state).unwrap();
    std::fs::write(
        state.join("patch.toml"),
        b"version = 2\nname = \"Example Engine\"\noutputs = [\"Out 1\"]\n",
    )
    .unwrap();
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
        .to_string();
    let mut child = Command::new(env!("CARGO_BIN_EXE_anyway-route"))
        .arg("run")
        .args(["--interface", "test0", "--interfaces-from"])
        .arg(&list)
        .args(["--no-announce", "--no-web", "--port", &port, "--state-dir"])
        .arg(&state)
        .stdout(std::process::Stdio::piped())
        .stderr(std::fs::File::create(d.join("stderr")).unwrap())
        .spawn()
        .expect("the program runs");
    let (tx, rx) = std::sync::mpsc::channel::<String>();
    let stdout = child.stdout.take().unwrap();
    std::thread::spawn(move || {
        for line in std::io::BufReader::new(stdout)
            .lines()
            .map_while(Result::ok)
        {
            let _ = tx.send(line);
        }
    });
    let mut seen = Vec::new();
    let mut wait_for = |want: &str| {
        let until = Instant::now() + Duration::from_secs(30);
        while Instant::now() < until {
            match rx.recv_timeout(Duration::from_millis(200)) {
                Ok(line) => {
                    let found = line.starts_with(want);
                    seen.push(line);
                    if found {
                        return;
                    }
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(_) => break,
            }
        }
        let stderr = std::fs::read_to_string(d.join("stderr")).unwrap_or_default();
        panic!("not said: {want}\n{}\nstderr:\n{stderr}", seen.join("\n"));
    };
    wait_for("AES70: 127.0.0.1");
    let mut counts = Vec::new();
    for (n, to) in ["127.0.0.2", "127.0.0.1", "127.0.0.2", "127.0.0.1"]
        .iter()
        .enumerate()
    {
        std::fs::write(&list, format!("test0 {to}\n")).unwrap();
        wait_for(&format!("AES70: {to}"));
        // Settled: the new engine's threads are up.
        std::thread::sleep(Duration::from_millis(1_500));
        counts.push((n, held(child.id())));
    }
    let _ = child.kill();
    let _ = child.wait();
    // The second and the fourth engine run on the same address: the fourth holds no more.
    if let ((_, Some((threads_2, files_2))), (_, Some((threads_4, files_4)))) =
        (counts[1], counts[3])
    {
        assert!(
            threads_4 <= threads_2 && files_4 <= files_2,
            "threads {threads_2} then {threads_4}, open files {files_2} then {files_4}"
        );
    }
    let _ = std::fs::remove_dir_all(&d);
}

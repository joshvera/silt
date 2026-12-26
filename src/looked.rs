//! Whether anyone is looking at the live view, as told by the configured command.

use std::io::Read;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use rustix::fs::{OFlags, fcntl_setfl};
use rustix::process::{Pid, Signal, kill_process_group};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Looked {
    Yes,
    No,
    /// There is no command, or it gave no answer.
    Unknown,
}

/// A command in a process group of its own. Dropping it ends the group, so nothing it started stays behind.
struct Group(Child);

impl Drop for Group {
    fn drop(&mut self) {
        let _ = kill_process_group(Pid::from_child(&self.0), Signal::KILL);
        // The command's own process may have moved to another group. Waiting for it then would not end.
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Runs `command` with `sh -c`. It answers by printing `yes` or `no` and exiting successfully.
/// Anything else is `Unknown`, and so is running longer than `limit` or past `stop` turning true.
pub fn ask(command: &str, limit: Duration, stop: &AtomicBool) -> Looked {
    answer(command, limit, stop).unwrap_or(Looked::Unknown)
}

fn answer(command: &str, limit: Duration, stop: &AtomicBool) -> std::io::Result<Looked> {
    // No input and no error output: the command shares the terminal with the live view.
    let child = Command::new("sh")
        .args(["-c", command])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()?;
    let mut group = Group(child);
    let output = group.0.stdout.take();
    let deadline = Instant::now() + limit;
    let status = loop {
        if let Some(status) = group.0.try_wait()? {
            break status;
        }
        if stop.load(Ordering::Relaxed) || Instant::now() >= deadline {
            return Ok(Looked::Unknown);
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    drop(group);
    let Some(output) = output.filter(|_| status.success()) else { return Ok(Looked::Unknown) };
    // Something that left the group can still hold the pipe open, so take what is there without waiting.
    fcntl_setfl(&output, OFlags::NONBLOCK)?;
    let mut text = Vec::new();
    let _ = output.take(64).read_to_end(&mut text);
    Ok(match text.trim_ascii() {
        b"yes" => Looked::Yes,
        b"no" => Looked::No,
        _ => Looked::Unknown,
    })
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use rustix::process::{kill_process, test_kill_process};

    use super::*;

    /// Long enough that a busy machine does not turn an answer into a timeout.
    const PATIENT: Duration = Duration::from_secs(60);

    fn ask_patiently(command: &str) -> Looked {
        ask(command, PATIENT, &AtomicBool::new(false))
    }

    fn written_pid(path: &Path) -> Pid {
        Pid::from_raw(std::fs::read_to_string(path).unwrap().trim().parse().unwrap()).unwrap()
    }

    fn assert_gone(pid: Pid) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while test_kill_process(pid).is_ok() {
            assert!(Instant::now() < deadline, "the command left a process behind");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn only_a_successful_yes_or_no_is_an_answer() {
        assert_eq!(ask_patiently("echo yes"), Looked::Yes);
        assert_eq!(ask_patiently("printf ' no \\n'"), Looked::No);
        for command in ["true", "echo maybe", "echo yes; exit 1", "echo no; exit 3", "no-such-program", "if"] {
            assert_eq!(ask_patiently(command), Looked::Unknown, "{command}");
        }
    }

    #[test]
    fn the_command_gets_no_input() {
        assert_eq!(ask_patiently("cat; echo yes"), Looked::Yes);
    }

    #[test]
    fn a_hung_command_is_ended_with_everything_it_started() {
        let dir = tempfile::tempdir().unwrap();
        let pid = dir.path().join("pid");
        let command = format!("sleep 60 & echo $! > '{}'; wait; echo yes", pid.display());
        let started = Instant::now();
        assert_eq!(ask(&command, Duration::from_secs(3), &AtomicBool::new(false)), Looked::Unknown);
        assert!(started.elapsed() < Duration::from_secs(30), "waited for the command");
        assert_gone(written_pid(&pid));
    }

    #[test]
    fn a_command_that_leaves_its_own_group_is_still_ended() {
        let started = Instant::now();
        // The command's own shell joins the group of the test, out of reach of a signal to the group it was given.
        let command = "exec perl -e 'setpgrp(0, getpgrp(getppid())) or die; sleep 40'";
        assert_eq!(ask(command, Duration::from_secs(3), &AtomicBool::new(false)), Looked::Unknown);
        assert!(started.elapsed() < Duration::from_secs(20), "waited for the command");
    }

    #[test]
    fn quitting_does_not_wait_for_the_command() {
        let started = Instant::now();
        assert_eq!(ask("sleep 60", PATIENT, &AtomicBool::new(true)), Looked::Unknown);
        assert!(started.elapsed() < Duration::from_secs(30), "waited for the command");
    }

    #[test]
    fn what_an_answer_leaves_running_is_ended() {
        let dir = tempfile::tempdir().unwrap();
        let pid = dir.path().join("pid");
        assert_eq!(ask_patiently(&format!("sleep 60 & echo $! > '{}'; echo yes", pid.display())), Looked::Yes);
        assert_gone(written_pid(&pid));
    }

    #[test]
    fn a_process_that_left_the_group_cannot_hold_up_the_answer() {
        let dir = tempfile::tempdir().unwrap();
        let pid = dir.path().join("pid");
        let started = Instant::now();
        // Job control gives the background process a group of its own.
        assert_eq!(ask_patiently(&format!("set -m; sleep 60 & echo $! > '{}'; echo yes", pid.display())), Looked::Yes);
        assert!(started.elapsed() < Duration::from_secs(30), "waited for the pipe to close");
        let escaped = written_pid(&pid);
        assert!(test_kill_process(escaped).is_ok(), "the process did not leave the group, so this proves nothing");
        kill_process(escaped, Signal::KILL).unwrap();
    }
}

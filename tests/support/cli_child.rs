use std::fs::File;
use std::io::{Read, Seek};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use rustix::process::{Pid, Signal, kill_process_group};

use super::TestResult;

pub(super) struct CliChild {
    child: Child,
    stdout: File,
    stderr: File,
    deadline: Instant,
    reaped: bool,
}

impl CliChild {
    pub(super) fn pid(&self) -> Pid {
        Pid::from_child(&self.child)
    }

    fn terminate(&mut self) {
        if !self.reaped {
            // The unreaped child reserves its PID until we signal the group.
            if kill_process_group(self.pid(), Signal::KILL).is_err() {
                let _ = self.child.kill();
            }
            let _ = self.child.wait();
            self.reaped = true;
        }
    }
}

impl Drop for CliChild {
    fn drop(&mut self) {
        self.terminate();
    }
}

pub(super) fn spawn(command: Command) -> TestResult<CliChild> {
    spawn_to(command, tempfile::tempfile()?)
}

pub(super) fn spawn_to(mut command: Command, stdout: File) -> TestResult<CliChild> {
    let stderr = tempfile::tempfile()?;
    let child = command
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(stdout.try_clone()?)
        .stderr(stderr.try_clone()?)
        .spawn()?;
    Ok(CliChild {
        child,
        stdout,
        stderr,
        deadline: Instant::now() + Duration::from_secs(45),
        reaped: false,
    })
}

pub(super) fn bounded_output(mut child: CliChild) -> TestResult<Output> {
    let status = loop {
        if let Some(status) = child.child.try_wait()? {
            child.reaped = true;
            break status;
        }
        if Instant::now() >= child.deadline {
            child.terminate();
            let stderr = read_output(&mut child.stderr)?;
            return Err(
                format!("CLI child timed out: {}", String::from_utf8_lossy(&stderr)).into(),
            );
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    Ok(Output {
        status,
        stdout: read_output(&mut child.stdout)?,
        stderr: read_output(&mut child.stderr)?,
    })
}

fn read_output(file: &mut File) -> std::io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    file.rewind()?;
    file.read_to_end(&mut bytes)?;
    Ok(bytes)
}

#[test]
fn capture_handles_output_larger_than_a_pipe() -> TestResult {
    let mut command = Command::new("/bin/sh");
    command.args([
        "-c",
        "dd if=/dev/zero bs=262144 count=1 2>/dev/null; dd if=/dev/zero bs=262144 count=1 >&2",
    ]);
    let output = bounded_output(spawn(command)?)?;
    assert!(output.status.success());
    assert_eq!(output.stdout.len(), 262_144);
    assert!(output.stderr.len() >= 262_144);
    Ok(())
}

#[test]
fn timed_out_and_dropped_children_are_reaped() -> TestResult {
    for time_out in [true, false] {
        let mut command = Command::new("/bin/sleep");
        command.arg("30");
        let mut child = spawn(command)?;
        let pid = child.pid();
        if time_out {
            child.deadline = Instant::now();
            let error = bounded_output(child).expect_err("child should time out");
            assert!(error.to_string().contains("CLI child timed out"));
        } else {
            drop(child);
        }
        assert!(rustix::process::test_kill_process(pid).is_err());
    }
    Ok(())
}

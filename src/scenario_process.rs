//! Own the detached process sessions created by a CLI test scenario.

use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use fs2::FileExt;

fn directory(root: &Path) -> PathBuf {
    root.join("process-sessions")
}

fn gate_path(root: &Path) -> PathBuf {
    directory(root).join("registration.lock")
}

fn gate(root: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(gate_path(root))?;
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match FileExt::try_lock_exclusive(&file) {
            Ok(()) => return Ok(file),
            Err(error)
                if error.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(error) => return Err(error).context("lock fixture process registration"),
        }
    }
}

#[cfg(not(test))]
#[allow(unsafe_code)]
pub(crate) fn spawn(
    root: &Path,
    mut command: std::process::Command,
) -> Result<std::process::Child> {
    use std::os::unix::process::CommandExt;

    let registration = gate(root)?;
    anyhow::ensure!(registration.metadata()?.len() == 0, "scenario is closing");
    let record = tempfile::NamedTempFile::new_in(directory(root))?;
    let (lease, _) = record.keep()?;
    FileExt::lock_exclusive(&lease)?;

    // SAFETY: The fork hook uses only async-signal-safe operations. The child
    // inherits the registration lock until exec even if the parent dies, so
    // teardown cannot miss a session created during a timed-out spawn.
    unsafe {
        command.pre_exec(move || {
            let session = rustix::process::setsid()?;
            let bytes = session.as_raw_pid().to_ne_bytes();
            if rustix::io::write(&lease, &bytes)? != bytes.len() {
                return Err(std::io::Error::from_raw_os_error(libc::EIO));
            }
            // Descendants inherit the lease. A dead supervisor therefore
            // cannot hide a live executor or cause a stale session to match.
            rustix::io::fcntl_setfd(&lease, rustix::io::FdFlags::empty())?;
            Ok(())
        });
    }
    let child = command.spawn()?;
    drop(command);
    drop(registration);
    Ok(child)
}

#[cfg(test)]
pub(crate) fn initialize(root: &Path) -> Result<()> {
    std::fs::create_dir(directory(root))?;
    File::create_new(gate_path(root))?;
    Ok(())
}

#[cfg(test)]
fn live_sessions(root: &Path) -> Result<std::collections::HashSet<rustix::process::Pid>> {
    use std::collections::HashSet;
    use std::io::Read;

    let gate = gate_path(root);
    let mut sessions = HashSet::new();
    for entry in std::fs::read_dir(directory(root))? {
        let path = entry?.path();
        if path == gate {
            continue;
        }
        let mut lease = File::open(path)?;
        match FileExt::try_lock_exclusive(&lease) {
            Ok(()) => continue,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(error) => return Err(error.into()),
        }
        let mut bytes = [0; size_of::<i32>()];
        lease.read_exact(&mut bytes)?;
        let id = rustix::process::Pid::from_raw(i32::from_ne_bytes(bytes).max(0))
            .filter(|id| *id != rustix::process::Pid::INIT)
            .context("invalid fixture session ID")?;
        sessions.insert(id);
    }
    Ok(sessions)
}

#[cfg(test)]
pub(crate) fn stop(root: &Path) -> Result<()> {
    use std::collections::HashMap;
    use std::process::Command;

    use anyhow::ensure;
    use rustix::process::{Pid, Signal, getpgid, getsid, kill_process_group};

    {
        let registration = gate(root)?;
        registration.set_len(1)?;
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let sessions = live_sessions(root)?;
        if sessions.is_empty() {
            return Ok(());
        }
        ensure!(
            Instant::now() < deadline,
            "fixture processes still live: {sessions:?}"
        );
        // Workflows use separate process groups within a fixture session.
        // Resolve the groups from current processes.
        let listing = Command::new("/bin/ps")
            .args(["-ax", "-o", "pid="])
            .output()?;
        ensure!(listing.status.success(), "could not list fixture processes");
        let mut groups = HashMap::new();
        for field in std::str::from_utf8(&listing.stdout)?.split_ascii_whitespace() {
            let Some(pid) = Pid::from_raw(field.parse()?) else {
                continue;
            };
            if let Ok(group) = getpgid(Some(pid))
                && getsid(Some(pid)).is_ok_and(|session| sessions.contains(&session))
            {
                groups.insert(group, pid);
            }
        }
        for (group, member) in groups {
            if getpgid(Some(member)).ok() != Some(group)
                || !getsid(Some(member)).is_ok_and(|session| sessions.contains(&session))
            {
                continue;
            }
            match kill_process_group(group, Signal::KILL) {
                Ok(()) | Err(rustix::io::Errno::SRCH) => (),
                Err(error) => return Err(error.into()),
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

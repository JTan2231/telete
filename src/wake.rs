//! Run a configured wake independently of the workflow command gate.

use std::fs::{self, OpenOptions};
use std::io::ErrorKind;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::model::JobId;
use crate::paths::{self, Paths};
use crate::process::{self, CommandContext, CommandSpec, ProcessResult};
use crate::store::Job;
use crate::workflow::DEFAULT_WAKE_TIMEOUT;

pub(crate) const REPAIR_WAIT_REASON: &str = "automatic repair is waiting for active wakes";

fn directory(paths: &Paths, owner: &Job) -> PathBuf {
    paths.job(&owner.id.0).join("wake")
}

fn read<T: DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    match fs::read(path) {
        Ok(data) => Ok(Some(serde_json::from_slice(&data)?)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn locked(path: &Path) -> Result<bool> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    match fs2::FileExt::try_lock_shared(&file) {
        Ok(()) => Ok(false),
        Err(error) if error.kind() == ErrorKind::WouldBlock => Ok(true),
        Err(error) => Err(error.into()),
    }
}

fn running(process: &Path) -> Result<bool> {
    Ok(locked(&process.join("admission.lock"))?
        || locked(&process.join("runner.lock"))?
        || !process::stopped(process)?)
}

fn command(owner: &Job, snapshot: Value, attempt: &Path) -> Result<CommandSpec> {
    let hook = owner.workflow.wake.as_ref().context("missing wake hook")?;
    ensure!(hook.program.is_absolute(), "wake program must be absolute");
    let path = attempt.join("context.json");
    let mut env = hook.env.clone();
    env.insert(
        "TELETE_WAKE_CONTEXT".into(),
        path.to_str()
            .context("wake context path must be UTF-8")?
            .into(),
    );
    Ok(CommandSpec {
        program: hook.program.clone(),
        args: hook.args.clone(),
        cwd: attempt.join("work"),
        env,
        timeout_seconds: Some(hook.timeout_seconds.unwrap_or(DEFAULT_WAKE_TIMEOUT)),
        stdin: None,
        context: Some(CommandContext {
            path,
            value: snapshot,
        }),
    })
}

fn prune_older(directory: &Path, latest: Option<&JobId>) -> Result<()> {
    for child in fs::read_dir(directory)? {
        let child = child?;
        if child.file_type()?.is_dir() && latest.is_none_or(|id| child.file_name() != id.0.as_str())
        {
            ensure!(
                !running(&child.path().join("process"))?,
                "older wake process is still running"
            );
            fs::remove_dir_all(child.path())?;
        }
    }
    Ok(())
}

/// Return false when an earlier invocation still owns this wake.
pub(crate) fn launch(paths: &Paths, owner: &Job, snapshot: Value) -> Result<bool> {
    let directory = directory(paths, owner);
    let Some(dispatch) = paths::try_lock_cloexec(&directory.join("dispatch.lock"))? else {
        return Ok(false);
    };
    let latest_path = directory.join("latest.json");
    let latest = read::<JobId>(&latest_path)?;
    if let Some(latest) = &latest
        && running(&directory.join(&latest.0).join("process"))?
    {
        return Ok(false);
    }
    prune_older(&directory, latest.as_ref())?;

    // A tick always has a fresh identity. A replacement worker may observe an
    // uncertain attempt, but it can never dispatch the same attempt again.
    let id = JobId::new(uuid::Uuid::now_v7().to_string())?;
    let attempt = directory.join(&id.0);
    let spec = command(owner, snapshot, &attempt)?;
    paths::ensure_private(&spec.cwd)?;
    paths::atomic_json(&latest_path, &id)?;
    prune_older(&directory, Some(&id))?;
    let error_path = attempt.join("error.json");
    let async_error = error_path.clone();
    let paths = paths.clone();
    let launched = std::thread::Builder::new().spawn(move || {
        let _dispatch = dispatch;
        if let Err(error) = process::supervise(&paths, &spec, &attempt.join("process"))
            && let Err(write_error) = paths::atomic_json(&async_error, &format!("{error:#}"))
        {
            eprintln!("record wake error: {write_error:#}");
        }
    });
    if let Err(error) = launched {
        paths::atomic_json(&error_path, &error.to_string())?;
        return Err(error.into());
    }
    Ok(true)
}

pub(crate) fn job_has_running_hook(paths: &Paths, owner: &Job) -> bool {
    if owner.workflow.wake.is_none() {
        return false;
    }
    let directory = directory(paths, owner);
    let check = || -> Result<bool> {
        if locked(&directory.join("dispatch.lock"))? {
            return Ok(true);
        }
        let Some(id) = read::<JobId>(&directory.join("latest.json"))? else {
            return Ok(false);
        };
        running(&directory.join(&id.0).join("process"))
    };
    check().unwrap_or(true)
}

pub(crate) fn has_running_hooks(paths: &Paths, jobs: &[Job]) -> bool {
    jobs.iter().any(|job| job_has_running_hook(paths, job))
}

pub(crate) fn repair_waiting(paths: &Paths, jobs: &[Job], job: &Job) -> bool {
    job.automatic_repair_pending() && !job.cancel_requested && has_running_hooks(paths, jobs)
}

fn result_output(result: &ProcessResult) -> Value {
    let state = if result.success() {
        "succeeded"
    } else {
        "failed"
    };
    let mut value = json!({"state": state});
    if let Some(exit) = result.exit_code {
        value["exit_code"] = json!(exit);
    }
    if result.timed_out {
        value["timed_out"] = json!(true);
    }
    if let Some(signal) = result.signal {
        value["signal"] = json!(signal);
    }
    if let Some(error) = result.start_error.as_ref().or(result.output_error.as_ref()) {
        value["error"] = json!(error);
    }
    value
}

fn delivery(directory: &Path, id: &JobId) -> Result<Value> {
    let attempt = directory.join(&id.0);
    let process = attempt.join("process");
    if let Some(result) = process::observe(&process)? {
        return Ok(result_output(&result));
    }
    if locked(&directory.join("dispatch.lock"))? || running(&process)? {
        return Ok(json!({"state": "running"}));
    }
    // The executor can publish completion between the first read and the
    // liveness check.
    if let Some(result) = process::observe(&process)? {
        return Ok(result_output(&result));
    }
    let mut state = json!({"state": "uncertain"});
    if let Some(error) = read::<String>(&attempt.join("error.json"))? {
        if !process.join("intent.json").try_exists()? {
            state["state"] = json!("failed");
        }
        state["error"] = json!(error);
    }
    Ok(state)
}

pub(crate) fn output(paths: &Paths, owner: &Job) -> Option<Value> {
    owner.workflow.wake.as_ref()?;
    let directory = directory(paths, owner);
    let latest = directory.join("latest.json");
    let observe = || -> Result<Option<Value>> {
        let Some(mut id) = read::<JobId>(&latest)? else {
            return Ok(None);
        };
        let mut result = delivery(&directory, &id);
        if let Some(current) = read::<JobId>(&latest)?
            && current != id
        {
            id = current;
            result = delivery(&directory, &id);
        }
        let mut result = result?;
        result["invocation_id"] = json!(id);
        Ok(Some(result))
    };
    observe()
        .unwrap_or_else(|error| Some(json!({"state": "uncertain", "error": format!("{error:#}")})))
}

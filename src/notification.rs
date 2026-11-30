//! Run a configured notification independently of the workflow command gate.

use std::fs::{self, OpenOptions};
use std::io::ErrorKind;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::model::{CommitId, JobId};
use crate::paths::{self, Paths};
use crate::process::{self, CommandSpec, ProcessResult};
use crate::store::{Job, RepairBudget};
use crate::workflow::DEFAULT_NOTIFY_TIMEOUT;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Kind {
    AwaitingRepair,
    JobFailed,
    ReleaseFailed,
    IntegrationBlocked,
    ExecutionBlocked,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Event {
    pub(crate) id: JobId,
    pub(crate) kind: Kind,
    pub(crate) job: JobId,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) release: Option<JobId>,
    pub(crate) stage: String,
    pub(crate) reason: String,
    pub(crate) commit: CommitId,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) operation: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) automatic_repair: Option<RepairBudget>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) next_action: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) diagnostics: Option<PathBuf>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct DispatchError {
    id: JobId,
    error: String,
    admitted: bool,
}

fn root(paths: &Paths, owner: &Job) -> PathBuf {
    paths.job(&owner.id.0).join("notify")
}

fn error_path(paths: &Paths, owner: &Job) -> PathBuf {
    paths.job(&owner.id.0).join("notify-error.json")
}

fn dispatch_error(paths: &Paths, owner: &Job, event: &Event) -> Result<Option<DispatchError>> {
    let data = match fs::read(error_path(paths, owner)) {
        Ok(data) => data,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let record: DispatchError = serde_json::from_slice(&data)?;
    Ok((record.id == event.id).then_some(record))
}

fn command(owner: &Job, event: &Event, directory: &Path) -> Result<CommandSpec> {
    let hook = owner
        .workflow
        .notify
        .as_ref()
        .context("notification has no frozen hook")?;
    ensure!(
        hook.program.is_absolute(),
        "notify program must be absolute"
    );
    let mut input = serde_json::to_string(event)?;
    input.push('\n');
    Ok(CommandSpec {
        program: hook.program.clone(),
        args: hook.args.clone(),
        cwd: directory.join("work"),
        env: hook.env.clone(),
        timeout_seconds: Some(hook.timeout_seconds.unwrap_or(DEFAULT_NOTIFY_TIMEOUT)),
        stdin: Some(input),
        context: None,
    })
}

pub(crate) fn pending(paths: &Paths, owner: &Job) -> bool {
    let Some(event) = &owner.notification else {
        return false;
    };
    // A failed read of existing evidence cannot authorize another launch.
    if !matches!(dispatch_error(paths, owner, event), Ok(None)) {
        return false;
    }
    let process = root(paths, owner).join(&event.id.0).join("process");
    matches!(process.join("intent.json").try_exists(), Ok(false))
        && matches!(process.join("result.json").try_exists(), Ok(false))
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

pub(crate) fn job_has_running_hook(paths: &Paths, owner: &Job) -> bool {
    if owner.notification.is_none() {
        return false;
    }
    let root = root(paths, owner);
    paths::private_directory_exists(&root).is_ok_and(|exists| exists)
        && fs::read_dir(root).is_ok_and(|children| {
            children.filter_map(std::result::Result::ok).any(|child| {
                child.file_type().is_ok_and(|kind| kind.is_dir())
                    && running(&child.path().join("process")).is_ok_and(|running| running)
            })
        })
}

fn prune_older(root: &Path, event: &Event) -> Result<()> {
    for child in fs::read_dir(root)? {
        let child = child?;
        if child.file_name() == event.id.0.as_str() || !child.file_type()?.is_dir() {
            continue;
        }
        let directory = child.path();
        let process = directory.join("process");
        if let Ok(false) = running(&process) {
            fs::remove_dir_all(directory)?;
        }
    }
    Ok(())
}

pub(crate) fn dispatch(paths: &Paths, owner: &Job) -> Result<()> {
    let Some(event) = &owner.notification else {
        return Ok(());
    };
    let root = root(paths, owner);
    let directory = root.join(&event.id.0);
    let process = directory.join("process");
    let result = (|| {
        if pending(paths, owner) {
            paths::ensure_private(&root)?;
            // A prior notice is no longer live. Leave any evidence whose
            // process cannot be confirmed stopped for the normal job cleanup.
            let _ = prune_older(&root, event);
            let spec = command(owner, event, &directory)?;
            paths::ensure_private(&spec.cwd)?;
            process::supervise(paths, &spec, &process)?;
        }
        Ok::<(), anyhow::Error>(())
    })();
    if let Err(error) = result {
        paths::atomic_json(
            &error_path(paths, owner),
            &DispatchError {
                id: event.id.clone(),
                error: format!("{error:#}"),
                admitted: process.join("intent.json").try_exists().unwrap_or(true),
            },
        )?;
    }
    Ok(())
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

fn completed(owner: &Job, event: &Event, directory: &Path) -> Result<Option<Value>> {
    let process = directory.join("process");
    if let Some(result) = process::observe(&process)? {
        let request: Value = serde_json::from_slice(&fs::read(process.join("request.json"))?)?;
        ensure!(
            request == serde_json::to_value(command(owner, event, directory)?)?,
            "notification completion belongs to a different command"
        );
        return Ok(Some(result_output(&result)));
    }
    Ok(None)
}

fn delivery(paths: &Paths, owner: &Job, event: &Event) -> Result<Value> {
    let directory = root(paths, owner).join(&event.id.0);
    let process = directory.join("process");
    let error = dispatch_error(paths, owner, event)?;
    if let Some(error) = &error
        && !error.admitted
    {
        return Ok(json!({"state": "failed", "error": error.error}));
    }
    paths::private_directory_exists(&process)?;
    if let Some(value) = completed(owner, event, &directory)? {
        return Ok(value);
    }
    if error.is_none() && !process.join("intent.json").try_exists()? {
        return Ok(json!({"state": "pending"}));
    }
    if running(&process)? {
        return Ok(json!({"state": "running"}));
    }
    // The process can publish its result after the first read but before the
    // liveness check sees its locks released.
    if let Some(value) = completed(owner, event, &directory)? {
        return Ok(value);
    }
    let mut value = json!({"state": "uncertain"});
    if let Some(error) = error {
        value["error"] = json!(error.error);
    }
    Ok(value)
}

pub(crate) fn output(paths: &Paths, owner: &Job) -> Result<Option<Value>> {
    let Some(event) = &owner.notification else {
        return Ok(None);
    };
    let delivery = delivery(paths, owner, event)
        .unwrap_or_else(|error| json!({"state": "uncertain", "error": format!("{error:#}")}));
    Ok(Some(
        json!({"event": serde_json::to_value(event)?, "delivery": delivery}),
    ))
}

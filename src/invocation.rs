//! Command overrides and run-specific invocation context.

use std::path::PathBuf;

use anyhow::{Result, ensure};
use serde_json::{Value, json};

use crate::paths::Paths;
use crate::process::{CommandContext, CommandSpec};
use crate::store::Job;

pub(crate) fn directory(paths: &Paths, job: &Job, operation: &str) -> Result<PathBuf> {
    ensure!(
        !operation.is_empty()
            && operation
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte)),
        "invalid invocation operation"
    );
    Ok(paths.job(&job.id.0).join("commands").join(operation))
}

pub(crate) fn bind(
    paths: &Paths,
    job: &Job,
    operation: &str,
    stage: &str,
    command_id: Option<&str>,
    inputs: &Value,
    mut command: CommandSpec,
) -> Result<CommandSpec> {
    let context = directory(paths, job, operation)?.join("context.json");
    command
        .env
        .insert("TELETE_CONTEXT".into(), context.display().to_string());
    let mut source = json!({"commit": job.execution_commit()});
    if job.workflow.fix.is_some()
        || job.workflow.analyze.is_some()
        || job.workflow.repair.is_some()
        || job.workflow.batch.is_some()
        || job.workflow.integration().is_some()
    {
        source["submitted_commit"] = json!(job.commit);
        source["result_ref"] = json!(crate::git::result_ref(&job.id.0)?);
    }
    if let Some(commit) = &job.analyzed_commit {
        source["analyzed_commit"] = json!(commit);
    }
    // Reconstruct a repair invocation with its original source during handoff recovery.
    if let Some(commit) = job.accepted_repair() {
        source["repaired_commit"] = json!(commit);
    }
    if let Some(release) = &job.release_id {
        source["release_id"] = json!(release);
    }
    if !job.workflow.combined_release()
        && (job.release_id.is_some()
            || (job.workflow.integration().is_some() && matches!(stage, "prepare" | "deploy")))
    {
        source["checked_commit"] = json!(job.effective_commit());
    }
    let output = paths.job(&job.id.0).join("outputs").join(operation);
    let mut value = json!({
            "id": format!("{}/{operation}", job.id),
            "job_id": job.id,
            "stage": stage,
            "checkout": command.cwd,
            "source": source,
            "parameters": job.workflow.parameters,
            "inputs": inputs,
            "outputs": {"directory": output},
    });
    if let Some(id) = command_id {
        value["command_id"] = json!(id);
    }
    command.context = Some(CommandContext {
        path: context,
        value,
    });
    Ok(command)
}

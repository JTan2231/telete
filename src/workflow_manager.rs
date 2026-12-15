//! Current command selection and reconciliation; recovery never launches work.

use super::{
    CommitId, Context, Job, Paths, Phase, Result, StageRun, Value, Worker, bail, ensure, fs, json,
    store,
};
use crate::{broker, git, invocation, process::CommandSpec, workflow::WorkflowCommand};
use store::{RepairUnavailable, SelectedCommand, StageAttempt, StageOutcome};

fn ordinary_failure(run: &StageRun) -> bool {
    run.result
        .exit_code
        .is_some_and(|code| code != 0 && run.result.exited_with(&[code]))
}

fn selected_command<'a>(
    job: &'a Job,
    stage: &str,
) -> Result<(&'a WorkflowCommand, Option<&'a str>)> {
    if let Some(commands) = job.workflow.stage_commands(stage)
        && !commands.is_legacy()
    {
        let attempt = job
            .stage_attempt(stage)
            .context("workflow has no stage attempt")?;
        ensure!(
            attempt.outcome.is_none()
                && attempt.first_run.checked_add(attempt.settled) == Some(job.runs.len())
                && attempt.commit == *job.execution_commit(),
            "workflow attempt does not match its source and run position"
        );
        let selected = attempt
            .selected
            .get(attempt.settled)
            .context("no pending stage command")?;
        let (command, id) = commands
            .entry(selected.index)
            .context("unknown stage command")?;
        ensure!(id == selected.id.as_deref(), "stage command ID changed");
        return Ok((command, id));
    }
    Ok((job.workflow.command(stage)?, None))
}

fn repair_failures<'a>(
    job: &Job,
    stage: &str,
    preceding: &'a [StageRun],
    commit: &CommitId,
) -> Result<Vec<&'a StageRun>> {
    let failed = preceding
        .last()
        .context("repair has no triggering failure")?;
    let matches_stage = match stage {
        "merge_repair" => failed.stage == "compose",
        "release_repair" => failed.stage == "release_check" && failed.commit == *commit,
        _ => matches!(failed.stage.as_str(), "analyze" | "check") && failed.commit == *commit,
    };
    ensure!(matches_stage, "repair does not match the failed stage");
    if stage == "repair"
        && failed.stage == "analyze"
        && let Some(attempt) = job.stage_attempt("analyze")
    {
        let runs = attempt
            .runs(preceding)
            .context("analysis attempt has no runs")?;
        ensure!(
            attempt.outcome == Some(StageOutcome::Failed)
                && attempt.first_run.checked_add(attempt.settled) == Some(preceding.len())
                && runs
                    .iter()
                    .all(|run| run.stage == "analyze" && run.commit == attempt.commit),
            "repair does not match the failed analysis attempt"
        );
        let findings: Vec<_> = runs.iter().filter(|run| ordinary_failure(run)).collect();
        ensure!(!findings.is_empty(), "repair has no triggering failure");
        Ok(findings)
    } else {
        ensure!(!failed.result.success(), "repair has no triggering failure");
        Ok(vec![failed])
    }
}

fn repair_input(paths: &Paths, job: &Job, stage: &str) -> Result<Value> {
    const HISTORY_LIMIT: usize = 4;
    let (runs, limit) = if stage == "release_repair" {
        let batch = job
            .workflow
            .batch
            .as_ref()
            .context("release has no batch")?;
        (job.release_runs(), batch.max_auto_repairs)
    } else {
        (job.runs.as_slice(), job.workflow.max_auto_repairs)
    };
    // The current operation may already be admitted during recovery. Only
    // settled runs precede it, even when an amendment keeps the same SHA.
    let repairs = runs
        .iter()
        .enumerate()
        .filter(|(_, run)| run.stage == stage);
    let settled = repairs.clone().count();
    let omitted = settled.saturating_sub(HISTORY_LIMIT);
    let directory = paths.job(&job.id.0);
    let mut history = Vec::new();
    for (attempt, (index, repair)) in repairs.enumerate().skip(omitted) {
        let failed = repair_failures(job, stage, &runs[..index], &repair.commit)?;
        let next = runs.get(index + 1).context("repair has no recheck")?;
        let check = if stage == "release_repair" {
            "release_check"
        } else {
            "check"
        };
        ensure!(
            repair.result.success() && next.stage == check,
            "repair does not match its recheck"
        );
        // The first recheck records both the script's commit and the actual
        // source selected after any amendment.
        let accepted = if stage == "repair" {
            next.command
                .context
                .as_ref()
                .and_then(|context| context.value["source"]["repaired_commit"].as_str())
                .context("recheck has no accepted repair")?
        } else {
            &next.commit.0
        };
        let failures = failed
            .iter()
            .map(|run| {
                let id = run
                    .command
                    .context
                    .as_ref()
                    .and_then(|context| context.value.get("command_id"));
                json!({
                    "operation":run.operation,
                    "command_id":id,
                    "diagnostic_path":directory.join(format!("{}.log", run.operation)),
                })
            })
            .collect::<Vec<_>>();
        history.push(json!({
            "attempt":attempt + 1,
            "stage":failed[0].stage,
            "failures":failures,
            "operation":repair.operation,
            "output_directory":directory.join("outputs").join(&repair.operation),
            "before_commit":repair.commit,
            "accepted_commit":accepted,
            "after_commit":next.commit,
        }));
    }
    Ok(json!({"attempt":settled + 1, "limit":limit, "omitted":omitted, "history":history}))
}

impl Worker<'_> {
    fn plan_stage(&self, job: &mut Job, stage: &str) -> Result<bool> {
        let Some(commands) = job
            .workflow
            .stage_commands(stage)
            .filter(|commands| !commands.is_legacy())
        else {
            return Ok(true);
        };
        let previous = job.stage_attempt(stage);
        if let Some(attempt) = previous {
            match attempt.outcome {
                None => return Ok(true),
                Some(StageOutcome::Succeeded | StageOutcome::Skipped) => {
                    ensure!(
                        job.operation.is_none() && attempt.commit == *job.execution_commit(),
                        "settled stage attempt does not match its source"
                    );
                    self.advance_workflow(job, stage)?;
                    return Ok(false);
                }
                Some(StageOutcome::Failed) => {}
            }
        }
        ensure!(
            job.operation.is_none(),
            "admitted command has no stage attempt"
        );
        let commit = job.execution_commit().clone();
        let base = if stage == "release_check" {
            Some(
                job.batch
                    .as_ref()
                    .context("release has no base")?
                    .base
                    .clone(),
            )
        } else {
            job.change_base.clone()
        };
        let changes = commands
            .has_inputs()
            .then(|| git::changed_paths(&self.config.common_git_dir, base.as_ref(), &commit))
            .transpose()?;
        let mut selected = commands.selected(changes.as_deref().unwrap_or_default());
        if matches!(stage, "check" | "release_check") {
            if let Some(previous) = previous {
                selected.extend(previous.selected.iter().map(|command| command.index));
            } else if stage == "check"
                && let Some(recheck) = &job.recheck
            {
                selected.extend(&recheck.selected_checks);
            }
            selected.sort_unstable();
            selected.dedup();
        }
        let selected = selected
            .into_iter()
            .map(|index| {
                let (_, id) = commands
                    .entry(index)
                    .context("unknown selected stage command")?;
                Ok(SelectedCommand {
                    index,
                    id: id.map(str::to_owned),
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let skipped = selected.is_empty();
        if skipped {
            git::unchanged(self.paths, &self.worktree(job), &commit)?;
        }
        job.stage_attempts.retain(|attempt| attempt.stage != stage);
        job.stage_attempts.push(StageAttempt {
            stage: stage.into(),
            base,
            commit,
            selected,
            first_run: job.runs.len(),
            settled: 0,
            outcome: skipped.then_some(StageOutcome::Skipped),
        });
        self.store.save(job)?;
        if job.cancel_requested {
            self.cancel_before_command(job)?;
            return Ok(false);
        }
        if skipped {
            self.advance_workflow(job, stage)?;
        }
        Ok(!skipped)
    }

    fn workflow_command(&self, job: &Job, stage: &str, operation: &str) -> Result<CommandSpec> {
        let (selected, id) = selected_command(job, stage)?;
        let preparation = job
            .runs
            .iter()
            .rev()
            .find(|run| {
                stage == "deploy"
                    && run.stage == "prepare"
                    && run.commit == *job.execution_commit()
                    && run.result.success()
            })
            .and_then(|run| run.command.context.as_ref())
            .map(|context| context.value["outputs"]["directory"].clone());
        let fix = job
            .runs
            .iter()
            .find(|run| run.stage == "fix")
            .and_then(|run| run.command.context.as_ref())
            .map(|context| context.value["outputs"]["directory"].clone());
        let analysis = job
            .runs
            .iter()
            .find(|run| run.stage == "analyze")
            .and_then(|run| run.command.context.as_ref())
            .map(|context| context.value["outputs"]["directory"].clone());
        let mut inputs = json!({"preparation":preparation});
        if job
            .workflow
            .analyze
            .as_ref()
            .is_some_and(crate::workflow::StageCommands::is_list)
        {
            let outputs = job
                .runs
                .iter()
                .filter(|run| run.stage == "analyze")
                .filter_map(|run| {
                    let context = &run.command.context.as_ref()?.value;
                    Some((
                        context["command_id"].as_str()?.to_owned(),
                        context["outputs"]["directory"].clone(),
                    ))
                })
                .collect::<serde_json::Map<_, _>>();
            inputs["analysis_outputs"] = serde_json::Value::Object(outputs);
        } else if job.workflow.analyze.is_some() {
            inputs["analysis"] = json!(analysis);
        }
        if job.workflow.fix.is_some() {
            inputs["fix"] = json!(fix);
        }
        if job.batch.is_some() {
            inputs["batch"] = self.batch_input(job)?;
        }
        if stage == "merge_repair" {
            let conflict = job
                .batch
                .as_ref()
                .and_then(|batch| batch.merge_conflict.as_ref())
                .context("merge repair has no conflict")?;
            inputs["merge"] = json!(conflict);
        }
        if matches!(stage, "repair" | "release_repair") {
            inputs["repair"] = repair_input(self.paths, job, stage)?;
        }
        let stdin = if matches!(stage, "repair" | "merge_repair" | "release_repair") {
            let failed = repair_failures(job, stage, &job.runs, job.execution_commit())?;
            Some(failed.iter().map(|run| run.result.diagnostics()).collect())
        } else {
            None
        };
        invocation::bind(
            self.paths,
            job,
            operation,
            stage,
            id,
            &inputs,
            CommandSpec {
                program: selected.program(&self.worktree(job)),
                args: selected.args.clone(),
                cwd: self.worktree(job),
                env: selected.env.clone(),
                timeout_seconds: selected.timeout_seconds,
                stdin,
                context: None,
            },
        )
    }

    fn workflow_key(job: &Job, operation: &str) -> String {
        format!("{}-{operation}", job.id)
    }

    pub(super) fn reconcile_workflow(&self, job: &Job) -> Result<()> {
        let operation = job
            .operation
            .as_ref()
            .context("workflow has no retained intent")?;
        let stage = match operation.phase {
            Phase::Fixing => "fix",
            Phase::Analyzing => "analyze",
            Phase::Checking => "check",
            Phase::Repairing => "repair",
            Phase::Composing => "compose",
            Phase::RepairingMerge => "merge_repair",
            Phase::CheckingRelease => "release_check",
            Phase::RepairingRelease => "release_repair",
            Phase::Preparing => "prepare",
            Phase::Deploying => "deploy",
            _ => bail!("workflow operation has another phase"),
        };
        let expected = format!("workflow-{stage}-{}", job.runs.len());
        ensure!(
            operation.name == expected
                && operation.result == self.paths.job(&job.id.0).join(format!("{expected}.json"))
                && operation.commit == *job.execution_commit()
                && (job.phase == operation.phase
                    || (job.phase == Phase::Blocked && job.stopped_phase == Some(operation.phase))),
            "workflow intent does not match its stage and owned result"
        );
        let command = self.workflow_command(job, stage, &operation.name)?;
        let saved: CommandSpec = serde_json::from_slice(&fs::read(
            invocation::directory(self.paths, job, &operation.name)?.join("request.json"),
        )?)?;
        ensure!(
            invocation::matches(command, &saved)?,
            "workflow command differs from selected configuration"
        );
        let result = broker::completed(
            self.paths,
            &Self::workflow_key(job, &operation.name),
            &saved,
        )?;
        let run = StageRun {
            stage: stage.into(),
            commit: job.execution_commit().clone(),
            operation: operation.name.clone(),
            command: saved,
            result,
            stamp: operation.started,
        };
        if operation.result.exists() {
            let previous: StageRun = serde_json::from_slice(&fs::read(&operation.result)?)?;
            ensure!(
                serde_json::to_value(&previous)? == serde_json::to_value(&run)?,
                "command result differs from terminal process evidence"
            );
        } else {
            store::atomic_json(&operation.result, &run)?;
        }
        Ok(())
    }

    pub(super) fn workflow_stage(&self, job: &mut Job, stage: &str) -> Result<()> {
        if stage == "repair" && job.operation.is_none() {
            crate::git::ensure_detached(self.paths, &self.worktree(job))?;
        }
        if matches!(stage, "release_check" | "release_repair") {
            let candidate = job
                .release_commit
                .as_ref()
                .context("release has no source")?;
            if job.operation.is_none() {
                let checkout = self.worktree(job);
                crate::git::ensure_detached(self.paths, &checkout)?;
                crate::git::unchanged(self.paths, &checkout, candidate)?;
            }
        }
        if !matches!(stage, "fix" | "analyze" | "check" | "repair") {
            ensure!(
                (job.workflow.combined_release() && job.batch.is_some()) || job.has_passing_check(),
                "workflow has no successful check"
            );
        }
        if matches!(stage, "prepare" | "deploy") {
            Self::confirm_release_check(job)?;
        }
        if !self.plan_stage(job, stage)? {
            return Ok(());
        }
        if (stage == "analyze" && job.analyzed_commit.is_none())
            || (stage == "check"
                && !job.workflow.combined_release()
                && (job.workflow.analyze.is_some() || job.workflow.repair.is_some())
                && job.resulting_commit.is_none())
        {
            let commit = job.effective_commit().clone();
            git::advance(
                self.paths,
                &self.config.common_git_dir,
                &git::result_ref(&job.id.0)?,
                None,
                &commit,
            )?;
            job.resulting_commit = Some(commit.clone());
            if stage == "analyze" {
                job.analyzed_commit = Some(commit);
            }
            self.store.save(job)?;
        }
        let operation = job.next_stage_operation(stage);
        let result_path = self.directory(job)?.join(format!("{operation}.json"));
        let command = self.workflow_command(job, stage, &operation)?;
        let request = invocation::directory(self.paths, job, &operation)?.join("request.json");
        let command = if request.exists() {
            let saved: CommandSpec = serde_json::from_slice(&fs::read(&request)?)?;
            ensure!(
                invocation::matches(command, &saved)?,
                "workflow invocation identity changed"
            );
            saved
        } else {
            ensure!(
                job.operation.is_none(),
                "admitted command request is missing"
            );
            let (selected, _) = selected_command(job, stage)?;
            // A missing absolute executable is a recorded start failure. A
            // relative path must also remain inside its source checkout.
            if !selected.program.is_absolute() && command.program.exists() {
                ensure!(
                    command
                        .program
                        .canonicalize()?
                        .starts_with(self.worktree(job).canonicalize()?),
                    "relative workflow program escapes its checkout"
                );
            }
            store::private_directory(&self.paths.job(&job.id.0).join("outputs").join(&operation))?;
            store::atomic_json(&request, &command)?;
            command
        };
        let _deployment = if stage == "deploy" {
            Some(store::lock(
                &self.paths.root.join("deployments/deployment.lock"),
                false,
            )?)
        } else {
            None
        };
        if stage == "deploy" && job.operation.is_none() {
            self.confirm_integration(job)?;
        }
        if self.begin_operation(job, operation.clone(), result_path.clone())? {
            broker::run(self.paths, &Self::workflow_key(job, &operation), &command)?;
        } else if job.phase == Phase::Cancelled {
            return Ok(());
        }
        self.reconcile_workflow(job)?;
        let run: StageRun = serde_json::from_slice(&fs::read(result_path)?)?;
        self.complete_stage(job, stage, run)
    }

    fn complete_stage(&self, job: &mut Job, stage: &str, run: StageRun) -> Result<()> {
        let success = run.result.success();
        let combined_check = job.workflow.combined_release()
            && matches!(stage, "analyze" | "check" | "release_check");
        let planned = job.stage_attempt(stage).is_some();
        let ordinary = ordinary_failure(&run);
        store::atomic_bytes(
            &self.directory(job)?.join(format!("{}.log", run.operation)),
            run.result.diagnostics().as_bytes(),
        )?;
        if stage == "repair" {
            return self.complete_repair(job, run);
        }
        // Terminal process evidence is known before source finalization.
        job.operation = None;
        if stage == "merge_repair" {
            return self.complete_merge_repair(job, run);
        }
        if stage == "release_repair" {
            return self.complete_release_repair(job, run);
        }
        if stage == "fix" {
            job.resulting_commit = Some(crate::git::retain_fixes(
                self.paths,
                &self.config.common_git_dir,
                &self.worktree(job),
                job,
            )?);
        } else if stage == "compose" {
            if success {
                self.retain_composition(job, &run)?;
            }
        } else if let Err(error) = self.verify_stage_source(job, planned, combined_check) {
            if planned {
                job.runs.push(run);
                Self::settle_stage_command(job, stage, false, false)?;
            }
            return Err(error);
        }
        job.runs.push(run);
        job.cancel_requested = self.store.job(&job.id.0)?.cancel_requested;
        let Some((success, ordinary)) = Self::settle_stage_command(job, stage, success, ordinary)?
        else {
            return if job.cancel_requested {
                self.cancel_before_command(job)
            } else {
                self.store.save(job)
            };
        };
        // A finished selection survives interruption while the next stage is
        // being set up, including when integration changes the private checkout.
        if planned && success && !job.cancel_requested {
            self.store.save(job)?;
        }
        let repairable = (stage == "analyze"
            || (stage == "check"
                && job.recheck.is_none()
                && (job.workflow.analyze.is_some() || job.workflow.repair.is_some())))
            && ordinary;
        if combined_check {
            return self.complete_combined_check(job, stage, success, ordinary);
        }
        if stage == "compose"
            && ordinary
            && !job.cancel_requested
            && job.workflow.command("merge_repair").is_ok()
            && let Some(conflict) = self.merge_conflict(job)?
        {
            job.batch
                .as_mut()
                .context("release has no membership")?
                .merge_conflict = Some(conflict);
            return self.save(job, Phase::RepairingMerge);
        }
        if !success && repairable && !job.cancel_requested {
            if job.repair_budget().unavailable.is_none() {
                return self.save(job, Phase::Repairing);
            }
            job.stopped_phase = Some(job.phase);
            job.outcome_message = Some(format!(
                "Workflow {stage} awaits agent repair for {}",
                job.effective_commit()
            ));
            return self.save(job, Phase::AwaitingRepair);
        }
        if !success {
            return self.fail_workflow_stage(job, stage);
        }
        // A successful deployment is the cumulative base even if cancellation
        // was requested while that command was already running.
        if stage == "deploy" && job.batch.is_some() {
            self.record_release(job)?;
        }
        if job.cancel_requested {
            return self.finish(
                job,
                Phase::Cancelled,
                format!("Cancelled after {stage} settled"),
                false,
            );
        }
        self.advance_workflow(job, stage)
    }

    fn verify_stage_source(&self, job: &Job, planned: bool, combined_check: bool) -> Result<()> {
        let workflow = &job.workflow;
        if planned
            || workflow.fix.is_some()
            || workflow.analyze.is_some()
            || workflow.repair.is_some()
            || workflow.batch.is_some()
            || workflow.integration().is_some()
        {
            let checkout = self.worktree(job);
            git::unchanged(self.paths, &checkout, job.execution_commit())?;
            if combined_check {
                git::ensure_detached(self.paths, &checkout)?;
            }
        }
        Ok(())
    }

    fn settle_stage_command(
        job: &mut Job,
        stage: &str,
        success: bool,
        ordinary: bool,
    ) -> Result<Option<(bool, bool)>> {
        if job.stage_attempt(stage).is_none() {
            return Ok(Some((success, ordinary)));
        }
        let attempt = job
            .stage_attempts
            .last_mut()
            .context("stage attempt disappeared")?;
        ensure!(
            attempt.stage == stage && attempt.outcome.is_none(),
            "stage attempt is not active"
        );
        attempt.settled += 1;
        let can_continue = success || (stage == "analyze" && ordinary);
        if can_continue && attempt.settled < attempt.selected.len() {
            return Ok(None);
        }
        let (success, ordinary) = if stage == "analyze" && can_continue {
            let runs = attempt
                .runs(&job.runs)
                .context("analysis attempt has no runs")?;
            let findings = runs.iter().any(ordinary_failure);
            (!findings, findings)
        } else {
            (success, ordinary)
        };
        attempt.outcome = Some(if success {
            StageOutcome::Succeeded
        } else {
            StageOutcome::Failed
        });
        Ok(Some((success, ordinary)))
    }

    fn complete_combined_check(
        &self,
        job: &mut Job,
        stage: &str,
        success: bool,
        ordinary_failure: bool,
    ) -> Result<()> {
        if job.cancel_requested {
            return self.finish(
                job,
                Phase::Cancelled,
                format!("Cancelled after {stage} settled"),
                false,
            );
        }
        if success {
            return self.advance_workflow(job, stage);
        }
        if ordinary_failure {
            if stage != "release_check" {
                return self.defer_release(job);
            }
            if let Some(budget) = job.release_repair_budget() {
                match budget.unavailable {
                    None => return self.save(job, Phase::RepairingRelease),
                    Some(RepairUnavailable::LimitExhausted) => {
                        job.last_error = Some(format!(
                            "Automatic release repair limit exhausted ({}/{})",
                            budget.used, budget.limit
                        ));
                    }
                    Some(RepairUnavailable::NotConfigured) => {}
                }
            }
        }
        self.fail_workflow_stage(job, stage)
    }

    fn fail_workflow_stage(&self, job: &mut Job, stage: &str) -> Result<()> {
        self.finish(
            job,
            Phase::Failed,
            format!("Workflow {stage} failed for {}", job.execution_commit()),
            false,
        )
    }

    fn advance_workflow(&self, job: &mut Job, stage: &str) -> Result<()> {
        if stage == "fix" {
            return self.save(
                job,
                if job.workflow.analyze.is_some() {
                    Phase::Analyzing
                } else {
                    Phase::Checking
                },
            );
        }
        if stage == "analyze" {
            return self.save(job, Phase::Checking);
        }
        if stage == "check" && job.workflow.batch.is_some() {
            return self.defer_release(job);
        }
        if stage == "check" && job.workflow.integration().is_some() {
            return self.compose_single(job);
        }
        if stage == "compose" && job.workflow.combined_release() {
            return self.save(job, Phase::CheckingRelease);
        }
        if matches!(stage, "check" | "compose" | "release_check") && job.workflow.prepare.is_some()
        {
            return self.save(job, Phase::Preparing);
        }
        if stage != "deploy" && job.workflow.deploy.is_some() {
            if job.workflow.integration().is_some() {
                return self.ready_to_merge(job);
            }
            return self.save(job, Phase::Deploying);
        }
        self.finish(
            job,
            Phase::Succeeded,
            "Configured workflow succeeded".into(),
            false,
        )
    }

    fn complete_merge_repair(&self, job: &mut Job, run: StageRun) -> Result<()> {
        let success = run.result.success();
        job.runs.push(run);
        job.cancel_requested = self.store.job(&job.id.0)?.cancel_requested;
        if job.cancel_requested {
            return self.finish(
                job,
                Phase::Cancelled,
                "Cancelled after merge repair settled".into(),
                false,
            );
        }
        ensure!(success, "Workflow merge repair failed");
        self.accept_merge_repair(job)?;
        self.save(job, Phase::Composing)
    }

    fn complete_release_repair(&self, job: &mut Job, run: StageRun) -> Result<()> {
        let success = run.result.success();
        job.runs.push(run);
        job.cancel_requested = self.store.job(&job.id.0)?.cancel_requested;
        if job.cancel_requested {
            return self.finish(
                job,
                Phase::Cancelled,
                "Cancelled after release repair settled".into(),
                false,
            );
        }
        ensure!(
            success,
            "Workflow release repair failed for {}",
            job.execution_commit()
        );
        self.retain_release_repair(job)?;
        self.save(job, Phase::CheckingRelease)
    }

    fn complete_repair(&self, job: &mut Job, run: StageRun) -> Result<()> {
        let _admission = store::lock(&self.paths.root.join("admission.lock"), true)?;
        let pending = job.pending_repair();
        if pending.is_none() && self.store.job(&job.id.0)?.cancel_requested {
            job.operation = None;
            job.runs.push(run);
            return self.finish(
                job,
                Phase::Cancelled,
                "Cancelled after repair settled".into(),
                false,
            );
        }
        let selected = (|| {
            ensure!(
                run.result.success(),
                "Workflow repair failed for {}",
                job.effective_commit()
            );
            let commit = if let Some((input, _)) = pending {
                input.clone()
            } else {
                crate::git::commit(self.paths, &self.worktree(job), "HEAD")?
            };
            super::validate_repair(self.paths, &self.config, job, &commit)?;
            Ok(commit)
        })();
        match selected {
            Ok(commit) => super::accept_repair(
                self.paths,
                &self.store,
                &self.config,
                job,
                commit,
                Some(run),
            ),
            Err(error) => {
                if pending.is_none() {
                    job.operation = None;
                    job.runs.push(run);
                }
                Err(error)
            }
        }
    }
}

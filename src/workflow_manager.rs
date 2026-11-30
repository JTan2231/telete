//! Current command selection and reconciliation; recovery never launches work.

use super::{Context, Job, Phase, Result, StageRun, Worker, bail, ensure, fs, json, store};
use crate::{broker, invocation, process::CommandSpec};
use store::RepairUnavailable;

impl Worker<'_> {
    fn workflow_command(&self, job: &Job, stage: &str, operation: &str) -> Result<CommandSpec> {
        let selected = job.workflow.command(stage)?;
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
        if job.workflow.analyze.is_some() {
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
        let stdin = if matches!(stage, "repair" | "merge_repair" | "release_repair") {
            let failed = job
                .runs
                .last()
                .context("repair has no triggering failure")?;
            let matches_stage = match stage {
                "merge_repair" => failed.stage == "compose",
                "release_repair" => {
                    failed.stage == "release_check" && failed.commit == *job.execution_commit()
                }
                _ => {
                    matches!(failed.stage.as_str(), "analyze" | "check")
                        && failed.commit == *job.effective_commit()
                }
            };
            ensure!(
                matches_stage && !failed.result.success(),
                "repair does not match the failed stage"
            );
            Some(failed.result.diagnostics())
        } else {
            None
        };
        let output = self.paths.job(&job.id.0).join("outputs").join(operation);
        crate::invocation::bind(
            self.paths,
            job,
            operation,
            stage,
            &inputs,
            &json!({"directory":output}),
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
            serde_json::to_value(&saved)? == serde_json::to_value(&command)?,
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
        if (stage == "analyze" && job.analyzed_commit.is_none())
            || (stage == "check"
                && !job.workflow.combined_release()
                && job.workflow.repair.is_some()
                && job.resulting_commit.is_none())
        {
            let commit = job.effective_commit().clone();
            crate::git::advance(
                self.paths,
                &self.config.common_git_dir,
                &crate::git::result_ref(&job.id.0)?,
                None,
                &commit,
            )?;
            job.resulting_commit = Some(commit.clone());
            if stage == "analyze" {
                job.analyzed_commit = Some(commit);
            }
            self.store.save(job)?;
        }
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
                (job.workflow.combined_release() && job.batch.is_some())
                    || job
                        .runs
                        .iter()
                        .any(|run| run.stage == "check" && run.result.success()),
                "workflow has no successful check"
            );
        }
        if matches!(stage, "prepare" | "deploy") {
            Self::confirm_release_check(job)?;
        }
        let operation = job.next_stage_operation(stage);
        let result_path = self.directory(job)?.join(format!("{operation}.json"));
        let command = self.workflow_command(job, stage, &operation)?;
        let request = invocation::directory(self.paths, job, &operation)?.join("request.json");
        if request.exists() {
            let saved: CommandSpec = serde_json::from_slice(&fs::read(&request)?)?;
            ensure!(
                serde_json::to_value(saved)? == serde_json::to_value(&command)?,
                "workflow invocation identity changed"
            );
        } else {
            ensure!(
                job.operation.is_none(),
                "admitted command request is missing"
            );
            let selected = job.workflow.command(stage)?;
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
        }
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
        }
        self.reconcile_workflow(job)?;
        let run: StageRun = serde_json::from_slice(&fs::read(result_path)?)?;
        self.complete_stage(job, stage, run)
    }

    fn complete_stage(&self, job: &mut Job, stage: &str, run: StageRun) -> Result<()> {
        let success = run.result.success();
        let combined_check = job.workflow.combined_release()
            && matches!(stage, "analyze" | "check" | "release_check");
        let ordinary_failure = run
            .result
            .exit_code
            .is_some_and(|code| code != 0 && run.result.exited_with(&[code]));
        let repairable = (stage == "analyze"
            || (stage == "check"
                && job.recheck.is_none()
                && (job.workflow.analyze.is_some() || job.workflow.repair.is_some())))
            && ordinary_failure;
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
        } else if job.workflow.fix.is_some()
            || job.workflow.analyze.is_some()
            || job.workflow.repair.is_some()
            || job.workflow.batch.is_some()
            || job.workflow.integration().is_some()
        {
            crate::git::unchanged(self.paths, &self.worktree(job), job.execution_commit())?;
            if combined_check {
                crate::git::ensure_detached(self.paths, &self.worktree(job))?;
            }
        }
        job.runs.push(run);
        job.cancel_requested = self.store.job(&job.id.0)?.cancel_requested;
        if combined_check {
            return self.complete_combined_check(job, stage, success, ordinary_failure);
        }
        if stage == "compose"
            && ordinary_failure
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
            self.note_attention(
                job,
                crate::notification::Kind::AwaitingRepair,
                "Manual repair required",
            );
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

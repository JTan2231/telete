//! Private durable queue records.

use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::model::{CommitId, JobId};
use crate::paths::Paths;
use crate::workflow::{StageRun, Workflow};

const SCHEMA: u32 = 3;
pub(crate) const COMPLETION_LIMIT: usize = 128;
const APPLICATION: u32 = 0x5445_4c45;
const STALE_RETRIES: &str = "SELECT substr(retry.key,7) AS release FROM control AS retry
     WHERE retry.key LIKE 'retry:%'
        AND NOT EXISTS (SELECT 1 FROM jobs
            WHERE json_extract(data,'$.release_id') = substr(retry.key,7))
        AND NOT EXISTS (SELECT 1 FROM control AS result
            WHERE result.key LIKE 'result:%'
            AND json_extract(result.value,'$.release_id') = substr(retry.key,7))
        AND NOT EXISTS (SELECT 1 FROM jobs JOIN json_each(retry.value,'$.attempt')
            ON jobs.id = json_each.value)";

pub(crate) fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

pub(crate) fn private_directory(path: &Path) -> Result<()> {
    crate::paths::ensure_private(path)
}

pub(crate) fn atomic_bytes(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path.parent().context("state file has no parent")?;
    private_directory(parent)?;
    if let Ok(metadata) = fs::symlink_metadata(path) {
        ensure!(
            metadata.is_file()
                && !metadata.file_type().is_symlink()
                && metadata.permissions().mode() & 0o777 == 0o600,
            "state file must be private and regular"
        );
    }
    let temporary = parent.join(format!(".{}.tmp", uuid::Uuid::now_v7()));
    let result = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temporary)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::rename(&temporary, path)?;
        File::open(parent)?.sync_all()?;
        Ok(())
    })();
    if temporary.exists() {
        let _ = fs::remove_file(temporary);
    }
    result
}

pub(crate) fn atomic_json<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let mut bytes = serde_json::to_vec_pretty(value)?;
    bytes.push(b'\n');
    atomic_bytes(path, &bytes)
}

pub(crate) fn lock(path: &Path, blocking: bool) -> Result<crate::paths::FileLock> {
    crate::paths::lock(path, blocking)
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Config {
    pub state_root: PathBuf,
    pub repository: PathBuf,
    pub common_git_dir: PathBuf,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Phase {
    Queued,
    Starting,
    Fixing,
    Analyzing,
    AwaitingRepair,
    Repairing,
    Checking,
    WaitingRelease,
    Composing,
    RepairingMerge,
    CheckingRelease,
    RepairingRelease,
    Preparing,
    WaitingMerge,
    Merging,
    Deploying,
    Blocked,
    Succeeded,
    Failed,
    Cancelled,
}

impl Phase {
    pub(crate) fn terminal(self) -> bool {
        matches!(self, Self::Succeeded | Self::Failed | Self::Cancelled)
    }

    pub(crate) fn automatic_repair(self) -> bool {
        matches!(
            self,
            Self::Repairing | Self::RepairingMerge | Self::RepairingRelease
        )
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Starting => "starting",
            Self::Fixing => "fixing",
            Self::Analyzing => "analyzing",
            Self::AwaitingRepair => "awaiting_repair",
            Self::Repairing => "repairing",
            Self::Checking => "checking",
            Self::WaitingRelease => "waiting_release",
            Self::Composing => "composing",
            Self::RepairingMerge => "repairing_merge",
            Self::CheckingRelease => "checking_release",
            Self::RepairingRelease => "repairing_release",
            Self::Preparing => "preparing",
            Self::WaitingMerge => "waiting_merge",
            Self::Merging => "merging",
            Self::Deploying => "deploying",
            Self::Blocked => "blocked",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    pub(crate) fn stage(self) -> &'static str {
        match self {
            Self::Fixing => "fix",
            Self::Analyzing => "analyze",
            Self::Checking => "check",
            Self::Repairing => "repair",
            Self::Composing => "compose",
            Self::RepairingMerge => "merge_repair",
            Self::CheckingRelease => "release_check",
            Self::RepairingRelease => "release_repair",
            Self::Preparing => "prepare",
            Self::Merging => "merge",
            Self::Deploying => "deploy",
            phase => phase.name(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Operation {
    pub phase: Phase,
    pub name: String,
    pub commit: CommitId,
    pub result: PathBuf,
    pub started: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Cleanup {
    pub state: String,
    pub registration: Option<PathBuf>,
    pub recorded: bool,
    pub updated: u64,
    pub error: Option<String>,
}

impl Default for Cleanup {
    fn default() -> Self {
        Self {
            state: "pending".into(),
            registration: None,
            recorded: false,
            updated: now(),
            error: None,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MergeConflict {
    pub head: CommitId,
    pub member: CommitId,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReleaseBatch {
    pub members: Vec<JobId>,
    pub base: CommitId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<CommitId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub composition_head: Option<CommitId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge_conflict: Option<MergeConflict>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct RecheckSource {
    pub commit: CommitId,
    pub analyzed: Option<CommitId>,
    pub repaired: Option<CommitId>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub selected_checks: Vec<usize>,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct RetryMember {
    pub id: JobId,
    pub commit: CommitId,
    pub checked: Option<RecheckSource>,
    pub workflow: Workflow,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub change_base: Option<CommitId>,
    pub development_worktree: Option<crate::git::DevelopmentWorktree>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub submission_worktree: Option<PathBuf>,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct ReleaseRetry {
    pub base: CommitId,
    pub members: Vec<RetryMember>,
    pub attempt: Option<Vec<JobId>>,
}

impl ReleaseRetry {
    pub(crate) fn leader_index(&self, leader: &JobId) -> Result<usize> {
        self.members
            .iter()
            .position(|member| &member.id == leader)
            .context("retry recipe has no release leader")
    }
}

#[derive(Serialize, Deserialize)]
pub(crate) struct ReleaseFailure {
    pub job: JobId,
    pub stage: String,
    pub reason: String,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct ReleaseReport {
    pub id: JobId,
    pub phase: Phase,
    pub members: Vec<JobId>,
    pub candidate_commit: Option<CommitId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_of: Option<JobId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure: Option<ReleaseFailure>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RepairHandoff {
    pub input: CommitId,
    pub result: CommitId,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum RepairUnavailable {
    NotConfigured,
    LimitExhausted,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct RepairBudget {
    pub used: usize,
    pub limit: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unavailable: Option<RepairUnavailable>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SelectedCommand {
    pub index: usize,
    pub id: Option<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum StageOutcome {
    Succeeded,
    Skipped,
    Failed,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StageAttempt {
    pub stage: String,
    pub base: Option<CommitId>,
    pub commit: CommitId,
    pub selected: Vec<SelectedCommand>,
    pub first_run: usize,
    pub settled: usize,
    pub outcome: Option<StageOutcome>,
}

impl StageAttempt {
    pub(crate) fn runs<'a>(&self, runs: &'a [StageRun]) -> Option<&'a [StageRun]> {
        runs.get(self.first_run..self.first_run.checked_add(self.settled)?)
    }

    fn add_status(&self, job: &Job, phase: Phase, value: &mut serde_json::Value) {
        let runs = self.runs(&job.runs).unwrap_or_default();
        let operation = job.operation.as_ref().filter(|op| op.phase == phase);
        value["operation"] = serde_json::json!(
            operation
                .map(|op| &op.name)
                .or_else(|| runs.last().map(|run| &run.operation))
        );
        value["base"] = serde_json::json!(self.base);
        value["commands"] = serde_json::Value::Array(self.selected.iter().enumerate().map(|(index, selected)| {
            let run = runs.get(index);
            let operation = operation.filter(|_| index == self.settled);
            let status = if let Some(run) = run {
                if run.result.success() { "succeeded" } else { "failed" }
            } else if operation.is_some() {
                if job.unresolved { "unresolved" } else { "running" }
            } else if self.outcome.is_some() || job.phase.terminal() {
                "not_run"
            } else {
                "pending"
            };
            serde_json::json!({
                "id": selected.id,
                "operation": run.map(|run| &run.operation).or_else(|| operation.map(|op| &op.name)),
                "status": status,
            })
        }).collect());
    }

    fn passed(&self, commit: &CommitId, runs: &[StageRun]) -> bool {
        if &self.commit != commit {
            return false;
        }
        match self.outcome {
            Some(StageOutcome::Skipped) => self.selected.is_empty() && self.settled == 0,
            Some(StageOutcome::Succeeded) => {
                !self.selected.is_empty()
                    && self.settled == self.selected.len()
                    && self.runs(runs).is_some_and(|runs| {
                        runs.iter().zip(&self.selected).all(|(run, selected)| {
                            run.stage == self.stage
                                && run.commit == self.commit
                                && run.result.success()
                                && run.command.context.as_ref().is_some_and(|context| {
                                    context.value["command_id"].as_str() == selected.id.as_deref()
                                })
                        })
                    })
            }
            _ => false,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
// Persist orthogonal facts independently of the phase: cancellation
// and uncertain operations can coexist and must survive recovery.
pub(crate) struct Job {
    pub id: JobId,
    pub sequence: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shared_order: Option<u64>,
    pub revision: u64,
    pub phase: Phase,
    pub cancel_requested: bool,
    pub created: u64,
    pub updated: u64,
    pub commit: CommitId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resulting_commit: Option<CommitId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub analyzed_commit: Option<CommitId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repaired_commit: Option<CommitId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repair_handoff: Option<RepairHandoff>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_id: Option<JobId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_of: Option<JobId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recheck: Option<RecheckSource>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch: Option<ReleaseBatch>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_commit: Option<CommitId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub integration_base: Option<CommitId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merged_commit: Option<CommitId>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub merge_requested: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub merge_cleanup: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub development_worktree: Option<crate::git::DevelopmentWorktree>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub submission_worktree: Option<PathBuf>,
    pub workflow: Workflow,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub change_base: Option<CommitId>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stage_attempts: Vec<StageAttempt>,
    pub runs: Vec<StageRun>,
    pub operation: Option<Operation>,
    pub outcome: Option<Phase>,
    pub outcome_message: Option<String>,
    pub stopped_phase: Option<Phase>,
    pub unresolved: bool,
    pub last_error: Option<String>,
    pub cleanup: Cleanup,
}

impl Job {
    pub(crate) fn next_stage_operation(&self, stage: &str) -> String {
        format!("workflow-{stage}-{}", self.runs.len())
    }

    pub(crate) fn effective_commit(&self) -> &CommitId {
        self.resulting_commit.as_ref().unwrap_or(&self.commit)
    }

    pub(crate) fn has_passing_check(&self) -> bool {
        self.passed_stage("check", self.effective_commit(), &self.runs)
    }

    pub(crate) fn has_passing_release_check(&self, candidate: &CommitId) -> bool {
        self.passed_stage("release_check", candidate, self.release_runs())
    }

    fn passed_stage(&self, stage: &str, commit: &CommitId, runs: &[StageRun]) -> bool {
        if self
            .workflow
            .stage_commands(stage)
            .is_some_and(|commands| !commands.is_legacy())
        {
            self.stage_attempt(stage)
                .is_some_and(|attempt| attempt.passed(commit, &self.runs))
        } else {
            runs.iter()
                .any(|run| run.stage == stage && &run.commit == commit && run.result.success())
        }
    }

    pub(crate) fn stage_attempt(&self, stage: &str) -> Option<&StageAttempt> {
        let first = if stage == "release_check" {
            self.release_commit.as_ref()?;
            self.runs.len() - self.release_runs().len()
        } else {
            0
        };
        self.stage_attempts
            .iter()
            .rev()
            .find(|attempt| attempt.stage == stage && attempt.first_run >= first)
    }

    pub(crate) fn pending_repair(&self) -> Option<(&CommitId, &CommitId)> {
        if let Some(handoff) = &self.repair_handoff {
            return Some((&handoff.input, &handoff.result));
        }
        // A direct repair records its input in repaired_commit before applying it.
        self.repaired_commit
            .as_ref()
            .filter(|commit| {
                !self.workflow.amend_repair && self.resulting_commit.as_ref() != Some(*commit)
            })
            .map(|commit| (commit, commit))
    }

    pub(crate) fn accepted_repair(&self) -> Option<&CommitId> {
        self.repaired_commit.as_ref().filter(|commit| {
            self.workflow.amend_repair || self.resulting_commit.as_ref() == Some(*commit)
        })
    }

    pub(crate) fn execution_commit(&self) -> &CommitId {
        let phase = if self.phase == Phase::Blocked {
            self.stopped_phase.unwrap_or(self.phase)
        } else {
            self.phase
        };
        match phase {
            Phase::Composing => return self.stage_commit("compose"),
            Phase::RepairingMerge => return self.stage_commit("merge_repair"),
            _ => {}
        }
        self.release_commit
            .as_ref()
            .unwrap_or_else(|| self.effective_commit())
    }

    fn stage_commit(&self, stage: &str) -> &CommitId {
        if stage == "fix" {
            &self.commit
        } else if stage == "analyze" {
            self.analyzed_commit
                .as_ref()
                .or_else(|| self.stage_attempt(stage).map(|attempt| &attempt.commit))
                .unwrap_or_else(|| self.effective_commit())
        } else if matches!(stage, "compose" | "merge_repair") {
            self.batch.as_ref().map_or_else(
                || self.effective_commit(),
                |batch| {
                    if stage == "merge_repair"
                        && let Some(conflict) = &batch.merge_conflict
                    {
                        return &conflict.head;
                    }
                    batch.composition_head.as_ref().unwrap_or(&batch.base)
                },
            )
        } else if matches!(
            stage,
            "release_check" | "release_repair" | "prepare" | "merge" | "deploy"
        ) {
            self.execution_commit()
        } else {
            self.effective_commit()
        }
    }

    pub(crate) fn release_runs(&self) -> &[StageRun] {
        self.runs
            .iter()
            .rposition(|run| run.stage == "compose")
            .map_or(&[], |index| &self.runs[index + 1..])
    }

    pub(crate) fn repair_budget(&self) -> RepairBudget {
        self.automatic_repair_budget(
            &self.runs,
            "repair",
            Phase::Repairing,
            self.workflow.repair.is_some(),
            self.workflow.max_auto_repairs,
        )
    }

    pub(crate) fn automatic_repair_pending(&self) -> bool {
        self.phase.automatic_repair() && self.operation.is_none()
    }

    pub(crate) fn release_repair_budget(&self) -> Option<RepairBudget> {
        let batch = self
            .workflow
            .batch
            .as_ref()
            .filter(|batch| batch.check.is_some())?;
        let runs = if self.release_commit.is_some() {
            self.release_runs()
        } else {
            &[]
        };
        Some(self.automatic_repair_budget(
            runs,
            "release_repair",
            Phase::RepairingRelease,
            batch.repair.is_some(),
            batch.max_auto_repairs,
        ))
    }

    fn automatic_repair_budget(
        &self,
        runs: &[StageRun],
        stage: &str,
        phase: Phase,
        configured: bool,
        limit: u32,
    ) -> RepairBudget {
        // An admitted attempt starts as an operation and settles as one run.
        // Both are durable and recovery uses the same operation identity.
        let admitted = self
            .operation
            .as_ref()
            .is_some_and(|operation| operation.phase == phase);
        let used = runs.iter().filter(|run| run.stage == stage).count() + usize::from(admitted);
        let unavailable = if !configured {
            Some(RepairUnavailable::NotConfigured)
        } else if used >= limit as usize {
            Some(RepairUnavailable::LimitExhausted)
        } else {
            None
        };
        RepairBudget {
            used,
            limit,
            unavailable,
        }
    }

    fn stage_run(&self, stage: &str, active: bool) -> Option<&StageRun> {
        if (active
            && matches!(
                stage,
                "compose" | "merge_repair" | "repair" | "release_check" | "release_repair"
            ))
            || (stage == "check"
                && matches!(
                    self.phase,
                    Phase::Queued | Phase::Starting | Phase::Checking
                ))
        {
            return None;
        }
        let runs = if matches!(stage, "release_check" | "release_repair") {
            self.release_runs()
        } else {
            &self.runs
        };
        runs.iter().rev().find(|run| {
            run.stage == stage
                && (matches!(stage, "repair" | "merge_repair" | "release_repair")
                    || *self.stage_commit(stage) == run.commit)
        })
    }

    fn stages(&self) -> [(&'static str, bool, Phase); 11] {
        let workflow = &self.workflow;
        let combined = workflow.combined_release();
        let preliminary = !combined
            || (self.retry_of.is_none()
                && self
                    .release_id
                    .as_ref()
                    .is_none_or(|leader| *leader == self.id));
        [
            ("fix", workflow.fix.is_some() && !combined, Phase::Fixing),
            (
                "analyze",
                workflow.analyze.is_some() && preliminary,
                Phase::Analyzing,
            ),
            ("check", preliminary, Phase::Checking),
            (
                "repair",
                workflow.repair.is_some() && !combined,
                Phase::Repairing,
            ),
            ("compose", self.batch.is_some(), Phase::Composing),
            (
                "merge_repair",
                self.batch.is_some() && workflow.command("merge_repair").is_ok(),
                Phase::RepairingMerge,
            ),
            (
                "release_check",
                self.batch.is_some() && combined,
                Phase::CheckingRelease,
            ),
            (
                "release_repair",
                self.batch.is_some() && workflow.command("release_repair").is_ok(),
                Phase::RepairingRelease,
            ),
            ("prepare", workflow.prepare.is_some(), Phase::Preparing),
            ("merge", workflow.integration().is_some(), Phase::Merging),
            ("deploy", workflow.deploy.is_some(), Phase::Deploying),
        ]
    }

    fn stage_output(&self, stage: &str, requested: bool, phase: Phase) -> serde_json::Value {
        let active = self
            .operation
            .as_ref()
            .is_some_and(|operation| operation.phase == phase)
            || self.phase == phase;
        let stopped = self.stopped_phase == Some(phase);
        let composing = matches!(stage, "compose" | "merge_repair");
        let run = self.stage_run(stage, active);
        let attempt = self.stage_attempt(stage).filter(|attempt| {
            &attempt.commit == self.stage_commit(stage)
                && (stage != "check" || !matches!(self.phase, Phase::Queued | Phase::Starting))
        });
        let status = if !requested {
            "not_requested"
        } else if (active || stopped) && self.unresolved {
            "unresolved"
        } else if self.phase == phase && self.automatic_repair_pending() {
            "pending"
        } else if composing && active {
            "running"
        } else if stage == "merge" && self.merged_commit.is_some() {
            "succeeded"
        } else if stage == "merge" && self.phase == Phase::WaitingMerge {
            "waiting"
        } else if matches!(stage, "repair" | "merge_repair" | "release_repair")
            && stopped
            && self.outcome == Some(Phase::Failed)
        {
            "failed"
        } else if let Some(attempt) = attempt {
            match attempt.outcome {
                Some(StageOutcome::Skipped) => "skipped",
                Some(StageOutcome::Succeeded) => "succeeded",
                Some(StageOutcome::Failed)
                    if stage == "analyze" && self.accepted_repair().is_some() =>
                {
                    "accepted_after_repair"
                }
                Some(StageOutcome::Failed) => "failed",
                None if stopped && self.outcome == Some(Phase::Failed) => "failed",
                None if active => "running",
                None if self.phase.terminal() => "not_run",
                None => "pending",
            }
        } else if let Some(run) = run {
            if run.result.success() {
                "succeeded"
            } else if stage == "analyze" && self.accepted_repair().is_some() {
                "accepted_after_repair"
            } else {
                "failed"
            }
        } else if stopped && self.outcome == Some(Phase::Failed) {
            "failed"
        } else if active {
            "running"
        } else if self.phase.terminal() || self.outcome.is_some() {
            "not_run"
        } else {
            "pending"
        };
        let mut value = serde_json::json!({
            "stage": stage,
            "status": status,
            "commit": run.map_or_else(|| self.stage_commit(stage), |run| &run.commit),
            "operation": run.map(|run| &run.operation),
        });
        if let Some(attempt) = attempt {
            attempt.add_status(self, phase, &mut value);
        }
        value
    }

    pub(crate) fn output(&self) -> Result<Value> {
        let mut value = serde_json::to_value(self)?;
        if let Some(fields) = value.as_object_mut() {
            fields.remove("submission_worktree");
            fields.remove("stage_attempts");
        }
        if self.resulting_commit.is_some() {
            value["result_ref"] = serde_json::json!(crate::git::result_ref(&self.id.0)?);
        }
        self.with_stage_status(value)
    }

    pub(crate) fn summary(&self, paths: &Paths) -> Result<Value> {
        // Project only metadata. Serializing the job first would copy every
        // command, its context and its captured streams on every refresh.
        let mut value = json!({
            "id": self.id, "sequence": self.sequence, "revision": self.revision,
            "created": self.created, "updated": self.updated, "phase": self.phase,
            "cancel_requested": self.cancel_requested, "unresolved": self.unresolved,
            "outcome": self.outcome, "outcome_message": self.outcome_message,
            "last_error": self.last_error, "stopped_phase": self.stopped_phase,
            "merge_requested": self.merge_requested, "merge_cleanup": self.merge_cleanup,
            "change_base": self.change_base,
            "operation": self.operation.as_ref().map(|op| json!({
                "name": op.name, "phase": op.phase, "commit": op.commit, "started": op.started,
            })),
        });
        let source = serde_json::to_value(ActivitySource::for_job(self)?)?;
        for (key, field) in source.as_object().context("invalid source metadata")? {
            value[key] = field.clone();
        }
        let mut runs = Vec::with_capacity(self.runs.len());
        for run in &self.runs {
            let result = &run.result;
            let mut entry = json!({
                "stage": run.stage, "operation": run.operation, "commit": run.commit,
                "stamp": run.stamp,
                "command_id": run.command.context.as_ref()
                    .and_then(|context| context.value["command_id"].as_str()),
                "result": {
                    "exit_code": result.exit_code, "signal": result.signal,
                    "timed_out": result.timed_out, "start_error": result.start_error,
                    "output_error": result.output_error,
                },
            });
            if let Some(log) = paths.diagnostic_path(&self.id.0, &run.operation) {
                entry["diagnostic_path"] = json!(log);
            }
            runs.push(entry);
        }
        value["runs"] = Value::Array(runs);
        if matches!(self.phase, Phase::Failed | Phase::AwaitingRepair)
            && let Some(log) = self.stopped_diagnostic(paths)
        {
            value["diagnostic_path"] = json!(log);
        }
        self.with_stage_status(value)
    }

    pub(crate) fn stopped_diagnostic(&self, paths: &Paths) -> Option<PathBuf> {
        let stage = self.stopped_phase.unwrap_or(self.phase).stage();
        // Finalization may fail after writing the log but before appending the run.
        if self.phase == Phase::Failed
            && let Some(log) = paths.diagnostic_path(&self.id.0, &self.next_stage_operation(stage))
        {
            return Some(log);
        }
        let run = self
            .runs
            .iter()
            .rev()
            .take_while(|run| run.stage == stage)
            .find(|run| self.phase != Phase::AwaitingRepair || !run.result.success())?;
        paths.diagnostic_path(&self.id.0, &run.operation)
    }

    fn with_stage_status(&self, mut value: Value) -> Result<Value> {
        if !self.workflow.combined_release()
            && self.recheck.is_none()
            && (self.workflow.analyze.is_some() || self.workflow.repair.is_some())
        {
            value["automatic_repair"] = serde_json::to_value(self.repair_budget())?;
        }
        if self.phase == Phase::AwaitingRepair {
            value["next_action"] = serde_json::json!("repair");
        }
        value["stages"] = serde_json::Value::Array(
            self.stages()
                .into_iter()
                .filter(|(stage, requested, _)| {
                    !matches!(
                        *stage,
                        "analyze"
                            | "repair"
                            | "compose"
                            | "merge_repair"
                            | "release_check"
                            | "release_repair"
                            | "merge"
                    ) || *requested
                })
                .map(|(stage, requested, phase)| self.stage_output(stage, requested, phase))
                .collect(),
        );
        Ok(value)
    }
}

pub(crate) struct Store {
    db: Connection,
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ActivitySource {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commit: Option<CommitId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resulting_commit: Option<CommitId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub analyzed_commit: Option<CommitId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repaired_commit: Option<CommitId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub release_commit: Option<CommitId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub merged_commit: Option<CommitId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub integration_base: Option<CommitId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deployed_commit: Option<CommitId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub release_id: Option<JobId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_of: Option<JobId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result_ref: Option<String>,
    #[serde(rename = "merge_cleanup", skip_serializing)]
    _merge_cleanup: Option<Vec<String>>,
}

impl ActivitySource {
    pub(crate) fn for_job(job: &Job) -> Result<Self> {
        Ok(Self {
            commit: Some(job.commit.clone()),
            resulting_commit: job.resulting_commit.clone(),
            analyzed_commit: job.analyzed_commit.clone(),
            repaired_commit: job.accepted_repair().cloned(),
            release_commit: job.release_commit.clone(),
            merged_commit: job.merged_commit.clone(),
            integration_base: job.integration_base.clone(),
            deployed_commit: job
                .runs
                .iter()
                .rev()
                .find(|run| run.stage == "deploy" && run.result.success())
                .map(|run| run.commit.clone()),
            release_id: job.release_id.clone(),
            retry_of: job.retry_of.clone(),
            result_ref: job
                .resulting_commit
                .as_ref()
                .map(|_| crate::git::result_ref(&job.id.0))
                .transpose()?,
            _merge_cleanup: None,
        })
    }
}

pub(crate) struct ActivityCompletion {
    pub id: JobId,
    pub phase: Phase,
    pub sequence: u64,
    pub updated: u64,
    pub source: ActivitySource,
}

pub(crate) struct ActivityRetry {
    pub members: Vec<JobId>,
    pub attempt: Option<JobId>,
    pub legacy: bool,
}

fn discard_legacy_notify(workflow: &mut serde_json::Value) -> serde_json::Result<bool> {
    if let Some(fields) = workflow.as_object_mut()
        && let Some(notify) = fields.remove("notify")
    {
        serde_json::from_value::<Option<crate::workflow::WorkflowCommand>>(notify)?;
        return Ok(true);
    }
    Ok(false)
}

fn activity_job(text: &str) -> serde_json::Result<(Job, bool)> {
    serde_json::from_str(text)
        .map(|job| (job, false))
        .or_else(|original| {
            let mut record: serde_json::Value = serde_json::from_str(text)?;
            let Some(fields) = record.as_object_mut() else {
                return Err(original);
            };
            let notification = fields.remove("notification");
            let notify = fields
                .get_mut("workflow")
                .map(discard_legacy_notify)
                .transpose()?;
            if notification.is_none() && notify != Some(true) {
                return Err(original);
            }
            if let Some(event) = notification {
                // The retired event has no corresponding wake or workflow operation.
                serde_json::from_value::<Option<serde_json::Map<String, serde_json::Value>>>(
                    event,
                )?;
            }
            serde_json::from_value(record).map(|job| (job, true))
        })
}

fn activity_retry(text: &str) -> serde_json::Result<(ReleaseRetry, bool)> {
    serde_json::from_str(text)
        .map(|recipe| (recipe, false))
        .or_else(|original| {
            let mut record: serde_json::Value = serde_json::from_str(text)?;
            let mut legacy = false;
            if let Some(members) = record
                .get_mut("members")
                .and_then(serde_json::Value::as_array_mut)
            {
                for member in members {
                    if let Some(workflow) = member.get_mut("workflow") {
                        legacy |= discard_legacy_notify(workflow)?;
                    }
                }
            }
            if !legacy {
                return Err(original);
            }
            serde_json::from_value(record).map(|recipe| (recipe, true))
        })
}

fn row_u64(row: &rusqlite::Row<'_>, name: &str) -> rusqlite::Result<u64> {
    let value: i64 = row.get(name)?;
    u64::try_from(value).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            0,
            rusqlite::types::Type::Integer,
            Box::new(error),
        )
    })
}

/// Inspect retained state before initializing directories. Reading must not
/// apply writable `SQLite` pragmas or create journal sidecars.
pub(crate) fn probe_config(root: &Path) -> Result<Option<Config>> {
    let Some(path) = queue_database(root)? else {
        return Ok(None);
    };
    let db = open_database(
        &path,
        OpenFlags::SQLITE_OPEN_READ_ONLY,
        Duration::from_secs(30),
    )?;
    Ok(Some(validate_schema(&db)?))
}

pub(crate) fn queue_database_exists(root: &Path) -> Result<bool> {
    Ok(queue_database(root)?.is_some())
}

fn queue_database(root: &Path) -> Result<Option<PathBuf>> {
    if !crate::paths::private_directory_exists(root)? {
        return Ok(None);
    }
    let path = root.join("queue.sqlite3");
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    ensure!(
        metadata.is_file()
            && !metadata.file_type().is_symlink()
            && metadata.uid() == rustix::process::getuid().as_raw()
            && metadata.mode() & 0o777 == 0o600,
        "queue database must be a private user-owned regular file"
    );
    Ok(Some(path))
}

fn open_database(path: &Path, access: OpenFlags, timeout: Duration) -> Result<Connection> {
    let db = Connection::open_with_flags(
        path,
        access | OpenFlags::SQLITE_OPEN_NO_MUTEX | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    db.busy_timeout(timeout)?;
    Ok(db)
}

fn validate_schema(db: &Connection) -> Result<Config> {
    let version: u32 = db.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    let application: u32 = db.query_row("PRAGMA application_id", [], |row| row.get(0))?;
    ensure!(
        version == SCHEMA && application == APPLICATION,
        "unsupported or foreign Telete journal; existing runs require their original Telete version"
    );
    // Validate required table shapes before treating this as usable state.
    db.prepare("SELECT owner,created FROM holds LIMIT 0")?;
    db.prepare(
        "SELECT sequence,id,phase,cancel_requested,revision,created,updated,data FROM jobs LIMIT 0",
    )?;
    db.prepare("SELECT id,phase,sequence,updated FROM completions LIMIT 0")?;
    let config: String = db
        .query_row("SELECT value FROM control WHERE key='config'", [], |row| {
            row.get(0)
        })
        .optional()?
        .context("Telete journal is incomplete")?;
    let paused: String = db
        .query_row("SELECT value FROM control WHERE key='paused'", [], |row| {
            row.get(0)
        })
        .optional()?
        .context("Telete journal is incomplete")?;
    serde_json::from_str::<bool>(&paused)?;
    Ok(serde_json::from_str(&config)?)
}

impl Store {
    /// Publish a complete initial journal atomically, so readers observe either
    /// an absent queue or its repository binding and ready admission state.
    pub(crate) fn create(root: &Path, config: &Config) -> Result<Self> {
        private_directory(root)?;
        if root.join("queue.sqlite3").exists() {
            let store = Self::open(root)?;
            ensure!(
                store.config()? == *config,
                "queue belongs to a different repository or state directory"
            );
            return Ok(store);
        }
        let temporary = tempfile::Builder::new()
            .prefix(".queue-")
            .suffix(".sqlite3")
            .tempfile_in(root)?;
        let db = Connection::open(temporary.path())?;
        db.execute_batch("PRAGMA synchronous=FULL; PRAGMA secure_delete=ON; BEGIN IMMEDIATE;
            CREATE TABLE control(key TEXT PRIMARY KEY,value TEXT NOT NULL);
            CREATE TABLE holds(owner TEXT PRIMARY KEY,created INTEGER NOT NULL);
            CREATE TABLE jobs(sequence INTEGER PRIMARY KEY AUTOINCREMENT,id TEXT UNIQUE NOT NULL,
                phase TEXT NOT NULL,cancel_requested INTEGER NOT NULL DEFAULT 0,
                revision INTEGER NOT NULL DEFAULT 0,created INTEGER NOT NULL,updated INTEGER NOT NULL,data TEXT NOT NULL);
            CREATE TABLE completions(id TEXT PRIMARY KEY,phase TEXT NOT NULL,
                sequence INTEGER UNIQUE NOT NULL,updated INTEGER NOT NULL);")?;
        db.execute(
            "INSERT INTO control VALUES('config',?)",
            [serde_json::to_string(config)?],
        )?;
        db.execute("INSERT INTO control VALUES('paused','false')", [])?;
        db.execute_batch(&format!(
            "PRAGMA application_id={APPLICATION}; PRAGMA user_version={SCHEMA}; COMMIT;"
        ))?;
        drop(db);
        temporary.as_file().sync_all()?;
        match temporary.persist_noclobber(root.join("queue.sqlite3")) {
            Ok(file) => {
                file.sync_all()?;
                File::open(root)?.sync_all()?;
            }
            Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.error.into()),
        }
        let store = Self::open(root)?;
        ensure!(
            store.config()? == *config,
            "queue belongs to a different repository or state directory"
        );
        Ok(store)
    }

    pub(crate) fn open(root: &Path) -> Result<Self> {
        let db = Self::connect(
            root,
            OpenFlags::SQLITE_OPEN_READ_WRITE,
            Duration::from_secs(30),
        )?;
        db.execute_batch(
            "PRAGMA synchronous=FULL; PRAGMA foreign_keys=ON; PRAGMA secure_delete=ON;",
        )?;
        Ok(Self { db })
    }

    pub(crate) fn open_for_scheduler(root: &Path) -> Result<Self> {
        let db = Self::connect(root, OpenFlags::SQLITE_OPEN_READ_ONLY, Duration::ZERO)?;
        Ok(Self { db })
    }

    pub(crate) fn open_for_activity(root: &Path) -> Result<Option<Self>> {
        let Some(path) = queue_database(root)? else {
            return Ok(None);
        };
        let db = open_database(
            &path,
            OpenFlags::SQLITE_OPEN_READ_ONLY,
            Duration::from_millis(100),
        )?;
        Ok(Some(Self { db }))
    }

    pub(crate) fn validated_config(&self) -> Result<Config> {
        validate_schema(&self.db)
    }

    fn connect(root: &Path, access: OpenFlags, timeout: Duration) -> Result<Connection> {
        let path = queue_database(root)?.context("no Telete queue exists")?;
        let db = open_database(&path, access, timeout)?;
        validate_schema(&db)?;
        Ok(db)
    }

    pub(crate) fn transaction<T>(&self, operation: impl FnOnce() -> Result<T>) -> Result<T> {
        self.db.execute_batch("BEGIN IMMEDIATE")?;
        match operation() {
            Ok(value) => {
                self.db.execute_batch("COMMIT")?;
                Ok(value)
            }
            Err(error) => {
                let _ = self.db.execute_batch("ROLLBACK");
                Err(error)
            }
        }
    }

    pub(crate) fn snapshot<T>(&self, read: impl FnOnce() -> Result<T>) -> Result<T> {
        let transaction = self.db.unchecked_transaction()?;
        let result = read()?;
        transaction.commit()?;
        Ok(result)
    }

    pub(crate) fn data_version(&self) -> Result<i64> {
        Ok(self
            .db
            .query_row("PRAGMA data_version", [], |row| row.get(0))?)
    }

    pub(crate) fn get<T: serde::de::DeserializeOwned>(&self, key: &str) -> Result<Option<T>> {
        let value = self
            .db
            .query_row("SELECT value FROM control WHERE key=?", [key], |row| {
                row.get::<_, String>(0)
            })
            .optional()?;
        value
            .map(|text| serde_json::from_str(&text).map_err(Into::into))
            .transpose()
    }

    pub(crate) fn set<T: Serialize>(&self, key: &str, value: &T) -> Result<()> {
        self.db.execute(
            "INSERT INTO control VALUES (?,?) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            params![key, serde_json::to_string(value)?],
        )?;
        Ok(())
    }

    pub(crate) fn retry_recipe(&self, release: &JobId) -> Result<Option<ReleaseRetry>> {
        self.get(&format!("retry:{release}"))
    }

    pub(crate) fn activity_retry(&self, release: &JobId) -> Result<Option<ActivityRetry>> {
        let Some(text) = self
            .db
            .query_row(
                "SELECT value FROM control WHERE key=?",
                [format!("retry:{release}")],
                |row| row.get::<_, String>(0),
            )
            .optional()?
        else {
            return Ok(None);
        };
        let (recipe, legacy) = activity_retry(&text)
            .map_err(|_| anyhow::anyhow!("unsupported retained Telete retry data for {release}"))?;
        let unique: BTreeSet<_> = recipe.members.iter().map(|member| &member.id).collect();
        ensure!(
            unique.len() == recipe.members.len()
                && recipe.attempt.as_ref().is_none_or(|ids| {
                    ids.len() == unique.len()
                        && ids.iter().collect::<BTreeSet<_>>().len() == ids.len()
                }),
            "invalid retained Telete retry membership for {release}"
        );
        let index = recipe.leader_index(release)?;
        Ok(Some(ActivityRetry {
            members: recipe.members.into_iter().map(|member| member.id).collect(),
            attempt: recipe.attempt.map(|mut ids| ids.swap_remove(index)),
            legacy,
        }))
    }

    pub(crate) fn save_retry(&self, release: &JobId, retry: &ReleaseRetry) -> Result<()> {
        self.set(&format!("retry:{release}"), retry)
    }

    pub(crate) fn retry_available(&self, release: &JobId) -> Result<bool> {
        Ok(self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM control WHERE key=?)",
            [format!("retry:{release}")],
            |row| row.get(0),
        )?)
    }

    pub(crate) fn release_retry(&self, release: &JobId) -> Result<Option<JobId>> {
        let Some(recipe) = self.retry_recipe(release)? else {
            return Ok(None);
        };
        let index = recipe.leader_index(release)?;
        Ok(recipe.attempt.and_then(|ids| ids.get(index).cloned()))
    }

    pub(crate) fn has_stale_retries(&self) -> Result<bool> {
        Ok(self.db.prepare(STALE_RETRIES)?.exists([])?)
    }

    /// Keep a recipe while an original receipt can address it, or while the
    /// retry itself may still need its source pins before composition.
    pub(crate) fn prune_retries(
        &self,
        mut unpin: impl FnMut(&JobId, &ReleaseRetry) -> Result<()>,
    ) -> Result<()> {
        let mut query = self.db.prepare(STALE_RETRIES)?;
        let stale = query
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for id in stale {
            let release = JobId::new(id)?;
            self.transaction(|| {
                if !self
                    .db
                    .prepare(&format!("{STALE_RETRIES} AND retry.key=?"))?
                    .exists([format!("retry:{release}")])?
                {
                    return Ok(());
                }
                if let Some(recipe) = self.retry_recipe(&release)? {
                    unpin(&release, &recipe)?;
                    self.db.execute(
                        "DELETE FROM control WHERE key=?",
                        [format!("retry:{release}")],
                    )?;
                }
                Ok(())
            })?;
        }
        Ok(())
    }

    pub(crate) fn config(&self) -> Result<Config> {
        self.get("config")?.context("Telete journal is incomplete")
    }
    pub(crate) fn paused(&self) -> Result<bool> {
        Ok(self.get::<bool>("paused")?.unwrap_or(true))
    }

    fn decode_job(
        row: &rusqlite::Row<'_>,
        parse: impl FnOnce(&str) -> serde_json::Result<Job>,
    ) -> rusqlite::Result<Job> {
        let text: String = row.get("data")?;
        let mut job: Job = parse(&text).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                0,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })?;
        job.sequence = row_u64(row, "sequence")?;
        job.revision = row_u64(row, "revision")?;
        job.cancel_requested = row.get("cancel_requested")?;
        job.created = row_u64(row, "created")?;
        job.updated = row_u64(row, "updated")?;
        let identity: String = row.get("id")?;
        let phase: String = row.get("phase")?;
        if identity != job.id.0 || phase != job.phase.name() {
            return Err(rusqlite::Error::InvalidQuery);
        }
        Ok(job)
    }

    fn decode(row: &rusqlite::Row<'_>) -> rusqlite::Result<Job> {
        Self::decode_job(row, |text| serde_json::from_str(text))
    }

    pub(crate) fn job(&self, id: &str) -> Result<Job> {
        self.db
            .query_row("SELECT * FROM jobs WHERE id=?", [id], Self::decode)
            .optional()?
            .context("unknown Telete job")
    }

    pub(crate) fn insert(&self, job: &Job) -> Result<Job> {
        self.db.execute(
            "INSERT INTO jobs(id,phase,created,updated,data) VALUES(?,?,?,?,?)",
            params![
                job.id.0,
                job.phase.name(),
                i64::try_from(job.created)?,
                i64::try_from(job.updated)?,
                serde_json::to_string(job)?
            ],
        )?;
        self.job(&job.id.0)
    }

    pub(crate) fn save(&self, job: &mut Job) -> Result<()> {
        job.updated = now();
        let changed = self.db.execute("UPDATE jobs SET phase=?,updated=?,data=?,revision=revision+1 WHERE id=? AND revision=?",
            params![job.phase.name(),i64::try_from(job.updated)?,serde_json::to_string(job)?,job.id.0,i64::try_from(job.revision)?])?;
        ensure!(
            changed == 1,
            "Telete job changed concurrently; reload before continuing"
        );
        job.revision += 1;
        job.cancel_requested = self.job(&job.id.0)?.cancel_requested;
        Ok(())
    }

    pub(crate) fn jobs(&self) -> Result<Vec<Job>> {
        Ok(self
            .db
            .prepare("SELECT * FROM jobs ORDER BY sequence")?
            .query_map([], Self::decode)?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub(crate) fn activity_jobs(&self) -> Result<(Vec<Job>, bool)> {
        let mut statement = self.db.prepare("SELECT * FROM jobs ORDER BY sequence")?;
        let mut legacy = false;
        let rows = statement.query_map([], |row| {
            Self::decode_job(row, |text| {
                let (job, old) = activity_job(text)?;
                legacy |= old;
                Ok(job)
            })
        })?;
        let jobs = rows
            .collect::<rusqlite::Result<_>>()
            .map_err(|error| match error {
                rusqlite::Error::FromSqlConversionFailure(_, _, _)
                | rusqlite::Error::InvalidQuery => {
                    anyhow::anyhow!("unsupported or mismatched retained Telete job data")
                }
                error => error.into(),
            })?;
        Ok((jobs, legacy))
    }

    pub(crate) fn has_wake_jobs(&self) -> Result<bool> {
        Ok(self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM jobs WHERE phase NOT IN ('succeeded','failed','cancelled')
             AND json_type(data,'$.workflow.wake')='object')",
            [],
            |row| row.get(0),
        )?)
    }

    pub(crate) fn has_unfinished_jobs(&self) -> Result<bool> {
        Ok(self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM jobs WHERE phase NOT IN ('succeeded','failed','cancelled'))",
            [],
            |row| row.get(0),
        )?)
    }

    pub(crate) fn active(&self) -> Result<Option<Job>> {
        Ok(Self::active_job(&self.jobs()?)?.cloned())
    }

    pub(crate) fn active_job(jobs: &[Job]) -> Result<Option<&Job>> {
        let mut active = jobs.iter().filter(|job| {
            !job.phase.terminal()
                && !matches!(
                    job.phase,
                    Phase::Queued
                        | Phase::AwaitingRepair
                        | Phase::WaitingRelease
                        | Phase::WaitingMerge
                )
        });
        let first = active.next();
        ensure!(
            active.next().is_none(),
            "multiple active Telete jobs; admission is stopped"
        );
        Ok(first)
    }

    pub(crate) fn cancel(&self, id: &str) -> Result<()> {
        let job = self.job(id)?;
        if job.phase.terminal() {
            return Ok(());
        }
        self.db
            .execute("UPDATE jobs SET cancel_requested=1 WHERE id=?", [id])?;
        Ok(())
    }

    fn decode_completion(row: &rusqlite::Row<'_>) -> rusqlite::Result<serde_json::Value> {
        let id: String = row.get("id")?;
        let phase: String = row.get("phase")?;
        Ok(serde_json::json!({
            "id": id, "phase": phase, "outcome": phase,
            "sequence": row_u64(row, "sequence")?, "updated": row_u64(row, "updated")?,
        }))
    }

    pub(crate) fn completion(&self, id: &str) -> Result<Option<serde_json::Value>> {
        let mut value = self
            .db
            .query_row(
                "SELECT * FROM completions WHERE id=?",
                [id],
                Self::decode_completion,
            )
            .optional()?;
        if let Some(value) = &mut value {
            self.completion_source(value)?;
        }
        Ok(value)
    }

    pub(crate) fn completion_list(&self) -> Result<Vec<serde_json::Value>> {
        let mut values = self
            .db
            .prepare("SELECT * FROM completions ORDER BY sequence DESC")?
            .query_map([], Self::decode_completion)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for value in &mut values {
            self.completion_source(value)?;
        }
        Ok(values)
    }

    pub(crate) fn activity_completions(&self) -> Result<Vec<ActivityCompletion>> {
        let mut statement = self
            .db
            .prepare("SELECT id,phase,sequence,updated FROM completions ORDER BY sequence DESC")?;
        let mut rows = statement.query([])?;
        let mut completions = Vec::new();
        while let Some(row) = rows.next()? {
            let id = JobId::new(row.get::<_, String>("id")?)?;
            let phase: Phase =
                serde::Deserialize::deserialize(serde_json::Value::String(row.get("phase")?))
                    .map_err(|_| {
                        anyhow::anyhow!("unsupported retained Telete completion phase for {id}")
                    })?;
            ensure!(phase.terminal(), "nonterminal Telete completion for {id}");
            let source: ActivitySource = self
                .get(&format!("result:{id}"))
                .map_err(|_| {
                    anyhow::anyhow!("unsupported retained Telete completion data for {id}")
                })?
                .unwrap_or_default();
            if let Some(reference) = &source.result_ref {
                ensure!(
                    *reference == crate::git::result_ref(&id.0)?,
                    "mismatched retained Telete result reference for {id}"
                );
            }
            completions.push(ActivityCompletion {
                id,
                phase,
                sequence: row_u64(row, "sequence")?,
                updated: row_u64(row, "updated")?,
                source,
            });
        }
        Ok(completions)
    }

    fn completion_source(&self, value: &mut serde_json::Value) -> Result<()> {
        let id = value["id"].as_str().context("completion has no identity")?;
        if let Some(source) = self.get::<serde_json::Value>(&format!("result:{id}"))? {
            for (key, field) in source
                .as_object()
                .context("completion source is not an object")?
            {
                value[key] = field.clone();
            }
        }
        Ok(())
    }

    pub(crate) fn release_report(&self, id: &JobId) -> Result<Option<ReleaseReport>> {
        self.get(&format!("release-report:{id}"))
    }

    pub(crate) fn save_release_report(&self, report: &ReleaseReport) -> Result<()> {
        self.set(&format!("release-report:{}", report.id), report)
    }

    /// Replace settled run details with a bounded completion signal. The caller
    /// first removes its checkout, logs, and any remaining run-owned files.
    pub(crate) fn retire(&self, job: &Job) -> Result<()> {
        ensure!(
            job.phase.terminal() && !job.unresolved && job.operation.is_none(),
            "only settled terminal runs may be retired"
        );
        self.transaction(|| {
            let current = self.job(&job.id.0)?;
            ensure!(current.revision == job.revision && current.phase == job.phase,
                "Telete job changed concurrently; reload before continuing");
            self.db.execute("INSERT INTO completions(id,phase,sequence,updated) VALUES(?,?,?,?)",
                params![job.id.0, job.phase.name(), i64::try_from(job.sequence)?, i64::try_from(job.updated)?])?;
            if job.resulting_commit.is_some() || job.release_id.is_some() || job.release_commit.is_some() {
                let mut source = serde_json::json!({"commit": job.commit});
                if let Some(commit) = &job.resulting_commit {
                    source["resulting_commit"] = serde_json::json!(commit);
                    source["result_ref"] = serde_json::json!(crate::git::result_ref(&job.id.0)?);
                    source["analyzed_commit"] = serde_json::json!(job.analyzed_commit);
                    source["repaired_commit"] = serde_json::json!(job.repaired_commit);
                }
                if let Some(id) = &job.release_id {
                    source["release_id"] = serde_json::json!(id);
                }
                if let Some(id) = &job.retry_of {
                    source["retry_of"] = serde_json::json!(id);
                }
                if let Some(commit) = &job.release_commit {
                    source["release_commit"] = serde_json::json!(commit);
                }
                if let Some(commit) = &job.merged_commit {
                    source["merged_commit"] = serde_json::json!(commit);
                }
                if !job.merge_cleanup.is_empty() {
                    source["merge_cleanup"] = serde_json::json!(job.merge_cleanup);
                }
                self.set(&format!("result:{}", job.id), &source)?;
            }
            self.db.execute("DELETE FROM jobs WHERE id=? AND revision=?", params![job.id.0,i64::try_from(job.revision)?])?;
            self.db.execute("DELETE FROM completions WHERE id IN (SELECT id FROM completions ORDER BY sequence DESC LIMIT -1 OFFSET ?)", [i64::try_from(COMPLETION_LIMIT)?])?;
            self.db.execute("DELETE FROM control WHERE key LIKE 'result:%' AND substr(key,8) NOT IN (SELECT id FROM completions)", [])?;
            self.db.execute(
                "DELETE FROM control AS report WHERE report.key LIKE 'release-report:%'
                 AND NOT EXISTS (SELECT 1 FROM jobs WHERE json_extract(data,'$.release_id')=substr(report.key,16))
                 AND NOT EXISTS (SELECT 1 FROM control AS result WHERE result.key LIKE 'result:%'
                                 AND json_extract(result.value,'$.release_id')=substr(report.key,16))",
                [],
            )?;
            Ok(())
        })
    }

    pub(crate) fn holds(&self) -> Result<Vec<String>> {
        Ok(self
            .db
            .prepare("SELECT owner FROM holds ORDER BY owner")?
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub(crate) fn hold(&self, owner: &str) -> Result<()> {
        self.db.execute(
            "INSERT OR IGNORE INTO holds VALUES(?,?)",
            params![owner, i64::try_from(now())?],
        )?;
        Ok(())
    }
    pub(crate) fn release(&self, owner: &str) -> Result<()> {
        self.db
            .execute("DELETE FROM holds WHERE owner=?", [owner])?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture_config(root: &Path) -> Config {
        Config {
            state_root: root.to_path_buf(),
            repository: root.join("repository"),
            common_git_dir: root.join("repository/.git"),
        }
    }

    #[test]
    fn config_requires_explicit_state_binding_and_rejects_unknown_fields() -> Result<()> {
        let value = serde_json::json!({
            "state_root": "/state", "repository": "/repository",
            "common_git_dir": "/repository/.git",
        });
        let config: Config = serde_json::from_value(value.clone())?;
        assert_eq!(config.state_root, PathBuf::from("/state"));
        let mut missing = value.clone();
        missing
            .as_object_mut()
            .context("configuration object")?
            .remove("state_root");
        assert!(serde_json::from_value::<Config>(missing).is_err());
        let mut unknown = value;
        unknown["unknown"] = serde_json::json!(true);
        assert!(serde_json::from_value::<Config>(unknown).is_err());
        Ok(())
    }

    #[test]
    fn created_store_is_private_ready_and_rejects_foreign_state() -> Result<()> {
        let temporary = crate::test_support::tempdir()?;
        let root = temporary.path().join("state");
        let config = fixture_config(&root);
        let store = Store::create(&root, &config)?;
        assert!(!store.paused()?);
        assert_eq!(probe_config(&root)?, Some(config));
        assert!(store.active()?.is_none());
        store.hold("fixture")?;
        store.hold("fixture")?;
        assert_eq!(store.holds()?, vec!["fixture"]);
        store.release("different-owner")?;
        assert_eq!(store.holds()?, vec!["fixture"]);
        assert_eq!(
            fs::metadata(root.join("queue.sqlite3"))?
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        drop(store);
        let foreign = Connection::open(root.join("queue.sqlite3"))?;
        foreign.execute_batch("PRAGMA application_id=0")?;
        drop(foreign);
        assert!(Store::open(&root).is_err());
        Ok(())
    }

    fn fixture_job(index: usize) -> Result<Job> {
        Ok(Job {
            id: JobId::new(format!("job-{index}"))?,
            sequence: 0,
            shared_order: None,
            revision: 0,
            phase: Phase::Succeeded,
            cancel_requested: false,
            created: now(),
            updated: now(),
            commit: CommitId::new("a".repeat(40))?,
            resulting_commit: None,
            analyzed_commit: None,
            repaired_commit: None,
            repair_handoff: None,
            release_id: None,
            retry_of: None,
            recheck: None,
            batch: None,
            release_commit: None,
            integration_base: None,
            merged_commit: None,
            merge_requested: false,
            merge_cleanup: Vec::new(),
            development_worktree: None,
            submission_worktree: None,
            workflow: serde_json::from_value(serde_json::json!({
                "check": {"program": "/bin/true"},
                "parameters": {"debug": "private-run-diagnostic-sentinel"},
            }))?,
            change_base: None,
            stage_attempts: Vec::new(),
            runs: Vec::new(),
            operation: None,
            outcome: Some(Phase::Succeeded),
            outcome_message: None,
            stopped_phase: None,
            unresolved: false,
            last_error: None,
            cleanup: Cleanup::default(),
        })
    }

    #[test]
    fn existing_binding_preserves_pause_and_rejects_different_repository() -> Result<()> {
        let temporary = crate::test_support::tempdir()?;
        let root = temporary.path().join("state");
        let config = fixture_config(&root);
        let store = Store::create(&root, &config)?;
        store.set("paused", &true)?;
        drop(store);
        assert!(Store::create(&root, &config)?.paused()?);
        let mut different = config.clone();
        different.repository = root.join("another-repository");
        assert!(Store::create(&root, &different).is_err());
        assert_eq!(probe_config(&root)?, Some(config));
        assert!(Store::open(&root)?.paused()?);
        Ok(())
    }

    #[test]
    fn release_source_preserves_individual_stage_identities() -> Result<()> {
        let mut job = fixture_job(0)?;
        let individual = CommitId::new("b".repeat(40))?;
        let release = CommitId::new("c".repeat(40))?;
        let base = CommitId::new("d".repeat(40))?;
        job.resulting_commit = Some(individual.clone());
        job.release_id = Some(job.id.clone());
        job.release_commit = Some(release.clone());
        job.batch = Some(ReleaseBatch {
            members: vec![job.id.clone()],
            base: base.clone(),
            commit: Some(release.clone()),
            composition_head: None,
            merge_conflict: None,
        });
        assert_eq!(job.effective_commit(), &individual);
        assert_eq!(job.execution_commit(), &release);
        assert_eq!(job.stage_commit("check"), &individual);
        assert_eq!(job.stage_commit("compose"), &base);
        assert_eq!(job.stage_commit("prepare"), &release);
        assert_eq!(job.stage_commit("deploy"), &release);
        job.phase = Phase::Composing;
        assert_eq!(job.execution_commit(), &base);
        job.phase = Phase::Blocked;
        job.stopped_phase = Some(Phase::Composing);
        assert_eq!(job.execution_commit(), &base);
        job.phase = Phase::Succeeded;
        job.stopped_phase = None;
        let output = job.output()?;
        let stages = output["stages"].as_array().context("stages")?;
        assert!(stages.iter().any(|stage| stage["stage"] == "compose"));
        job.batch = None;
        let output = job.output()?;
        assert!(
            !output["stages"]
                .as_array()
                .context("stages")?
                .iter()
                .any(|stage| stage["stage"] == "compose")
        );
        Ok(())
    }

    #[test]
    fn skipped_analysis_preserves_its_source_after_a_check_repair() -> Result<()> {
        let mut job = fixture_job(0)?;
        job.workflow = serde_json::from_value(serde_json::json!({
            "analyze": {"program":"/bin/true", "inputs":["docs/"]},
            "check": {"program":"/bin/true"},
        }))?;
        job.stage_attempts.push(StageAttempt {
            stage: "analyze".into(),
            base: None,
            commit: job.commit.clone(),
            selected: Vec::new(),
            first_run: 0,
            settled: 0,
            outcome: Some(StageOutcome::Skipped),
        });
        job.resulting_commit = Some(CommitId::new("b".repeat(40))?);
        let analyze = job.stage_output("analyze", true, Phase::Analyzing);
        assert_eq!(analyze["status"], "skipped");
        assert_eq!(analyze["commit"], job.commit.0);
        Ok(())
    }

    #[test]
    fn waiting_releases_release_the_slot_and_composition_claims_it() -> Result<()> {
        let temporary = crate::test_support::tempdir()?;
        let root = temporary.path().join("state");
        let store = Store::create(&root, &fixture_config(&root))?;
        let mut waiting = fixture_job(0)?;
        waiting.phase = Phase::WaitingRelease;
        let mut waiting = store.insert(&waiting)?;
        let mut composing = fixture_job(1)?;
        composing.phase = Phase::Composing;
        let composing = store.insert(&composing)?;
        assert_eq!(store.active()?.context("active composer")?.id, composing.id);
        waiting.phase = Phase::Composing;
        store.save(&mut waiting)?;
        assert!(store.active().is_err());
        Ok(())
    }

    #[test]
    fn retired_batch_members_retain_source_and_shared_release_without_diagnostics() -> Result<()> {
        let temporary = crate::test_support::tempdir()?;
        let root = temporary.path().join("state");
        let store = Store::create(&root, &fixture_config(&root))?;
        let mut job = fixture_job(0)?;
        let release_id = JobId::new("job-leader")?;
        let release = CommitId::new("b".repeat(40))?;
        job.release_id = Some(release_id.clone());
        job.release_commit = Some(release.clone());
        let job = store.insert(&job)?;
        store.retire(&job)?;
        let completion = store.completion(&job.id.0)?.context("completion")?;
        assert_eq!(completion["commit"], serde_json::to_value(&job.commit)?);
        assert_eq!(completion["release_id"], serde_json::to_value(release_id)?);
        assert_eq!(completion["release_commit"], serde_json::to_value(release)?);
        assert!(completion.get("workflow").is_none());
        assert!(completion.get("runs").is_none());
        assert!(completion.get("batch").is_none());
        Ok(())
    }

    #[test]
    fn activity_reads_pre_wake_schema_three_records_without_updating_them() -> Result<()> {
        let temporary = crate::test_support::tempdir()?;
        let root = temporary.path().join("state");
        let config = fixture_config(&root);
        let store = Store::create(&root, &config)?;
        let job = store.insert(&fixture_job(0)?)?;
        let mut data = serde_json::to_value(&job)?;
        data["notification"] = serde_json::json!({
            "id": "notice", "kind": "release_failed", "job": job.id,
            "stage": "check", "reason": "private notification evidence", "commit": job.commit,
        });
        data["workflow"]["notify"] = serde_json::json!({"program": "/bin/true"});
        let legacy_job = serde_json::to_string(&data)?;
        let retry_id = JobId::new("attempt-leader")?;
        let retry_key = format!("retry:{}", job.id);
        let legacy_recipe = serde_json::json!({
            "base": job.commit,
            "members": [{
                "id": job.id, "commit": job.commit, "workflow": data["workflow"],
            }],
            "attempt": [retry_id],
        });
        store.db.execute(
            "UPDATE jobs SET data=? WHERE id=?",
            params![legacy_job, job.id.0],
        )?;
        store.set(&retry_key, &legacy_recipe)?;

        let observer = Store::open_for_activity(&root)?.context("activity journal")?;
        observer.snapshot(|| {
            assert_eq!(observer.validated_config()?, config);
            let (jobs, legacy) = observer.activity_jobs()?;
            assert!(legacy);
            assert_eq!(jobs.len(), 1);
            assert_eq!(jobs[0].id, job.id);
            assert!(jobs[0].workflow.wake.is_none());
            let retry = observer
                .activity_retry(&job.id)?
                .context("activity retry")?;
            assert_eq!(retry.members, vec![job.id.clone()]);
            assert_eq!(retry.attempt, Some(retry_id));
            assert!(retry.legacy);
            Ok(())
        })?;
        assert!(observer.set("paused", &true).is_err());
        assert!(store.job(&job.id.0).is_err());
        assert!(store.retry_recipe(&job.id).is_err());
        assert_eq!(
            store.get::<serde_json::Value>(&retry_key)?,
            Some(legacy_recipe)
        );
        let persisted: String = store
            .db
            .query_row("SELECT data FROM jobs", [], |row| row.get(0))?;
        assert_eq!(persisted, legacy_job);

        data["workflow"]["unsupported_setting"] = serde_json::json!(true);
        store
            .db
            .execute("UPDATE jobs SET data=?", [serde_json::to_string(&data)?])?;
        assert!(observer.activity_jobs().is_err());
        Ok(())
    }

    #[test]
    fn retired_runs_keep_only_the_latest_128_completion_signals() -> Result<()> {
        let temporary = crate::test_support::tempdir()?;
        let root = temporary.path().join("state");
        let store = Store::create(&root, &fixture_config(&root))?;
        for index in 0..130 {
            let job = store.insert(&fixture_job(index)?)?;
            store.retire(&job)?;
            assert!(store.job(&job.id.0).is_err());
        }
        let completions = store.completion_list()?;
        assert_eq!(completions.len(), 128);
        assert_eq!(completions[0]["id"], "job-129");
        assert_eq!(completions[127]["id"], "job-2");
        assert!(store.completion("job-1")?.is_none());
        let completion = store.completion("job-129")?.context("completion")?;
        assert_eq!(completion["phase"], "succeeded");
        assert!(completion.get("workflow").is_none());
        assert!(completion.get("commit").is_none());
        assert!(store.jobs()?.is_empty());
        let receipts = store.activity_completions()?;
        assert_eq!(receipts.len(), COMPLETION_LIMIT);
        assert_eq!(receipts[0].id.0, "job-129");
        assert_eq!(receipts[0].phase, Phase::Succeeded);
        assert!(receipts[0].source.commit.is_none());
        drop(store);
        let bytes = fs::read(root.join("queue.sqlite3"))?;
        assert!(
            !bytes
                .windows(b"private-run-diagnostic-sentinel".len())
                .any(|window| window == b"private-run-diagnostic-sentinel")
        );
        Ok(())
    }

    #[test]
    fn retirement_rejects_uncertain_and_stale_runs() -> Result<()> {
        let temporary = crate::test_support::tempdir()?;
        let root = temporary.path().join("state");
        let store = Store::create(&root, &fixture_config(&root))?;
        let mut job = store.insert(&fixture_job(0)?)?;
        job.unresolved = true;
        store.save(&mut job)?;
        assert!(store.retire(&job).is_err());
        assert!(store.completion(&job.id.0)?.is_none());
        job.unresolved = false;
        store.save(&mut job)?;
        let stale = job.clone();
        job.last_error = Some("a newer terminal update".into());
        store.save(&mut job)?;
        assert!(store.retire(&stale).is_err());
        assert!(store.completion(&job.id.0)?.is_none());
        store.retire(&job)?;
        assert!(store.completion(&job.id.0)?.is_some());
        Ok(())
    }

    #[test]
    fn probes_do_not_create_state_and_reject_legacy_or_incomplete_journals() -> Result<()> {
        let temporary = crate::test_support::tempdir()?;
        let root = temporary.path().join("state");
        assert!(probe_config(&root)?.is_none());
        assert!(!root.exists());
        let store = Store::create(&root, &fixture_config(&root))?;
        store.db.execute_batch("PRAGMA user_version=2")?;
        assert!(probe_config(&root).is_err());
        assert!(Store::open(&root).is_err());
        store
            .db
            .execute_batch("PRAGMA user_version=3; DELETE FROM control WHERE key='config'")?;
        assert!(probe_config(&root).is_err());
        assert!(Store::create(&root, &fixture_config(&root)).is_err());
        Ok(())
    }

    #[test]
    fn atomic_state_does_not_follow_symbolic_files() -> Result<()> {
        let temporary = crate::test_support::tempdir()?;
        let root = temporary.path().join("state");
        private_directory(&root)?;
        let outside = temporary.path().join("outside");
        fs::write(&outside, "original")?;
        std::os::unix::fs::symlink(&outside, root.join("result.json"))?;
        assert!(atomic_bytes(&root.join("result.json"), b"changed").is_err());
        assert_eq!(fs::read_to_string(outside)?, "original");
        Ok(())
    }
}

//! Read and project retained activity without opening a writable queue.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;

use anyhow::{Result, ensure};
use serde::Serialize;

use crate::manager::{self, ActionKind, ActivityAction, ActivityReasons, WaitReason};
use crate::model::{CommitId, JobId};
use crate::paths::{self, Paths};
use crate::repository_queue::ActivityQueue;
use crate::shared_queue::Holder;
use crate::store::{
    ActivityCompletion, ActivitySource, COMPLETION_LIMIT, Job, Phase, ReleaseReport, Store,
};
use crate::workflow::QueueMode;

#[derive(Default, Serialize)]
pub(crate) struct QueueSnapshot {
    #[serde(skip_serializing_if = "Option::is_none")]
    queue_mode: Option<QueueMode>,
    paused: bool,
    maintenance_owners: Vec<String>,
    legacy_jobs: bool,
    attention: Vec<ActivityAction>,
    running: Vec<JobSummary>,
    waiting: Vec<JobSummary>,
    recent_outcomes: Vec<JobSummary>,
    releases: Vec<ReleaseSummary>,
}

#[derive(Serialize)]
struct JobSummary {
    id: JobId,
    sequence: u64,
    updated: u64,
    phase: Phase,
    #[serde(skip_serializing_if = "Option::is_none")]
    stage: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    operation: Option<OperationSummary>,
    #[serde(flatten)]
    source: ActivitySource,
    #[serde(skip_serializing_if = "Option::is_none")]
    diagnostic_path: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<WaitReason>,
    #[serde(skip_serializing_if = "Option::is_none")]
    action: Option<ActivityAction>,
}

#[derive(Serialize)]
struct OperationSummary {
    id: String,
    commit: CommitId,
    started: u64,
}

#[derive(Serialize)]
struct ReleaseSummary {
    id: JobId,
    #[serde(skip_serializing_if = "Option::is_none")]
    phase: Option<Phase>,
    members: Vec<ReleaseMember>,
    membership_partial: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    candidate_commit: Option<CommitId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    failure: Option<ReleaseFailure>,
    #[serde(skip_serializing_if = "Option::is_none")]
    retry_of: Option<JobId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    retry_id: Option<JobId>,
    legacy_retry: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<WaitReason>,
    #[serde(skip_serializing_if = "Option::is_none")]
    action: Option<ActivityAction>,
}

#[derive(Serialize)]
struct ReleaseMember {
    id: JobId,
    #[serde(skip_serializing_if = "Option::is_none")]
    phase: Option<Phase>,
}

#[derive(Serialize)]
struct ReleaseFailure {
    job: JobId,
    stage: String,
}

pub(crate) fn read(queue: &mut ActivityQueue, holder: Option<&Holder>) -> Result<QueueSnapshot> {
    let Some(store) = Store::open_for_activity(&queue.state_root)? else {
        queue.verify(None)?;
        return Ok(QueueSnapshot {
            queue_mode: queue.selected_mode,
            ..QueueSnapshot::default()
        });
    };
    store.snapshot(|| {
        let config = store.validated_config()?;
        queue.verify(Some(&config))?;
        snapshot(
            &Paths::discovery(queue.state_root.clone()),
            &store,
            queue.selected_mode,
            holder,
        )
    })
}

fn snapshot(
    paths: &Paths,
    store: &Store,
    selected_mode: Option<QueueMode>,
    holder: Option<&Holder>,
) -> Result<QueueSnapshot> {
    let mode = manager::queue_mode(store)?;
    let paused = store.paused()?;
    let maintenance_owners = store.holds()?;
    let (jobs, legacy_jobs) = store.activity_jobs()?;
    let completions = store.activity_completions()?;
    let reasons = ActivityReasons::new(paths, &jobs, mode, paused, &maintenance_owners, holder)?;
    let mut report = QueueSnapshot {
        queue_mode: if jobs.iter().any(|job| !job.phase.terminal()) {
            Some(mode)
        } else {
            store.get("queue_mode")?.or(selected_mode)
        },
        paused,
        maintenance_owners: maintenance_owners.clone(),
        legacy_jobs,
        ..QueueSnapshot::default()
    };
    let retained: BTreeMap<_, _> = completions
        .iter()
        .map(|receipt| (&receipt.id, Retained::Receipt(receipt)))
        .chain(jobs.iter().map(|job| (&job.id, Retained::Live(job))))
        .collect();

    let active_id = reasons.active_job().map(|job| &job.id);
    for job in &jobs {
        if job.phase.terminal() {
            report.add_attention(individual_failure(job).as_ref());
            continue;
        }
        let activity = reasons.job(job)?;
        report.add_attention(activity.action.as_ref());
        let mut summary = JobSummary::live(paths, job)?;
        summary.reason = activity.reason;
        summary.action = activity.action;
        if active_id == Some(&job.id) && summary.reason.is_none() {
            report.running.push(summary);
        } else {
            report.waiting.push(summary);
        }
    }
    let mut outcomes: Vec<_> = retained
        .values()
        .copied()
        .filter(|entry| entry.phase().terminal())
        .collect();
    outcomes.sort_unstable_by_key(|entry| std::cmp::Reverse(entry.sequence()));
    for entry in outcomes.into_iter().take(COMPLETION_LIMIT) {
        report.recent_outcomes.push(match entry {
            Retained::Live(job) => JobSummary::live(paths, job)?,
            Retained::Receipt(receipt) => JobSummary::receipt(receipt),
        });
    }

    let mut groups = BTreeMap::<_, Vec<_>>::new();
    for entry in retained.values().copied() {
        if let Some(id) = entry.release_id() {
            groups.entry(id).or_default().push(entry);
        }
    }
    for (id, mut group) in groups {
        group.sort_unstable_by_key(|entry| entry.sequence());
        let release = release_summary(id, &group, store, &retained, &jobs, &reasons)?;
        report.add_attention(release.action.as_ref());
        report.releases.push(release);
    }
    Ok(report)
}

impl QueueSnapshot {
    fn add_attention(&mut self, action: Option<&ActivityAction>) {
        if let Some(action) = action
            && action.kind != ActionKind::ObserveRetry
            && !self.attention.contains(action)
        {
            self.attention.push(action.clone());
        }
    }
}

fn individual_failure(job: &Job) -> Option<ActivityAction> {
    (job.phase == Phase::Failed && job.release_id.is_none())
        .then(|| ActivityAction::new(ActionKind::InspectFailure, &job.id))
}

impl JobSummary {
    fn live(paths: &Paths, job: &Job) -> Result<Self> {
        let phase = if job.phase.terminal()
            || matches!(job.phase, Phase::Blocked | Phase::AwaitingRepair)
        {
            job.stopped_phase.unwrap_or(job.phase)
        } else {
            job.phase
        };
        let stage = if phase == Phase::WaitingMerge {
            "merge"
        } else {
            phase.stage()
        };
        let operation = command_evidence(paths, job, phase)?;
        let diagnostic_path = diagnostic_path(paths, job, stage, operation.as_ref());
        Ok(Self {
            id: job.id.clone(),
            sequence: job.sequence,
            updated: job.updated,
            phase: job.phase,
            stage: Some(stage),
            operation,
            source: ActivitySource::for_job(job)?,
            diagnostic_path,
            reason: None,
            action: None,
        })
    }

    fn receipt(receipt: &ActivityCompletion) -> Self {
        Self {
            id: receipt.id.clone(),
            sequence: receipt.sequence,
            updated: receipt.updated,
            phase: receipt.phase,
            stage: None,
            operation: None,
            source: receipt.source.clone(),
            diagnostic_path: None,
            reason: None,
            action: None,
        }
    }
}

fn command_evidence(paths: &Paths, job: &Job, phase: Phase) -> Result<Option<OperationSummary>> {
    let stage = phase.stage();
    if let Some(operation) = &job.operation {
        let expected = job.next_stage_operation(stage);
        ensure!(
            operation.phase == phase
                && operation.name == expected
                && operation.commit == *job.execution_commit()
                && operation.result == paths.job(&job.id.0).join(format!("{expected}.json")),
            "mismatched retained Telete operation for {}",
            job.id
        );
        return Ok(Some(OperationSummary {
            id: operation.name.clone(),
            commit: operation.commit.clone(),
            started: operation.started,
        }));
    }
    // An in-progress phase with no intent has not admitted its next command.
    if !job.phase.terminal() && job.phase != Phase::AwaitingRepair {
        return Ok(None);
    }
    let Some((index, run)) = job
        .runs
        .iter()
        .enumerate()
        .rev()
        .take_while(|(_, run)| run.stage == stage)
        .find(|(_, run)| job.phase != Phase::AwaitingRepair || !run.result.success())
    else {
        return Ok(None);
    };
    ensure!(
        run.operation == format!("workflow-{stage}-{index}"),
        "mismatched retained Telete stage run for {}",
        job.id
    );
    Ok(Some(OperationSummary {
        id: run.operation.clone(),
        commit: run.commit.clone(),
        started: run.stamp,
    }))
}

fn diagnostic_path(
    paths: &Paths,
    job: &Job,
    stage: &str,
    operation: Option<&OperationSummary>,
) -> Option<PathBuf> {
    if operation.is_none() && job.phase != Phase::Failed {
        return None;
    }
    let directory = paths.job(&job.id.0);
    if !paths::private_directory_exists(&directory).unwrap_or(false) {
        return None;
    }
    // A terminal result can write its log before a source finalization error
    // stops the job with no appended StageRun.
    let finalization_log = (job.phase == Phase::Failed && job.operation.is_none())
        .then(|| job.next_stage_operation(stage));
    finalization_log
        .as_deref()
        .into_iter()
        .chain(operation.map(|operation| operation.id.as_str()))
        .map(|id| directory.join(format!("{id}.log")))
        .find(|path| {
            fs::symlink_metadata(path).is_ok_and(|metadata| {
                metadata.is_file()
                    && metadata.uid() == rustix::process::getuid().as_raw()
                    && metadata.mode() & 0o777 == 0o600
            })
        })
}

#[derive(Clone, Copy)]
enum Retained<'a> {
    Live(&'a Job),
    Receipt(&'a ActivityCompletion),
}

impl<'a> Retained<'a> {
    fn id(self) -> &'a JobId {
        match self {
            Self::Live(job) => &job.id,
            Self::Receipt(receipt) => &receipt.id,
        }
    }

    fn phase(self) -> Phase {
        match self {
            Self::Live(job) => job.phase,
            Self::Receipt(receipt) => receipt.phase,
        }
    }

    fn sequence(self) -> u64 {
        match self {
            Self::Live(job) => job.sequence,
            Self::Receipt(receipt) => receipt.sequence,
        }
    }

    fn release_id(self) -> Option<&'a JobId> {
        match self {
            Self::Live(job) => job.release_id.as_ref(),
            Self::Receipt(receipt) => receipt.source.release_id.as_ref(),
        }
    }

    fn retry_of(self) -> Option<&'a JobId> {
        match self {
            Self::Live(job) => job.retry_of.as_ref(),
            Self::Receipt(receipt) => receipt.source.retry_of.as_ref(),
        }
    }

    fn candidate(self) -> Option<&'a CommitId> {
        match self {
            Self::Live(job) => job.release_commit.as_ref(),
            Self::Receipt(receipt) => receipt.source.release_commit.as_ref(),
        }
    }

    fn job(self) -> Option<&'a Job> {
        match self {
            Self::Live(job) => Some(job),
            Self::Receipt(_) => None,
        }
    }

    fn can_retry(self) -> bool {
        self.phase() == Phase::Failed
            && self
                .job()
                .is_none_or(|job| !job.unresolved && job.operation.is_none())
    }
}

fn release_summary(
    id: &JobId,
    group: &[Retained<'_>],
    store: &Store,
    retained: &BTreeMap<&JobId, Retained<'_>>,
    jobs: &[Job],
    reasons: &ActivityReasons<'_>,
) -> Result<ReleaseSummary> {
    let leader = retained.get(id).copied();
    ensure!(
        leader.is_none_or(|leader| leader.release_id() == Some(id)),
        "mismatched retained Telete release identity for {id}"
    );
    let live_leader = leader.and_then(Retained::job);
    let stored = stored_release(store, id)?;
    let retry = store.activity_retry(id)?;
    let phase = leader
        .map(Retained::phase)
        .or_else(|| stored.as_ref().map(|report| report.phase));
    let full_members = live_leader
        .and_then(|leader| leader.batch.as_ref())
        .map(|batch| batch.members.clone())
        .or_else(|| stored.as_ref().map(|report| report.members.clone()))
        .or_else(|| retry.as_ref().map(|retry| retry.members.clone()));
    let membership_partial = full_members.is_none();
    let members = full_members
        .unwrap_or_else(|| group.iter().map(|entry| entry.id().clone()).collect())
        .into_iter()
        .map(|id| ReleaseMember {
            phase: retained.get(&id).map(|entry| entry.phase()),
            id,
        })
        .collect();
    let candidate_commit = leader
        .and_then(Retained::candidate)
        .or_else(|| {
            stored
                .as_ref()
                .and_then(|report| report.candidate_commit.as_ref())
        })
        .or_else(|| group.iter().find_map(|entry| entry.candidate()))
        .cloned();
    let retry_of = leader
        .and_then(Retained::retry_of)
        .or_else(|| stored.as_ref().and_then(|report| report.retry_of.as_ref()))
        .cloned();
    let failure = release_failure(stored.as_ref(), live_leader, jobs);
    let retry_id = retry.as_ref().and_then(|retry| retry.attempt.clone());
    let legacy_retry = retry.as_ref().is_some_and(|retry| retry.legacy);
    let mut reason = None;
    let mut action = None;
    if let Some(attempt) = &retry_id {
        if retained.contains_key(attempt) {
            action = Some(ActivityAction::new(ActionKind::ObserveRetry, attempt));
        }
    } else if let Some(retry) = retry {
        let target = leader
            .into_iter()
            .chain(group.iter().copied())
            .find(|entry| entry.can_retry() && retry.members.contains(entry.id()));
        action = target.map(|entry| ActivityAction::new(ActionKind::Retry, entry.id()));
    } else if phase == Some(Phase::Failed) {
        if let Some(leader) = live_leader
            && manager::awaiting_retry_recipe(store, jobs, leader)?
        {
            reason = Some(WaitReason::ReleaseSettlement {
                job_id: leader.id.clone(),
                phase: leader.phase,
            });
        } else {
            let target = failure
                .as_ref()
                .and_then(|failure| retained.get(&failure.job))
                .and_then(|entry| entry.job())
                .or(live_leader);
            action = target.map(|job| ActivityAction::new(ActionKind::InspectFailure, &job.id));
        }
    } else if let Some(leader) = live_leader
        && !leader.phase.terminal()
    {
        let activity = reasons.job(leader)?;
        reason = activity.reason;
        action = activity.action;
    }
    Ok(ReleaseSummary {
        id: id.clone(),
        phase,
        members,
        membership_partial,
        candidate_commit,
        failure,
        retry_of,
        retry_id,
        legacy_retry,
        reason,
        action,
    })
}

fn release_failure(
    stored: Option<&ReleaseReport>,
    leader: Option<&Job>,
    jobs: &[Job],
) -> Option<ReleaseFailure> {
    if let Some(failure) = stored.and_then(|report| report.failure.as_ref()) {
        return Some(ReleaseFailure {
            job: failure.job.clone(),
            stage: failure.stage.clone(),
        });
    }
    let cause = manager::live_release_failure(leader?, jobs)?;
    Some(ReleaseFailure {
        job: cause.id.clone(),
        stage: cause.stopped_phase.unwrap_or(cause.phase).stage().into(),
    })
}

fn stored_release(store: &Store, id: &JobId) -> Result<Option<ReleaseReport>> {
    let report = store.release_report(id).map_err(|error| {
        if error.is::<serde_json::Error>() {
            anyhow::anyhow!("unsupported retained Telete release report for {id}")
        } else {
            error.context(format!("read retained Telete release report for {id}"))
        }
    })?;
    if let Some(report) = &report {
        ensure!(
            report.id == *id && report.members.contains(id),
            "mismatched retained Telete release report for {id}"
        );
    }
    Ok(report)
}

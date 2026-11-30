//! Record workflow attention alongside the phase that requires it.

use super::{Job, Phase, Worker};
use crate::model::JobId;
use crate::notification::{self, Event, Kind};
use crate::store::RepairUnavailable;

impl Worker<'_> {
    pub(super) fn note_attention(&self, job: &mut Job, kind: Kind, message: &str) {
        if job.workflow.notify.is_none() {
            return;
        }
        let event = self.attention_event(job, job.phase, kind, message);
        if job.notification.as_ref().is_some_and(|previous| {
            previous.kind == kind
                && previous.commit == event.commit
                && match kind {
                    Kind::IntegrationBlocked => previous.reason == event.reason,
                    Kind::ExecutionBlocked => previous.operation == event.operation,
                    _ => false,
                }
        }) {
            return;
        }
        job.notification = Some(event);
    }

    pub(super) fn note_failed_release(&self, leader: &mut Job, member: &Job) {
        if leader.workflow.notify.is_none()
            || member
                .notification
                .as_ref()
                .is_some_and(|event| event.kind == Kind::JobFailed)
        {
            return;
        }
        leader.notification = Some(
            self.attention_event(
                member,
                member.stopped_phase.unwrap_or(member.phase),
                Kind::ReleaseFailed,
                member
                    .outcome_message
                    .as_deref()
                    .unwrap_or("Release member failed"),
            ),
        );
    }

    fn attention_event(&self, job: &Job, phase: Phase, kind: Kind, message: &str) -> Event {
        let stage = phase.stage();
        let active = job
            .operation
            .as_ref()
            .filter(|operation| operation.phase == phase);
        let directory = self.paths.job(&job.id.0);
        let candidate = job.next_stage_operation(stage);
        // Finalization can reject a command after reconciliation and before
        // appending its run. Prefer that result to an earlier stage attempt.
        let unappended = if active.is_none() {
            std::fs::read(directory.join(format!("{candidate}.json")))
                .ok()
                .and_then(|data| serde_json::from_slice::<crate::workflow::StageRun>(&data).ok())
                .filter(|run| run.stage == stage && run.operation == candidate)
        } else {
            None
        };
        let run = unappended
            .as_ref()
            .or_else(|| job.runs.last().filter(|run| run.stage == stage));
        let (operation, diagnostics, commit) = if let Some(active) = active {
            let request = directory
                .join("commands")
                .join(&active.name)
                .join("request.json");
            (
                Some(active.name.clone()),
                request.is_file().then_some(request),
                &active.commit,
            )
        } else if let Some(run) = run {
            let log = directory.join(format!("{}.log", run.operation));
            (
                Some(run.operation.clone()),
                log.is_file().then_some(log),
                &run.commit,
            )
        } else {
            (None, None, job.execution_commit())
        };
        let automatic_repair = match stage {
            "release_check" | "release_repair" => job.release_repair_budget(),
            "analyze" | "check" | "repair"
                if !job.workflow.combined_release()
                    && (job.workflow.analyze.is_some() || job.workflow.repair.is_some()) =>
            {
                Some(job.repair_budget())
            }
            _ => None,
        };
        let reason = if kind == Kind::AwaitingRepair {
            match automatic_repair.as_ref() {
                Some(budget) => match budget.unavailable {
                    Some(RepairUnavailable::NotConfigured) => {
                        "Automatic repair is not configured".into()
                    }
                    Some(RepairUnavailable::LimitExhausted) if budget.limit == 0 => {
                        "Automatic repair is disabled (limit 0)".into()
                    }
                    Some(RepairUnavailable::LimitExhausted) => {
                        format!(
                            "Automatic repair limit exhausted ({}/{})",
                            budget.used, budget.limit
                        )
                    }
                    None => message.into(),
                },
                None => message.into(),
            }
        } else {
            job.last_error
                .clone()
                .or_else(|| run.and_then(|run| run.result.failure_reason()))
                .unwrap_or_else(|| message.into())
        };
        let next_action = match kind {
            Kind::AwaitingRepair => Some("repair"),
            Kind::IntegrationBlocked => Some("merge"),
            Kind::ExecutionBlocked => Some("recover"),
            Kind::ReleaseFailed => Some("retry"),
            Kind::JobFailed => None,
        };
        Event {
            id: JobId(uuid::Uuid::now_v7().to_string()),
            kind,
            job: job.id.clone(),
            release: job.release_id.clone(),
            stage: stage.into(),
            reason: reason.chars().take(1024).collect(),
            commit: commit.clone(),
            operation,
            automatic_repair,
            next_action: next_action.map(str::to_owned),
            diagnostics,
        }
    }

    pub(super) fn dispatch_notifications(&self) {
        if self.slot.is_some() {
            return;
        }
        let jobs = match self.store.notification_jobs() {
            Ok(jobs) => jobs,
            Err(error) => {
                eprintln!("read pending notifications: {error:#}");
                return;
            }
        };
        for job in jobs {
            if let Err(error) = notification::dispatch(self.paths, &job) {
                eprintln!("notify for {}: {error:#}", job.id);
            }
        }
    }
}

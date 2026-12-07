//! Explain durable queue phases using the worker's admission decisions.

use super::{Context, Job, JobId, Paths, Phase, QueueMode, Result, Store, Worker, wake};
use crate::shared_queue::Holder;
use serde::Serialize;
use std::collections::BTreeMap;
use std::path::PathBuf;

#[derive(Clone, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum WaitReason {
    Ready,
    Paused,
    Maintenance,
    QueueOrder { job_id: JobId, phase: Phase },
    SharedSlot { state_root: PathBuf, job_id: JobId },
    ActiveWakes,
    UnresolvedCommand { job_id: JobId },
    ManualRepair { job_id: JobId },
    ManualIntegration { job_id: JobId },
    ReleaseMember { job_id: JobId, phase: Phase },
    EarlierRelease { job_id: JobId, phase: Phase },
    ReleaseSettlement { job_id: JobId, phase: Phase },
    CancellationPending,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ActionKind {
    Recover,
    Repair,
    Merge,
    Retry,
    ObserveRetry,
    InspectFailure,
}

#[derive(Clone, PartialEq, Eq, Serialize)]
pub(crate) struct ActivityAction {
    pub kind: ActionKind,
    #[serde(rename = "job_id")]
    pub job: JobId,
}

impl ActivityAction {
    pub(crate) fn new(kind: ActionKind, job: &JobId) -> Self {
        Self {
            kind,
            job: job.clone(),
        }
    }
}

pub(crate) struct JobActivity {
    pub reason: Option<WaitReason>,
    pub action: Option<ActivityAction>,
}

pub(crate) struct ActivityReasons<'a> {
    paths: &'a Paths,
    jobs: &'a [Job],
    active: Option<&'a Job>,
    next: Option<(JobId, Phase)>,
    paused: bool,
    held: bool,
    holder: Option<&'a Holder>,
    active_wakes: bool,
    release_waits: BTreeMap<&'a JobId, WaitReason>,
}

impl<'a> ActivityReasons<'a> {
    pub(crate) fn new(
        paths: &'a Paths,
        jobs: &'a [Job],
        mode: QueueMode,
        paused: bool,
        maintenance_owners: &[String],
        holder: Option<&'a Holder>,
    ) -> Result<Self> {
        let active = Store::active_job(jobs)?;
        let held = !maintenance_owners.is_empty();
        let next = if active.is_none() && !paused && !held {
            super::next_in_queue(jobs, mode)?.map(|job| (job.id, job.phase))
        } else {
            None
        };
        let active_wakes = active.is_some_and(|job| wake::repair_waiting(paths, jobs, job));
        let mut reasons = Self {
            paths,
            jobs,
            active,
            next,
            paused,
            held,
            holder: holder.filter(|_| mode == QueueMode::Global),
            active_wakes,
            release_waits: BTreeMap::new(),
        };
        // The same membership check explains every waiting member.
        let mut release_waits = BTreeMap::new();
        for job in jobs.iter().filter(|job| job.phase == Phase::WaitingRelease) {
            let release = job
                .release_id
                .as_ref()
                .context("waiting job has no release")?;
            if let std::collections::btree_map::Entry::Vacant(entry) = release_waits.entry(release)
            {
                entry.insert(reasons.release_wait(release)?);
            }
        }
        reasons.release_waits = release_waits;
        Ok(reasons)
    }

    pub(crate) fn active_job(&self) -> Option<&'a Job> {
        self.active
    }

    pub(crate) fn job(&self, job: &Job) -> Result<JobActivity> {
        use WaitReason::{ManualIntegration, ManualRepair, UnresolvedCommand};

        let reason = self.reason(job)?;
        let action = match &reason {
            Some(UnresolvedCommand { job_id }) => {
                Some(ActivityAction::new(ActionKind::Recover, job_id))
            }
            Some(ManualRepair { job_id }) => Some(ActivityAction::new(ActionKind::Repair, job_id)),
            Some(ManualIntegration { job_id }) => {
                Some(ActivityAction::new(ActionKind::Merge, job_id))
            }
            _ => None,
        };
        Ok(JobActivity { reason, action })
    }

    fn reason(&self, job: &Job) -> Result<Option<WaitReason>> {
        let reason = match job.phase {
            phase if phase.terminal() => return Ok(None),
            Phase::Blocked => WaitReason::UnresolvedCommand {
                job_id: job.id.clone(),
            },
            Phase::AwaitingRepair | Phase::WaitingMerge if job.cancel_requested => {
                WaitReason::CancellationPending
            }
            Phase::AwaitingRepair => WaitReason::ManualRepair {
                job_id: job.id.clone(),
            },
            Phase::WaitingRelease => job
                .release_id
                .as_ref()
                .and_then(|release| self.release_waits.get(release))
                .context("waiting job has no release reason")?
                .clone(),
            Phase::WaitingMerge if super::integration_manager::waiting_for_manual_merge(job) => {
                WaitReason::ManualIntegration {
                    job_id: job.id.clone(),
                }
            }
            Phase::Queued | Phase::WaitingMerge => self.scheduling_wait(job),
            _ if self.active_wakes => WaitReason::ActiveWakes,
            _ => return Ok(self.shared_slot_wait(job)),
        };
        Ok(Some(reason))
    }

    fn release_wait(&self, release: &JobId) -> Result<WaitReason> {
        let leader = self
            .jobs
            .iter()
            .find(|item| item.id == *release)
            .context("pending release lost its leader")?;
        if leader.phase.terminal() {
            return Ok(WaitReason::ReleaseSettlement {
                job_id: leader.id.clone(),
                phase: leader.phase,
            });
        }
        if leader.phase != Phase::WaitingRelease {
            return Ok(self
                .reason(leader)?
                .unwrap_or_else(|| WaitReason::ReleaseMember {
                    job_id: leader.id.clone(),
                    phase: leader.phase,
                }));
        }
        if let Some(member) = Worker::unready_release_member(self.jobs, leader)? {
            return Ok(
                if matches!(member.phase, Phase::AwaitingRepair | Phase::Blocked) {
                    self.reason(member)?
                        .context("release member has no wait reason")?
                } else {
                    WaitReason::ReleaseMember {
                        job_id: member.id.clone(),
                        phase: member.phase,
                    }
                },
            );
        }
        if let Some(earlier) = Worker::earlier_release_job(self.jobs, leader)? {
            return Ok(WaitReason::EarlierRelease {
                job_id: earlier.id.clone(),
                phase: earlier.phase,
            });
        }
        Ok(self.scheduling_wait(leader))
    }

    fn scheduling_wait(&self, job: &Job) -> WaitReason {
        if let Some(active) = self.active.filter(|active| active.id != job.id) {
            return if active.unresolved {
                WaitReason::UnresolvedCommand {
                    job_id: active.id.clone(),
                }
            } else {
                WaitReason::QueueOrder {
                    job_id: active.id.clone(),
                    phase: active.phase,
                }
            };
        }
        if self.paused {
            return WaitReason::Paused;
        }
        if self.held {
            return WaitReason::Maintenance;
        }
        if let Some((next, phase)) = self.next.as_ref().filter(|(next, _)| *next != job.id) {
            return WaitReason::QueueOrder {
                job_id: next.clone(),
                phase: *phase,
            };
        }
        self.shared_slot_wait(job).unwrap_or(WaitReason::Ready)
    }

    fn shared_slot_wait(&self, job: &Job) -> Option<WaitReason> {
        self.holder
            .filter(|holder| holder.root != self.paths.root || holder.job != job.id)
            .map(|holder| WaitReason::SharedSlot {
                state_root: holder.root.clone(),
                job_id: holder.job.clone(),
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::ReleaseBatch;

    #[test]
    fn release_attention_targets_member_for_repair_and_leader_for_merge() -> Result<()> {
        let paths = Paths::discovery("/unused".into());
        let workflow = serde_json::from_value(serde_json::json!({"check":{"program":"true"}}))?;
        let commit = crate::model::CommitId::new("1".repeat(40))?;
        let leader_id = JobId::new("leader")?;
        let member_id = JobId::new("member")?;
        let mut leader = super::super::new_job(leader_id.clone(), commit.clone(), workflow);
        let mut member =
            super::super::new_job(member_id.clone(), commit.clone(), leader.workflow.clone());
        leader.phase = Phase::WaitingRelease;
        leader.release_id = Some(leader_id.clone());
        leader.workflow.batch = Some(serde_json::from_value(serde_json::json!({
            "target":"main", "base":commit, "compose":{"program":"true"},
        }))?);
        leader.batch = Some(ReleaseBatch {
            members: vec![leader_id.clone(), member_id.clone()],
            base: commit,
            commit: None,
            composition_head: None,
            merge_conflict: None,
        });
        member.phase = Phase::AwaitingRepair;
        member.release_id = Some(leader_id.clone());
        let mut jobs = [leader, member];
        let reasons = ActivityReasons::new(&paths, &jobs, QueueMode::Repository, false, &[], None)?;
        assert!(reasons.job(&jobs[0])?.action.is_some_and(|action| {
            action.kind == ActionKind::Repair && action.job == member_id
        }));

        jobs[0].phase = Phase::WaitingMerge;
        jobs[1].phase = Phase::WaitingRelease;
        let reasons = ActivityReasons::new(&paths, &jobs, QueueMode::Repository, false, &[], None)?;
        assert!(
            reasons.job(&jobs[1])?.action.is_some_and(|action| {
                action.kind == ActionKind::Merge && action.job == leader_id
            })
        );

        jobs[0].merge_requested = true;
        let reasons = ActivityReasons::new(&paths, &jobs, QueueMode::Repository, true, &[], None)?;
        let activity = reasons.job(&jobs[1])?;
        assert!(matches!(activity.reason, Some(WaitReason::Paused)));
        assert!(activity.action.is_none());
        Ok(())
    }
}

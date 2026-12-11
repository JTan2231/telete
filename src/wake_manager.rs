//! Schedule wake hooks alongside the worker without acquiring its execution locks.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use super::{Context, Job, JobId, Paths, Phase, Result, Store, Value, Worker, json, wake};

pub(crate) struct WakeScheduler {
    store: Store,
    armed: BTreeMap<JobId, Instant>,
}

impl WakeScheduler {
    pub(crate) fn open(paths: &Paths) -> Result<Self> {
        Ok(Self {
            store: Store::open(&paths.root)?,
            armed: BTreeMap::new(),
        })
    }

    pub(crate) fn tick(&mut self, paths: &Paths) -> Result<()> {
        if !self.store.has_wake_jobs()? {
            self.armed.clear();
            return Ok(());
        }
        // Submission holds admission until it has retained the source. Skip
        // this poll if admission or an operator mutation is in progress.
        let Some(_admission) = crate::paths::try_lock_cloexec(&paths.root.join("admission.lock"))?
        else {
            return Ok(());
        };
        // Hold the write reservation through launch registration, so a phase
        // change and cleanup cannot overtake a launch from this snapshot.
        // Entering an automatic repair phase reserves priority over new wakes.
        self.store.transaction(|| {
            let jobs = self.store.jobs()?;
            let active = Store::active_job(&jobs)?;
            if active.is_some_and(|job| job.phase == Phase::Blocked || job.unresolved) {
                self.armed.clear();
                return Ok(());
            }
            let queue = WakeQueue {
                jobs: &jobs,
                active,
                can_claim: !self.store.paused()? && self.store.holds()?.is_empty(),
            };
            self.armed = queue.dispatch(&self.armed, Instant::now(), |owner, snapshot| {
                if let Err(error) = wake::launch(paths, owner, snapshot) {
                    eprintln!("wake for {}: {error:#}", owner.id);
                }
            })?;
            Ok(())
        })
    }
}

struct WakeQueue<'a> {
    jobs: &'a [Job],
    active: Option<&'a Job>,
    can_claim: bool,
}

impl<'a> WakeQueue<'a> {
    fn dispatch(
        &self,
        previous: &BTreeMap<JobId, Instant>,
        now: Instant,
        mut launch: impl FnMut(&Job, Value),
    ) -> Result<BTreeMap<JobId, Instant>> {
        let repairing = self.active.is_some_and(|job| job.phase.automatic_repair());
        let mut armed = BTreeMap::new();
        for owner in self.jobs.iter().filter(|job| {
            job.workflow.wake.is_some()
                && job
                    .release_id
                    .as_ref()
                    .is_none_or(|leader| *leader == job.id)
        }) {
            if !self.can_progress(owner)? {
                continue;
            }
            let since = previous.get(&owner.id).copied().unwrap_or(now);
            let interval = Duration::from_secs(owner.workflow.wake_interval_seconds);
            let since = if now.duration_since(since) >= interval {
                if !repairing {
                    launch(owner, self.snapshot(owner)?);
                }
                now
            } else {
                since
            };
            armed.insert(owner.id.clone(), since);
        }
        Ok(armed)
    }

    fn job(&self, id: &JobId) -> Result<&'a Job> {
        self.jobs
            .iter()
            .find(|job| &job.id == id)
            .context("pending release lost a member or leader")
    }

    fn can_progress(&self, mut owner: &'a Job) -> Result<bool> {
        // A later release may be waiting for an earlier release to move.
        for _ in self.jobs {
            if owner.phase.terminal() || owner.unresolved {
                return Ok(false);
            }
            if self
                .active
                .is_some_and(|job| job.id == owner.id || job.release_id.as_ref() == Some(&owner.id))
            {
                return Ok(true);
            }
            if !self.can_claim || owner.cancel_requested {
                return Ok(false);
            }
            if owner.batch.as_ref().is_some_and(|batch| {
                self.jobs.iter().any(|member| {
                    batch.members.contains(&member.id)
                        && member.phase == Phase::Queued
                        && !member.cancel_requested
                })
            }) {
                return Ok(true);
            }
            match owner.phase {
                Phase::Queued => return Ok(true),
                Phase::WaitingMerge => return Ok(owner.merge_requested),
                Phase::WaitingRelease => {
                    if Worker::unready_release_member(self.jobs, owner)?.is_some() {
                        return Ok(false);
                    }
                    let Some(earlier) = Worker::earlier_release_job(self.jobs, owner)? else {
                        return Ok(true);
                    };
                    owner = match earlier.release_id.as_ref() {
                        Some(leader) => self.job(leader)?,
                        None => earlier,
                    };
                }
                _ => return Ok(false),
            }
        }
        Ok(false)
    }

    fn snapshot(&self, owner: &Job) -> Result<Value> {
        let members = if let Some(batch) = &owner.batch {
            batch
                .members
                .iter()
                .map(|id| {
                    let member = self.job(id)?;
                    let composition_commit = if owner.workflow.combined_release() {
                        Some(&member.commit)
                    } else if member.has_passing_check() {
                        Some(member.effective_commit())
                    } else {
                        None
                    };
                    Ok(member_snapshot(member, composition_commit))
                })
                .collect::<Result<Vec<_>>>()?
        } else {
            vec![member_snapshot(owner, None)]
        };
        Ok(json!({
            "owner_job_id": owner.id,
            "phase": owner.phase,
            "release_id": owner.release_id,
            "members": members,
        }))
    }
}

fn member_snapshot(member: &Job, composition_commit: Option<&super::CommitId>) -> Value {
    json!({
        "job_id": member.id,
        "submitted_commit": member.commit,
        "worktree_path": member.submission_worktree,
        "resulting_commit": member.resulting_commit,
        "composition_commit": composition_commit,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manager::new_job;
    use crate::model::CommitId;

    fn job(id: &str) -> Result<Job> {
        Ok(new_job(
            JobId::new(id)?,
            CommitId::new("a".repeat(40))?,
            serde_json::from_value(json!({
                "check": {"program": "/usr/bin/true"},
                "wake": {"program": "/usr/bin/true"},
                "wake_interval_seconds": 1,
            }))?,
        ))
    }

    fn tick(
        jobs: &[Job],
        armed: &mut BTreeMap<JobId, Instant>,
        now: Instant,
        can_claim: bool,
    ) -> Result<Vec<JobId>> {
        let mut launched = Vec::new();
        let queue = WakeQueue {
            jobs,
            active: Store::active_job(jobs)?,
            can_claim,
        };
        *armed = queue.dispatch(armed, now, |job, _| launched.push(job.id.clone()))?;
        Ok(launched)
    }

    #[test]
    fn held_jobs_and_manual_repairs_restart_the_wake_interval() -> Result<()> {
        let mut jobs = [job("owner")?];
        let owner = jobs[0].id.clone();
        let mut armed = BTreeMap::new();
        let start = Instant::now();
        let at = |millis| start + Duration::from_millis(millis);

        assert!(tick(&jobs, &mut armed, at(0), true)?.is_empty());
        assert!(tick(&jobs, &mut armed, at(1000), false)?.is_empty());
        assert!(tick(&jobs, &mut armed, at(2000), false)?.is_empty());
        assert!(tick(&jobs, &mut armed, at(3000), true)?.is_empty());
        assert!(tick(&jobs, &mut armed, at(3999), true)?.is_empty());
        assert_eq!(
            tick(&jobs, &mut armed, at(4000), true)?,
            std::slice::from_ref(&owner)
        );

        jobs[0].phase = Phase::AwaitingRepair;
        assert!(tick(&jobs, &mut armed, at(5000), true)?.is_empty());
        assert!(tick(&jobs, &mut armed, at(6000), true)?.is_empty());
        jobs[0].phase = Phase::Checking;
        assert!(tick(&jobs, &mut armed, at(7000), true)?.is_empty());
        assert_eq!(tick(&jobs, &mut armed, at(8000), true)?, [owner]);
        Ok(())
    }

    #[test]
    fn automatic_repair_skips_due_wakes_for_active_and_queued_jobs() -> Result<()> {
        let mut jobs = [job("active")?, job("queued")?];
        let [active, queued] = jobs.each_ref().map(|job| job.id.clone());
        let mut armed = BTreeMap::new();
        let start = Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);

        jobs[0].phase = Phase::Checking;
        assert!(tick(&jobs, &mut armed, at(0), true)?.is_empty());
        for (seconds, phase) in [
            (1, Phase::Repairing),
            (2, Phase::RepairingMerge),
            (3, Phase::RepairingRelease),
        ] {
            jobs[0].phase = phase;
            assert!(tick(&jobs, &mut armed, at(seconds), true)?.is_empty());
        }

        jobs[0].phase = Phase::Checking;
        assert_eq!(tick(&jobs, &mut armed, at(4), true)?, [active, queued]);
        Ok(())
    }
}

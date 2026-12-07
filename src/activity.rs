//! Read-only, account-wide activity observations.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, btree_map::Entry};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use serde::Serialize;
use tokio::task::{self, JoinSet};

use crate::activity_snapshot::{self, QueueSnapshot};
use crate::model::JobId;
use crate::repository_queue::{self, ActivityQueue};
use crate::shared_queue::{self, Holder};

const CONCURRENT_READS: usize = 4;
const FOLLOW_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Serialize)]
struct Record<'a> {
    version: u32,
    refresh: u64,
    observed_at: u128,
    #[serde(flatten)]
    body: Body<'a>,
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Body<'a> {
    QueueSnapshot {
        queue: QueueIdentity<'a>,
        read_duration_ms: u128,
        #[serde(flatten)]
        snapshot: &'a QueueSnapshot,
    },
    QueueError {
        queue: QueueIdentity<'a>,
        read_duration_ms: u128,
        error: String,
    },
    SharedSlot {
        holder: Option<SlotHolder<'a>>,
    },
    DiscoveryError {
        source: &'static str,
        path: Option<Cow<'a, str>>,
        error: String,
    },
}

#[derive(Serialize)]
struct QueueIdentity<'a> {
    common_git_dir: Option<&'a Path>,
    state_root: &'a Path,
}

#[derive(Serialize)]
struct SlotHolder<'a> {
    state_root: &'a Path,
    job: &'a JobId,
    current_boot: bool,
}

struct DiscoveryError {
    source: &'static str,
    path: Option<PathBuf>,
    error: String,
}

struct Discovery {
    queues: Vec<ActivityQueue>,
    errors: Vec<DiscoveryError>,
    slot: Option<shared_queue::Observation>,
    slot_observed_at: u128,
}

struct QueueRead {
    queue: ActivityQueue,
    observed_at: u128,
    read_duration_ms: u128,
    result: Result<QueueSnapshot>,
}

fn timestamp() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

fn emit(refresh: u64, observed_at: u128, body: Body<'_>) -> Result<()> {
    let mut record = serde_json::to_vec(&Record {
        version: 1,
        refresh,
        observed_at,
        body,
    })?;
    record.push(b'\n');
    let mut output = io::stdout().lock();
    output.write_all(&record)?;
    output.flush()?;
    Ok(())
}

fn discover(configs: &[PathBuf], all: bool) -> Discovery {
    let mut errors = Vec::new();
    let slot_observed_at = timestamp();
    let slot = match shared_queue::observe() {
        Ok(slot) => Some(slot),
        Err(error) => {
            errors.push(DiscoveryError {
                source: "shared_scheduler",
                path: None,
                error: format!("{error:#}"),
            });
            None
        }
    };
    let mut known = BTreeMap::<PathBuf, ActivityQueue>::new();
    for config in configs {
        match repository_queue::activity_config(config) {
            Ok((common, queue)) => match known.entry(common) {
                Entry::Vacant(entry) => {
                    entry.insert(queue);
                }
                Entry::Occupied(mut entry) => match queue.preferred_to(entry.get()) {
                    Ok(true) => {
                        entry.insert(queue);
                    }
                    Ok(false) => (),
                    Err(error) => errors.push(DiscoveryError {
                        source: "config",
                        path: Some(config.clone()),
                        error: format!("{error:#}"),
                    }),
                },
            },
            Err(error) => errors.push(DiscoveryError {
                source: "config",
                path: Some(config.clone()),
                error: format!("{error:#}"),
            }),
        }
    }
    let mut registered = BTreeSet::new();
    if all {
        match repository_queue::activity_catalog() {
            Ok(catalog) => {
                for (common, root) in catalog {
                    if let Some(selected) = known.get(&common) {
                        if !selected.is_bound() || selected.state_root != root {
                            errors.push(DiscoveryError {
                                source: "catalog",
                                path: Some(root),
                                error: format!(
                                    "catalog runtime for {} does not match a current Git binding",
                                    common.display()
                                ),
                            });
                        }
                    } else {
                        known.insert(common.clone(), ActivityQueue::catalog(common, root));
                    }
                }
            }
            Err(error) => errors.push(DiscoveryError {
                source: "catalog",
                path: None,
                error: format!("{error:#}"),
            }),
        }
        if let Some(slot) = &slot {
            registered.clone_from(&slot.repositories);
        }
        for queue in known.values() {
            if registered.contains(&queue.state_root) && queue.matches_binding() {
                registered.remove(&queue.state_root);
            }
        }
    }
    let queues = known
        .into_values()
        .chain(registered.into_iter().map(ActivityQueue::registered))
        .collect();
    Discovery {
        queues,
        errors,
        slot,
        slot_observed_at,
    }
}

fn read_queue(mut queue: ActivityQueue, holder: Option<&Holder>) -> QueueRead {
    let observed_at = timestamp();
    let started = Instant::now();
    let result = activity_snapshot::read(&mut queue, holder);
    QueueRead {
        queue,
        observed_at,
        read_duration_ms: started.elapsed().as_millis(),
        result,
    }
}

async fn refresh(configs: &[PathBuf], all: bool, number: u64) -> Result<bool> {
    let configs = configs.to_vec();
    let discovery = task::spawn_blocking(move || discover(&configs, all))
        .await
        .context("discover activity queues")?;
    let mut complete = discovery.errors.is_empty();
    for error in discovery.errors {
        emit(
            number,
            timestamp(),
            Body::DiscoveryError {
                source: error.source,
                path: error.path.as_deref().map(Path::to_string_lossy),
                error: error.error,
            },
        )?;
    }
    if let Some(slot) = &discovery.slot {
        emit(
            number,
            discovery.slot_observed_at,
            Body::SharedSlot {
                holder: slot.holder.as_ref().map(|holder| SlotHolder {
                    state_root: &holder.root,
                    job: &holder.job,
                    current_boot: slot.current_boot,
                }),
            },
        )?;
    }

    let holder = discovery
        .slot
        .as_ref()
        .and_then(shared_queue::Observation::current_holder);
    let known: BTreeSet<PathBuf> = discovery
        .queues
        .iter()
        .filter_map(|queue| queue.common_git_dir.clone())
        .collect();
    let mut seen = BTreeSet::new();
    let mut queue = discovery.queues.into_iter();
    let mut pending = JoinSet::new();
    loop {
        while pending.len() < CONCURRENT_READS {
            let Some(candidate) = queue.next() else { break };
            let holder = holder.cloned();
            let undiscovered = candidate.common_git_dir.is_none();
            pending.spawn_blocking(move || (undiscovered, read_queue(candidate, holder.as_ref())));
        }
        let Some(read) = pending.join_next().await else {
            break;
        };
        let (from_registration, read) = read.context("read activity queue")?;
        let identity = QueueIdentity {
            common_git_dir: read.queue.common_git_dir.as_deref(),
            state_root: &read.queue.state_root,
        };
        let duplicate = identity.common_git_dir.is_some_and(|common| {
            if read.result.is_ok() {
                !seen.insert(common.to_path_buf())
            } else {
                from_registration && known.contains(common)
            }
        });
        let body = match &read.result {
            Ok(_) if duplicate => continue,
            Ok(snapshot) => Body::QueueSnapshot {
                queue: identity,
                read_duration_ms: read.read_duration_ms,
                snapshot,
            },
            Err(error) if duplicate => Body::DiscoveryError {
                source: "shared_scheduler",
                path: Some(identity.state_root.to_string_lossy()),
                error: format!("{error:#}"),
            },
            Err(error) => Body::QueueError {
                queue: identity,
                read_duration_ms: read.read_duration_ms,
                error: format!("{error:#}"),
            },
        };
        complete &= read.result.is_ok();
        emit(number, read.observed_at, body)?;
    }
    Ok(complete)
}

pub(crate) async fn run(
    config: PathBuf,
    include_configs: Vec<PathBuf>,
    all: bool,
    follow: bool,
) -> Result<i32> {
    let configs: Vec<_> = std::iter::once(config).chain(include_configs).collect();
    if !follow {
        return Ok(i32::from(!refresh(&configs, all, 1).await?));
    }
    tokio::select! {
        result = async {
            for number in 1.. {
                refresh(&configs, all, number).await?;
                tokio::time::sleep(FOLLOW_INTERVAL).await;
            }
            Ok(0)
        } => result,
        signal = tokio::signal::ctrl_c() => {
            signal.context("observe terminal interruption")?;
            Ok(130)
        }
    }
}

//! Repository queue identity, account discovery, and development worktree creation.

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::ErrorKind;
#[cfg(not(test))]
use std::io::Write;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
#[cfg(not(test))]
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::paths::{self, Paths};
use crate::store::{self, Config, Store};
use crate::workflow::{self, ProjectConfig, QueueMode};
use crate::{git, shared_queue};

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Binding {
    version: u32,
    common_git_dir: PathBuf,
    state: PathBuf,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Catalog {
    version: u32,
    queues: BTreeMap<PathBuf, PathBuf>,
}

pub(crate) struct ActivityQueue {
    pub(crate) common_git_dir: Option<PathBuf>,
    pub(crate) state_root: PathBuf,
    repository: Option<PathBuf>,
    pub(crate) selected_mode: Option<QueueMode>,
    configured_state: Option<PathBuf>,
    bound: bool,
}

impl ActivityQueue {
    pub(crate) fn catalog(common_git_dir: PathBuf, state_root: PathBuf) -> Self {
        Self {
            common_git_dir: Some(common_git_dir),
            ..Self::registered(state_root)
        }
    }

    pub(crate) fn registered(state_root: PathBuf) -> Self {
        Self {
            common_git_dir: None,
            state_root,
            repository: None,
            selected_mode: None,
            configured_state: None,
            bound: true,
        }
    }

    pub(crate) fn is_bound(&self) -> bool {
        self.bound
    }

    pub(crate) fn matches_binding(&self) -> bool {
        self.common_git_dir.as_deref().is_some_and(|common| {
            binding(common).is_ok_and(|binding| {
                binding.is_some_and(|binding| binding.state == self.state_root)
            })
        })
    }

    pub(crate) fn preferred_to(&self, previous: &Self) -> Result<bool> {
        if self.bound || previous.bound || self.state_root == previous.state_root {
            return Ok(self.bound && !previous.bound);
        }
        // Before binding, two configs can name different journals for the
        // same repository. An empty selection must not hide an older queue.
        let current = store::queue_database_exists(&self.state_root)?;
        let previous_exists = store::queue_database_exists(&previous.state_root)?;
        ensure!(
            !(current && previous_exists),
            "configs select different unbound journals at {} and {}",
            previous.state_root.display(),
            self.state_root.display()
        );
        Ok(current && !previous_exists)
    }

    /// Verify the journal identity read in the activity transaction against
    /// the Git binding. Only a config without a binding may have no journal.
    pub(crate) fn verify(&mut self, journal: Option<&Config>) -> Result<()> {
        let common = self
            .common_git_dir
            .clone()
            .or_else(|| journal.map(|config| config.common_git_dir.clone()))
            .context("registered shared queue runtime is missing")?;
        let discovery = Paths::discovery(self.state_root.clone());
        ensure!(
            paths::normalized_absolute(&common) && git::common(&discovery, &common)? == common,
            "configured Git repository identity changed"
        );
        self.common_git_dir = Some(common.clone());
        if let Some(binding) = binding(&common)? {
            ensure!(
                binding.state == self.state_root,
                "shared repository binding selects {}",
                binding.state.display()
            );
            self.bound = true;
            if let Some(configured) = &self.configured_state
                && configured != &self.state_root
            {
                ensure!(
                    !store::queue_database_exists(configured)?,
                    "configured state {} contains a different queue; shared queue is {}",
                    configured.display(),
                    self.state_root.display()
                );
            }
        } else {
            ensure!(!self.bound, "shared repository binding is missing");
        }
        if let Some(journal) = journal {
            ensure!(
                journal.state_root == self.state_root
                    && journal.common_git_dir == common
                    && paths::normalized_absolute(&journal.repository)
                    && (self.bound || self.repository.as_ref() == Some(&journal.repository)),
                "configured repository or state identity changed"
            );
            self.repository = Some(journal.repository.clone());
        } else {
            ensure!(!self.bound, "shared queue runtime is missing");
        }
        Ok(())
    }
}

pub(crate) fn activity_config(path: &Path) -> Result<(PathBuf, ActivityQueue)> {
    let selected = workflow::read_queue_selection(path)?;
    let discovery = Paths::discovery(selected.state.clone());
    let repository = git::repository(&discovery, &selected.repo)?;
    let common = git::common(&discovery, &repository)?;
    let binding = binding(&common)?;
    let state_root = binding
        .as_ref()
        .map_or_else(|| selected.state.clone(), |binding| binding.state.clone());
    ensure!(
        common.to_str().is_some() && state_root.to_str().is_some(),
        "Git common directory and queue state path must be UTF-8"
    );
    let queue = ActivityQueue {
        state_root,
        common_git_dir: Some(common.clone()),
        repository: Some(repository),
        selected_mode: Some(selected.queue),
        configured_state: Some(selected.state),
        bound: binding.is_some(),
    };
    Ok((common, queue))
}

fn read_catalog(directory: &Path) -> Result<Catalog> {
    let catalog = private_json::<Catalog>(&directory.join("queues.json"), "queue catalog")?
        .unwrap_or_else(|| Catalog {
            version: 1,
            queues: BTreeMap::new(),
        });
    ensure!(
        catalog.version == 1
            && catalog.queues.iter().all(|(common, root)| {
                paths::normalized_absolute(common) && paths::normalized_absolute(root)
            }),
        "unsupported or invalid Telete queue catalog"
    );
    Ok(catalog)
}

pub(crate) fn activity_catalog() -> Result<BTreeMap<PathBuf, PathBuf>> {
    Ok(read_catalog(&shared_queue::catalog_directory()?)?.queues)
}

#[cfg(not(test))]
fn register_catalog(common: &Path, state_root: &Path) -> Result<()> {
    let directory = shared_queue::catalog_directory()?;
    let lock_path = directory.join("catalog.lock");
    let started = Instant::now();
    let _catalog_lock = loop {
        if let Some(lock) = paths::try_lock_cloexec(&lock_path)? {
            break lock;
        }
        ensure!(
            started.elapsed() < Duration::from_millis(100),
            "queue catalog is busy"
        );
        std::thread::sleep(Duration::from_millis(5));
    };
    let mut catalog = read_catalog(&directory)?;
    if catalog.queues.get(common).map(PathBuf::as_path) != Some(state_root) {
        catalog
            .queues
            .insert(common.to_path_buf(), state_root.to_path_buf());
        paths::atomic_json(&directory.join("queues.json"), &catalog)?;
    }
    Ok(())
}

fn metadata_directory(common: &Path) -> PathBuf {
    common.join("telete")
}

fn binding(common: &Path) -> Result<Option<Binding>> {
    let Some(binding) = private_json::<Binding>(
        &metadata_directory(common).join("queue.json"),
        "shared queue binding",
    )?
    else {
        return Ok(None);
    };
    ensure!(
        binding.version == 1 && binding.common_git_dir == common,
        "unsupported or changed shared repository binding"
    );
    ensure!(
        paths::normalized_absolute(&binding.state),
        "shared queue state path must be absolute and normalized"
    );
    Ok(Some(binding))
}

fn private_json<T: serde::de::DeserializeOwned>(path: &Path, name: &str) -> Result<Option<T>> {
    if !paths::private_directory_exists(path.parent().context("record has no directory")?)? {
        return Ok(None);
    }
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).with_context(|| format!("read {name}")),
    };
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file()
            && metadata.uid() == rustix::process::getuid().as_raw()
            && metadata.mode() & 0o777 == 0o600,
        "{name} must be a private user-owned regular file"
    );
    Ok(Some(
        serde_json::from_reader(file).with_context(|| format!("decode {name}"))?,
    ))
}

fn reject_other_runtime(project: &ProjectConfig, state: &Path) -> Result<()> {
    if project.state != state {
        ensure!(
            store::probe_config(&project.state)?.is_none(),
            "configured state {} contains a different queue; shared queue is {}; drain and retire the other runtime explicitly",
            project.state.display(),
            state.display()
        );
    }
    Ok(())
}

fn runtime(
    project: &ProjectConfig,
    state: &Path,
    repository: &Path,
    common: &Path,
    shared: bool,
    create: bool,
) -> Result<Paths> {
    let mut selected = Paths::selected(state.to_path_buf(), false)?;
    if let Some(previous) = store::probe_config(state)? {
        ensure!(
            previous.state_root == state
                && previous.common_git_dir == common
                && (shared || previous.repository == repository),
            "configured repository or state identity changed"
        );
        if create {
            selected = Paths::selected(state.to_path_buf(), true)?;
        }
    } else if create {
        selected = Paths::selected(state.to_path_buf(), true)?;
        let _admission = store::lock(&state.join("admission.lock"), true)?;
        Store::create(
            state,
            &Config {
                state_root: state.to_path_buf(),
                repository: repository.to_path_buf(),
                common_git_dir: common.to_path_buf(),
            },
        )?;
    }
    // The selected workflow remains local; only operational state is inherited.
    project.workflow.validate()?;
    Ok(selected)
}

fn shared_runtime(
    project: &ProjectConfig,
    repository: &Path,
    common: &Path,
    binding: &Binding,
    create: bool,
) -> Result<Paths> {
    reject_other_runtime(project, &binding.state)?;
    ensure!(
        store::probe_config(&binding.state)?.is_some(),
        "shared queue runtime is missing at {}; restore its operational state before continuing",
        binding.state.display()
    );
    runtime(project, &binding.state, repository, common, true, create)
}

pub(crate) fn select(project: &ProjectConfig, create: bool) -> Result<Paths> {
    project.workflow.validate()?;
    // Git discovery does not write process records or initialize this path.
    let discovery = Paths::discovery(project.state.clone());
    let repository = git::repository(&discovery, &project.repo)?;
    let common = git::common(&discovery, &repository)?;
    if !create {
        return if let Some(binding) = binding(&common)? {
            shared_runtime(project, &repository, &common, &binding, false)
        } else {
            runtime(project, &project.state, &repository, &common, false, false)
        };
    }

    let selected = bind(project, &repository, &common)?;
    #[cfg(not(test))]
    if let Err(error) = register_catalog(&common, &selected.root) {
        let _ = writeln!(
            std::io::stderr().lock(),
            "telete: register activity queue {}: {error:#}",
            common.display()
        );
    }
    Ok(selected)
}

fn bind(project: &ProjectConfig, repository: &Path, common: &Path) -> Result<Paths> {
    // Serialize first admission across all linked worktrees and configs. The
    // complete runtime is published before its immutable shared binding.
    let directory = metadata_directory(common);
    let _selection = paths::lock(&directory.join("queue.lock"), true)?;
    if let Some(binding) = binding(common)? {
        return shared_runtime(project, repository, common, &binding, true);
    }
    let selected = runtime(project, &project.state, repository, common, true, true)?;
    store::atomic_json(
        &directory.join("queue.json"),
        &Binding {
            version: 1,
            common_git_dir: common.to_path_buf(),
            state: selected.root.clone(),
        },
    )?;
    Ok(selected)
}

pub(crate) fn create_worktree(project: &ProjectConfig, target: &Path) -> Result<Value> {
    let discovery = Paths::discovery(project.state.clone());
    let repository = git::repository(&discovery, &project.repo)?;
    let commit = git::commit(&discovery, &repository, "HEAD")?;
    ensure!(
        !target.as_os_str().is_empty(),
        "worktree destination is empty"
    );
    let target = workflow::normalized_absolute(target, &std::env::current_dir()?);
    ensure!(
        target.to_str().is_some(),
        "worktree destination must be UTF-8"
    );
    match fs::symlink_metadata(&target) {
        Ok(_) => anyhow::bail!("worktree destination already exists: {}", target.display()),
        Err(error) if error.kind() == ErrorKind::NotFound => (),
        Err(error) => return Err(error.into()),
    }
    let branch = target
        .file_name()
        .and_then(|name| name.to_str())
        .context("worktree destination has no branch name")?;
    git::add_development_worktree(&discovery, &repository, &target, branch, &commit)?;
    Ok(json!({"path":target,"branch":branch,"commit":commit}))
}

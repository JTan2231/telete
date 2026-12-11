//! Configured project commands, frozen with each submission.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};

use crate::model::CommitId;
use crate::process::{CommandSpec, ProcessResult};

pub(crate) const DEFAULT_WAKE_TIMEOUT: u64 = 30;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct WorkflowCommand {
    pub program: PathBuf,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub timeout_seconds: Option<u64>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

impl WorkflowCommand {
    fn validate(&self, stage: &str) -> Result<()> {
        ensure!(
            !self.program.as_os_str().is_empty(),
            "{stage} program is empty"
        );
        ensure!(
            self.program
                .components()
                .all(|part| matches!(part, Component::RootDir | Component::Normal(_)))
                && self
                    .program
                    .as_os_str()
                    .as_encoded_bytes()
                    .split(|byte| *byte == b'/')
                    .enumerate()
                    .all(|(index, part)| (index == 0 && self.program.is_absolute())
                        || (!part.is_empty() && part != b"." && part != b"..")),
            "{stage} program must be an absolute or normalized repository-relative path"
        );
        ensure!(
            self.timeout_seconds != Some(0),
            "{stage} timeout_seconds must be positive"
        );
        ensure!(
            !self.program.as_os_str().as_encoded_bytes().contains(&0)
                && self.args.iter().all(|arg| !arg.contains('\0')),
            "{stage} program and arguments must not contain NUL"
        );
        for (name, value) in &self.env {
            let mut bytes = name.bytes();
            ensure!(
                bytes
                    .next()
                    .is_some_and(|byte| byte.is_ascii_alphabetic() || byte == b'_')
                    && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_'),
                "{stage} has an invalid environment name: {name}"
            );
            ensure!(
                !name.starts_with("TELETE_"),
                "{stage} cannot override reserved environment: {name}"
            );
            ensure!(
                !value.contains('\0'),
                "{stage} environment value contains NUL: {name}"
            );
        }
        Ok(())
    }

    pub(crate) fn program(&self, checkout: &Path) -> PathBuf {
        if self.program.is_absolute() {
            self.program.clone()
        } else {
            checkout.join(&self.program)
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(from = "StageCommandFile")]
pub(crate) struct StageCommand {
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    inputs: Option<Vec<String>>,
    #[serde(flatten)]
    command: WorkflowCommand,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StageCommandFile {
    id: Option<String>,
    #[serde(default, deserialize_with = "deserialize_inputs")]
    inputs: Option<Vec<String>>,
    program: PathBuf,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    timeout_seconds: Option<u64>,
    #[serde(default)]
    env: BTreeMap<String, String>,
}

fn deserialize_inputs<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Vec<String>>, D::Error> {
    Vec::deserialize(deserializer).map(Some)
}

impl From<StageCommandFile> for StageCommand {
    fn from(file: StageCommandFile) -> Self {
        Self {
            id: file.id,
            inputs: file.inputs,
            command: WorkflowCommand {
                program: file.program,
                args: file.args,
                timeout_seconds: file.timeout_seconds,
                env: file.env,
            },
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub(crate) enum StageCommands {
    Single(StageCommand),
    List(Vec<StageCommand>),
}

impl StageCommands {
    fn commands(&self) -> &[StageCommand] {
        match self {
            Self::Single(command) => std::slice::from_ref(command),
            Self::List(commands) => commands,
        }
    }

    fn single(&self) -> Option<&WorkflowCommand> {
        match self {
            Self::Single(command) => Some(&command.command),
            Self::List(_) => None,
        }
    }

    #[cfg(test)]
    pub(crate) fn single_mut(&mut self) -> &mut WorkflowCommand {
        match self {
            Self::Single(command) => &mut command.command,
            Self::List(_) => panic!("expected a single test command"),
        }
    }

    pub(crate) fn is_list(&self) -> bool {
        matches!(self, Self::List(_))
    }

    pub(crate) fn is_legacy(&self) -> bool {
        matches!(self, Self::Single(command) if command.id.is_none() && command.inputs.is_none())
    }

    pub(crate) fn has_inputs(&self) -> bool {
        self.commands()
            .iter()
            .any(|command| command.inputs.is_some())
    }

    pub(crate) fn entry(&self, index: usize) -> Option<(&WorkflowCommand, Option<&str>)> {
        self.commands()
            .get(index)
            .map(|command| (&command.command, command.id.as_deref()))
    }

    pub(crate) fn selected(&self, changes: &[Vec<u8>]) -> Vec<usize> {
        self.commands()
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| {
                let matched = entry.inputs.as_ref().is_none_or(|inputs| {
                    inputs
                        .iter()
                        .any(|input| changes.iter().any(|path| matches_input(input, path)))
                });
                matched.then_some(index)
            })
            .collect()
    }

    fn validate(&self, stage: &str) -> Result<()> {
        ensure!(
            !self.commands().is_empty(),
            "{stage} requires at least one command"
        );
        let mut ids = BTreeSet::new();
        for entry in self.commands() {
            ensure!(
                !self.is_list() || entry.id.is_some(),
                "{stage} commands require an id"
            );
            if let Some(id) = entry.id.as_deref() {
                ensure!(
                    valid_command_id(id),
                    "{stage} has an invalid command id: {id}"
                );
                ensure!(ids.insert(id), "{stage} has a duplicate command id: {id}");
            }
            entry.command.validate(stage)?;
            if let Some(inputs) = &entry.inputs {
                ensure!(
                    !inputs.is_empty(),
                    "{stage} command inputs must not be empty"
                );
                for input in inputs {
                    ensure!(
                        valid_input(input),
                        "{stage} has an invalid input pattern: {input:?}"
                    );
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
impl From<WorkflowCommand> for StageCommands {
    fn from(command: WorkflowCommand) -> Self {
        Self::Single(StageCommand {
            id: None,
            inputs: None,
            command,
        })
    }
}

fn valid_command_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id.as_bytes()[0].is_ascii_alphanumeric()
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

fn valid_input(input: &str) -> bool {
    input
        .strip_suffix('/')
        .unwrap_or(input)
        .split('/')
        .all(|part| {
            !part.is_empty()
                && !matches!(part, "." | "..")
                && !part.contains('\0')
                && (part == "**" || !part.contains("**"))
        })
}

fn matches_input(input: &str, path: &[u8]) -> bool {
    let (pattern, directory) = input
        .strip_suffix('/')
        .map_or((input, false), |prefix| (prefix, true));
    let components: Vec<_> = path.split(|byte| *byte == b'/').collect();
    let mut prefixes = vec![false; components.len() + 1];
    prefixes[0] = true;
    for part in pattern.split('/') {
        if part == "**" {
            // A recursive wildcard can consume zero components or extend any
            // prefix that matched before it by one or more components.
            for end in 1..prefixes.len() {
                prefixes[end] |= prefixes[end - 1];
            }
        } else {
            for end in (1..prefixes.len()).rev() {
                prefixes[end] =
                    prefixes[end - 1] && matches_component(part.as_bytes(), components[end - 1]);
            }
            prefixes[0] = false;
        }
    }
    if directory {
        prefixes[..components.len()].contains(&true)
    } else {
        prefixes[components.len()]
    }
}

fn matches_component(mut pattern: &[u8], path: &[u8]) -> bool {
    let Some(star) = pattern.iter().position(|byte| *byte == b'*') else {
        return pattern == path;
    };
    let Some(path) = path.strip_prefix(&pattern[..star]) else {
        return false;
    };
    pattern = &pattern[star + 1..];
    let Some(last_star) = pattern.iter().rposition(|byte| *byte == b'*') else {
        return path.ends_with(pattern);
    };
    let Some(mut path) = path.strip_suffix(&pattern[last_star + 1..]) else {
        return false;
    };
    for part in pattern[..last_star]
        .split(|byte| *byte == b'*')
        .filter(|part| !part.is_empty())
    {
        let Some(start) = path.windows(part.len()).position(|window| window == part) else {
            return false;
        };
        path = &path[start + part.len()..];
    }
    true
}

fn empty_parameters() -> serde_json::Value {
    serde_json::json!({})
}

fn default_max_auto_repairs() -> u32 {
    1
}

#[allow(clippy::trivially_copy_pass_by_ref)] // Serde passes the field by reference.
fn is_default_max_auto_repairs(limit: &u32) -> bool {
    *limit == default_max_auto_repairs()
}

pub(crate) fn default_wake_interval_seconds() -> u64 {
    180
}

#[allow(clippy::trivially_copy_pass_by_ref)] // Serde passes the field by reference.
fn is_default_wake_interval_seconds(interval: &u64) -> bool {
    *interval == default_wake_interval_seconds()
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct BatchConfig {
    pub target: String,
    pub base: String,
    pub compose: WorkflowCommand,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge_repair: Option<WorkflowCommand>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check: Option<StageCommands>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repair: Option<WorkflowCommand>,
    #[serde(
        default = "default_max_auto_repairs",
        skip_serializing_if = "is_default_max_auto_repairs"
    )]
    pub max_auto_repairs: u32,
}

impl BatchConfig {
    fn validate(&self) -> Result<()> {
        ensure!(
            !self.target.is_empty()
                && self.target.len() <= 128
                && self.target.as_bytes()[0].is_ascii_alphanumeric()
                && self
                    .target
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')),
            "batch target must be a slug of 1 to 128 ASCII letters, digits, hyphens, or underscores, starting with a letter or digit"
        );
        ensure!(
            !self.base.is_empty() && !self.base.contains('\0'),
            "batch base must be a nonempty Git revision without NUL"
        );
        self.compose.validate("compose")?;
        if let Some(command) = &self.merge_repair {
            command.validate("merge_repair")?;
        }
        if let Some(command) = &self.check {
            command.validate("batch.check")?;
        }
        if let Some(command) = &self.repair {
            ensure!(self.check.is_some(), "batch.repair requires batch.check");
            command.validate("batch.repair")?;
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum IntegrationMode {
    #[default]
    Automatic,
    Manual,
    Off,
}

fn default_integration_branch() -> String {
    "main".into()
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct IntegrationConfig {
    #[serde(default = "default_integration_branch")]
    pub branch: String,
    #[serde(default)]
    pub mode: IntegrationMode,
}

impl Default for IntegrationConfig {
    fn default() -> Self {
        Self {
            branch: default_integration_branch(),
            mode: IntegrationMode::default(),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Workflow {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fix: Option<WorkflowCommand>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub amend_fix: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub analyze: Option<StageCommands>,
    pub check: StageCommands,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub change_base: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repair: Option<WorkflowCommand>,
    #[serde(
        default = "default_max_auto_repairs",
        skip_serializing_if = "is_default_max_auto_repairs"
    )]
    pub max_auto_repairs: u32,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub amend_repair: bool,
    #[serde(default)]
    pub prepare: Option<WorkflowCommand>,
    #[serde(default)]
    pub deploy: Option<WorkflowCommand>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wake: Option<WorkflowCommand>,
    #[serde(
        default = "default_wake_interval_seconds",
        skip_serializing_if = "is_default_wake_interval_seconds"
    )]
    pub wake_interval_seconds: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch: Option<BatchConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub integration: Option<IntegrationConfig>,
    #[serde(default = "empty_parameters")]
    pub parameters: serde_json::Value,
}

impl Workflow {
    pub(crate) fn combined_release(&self) -> bool {
        self.batch
            .as_ref()
            .is_some_and(|batch| batch.check.is_some())
    }

    pub(crate) fn integration(&self) -> Option<&IntegrationConfig> {
        self.integration
            .as_ref()
            .filter(|config| config.mode != IntegrationMode::Off)
    }

    pub(crate) fn stage_commands(&self, stage: &str) -> Option<&StageCommands> {
        match stage {
            "analyze" => self.analyze.as_ref(),
            "check" => Some(&self.check),
            "release_check" => self.batch.as_ref().and_then(|batch| batch.check.as_ref()),
            _ => None,
        }
    }

    pub(crate) fn has_individual_inputs(&self) -> bool {
        self.check.has_inputs() || self.analyze.as_ref().is_some_and(StageCommands::has_inputs)
    }

    pub(crate) fn command(&self, stage: &str) -> Result<&WorkflowCommand> {
        match stage {
            "fix" => self.fix.as_ref().context("automatic fixes not selected"),
            "analyze" | "check" | "release_check" => self
                .stage_commands(stage)
                .and_then(StageCommands::single)
                .with_context(|| format!("{stage} has no single command")),
            "repair" => self
                .repair
                .as_ref()
                .context("automatic repair not selected"),
            "compose" => self
                .batch
                .as_ref()
                .map(|batch| &batch.compose)
                .context("release batching not selected"),
            "merge_repair" => self
                .batch
                .as_ref()
                .and_then(|batch| batch.merge_repair.as_ref())
                .context("merge repair not selected"),
            "release_repair" => self
                .batch
                .as_ref()
                .and_then(|batch| batch.repair.as_ref())
                .context("release repair not selected"),
            "prepare" => self.prepare.as_ref().context("preparation not selected"),
            "deploy" => self.deploy.as_ref().context("deployment not selected"),
            _ => bail!("unknown workflow stage"),
        }
    }

    pub(crate) fn validate(&self) -> Result<()> {
        ensure!(
            self.parameters.is_object(),
            "workflow parameters must be an object"
        );
        ensure!(
            self.change_base
                .as_deref()
                .is_none_or(|revision| !revision.is_empty() && !revision.contains('\0')),
            "change_base must be a nonempty Git revision without NUL"
        );
        if let Some(command) = &self.fix {
            command.validate("fix")?;
        }
        if let Some(command) = &self.analyze {
            command.validate("analyze")?;
        }
        self.check.validate("check")?;
        if let Some(command) = &self.repair {
            command.validate("repair")?;
        }
        if let Some(command) = &self.prepare {
            command.validate("prepare")?;
        }
        if let Some(command) = &self.deploy {
            command.validate("deploy")?;
        }
        ensure!(
            self.wake_interval_seconds > 0,
            "wake_interval_seconds must be positive"
        );
        if let Some(command) = &self.wake {
            command.validate("wake")?;
            ensure!(
                command.program.is_absolute(),
                "wake program must be an absolute path"
            );
        }
        if let Some(batch) = &self.batch {
            ensure!(self.deploy.is_some(), "batch requires deployment");
            batch.validate()?;
        }
        if let Some(integration) = self.integration() {
            ensure!(self.deploy.is_some(), "integration requires deployment");
            ensure!(
                !integration.branch.is_empty() && !integration.branch.contains('\0'),
                "integration branch must be a literal local Git branch name"
            );
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum QueueMode {
    #[default]
    Global,
    Repository,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ProjectConfig {
    pub repo: PathBuf,
    pub state: PathBuf,
    pub queue: QueueMode,
    pub workflow: Workflow,
}

#[derive(Deserialize)]
pub(crate) struct QueueSelection {
    pub repo: PathBuf,
    pub state: PathBuf,
    #[serde(default)]
    pub queue: QueueMode,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProjectFile {
    repo: PathBuf,
    state: PathBuf,
    #[serde(default)]
    queue: QueueMode,
    #[serde(default)]
    fix: Option<WorkflowCommand>,
    #[serde(default)]
    amend_fix: bool,
    #[serde(default)]
    analyze: Option<StageCommands>,
    check: StageCommands,
    #[serde(default)]
    change_base: Option<String>,
    #[serde(default)]
    repair: Option<WorkflowCommand>,
    #[serde(default = "default_max_auto_repairs")]
    max_auto_repairs: u32,
    #[serde(default)]
    amend_repair: bool,
    #[serde(default)]
    prepare: Option<WorkflowCommand>,
    #[serde(default)]
    deploy: Option<WorkflowCommand>,
    #[serde(default)]
    wake: Option<WorkflowCommand>,
    #[serde(default = "default_wake_interval_seconds")]
    wake_interval_seconds: u64,
    #[serde(default)]
    batch: Option<BatchConfig>,
    #[serde(default)]
    integration: Option<IntegrationConfig>,
    #[serde(default = "empty_parameters")]
    parameters: serde_json::Value,
}

pub(crate) fn normalized_absolute(path: &Path, directory: &Path) -> PathBuf {
    let joined = directory.join(path);
    let mut normalized = PathBuf::new();
    for component in joined.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            component => normalized.push(component.as_os_str()),
        }
    }
    normalized
}

fn read_config_file<T: serde::de::DeserializeOwned>(path: &Path) -> Result<(PathBuf, T)> {
    ensure!(!path.as_os_str().is_empty(), "config path is empty");
    let path = normalized_absolute(path, &std::env::current_dir()?);
    let file = serde_json::from_slice(
        &std::fs::read(&path).with_context(|| format!("read config {}", path.display()))?,
    )
    .with_context(|| format!("decode config {}", path.display()))?;
    Ok((path, file))
}

fn select_paths(path: &Path, repo: &Path, state: &Path) -> Result<(PathBuf, PathBuf)> {
    ensure!(!repo.as_os_str().is_empty(), "config repo path is empty");
    ensure!(!state.as_os_str().is_empty(), "config state path is empty");
    let directory = path.parent().context("config has no parent directory")?;
    Ok((
        normalized_absolute(repo, directory),
        normalized_absolute(state, directory),
    ))
}

pub(crate) fn read_queue_selection(path: &Path) -> Result<QueueSelection> {
    let (path, mut selection) = read_config_file::<QueueSelection>(path)?;
    (selection.repo, selection.state) = select_paths(&path, &selection.repo, &selection.state)?;
    Ok(selection)
}

pub(crate) fn read(path: &Path) -> Result<ProjectConfig> {
    let (path, file) = read_config_file::<ProjectFile>(path)?;
    let (repo, state) = select_paths(&path, &file.repo, &file.state)?;
    // Only a newly selected project gets the default. A retained workflow with
    // no integration field predates branch publication and keeps its semantics.
    let integration = file
        .integration
        .or_else(|| file.deploy.as_ref().map(|_| IntegrationConfig::default()))
        .filter(|config| config.mode != IntegrationMode::Off);
    let workflow = Workflow {
        fix: file.fix,
        amend_fix: file.amend_fix,
        analyze: file.analyze,
        check: file.check,
        change_base: file.change_base,
        repair: file.repair,
        max_auto_repairs: file.max_auto_repairs,
        amend_repair: file.amend_repair,
        prepare: file.prepare,
        deploy: file.deploy,
        wake: file.wake.map(|mut command| {
            command.timeout_seconds.get_or_insert(DEFAULT_WAKE_TIMEOUT);
            command
        }),
        wake_interval_seconds: file.wake_interval_seconds,
        batch: file.batch,
        integration,
        parameters: file.parameters,
    };
    workflow.validate()?;
    Ok(ProjectConfig {
        repo,
        state,
        queue: file.queue,
        workflow,
    })
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StageRun {
    pub stage: String,
    pub commit: CommitId,
    pub operation: String,
    pub command: CommandSpec,
    pub result: ProcessResult,
    pub stamp: u64,
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use serde_json::json;

    fn workflow(value: serde_json::Value) -> Workflow {
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn commands_keep_literal_arguments_and_allow_project_environment() -> Result<()> {
        let workflow = workflow(json!({
            "check":{"program":"scripts/check","args":["one two", "$(touch /tmp/no)", "", "--x=y"],
                "env":{"HOME":"/project/home","CARGO_TARGET_DIR":"/project/target","PATH":"relative:/bin"}},
            "prepare":{"program":"scripts/prepare"},
            "deploy":{"program":"scripts/deploy"}
        }));
        workflow.validate()?;
        assert_eq!(workflow.parameters, json!({}));
        assert_eq!(
            workflow.command("check")?.args,
            ["one two", "$(touch /tmp/no)", "", "--x=y"]
        );
        assert_eq!(
            workflow.command("check")?.program(Path::new("/checkout")),
            Path::new("/checkout/scripts/check")
        );
        assert!(workflow.deploy.is_some());
        Ok(())
    }

    #[test]
    fn deployment_does_not_require_preparation() -> Result<()> {
        workflow(json!({"check":{"program":"check"},"deploy":{"program":"deploy"}})).validate()
    }

    #[test]
    fn scoped_commands_select_in_order_once_per_matching_entry() -> Result<()> {
        let selected = workflow(json!({
            "change_base":"refs/heads/trunk",
            "analyze":{"program":"ci/analyze", "inputs":["frontend/**/*.swift", "backend/"]},
            "check":[
                {"id":"backend", "program":"ci/backend", "inputs":["backend/"]},
                {"id":"frontend", "program":"ci/frontend", "inputs":["frontend/**/*.swift"]},
                {"id":"always", "program":"ci/always"}
            ]
        }));
        selected.validate()?;
        assert!(selected.has_individual_inputs());
        let analyze = selected.analyze.as_ref().context("analyze commands")?;
        assert!(!analyze.is_legacy());
        assert!(!analyze.is_list());
        let paths = [b"frontend/Ui.swift".to_vec(), b"backend/\xff.go".to_vec()];
        assert_eq!(analyze.selected(&paths), [0]);
        assert_eq!(selected.check.selected(&paths), [0, 1, 2]);
        let paths = [
            b"frontend/nested/Ui.swift".to_vec(),
            b"backend-aux/api.go".to_vec(),
        ];
        assert_eq!(selected.check.selected(&paths), [1, 2]);
        let paths = [b"frontend/nested/Ui.SWIFT".to_vec(), b"backend".to_vec()];
        assert_eq!(selected.check.selected(&paths), [2]);
        assert!(analyze.selected(&[]).is_empty());
        assert_eq!(
            serde_json::from_value::<Workflow>(serde_json::to_value(&selected)?)?,
            selected
        );
        let old = workflow(json!({"check":{"program":"check"}}));
        assert!(old.check.is_legacy());
        assert_eq!(
            serde_json::to_value(old.check)?,
            serde_json::to_value(WorkflowCommand {
                program: "check".into(),
                args: Vec::new(),
                timeout_seconds: None,
                env: BTreeMap::new(),
            })?
        );
        Ok(())
    }

    #[test]
    fn invalid_command_lists_and_inputs_are_rejected() {
        for check in [
            json!([]),
            json!([{"program":"ci/check"}]),
            json!([{"id":"x", "program":"ci/check"}, {"id":"x", "program":"ci/other"}]),
            json!({"program":"ci/check", "inputs":[]}),
            json!({"program":"ci/check", "inputs":["../backend/"]}),
            json!({"program":"ci/check", "inputs":["/frontend/*.swift"]}),
            json!({"program":"ci/check", "inputs":["backend/a**z"]}),
        ] {
            assert!(workflow(json!({"check":check})).validate().is_err());
        }
        for check in [
            json!({"program":"ci/check", "unknown":true}),
            json!({"program":"ci/check", "inputs":null}),
        ] {
            assert!(serde_json::from_value::<Workflow>(json!({"check":check})).is_err());
        }
    }

    #[test]
    fn project_freezes_wake_settings_and_rejects_unknown_notify() -> Result<()> {
        let directory = crate::test_support::tempdir()?;
        let path = directory.path().join("telete.json");
        let mut value = json!({
            "repo": ".", "state": ".telete",
            "check": {"program": "check"},
            "wake": {"program": "/bin/true"},
        });
        std::fs::write(&path, serde_json::to_vec(&value)?)?;
        let defaults = read(&path)?.workflow;
        assert_eq!(defaults.wake_interval_seconds, 180);
        assert_eq!(defaults.wake.unwrap().timeout_seconds, Some(30));

        value["wake_interval_seconds"] = json!(12);
        value["wake"]["timeout_seconds"] = json!(7);
        std::fs::write(&path, serde_json::to_vec(&value)?)?;
        let selected = read(&path)?.workflow;
        assert_eq!(selected.wake_interval_seconds, 12);
        assert_eq!(selected.wake.as_ref().unwrap().timeout_seconds, Some(7));
        assert_eq!(
            serde_json::from_value::<Workflow>(serde_json::to_value(&selected)?)?,
            selected
        );

        value.as_object_mut().unwrap().remove("wake");
        value["notify"] = json!({"program": "/bin/true"});
        std::fs::write(&path, serde_json::to_vec(&value)?)?;
        let error = read(&path).unwrap_err();
        assert!(format!("{error:#}").contains("unknown field `notify`"));
        Ok(())
    }

    #[test]
    fn wake_validates_its_settings_and_allows_automatic_repair() -> Result<()> {
        let value = json!({
            "check": {"program": "check"},
            "analyze": {"program": "analyze"},
            "repair": {"program": "repair"},
            "wake": {"program": "/bin/true"},
            "deploy": {"program": "deploy"},
            "batch": {
                "target": "production", "base": "main",
                "compose": {"program": "compose"},
                "check": {"program": "release-check"},
                "repair": {"program": "release-repair"},
                "merge_repair": {"program": "merge-repair"},
            },
        });
        workflow(value.clone()).validate()?;

        let mut invalid = value.clone();
        invalid["wake_interval_seconds"] = json!(0);
        let error = workflow(invalid).validate().unwrap_err();
        assert!(
            error
                .to_string()
                .contains("wake_interval_seconds must be positive")
        );

        let mut invalid = value;
        invalid["wake"]["program"] = json!("wake");
        let error = workflow(invalid).validate().unwrap_err();
        assert!(
            error
                .to_string()
                .contains("wake program must be an absolute path")
        );
        Ok(())
    }

    #[test]
    fn project_defaults_integration_for_new_deployments_only() -> Result<()> {
        let directory = crate::test_support::tempdir()?;
        let config = directory.path().join("telete.json");
        let mut value = json!({
            "repo": ".", "state": ".telete",
            "check": {"program": "check"},
            "deploy": {"program": "deploy"},
        });
        std::fs::write(&config, serde_json::to_vec(&value)?)?;
        assert_eq!(
            read(&config)?.workflow.integration(),
            Some(&IntegrationConfig::default())
        );
        assert!(
            workflow(json!({
                "check": {"program": "check"},
                "deploy": {"program": "deploy"},
            }))
            .integration()
            .is_none()
        );

        value["integration"] = json!({"mode": "manual", "branch": "release/main"});
        std::fs::write(&config, serde_json::to_vec(&value)?)?;
        assert_eq!(
            read(&config)?.workflow.integration(),
            Some(&IntegrationConfig {
                branch: "release/main".into(),
                mode: IntegrationMode::Manual,
            })
        );

        value["integration"] = json!({"mode": "off"});
        std::fs::write(&config, serde_json::to_vec(&value)?)?;
        assert!(read(&config)?.workflow.integration().is_none());

        value.as_object_mut().unwrap().remove("integration");
        value.as_object_mut().unwrap().remove("deploy");
        std::fs::write(&config, serde_json::to_vec(&value)?)?;
        assert!(read(&config)?.workflow.integration().is_none());
        Ok(())
    }

    #[test]
    fn batching_requires_deployment_and_validates_its_command_and_identity() -> Result<()> {
        let value = json!({
            "check": {"program": "check"},
            "deploy": {"program": "deploy"},
            "batch": {
                "target": "production-mac_1",
                "base": "refs/heads/main",
                "compose": {"program": "ci/compose"},
            },
        });
        let selected = workflow(value.clone());
        selected.validate()?;
        assert_eq!(selected.batch.as_ref().unwrap().max_auto_repairs, 1);
        assert!(
            serde_json::to_value(&selected)?["batch"]
                .get("max_auto_repairs")
                .is_none()
        );
        assert_eq!(
            selected.command("compose")?.program,
            Path::new("ci/compose")
        );
        for target in ["", "-release", "prod/release", "prod release", ".", "é"] {
            let mut invalid = value.clone();
            invalid["batch"]["target"] = json!(target);
            assert!(workflow(invalid).validate().is_err(), "{target}");
        }
        let mut invalid = value.clone();
        invalid["batch"]["target"] = json!("a".repeat(129));
        assert!(workflow(invalid).validate().is_err());
        for base in ["", "\0"] {
            let mut invalid = value.clone();
            invalid["batch"]["base"] = json!(base);
            assert!(workflow(invalid).validate().is_err());
        }
        let mut invalid = value.clone();
        invalid["deploy"] = serde_json::Value::Null;
        assert!(workflow(invalid).validate().is_err());
        for command in [
            json!({"program": "../compose"}),
            json!({"program": "compose", "env": {"TELETE_CONTEXT": "elsewhere"}}),
            json!({"program": "compose", "timeout_seconds": 0}),
        ] {
            let mut invalid = value.clone();
            invalid["batch"]["compose"] = command;
            assert!(workflow(invalid).validate().is_err());
        }
        let mut invalid = value.clone();
        invalid["batch"]["unknown"] = json!(true);
        assert!(serde_json::from_value::<Workflow>(invalid).is_err());
        Ok(())
    }

    #[test]
    fn project_config_reads_repair_amend_and_batch_selection() -> Result<()> {
        let directory = crate::test_support::tempdir()?;
        let path = directory.path().join("telete.json");
        std::fs::write(
            &path,
            serde_json::to_vec(&json!({
                "repo": ".", "state": ".telete",
                "amend_fix": true,
                "check": {"program": "check"},
                "repair": {"program": "repair"},
                "max_auto_repairs": 0,
                "amend_repair": true,
                "deploy": {"program": "deploy"},
                "batch": {
                    "target": "production", "base": "main",
                    "compose": {"program": "compose"},
                    "check": {"program": "release-check"},
                    "repair": {"program": "release-repair"},
                    "max_auto_repairs": 3,
                },
            }))?,
        )?;
        let project = read(&path)?;
        assert!(project.workflow.amend_fix);
        assert!(project.workflow.amend_repair);
        assert_eq!(project.workflow.max_auto_repairs, 0);
        assert_eq!(
            serde_json::from_value::<Workflow>(serde_json::to_value(&project.workflow)?)?,
            project.workflow
        );
        assert_eq!(
            project.workflow.command("repair")?.program,
            Path::new("repair")
        );
        let batch = project.workflow.batch.context("selected batch")?;
        assert_eq!(batch.target, "production");
        assert_eq!(batch.base, "main");
        assert_eq!(batch.compose.program, Path::new("compose"));
        assert_eq!(batch.max_auto_repairs, 3);
        Ok(())
    }

    #[test]
    fn repair_limits_reject_invalid_values() {
        for limit in [
            json!(-1),
            json!(1.5),
            json!("2"),
            json!(null),
            json!(4_294_967_296_u64),
        ] {
            let check = json!({"program": "check"});
            assert!(
                serde_json::from_value::<Workflow>(json!({
                    "check": check,
                    "max_auto_repairs": limit,
                }))
                .is_err()
            );
            assert!(
                serde_json::from_value::<BatchConfig>(json!({
                    "target": "production",
                    "base": "main",
                    "compose": {"program": "compose"},
                    "max_auto_repairs": limit,
                }))
                .is_err()
            );
        }
    }

    #[test]
    fn ambiguous_paths_invalid_environment_and_zero_timeout_are_rejected() {
        for program in [
            "",
            ".",
            "./check",
            "../check",
            "scripts/../check",
            "scripts//check",
            "scripts/./check",
            "check/",
        ] {
            assert!(
                workflow(json!({"check":{"program":program}}))
                    .validate()
                    .is_err(),
                "{program}"
            );
        }
        for command in [
            json!({"program":"check","timeout_seconds":0}),
            json!({"program":"check","args":["\u{0}"]}),
            json!({"program":"check","env":{"TELETE_CONTEXT":"elsewhere"}}),
            json!({"program":"check","env":{"BAD=NAME":"value"}}),
            json!({"program":"check","env":{"1BAD":"value"}}),
            json!({"program":"check","env":{"VALID":"\u{0}"}}),
        ] {
            assert!(workflow(json!({"check":command})).validate().is_err());
        }
    }

    #[test]
    fn config_paths_are_relative_to_config_and_old_fields_are_rejected() -> Result<()> {
        let directory = crate::test_support::tempdir()?;
        let config_dir = directory.path().join("config");
        std::fs::create_dir(&config_dir)?;
        let path = config_dir.join("telete.json");
        std::fs::write(
            &path,
            r#"{"repo":"..","state":"../.telete","check":{"program":"check"}}"#,
        )?;
        let project = read(&path)?;
        assert_eq!(project.repo, directory.path());
        assert_eq!(project.state, directory.path().join(".telete"));
        assert!(!project.workflow.amend_fix);
        assert!(!project.workflow.amend_repair);
        assert_eq!(project.workflow.max_auto_repairs, 1);
        let retained = serde_json::to_value(&project.workflow)?;
        assert!(retained.get("amend_fix").is_none());
        assert!(retained.get("amend_repair").is_none());
        assert!(retained.get("max_auto_repairs").is_none());
        assert_eq!(
            serde_json::from_value::<Workflow>(retained)?,
            project.workflow
        );
        for value in [
            json!({"check":{"program":"check"}}),
            json!({"repo":"..","state":"../.telete","check":{"program":"check"},"integrate":true}),
            json!({"repo":"..","state":"../.telete","check":{"program":"check"},"accept":true}),
            json!({"repo":"..","state":"../.telete","check":{"program":"check"},"amend_fix":"true"}),
            json!({"repo":"..","state":"../.telete","check":{"program":"check"},"amend_repair":null}),
            json!({"repo":"..","state":"../.telete","check":{"program":"check"},"unknown":true}),
        ] {
            std::fs::write(&path, serde_json::to_vec(&value)?)?;
            assert!(read(&path).is_err());
        }
        Ok(())
    }
}

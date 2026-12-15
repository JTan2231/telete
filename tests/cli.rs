use std::cell::Cell;
use std::collections::BTreeSet;
use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::rc::Rc;
use std::time::{Duration, Instant};

use fs2::FileExt;
use git2::{Oid, Repository};
use serde_json::{Value, json};
use tempfile::TempDir;

#[path = "cli/activity.rs"]
mod activity;
#[path = "support/cli_child.rs"]
mod cli_child;
#[path = "cli/operations.rs"]
mod operations;
#[path = "cli/path_scoped.rs"]
mod path_scoped;
#[path = "cli/recovery.rs"]
mod recovery;
#[path = "cli/releases.rs"]
mod releases;
#[path = "../src/scenario_process.rs"]
mod scenario_process;
#[path = "cli/scheduling.rs"]
mod scheduling;
use cli_child::{bounded_output, spawn};
#[path = "support/mod.rs"]
mod test_support;
#[path = "cli/wakes.rs"]
mod wakes;

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

struct Scenario {
    directory: Option<TempDir>,
    projects: Cell<usize>,
}

impl Scenario {
    fn new() -> TestResult<Rc<Self>> {
        let directory = test_support::tempdir()?;
        scenario_process::initialize(directory.path())?;
        Ok(Rc::new(Self {
            directory: Some(directory),
            projects: Cell::new(0),
        }))
    }

    fn root(&self) -> &Path {
        self.directory.as_ref().expect("live scenario").path()
    }

    fn project(self: &Rc<Self>) -> TestResult<Project> {
        let index = self.projects.get();
        self.projects.set(index + 1);
        let root = self.root().join(format!("project-{index}"));
        fs::create_dir(&root)?;
        let repo = root.join("repo");
        let commit = repository(&repo, "project source")?;
        let state = root.join("state");
        fs::write(
            root.join("telete.json"),
            r#"{"repo":"repo","state":"state","queue":"repository","check":{"program":"/usr/bin/true"}}"#,
        )?;
        Ok(Project {
            scenario: self.clone(),
            root,
            repo,
            state,
            commit,
        })
    }
}

impl Drop for Scenario {
    fn drop(&mut self) {
        let Some(directory) = self.directory.take() else {
            return;
        };
        let cleanup = match scenario_process::stop(directory.path()) {
            Ok(()) => directory.close().map_err(anyhow::Error::from),
            Err(error) => {
                let root = directory.keep();
                Err(error.context(format!("stop fixture processes in {}", root.display())))
            }
        };
        if let Err(error) = cleanup {
            if std::thread::panicking() {
                eprintln!("scenario cleanup failed: {error:#}");
            } else {
                panic!("scenario cleanup failed: {error:#}");
            }
        }
    }
}

struct Project {
    scenario: Rc<Scenario>,
    root: PathBuf,
    repo: PathBuf,
    state: PathBuf,
    commit: String,
}

impl Project {
    fn new() -> TestResult<Self> {
        Scenario::new()?.project()
    }

    fn command(&self, args: &[&str]) -> Command {
        self.configured_command(&self.root, Path::new("telete.json"), args)
    }

    fn cli_command(&self, directory: &Path) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_telete"));
        command
            .env("TELETE_TEST_ROOT", self.scenario.root())
            .current_dir(directory);
        command
    }

    fn configured_command(&self, directory: &Path, config: &Path, args: &[&str]) -> Command {
        let mut command = self.cli_command(directory);
        command.args(["--json", "--config"]).arg(config).args(args);
        command
    }
}

fn repository(path: &Path, content: &str) -> TestResult<String> {
    let repo = test_support::init(path)?;
    fs::write(path.join("source.txt"), content)?;
    Ok(test_support::record(&repo, &["source.txt"], "source")?.to_string())
}

fn commit(repo: &Path, revision: &str) -> TestResult<String> {
    Ok(test_support::commit(repo, revision)?.to_string())
}

fn assert_no_submission_refs(path: &Path) -> TestResult {
    let repo = Repository::open(path)?;
    assert!(repo.references_glob("refs/telete/jobs/*")?.next().is_none());
    Ok(())
}

fn create_branch(path: &Path, name: &str) -> TestResult {
    test_support::branch(path, name, "HEAD")?;
    test_support::switch(path, name)?;
    Ok(())
}

fn remove_branch(path: &Path, name: &str) -> TestResult {
    Repository::open(path)?
        .find_branch(name, git2::BranchType::Local)?
        .delete()?;
    Ok(())
}

fn assert_contains(path: &Path, ancestor: &str, revision: &str) -> TestResult {
    let repo = Repository::open(path)?;
    assert!(test_support::contains(
        &repo,
        Oid::from_str(ancestor)?,
        Oid::from_str(revision)?
    )?);
    Ok(())
}

fn successful(output: Output) -> TestResult<String> {
    if !output.status.success() {
        return Err(format!(
            "command failed ({}): {}{}",
            output.status,
            String::from_utf8_lossy(&output.stderr),
            String::from_utf8_lossy(&output.stdout)
        )
        .into());
    }
    Ok(String::from_utf8(output.stdout)?)
}

fn checked(command: Command) -> TestResult<String> {
    successful(bounded_output(spawn(command)?)?)
}

fn job_id(value: &str) -> TestResult<&str> {
    value
        .split_once("\"id\":\"")
        .and_then(|(_, remainder)| remainder.split_once('"'))
        .map(|(id, _)| id)
        .ok_or_else(|| format!("submission has no job ID: {value}").into())
}

fn checked_json(command: Command) -> TestResult<Value> {
    Ok(serde_json::from_str(&checked(command)?)?)
}

fn write_worktree_config(worktree: &Path) -> TestResult<PathBuf> {
    let config = worktree.join("telete.json");
    fs::write(
        &config,
        serde_json::to_vec(&json!({
            "repo": ".", "state": ".telete", "queue": "repository",
            "check": {"program": "/usr/bin/true"}
        }))?,
    )?;
    Ok(config)
}

fn commit_source(worktree: &Path, source: &str) -> TestResult<String> {
    commit_file(worktree, "source.txt", source)
}

fn commit_file(worktree: &Path, file: &str, source: &str) -> TestResult<String> {
    fs::write(worktree.join(file), source)?;
    let repo = Repository::open(worktree)?;
    Ok(test_support::record(&repo, &[file], source)?.to_string())
}

fn finish_jobs(project: &Project, directory: &Path, config: &Path, ids: &[String]) -> TestResult {
    for id in ids {
        let result = checked_json(project.configured_command(directory, config, &["wait", id]))?;
        assert_eq!(result["observation"], "terminal");
        assert_eq!(result["job"]["phase"], "succeeded");
    }
    Ok(())
}

fn wait_for_worker_ownership(state: &Path, expected: bool) -> TestResult {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        let owned = match fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(state.join("supervisor.lock"))
        {
            Ok(lock) => match lock.try_lock_exclusive() {
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => true,
                Err(error) => return Err(error.into()),
                Ok(()) => {
                    FileExt::unlock(&lock)?;
                    false
                }
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(error) => return Err(error.into()),
        };
        if owned == expected {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    Err(format!("worker ownership did not become {expected}").into())
}

fn wait_for_file(path: &Path) -> TestResult {
    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline {
        if path.exists() {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    Err(format!("file was not created: {}", path.display()).into())
}

fn wait_for_worker_pid(state: &Path, previous: Option<i32>) -> TestResult<i32> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Ok(bytes) = fs::read(state.join("worker.json"))
            && let Ok(value) = serde_json::from_slice::<Value>(&bytes)
            && let Some(pid) = value["worker_pid"].as_i64()
        {
            let pid = i32::try_from(pid)?;
            if Some(pid) != previous {
                return Ok(pid);
            }
        }
        if Instant::now() >= deadline {
            return Err("supervisor did not identify a new running worker".into());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn gated_workflow(project: &Project) -> TestResult {
    fs::write(
        project.root.join("telete.json"),
        serde_json::to_vec(&json!({
            "repo": "repo", "state": "state", "queue": "repository", "check": {
                "program": "/bin/sh",
                "args": ["-c", "set -eu; printf 'started\\n' >> \"$STARTED\"; while [ ! -e \"$RELEASE\" ]; do sleep 0.05; done; printf finished > \"$FINISHED\""],
                "env": {
                    "STARTED": project.root.join("started"),
                    "RELEASE": project.root.join("release"),
                    "FINISHED": project.root.join("finished")
                },
                "timeout_seconds": 15
            }
        }))?,
    )?;
    Ok(())
}

#[test]
fn scenario_cli_requires_a_valid_root_before_mutating() -> TestResult {
    let project = Project::new()?;
    for root in [None, Some(project.root.join("missing"))] {
        let mut command = project.command(&["submit"]);
        if let Some(root) = root {
            command.env("TELETE_TEST_ROOT", root);
        } else {
            command.env_remove("TELETE_TEST_ROOT");
        }
        let output = bounded_output(spawn(command)?)?;
        assert_eq!(output.status.code(), Some(1));
        assert!(std::str::from_utf8(&output.stderr)?.contains("TELETE_TEST_ROOT"));
        assert!(!project.state.exists());
        assert!(!project.repo.join(".git/telete").exists());
    }
    Ok(())
}

#[test]
fn scenario_unwind_stops_processes_after_the_config_and_state_move() -> TestResult {
    use rustix::process::{Pid, test_kill_process, test_kill_process_group};

    let project = Project::new()?;
    let root = project.scenario.root().to_path_buf();
    let started = project.root.join("started");
    fs::write(
        project.root.join("telete.json"),
        serde_json::to_vec(&json!({
            "repo": "repo", "state": "state", "queue": "repository", "check": {
                "program": "/bin/sh", "args": ["-c", "printf '%s %s' \"$$\" \"$PPID\" > \"$STARTED.tmp\"; mv \"$STARTED.tmp\" \"$STARTED\"; exec /bin/sleep 30"],
                "env": {"STARTED": started}
            }
        }))?,
    )?;
    checked(project.command(&["submit"]))?;
    wait_for_file(&started)?;
    let worker =
        Pid::from_raw(wait_for_worker_pid(&project.state, None)?).ok_or("invalid worker")?;
    let pids = fs::read_to_string(started)?;
    let (group, executor) = pids.split_once(' ').ok_or("missing process identities")?;
    let group = Pid::from_raw(group.parse()?).ok_or("invalid command group")?;
    let executor = Pid::from_raw(executor.parse()?).ok_or("invalid executor")?;
    assert!(test_kill_process(worker).is_ok());
    assert!(test_kill_process_group(group).is_ok());
    assert!(test_kill_process(executor).is_ok());

    fs::rename(
        project.root.join("telete.json"),
        project.root.join("moved.json"),
    )?;
    fs::rename(&project.state, project.root.join("moved-state"))?;
    let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        let _project = project;
        std::panic::resume_unwind(Box::new("fixture unwind"));
    }));
    assert!(unwound.is_err());
    assert!(!root.exists());
    // The OS may take a moment to reap orphaned processes after they stop.
    let deadline = Instant::now() + Duration::from_secs(5);
    while test_kill_process(worker).is_ok()
        || test_kill_process(executor).is_ok()
        || test_kill_process_group(group).is_ok()
    {
        assert!(
            Instant::now() < deadline,
            "fixture process survived teardown"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}

#[test]
fn status_reports_queue_mode_without_initializing_repository_state() -> TestResult {
    let project = Project::new()?;
    let repository_status = checked_json(project.command(&["status"]))?;
    assert_eq!(repository_status["queue_mode"], "repository");

    let config = project.root.join("default.json");
    fs::write(
        &config,
        r#"{"repo":"repo","state":"state","check":{"program":"/usr/bin/true"}}"#,
    )?;
    let global_status =
        checked_json(project.configured_command(&project.root, &config, &["status"]))?;
    assert_eq!(global_status["queue_mode"], "global");
    assert!(!project.state.exists());
    assert!(!project.repo.join(".git/telete").exists());
    Ok(())
}

#[test]
fn cold_project_runs_head_and_keeps_only_success_marker() -> TestResult {
    let project = Project::new()?;
    let status = checked(project.command(&["status"]))?;
    assert!(status.contains("\"queue\":[]"));
    assert!(!project.state.exists());

    let submitted = checked(project.command(&["submit"]))?;
    let id = job_id(&submitted)?;
    assert!(submitted.contains(&format!("\"commit\":\"{}\"", project.commit)));
    assert!(submitted.contains("\"phase\":\"queued\""));

    let result = checked(project.command(&["wait", id]))?;
    assert!(result.contains("\"observation\":\"terminal\""));
    assert!(result.contains("\"phase\":\"succeeded\""));
    wait_for_worker_ownership(&project.state, false)?;
    let result = checked(project.command(&["status", id]))?;
    assert!(!result.contains("\"commit\""));
    assert!(!result.contains("\"command\""));
    assert!(!project.state.join("jobs").join(id).exists());
    assert_eq!(fs::read_dir(project.state.join("jobs"))?.count(), 0);
    assert_no_submission_refs(&project.repo)?;
    assert!(Repository::open(&project.repo)?.worktrees()?.is_empty());
    assert_eq!(commit(&project.repo, "HEAD")?, project.commit);
    Ok(())
}

#[test]
fn configured_repository_wins_over_ambient_git_selectors() -> TestResult {
    let project = Project::new()?;
    let foreign = project.root.join("foreign");
    let foreign_commit = repository(&foreign, "foreign source")?;
    assert_ne!(project.commit, foreign_commit);
    let mut command = project.command(&["submit"]);
    command
        .env("GIT_DIR", foreign.join(".git"))
        .env("GIT_WORK_TREE", &foreign)
        .env("GIT_INDEX_FILE", foreign.join(".git/index"));
    let submitted = checked(command)?;
    assert!(submitted.contains(&format!("\"commit\":\"{}\"", project.commit)));
    assert!(!submitted.contains(&foreign_commit));
    assert_no_submission_refs(&foreign)?;
    checked(project.command(&["wait", job_id(&submitted)?]))?;
    wait_for_worker_ownership(&project.state, false)?;
    Ok(())
}

#[test]
fn concurrent_first_submissions_publish_one_complete_queue() -> TestResult {
    let project = Project::new()?;
    let children = (0..6)
        .map(|_| spawn(project.command(&["submit"])))
        .collect::<TestResult<Vec<_>>>()?;
    let mut ids = BTreeSet::new();
    for child in children {
        let submitted = successful(bounded_output(child)?)?;
        assert!(submitted.contains("\"phase\":\"queued\""));
        assert!(ids.insert(job_id(&submitted)?.to_owned()));
    }
    assert_eq!(ids.len(), 6);
    finish_jobs(
        &project,
        &project.root,
        &project.root.join("telete.json"),
        &ids.into_iter().collect::<Vec<_>>(),
    )?;
    wait_for_worker_ownership(&project.state, false)?;
    assert_no_submission_refs(&project.repo)?;
    Ok(())
}

fn batch_release_workflow(project: &Project) -> TestResult<Value> {
    let checked_sources = project.root.join("checked");
    let compositions = project.root.join("compositions");
    let prepared = project.root.join("prepared");
    let deployments = project.root.join("deployments");
    let test_executable = std::env::current_exe()?;
    let fixture_args = test_support::workflow_args();
    Ok(json!({
        "repo":"repo", "state":"state", "queue":"repository",
        "check": {
            "program":"/usr/bin/python3", "timeout_seconds":15,
            "args":["-c", r"import json,os; c=json.load(open(os.environ['TELETE_CONTEXT'])); open(os.environ['CHECKED'],'a').write(c['source']['commit']+'\n')"],
            "env":{"CHECKED":checked_sources}
        },
        "batch": {
            "target":"production", "base":project.commit,
            "compose": {
                "program":test_executable, "timeout_seconds":15,
                "args":fixture_args, "env":{"FIXTURE_ACTION":"compose", "COMPOSED":compositions}
            }
        },
        "prepare": {
            "program":"/usr/bin/python3", "timeout_seconds":15,
            "args":["-c", r"import json,os,pathlib; c=json.load(open(os.environ['TELETE_CONTEXT'])); pathlib.Path(os.environ['PREPARED']).write_text(c['source']['commit'])"],
            "env":{"PREPARED":prepared}
        },
        "deploy": {
            "program":test_executable, "timeout_seconds":15,
            "args":fixture_args,
            "env":{"FIXTURE_ACTION":"batch_deploy","DEPLOYED":deployments,"PREPARED":prepared,"DEVELOPMENT":project.root,"REPO":project.repo}
        }
    }))
}

#[test]
fn retry_starts_a_new_worker_for_a_settled_release() -> TestResult {
    let project = Project::new()?;
    let ready = project.root.join("allow-release");
    fs::write(
        project.root.join("telete.json"),
        serde_json::to_vec(&json!({
            "repo": "repo",
            "state": "state",
            "queue": "repository",
            "check": {"program": "/usr/bin/true"},
            "integration": {"mode": "off"},
            "deploy": {"program": "/usr/bin/true"},
            "batch": {
                "target": "production",
                "base": "main",
                "compose": {
                    "program": std::env::current_exe()?,
                    "args": test_support::workflow_args(),
                    "env": {"FIXTURE_ACTION":"compose","COMPOSED":project.root.join("composed.jsonl")}
                },
                "check": {"program": "/bin/test", "args": ["-f", ready.to_str().unwrap()]}
            }
        }))?,
    )?;
    let first = checked_json(project.command(&["submit"]))?;
    let original = first["id"].as_str().unwrap();
    let observed = bounded_output(spawn(project.command(&[
        "wait",
        original,
        "--timeout",
        "20",
    ]))?)?;
    assert_eq!(observed.status.code(), Some(1));
    let observed: Value = serde_json::from_slice(&observed.stdout)?;
    assert_eq!(
        observed["job"]["release"]["failure"]["stage"],
        "release_check"
    );
    assert_eq!(observed["job"]["release"]["next_action"], "retry");
    wait_for_worker_ownership(&project.state, false)?;

    fs::write(&ready, "")?;
    let retry = checked_json(project.command(&["retry", original]))?;
    assert_eq!(retry["retry_of"], original);
    let attempt = retry["id"].as_str().unwrap();
    let settled = checked_json(project.command(&["wait", attempt, "--timeout", "20"]))?;
    assert_eq!(settled["job"]["phase"], "succeeded");
    assert_eq!(settled["job"]["release"]["retry_of"], original);
    assert_eq!(checked_json(project.command(&["retry", original]))?, retry);
    wait_for_worker_ownership(&project.state, false)?;
    Ok(())
}

#[test]
fn background_worker_batches_divergent_changes_into_one_release_then_stops() -> TestResult {
    let project = Project::new()?;
    let checked_sources = project.root.join("checked");
    let compositions = project.root.join("compositions");
    let deployments = project.root.join("deployments");
    let mut workflow = batch_release_workflow(&project)?;
    fs::write(
        project.root.join("telete.json"),
        serde_json::to_vec(&workflow)?,
    )?;
    create_branch(&project.repo, "previous-release")?;
    let previous = commit_file(&project.repo, "previous.txt", "previous release")?;
    Repository::open(&project.repo)?.reference(
        "refs/telete/releases/targets/production",
        Oid::from_str(&previous)?,
        false,
        "seed fixture's previous release",
    )?;
    test_support::switch(&project.repo, "main")?;
    remove_branch(&project.repo, "previous-release")?;
    checked(project.command(&["pause"]))?;
    let mut commits = Vec::new();
    let mut ids = Vec::new();
    for name in ["change-a", "change-b"] {
        checked(project.command(&["worktree", name]))?;
        let worktree = project.root.join(name);
        let file = format!("{name}.txt");
        let commit = commit_file(&worktree, &file, name)?;
        let config = project.root.join(format!("{name}.json"));
        workflow["repo"] = json!(name);
        fs::write(&config, serde_json::to_vec(&workflow)?)?;
        let submitted = checked_json(project.configured_command(&worktree, &config, &["submit"]))?;
        commits.push(commit);
        ids.push(submitted["id"].as_str().ok_or("missing job ID")?.to_owned());
    }
    let paused = checked_json(project.command(&["status"]))?;
    assert_eq!(paused["queue"].as_array().ok_or("missing queue")?.len(), 2);
    wait_for_worker_ownership(&project.state, true)?;
    assert!(!checked_sources.exists());
    checked(project.command(&["resume"]))?;
    let first = checked_json(project.command(&["wait", &ids[0]]))?;
    let second = checked_json(project.command(&["wait", &ids[1]]))?;
    for result in [&first, &second] {
        assert_eq!(result["observation"], "terminal");
        assert_eq!(result["job"]["phase"], "succeeded");
        assert_eq!(result["job"]["release_id"], ids[0]);
    }
    assert_eq!(first["job"]["resulting_commit"], commits[0]);
    assert_eq!(second["job"]["resulting_commit"], commits[1]);
    assert_eq!(
        first["job"]["release_commit"],
        second["job"]["release_commit"]
    );
    let release = first["job"]["release_commit"]
        .as_str()
        .ok_or("missing release source")?;
    assert_eq!(first["job"]["merged_commit"], release);
    assert_eq!(second["job"]["merged_commit"], release);
    assert_eq!(
        fs::read_to_string(checked_sources)?
            .lines()
            .collect::<Vec<_>>(),
        commits
    );
    assert_eq!(fs::read_to_string(compositions)?.lines().count(), 1);
    assert_eq!(
        fs::read_to_string(deployments)?.lines().collect::<Vec<_>>(),
        vec![release]
    );
    for commit in commits.iter().chain([&previous]) {
        assert_contains(&project.repo, commit, release)?;
    }
    assert_eq!(
        commit(&project.repo, "refs/telete/releases/targets/production")?,
        release
    );
    wait_for_worker_ownership(&project.state, false)?;
    assert_eq!(fs::read_dir(project.state.join("jobs"))?.count(), 0);
    let settled = checked_json(project.command(&["status"]))?;
    assert_eq!(settled["waiting_release"], json!([]));
    assert_eq!(settled["queue"], json!([]));
    assert!(settled["active"].is_null());
    Ok(())
}

fn wait_for_prepared_merge(
    project: &Project,
    id: &str,
    previous: Option<&str>,
) -> TestResult<String> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let status = checked_json(project.command(&["status", id]))?;
        if status["phase"] == "waiting_merge"
            && let Some(candidate) = status["release_commit"].as_str()
            && Some(candidate) != previous
        {
            return Ok(candidate.to_owned());
        }
        assert!(
            Instant::now() < deadline,
            "did not wait for merge: {status}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn automatic_merge_can_retry_after_the_destination_is_clean() -> TestResult {
    let project = Project::new()?;
    create_branch(&project.repo, "feature")?;
    let checked_commit = commit_source(&project.repo, "checked source")?;
    test_support::switch(&project.repo, "main")?;
    fs::write(project.repo.join("source.txt"), "uncommitted main edits")?;
    let deployed = project.root.join("deployed");
    fs::write(
        project.root.join("telete.json"),
        serde_json::to_vec(&json!({
            "repo": "repo", "state": "state", "queue": "repository",
            "check": {"program": "/usr/bin/true"},
            "deploy": {"program": "/usr/bin/touch", "args": [deployed]}
        }))?,
    )?;
    let receipt = checked_json(project.command(&["submit", &checked_commit]))?;
    let id = receipt["id"].as_str().ok_or("missing job ID")?;
    let waiting = bounded_output(spawn(project.command(&["wait", id, "--timeout", "15"]))?)?;
    assert!(!waiting.status.success());
    let waiting: Value = serde_json::from_slice(&waiting.stdout)?;
    assert_eq!(waiting["job"]["phase"], "waiting_merge");
    assert!(waiting["job"]["last_error"].is_string());
    assert!(!deployed.exists());
    assert_eq!(commit(&project.repo, "HEAD")?, project.commit);
    assert_eq!(
        fs::read_to_string(project.repo.join("source.txt"))?,
        "uncommitted main edits"
    );

    fs::write(project.repo.join("source.txt"), "project source")?;
    checked(project.command(&["merge", id]))?;
    let result = checked_json(project.command(&["wait", id]))?;
    assert!(deployed.exists());
    assert_eq!(
        result["job"]["merged_commit"],
        waiting["job"]["release_commit"]
    );
    assert_eq!(commit(&project.repo, "HEAD")?, checked_commit);
    wait_for_worker_ownership(&project.state, false)?;
    Ok(())
}

#[test]
fn manual_merge_waits_for_the_current_candidate_and_preserves_new_work() -> TestResult {
    let project = Project::new()?;
    checked(project.command(&["worktree", "manual-change"]))?;
    let worktree = project.root.join("manual-change");
    let submitted_commit = commit_source(&worktree, "checked source")?;
    let config = project.root.join("manual.json");
    let prepared = project.root.join("prepared");
    let deployment = project.root.join("attempted-deployment");
    let test_executable = std::env::current_exe()?;
    let fixture_args = test_support::workflow_args();
    fs::write(
        &config,
        serde_json::to_vec(&json!({
            "repo": "manual-change", "state": "state", "queue": "repository",
            "check": {"program": "/usr/bin/true"},
            "integration": {"mode": "manual", "branch": "main"},
            "prepare": {
                "program": test_executable,
                "args": fixture_args,
                "env": {"FIXTURE_ACTION": "prepare_head", "PREPARED": prepared}
            },
            "deploy": {
                "program": test_executable,
                "args": fixture_args,
                "env": {"FIXTURE_ACTION": "deploy_head_failure", "REPO": project.repo, "DEPLOYMENT": deployment}
            }
        }))?,
    )?;
    let receipt = checked_json(project.configured_command(&worktree, &config, &["submit"]))?;
    let id = receipt["id"].as_str().ok_or("missing job ID")?;
    let first = wait_for_prepared_merge(&project, id, None)?;
    assert!(!deployment.exists());
    assert_eq!(commit(&project.repo, "HEAD")?, project.commit);
    fs::write(worktree.join("source.txt"), "new uncommitted work")?;
    let moved_main = commit_file(&project.repo, "other.txt", "another change to main")?;

    checked(project.command(&["merge", id]))?;
    let second = wait_for_prepared_merge(&project, id, Some(&first))?;
    assert_eq!(
        fs::read_to_string(prepared)?,
        format!("{first}\n{second}\n")
    );
    assert_contains(&project.repo, &moved_main, &second)?;
    assert!(!deployment.exists());

    checked(project.command(&["merge", id]))?;
    let result = bounded_output(spawn(project.command(&["wait", id]))?)?;
    assert!(!result.status.success());
    let result: Value = serde_json::from_slice(&result.stdout)?;
    assert_eq!(result["job"]["phase"], "failed");
    assert_eq!(result["job"]["stopped_phase"], "deploying");
    assert_eq!(result["job"]["merged_commit"], second);
    let main = commit(&project.repo, "HEAD")?;
    assert_eq!(fs::read_to_string(&deployment)?.trim(), main);
    assert_eq!(main, second);
    assert_contains(&project.repo, &submitted_commit, &main)?;
    assert_eq!(
        fs::read_to_string(project.repo.join("source.txt"))?,
        "checked source"
    );
    assert_eq!(
        fs::read_to_string(worktree.join("source.txt"))?,
        "new uncommitted work"
    );
    assert_eq!(commit(&worktree, "HEAD")?, submitted_commit);
    wait_for_worker_ownership(&project.state, false)?;
    Ok(())
}

#[test]
fn worktree_uses_configured_head_and_resolves_destination_from_invocation() -> TestResult {
    let project = Project::new()?;
    let invocation = project.root.join("invocation");
    let foreign_commit = repository(&invocation, "ambient repository")?;
    assert_ne!(foreign_commit, project.commit);
    fs::write(project.repo.join("source.txt"), "uncommitted caller change")?;
    let destination = invocation.join("feature-a");
    // Exercise flags after the subcommand, as in the documented invocation.
    let mut command = project.cli_command(&invocation);
    command
        .args(["worktree", "feature-a", "--json", "--config"])
        .arg(project.root.join("telete.json"));
    let result = checked_json(command)?;
    assert_eq!(result["path"], json!(destination));
    assert_eq!(result["branch"], "feature-a");
    assert_eq!(result["commit"], project.commit);
    assert!(result.get("state").is_none());
    assert!(result.get("state_root").is_none());
    assert!(!project.state.exists());
    assert!(!project.repo.join(".git/telete").exists());
    assert_eq!(commit(&destination, "HEAD")?, project.commit);
    assert_eq!(
        Repository::open(&destination)?.head()?.shorthand()?,
        "feature-a"
    );
    assert_eq!(
        fs::read_to_string(destination.join("source.txt"))?,
        "project source"
    );
    assert_eq!(
        fs::read_to_string(project.repo.join("source.txt"))?,
        "uncommitted caller change"
    );
    assert_eq!(commit(&invocation, "HEAD")?, foreign_commit);

    let occupied = project.root.join("occupied");
    fs::create_dir(&occupied)?;
    fs::write(occupied.join("keep"), "user file")?;
    let output = bounded_output(spawn(project.command(&["worktree", "occupied"]))?)?;
    assert!(!output.status.success());
    assert_eq!(fs::read_to_string(occupied.join("keep"))?, "user file");
    test_support::branch(&project.repo, "existing-branch", "HEAD")?;
    let output = bounded_output(spawn(project.command(&["worktree", "existing-branch"]))?)?;
    assert!(!output.status.success());
    assert!(!project.root.join("existing-branch").exists());
    assert_eq!(commit(&project.repo, "existing-branch")?, project.commit);
    Ok(())
}

#[test]
fn worktrees_share_order_controls_and_frozen_workflows() -> TestResult {
    let project = Project::new()?;
    checked(project.command(&["pause"]))?;
    let audit = project.root.join("audit");
    let mut configs = Vec::new();
    let mut submissions = Vec::new();
    let mut expected_lines = Vec::new();
    let mut contexts = Vec::new();
    for name in ["feature-a", "feature-b", "feature-c"] {
        checked(project.command(&["worktree", name]))?;
        let worktree = project.root.join(name);
        let commit = commit_source(&worktree, name)?;
        let config = write_worktree_config(&worktree)?;
        let mut workflow = json!({
            "repo": ".", "state": ".telete", "queue": "repository",
            "parameters": {"feature": name}, "integration": {"mode": "off"}
        });
        for stage in ["check", "prepare", "deploy"] {
            let output = project.root.join(format!("{name}-{stage}-context.json"));
            workflow[stage] = json!({
                "program": "/bin/sh",
                "args": ["-c", "set -eu; printf '%s:%s:%s\\n' \"$1\" \"$FROZEN_STAGE\" \"$(cat source.txt)\" >> \"$AUDIT\"; cp \"$TELETE_CONTEXT\" \"$CONTEXT_OUTPUT\"", "telete-test", name],
                "env": {"FROZEN_STAGE": stage, "AUDIT": audit, "CONTEXT_OUTPUT": output},
                "timeout_seconds": 10
            });
            expected_lines.push(format!("{name}:{stage}:{name}"));
            contexts.push((output, name, stage, commit.clone()));
        }
        fs::write(&config, serde_json::to_vec(&workflow)?)?;
        let submitted = checked_json(project.configured_command(&worktree, &config, &["submit"]))?;
        assert_eq!(submitted["commit"], commit);
        assert_eq!(submitted["state_root"], json!(project.state));
        submissions.push(submitted);
        // Neither later configuration nor checkout edits may replace an accepted job.
        fs::write(worktree.join("source.txt"), "dirty after submission")?;
        fs::write(
            &config,
            serde_json::to_vec(&json!({
                "repo": ".", "state": ".telete", "queue": "repository",
                "check": {"program": "/usr/bin/false"},
                "parameters": {"feature": "changed"}
            }))?,
        )?;
        configs.push((worktree, config));
    }
    let ids = submissions
        .iter()
        .map(|value| {
            value["id"]
                .as_str()
                .map(str::to_owned)
                .ok_or("missing job ID")
        })
        .collect::<Result<Vec<_>, _>>()?;
    for ((worktree, config), expected) in configs.iter().zip([1, 2, 3]) {
        let status = checked_json(project.configured_command(worktree, config, &["status"]))?;
        assert_eq!(status["state_root"], json!(project.state));
        assert_eq!(status["queue"].as_array().ok_or("missing queue")?.len(), 3);
        assert_eq!(submissions[expected - 1]["sequence"], expected);
        for (queued, id) in status["queue"]
            .as_array()
            .ok_or("missing queue")?
            .iter()
            .zip(&ids)
        {
            assert_eq!(queued["id"], *id);
        }
        assert!(!worktree.join(".telete").exists());
    }

    let member = |index: usize, args: &[&str]| {
        project.configured_command(&configs[index].0, &configs[index].1, args)
    };
    let paused = checked_json(member(1, &["status"]))?;
    assert_eq!(paused["paused"], true);
    wait_for_worker_ownership(&project.state, true)?;
    assert!(!audit.exists());
    checked(member(1, &["maintenance", "hold", "--owner", "test"]))?;
    checked(member(2, &["resume"]))?;
    let held = checked_json(project.command(&["maintenance", "status"]))?;
    assert_eq!(held["held"], true);
    assert_eq!(held["owners"], json!(["test"]));
    let waiting = checked_json(project.command(&["status"]))?;
    assert!(waiting["active"].is_null());
    assert!(!audit.exists());
    checked(project.command(&["maintenance", "release", "--owner", "test"]))?;
    finish_jobs(&project, &configs[2].0, &configs[2].1, &ids)?;
    wait_for_worker_ownership(&project.state, false)?;
    assert_eq!(
        fs::read_to_string(audit)?.lines().collect::<Vec<_>>(),
        expected_lines
    );
    for (file, name, stage, commit) in contexts {
        let context: Value = serde_json::from_slice(&fs::read(file)?)?;
        assert_eq!(context["parameters"], json!({"feature": name}));
        assert_eq!(context["stage"], stage);
        assert_eq!(context["source"]["commit"], commit);
    }
    for (worktree, _) in configs {
        assert!(!worktree.join(".telete").exists());
    }
    Ok(())
}

#[test]
fn nested_and_manual_worktrees_share_accepted_source_after_submitter_removal() -> TestResult {
    let project = Project::new()?;
    checked(project.command(&["pause"]))?;
    checked(project.command(&["worktree", "child"]))?;
    let child = project.root.join("child");
    let child_config = write_worktree_config(&child)?;
    let selected = commit_source(&child, "child committed source")?;
    let nested = checked_json(project.configured_command(
        &child,
        &child_config,
        &["worktree", "../nested"],
    ))?;
    assert_eq!(nested["commit"], selected);
    assert!(nested.get("state_root").is_none());
    let nested_path = project.root.join("nested");
    let nested_config = write_worktree_config(&nested_path)?;
    let manual = project.root.join("manual");
    test_support::worktree(&project.repo, "manual", &manual, &project.commit)?;
    let manual_config = write_worktree_config(&manual)?;
    let original = checked_json(project.configured_command(
        &child,
        &project.root.join("telete.json"),
        &["submit"],
    ))?;
    assert_eq!(original["commit"], project.commit);
    let original_id = original["id"].as_str().ok_or("missing job ID")?.to_owned();
    let submitted = checked_json(project.configured_command(&child, &child_config, &["submit"]))?;
    let id = submitted["id"].as_str().ok_or("missing job ID")?.to_owned();
    assert_eq!(submitted["commit"], selected);
    test_support::remove_worktree(&project.repo, &child)?;
    remove_branch(&project.repo, "child")?;
    assert!(!child.exists());
    for (directory, config) in [(&manual, &manual_config), (&nested_path, &nested_config)] {
        let status = checked_json(project.configured_command(directory, config, &["status", &id]))?;
        assert_eq!(status["state_root"], json!(project.state));
        assert_eq!(status["commit"], selected);
        assert!(!directory.join(".telete").exists());
    }
    checked(project.configured_command(&manual, &manual_config, &["resume"]))?;
    finish_jobs(&project, &manual, &manual_config, &[original_id, id])?;
    wait_for_worker_ownership(&project.state, false)?;
    assert_eq!(commit(&nested_path, "HEAD")?, selected);
    Ok(())
}

#[test]
fn first_queue_mutation_binds_the_runtime_for_all_worktrees() -> TestResult {
    let project = Project::new()?;
    let manual = project.root.join("independent");
    test_support::worktree(&project.repo, "independent", &manual, &project.commit)?;
    let config = write_worktree_config(&manual)?;
    checked_json(project.configured_command(&manual, &config, &["status"]))?;
    assert!(!manual.join(".telete").exists());
    assert!(!project.repo.join(".git/telete").exists());
    checked(project.command(&["worktree", "bound-child"]))?;
    assert!(!project.state.exists());
    assert!(!project.repo.join(".git/telete").exists());
    checked(project.configured_command(&manual, &config, &["pause"]))?;
    let selected_state = manual.join(".telete");
    let binding: Value =
        serde_json::from_slice(&fs::read(project.repo.join(".git/telete/queue.json"))?)?;
    assert_eq!(binding["state"], json!(selected_state));
    let submitted = checked_json(project.command(&["submit"]))?;
    let id = submitted["id"].as_str().ok_or("missing job ID")?;
    assert_eq!(submitted["state_root"], json!(selected_state));
    let shared = checked_json(project.command(&["status"]))?;
    assert_eq!(shared["queue"][0]["id"], id);
    assert!(!project.state.exists());
    checked(project.command(&["resume"]))?;
    checked(project.configured_command(&manual, &config, &["wait", id]))?;
    wait_for_worker_ownership(&selected_state, false)?;
    Ok(())
}

#[test]
fn shared_binding_failures_never_fall_back_to_a_local_runtime() -> TestResult {
    let project = Project::new()?;
    checked(project.command(&["pause"]))?;
    checked(project.command(&["worktree", "child"]))?;
    let child = project.root.join("child");
    let config = write_worktree_config(&child)?;
    let binding = project.repo.join(".git/telete/queue.json");
    let saved_binding = fs::read(&binding)?;
    let saved_runtime = project.root.join("saved-runtime");
    fs::rename(&project.state, &saved_runtime)?;
    for operation in ["status", "submit"] {
        let output = bounded_output(spawn(project.configured_command(
            &child,
            &config,
            &[operation],
        ))?)?;
        assert!(
            !output.status.success(),
            "missing shared runtime was accepted"
        );
        assert!(!project.state.exists());
        assert!(!child.join(".telete").exists());
        assert_eq!(fs::read(&binding)?, saved_binding);
    }
    fs::rename(&saved_runtime, &project.state)?;

    let valid: Value = serde_json::from_slice(&saved_binding)?;
    let mut wrong_version = valid.clone();
    wrong_version["version"] = json!(99);
    let mut wrong_repository = valid.clone();
    wrong_repository["common_git_dir"] = json!(project.root.join("foreign.git"));
    let mut relative_state = valid;
    relative_state["state"] = json!("relative-state");
    for (index, contents) in [
        b"invalid JSON".to_vec(),
        serde_json::to_vec(&wrong_version)?,
        serde_json::to_vec(&wrong_repository)?,
        serde_json::to_vec(&relative_state)?,
    ]
    .into_iter()
    .enumerate()
    {
        fs::write(&binding, &contents)?;
        for operation in ["status", "submit"] {
            let output = bounded_output(spawn(project.configured_command(
                &child,
                &config,
                &[operation],
            ))?)?;
            assert!(
                !output.status.success(),
                "invalid shared binding was accepted"
            );
            assert!(!child.join(".telete").exists());
            assert_eq!(fs::read(&binding)?, contents);
        }
        let name = format!("unaffected-child-{index}");
        checked(project.command(&["worktree", &name]))?;
        assert!(project.root.join(name).is_dir());
        assert_eq!(fs::read(&binding)?, contents);
    }
    fs::write(&binding, saved_binding)?;
    let status = checked_json(project.configured_command(&child, &config, &["status"]))?;
    assert_eq!(status["state_root"], json!(project.state));
    assert!(
        status["queue"]
            .as_array()
            .ok_or("missing queue")?
            .is_empty()
    );
    Ok(())
}

#[test]
fn worktree_creation_ignores_running_workers_and_queue_locks() -> TestResult {
    let project = Project::new()?;
    checked(project.command(&["pause"]))?;
    let submitted = checked(project.command(&["submit"]))?;
    let id = job_id(&submitted)?;
    wait_for_worker_ownership(&project.state, true)?;
    let selection = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(project.repo.join(".git/telete/queue.lock"))?;
    selection.try_lock_exclusive()?;
    checked(project.command(&["worktree", "child"]))?;
    let child = project.root.join("child");
    let config = write_worktree_config(&child)?;
    let result =
        checked_json(project.configured_command(&child, &config, &["worktree", "../sibling"]))?;
    assert!(result.get("state_root").is_none());
    assert!(project.root.join("sibling").is_dir());
    assert!(!child.join(".telete").exists());
    FileExt::unlock(&selection)?;
    checked(project.command(&["cancel", id]))?;
    wait_for_worker_ownership(&project.state, false)?;
    Ok(())
}

#[test]
fn git_creation_failure_preserves_existing_git_lock_without_queue_state() -> TestResult {
    let project = Project::new()?;
    let git_lock = project.repo.join(".git/refs/heads/blocked.lock");
    fs::write(&git_lock, "another Git operation owns this lock")?;
    let output = bounded_output(spawn(project.command(&["worktree", "blocked"]))?)?;
    assert!(!output.status.success());
    assert_eq!(
        fs::read_to_string(&git_lock)?,
        "another Git operation owns this lock"
    );
    assert!(!project.root.join("blocked").exists());
    let binding = project.repo.join(".git/telete/queue.json");
    assert!(!binding.exists());
    assert!(!project.state.exists());
    let status = checked_json(project.command(&["status"]))?;
    assert_eq!(status["state_root"], json!(project.state));
    assert!(
        status["queue"]
            .as_array()
            .ok_or("missing queue")?
            .is_empty()
    );
    fs::remove_file(git_lock)?;
    checked_json(project.command(&["worktree", "blocked"]))?;
    assert!(!binding.exists());
    assert!(!project.state.exists());
    Ok(())
}

#[test]
fn default_submission_returns_before_background_work_finishes() -> TestResult {
    let project = Project::new()?;
    gated_workflow(&project)?;
    let receipt = checked(project.command(&["submit"]))?;
    let id = job_id(&receipt)?;
    wait_for_file(&project.root.join("started"))?;
    assert!(!project.root.join("finished").exists());
    fs::write(project.root.join("release"), "continue")?;
    checked(project.command(&["wait", id]))?;
    assert!(project.root.join("finished").exists());
    wait_for_worker_ownership(&project.state, false)?;
    Ok(())
}

#[test]
fn follow_prints_the_submission_receipt_and_final_observation() -> TestResult {
    let project = Project::new()?;
    let output = checked(project.command(&["submit", "--follow"]))?;
    let values = output
        .lines()
        .map(serde_json::from_str::<Value>)
        .collect::<Result<Vec<_>, _>>()?;
    assert_eq!(values.len(), 2, "expected receipt and final observation");
    assert_eq!(values[0]["phase"], "queued");
    assert_eq!(values[0]["commit"], project.commit);
    assert_eq!(values[1]["observation"], "terminal");
    assert_eq!(values[1]["job"]["id"], values[0]["id"]);
    assert_eq!(values[1]["job"]["phase"], "succeeded");
    wait_for_worker_ownership(&project.state, false)?;
    Ok(())
}

#[test]
fn failed_and_cancelled_jobs_make_wait_unsuccessful() -> TestResult {
    let project = Project::new()?;
    fs::write(
        project.root.join("telete.json"),
        r#"{"repo":"repo","state":"state","queue":"repository","check":{"program":"/usr/bin/false"}}"#,
    )?;
    let receipt = checked(project.command(&["submit"]))?;
    let failed = bounded_output(spawn(project.command(&["wait", job_id(&receipt)?]))?)?;
    assert!(!failed.status.success());
    let observation: Value = serde_json::from_slice(&failed.stdout)?;
    assert_eq!(observation["observation"], "terminal");
    assert_eq!(observation["job"]["phase"], "failed");
    wait_for_worker_ownership(&project.state, false)?;

    checked(project.command(&["pause"]))?;
    let receipt = checked(project.command(&["submit"]))?;
    let id = job_id(&receipt)?;
    checked(project.command(&["cancel", id]))?;
    let cancelled = bounded_output(spawn(project.command(&["wait", id]))?)?;
    assert!(!cancelled.status.success());
    let observation: Value = serde_json::from_slice(&cancelled.stdout)?;
    assert_eq!(observation["job"]["phase"], "cancelled");
    wait_for_worker_ownership(&project.state, false)?;
    Ok(())
}

#[test]
fn optional_wait_timeout_leaves_the_job_queued() -> TestResult {
    let project = Project::new()?;
    checked(project.command(&["pause"]))?;
    let receipt = checked(project.command(&["submit"]))?;
    let id = job_id(&receipt)?;
    let observed = bounded_output(spawn(project.command(&["wait", id, "--timeout", "1"]))?)?;
    assert!(!observed.status.success());
    let observation: Value = serde_json::from_slice(&observed.stdout)?;
    assert_eq!(observation["observation"], "timeout");
    let status = checked_json(project.command(&["status", id]))?;
    assert_eq!(observation["job"]["workflow"], status["workflow"]);
    assert!(observation["job"]["workflow"]["check"].is_object());
    assert_eq!(status["phase"], "queued");
    assert_eq!(status["cancel_requested"], false);
    checked(project.command(&["resume"]))?;
    checked(project.command(&["wait", id]))?;
    wait_for_worker_ownership(&project.state, false)?;
    Ok(())
}

#[test]
fn interrupting_follow_or_wait_does_not_signal_or_cancel_the_job() -> TestResult {
    for follow in [true, false] {
        let project = Project::new()?;
        gated_workflow(&project)?;
        let receipt = if follow {
            None
        } else {
            Some(checked(project.command(&["submit"]))?)
        };
        let mut command = if let Some(receipt) = receipt.as_deref() {
            project.command(&["wait", job_id(receipt)?])
        } else {
            project.command(&["submit", "--follow"])
        };
        let ready = project.root.join("observer-ready");
        command.env("TELETE_TEST_OBSERVER_READY", &ready);
        let child = spawn(command)?;
        wait_for_file(&project.root.join("started"))?;
        wait_for_file(&ready)?;
        let foreground = child.pid();
        rustix::process::kill_process_group(foreground, rustix::process::Signal::INT)?;
        let output = bounded_output(child)?;
        // Release before asserting, so a failed assertion still lets cleanup
        // settle the independent command promptly.
        fs::write(project.root.join("release"), "continue")?;
        assert_eq!(output.status.code(), Some(130));
        let output = String::from_utf8(output.stdout)?;
        let id = job_id(receipt.as_deref().unwrap_or(&output))?;
        checked(project.command(&["wait", id]))?;
        assert_eq!(
            fs::read_to_string(project.root.join("finished"))?,
            "finished"
        );
        wait_for_worker_ownership(&project.state, false)?;
    }
    Ok(())
}

#[test]
fn supervisor_replaces_a_worker_while_queued_work_is_paused() -> TestResult {
    let project = Project::new()?;
    checked(project.command(&["pause"]))?;
    let receipt = checked(project.command(&["submit"]))?;
    let id = job_id(&receipt)?;
    wait_for_worker_ownership(&project.state, true)?;
    let record = project.state.join("worker.json");
    let previous = wait_for_worker_pid(&project.state, None)?;
    rustix::process::kill_process(
        rustix::process::Pid::from_raw(previous).ok_or("invalid worker PID")?,
        rustix::process::Signal::KILL,
    )?;
    wait_for_worker_pid(&project.state, Some(previous))?;
    assert_eq!(
        checked_json(project.command(&["status", id]))?["phase"],
        "queued"
    );
    checked(project.command(&["resume"]))?;
    checked(project.command(&["wait", id]))?;
    wait_for_worker_ownership(&project.state, false)?;
    assert!(!record.exists());
    Ok(())
}

#[test]
fn replacing_a_worker_preserves_the_running_command_without_replaying_it() -> TestResult {
    let project = Project::new()?;
    gated_workflow(&project)?;
    let receipt = checked(project.command(&["submit"]))?;
    let id = job_id(&receipt)?;
    wait_for_file(&project.root.join("started"))?;
    let previous = wait_for_worker_pid(&project.state, None)?;
    rustix::process::kill_process(
        rustix::process::Pid::from_raw(previous).ok_or("invalid worker PID")?,
        rustix::process::Signal::KILL,
    )?;
    wait_for_worker_pid(&project.state, Some(previous))?;
    assert!(!project.root.join("finished").exists());
    fs::write(project.root.join("release"), "continue")?;
    checked(project.command(&["wait", id]))?;
    assert_eq!(
        fs::read_to_string(project.root.join("finished"))?,
        "finished"
    );
    assert_eq!(
        fs::read_to_string(project.root.join("started"))?
            .lines()
            .count(),
        1,
        "replacement worker replayed an already admitted command"
    );
    wait_for_worker_ownership(&project.state, false)?;
    Ok(())
}

#[test]
fn startup_failure_keeps_the_accepted_job_and_reports_its_id() -> TestResult {
    let project = Project::new()?;
    gated_workflow(&project)?;
    checked(project.command(&["pause"]))?;
    let log = project.state.join("supervisor.log");
    fs::create_dir(&log)?;
    let output = bounded_output(spawn(project.command(&["submit"]))?)?;
    assert!(!output.status.success());
    let receipt: Value = serde_json::from_slice(&output.stdout)?;
    let id = receipt["id"].as_str().ok_or("missing accepted job ID")?;
    assert!(receipt["worker_error"].is_string());
    assert_eq!(receipt["phase"], "queued");
    assert_eq!(
        checked_json(project.command(&["status", id]))?["phase"],
        "queued"
    );
    assert!(!project.root.join("started").exists());
    fs::remove_dir(log)?;
    fs::write(project.root.join("release"), "continue")?;
    checked(project.command(&["resume"]))?;
    checked(project.command(&["wait", id]))?;
    assert_eq!(
        fs::read_to_string(project.root.join("started"))?
            .lines()
            .count(),
        1
    );
    wait_for_worker_ownership(&project.state, false)?;
    Ok(())
}

#[test]
fn worker_lifecycle_is_not_a_public_command() -> TestResult {
    let project = Project::new()?;
    for args in [&["worker"][..], &["worker", "--once"][..]] {
        let output = bounded_output(spawn(project.command(args))?)?;
        assert!(!output.status.success());
    }
    assert!(!project.state.exists());
    Ok(())
}

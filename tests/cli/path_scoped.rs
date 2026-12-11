use super::*;
use rustix::process::{Pid, Signal, kill_process};

fn configure(project: &Project, fields: Value) -> TestResult {
    let Value::Object(fields) = fields else {
        return Err("missing workflow fields".into());
    };
    let mut workflow = json!({"repo":"repo","state":"state","queue":"repository"});
    workflow
        .as_object_mut()
        .ok_or("missing workflow object")?
        .extend(fields);
    fs::write(
        project.root.join("telete.json"),
        serde_json::to_vec(&workflow)?,
    )?;
    Ok(())
}

fn add_file(project: &Project, path: &str, content: &str) -> TestResult<String> {
    if let Some(parent) = project.repo.join(path).parent() {
        fs::create_dir_all(parent)?;
    }
    commit_file(&project.repo, path, content)
}

fn recording_command(project: &Project, id: &str, inputs: &[&str], script: &str) -> Value {
    // The context is formatted JSON. Remove the formatting newlines for JSONL.
    let capture = r#"{ /usr/bin/tr -d '\n' < "$TELETE_CONTEXT"; printf '\n'; } >> "$AUDIT""#;
    let mut command = json!({
        "id": id,
        "program": "/bin/sh",
        "args": ["-ec", format!("{capture}\n{script}")],
        "env": {"AUDIT": project.root.join("commands.jsonl")}
    });
    if !inputs.is_empty() {
        command["inputs"] = json!(inputs);
    }
    command
}

fn contexts(project: &Project) -> TestResult<Vec<Value>> {
    let commands = fs::read_to_string(project.root.join("commands.jsonl"))?;
    Ok(commands
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()?)
}

fn command_ids(contexts: &[Value]) -> TestResult<Vec<&str>> {
    contexts
        .iter()
        .map(|context| {
            context["command_id"]
                .as_str()
                .ok_or_else(|| "missing command ID".into())
        })
        .collect()
}

fn submit(project: &Project, revision: &str) -> TestResult<String> {
    Ok(job_id(&checked(project.command(&["submit", revision]))?)?.to_owned())
}

fn wait(project: &Project, id: &str) -> TestResult {
    let settled = checked_json(project.command(&["wait", id]))?;
    assert_eq!(settled["job"]["phase"], "succeeded");
    Ok(())
}

#[test]
fn primary_branch_base_is_frozen_and_shared_analysis_runs_once() -> TestResult {
    let project = Project::new()?;
    create_branch(&project.repo, "feature")?;
    add_file(&project, "frontend/App.swift", "app\n")?;
    let tip = add_file(&project, "backend/service/main.go", "service\n")?;
    configure(
        &project,
        json!({
            "analyze": [
                recording_command(&project, "shared", &["frontend/**/*.swift", "backend/**/*.go"], ""),
                recording_command(&project, "docs", &["docs/"], "exit 17")
            ],
            "check": [
                recording_command(&project, "frontend", &["frontend/"], ""),
                recording_command(&project, "backend", &["backend/**/*.go"], "")
            ]
        }),
    )?;
    checked(project.command(&["pause"]))?;
    let job = submit(&project, &tip)?;
    Repository::open(&project.repo)?
        .find_reference("refs/heads/main")?
        .set_target(Oid::from_str(&tip)?, "advance main while the job waits")?;
    checked(project.command(&["resume"]))?;
    wait(&project, &job)?;

    let commands = contexts(&project)?;
    assert_eq!(command_ids(&commands)?, ["shared", "frontend", "backend"]);
    let analysis_output = &commands[0]["outputs"]["directory"];
    for check in &commands[1..] {
        assert_eq!(
            &check["inputs"]["analysis_outputs"]["shared"],
            analysis_output
        );
        assert_eq!(check["source"]["commit"], tip);
    }
    Ok(())
}

#[test]
fn explicit_comparison_base_skips_unmatched_checks_and_allows_preparation() -> TestResult {
    let project = Project::new()?;
    create_branch(&project.repo, "feature")?;
    let branch_point = add_file(&project, "frontend/App.swift", "app\n")?;
    test_support::branch(&project.repo, "comparison", &branch_point)?;
    let tip = add_file(&project, "docs/intro.md", "docs\n")?;
    let prepared = project.root.join("prepared");
    let proceed = project.root.join("proceed");
    configure(
        &project,
        json!({
            "change_base":"comparison",
            "check":{"program":"/usr/bin/false","inputs":["frontend/**/*.swift"]},
            "prepare":{
                "program":"/bin/sh",
                "args":["-ec", "touch \"$PREPARED\"; while [ ! -f \"$PROCEED\" ]; do sleep 0.05; done"],
                "env":{"PREPARED":prepared,"PROCEED":proceed},
                "timeout_seconds":10
            }
        }),
    )?;
    let job = submit(&project, &tip)?;
    wait_for_file(&prepared)?;
    let status = checked_json(project.command(&["status", &job]))?;
    fs::write(&proceed, "")?;
    let check = status["stages"]
        .as_array()
        .ok_or("missing stages")?
        .iter()
        .find(|stage| stage["stage"] == "check")
        .ok_or("missing check stage")?;
    assert_eq!(check["status"], "skipped");
    assert_eq!(check["base"], branch_point);
    assert_eq!(check["commands"], json!([]));
    wait(&project, &job)?;
    Ok(())
}

#[test]
fn failed_check_stops_the_attempt_and_remains_selected_after_its_input_is_restored() -> TestResult {
    let project = Project::new()?;
    add_file(&project, "payload.txt", "base\n")?;
    create_branch(&project.repo, "feature")?;
    let submitted = add_file(&project, "payload.txt", "broken\n")?;
    let verdict = r#"
if [ "$(cat payload.txt)" != base ]; then
    printf stdout
    printf stderr >&2
    exit 1
fi
"#;
    configure(
        &project,
        json!({
            "repair":{
                "program":std::env::current_exe()?,
                "args":test_support::workflow_args(),
                "env":{"FIXTURE_ACTION":"repair","ATTEMPTS":project.root.join("attempts"),
                    "DIAGNOSTICS":project.root.join("repair-input"),"REPLACEMENT":"base"}
            },
            "check":[
                recording_command(&project, "payload", &["payload.txt"], verdict),
                recording_command(&project, "last", &[], "[ \"$(cat payload.txt)\" = base ]")
            ]
        }),
    )?;
    let job = submit(&project, &submitted)?;
    wait(&project, &job)?;
    let commands = contexts(&project)?;
    assert_eq!(command_ids(&commands)?, ["payload", "payload", "last"]);
    assert_eq!(commands[0]["source"]["commit"], submitted);
    assert_ne!(commands[1]["source"]["commit"], submitted);
    assert_eq!(
        commands[1]["source"]["commit"],
        commands[2]["source"]["commit"]
    );
    Ok(())
}

#[test]
fn a_failed_check_can_accept_manual_repair_when_analysis_was_skipped() -> TestResult {
    let project = Project::new()?;
    create_branch(&project.repo, "feature")?;
    let submitted = add_file(&project, "payload.txt", "broken\n")?;
    configure(
        &project,
        json!({
            "analyze":{"program":"/usr/bin/false","inputs":["docs/"]},
            "check":recording_command(&project, "payload", &["payload.txt"],
                r#"test "$(cat payload.txt)" = repaired"#)
        }),
    )?;
    let job = submit(&project, &submitted)?;
    let stopped = bounded_output(spawn(project.command(&["wait", &job, "--timeout", "10"]))?)?;
    assert_eq!(stopped.status.code(), Some(1));
    let stopped: Value = serde_json::from_slice(&stopped.stdout)?;
    assert_eq!(stopped["job"]["phase"], "awaiting_repair");
    assert!(stopped["job"]["analyzed_commit"].is_null());

    let repaired = add_file(&project, "payload.txt", "repaired\n")?;
    let receipt = checked_json(project.command(&["repair", &job, &repaired]))?;
    assert_eq!(receipt["repaired_commit"], repaired);
    wait(&project, &job)?;
    assert_eq!(command_ids(&contexts(&project)?)?, ["payload", "payload"]);
    Ok(())
}

#[test]
fn same_tree_manual_repair_starts_a_new_check_attempt() -> TestResult {
    let project = Project::new()?;
    create_branch(&project.repo, "feature")?;
    let submitted = add_file(&project, "payload.txt", "source\n")?;
    let ready = project.root.join("ready");
    let mut gated = recording_command(&project, "gated", &["payload.txt"], r#"test -f "$READY""#);
    gated["env"]["READY"] = json!(ready);
    configure(
        &project,
        json!({
            "repair":{"program":"/usr/bin/false"},
            "amend_repair":true,
            "max_auto_repairs":0,
            "check":[
                recording_command(&project, "first", &["payload.txt"], ""),
                gated
            ]
        }),
    )?;
    let job = submit(&project, &submitted)?;
    let stopped = bounded_output(spawn(project.command(&["wait", &job, "--timeout", "10"]))?)?;
    assert_eq!(stopped.status.code(), Some(1));
    let stopped: Value = serde_json::from_slice(&stopped.stdout)?;
    assert_eq!(stopped["job"]["phase"], "awaiting_repair");
    assert_eq!(command_ids(&contexts(&project)?)?, ["first", "gated"]);

    let repo = Repository::open(&project.repo)?;
    let repaired = test_support::record(&repo, &["payload.txt"], "Same tree repair")?.to_string();
    fs::write(ready, "")?;
    let receipt = checked_json(project.command(&["repair", &job, &repaired]))?;
    assert_eq!(receipt["repaired_commit"], repaired);
    assert_eq!(receipt["resulting_commit"], submitted);
    wait(&project, &job)?;
    let commands = contexts(&project)?;
    assert_eq!(
        command_ids(&commands)?,
        ["first", "gated", "first", "gated"]
    );
    assert!(
        commands
            .iter()
            .all(|context| context["source"]["commit"] == submitted)
    );
    assert_ne!(commands[0]["id"], commands[2]["id"]);
    Ok(())
}

#[test]
fn release_retry_reruns_the_scoped_check_preserved_after_repair() -> TestResult {
    let project = Project::new()?;
    add_file(&project, "payload.txt", "base\n")?;
    create_branch(&project.repo, "feature")?;
    let submitted = add_file(&project, "payload.txt", "broken\n")?;
    let ready = project.root.join("allow-deployment");
    let check = r#"
if [ "$(cat payload.txt)" != base ]; then
    printf stdout
    printf stderr >&2
    exit 1
fi
"#;
    configure(
        &project,
        json!({
            "check":[recording_command(&project, "payload", &["payload.txt"], check)],
            "repair":{
                "program":std::env::current_exe()?,
                "args":test_support::workflow_args(),
                "env":{"FIXTURE_ACTION":"repair","ATTEMPTS":project.root.join("attempts"),
                    "DIAGNOSTICS":project.root.join("repair-input"),"REPLACEMENT":"base"}
            },
            "deploy":{"program":"/bin/test","args":["-f",ready]},
            "integration":{"mode":"off"},
            "batch":{
                "target":"production","base":"main",
                "compose":{"program":std::env::current_exe()?,"args":test_support::workflow_args(),
                    "env":{"FIXTURE_ACTION":"compose","COMPOSED":project.root.join("composed.jsonl")}}
            }
        }),
    )?;
    let job = submit(&project, &submitted)?;
    let stopped = bounded_output(spawn(project.command(&["wait", &job, "--timeout", "20"]))?)?;
    assert_eq!(stopped.status.code(), Some(1));
    let stopped: Value = serde_json::from_slice(&stopped.stdout)?;
    assert_eq!(stopped["job"]["phase"], "failed");
    assert_eq!(stopped["job"]["release"]["failure"]["stage"], "deploy");
    assert_eq!(command_ids(&contexts(&project)?)?, ["payload", "payload"]);
    wait_for_worker_ownership(&project.state, false)?;

    fs::write(ready, "")?;
    let retry = checked_json(project.command(&["retry", &job]))?;
    let retried = retry["id"].as_str().ok_or("missing retry ID")?;
    wait(&project, retried)?;
    let commands = contexts(&project)?;
    assert_eq!(command_ids(&commands)?, ["payload", "payload", "payload"]);
    assert_eq!(commands[0]["source"]["commit"], submitted);
    assert_ne!(commands[1]["source"]["commit"], submitted);
    assert_eq!(
        commands[1]["source"]["commit"],
        commands[2]["source"]["commit"]
    );
    assert_eq!(commands[2]["job_id"], retried);
    assert_eq!(fs::read_to_string(project.root.join("attempts"))?, "repair");
    Ok(())
}

#[test]
fn analysis_collects_findings_after_fix_and_repair_selects_new_checks() -> TestResult {
    let project = Project::new()?;
    add_file(&project, "formatter.cfg", "old\n")?;
    create_branch(&project.repo, "feature")?;
    let submitted = add_file(&project, "frontend/App.swift", "app\n")?;
    let diagnostics = project.root.join("repair-input");
    configure(
        &project,
        json!({
            "fix":{"program":"/bin/sh","args":["-ec", "echo new > formatter.cfg"]},
            "analyze":[
                recording_command(&project, "source", &["frontend/"], "printf stdout; exit 1"),
                recording_command(&project, "format", &["formatter.cfg"], "printf stderr >&2; exit 2"),
                recording_command(&project, "last", &[], "printf success")
            ],
            "repair":{
                "program":std::env::current_exe()?,
                "args":test_support::workflow_args(),
                "env":{"FIXTURE_ACTION":"repair","ATTEMPTS":project.root.join("attempts"),
                    "DIAGNOSTICS":diagnostics,"REPLACEMENT":"corrected"}
            },
            "check":[
                recording_command(&project, "repaired", &["payload.txt"], "[ \"$(cat payload.txt)\" = corrected ]")
            ]
        }),
    )?;
    let job = submit(&project, &submitted)?;
    wait(&project, &job)?;

    let commands = contexts(&project)?;
    assert_eq!(
        command_ids(&commands)?,
        ["source", "format", "last", "repaired"]
    );
    let analyzed = &commands[0]["source"]["commit"];
    assert_ne!(analyzed, &submitted);
    assert_eq!(&commands[1]["source"]["commit"], analyzed);
    assert_eq!(&commands[2]["source"]["commit"], analyzed);
    assert_ne!(&commands[3]["source"]["commit"], analyzed);
    assert_eq!(&commands[3]["source"]["analyzed_commit"], analyzed);
    assert_eq!(
        commands[3]["inputs"]["analysis_outputs"],
        json!({
            "source": commands[0]["outputs"]["directory"],
            "format": commands[1]["outputs"]["directory"],
            "last": commands[2]["outputs"]["directory"]
        })
    );
    assert_eq!(fs::read_to_string(diagnostics)?, "stdoutstderr");
    Ok(())
}

#[test]
fn combined_checks_select_the_composed_delta_and_use_the_cumulative_base() -> TestResult {
    let project = Project::new()?;
    create_branch(&project.repo, "frontend-change")?;
    let frontend = add_file(&project, "frontend/App.swift", "app\n")?;
    test_support::switch(&project.repo, "main")?;
    create_branch(&project.repo, "backend-change")?;
    let backend = add_file(&project, "backend/main.go", "service\n")?;
    configure(
        &project,
        json!({
            "check":{"program":"/usr/bin/true"},
            "deploy":{"program":"/usr/bin/true"},
            "integration":{"mode":"off"},
            "batch":{
                "target":"production","base":"main",
                "compose":{"program":std::env::current_exe()?,"args":test_support::workflow_args(),
                    "env":{"FIXTURE_ACTION":"compose","COMPOSED":project.root.join("composed.jsonl")}},
                "check":[
                    recording_command(&project, "frontend", &["frontend/**/*.swift"], ""),
                    recording_command(&project, "backend", &["backend/**/*.go"], ""),
                    recording_command(&project, "shared", &["frontend/", "backend/"], "")
                ]
            }
        }),
    )?;
    checked(project.command(&["pause"]))?;
    let first = submit(&project, &frontend)?;
    let second = submit(&project, &backend)?;
    checked(project.command(&["resume"]))?;
    wait(&project, &first)?;
    wait(&project, &second)?;
    let first_release = commit(&project.repo, "refs/telete/releases/targets/production")?;

    let followup = add_file(&project, "backend/main.go", "new service\n")?;
    let third = submit(&project, &followup)?;
    wait(&project, &third)?;
    let second_release = commit(&project.repo, "refs/telete/releases/targets/production")?;
    let commands = contexts(&project)?;
    assert_eq!(
        command_ids(&commands)?,
        ["frontend", "backend", "shared", "backend", "shared"]
    );
    for check in &commands[..3] {
        assert_eq!(check["source"]["commit"], first_release);
    }
    for check in &commands[3..] {
        assert_eq!(check["source"]["commit"], second_release);
        assert_eq!(check["inputs"]["batch"]["base"], first_release);
    }
    Ok(())
}

struct DelayedCompletion<'a> {
    project: &'a Project,
    job: &'a str,
    worker: Option<Pid>,
    receipt: PathBuf,
    held: PathBuf,
}

impl DelayedCompletion<'_> {
    fn resume(&mut self) -> TestResult {
        if let Some(worker) = self.worker {
            kill_process(worker, Signal::CONT)?;
            self.worker = None;
        }
        Ok(())
    }
}

impl Drop for DelayedCompletion<'_> {
    fn drop(&mut self) {
        let restored = fs::rename(&self.held, &self.receipt).is_ok();
        let _ = self.resume();
        if restored {
            let _ = checked(self.project.command(&["recover", self.job]));
        }
    }
}

#[test]
fn missing_terminal_evidence_for_second_command_blocks_without_replay() -> TestResult {
    let project = Project::new()?;
    let started = project.root.join("second-started");
    let proceed = project.root.join("second-proceed");
    let mut second = recording_command(
        &project,
        "second",
        &["source.txt"],
        r#"touch "$STARTED"; while [ ! -f "$PROCEED" ]; do sleep 0.05; done"#,
    );
    second["env"]["STARTED"] = json!(started);
    second["env"]["PROCEED"] = json!(proceed);
    second["timeout_seconds"] = json!(15);
    configure(
        &project,
        json!({
            "check":[
                recording_command(&project, "first", &["source.txt"], ""),
                second,
                recording_command(&project, "third", &["source.txt"], "")
            ]
        }),
    )?;
    create_branch(&project.repo, "feature")?;
    let submitted = commit_source(&project.repo, "modified\n")?;
    let job = submit(&project, &submitted)?;
    wait_for_file(&started)?;
    let status = checked_json(project.command(&["status", &job]))?;
    let operation = status["operation"]["name"]
        .as_str()
        .ok_or("missing second command operation")?;
    let worker =
        Pid::from_raw(wait_for_worker_pid(&project.state, None)?).ok_or("invalid worker PID")?;
    let mut delayed = DelayedCompletion {
        project: &project,
        job: &job,
        worker: None,
        receipt: project
            .state
            .join("broker")
            .join(format!("{job}-{operation}.process/result.json")),
        held: project.root.join("held-completion.json"),
    };
    kill_process(worker, Signal::STOP)?;
    delayed.worker = Some(worker);
    fs::write(&proceed, "")?;
    wait_for_file(&delayed.receipt)?;
    fs::rename(&delayed.receipt, &delayed.held)?;
    delayed.resume()?;

    let observed = bounded_output(spawn(project.command(&["wait", &job, "--timeout", "10"]))?)?;
    assert_eq!(observed.status.code(), Some(1));
    let observed: Value = serde_json::from_slice(&observed.stdout)?;
    assert_eq!(observed["job"]["phase"], "blocked");
    assert_eq!(command_ids(&contexts(&project)?)?, ["first", "second"]);
    let recover = bounded_output(spawn(project.command(&["recover", &job]))?)?;
    assert_eq!(recover.status.code(), Some(1));
    assert_eq!(command_ids(&contexts(&project)?)?, ["first", "second"]);

    fs::rename(&delayed.held, &delayed.receipt)?;
    checked(project.command(&["recover", &job]))?;
    wait(&project, &job)?;
    assert_eq!(
        command_ids(&contexts(&project)?)?,
        ["first", "second", "third"]
    );
    Ok(())
}

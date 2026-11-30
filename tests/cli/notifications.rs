use std::fs;
use std::path::Path;
use std::slice;
use std::time::{Duration, Instant};

use rustix::process::{Pid, Signal, kill_process};
use serde_json::{Value, json};

use super::{
    Project, TestResult, bounded_output, checked, checked_json, commit_file, configured_command,
    create_branch, spawn, test_support, wait_for_file, wait_for_prepared_merge,
    wait_for_worker_ownership,
};

fn configure(project: &Project, workflow: &Value) -> TestResult {
    fs::write(
        project.root.join("telete.json"),
        serde_json::to_vec(workflow)?,
    )?;
    Ok(())
}

fn workflow(check: &Value, notify: &Value) -> Value {
    json!({"repo":"repo", "state":"state", "queue":"repository", "check":check, "notify":notify})
}

fn notifier(log: &Path, exit: i32) -> Value {
    json!({
        "program":"/usr/bin/python3",
        "args":["-c", r"import json, os, sys, time
from pathlib import Path
event = json.load(sys.stdin)
with open(sys.argv[1], 'a') as log:
    log.write(json.dumps(event) + '\n')
if 'NOTIFY_TEST_PARENT' in os.environ:
    parent = Path(os.environ['NOTIFY_TEST_PARENT'])
    pending = parent.with_suffix('.tmp')
    pending.write_text(str(os.getppid()))
    pending.replace(parent)
    while not Path(os.environ['NOTIFY_TEST_RELEASE']).exists():
        time.sleep(0.05)
sys.exit(int(sys.argv[2]))", log, exit.to_string()]
    })
}

fn events(log: &Path) -> TestResult<Vec<Value>> {
    let contents = match fs::read_to_string(log) {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    Ok(contents
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()?)
}

fn notified(project: &Project, id: &str, delivery: &str, kind: &str) -> TestResult<Value> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let status = checked_json(project.command(&["status", id]))?;
        if status["notification"]["delivery"]["state"] == delivery
            && status["notification"]["event"]["kind"] == kind
        {
            return Ok(status);
        }
        assert!(
            Instant::now() < deadline,
            "unexpected notification status: {status}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn submit(project: &Project, args: &[&str]) -> TestResult<String> {
    Ok(checked_json(project.command(args))?["id"]
        .as_str()
        .ok_or("missing job ID")?
        .to_owned())
}

fn repair(project: &Project) -> TestResult<Value> {
    Ok(json!({
        "program":std::env::current_exe()?, "args":test_support::workflow_args(),
        "env":{
            "FIXTURE_ACTION":"repair", "REPLACEMENT":"automatic repair",
            "ATTEMPTS":project.root.join("attempts"), "DIAGNOSTICS":project.root.join("repair-input")
        }
    }))
}

fn release_workflow(project: &Project, check: &Value, notify: &Value) -> TestResult<Value> {
    let mut config = workflow(check, notify);
    config["deploy"] = json!({"program":"/usr/bin/true"});
    config["integration"] = json!({"mode":"off"});
    config["batch"] = json!({
        "target":"release", "base":"main",
        "compose":{
            "program":std::env::current_exe()?, "args":test_support::workflow_args(),
            "env":{"FIXTURE_ACTION":"compose", "COMPOSED":project.root.join("composed")}
        }
    });
    Ok(config)
}

fn submit_release_pair(
    project: &Project,
    leader: &Value,
    member: &Value,
) -> TestResult<(String, String)> {
    configure(project, leader)?;
    checked(project.command(&["pause"]))?;
    let leader = submit(project, &["submit"])?;
    let revision = commit_file(&project.repo, "member.txt", "member source")?;
    let config = project.root.join("member.json");
    fs::write(&config, serde_json::to_vec(member)?)?;
    let member = checked_json(configured_command(
        &project.root,
        &config,
        &["submit", &revision],
    ))?;
    let member = member["id"]
        .as_str()
        .ok_or("missing member job ID")?
        .to_owned();
    checked(project.command(&["resume"]))?;
    Ok((leader, member))
}

#[test]
fn exhausted_repair_notifies_after_recheck_with_the_frozen_hook() -> TestResult {
    let project = Project::new()?;
    let reached = project.root.join("rechecking");
    let allow = project.root.join("allow-recheck");
    let old = project.root.join("frozen-notifications");
    let new = project.root.join("new-notifications");
    let check = json!({
        "program":"/bin/sh", "timeout_seconds":15,
        "args":["-c", r#"if [ -f payload.txt ]; then
    touch "$REACHED"
    while [ ! -f "$ALLOW" ]; do sleep 0.05; done
fi
printf stdout
printf stderr >&2
exit 1"#],
        "env":{"REACHED":reached,"ALLOW":allow}
    });
    let mut config = workflow(&check, &notifier(&old, 0));
    config["repair"] = repair(&project)?;
    config["max_auto_repairs"] = json!(1);
    configure(&project, &config)?;
    checked(project.command(&["pause"]))?;
    let id = submit(&project, &["submit"])?;
    config["notify"] = notifier(&new, 0);
    configure(&project, &config)?;
    checked(project.command(&["resume"]))?;
    wait_for_file(&reached)?;
    let early_notification = old.exists() || new.exists();
    fs::write(&allow, "")?;
    assert!(
        !early_notification,
        "notified before the last recheck finished"
    );

    let waiting = notified(&project, &id, "succeeded", "awaiting_repair")?;
    assert_eq!(waiting["phase"], "awaiting_repair");
    let first = &waiting["notification"]["event"];
    assert_eq!(first["job"], id);
    assert_eq!(first["stage"], "check");
    assert_eq!(first["commit"], waiting["resulting_commit"]);
    assert_eq!(first["automatic_repair"]["used"], 1);
    assert_eq!(first["automatic_repair"]["limit"], 1);
    assert_eq!(events(&old)?.as_slice(), slice::from_ref(first));
    assert!(!new.exists());

    let fix = project.root.join("manual-repair");
    let result_ref = waiting["result_ref"].as_str().ok_or("missing result ref")?;
    test_support::worktree(&project.repo, "manual-repair", &fix, result_ref)?;
    let revision = commit_file(&fix, "payload.txt", "manual repair")?;
    checked(project.command(&["repair", &id, &revision]))?;
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let notices = events(&old)?;
        if let [one, two] = notices.as_slice() {
            assert_eq!(one, first);
            assert_eq!(two["job"], id);
            assert_eq!(two["kind"], "awaiting_repair");
            assert_ne!(two["id"], one["id"]);
            assert_eq!(two["commit"], revision);
            break;
        }
        assert!(
            Instant::now() < deadline,
            "unexpected notification count: {notices:?}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(!new.exists());
    assert_eq!(fs::read_to_string(project.root.join("attempts"))?, "repair");
    checked(project.command(&["cancel", &id]))?;
    wait_for_worker_ownership(&project.state, false)?;
    assert_eq!(events(&old)?.len(), 2);
    Ok(())
}

#[test]
fn failed_hook_is_visible_and_preserves_the_failed_job() -> TestResult {
    let project = Project::new()?;
    let log = project.root.join("notifications");
    configure(
        &project,
        &workflow(&json!({"program":"/usr/bin/false"}), &notifier(&log, 23)),
    )?;
    let id = submit(&project, &["submit"])?;
    let failed = notified(&project, &id, "failed", "job_failed")?;
    let notification = &failed["notification"];
    assert_eq!(failed["phase"], "failed");
    assert_eq!(notification["delivery"]["exit_code"], 23);
    assert_eq!(notification["event"]["stage"], "check");
    assert_eq!(notification["event"]["job"], id);
    wait_for_worker_ownership(&project.state, false)?;
    assert_eq!(
        events(&log)?.as_slice(),
        slice::from_ref(&notification["event"])
    );
    assert_eq!(
        checked_json(project.command(&["status", &id]))?["notification"],
        *notification
    );
    Ok(())
}

#[test]
fn interrupted_hook_is_uncertain_and_runs_once() -> TestResult {
    let project = Project::new()?;
    let log = project.root.join("notifications");
    let parent = project.root.join("parent-pid");
    let release = project.root.join("release-hook");
    let mut hook = notifier(&log, 0);
    hook["env"] = json!({"NOTIFY_TEST_PARENT": parent, "NOTIFY_TEST_RELEASE": release});
    hook["timeout_seconds"] = json!(15);
    configure(
        &project,
        &workflow(&json!({"program":"/usr/bin/false"}), &hook),
    )?;
    let id = submit(&project, &["submit"])?;
    wait_for_file(&parent)?;
    let pid = fs::read_to_string(&parent)?.parse::<i32>()?;
    assert!(pid > 1, "invalid hook parent: {pid}");
    let stopped = kill_process(
        Pid::from_raw(pid).ok_or("invalid hook parent PID")?,
        Signal::KILL,
    );
    fs::write(&release, "")?;
    stopped?;

    let failed = notified(&project, &id, "uncertain", "job_failed")?;
    assert_eq!(failed["phase"], "failed");
    wait_for_worker_ownership(&project.state, false)?;
    assert_eq!(
        events(&log)?.as_slice(),
        slice::from_ref(&failed["notification"]["event"])
    );
    Ok(())
}

#[test]
fn integration_only_notifies_for_an_error_after_approval() -> TestResult {
    let project = Project::new()?;
    create_branch(&project.repo, "feature")?;
    let revision = commit_file(&project.repo, "source.txt", "candidate")?;
    test_support::switch(&project.repo, "main")?;
    let log = project.root.join("notifications");
    let mut config = workflow(&json!({"program":"/usr/bin/true"}), &notifier(&log, 0));
    config["integration"] = json!({"mode":"manual"});
    config["deploy"] = json!({"program":"/usr/bin/true"});
    configure(&project, &config)?;
    let id = submit(&project, &["submit", &revision])?;
    let candidate = wait_for_prepared_merge(&project, &id, None)?;
    assert!(checked_json(project.command(&["status", &id]))?["notification"].is_null());
    assert!(!log.exists());

    fs::write(project.repo.join("source.txt"), "dirty destination")?;
    checked(project.command(&["merge", &id]))?;
    let blocked = notified(&project, &id, "succeeded", "integration_blocked")?;
    assert_eq!(blocked["phase"], "waiting_merge");
    let event = &blocked["notification"]["event"];
    assert_eq!(event["job"], id);
    assert_eq!(event["commit"], candidate);
    assert_eq!(events(&log)?.as_slice(), slice::from_ref(event));

    checked(project.command(&["merge", &id]))?;
    let still_blocked = bounded_output(spawn(project.command(&["wait", &id, "--timeout", "10"]))?)?;
    assert_eq!(still_blocked.status.code(), Some(1));
    let still_blocked: Value = serde_json::from_slice(&still_blocked.stdout)?;
    assert_eq!(still_blocked["observation"], "terminal");
    assert_eq!(still_blocked["job"]["phase"], "waiting_merge");
    assert_eq!(still_blocked["job"]["notification"]["event"], *event);

    fs::write(project.repo.join("source.txt"), "project source")?;
    checked(project.command(&["merge", &id]))?;
    assert_eq!(
        checked_json(project.command(&["wait", &id]))?["job"]["phase"],
        "succeeded"
    );
    wait_for_worker_ownership(&project.state, false)?;
    assert_eq!(events(&log)?.len(), 1);
    Ok(())
}

#[test]
fn combined_check_failure_notifies_only_the_release_leader() -> TestResult {
    let project = Project::new()?;
    let leader_log = project.root.join("leader-notifications");
    let member_log = project.root.join("member-notifications");
    let check =
        json!({"program":"/bin/sh", "args":["-c", "printf stdout; printf stderr >&2; exit 1"]});
    let mut config = release_workflow(&project, &check, &notifier(&leader_log, 0))?;
    config["batch"]["check"] = check;
    config["batch"]["repair"] = repair(&project)?;
    config["batch"]["max_auto_repairs"] = json!(1);
    let mut member_config = config.clone();
    member_config["notify"] = notifier(&member_log, 0);
    let (leader, member) = submit_release_pair(&project, &config, &member_config)?;

    let failed = notified(&project, &leader, "succeeded", "release_failed")?;
    assert_eq!(failed["phase"], "failed");
    assert_eq!(failed["release"]["members"], json!([leader, member]));
    let event = &failed["notification"]["event"];
    assert_eq!(event["release"], leader);
    assert_eq!(event["stage"], "release_check");
    assert_eq!(event["automatic_repair"]["used"], 1);
    assert_eq!(event["automatic_repair"]["limit"], 1);
    assert_eq!(fs::read_to_string(project.root.join("attempts"))?, "repair");
    wait_for_worker_ownership(&project.state, false)?;
    assert_eq!(
        checked_json(project.command(&["status", &member]))?["notification"],
        failed["notification"]
    );
    assert_eq!(events(&leader_log)?.as_slice(), slice::from_ref(event));
    assert!(!member_log.exists());
    Ok(())
}

#[test]
fn shared_release_reuses_the_failed_members_event() -> TestResult {
    let project = Project::new()?;
    let leader_log = project.root.join("leader-notifications");
    let member_log = project.root.join("member-notifications");
    let config = release_workflow(
        &project,
        &json!({"program":"/usr/bin/true"}),
        &notifier(&leader_log, 0),
    )?;
    let mut member_config = config.clone();
    member_config["check"] = json!({"program":"/usr/bin/false"});
    member_config["notify"] = notifier(&member_log, 0);
    let (leader, member) = submit_release_pair(&project, &config, &member_config)?;

    let failed = notified(&project, &member, "succeeded", "job_failed")?;
    wait_for_worker_ownership(&project.state, false)?;
    let release = checked_json(project.command(&["status", &leader]))?;
    assert_eq!(release["phase"], "failed");
    assert_eq!(release["release"]["members"], json!([leader, member]));
    assert_eq!(release["notification"], failed["notification"]);
    assert_eq!(
        events(&member_log)?.as_slice(),
        slice::from_ref(&failed["notification"]["event"])
    );
    assert!(!leader_log.exists());
    Ok(())
}

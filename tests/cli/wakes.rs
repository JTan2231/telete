use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

use rustix::process::{Pid, Signal, kill_process};
use serde_json::{Value, json};

use super::{
    Project, TestResult, checked, checked_json, commit_file, configured_command, job_id,
    test_support, wait_for_file, wait_for_worker_ownership,
};

fn configure(project: &Project, workflow: &Value) -> TestResult {
    fs::write(
        project.root.join("telete.json"),
        serde_json::to_vec(workflow)?,
    )?;
    Ok(())
}

fn workflow(check: &Value, wake: &Value) -> Value {
    json!({
        "repo":"repo", "state":"state", "queue":"repository", "check":check,
        "wake":wake, "wake_interval_seconds":1
    })
}

fn wake_command(directory: &Path, exit: i32) -> TestResult<Value> {
    fs::create_dir(directory)?;
    Ok(json!({
        "program":"/bin/sh",
        "args":["-eu", "-c", r#"
file="$WAKE_LOG/$$"
cp "$TELETE_WAKE_CONTEXT" "$file.tmp"
mv "$file.tmp" "$file.json"
exit "$WAKE_EXIT"
"#],
        "env":{"WAKE_LOG":directory,"WAKE_EXIT":exit.to_string()}
    }))
}

fn gated_check(started: &Path, release: &Path) -> Value {
    json!({
        "program":"/bin/sh", "timeout_seconds":30,
        "args":["-eu", "-c", r#"touch "$STARTED"
    while [ ! -f "$RELEASE" ]; do sleep 0.05; done"#],
        "env":{"STARTED":started,"RELEASE":release}
    })
}

fn wakes(directory: &Path) -> TestResult<Vec<Value>> {
    let mut snapshots = Vec::new();
    for entry in fs::read_dir(directory)? {
        let path = entry?.path();
        if path.extension().is_some_and(|ext| ext == "json") {
            snapshots.push(serde_json::from_slice(&fs::read(path)?)?);
        }
    }
    Ok(snapshots)
}

fn wait_for_wakes(
    directory: &Path,
    minimum: usize,
    matches: impl Fn(&Value) -> bool,
) -> TestResult<Vec<Value>> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let observed = wakes(directory)?;
        let matching = observed.iter().filter(|wake| matches(wake)).count();
        if matching >= minimum {
            return Ok(observed.into_iter().filter(matches).collect());
        }
        assert!(Instant::now() < deadline, "unexpected wakes: {observed:?}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn status_when(project: &Project, id: &str, matches: impl Fn(&Value) -> bool) -> TestResult<Value> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let status = checked_json(project.command(&["status", id]))?;
        if matches(&status) {
            return Ok(status);
        }
        assert!(Instant::now() < deadline, "unexpected job status: {status}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn frozen_batch_wakes_only_its_leader_with_all_submission_sources() -> TestResult {
    let project = Project::new()?;
    let opening = project.root.join("opening");
    let finish_opening = project.root.join("finish-opening");
    let combined = project.root.join("combined");
    let finish_combined = project.root.join("finish-combined");
    let leader_log = project.root.join("leader-wakes");
    let member_log = project.root.join("member-wakes");
    let mut config = workflow(
        &gated_check(&opening, &finish_opening),
        &wake_command(&leader_log, 0)?,
    );
    config["deploy"] = json!({"program":"/usr/bin/true"});
    config["integration"] = json!({"mode":"off"});
    config["batch"] = json!({
        "target":"release", "base":"main", "check":gated_check(&combined, &finish_combined),
        "compose":{
            "program":std::env::current_exe()?, "args":test_support::workflow_args(),
            "env":{"FIXTURE_ACTION":"compose", "COMPOSED":project.root.join("composed")}
        }
    });
    configure(&project, &config)?;
    checked(project.command(&["pause"]))?;
    let receipt = checked(project.command(&["submit"]))?;
    let leader = job_id(&receipt)?;

    let member_path = project.root.join("member-worktree");
    test_support::worktree(&project.repo, "member", &member_path, &project.commit)?;
    let member_commit = commit_file(&member_path, "member.txt", "member source")?;
    let member_config = project.root.join("member.json");
    config["repo"] = json!(member_path);
    config["wake"] = wake_command(&member_log, 0)?;
    fs::write(&member_config, serde_json::to_vec(&config)?)?;
    let receipt = checked(configured_command(
        &project.root,
        &member_config,
        &["submit"],
    ))?;
    let member = job_id(&receipt)?;

    std::thread::sleep(Duration::from_millis(1350));
    assert!(wakes(&leader_log)?.is_empty());
    assert!(wakes(&member_log)?.is_empty());
    checked(project.command(&["resume"]))?;
    wait_for_file(&opening)?;
    let individual = wait_for_wakes(&leader_log, 1, |wake| wake["phase"] == "checking")?;
    assert_eq!(individual[0]["owner_job_id"], leader);
    assert!(individual[0]["release_id"].is_null());
    let queued = wait_for_wakes(&member_log, 1, |wake| wake["phase"] == "queued")?;
    assert_eq!(queued[0]["owner_job_id"], member);
    assert!(queued[0]["release_id"].is_null());

    fs::write(finish_opening, "")?;
    wait_for_file(&combined)?;
    let batch = wait_for_wakes(&leader_log, 1, |wake| wake["phase"] == "checking_release")?;
    let snapshot = &batch[0];
    assert_eq!(snapshot["owner_job_id"], leader);
    assert_eq!(snapshot["release_id"], leader);
    let members = snapshot["members"].as_array().ok_or("missing members")?;
    assert_eq!(members.len(), 2);
    for (entry, id, commit, path) in [
        (&members[0], leader, &project.commit, &project.repo),
        (&members[1], member, &member_commit, &member_path),
    ] {
        assert_eq!(entry["job_id"], id);
        assert_eq!(entry["submitted_commit"], *commit);
        assert_eq!(entry["composition_commit"], *commit);
        assert_eq!(entry["worktree_path"], json!(path));
    }
    let member_count = wakes(&member_log)?.len();
    wait_for_wakes(&leader_log, 2, |wake| wake["phase"] == "checking_release")?;
    assert_eq!(wakes(&member_log)?.len(), member_count);

    fs::write(finish_combined, "")?;
    for id in [leader, member] {
        let result = checked_json(project.command(&["wait", id, "--timeout", "10"]))?;
        assert_eq!(result["job"]["phase"], "succeeded");
    }
    wait_for_worker_ownership(&project.state, false)?;
    Ok(())
}

#[test]
fn manual_repair_suspends_and_rearms_wakes_despite_hook_failure() -> TestResult {
    let project = Project::new()?;
    let checking = project.root.join("checking");
    let fail_check = project.root.join("fail-check");
    let rechecking = project.root.join("rechecking");
    let finish_recheck = project.root.join("finish-recheck");
    let log = project.root.join("wakes");
    let check = json!({
        "program":"/bin/sh", "timeout_seconds":30,
        "args":["-eu", "-c", r#"
if [ -f repaired.txt ]; then
    touch "$RECHECKING"
    while [ ! -f "$FINISH_RECHECK" ]; do sleep 0.05; done
    exit 0
fi
touch "$CHECKING"
while [ ! -f "$FAIL_CHECK" ]; do sleep 0.05; done
exit 1
"#],
        "env":{
            "CHECKING":checking,"FAIL_CHECK":fail_check,
            "RECHECKING":rechecking,"FINISH_RECHECK":finish_recheck
        }
    });
    let mut config = workflow(&check, &wake_command(&log, 23)?);
    config["analyze"] = json!({"program":"/usr/bin/true"});
    configure(&project, &config)?;
    let receipt = checked(project.command(&["submit"]))?;
    let id = job_id(&receipt)?;
    wait_for_file(&checking)?;
    status_when(&project, id, |job| job["wake"]["state"] == "failed")?;

    fs::write(fail_check, "")?;
    let stalled = status_when(&project, id, |job| job["phase"] == "awaiting_repair")?;
    let count = wakes(&log)?.len();
    std::thread::sleep(Duration::from_millis(1350));
    assert_eq!(wakes(&log)?.len(), count);

    let repair_path = project.root.join("manual-repair");
    let result_ref = stalled["result_ref"].as_str().ok_or("missing result ref")?;
    test_support::worktree(&project.repo, "manual-repair", &repair_path, result_ref)?;
    let repaired = commit_file(&repair_path, "repaired.txt", "manual repair")?;
    checked(project.command(&["repair", id, &repaired]))?;
    wait_for_file(&rechecking)?;
    let resumed = wait_for_wakes(&log, 1, |wake| {
        wake["phase"] == "checking" && wake["members"][0]["resulting_commit"] == repaired
    })?;
    assert_eq!(resumed[0]["members"][0]["submitted_commit"], project.commit);
    fs::write(finish_recheck, "")?;
    let result = checked_json(project.command(&["wait", id, "--timeout", "10"]))?;
    assert_eq!(result["job"]["phase"], "succeeded");
    wait_for_worker_ownership(&project.state, false)?;
    Ok(())
}

#[test]
fn interrupted_wake_waits_for_its_process_group_then_uses_a_new_invocation() -> TestResult {
    let project = Project::new()?;
    let check_started = project.root.join("checking");
    let finish_check = project.root.join("finish-check");
    let executor = project.root.join("wake-executor");
    let finish_wake = project.root.join("finish-wake");
    let hook = json!({
        "program":"/bin/sh", "args":["-eu", "-c", r#"
if [ ! -f "$EXECUTOR" ]; then
    printf '%s\n' "$PPID" > "$EXECUTOR.tmp"
    mv "$EXECUTOR.tmp" "$EXECUTOR"
fi
while [ ! -f "$FINISH_WAKE" ]; do sleep 0.05; done
"#],
        "env":{"EXECUTOR":executor,"FINISH_WAKE":finish_wake}
    });
    configure(
        &project,
        &workflow(&gated_check(&check_started, &finish_check), &hook),
    )?;
    let receipt = checked(project.command(&["submit"]))?;
    let id = job_id(&receipt)?;
    wait_for_file(&check_started)?;
    wait_for_file(&executor)?;
    let first = status_when(&project, id, |job| job["wake"]["state"] == "running")?;
    let invocation = first["wake"]["invocation_id"]
        .as_str()
        .ok_or("missing wake invocation ID")?;
    let executor = fs::read_to_string(executor)?.trim().parse::<i32>()?;
    assert!(executor > 1, "invalid wake executor pid {executor}");
    let terminated = kill_process(Pid::from_raw(executor).ok_or("invalid PID")?, Signal::KILL);
    std::thread::sleep(Duration::from_millis(1350));
    let retained = checked_json(project.command(&["status", id]));
    fs::write(finish_wake, "")?;
    terminated?;

    let retained = retained?;
    assert_eq!(retained["phase"], "checking");
    assert_eq!(retained["wake"]["invocation_id"], invocation);
    let next = status_when(&project, id, |job| {
        job["wake"]["state"] == "succeeded" && job["wake"]["invocation_id"] != invocation
    })?;
    assert_eq!(next["phase"], "checking");
    fs::write(finish_check, "")?;
    let result = checked_json(project.command(&["wait", id, "--timeout", "10"]))?;
    assert_eq!(result["job"]["phase"], "succeeded");
    wait_for_worker_ownership(&project.state, false)?;
    Ok(())
}

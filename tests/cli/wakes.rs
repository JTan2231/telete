use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

use rustix::process::{Pid, Signal, kill_process};
use serde_json::{Value, json};

use super::{
    Project, TestResult, checked, checked_json, commit_file, configured_command, job_id,
    test_support, wait_for_file, wait_for_worker_ownership, wait_for_worker_pid,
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
while [ -n "${WAKE_RELEASE:-}" ] && [ ! -f "$WAKE_RELEASE" ]; do sleep 0.05; done
exit "$WAKE_EXIT"
"#],
        "env":{"WAKE_LOG":directory,"WAKE_EXIT":exit.to_string(),"WAKE_RELEASE":""}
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

struct ReleaseGates<'a>(&'a [&'a Path]);

impl Drop for ReleaseGates<'_> {
    fn drop(&mut self) {
        for gate in self.0 {
            let _ = fs::write(gate, "");
        }
    }
}

fn repairable_check(fail_check: &Path, finish_recheck: &Path) -> Value {
    json!({
        "program":"/bin/sh", "timeout_seconds":30,
        "args":["-eu", "-c", r#"
if [ -f payload.txt ]; then
    while [ ! -f "$FINISH_RECHECK" ]; do sleep 0.05; done
    exit 0
fi
while [ ! -f "$FAIL_CHECK" ]; do sleep 0.05; done
printf stdout
printf stderr >&2
exit 1
"#],
        "env":{"FAIL_CHECK":fail_check,"FINISH_RECHECK":finish_recheck}
    })
}

fn gated_repair(directory: &Path, started: &Path, release: &Path) -> TestResult<Value> {
    let mut args = vec![
        json!("-eu"),
        json!("-c"),
        json!(
            r#"
printf 'repair\n' >> "$STARTED"
while [ ! -f "$RELEASE" ]; do sleep 0.05; done
exec "$@"
"#
        ),
        json!("repair"),
        json!(std::env::current_exe()?),
    ];
    args.extend(test_support::workflow_args().into_iter().map(Value::String));
    Ok(json!({
        "program":"/bin/sh", "timeout_seconds":30, "args":args,
        "env":{
            "STARTED":started,"RELEASE":release,"FIXTURE_ACTION":"repair",
            "ATTEMPTS":directory.join("attempts"),"DIAGNOSTICS":directory.join("diagnostics"),
            "REPLACEMENT":"repaired source"
        }
    }))
}

#[test]
fn automatic_repair_waits_for_an_admitted_wake_across_worker_restart() -> TestResult {
    let project = Project::new()?;
    let log = project.root.join("wakes");
    let fail_check = project.root.join("fail-check");
    let finish_wake = project.root.join("finish-wake");
    let repair_started = project.root.join("repair-started");
    let finish_repair = project.root.join("finish-repair");
    let finish_recheck = project.root.join("finish-recheck");
    let _release = ReleaseGates(&[&fail_check, &finish_wake, &finish_repair, &finish_recheck]);

    let mut hook = wake_command(&log, 23)?;
    hook["env"]["WAKE_RELEASE"] = json!(finish_wake);
    let mut config = workflow(&repairable_check(&fail_check, &finish_recheck), &hook);
    config["repair"] = gated_repair(&project.root, &repair_started, &finish_repair)?;
    configure(&project, &config)?;
    let receipt = checked(project.command(&["submit"]))?;
    let id = job_id(&receipt)?;
    wait_for_wakes(&log, 1, |wake| wake["phase"] == "checking")?;
    let running = status_when(&project, id, |job| job["wake"]["state"] == "running")?;
    let invocation = &running["wake"]["invocation_id"];
    assert!(invocation.is_string());
    fs::write(&fail_check, "")?;

    let waiting_for_wake = |job: &Value| {
        job["phase"] == "repairing"
            && job["wait_reason"] == "automatic repair is waiting for active wakes"
    };
    let waiting = status_when(&project, id, waiting_for_wake)?;
    assert_eq!(waiting["automatic_repair"]["used"], 0);
    let repair_stage = waiting["stages"]
        .as_array()
        .ok_or("missing stages")?
        .iter()
        .find(|stage| stage["stage"] == "repair")
        .ok_or("missing repair stage")?;
    assert_eq!(repair_stage["status"], "pending");
    assert!(!repair_started.exists());

    let worker = wait_for_worker_pid(&project.state, None)?;
    kill_process(
        Pid::from_raw(worker).ok_or("invalid worker PID")?,
        Signal::KILL,
    )?;
    wait_for_worker_pid(&project.state, Some(worker))?;
    std::thread::sleep(Duration::from_millis(1350));
    let resumed = status_when(&project, id, waiting_for_wake)?;
    assert_eq!(resumed["automatic_repair"]["used"], 0);
    assert_eq!(&resumed["wake"]["invocation_id"], invocation);
    assert!(!repair_started.exists());

    fs::write(&finish_wake, "")?;
    wait_for_file(&repair_started)?;
    let repairing = status_when(&project, id, |job| {
        job["automatic_repair"]["used"] == 1 && job["wake"]["state"] == "failed"
    })?;
    assert!(repairing["wait_reason"].is_null());
    assert_eq!(&repairing["wake"]["invocation_id"], invocation);
    assert_eq!(wakes(&log)?.len(), 1);
    fs::write(&finish_repair, "")?;
    fs::write(&finish_recheck, "")?;
    let result = checked_json(project.command(&["wait", id, "--timeout", "10"]))?;
    assert_eq!(result["job"]["phase"], "succeeded");
    assert_eq!(fs::read_to_string(repair_started)?, "repair\n");
    assert_eq!(fs::read(project.root.join("diagnostics"))?, b"stdoutstderr");
    wait_for_worker_ownership(&project.state, false)?;
    Ok(())
}

#[test]
fn running_repair_skips_wakes_from_a_linked_worktree_config() -> TestResult {
    let project = Project::new()?;
    let log = project.root.join("wakes");
    let fail_check = project.root.join("fail-check");
    let repair_started = project.root.join("repair-started");
    let finish_repair = project.root.join("finish-repair");
    let finish_recheck = project.root.join("finish-recheck");
    let watcher_started = project.root.join("watcher-checking");
    let finish_watcher = project.root.join("finish-watcher");
    let _release = ReleaseGates(&[&finish_repair, &finish_recheck, &finish_watcher]);

    fs::write(&fail_check, "")?;
    configure(
        &project,
        &json!({
            "repo":"repo", "state":"state", "queue":"repository",
            "check":repairable_check(&fail_check, &finish_recheck),
            "repair":gated_repair(&project.root, &repair_started, &finish_repair)?
        }),
    )?;
    let watcher_path = project.root.join("watcher-worktree");
    test_support::worktree(&project.repo, "watcher", &watcher_path, &project.commit)?;
    let watcher_config = project.root.join("watcher.json");
    let mut config = workflow(
        &gated_check(&watcher_started, &finish_watcher),
        &wake_command(&log, 0)?,
    );
    config["repo"] = json!(watcher_path);
    fs::write(&watcher_config, serde_json::to_vec(&config)?)?;

    let receipt = checked(project.command(&["submit"]))?;
    let repairing = job_id(&receipt)?;
    wait_for_file(&repair_started)?;
    let watcher_receipt = checked(configured_command(
        &project.root,
        &watcher_config,
        &["submit"],
    ))?;
    let watcher = job_id(&watcher_receipt)?;
    std::thread::sleep(Duration::from_millis(2350));
    let status = checked_json(project.command(&["status", watcher]))?;
    assert_eq!(status["phase"], "queued");
    assert!(status["wake"].is_null());
    assert!(wakes(&log)?.is_empty());

    fs::write(&finish_repair, "")?;
    fs::write(&finish_recheck, "")?;
    wait_for_file(&watcher_started)?;
    wait_for_wakes(&log, 1, |wake| wake["owner_job_id"] == watcher)?;
    fs::write(&finish_watcher, "")?;
    for id in [repairing, watcher] {
        let result = checked_json(project.command(&["wait", id, "--timeout", "10"]))?;
        assert_eq!(result["job"]["phase"], "succeeded");
    }
    wait_for_worker_ownership(&project.state, false)?;
    Ok(())
}

#[test]
fn combined_repair_waits_for_frozen_followers_with_in_flight_wakes() -> TestResult {
    let project = Project::new()?;
    let opening = project.root.join("opening");
    let finish_opening = project.root.join("finish-opening");
    let leader_log = project.root.join("leader-wakes");
    let member_log = project.root.join("member-wakes");
    let finish_leader_wake = project.root.join("finish-leader-wake");
    let finish_member_wake = project.root.join("finish-member-wake");
    let fail_check = project.root.join("fail-check");
    let repair_started = project.root.join("repair-started");
    let finish_repair = project.root.join("finish-repair");
    let finish_recheck = project.root.join("finish-recheck");
    let _release = ReleaseGates(&[
        &finish_opening,
        &finish_leader_wake,
        &finish_member_wake,
        &fail_check,
        &finish_repair,
        &finish_recheck,
    ]);

    let mut leader_wake = wake_command(&leader_log, 0)?;
    leader_wake["env"]["WAKE_RELEASE"] = json!(finish_leader_wake);
    let mut config = workflow(&gated_check(&opening, &finish_opening), &leader_wake);
    config["deploy"] = json!({"program":"/usr/bin/true"});
    config["integration"] = json!({"mode":"off"});
    config["batch"] = json!({
        "target":"release", "base":"main",
        "check":repairable_check(&fail_check, &finish_recheck),
        "repair":gated_repair(&project.root, &repair_started, &finish_repair)?,
        "compose":{
            "program":std::env::current_exe()?, "args":test_support::workflow_args(),
            "env":{"FIXTURE_ACTION":"compose", "COMPOSED":project.root.join("composed")}
        }
    });
    configure(&project, &config)?;

    let member_path = project.root.join("member-worktree");
    test_support::worktree(&project.repo, "member", &member_path, &project.commit)?;
    commit_file(&member_path, "member.txt", "member source")?;
    let member_config = project.root.join("member.json");
    config["repo"] = json!(member_path);
    config["wake"] = wake_command(&member_log, 0)?;
    config["wake"]["env"]["WAKE_RELEASE"] = json!(finish_member_wake);
    fs::write(&member_config, serde_json::to_vec(&config)?)?;

    let leader_receipt = checked(project.command(&["submit"]))?;
    let leader = job_id(&leader_receipt)?;
    wait_for_file(&opening)?;
    let member_receipt = checked(configured_command(
        &project.root,
        &member_config,
        &["submit"],
    ))?;
    let member = job_id(&member_receipt)?;
    wait_for_wakes(&leader_log, 1, |wake| wake["phase"] == "checking")?;
    wait_for_wakes(&member_log, 1, |wake| wake["phase"] == "queued")?;

    fs::write(&finish_opening, "")?;
    fs::write(&fail_check, "")?;
    let waiting = status_when(&project, member, |job| {
        job["release"]["blocker"]["kind"] == "wake"
    })?;
    assert_eq!(waiting["release"]["automatic_repair"]["used"], 0);
    assert!(!repair_started.exists());

    fs::write(&finish_leader_wake, "")?;
    status_when(&project, leader, |job| job["wake"]["state"] == "succeeded")?;
    std::thread::sleep(Duration::from_millis(1350));
    let waiting = checked_json(project.command(&["status", leader]))?;
    assert_eq!(waiting["release"]["blocker"]["kind"], "wake");
    assert_eq!(waiting["release"]["automatic_repair"]["used"], 0);
    assert!(!repair_started.exists());
    assert_eq!(wakes(&leader_log)?.len(), 1);

    fs::write(&finish_member_wake, "")?;
    wait_for_file(&repair_started)?;
    let repairing = status_when(&project, leader, |job| {
        job["release"]["automatic_repair"]["used"] == 1
    })?;
    assert!(repairing["release"]["blocker"]["kind"].is_null());
    fs::write(&finish_repair, "")?;
    fs::write(&finish_recheck, "")?;
    for id in [leader, member] {
        let result = checked_json(project.command(&["wait", id, "--timeout", "10"]))?;
        assert_eq!(result["job"]["phase"], "succeeded");
    }
    assert_eq!(fs::read_to_string(repair_started)?, "repair\n");
    wait_for_worker_ownership(&project.state, false)?;
    Ok(())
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

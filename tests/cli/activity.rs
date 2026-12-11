use super::*;

pub(super) fn records(output: &str) -> TestResult<Vec<Value>> {
    output
        .lines()
        .map(|line| Ok(serde_json::from_str(line)?))
        .collect()
}

pub(super) fn queue<'a>(records: &'a [Value], kind: &str, root: &Path) -> TestResult<&'a Value> {
    let root = json!(root);
    records
        .iter()
        .find(|record| record["type"] == kind && record["queue"]["state_root"] == root)
        .ok_or_else(|| format!("no {kind} for {root}: {records:?}").into())
}

#[test]
fn activity_catalog_registration_retries_after_a_queue_mutation() -> TestResult {
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};

    let primary = Project::new()?;
    let project = primary.scenario.project()?;
    let catalog = primary.scenario.root().join("queue-catalog");
    fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(&catalog)?;
    let lock = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(catalog.join("catalog.lock"))?;
    lock.lock_exclusive()?;

    let output = bounded_output(spawn(project.command(&["pause"]))?)?;
    let warning = std::str::from_utf8(&output.stderr)?;
    assert!(output.status.success(), "{warning}");
    assert!(warning.contains("queue catalog is busy"), "{warning}");
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stdout)?["paused"],
        true
    );
    assert!(!catalog.join("queues.json").exists());

    FileExt::unlock(&lock)?;
    checked(project.command(&["resume"]))?;
    let observed = records(&checked(primary.command(&["activity", "--all"]))?)?;
    assert_eq!(
        queue(&observed, "queue_snapshot", &project.state)?["paused"],
        false
    );
    Ok(())
}

#[test]
fn activity_selects_an_empty_queue_without_initializing_state() -> TestResult {
    let project = Project::new()?;
    fs::write(
        project.root.join("telete.json"),
        r#"{"repo":"repo","state":"state","queue":"repository","check":23}"#,
    )?;
    let records = records(&checked(project.command(&["activity", "--all"]))?)?;
    assert_eq!(records.len(), 2);
    assert_eq!(records[0]["type"], "shared_slot");
    assert!(records[0]["holder"].is_null());
    let snapshot = queue(&records, "queue_snapshot", &project.state)?;
    assert_eq!(snapshot["version"], 1);
    assert_eq!(snapshot["refresh"], 1);
    assert!(snapshot["observed_at"].as_u64().is_some());
    assert!(snapshot["read_duration_ms"].as_u64().is_some());
    assert_eq!(
        snapshot["queue"]["common_git_dir"],
        json!(project.repo.join(".git"))
    );
    for field in [
        "attention",
        "waiting",
        "running",
        "recent_outcomes",
        "releases",
    ] {
        assert_eq!(snapshot[field], json!([]));
    }
    assert!(!project.state.exists());
    assert!(!project.scenario.root().join("queue-catalog").exists());
    assert!(!project.scenario.root().join("shared-queue").exists());
    assert!(!project.repo.join(".git/telete").exists());
    Ok(())
}

#[test]
fn activity_discovers_idle_catalog_queues_and_deduplicates_config_seeds() -> TestResult {
    let primary = Project::new()?;
    let completed = primary.scenario.project()?;
    checked(completed.command(&["worktree", "linked"]))?;
    let linked = completed.root.join("linked");
    let linked_config = write_worktree_config(&linked)?;
    let receipt = checked(completed.command(&["submit"]))?;
    let id = job_id(&receipt)?;
    checked(completed.command(&["wait", id]))?;
    wait_for_worker_ownership(&completed.state, false)?;
    let all = records(&checked(primary.command(&["activity", "--all"]))?)?;
    assert_eq!(all.len(), 3);
    let snapshot = queue(&all, "queue_snapshot", &completed.state)?;
    let outcomes = snapshot["recent_outcomes"]
        .as_array()
        .ok_or("missing outcomes")?;
    assert_eq!(outcomes.len(), 1);
    assert_eq!(outcomes[0]["id"], id);
    assert_eq!(outcomes[0]["phase"], "succeeded");
    assert!(outcomes[0].get("diagnostic_path").is_none());

    let mut seeded = primary.command(&["activity", "--all", "--include-config"]);
    seeded
        .arg(linked_config)
        .arg("--include-config")
        .arg(completed.root.join("telete.json"));
    let output = checked(seeded)?;
    assert_eq!(records(&output)?.len(), 3);
    assert!(!linked.join(".telete").exists());

    let unrelated = Project::new()?;
    let other = records(&checked(unrelated.command(&["activity", "--all"]))?)?;
    assert_eq!(other.len(), 2);
    queue(&other, "queue_snapshot", &unrelated.state)?;
    Ok(())
}

#[test]
fn activity_reports_missing_bound_runtime_and_bad_config_seed() -> TestResult {
    let primary = Project::new()?;
    let missing = primary.scenario.project()?;
    checked(missing.command(&["pause"]))?;
    let saved = missing.root.join("saved-runtime");
    fs::rename(&missing.state, &saved)?;
    let absent_config = primary.root.join("missing.json");
    let mut command = primary.command(&["activity", "--all", "--include-config"]);
    command.arg(&absent_config);
    let output = bounded_output(spawn(command)?);
    let recreated = missing.state.exists();
    fs::rename(saved, &missing.state)?;
    let output = output?;
    assert!(!recreated);
    assert_eq!(output.status.code(), Some(1));
    let report = records(std::str::from_utf8(&output.stdout)?)?;
    assert!(report.iter().any(|record| {
        record["type"] == "discovery_error"
            && record["source"] == "config"
            && record["path"] == json!(absent_config)
    }));
    queue(&report, "queue_snapshot", &primary.state)?;
    let error = queue(&report, "queue_error", &missing.state)?;
    assert_eq!(
        error["queue"]["common_git_dir"],
        json!(missing.repo.join(".git"))
    );
    assert_eq!(error["error"], "shared queue runtime is missing");
    Ok(())
}

#[test]
fn activity_keeps_retained_failure_attention_outside_the_outcome_window() -> TestResult {
    let project = Project::new()?;
    fs::write(
        project.root.join("telete.json"),
        r#"{"repo":"repo","state":"state","queue":"repository","check":{"program":"/bin/sh","args":["-c","echo private-output-marker; exit 1"],"env":{"PRIVATE":"private-env-marker"}}}"#,
    )?;
    let receipt = checked(project.command(&["submit"]))?;
    let id = job_id(&receipt)?;
    let wait = bounded_output(spawn(project.command(&["wait", id]))?)?;
    assert_eq!(wait.status.code(), Some(1));
    wait_for_worker_ownership(&project.state, false)?;

    // Later cancellations do not supersede the retained failure.
    let mut db = rusqlite::Connection::open(project.state.join("queue.sqlite3"))?;
    let write = db.transaction()?;
    for sequence in 2..=129 {
        write.execute(
            "INSERT INTO completions(id,phase,sequence,updated) VALUES(?,'cancelled',?,0)",
            rusqlite::params![format!("cancelled-{sequence}"), sequence],
        )?;
    }
    write.commit()?;
    let output = checked(project.command(&["activity"]))?;
    assert!(!output.contains("private-output-marker"));
    assert!(!output.contains("private-env-marker"));
    let report = records(&output)?;
    let snapshot = queue(&report, "queue_snapshot", &project.state)?;
    assert_eq!(
        snapshot["attention"],
        json!([{"kind":"inspect_failure","job_id":id}])
    );
    let outcomes = snapshot["recent_outcomes"]
        .as_array()
        .ok_or("missing outcomes")?;
    assert_eq!(outcomes.len(), 128);
    assert_eq!(outcomes[0]["sequence"], 129);
    assert_eq!(outcomes[127]["sequence"], 2);
    Ok(())
}

fn wait_for_refresh(path: &Path, predicate: impl Fn(&[Value]) -> bool) -> TestResult {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let output = fs::read_to_string(path)?;
        // The observer can be partway through writing the final line.
        if let Some((complete, _)) = output.rsplit_once('\n')
            && predicate(&records(complete)?)
        {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(format!("activity refresh timed out: {output}").into());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn activity_reports_busy_queue_independently_and_follow_recovers() -> TestResult {
    let primary = Project::new()?;
    let busy = primary.scenario.project()?;
    checked(busy.command(&["pause"]))?;
    let db = rusqlite::Connection::open(busy.state.join("queue.sqlite3"))?;
    db.execute_batch("BEGIN EXCLUSIVE;")?;

    let output = bounded_output(spawn(primary.command(&["activity", "--all"]))?)?;
    assert_eq!(output.status.code(), Some(1));
    let reported = records(std::str::from_utf8(&output.stdout)?)?;
    queue(&reported, "queue_snapshot", &primary.state)?;
    let error = queue(&reported, "queue_error", &busy.state)?;
    assert!(
        error["error"]
            .as_str()
            .ok_or("missing read error")?
            .contains("locked")
    );

    let path = primary.root.join("activity.jsonl");
    let command = primary.command(&["activity", "--all", "--follow"]);
    let stdout = fs::File::options()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&path)?;
    let child = cli_child::spawn_to(command, stdout)?;
    let observed = (|| -> TestResult {
        wait_for_refresh(&path, |records| {
            queue(records, "queue_error", &busy.state).is_ok()
        })?;
        db.execute_batch("ROLLBACK;")?;
        wait_for_refresh(&path, |records| {
            queue(records, "queue_snapshot", &busy.state)
                .is_ok_and(|snapshot| snapshot["paused"] == true && snapshot["refresh"] != 1)
        })
    })();
    rustix::process::kill_process(child.pid(), rustix::process::Signal::INT)?;
    assert_eq!(bounded_output(child)?.status.code(), Some(130));
    observed
}

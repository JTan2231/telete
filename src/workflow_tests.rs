// Included in manager::tests to exercise the configured queue lifecycle.

fn script(path: &Path, body: &str) -> Result<()> {
    fs::write(path, format!("#!/bin/sh\nset -eu\n{body}\n"))?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
    Ok(())
}

fn record_commit(repo: &Path) -> Result<CommitId> {
    let repo = git2::Repository::open(repo)?;
    CommitId::new(crate::test_support::record(&repo, &[], "Fixture source")?.to_string())
}

fn fixture_command(
    action: &str,
    env: impl IntoIterator<Item = (String, String)>,
) -> crate::workflow::WorkflowCommand {
    let mut env: BTreeMap<_, _> = env.into_iter().collect();
    env.insert("FIXTURE_ACTION".into(), action.into());
    crate::workflow::WorkflowCommand {
        program: std::env::current_exe().expect("fixture executable"),
        args: crate::test_support::workflow_args(),
        env,
        timeout_seconds: Some(20),
    }
}

fn fixture() -> Result<(tempfile::TempDir, ProjectConfig, CommitId)> {
    let temporary = crate::test_support::tempdir()?;
    let directory = temporary.path();
    let repo = directory.join("project");
    fs::create_dir(&repo)?;
    let paths = Paths::selected(directory.join("state"), false)?;
    crate::test_support::init(&repo)?;
    fs::write(repo.join("payload.txt"), "selected source\n")?;
    script(&repo.join("check.sh"), "cat payload.txt >> \"$MARKER\"")?;
    let commit = record_commit(&repo)?;
    let project = ProjectConfig {
        repo,
        state: paths.root.clone(),
        queue: QueueMode::Repository,
        workflow: Workflow {
            fix: None,
            amend_fix: false,
            analyze: None,
            repair: None,
            max_auto_repairs: 1,
            amend_repair: false,
            check: crate::workflow::WorkflowCommand {
                program: "check.sh".into(),
                args: Vec::new(),
                timeout_seconds: Some(10),
                env: BTreeMap::from([(
                    "MARKER".into(),
                    paths.root.join("observed").display().to_string(),
                )]),
            }
            .into(),
            change_base: None,
            prepare: None,
            deploy: None,
            wake: None,
            wake_interval_seconds: crate::workflow::default_wake_interval_seconds(),
            batch: None,
            integration: None,
            parameters: json!({"suite":"fixture"}),
        },
    };
    Ok((temporary, project, commit))
}

fn enqueue(project: &ProjectConfig, revision: &str) -> Result<(Paths, String)> {
    let paths = select(project, true)?;
    let value = submit(
        &paths,
        &project.repo,
        revision,
        project.workflow.clone(),
        project.queue,
    )?;
    Ok((paths, value["id"].as_str().context("submitted id")?.into()))
}

fn finish_run(paths: &Paths, id: &str) -> Result<Value> {
    for _ in 0..8 {
        worker_once(paths)?;
        let value = status(paths, Some(id))?;
        if matches!(
            value["phase"].as_str(),
            Some("succeeded" | "failed" | "cancelled" | "blocked")
        ) {
            return Ok(value);
        }
    }
    bail!("fixture workflow did not finish")
}

#[test]
fn cold_start_is_unpaused_and_read_only_status_creates_nothing() -> Result<()> {
    let (_temporary, project, _) = fixture()?;
    let paths = select(&project, false)?;
    assert!(!project.state.exists());
    assert_eq!(status(&paths, None)?["queue"], json!([]));
    assert_eq!(maintenance_status(&paths)?["held"], false);
    assert_eq!(crate::broker::status(&paths)?["executions"], json!([]));
    assert!(!project.state.exists());
    let (paths, id) = enqueue(&project, "HEAD")?;
    assert!(!Store::open(&paths.root)?.paused()?);
    assert_eq!(finish_run(&paths, &id)?["phase"], "succeeded");
    for implicit in ["cargo", "targets", "cache"] {
        assert!(!paths.root.join(implicit).exists());
    }
    Ok(())
}

#[test]
fn source_is_resolved_at_submission_and_success_discards_details() -> Result<()> {
    let (_temporary, project, original) = fixture()?;
    let (paths, id) = enqueue(&project, "HEAD")?;
    assert_eq!(status(&paths, Some(&id))?["commit"], original.0);
    fs::write(project.repo.join("payload.txt"), "later source\n")?;
    let later = record_commit(&project.repo)?;
    fs::write(project.repo.join("payload.txt"), "dirty caller\n")?;
    script(&project.repo.join("check.sh"), "exit 88")?;
    fs::write(project.repo.join("untracked"), "caller only")?;
    worker_once(&paths)?;
    let checkout = paths.job(&id).join("worktree");
    assert_eq!(git::commit(&paths, &checkout, "HEAD")?, original);
    assert!(!checkout.join("untracked").exists());
    let completion = finish_run(&paths, &id)?;
    assert_eq!(completion["phase"], "succeeded");
    for detail in ["commit", "workflow", "runs", "environment"] {
        assert!(completion.get(detail).is_none());
    }
    assert!(!paths.job(&id).exists());
    assert!(Store::open(&paths.root)?.jobs()?.is_empty());
    assert_eq!(crate::broker::status(&paths)?["executions"], json!([]));
    assert!(git::ref_value(&paths, &project.repo, &git::private_ref(&id)?)?.is_none());
    assert_eq!(git::commit(&paths, &project.repo, "HEAD")?, later);
    assert_eq!(
        fs::read_to_string(project.repo.join("payload.txt"))?,
        "dirty caller\n"
    );
    assert_eq!(
        fs::read_to_string(paths.root.join("observed"))?,
        "selected source\n"
    );
    Ok(())
}

#[test]
fn linked_checkouts_submit_in_one_order_with_their_selected_workflows() -> Result<()> {
    let (temporary, project, original) = fixture()?;
    let (paths, first) = enqueue(&project, "HEAD")?;
    let linked = temporary.path().join("feature");
    crate::test_support::worktree(&project.repo, "feature", &linked, &original.0)?;
    fs::write(linked.join("payload.txt"), "feature source\n")?;
    let selected = record_commit(&linked)?;
    let mut workflow = project.workflow.clone();
    workflow.check.single_mut().program = "/bin/sh".into();
    workflow.check.single_mut().args = vec![
        "-c".into(),
        "printf '%s: ' \"$MODE\" >> \"$MARKER\"; cat payload.txt >> \"$MARKER\"".into(),
    ];
    workflow
        .check
        .single_mut()
        .env
        .insert("MODE".into(), "feature workflow".into());
    let value = submit(&paths, &linked, "HEAD", workflow, project.queue)?;
    let second = value["id"].as_str().context("second id")?;
    assert_eq!(value["commit"], selected.0);
    assert!(paths.job(second).join("worktree").is_dir());
    let queued = status(&paths, None)?;
    assert_eq!(queued["queue"][0]["id"], first);
    assert_eq!(queued["queue"][1]["id"], second);
    assert_eq!(queued["queue"][0]["commit"], original.0);
    assert_eq!(finish_run(&paths, &first)?["phase"], "succeeded");
    assert_eq!(status(&paths, Some(second))?["phase"], "queued");
    assert_eq!(finish_run(&paths, second)?["phase"], "succeeded");
    assert_eq!(
        fs::read_to_string(paths.root.join("observed"))?,
        "selected source\nfeature workflow: feature source\n"
    );
    Ok(())
}

#[test]
fn accepted_source_survives_removal_of_the_queue_origin_checkout() -> Result<()> {
    let (temporary, mut project, original) = fixture()?;
    let primary = project.repo.clone();
    let linked = temporary.path().join("feature");
    crate::test_support::worktree(&primary, "feature", &linked, &original.0)?;
    project.repo = linked.clone();
    let (paths, id) = enqueue(&project, "HEAD")?;
    assert_eq!(Store::open(&paths.root)?.config()?.repository, linked);
    assert!(paths.job(&id).join("worktree").is_dir());
    crate::test_support::remove_worktree(&primary, &linked)?;
    assert!(!linked.exists());
    assert_eq!(finish_run(&paths, &id)?["phase"], "succeeded");
    assert_eq!(
        fs::read_to_string(paths.root.join("observed"))?,
        "selected source\n"
    );
    assert!(!paths.job(&id).exists());
    assert!(git::ref_value(&paths, &primary, &git::private_ref(&id)?)?.is_none());
    Ok(())
}

#[test]
fn failure_keeps_logs_and_modified_workspace_until_a_newer_run_finishes() -> Result<()> {
    let (_temporary, mut project, source) = fixture()?;
    *project.workflow.check.single_mut() = crate::workflow::WorkflowCommand {
        program: "/bin/sh".into(),
        args: vec![
            "-c".into(),
            "printf output; printf diagnostic >&2; printf generated > extra; exit 7".into(),
        ],
        env: BTreeMap::new(),
        timeout_seconds: Some(10),
    };
    let (paths, failed_id) = enqueue(&project, "HEAD")?;
    let failed = finish_run(&paths, &failed_id)?;
    assert_eq!(failed["phase"], "failed");
    assert_eq!(failed["commit"], source.0);
    assert_eq!(failed["runs"][0]["result"]["exit_code"], 7);
    assert_eq!(failed["runs"][0]["result"]["stderr"], "diagnostic");
    assert_eq!(failed["runs"][0]["result"]["stdout"], "output");
    assert_eq!(
        fs::read_to_string(paths.job(&failed_id).join("worktree/extra"))?,
        "generated"
    );
    assert!(paths.job(&failed_id).join("workflow-check-0.log").is_file());
    assert!(!Store::open(&paths.root)?.paused()?);
    project.workflow.check.single_mut().program = "/usr/bin/true".into();
    project.workflow.check.single_mut().args.clear();
    let (_, cancelled) = enqueue(&project, "HEAD")?;
    cancel(&paths, &cancelled)?;
    worker_once(&paths)?;
    assert!(paths.job(&failed_id).exists());
    let (_, replacement) = enqueue(&project, "HEAD")?;
    assert!(paths.job(&failed_id).exists());
    assert_eq!(finish_run(&paths, &replacement)?["phase"], "succeeded");
    assert!(!paths.job(&failed_id).exists());
    assert!(status(&paths, Some(&failed_id))?.get("runs").is_none());
    assert!(status(&paths, None)?["failure"].is_null());
    assert!(git::ref_value(&paths, &project.repo, &git::private_ref(&failed_id)?)?.is_none());
    Ok(())
}

#[test]
fn a_new_failure_replaces_previous_failure_details() -> Result<()> {
    let (_temporary, mut project, _) = fixture()?;
    project.workflow.check.single_mut().program = "/usr/bin/false".into();
    let (paths, first) = enqueue(&project, "HEAD")?;
    assert_eq!(finish_run(&paths, &first)?["phase"], "failed");
    let (_, second) = enqueue(&project, "HEAD")?;
    assert_eq!(finish_run(&paths, &second)?["phase"], "failed");
    assert!(!paths.job(&first).exists());
    assert!(paths.job(&second).exists());
    assert_eq!(status(&paths, None)?["failure"]["id"], second);
    Ok(())
}

#[test]
fn queued_commands_keep_configured_overrides_without_capturing_host_environment() -> Result<()> {
    let (_temporary, mut project, _) = fixture()?;
    project.workflow.check.single_mut().program = "/bin/sh".into();
    project.workflow.check.single_mut().args =
        vec!["-c".into(), "printf '%s' \"$MODE\" >> \"$MARKER\"".into()];
    project
        .workflow
        .check
        .single_mut()
        .env
        .insert("MODE".into(), "first".into());
    let (paths, first) = enqueue(&project, "HEAD")?;
    let queued = Store::open(&paths.root)?.job(&first)?;
    assert!(serde_json::to_value(&queued)?.get("environment").is_none());
    project
        .workflow
        .check
        .single_mut()
        .env
        .insert("MODE".into(), "second".into());
    let (_, second) = enqueue(&project, "HEAD")?;
    finish_run(&paths, &first)?;
    finish_run(&paths, &second)?;
    assert_eq!(
        fs::read_to_string(paths.root.join("observed"))?,
        "firstsecond"
    );
    Ok(())
}

#[test]
fn preparation_hands_output_directory_directly_to_deployment() -> Result<()> {
    let (_temporary, mut project, _) = fixture()?;
    project.workflow.prepare = Some(crate::workflow::WorkflowCommand {
        program:"/usr/bin/python3".into(), args:vec!["-c".into(),
            "import json,os,pathlib; c=json.load(open(os.environ['TELETE_CONTEXT'])); pathlib.Path(c['outputs']['directory'],'artifact').write_text('prepared')".into()],
        env:BTreeMap::new(), timeout_seconds:Some(20),
    });
    project.workflow.deploy = Some(crate::workflow::WorkflowCommand {
        program:"/usr/bin/python3".into(), args:vec!["-c".into(),
            "import json,os,pathlib; c=json.load(open(os.environ['TELETE_CONTEXT'])); assert c['source']['commit']; a=pathlib.Path(c['inputs']['preparation'],'artifact').read_text(); pathlib.Path(os.environ['DEPLOYED']).write_text(a)".into()],
        env:BTreeMap::from([("DEPLOYED".into(), project.state.join("deployed").display().to_string())]),
        timeout_seconds:Some(20),
    });
    let (paths, id) = enqueue(&project, "HEAD")?;
    assert_eq!(finish_run(&paths, &id)?["phase"], "succeeded");
    assert_eq!(fs::read_to_string(paths.root.join("deployed"))?, "prepared");
    assert!(!paths.job(&id).exists());
    Ok(())
}

#[test]
fn cancellation_at_a_stage_boundary_never_deploys() -> Result<()> {
    let (_temporary, mut project, _) = fixture()?;
    project.workflow.deploy = Some(crate::workflow::WorkflowCommand {
        program: "/bin/sh".into(),
        args: vec!["-c".into(), "printf deployed > \"$DEPLOYED\"".into()],
        env: BTreeMap::from([(
            "DEPLOYED".into(),
            project.state.join("deployed").display().to_string(),
        )]),
        timeout_seconds: Some(10),
    });
    let (paths, id) = enqueue(&project, "HEAD")?;
    worker_once(&paths)?;
    assert_eq!(worker_once(&paths)?["phase"], "deploying");
    cancel(&paths, &id)?;
    assert_eq!(finish_run(&paths, &id)?["phase"], "cancelled");
    assert!(!paths.root.join("deployed").exists());
    Ok(())
}

#[test]
fn missing_command_is_a_retained_start_failure() -> Result<()> {
    let (_temporary, mut project, _) = fixture()?;
    project.workflow.check.single_mut().program = "missing-command".into();
    let (paths, id) = enqueue(&project, "HEAD")?;
    let value = finish_run(&paths, &id)?;
    assert_eq!(value["phase"], "failed");
    assert!(value["runs"][0]["result"]["start_error"].as_str().is_some());
    assert!(value["runs"][0]["result"]["exit_code"].is_null());
    Ok(())
}

#[test]
fn config_cannot_rebind_existing_queue_to_a_different_checkout() -> Result<()> {
    let (_temporary, project, _) = fixture()?;
    let (paths, _) = enqueue(&project, "HEAD")?;
    let before = fs::read(paths.root.join("queue.sqlite3"))?;
    let other_repo = project.repo.with_file_name("other-project");
    fs::create_dir(&other_repo)?;
    crate::test_support::init(&other_repo)?;
    let mut changed = project;
    changed.repo = other_repo;
    assert!(select(&changed, true).is_err());
    assert_eq!(fs::read(paths.root.join("queue.sqlite3"))?, before);
    Ok(())
}

#[test]
fn recovery_consumes_delayed_terminal_evidence_without_repeating_effects() -> Result<()> {
    let (_temporary, mut project, source) = fixture()?;
    project.workflow.prepare = Some(crate::workflow::WorkflowCommand {
        program: "/usr/bin/true".into(),
        args: Vec::new(),
        env: BTreeMap::new(),
        timeout_seconds: Some(10),
    });
    let (paths, id) = enqueue(&project, "HEAD")?;
    worker_once(&paths)?;
    assert_eq!(worker_once(&paths)?["phase"], "preparing");
    let store = Store::open(&paths.root)?;
    let mut job = store.job(&id)?;
    let run = job.runs[0].clone();
    let receipt = paths.job(&id).join(format!("{}.json", run.operation));
    let gate = paths
        .root
        .join("broker")
        .join(format!("{id}-{}.json", run.operation));
    let completion_path = gate.with_extension("process").join("result.json");
    let completion = fs::read(&completion_path)?;
    fs::remove_file(&completion_path)?;
    fs::remove_file(&receipt)?;
    let mut execution: Value = serde_json::from_slice(&fs::read(&gate)?)?;
    execution["state"] = json!("running");
    execution["result"] = Value::Null;
    store::atomic_json(&gate, &execution)?;
    job.phase = Phase::Checking;
    job.operation = Some(Operation {
        phase: Phase::Checking,
        name: run.operation,
        commit: source,
        result: receipt.clone(),
        started: run.stamp,
    });
    job.runs.clear();
    store.save(&mut job)?;
    let blocked = worker_once(&paths)?;
    assert_eq!(blocked["phase"], "blocked");
    assert!(recover(&paths, &id).is_err());
    assert!(resume(&paths).is_err());
    assert_eq!(worker_once(&paths)?["phase"], "blocked");
    assert!(!receipt.exists());
    assert_eq!(
        fs::read_to_string(paths.root.join("observed"))?,
        "selected source\n"
    );
    store::atomic_bytes(&completion_path, &completion)?;
    assert_eq!(recover(&paths, &id)?["phase"], "preparing");
    assert_eq!(
        fs::read_to_string(paths.root.join("observed"))?,
        "selected source\n"
    );
    assert_eq!(finish_run(&paths, &id)?["phase"], "succeeded");
    Ok(())
}

#[test]
fn cancellation_cannot_discard_a_command_with_unknown_outcome() -> Result<()> {
    let (_temporary, project, source) = fixture()?;
    let (paths, id) = enqueue(&project, "HEAD")?;
    worker_once(&paths)?;
    let store = Store::open(&paths.root)?;
    let mut job = store.job(&id)?;
    job.operation = Some(Operation {
        phase: Phase::Checking,
        name: "workflow-check-0".into(),
        commit: source,
        result: paths.job(&id).join("workflow-check-0.json"),
        started: store::now(),
    });
    store.save(&mut job)?;
    assert_eq!(worker_once(&paths)?["phase"], "blocked");
    cancel(&paths, &id)?;
    assert!(recover(&paths, &id).is_err());
    assert_eq!(worker_once(&paths)?["phase"], "blocked");
    assert!(!paths.root.join("observed").exists());
    assert!(paths.job(&id).join("worktree").exists());
    Ok(())
}

#[test]
fn store_save_preserves_cancellation_and_rejects_stale_updates() -> Result<()> {
    let (_temporary, project, _) = fixture()?;
    let (paths, id) = enqueue(&project, "HEAD")?;
    let store = Store::open(&paths.root)?;
    let mut first = store.job(&id)?;
    let mut stale = first.clone();
    store.cancel(&id)?;
    first.last_error = Some("retained".into());
    store.save(&mut first)?;
    assert!(first.cancel_requested);
    assert!(store.save(&mut stale).is_err());
    assert_eq!(store.job(&id)?.last_error.as_deref(), Some("retained"));
    Ok(())
}

fn automatic_edits(project: &mut ProjectConfig, body: &str) {
    project.workflow.fix = Some(crate::workflow::WorkflowCommand {
        program: "/bin/sh".into(),
        args: vec!["-c".into(), body.into()],
        env: BTreeMap::new(),
        timeout_seconds: Some(20),
    });
}

#[test]
fn automatic_edits_create_a_retained_telete_child_checked_and_deployed_as_source() -> Result<()> {
    let (_temporary, mut project, original) = fixture()?;
    project.workflow.fix = Some(fixture_command("stage_fix", []));
    let observer = fixture_command(
        "observe_fix",
        [(
            "MARKER".into(),
            project.state.join("source.json").display().to_string(),
        )],
    );
    *project.workflow.check.single_mut() = observer.clone();
    project.workflow.deploy = Some(observer);
    let (paths, id) = enqueue(&project, "HEAD")?;
    assert_eq!(worker_once(&paths)?["phase"], "fixing");
    let fixed = worker_once(&paths)?;
    assert_eq!(fixed["phase"], "checking");
    let derived = fixed["resulting_commit"]
        .as_str()
        .context("resulting commit")?;
    assert_ne!(derived, original.0);
    {
        let repo = git2::Repository::open(&project.repo)?;
        let commit = repo.find_commit(git2::Oid::from_str(derived)?)?;
        assert_eq!(commit.parent_count(), 1);
        let parent = commit.parent(0)?;
        assert_eq!(parent.id().to_string(), original.0);
        for signature in [commit.author(), commit.committer()] {
            assert_eq!(signature.name()?, "Telete");
            assert_eq!(signature.email()?, "telete@localhost");
        }
        let diff = repo.diff_tree_to_tree(Some(&parent.tree()?), Some(&commit.tree()?), None)?;
        let changed: Vec<_> = diff.deltas().map(|delta| delta.new_file().path()).collect();
        assert_eq!(changed, [Some(Path::new("payload.txt"))]);
        let entry = commit.tree()?.get_path(Path::new("payload.txt"))?;
        assert_eq!(repo.find_blob(entry.id())?.content(), b"corrected source\n");
    }
    assert_eq!(fixed["stages"][0]["commit"], original.0);
    assert_eq!(fixed["stages"][1]["commit"], derived);
    let completion = finish_run(&paths, &id)?;
    assert_eq!(completion["phase"], "succeeded");
    assert_eq!(completion["commit"], original.0);
    assert_eq!(completion["resulting_commit"], derived);
    assert_eq!(completion["result_ref"], git::result_ref(&id)?);
    assert!(!paths.job(&id).exists());
    assert_eq!(
        git::commit(&paths, &project.repo, &git::result_ref(&id)?)?.0,
        derived
    );
    assert_eq!(git::commit(&paths, &project.repo, "main")?, original);
    let context: Value = serde_json::from_slice(&fs::read(paths.root.join("source.json"))?)?;
    assert_eq!(context["stage"], "deploy");
    assert_eq!(context["source"]["commit"], derived);
    Ok(())
}

#[test]
fn amend_fix_preserves_submitted_history_and_uses_the_retained_replacement() -> Result<()> {
    let (_temporary, mut project, base) = fixture()?;
    let repo = git2::Repository::open(&project.repo)?;
    fs::write(project.repo.join("payload.txt"), "submitted change\n")?;
    let original = crate::test_support::record(&repo, &["payload.txt"], "Subject\n\nBody\n")?;
    project.workflow.amend_fix = true;
    project.workflow.fix = Some(fixture_command("stage_fix", []));
    let context_path = project.state.join("source.json");
    *project.workflow.check.single_mut() = fixture_command(
        "observe_fix",
        [("MARKER".into(), context_path.display().to_string())],
    );
    let (paths, id) = enqueue(&project, "HEAD")?;
    let completion = finish_run(&paths, &id)?;
    assert_eq!(completion["phase"], "succeeded");
    assert_eq!(completion["commit"], original.to_string());
    let result_ref = git::result_ref(&id)?;
    let submitted = repo.find_commit(original)?;
    let amended = repo.revparse_single(&result_ref)?.peel_to_commit()?;
    assert_ne!(amended.id(), original);
    assert_eq!(
        amended.parent_ids().collect::<Vec<_>>(),
        [git2::Oid::from_str(&base.0)?]
    );
    assert_eq!(amended.message_raw_bytes(), submitted.message_raw_bytes());
    assert_eq!(
        amended.author().name_bytes(),
        submitted.author().name_bytes()
    );
    assert_eq!(
        amended.author().email_bytes(),
        submitted.author().email_bytes()
    );
    assert_eq!(amended.author().when(), submitted.author().when());
    assert_eq!(amended.committer().name()?, "Telete");
    assert_eq!(amended.committer().email()?, "telete@localhost");
    let tree = amended.tree()?;
    let payload = tree.get_path(Path::new("payload.txt"))?;
    assert_eq!(
        repo.find_blob(payload.id())?.content(),
        b"corrected source\n"
    );
    assert!(tree.get_path(Path::new("build-output")).is_err());
    assert_eq!(repo.head()?.peel_to_commit()?.id(), original);
    assert_eq!(completion["resulting_commit"], amended.id().to_string());
    assert_eq!(completion["result_ref"], result_ref);
    assert!(!paths.job(&id).exists());
    let context: Value = serde_json::from_slice(&fs::read(context_path)?)?;
    assert_eq!(context["source"]["commit"], amended.id().to_string());
    assert_eq!(context["source"]["submitted_commit"], original.to_string());
    Ok(())
}

#[test]
fn unchanged_automatic_edits_do_not_create_empty_commits() -> Result<()> {
    for amend_fix in [false, true] {
        let (_temporary, mut project, original) = fixture()?;
        project.workflow.amend_fix = amend_fix;
        automatic_edits(&mut project, "printf generated > build-output");
        let (paths, id) = enqueue(&project, "HEAD")?;
        let completion = finish_run(&paths, &id)?;
        assert_eq!(completion["phase"], "succeeded");
        assert_eq!(completion["resulting_commit"], original.0);
        assert_eq!(
            git::commit(&paths, &project.repo, &git::result_ref(&id)?)?,
            original
        );
    }
    Ok(())
}

#[test]
fn failed_or_cancelled_validation_preserves_automatic_edits_after_cleanup() -> Result<()> {
    for fix_fails in [true, false] {
        let (_temporary, mut project, original) = fixture()?;
        automatic_edits(
            &mut project,
            if fix_fails {
                "printf corrected > payload.txt; exit 7"
            } else {
                "printf corrected > payload.txt"
            },
        );
        let (paths, id) = enqueue(&project, "HEAD")?;
        worker_once(&paths)?;
        let fixed = worker_once(&paths)?;
        let derived = fixed["resulting_commit"]
            .as_str()
            .context("retained fix")?
            .to_owned();
        assert_ne!(derived, original.0);
        if fix_fails {
            assert_eq!(fixed["phase"], "failed");
            assert_eq!(fixed["runs"][0]["result"]["exit_code"], 7);
        } else {
            cancel(&paths, &id)?;
            assert_eq!(finish_run(&paths, &id)?["phase"], "cancelled");
        }
        assert!(!paths.root.join("observed").exists());
        project.workflow.fix = None;
        let (_, replacement) = enqueue(&project, "HEAD")?;
        assert_eq!(finish_run(&paths, &replacement)?["phase"], "succeeded");
        assert!(!paths.job(&id).exists());
        assert_eq!(status(&paths, Some(&id))?["resulting_commit"], derived);
        assert_eq!(
            git::commit(&paths, &project.repo, &git::result_ref(&id)?)?.0,
            derived
        );
    }
    Ok(())
}

#[test]
fn recovery_reuses_the_retained_fix_commit_without_repeating_automatic_edits() -> Result<()> {
    let (_temporary, mut project, original) = fixture()?;
    automatic_edits(
        &mut project,
        "printf 'corrected source\\n' > payload.txt; printf effect >> \"$EFFECTS\"",
    );
    project
        .workflow
        .fix
        .as_mut()
        .context("fix command")?
        .env
        .insert(
            "EFFECTS".into(),
            project.state.join("effects").display().to_string(),
        );
    let (paths, id) = enqueue(&project, "HEAD")?;
    worker_once(&paths)?;
    worker_once(&paths)?;
    let store = Store::open(&paths.root)?;
    let mut job = store.job(&id)?;
    let derived = job.resulting_commit.clone().context("fix commit")?;
    let run = job.runs[0].clone();
    job.phase = Phase::Blocked;
    job.stopped_phase = Some(Phase::Fixing);
    job.unresolved = true;
    job.resulting_commit = None;
    job.operation = Some(Operation {
        phase: Phase::Fixing,
        name: run.operation.clone(),
        commit: original,
        result: paths.job(&id).join(format!("{}.json", run.operation)),
        started: run.stamp,
    });
    job.runs.clear();
    store.save(&mut job)?;
    assert_eq!(recover(&paths, &id)?["phase"], "checking");
    assert_eq!(store.job(&id)?.resulting_commit, Some(derived.clone()));
    assert_eq!(fs::read_to_string(paths.root.join("effects"))?, "effect");
    assert_eq!(finish_run(&paths, &id)?["resulting_commit"], derived.0);
    Ok(())
}

#[test]
fn source_changes_after_automatic_edits_fail_without_claiming_an_uncertain_command() -> Result<()> {
    let (_temporary, mut project, _) = fixture()?;
    automatic_edits(&mut project, "printf corrected > payload.txt");
    project.workflow.check.single_mut().program = "/bin/sh".into();
    project.workflow.check.single_mut().args =
        vec!["-c".into(), "printf uncommitted > payload.txt".into()];
    let (paths, id) = enqueue(&project, "HEAD")?;
    let failed = finish_run(&paths, &id)?;
    assert_eq!(failed["phase"], "failed");
    assert_eq!(failed["unresolved"], false);
    assert!(
        failed["last_error"]
            .as_str()
            .context("failure")?
            .contains("tracked source")
    );
    Ok(())
}

#[test]
fn analysis_findings_release_the_queue_and_repairs_skip_analysis() -> Result<()> {
    let (_temporary, mut project, original) = fixture()?;
    let marker = project.state.join("analysis-count");
    project.workflow.analyze = Some(
        crate::workflow::WorkflowCommand {
            program: "/bin/sh".into(),
            args: vec![
                "-c".into(),
                "printf analyzed >> \"$ANALYSIS_MARKER\"; exit 1".into(),
            ],
            env: BTreeMap::from([("ANALYSIS_MARKER".into(), marker.display().to_string())]),
            timeout_seconds: Some(10),
        }
        .into(),
    );
    let context_path = project.state.join("check-context.json");
    project.workflow.check.single_mut().args.clear();
    project.workflow.check.single_mut().program = "/bin/sh".into();
    project.workflow.check.single_mut().args = vec![
        "-c".into(),
        "cat payload.txt >> \"$MARKER\"; cat \"$TELETE_CONTEXT\" > \"$SAVED_CONTEXT\"".into(),
    ];
    project
        .workflow
        .check
        .single_mut()
        .env
        .insert("SAVED_CONTEXT".into(), context_path.display().to_string());
    let (paths, id) = enqueue(&project, "HEAD")?;
    worker_once(&paths)?;
    worker_once(&paths)?;
    let waiting = status(&paths, Some(&id))?;
    assert_eq!(waiting["phase"], "awaiting_repair");
    assert_eq!(waiting["automatic_repair"]["unavailable"], "not_configured");
    assert_eq!(waiting["analyzed_commit"], original.0);
    assert_eq!(waiting["runs"][0]["result"]["exit_code"], 1);
    assert_eq!(status(&paths, None)?["awaiting_repair"][0]["id"], id);
    assert!(Store::open(&paths.root)?.active()?.is_none());
    assert!(!needs_worker(&paths)?);
    assert!(repair(&paths, &project.repo, &id, "HEAD").is_err());

    let mut other = project.workflow.clone();
    other.analyze = None;
    other.check.single_mut().program = "/usr/bin/true".into();
    other.check.single_mut().args.clear();
    let submitted = submit(&paths, &project.repo, "HEAD", other, project.queue)?;
    let other_id = submitted["id"].as_str().context("other id")?;
    assert_eq!(finish_run(&paths, other_id)?["phase"], "succeeded");
    assert!(paths.job(&id).join("worktree").is_dir());

    fs::write(project.repo.join("payload.txt"), "agent repair\n")?;
    fs::write(project.repo.join("new-source.txt"), "new tracked file\n")?;
    let repaired = record_commit(&project.repo)?;
    let receipt = repair(&paths, &project.repo, &id, "HEAD")?;
    assert_eq!(receipt["phase"], "queued");
    assert_eq!(receipt["analyzed_commit"], original.0);
    assert_eq!(receipt["repaired_commit"], repaired.0);
    assert_eq!(receipt["stages"][1]["status"], "accepted_after_repair");
    assert_eq!(
        fs::read_to_string(paths.job(&id).join("worktree/new-source.txt"))?,
        "new tracked file\n"
    );
    let finished = finish_run(&paths, &id)?;
    assert_eq!(finished["phase"], "succeeded");
    assert_eq!(finished["commit"], original.0);
    assert_eq!(finished["analyzed_commit"], original.0);
    assert_eq!(finished["repaired_commit"], repaired.0);
    assert_eq!(finished["resulting_commit"], repaired.0);
    assert_eq!(fs::read_to_string(marker)?, "analyzed");
    assert_eq!(
        fs::read_to_string(paths.root.join("observed"))?,
        "agent repair\n"
    );
    let context: Value = serde_json::from_slice(&fs::read(context_path)?)?;
    assert_eq!(context["source"]["commit"], repaired.0);
    assert_eq!(context["source"]["analyzed_commit"], original.0);
    assert_eq!(context["source"]["repaired_commit"], repaired.0);
    assert!(context["inputs"]["analysis"].as_str().is_some());
    Ok(())
}

#[test]
fn interrupted_repair_handoff_reuses_its_selected_commit() -> Result<()> {
    let (_temporary, mut project, original) = fixture()?;
    project.workflow.analyze = Some(
        crate::workflow::WorkflowCommand {
            program: "/usr/bin/false".into(),
            args: vec![],
            env: BTreeMap::new(),
            timeout_seconds: Some(10),
        }
        .into(),
    );
    let (paths, id) = enqueue(&project, "HEAD")?;
    worker_once(&paths)?;
    worker_once(&paths)?;
    fs::write(project.repo.join("payload.txt"), "repaired\n")?;
    let repaired = record_commit(&project.repo)?;
    let store = Store::open(&paths.root)?;
    let mut job = store.job(&id)?;
    job.repaired_commit = Some(repaired.clone());
    store.save(&mut job)?;
    git::advance(
        &paths,
        &project.repo,
        &git::result_ref(&id)?,
        Some(&original),
        &repaired,
    )?;
    // A reset can stop after changing HEAD but before restoring every tracked file.
    let checkout = git2::Repository::open(paths.job(&id).join("worktree"))?;
    checkout.reset(
        &checkout.revparse_single(&repaired.0)?,
        git2::ResetType::Hard,
        None,
    )?;
    fs::write(
        paths.job(&id).join("worktree/payload.txt"),
        "partial reset\n",
    )?;
    assert!(cancel(&paths, &id).is_err());
    assert_eq!(
        repair(&paths, &project.repo, &id, "HEAD")?["phase"],
        "queued"
    );
    assert_eq!(finish_run(&paths, &id)?["phase"], "succeeded");
    Ok(())
}

#[test]
fn waiting_analysis_can_be_cancelled_and_analyzer_start_errors_still_fail() -> Result<()> {
    let (_temporary, mut project, _) = fixture()?;
    project.workflow.analyze = Some(
        crate::workflow::WorkflowCommand {
            program: "/usr/bin/false".into(),
            args: vec![],
            env: BTreeMap::new(),
            timeout_seconds: Some(10),
        }
        .into(),
    );
    let (paths, id) = enqueue(&project, "HEAD")?;
    worker_once(&paths)?;
    worker_once(&paths)?;
    assert_eq!(cancel(&paths, &id)?["phase"], "cancelled");
    worker_once(&paths)?;
    assert!(!paths.job(&id).exists());
    project
        .workflow
        .analyze
        .as_mut()
        .context("analysis")?
        .single_mut()
        .program = "/missing/telete-analyzer".into();
    let (_, failed) = enqueue(&project, "HEAD")?;
    assert_eq!(finish_run(&paths, &failed)?["phase"], "failed");
    assert!(
        status(&paths, None)?["awaiting_repair"]
            .as_array()
            .context("waiting list")?
            .is_empty()
    );
    Ok(())
}

#[test]
fn build_repairs_repeat_only_the_check_and_preserve_the_original_analysis() -> Result<()> {
    let (_temporary, mut project, original) = fixture()?;
    let marker = project.state.join("analysis-count");
    project.workflow.analyze = Some(
        crate::workflow::WorkflowCommand {
            program: "/bin/sh".into(),
            args: vec![
                "-c".into(),
                "printf analyzed >> \"$ANALYSIS_MARKER\"".into(),
            ],
            env: BTreeMap::from([("ANALYSIS_MARKER".into(), marker.display().to_string())]),
            timeout_seconds: Some(10),
        }
        .into(),
    );
    project.workflow.check.single_mut().program = "/bin/sh".into();
    project.workflow.check.single_mut().args =
        vec!["-c".into(), "test \"$(cat payload.txt)\" = done".into()];
    let (paths, id) = enqueue(&project, "HEAD")?;
    for _ in 0..3 {
        worker_once(&paths)?;
    }
    assert_eq!(status(&paths, Some(&id))?["phase"], "awaiting_repair");
    assert_eq!(status(&paths, Some(&id))?["stopped_phase"], "checking");
    fs::write(project.repo.join("payload.txt"), "still broken\n")?;
    let first = record_commit(&project.repo)?;
    repair(&paths, &project.repo, &id, "HEAD")?;
    worker_once(&paths)?;
    worker_once(&paths)?;
    let waiting = status(&paths, Some(&id))?;
    assert_eq!(waiting["phase"], "awaiting_repair");
    assert_eq!(waiting["resulting_commit"], first.0);
    assert!(repair(&paths, &project.repo, &id, &original.0).is_err());
    fs::write(project.repo.join("payload.txt"), "done\n")?;
    let final_source = record_commit(&project.repo)?;
    repair(&paths, &project.repo, &id, "HEAD")?;
    let completion = finish_run(&paths, &id)?;
    assert_eq!(completion["phase"], "succeeded");
    assert_eq!(completion["analyzed_commit"], original.0);
    assert_eq!(completion["repaired_commit"], final_source.0);
    assert_eq!(fs::read_to_string(marker)?, "analyzed");
    Ok(())
}

fn automatic_check_repair(project: &mut ProjectConfig, replacement: &str) {
    project.workflow.check.single_mut().program = "/bin/sh".into();
    project.workflow.check.single_mut().args = vec!["-c".into(),
        "if [ \"$(cat payload.txt)\" = done ]; then cat payload.txt >> \"$MARKER\"; else printf stdout; printf stderr >&2; exit 7; fi".into()];
    project.workflow.repair = Some(fixture_command(
        "repair",
        [
            (
                "ATTEMPTS".into(),
                project.state.join("repair-attempts").display().to_string(),
            ),
            (
                "DIAGNOSTICS".into(),
                project.state.join("repair-input").display().to_string(),
            ),
            ("REPLACEMENT".into(), replacement.into()),
        ],
    ));
}

#[test]
fn automatic_repair_consumes_failed_check_output_and_rechecks_its_commit() -> Result<()> {
    let (_temporary, mut project, original) = fixture()?;
    automatic_check_repair(&mut project, "done");
    let (paths, id) = enqueue(&project, "HEAD")?;
    let completion = finish_run(&paths, &id)?;
    assert_eq!(completion["phase"], "succeeded");
    assert_eq!(completion["commit"], original.0);
    let repaired = git::commit(&paths, &project.repo, &git::result_ref(&id)?)?;
    assert_eq!(completion["repaired_commit"], repaired.0);
    assert_eq!(completion["resulting_commit"], repaired.0);
    assert_eq!(
        git::commit(&paths, &project.repo, &format!("{repaired}^"))?,
        original
    );
    assert_eq!(git::commit(&paths, &project.repo, "HEAD")?, original);
    assert_eq!(fs::read(paths.root.join("repair-input"))?, b"stdoutstderr");
    assert_eq!(fs::read_to_string(paths.root.join("observed"))?, "done\n");
    Ok(())
}

#[test]
fn amend_repair_replaces_the_failed_source_independently_of_amend_fix() -> Result<()> {
    for amend_fix in [false, true] {
        let (_temporary, mut project, original) = fixture()?;
        project.workflow.amend_fix = amend_fix;
        project.workflow.amend_repair = true;
        automatic_edits(
            &mut project,
            "printf 'still broken\\n' > payload.txt; printf fixed >> check.sh",
        );
        automatic_check_repair(&mut project, "done");
        let (paths, id) = enqueue(&project, "HEAD")?;
        assert_eq!(worker_once(&paths)?["phase"], "fixing");
        let fixed = worker_once(&paths)?;
        let fixed_sha = fixed["resulting_commit"].as_str().context("fixed commit")?;
        let completion = finish_run(&paths, &id)?;
        assert_eq!(completion["phase"], "succeeded");
        assert_eq!(completion["commit"], original.0);

        let repo = git2::Repository::open(&project.repo)?;
        let result = repo
            .revparse_single(&git::result_ref(&id)?)?
            .peel_to_commit()?;
        let parent_ids = result.parent_ids().collect::<Vec<_>>();
        if amend_fix {
            assert!(parent_ids.is_empty());
        } else {
            assert_eq!(parent_ids, [git2::Oid::from_str(&original.0)?]);
        }
        let accepted_sha = completion["repaired_commit"]
            .as_str()
            .context("accepted repair")?;
        assert_ne!(accepted_sha, result.id().to_string());
        let accepted = repo.find_commit(git2::Oid::from_str(accepted_sha)?)?;
        assert_eq!(accepted.parent_id(0)?.to_string(), fixed_sha);
        assert_eq!(accepted.tree_id(), result.tree_id());
        assert_eq!(completion["resulting_commit"], result.id().to_string());
        let check = result.tree()?.get_path(Path::new("check.sh"))?;
        assert!(repo.find_blob(check.id())?.content().ends_with(b"fixed"));
        assert_eq!(fs::read_to_string(paths.root.join("observed"))?, "done\n");
        assert_eq!(
            fs::read_to_string(paths.root.join("repair-attempts"))?,
            "repair"
        );
    }
    Ok(())
}

#[test]
fn identical_repair_tree_gets_a_fresh_check_of_the_same_commit() -> Result<()> {
    let (_temporary, mut project, original) = fixture()?;
    project.workflow.amend_repair = true;
    project.workflow.analyze = Some(
        crate::workflow::WorkflowCommand {
            program: "/usr/bin/true".into(),
            args: vec![],
            env: BTreeMap::new(),
            timeout_seconds: Some(10),
        }
        .into(),
    );
    project.workflow.check.single_mut().program = "/bin/sh".into();
    project.workflow.check.single_mut().args = vec!["-c".into(),
        "if [ -f \"$MARKER\" ]; then printf second >> \"$MARKER\"; else printf first > \"$MARKER\"; exit 1; fi".into()];
    let (paths, id) = enqueue(&project, "HEAD")?;
    worker_once(&paths)?;
    worker_once(&paths)?;
    assert_eq!(worker_once(&paths)?["phase"], "awaiting_repair");
    let accepted = record_commit(&project.repo)?;
    let queued = repair(&paths, &project.repo, &id, &accepted.0)?;
    assert_eq!(queued["repaired_commit"], accepted.0);
    assert_eq!(queued["resulting_commit"], original.0);
    assert_eq!(queued["stages"][2]["status"], "pending");
    assert_eq!(finish_run(&paths, &id)?["phase"], "succeeded");
    assert_eq!(
        fs::read_to_string(paths.root.join("observed"))?,
        "firstsecond"
    );
    Ok(())
}

#[test]
fn subsequent_manual_repair_uses_the_amended_result_as_its_base() -> Result<()> {
    let (_temporary, mut project, original) = fixture()?;
    project.workflow.amend_repair = true;
    project.workflow.analyze = Some(
        crate::workflow::WorkflowCommand {
            program: "/usr/bin/false".into(),
            args: vec![],
            env: BTreeMap::new(),
            timeout_seconds: Some(10),
        }
        .into(),
    );
    project.workflow.check.single_mut().program = "/bin/sh".into();
    project.workflow.check.single_mut().args =
        vec!["-c".into(), "test \"$(cat payload.txt)\" = done".into()];
    let (paths, id) = enqueue(&project, "HEAD")?;
    worker_once(&paths)?;
    assert_eq!(worker_once(&paths)?["phase"], "awaiting_repair");

    fs::write(project.repo.join("payload.txt"), "still broken\n")?;
    let first = record_commit(&project.repo)?;
    let receipt = repair(&paths, &project.repo, &id, &first.0)?;
    assert_eq!(receipt["phase"], "queued");
    assert_eq!(receipt["repaired_commit"], first.0);
    let result = receipt["resulting_commit"]
        .as_str()
        .context("amended repair")?;
    assert_ne!(result, first.0);
    worker_once(&paths)?;
    let waiting = worker_once(&paths)?;
    assert_eq!(waiting["phase"], "awaiting_repair");
    assert_eq!(waiting["analyzed_commit"], original.0);
    assert_eq!(waiting["runs"][1]["commit"], result);

    fs::write(project.repo.join("payload.txt"), "done\n")?;
    let stale_base = record_commit(&project.repo)?;
    assert!(repair(&paths, &project.repo, &id, &stale_base.0).is_err());
    let repo = git2::Repository::open(&project.repo)?;
    let revised = repo.revparse_single(&git::result_ref(&id)?)?;
    repo.checkout_tree(&revised, None)?;
    repo.set_head_detached(revised.id())?;
    fs::write(project.repo.join("payload.txt"), "done\n")?;
    let second = record_commit(&project.repo)?;
    assert_eq!(
        repair(&paths, &project.repo, &id, &second.0)?["phase"],
        "queued"
    );
    let completion = finish_run(&paths, &id)?;
    assert_eq!(completion["phase"], "succeeded");
    assert_eq!(completion["analyzed_commit"], original.0);
    assert_eq!(completion["repaired_commit"], second.0);
    let result = repo
        .revparse_single(&git::result_ref(&id)?)?
        .peel_to_commit()?;
    assert_ne!(result.id().to_string(), second.0);
    assert_eq!(result.parent_count(), 0);
    assert_eq!(completion["resulting_commit"], result.id().to_string());
    Ok(())
}

#[test]
fn automatic_repair_runs_once_before_a_failed_recheck_waits_for_manual_repair() -> Result<()> {
    let (_temporary, mut project, original) = fixture()?;
    automatic_check_repair(&mut project, "still broken");
    let (paths, id) = enqueue(&project, "HEAD")?;
    for _ in 0..8 {
        worker_once(&paths)?;
        if status(&paths, Some(&id))?["phase"] == "awaiting_repair" {
            break;
        }
    }
    let waiting = status(&paths, Some(&id))?;
    assert_eq!(waiting["phase"], "awaiting_repair", "{waiting:#}");
    let runs = waiting["runs"].as_array().context("recorded commands")?;
    assert_eq!(runs.len(), 3);
    let repaired = git::commit(&paths, &project.repo, &git::result_ref(&id)?)?;
    assert_eq!(runs[0]["stage"], "check");
    assert_eq!(runs[0]["commit"], original.0);
    assert_eq!(runs[1]["stage"], "repair");
    assert_eq!(runs[1]["commit"], original.0);
    assert_eq!(runs[2]["stage"], "check");
    assert_eq!(runs[2]["commit"], repaired.0);
    assert_eq!(waiting["repaired_commit"], repaired.0);
    assert!(Store::open(&paths.root)?.active()?.is_none());

    let repo = git2::Repository::open(&project.repo)?;
    let selected = repo.revparse_single(&repaired.0)?;
    repo.checkout_tree(&selected, None)?;
    repo.set_head_detached(selected.id())?;
    fs::write(project.repo.join("payload.txt"), "done\n")?;
    let manual = record_commit(&project.repo)?;
    assert_eq!(
        repair(&paths, &project.repo, &id, &manual.0)?["phase"],
        "queued"
    );
    let completion = finish_run(&paths, &id)?;
    assert_eq!(completion["phase"], "succeeded");
    assert_eq!(completion["repaired_commit"], manual.0);
    Ok(())
}

#[test]
fn automatic_repairs_share_the_limit_between_analysis_and_checks_at_the_same_sha() -> Result<()> {
    let (_temporary, mut project, original) = fixture()?;
    automatic_check_repair(&mut project, "selected source");
    project.workflow.amend_repair = true;
    project.workflow.max_auto_repairs = 2;
    project.workflow.analyze = Some(serde_json::from_value(json!([
        {"id":"lint","program":"/bin/sh","args":["-c","printf stdout; exit 1"]},
        {"id":"format","program":"/bin/sh","args":["-c","printf stderr >&2; exit 7"]},
        {"id":"docs","program":"/usr/bin/true"}
    ]))?);
    let (paths, id) = enqueue(&project, "HEAD")?;
    for _ in 0..12 {
        if worker_once(&paths)?["phase"] == "awaiting_repair" {
            break;
        }
    }
    let waiting = status(&paths, Some(&id))?;
    assert_eq!(waiting["phase"], "awaiting_repair", "{waiting:#}");
    assert_eq!(waiting["next_action"], "repair");
    assert_eq!(waiting["automatic_repair"]["used"], 2);
    assert_eq!(waiting["automatic_repair"]["limit"], 2);
    assert_eq!(
        waiting["automatic_repair"]["unavailable"],
        "limit_exhausted"
    );
    assert_eq!(waiting["analyzed_commit"], original.0);
    assert_eq!(waiting["resulting_commit"], original.0);
    assert_eq!(
        git::commit(&paths, &project.repo, &git::result_ref(&id)?)?,
        original
    );
    let runs = waiting["runs"].as_array().context("recorded commands")?;
    let stages = runs
        .iter()
        .filter_map(|run| run["stage"].as_str())
        .collect::<Vec<_>>();
    assert_eq!(
        stages,
        [
            "analyze", "analyze", "analyze", "repair", "check", "repair", "check"
        ]
    );
    assert!(runs.iter().all(|run| run["commit"] == original.0));
    assert_ne!(runs[3]["operation"], runs[5]["operation"]);
    assert_ne!(runs[4]["operation"], runs[6]["operation"]);
    let retry = &runs[5]["command"]["context"]["value"];
    let prior = &retry["inputs"]["repair"]["history"][0];
    assert_eq!(prior["stage"], "analyze");
    assert_eq!(prior["before_commit"], original.0);
    assert_eq!(prior["after_commit"], original.0);
    assert_eq!(prior["accepted_commit"], retry["source"]["repaired_commit"]);
    assert_ne!(prior["accepted_commit"], original.0);
    assert_eq!(
        prior["failures"],
        json!([
            {"command_id":"lint", "operation":runs[0]["operation"],
             "diagnostic_path":paths.job(&id).join("workflow-analyze-0.log")},
            {"command_id":"format", "operation":runs[1]["operation"],
             "diagnostic_path":paths.job(&id).join("workflow-analyze-1.log")}
        ])
    );
    assert!(Store::open(&paths.root)?.active()?.is_none());

    fs::write(project.repo.join("payload.txt"), "still broken\n")?;
    let manual = record_commit(&project.repo)?;
    repair(&paths, &project.repo, &id, &manual.0)?;
    worker_once(&paths)?;
    let waiting = worker_once(&paths)?;
    assert_eq!(waiting["phase"], "awaiting_repair");
    assert_eq!(waiting["automatic_repair"]["used"], 2);
    assert_eq!(
        fs::read_to_string(paths.root.join("repair-attempts"))?,
        "repairrepair"
    );
    Ok(())
}

#[test]
fn alternating_failures_keep_recent_repairs_and_their_diagnostic_paths() -> Result<()> {
    for (combined, limit) in [(true, 3_usize), (false, 6)] {
        let (_temporary, mut project, base) = fixture()?;
        let check = serde_json::from_value(json!([{
            "id":"lint", "program":"/bin/sh", "args":["-c",
                "if grep -q 'no default' payload.txt; then
                    printf 'too many required' >&2
                else
                    printf 'default forbidden'
                fi
                exit 1"]
        }]))?;
        let repair = fixture_command("alternating_repair", []);
        if combined {
            batch_workflow(&mut project, &base);
            let batch = project.workflow.batch.as_mut().context("batch")?;
            batch.max_auto_repairs = limit.try_into()?;
            batch.check = Some(check);
            batch.repair = Some(repair);
        } else {
            project.workflow.max_auto_repairs = limit.try_into()?;
            project.workflow.check = check;
            project.workflow.repair = Some(repair);
        }
        let (paths, id) = enqueue(&project, "HEAD")?;
        for _ in 0..32 {
            if matches!(
                worker_once(&paths)?["phase"].as_str(),
                Some("failed" | "awaiting_repair")
            ) {
                break;
            }
        }
        let result = status(&paths, Some(&id))?;
        let (stage, budget) = if combined {
            assert_eq!(result["phase"], "failed");
            ("release_check", &result["release"]["automatic_repair"])
        } else {
            assert_eq!(result["phase"], "awaiting_repair");
            ("check", &result["automatic_repair"])
        };
        assert_eq!(budget["used"], limit);
        assert_eq!(budget["unavailable"], "limit_exhausted");
        let runs = result["runs"].as_array().context("runs")?;
        let first = runs
            .iter()
            .position(|run| run["stage"] == stage)
            .context("first check")?;
        let runs = &runs[first..];
        assert_eq!(runs.len(), 2 * limit + 1);
        let mut history = Vec::new();
        for (index, triple) in runs.windows(3).step_by(2).enumerate() {
            let [check, repair, recheck] = triple else {
                unreachable!()
            };
            let context = &repair["command"]["context"]["value"];
            let omitted = index.saturating_sub(4);
            assert_eq!(
                context["inputs"]["repair"],
                json!({
                    "attempt":index + 1, "limit":limit, "omitted":omitted, "history":history[omitted..]
                })
            );
            let operation = check["operation"].as_str().context("check operation")?;
            let log = paths.job(&id).join(format!("{operation}.log"));
            assert_eq!(
                fs::read_to_string(&log)?,
                ["default forbidden", "too many required"][index % 2]
            );
            history.push(json!({
                "attempt":index + 1,
                "stage":stage,
                "operation":repair["operation"],
                "before_commit":check["commit"],
                "after_commit":recheck["commit"],
                "accepted_commit":recheck["commit"],
                "output_directory":context["outputs"]["directory"],
                "failures":[{"command_id":"lint", "operation":operation, "diagnostic_path":log}]
            }));
        }
    }
    Ok(())
}

#[test]
fn zero_automatic_repairs_sends_the_first_failed_check_to_manual_repair() -> Result<()> {
    let (_temporary, mut project, original) = fixture()?;
    automatic_check_repair(&mut project, "done");
    project.workflow.max_auto_repairs = 0;
    let (paths, id) = enqueue(&project, "HEAD")?;
    worker_once(&paths)?;
    let waiting = worker_once(&paths)?;
    assert_eq!(waiting["phase"], "awaiting_repair");
    assert_eq!(waiting["automatic_repair"]["used"], 0);
    assert_eq!(waiting["automatic_repair"]["limit"], 0);
    assert_eq!(
        waiting["automatic_repair"]["unavailable"],
        "limit_exhausted"
    );
    assert_eq!(waiting["runs"][0]["commit"], original.0);
    assert!(!paths.root.join("repair-attempts").exists());

    fs::write(project.repo.join("payload.txt"), "done\n")?;
    let manual = record_commit(&project.repo)?;
    repair(&paths, &project.repo, &id, &manual.0)?;
    assert_eq!(finish_run(&paths, &id)?["phase"], "succeeded");
    assert!(!paths.root.join("repair-attempts").exists());
    Ok(())
}

#[test]
fn recovery_finishes_an_automatic_repair_handoff_without_rerunning_the_command() -> Result<()> {
    for amend_repair in [false, true] {
        let (_temporary, mut project, _) = fixture()?;
        project.workflow.amend_repair = amend_repair;
        automatic_check_repair(&mut project, "done");
        project.workflow.max_auto_repairs = 2;
        project.workflow.analyze = Some(project.workflow.check.clone());
        project.workflow.check.single_mut().args = vec![
            "-c".into(),
            r#"if [ ! -f "$MARKER" ]; then
                touch "$MARKER"; printf stdout; printf stderr >&2; exit 1
            fi
            cat payload.txt >> "$MARKER""#
                .into(),
        ];
        let (paths, id) = enqueue(&project, "HEAD")?;
        for _ in 0..2 {
            worker_once(&paths)?;
            assert_eq!(worker_once(&paths)?["phase"], "repairing");
            assert_eq!(worker_once(&paths)?["phase"], "queued");
        }
        let store = Store::open(&paths.root)?;
        let mut job = store.job(&id)?;
        let repaired = job
            .repaired_commit
            .clone()
            .context("selected repair commit")?;
        let result = job.resulting_commit.clone().context("repair result")?;
        assert_eq!(repaired != result, amend_repair);
        let run = job.runs.pop().context("repair execution")?;
        assert_eq!(run.stage, "repair");
        let request = serde_json::to_value(&run.command)?;
        let context = &request["context"]["value"];
        assert_eq!(context["inputs"]["repair"]["attempt"], 2);
        assert_eq!(
            context["inputs"]["repair"]["history"][0]["stage"],
            "analyze"
        );

        // Stop during checkout reset for the second repair, after recording its new tip.
        job.phase = Phase::Blocked;
        job.stopped_phase = Some(Phase::Repairing);
        job.unresolved = true;
        job.resulting_commit = Some(run.commit.clone());
        if amend_repair {
            job.repaired_commit = Some(serde_json::from_value(
                context["source"]["repaired_commit"].clone(),
            )?);
            job.repair_handoff = Some(RepairHandoff {
                input: repaired.clone(),
                result: result.clone(),
            });
        }
        job.operation = Some(Operation {
            phase: Phase::Repairing,
            name: run.operation.clone(),
            commit: run.commit,
            result: paths.job(&id).join(format!("{}.json", run.operation)),
            started: run.stamp,
        });
        store.save(&mut job)?;
        fs::write(
            paths.job(&id).join("worktree/payload.txt"),
            "partial reset\n",
        )?;

        assert_eq!(status(&paths, Some(&id))?["automatic_repair"]["used"], 2);
        // A changed history cannot be substituted for the admitted request.
        // Even a request without history must match the broker's original.
        let path = crate::invocation::directory(&paths, &job, &run.operation)?.join("request.json");
        let mut changed = request.clone();
        changed["context"]["value"]["inputs"]["repair"]["attempt"] = json!(1);
        store::atomic_json(&path, &changed)?;
        assert!(recover(&paths, &id).is_err());
        changed["context"]["value"]["inputs"]
            .as_object_mut()
            .context("repair inputs")?
            .remove("repair");
        store::atomic_json(&path, &changed)?;
        assert!(recover(&paths, &id).is_err());
        store::atomic_json(&path, &request)?;
        let recovered = recover(&paths, &id)?;
        assert_eq!(recovered["automatic_repair"]["used"], 2);
        assert_eq!(recovered["runs"][3]["command"], request);
        let completion = finish_run(&paths, &id)?;
        assert_eq!(completion["phase"], "succeeded");
        assert_eq!(completion["repaired_commit"], repaired.0);
        assert_eq!(completion["resulting_commit"], result.0);
        assert_eq!(
            fs::read_to_string(paths.root.join("repair-attempts"))?,
            "repairrepair"
        );
        assert_eq!(fs::read_to_string(paths.root.join("observed"))?, "done\n");
    }
    Ok(())
}

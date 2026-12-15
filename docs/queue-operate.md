# Operate Telete

Telete runs committed repository workflows on macOS. By default, projects
under the same macOS account share one serial queue. The project config selects
required check commands and optional fix, analysis, repair, preparation,
deployment, and wake commands. Telete owns scheduling and execution
records. Configured commands own the meaning of their checks, outputs, and
deployment effects.

## Select a project

Every public command takes `--config` naming a project JSON file. The config path
can be absolute or relative to the current directory. Its `repo` and `state`
paths are required; relative values resolve against the config file's directory.
Paths are normalized to absolute paths.

```json
{
  "repo": ".",
  "state": ".telete",
  "check": {
    "program": "ci/check.sh",
    "args": [],
    "env": {},
    "timeout_seconds": null
  },
  "parameters": {"suite": "all"}
}
```

Submit committed source for background execution:

```sh
telete --config telete.json submit
```

Add `--follow` to observe the submitted job. Ctrl-C stops observation without
cancelling work. Use `cancel JOB` for an explicit cancellation request.

No initialization command or pre-existing runtime directory is needed. The first
queue mutation creates runtime state on demand and binds Git's common directory
to the selected config's absolute `state` path. A fresh queue permits admission.
Telete rejects reusing a populated runtime directory with a different repository.

The private state directory holds the operational queue, private checkouts,
command records, output files, and Telete's temporary files. Ignore it in Git
when it is inside the project. State must be user-owned and private. It is
operational data, not project configuration or a permanent job archive.

`activity`, `status`, `wait`, `gates`, and `maintenance status` do not initialize missing
runtime state. Without a shared queue binding, a missing runtime directory has
no queued work. If a binding exists but its runtime directory or queue database
is missing, operations fail and require restoration of the operational state.

## Create worktrees

```sh
telete worktree ../feature-a --config telete.json
```

`worktree PATH` resolves `HEAD` once in the configured repository, then creates a
new branch and Git worktree at that commit. A relative destination resolves
against the invocation's current directory. The branch name is the destination's
last normalized path component and must be a valid literal Git branch name:
`../feature-a` creates `feature-a`. An existing destination or branch is an
error; Telete does not adopt an existing worktree. Uncommitted
changes stay in the source checkout. Telete records the new worktree's ownership
in Git metadata for possible cleanup after integration. Creation is independent
of the queue. Its result contains only `path`, `branch`, and `commit`.

## Choose a queue mode

Omit `queue` or set `"queue": "global"` to use one shared execution slot for
projects under the same macOS account, including submissions from different
terminals. When the slot is free, the oldest eligible submission can run.
A job holds the slot through its runnable stages, including preparation and
deployment. Work awaiting committed repairs, other batch members, or manual
integration releases the slot. When it becomes ready again, it joins behind
already waiting work.

Set `"queue": "repository"` in a project's JSON config to give its repository
an independent serial queue. It can run at the same time as a project in the
global queue or another independent repository. Configs for the same Git common
directory must agree on the mode while the repository has unfinished work.
Settle that work before submitting in a different mode.

Telete coordinates the global slot on demand. Each repository's worker runs its
commands with that worker's inherited environment. `status`, `pause`,
maintenance, and recovery operate through the selected repository config.
The private scheduler state lives at
`~/Library/Application Support/Telete/shared-queue`, in the macOS account's
home directory.

Let unfinished work submitted by older Telete versions settle across all
projects before relying on the global limit. Existing unfinished work uses
repository mode. Once it settles, the next submission selects the mode from
its config.

## Share a queue

The first queue mutation binds the Git common directory to the selected config's
absolute `state` path. Telete keeps the private binding at
`G/telete/queue.json`, where `G` is Git's common directory. From then on, the
original checkout, all linked worktrees, and all configs selecting those
checkouts use this one runtime directory. This includes manually created Git
worktrees. Separate clones have separate Git common directories and runtime
directories. They share the execution slot when both use the global queue mode.

Telete coordinates initial binding and queue ownership internally. Development
worktree creation remains independent of the queue before and after binding.

After binding, `state` remains a required config field but cannot redirect the
queue. A copied config's relative `.telete` path therefore does not create a
second queue in its checkout. Telete rejects conflicting existing runtime state
rather than combining queues.

The selected config still determines the source repository, commands, and
parameters. Use the config inside each checkout when its `repo` is relative:

```sh
telete --config ../feature-a/telete.json submit
telete --config ../feature-b/telete.json submit
telete --config telete.json status
```

These submissions join the same repository queue and retain their own selected
commits, workflows, and parameters. Passing the original checkout's config
while standing in a child still selects the original repository's `HEAD`.

Queue operation results include the effective absolute runtime directory in the
top-level `state_root` field. Preserve the shared Git repository, queue binding,
and runtime directory while work is queued, active, or unresolved.
If the binding survives but its runtime directory or queue database is missing,
restore that operational state before continuing. Telete refuses to create an
empty replacement queue behind an existing binding.

## Poll one job

```sh
telete --config telete.json --json status JOB --summary
```

Use this command for routine refreshes. It requires a job ID and reads the
same queue state as `status JOB`. For a live or retained job, it reports the
phase, source commits, timestamps, current operation, stages, repair budgets
and available actions. A batched job includes the shared `release` with its
members, blocker, failure and next action when applicable.

Each entry in `runs` identifies the stage, command ID when configured,
operation, commit and start time (`stamp` in Unix seconds). Its `result` reports
exit code, signal, timeout and any start or output collection error. The
summary omits workflow definitions, command specifications, parameters,
environment, invocation contexts and captured streams. Its size depends on
the number of commands, runs and members, independently of log size.

Read a run's `diagnostic_path` when collecting evidence. A failed job or a
job awaiting repair can also report a top-level `diagnostic_path`. For a
shared failure, use `release.failure.job` and `release.failure.diagnostic_path`.
These private files can disappear during cleanup. Use `status JOB` without
`--summary` for the retained command and separate streams. After cleanup,
both forms return the same small completion marker and any shared release
state. A pruned ID is an error.

Clients that bundle Telete, including Principia, must update their bundled
binary and opt into `--summary`. Read diagnostics while they are retained
if the client needs to save excerpts. An absent stream in a summary says
nothing about how much output the command produced.

## Report queue activity

```sh
telete --config telete.json activity --json
telete --config telete.json activity --json --all --include-config ../older/telete.json
telete --config telete.json activity --json --all --follow
```

`activity --json` observes the selected repository queue once. `--all` also
observes queues known to your macOS account through the private queue catalog
and the shared scheduler's current registrations. Repeat `--include-config
FILE` with `--all` to seed more queues. Config selection reads `repo`, `state`,
and `queue`. Relative paths follow the normal config rules. Linked worktrees and
alternate configs use the same Git common directory and its bound runtime.
An unbound config with no journal reports an empty queue. Missing or mismatched
bound runtimes produce read errors.

Queue mutations register bound runtimes in
`~/Library/Application Support/Telete/queue-catalog/queues.json`. Registration
errors are reported on standard error independently of the mutation. A later
mutation tries registration again. An older idle queue can be absent from the
catalog and scheduler. Supply its config to observe it now, or make a later
queue mutation to register it. Observation itself leaves the runtime, binding,
catalog, and workers alone.

Each refresh emits compact, newline-delimited JSON on standard output. Every
record has `version: 1`, a `type`, a `refresh` number starting at 1 for the
invocation, and `observed_at` in Unix epoch milliseconds. The stream has four
record types.

| `type` | Contents |
| --- | --- |
| `shared_slot` | The recorded `holder`, sampled once for the refresh. It is `null` when no holder is recorded. A holder gives `state_root`, `job`, and `current_boot`. A record from a previous boot is visible with `current_boot: false`. |
| `queue_snapshot` | Queue identity, `queue_mode`, `paused`, `maintenance_owners`, `attention`, `running`, `waiting`, `recent_outcomes`, and `releases`. |
| `queue_error` | Queue identity and an `error` message when an individual queue cannot be read. |
| `discovery_error` | A `source` of `config`, `catalog`, or `shared_scheduler`, the source `path` when available, and an `error` message. A scheduler read error leaves the shared slot unknown for that refresh. |

Queue records identify the queue with `queue.common_git_dir` and
`queue.state_root`. The Git common directory can be `null` if a scheduler
registration's journal cannot identify it. Each queue timestamp is the start of
that queue's read. `read_duration_ms` is the elapsed time spent reading and
projecting the queue. Each snapshot uses one read-only journal transaction with
a short busy timeout. The scheduler has its own observation time. Queues may
change between observations. Telete flushes records as reads finish, so queue
records can arrive in any order within a refresh.

`running` and `waiting` describe unfinished jobs. A summary identifies the job
with `id`, `sequence`, `updated` in Unix epoch seconds, and its durable `phase`.
It can also carry a `stage`, correlated `operation`, retained source identities,
and a `diagnostic_path`. An `operation` gives its `id`, source `commit`, and
`started` time in Unix epoch seconds. Source fields include `commit` for the
submitted source and any retained `resulting_commit`, `analyzed_commit`,
`repaired_commit`, `release_commit`, `integration_base`, `merged_commit`, and
`deployed_commit`. Diagnostic files can disappear after the refresh.
Summaries omit commands, parameters, environment, command context, and captured
output.

Waiting jobs give a `reason` object. `ready` means no blocker was observed for
the next local claim. `paused`, `maintenance`, `active_wakes`, and
`cancellation_pending` describe conditions in the selected queue.
`queue_order`, `release_member`, `earlier_release`, and `release_settlement`
include the relevant `job_id` and `phase`. `shared_slot` gives the holder's
`state_root` and `job_id`. `unresolved_command`, `manual_repair`, and
`manual_integration` give the affected `job_id`.

`attention` lists action objects with a `kind` and the exact `job_id` to use with
the affected queue's config. Action kinds are `recover`, `repair`, `merge`,
`retry`, and `inspect_failure`. A release can also point to a retained attempt
with an `observe_retry` action.

`recent_outcomes` contains up to 128 retained terminal jobs and completion
markers, newest queue sequence first. A job keeps the same queue and job IDs
when cleanup leaves only a marker. Retained failures can appear in `attention`
even when their outcomes fall outside that window. `releases` gives one summary
per retained shared release. The release `id` is its leader's job ID. Member
entries give `id` and their own `phase` when retained, including during
settlement. The summary can include `phase`, `candidate_commit`, a `failure`
with its `job` and `stage`, and `retry_of` or `retry_id` links.
`membership_partial` is true when only surviving receipts identify the
membership. Older receipts and pruned records can leave optional fields
unavailable. `legacy_jobs` on a queue and `legacy_retry` on a release identify
pre-wake records read through reporting compatibility. Use the original
Telete version for operations that need to act on those records. Activity adds
no retention.

One-shot activity exits 0 when all reads succeed, including when work is waiting
or failed. It exits 1 if discovery or any queue read fails, after reporting the
available records. `--follow` repeats discovery and observation one second after
each refresh completes. Read errors remain in their refresh and a later refresh
can succeed. Ctrl-C exits 130 and leaves queued work and workers alone.

## Select source and commands

`submit [REVISION]` defaults to `HEAD` in the configured repository. Submission
resolves the revision once to a full commit ID and freezes the configured
workflow and parameters. Uncommitted checkout changes are not submitted. Later
config or HEAD changes do not change the submitted job.

Before reporting successful submission, Telete retains the commit and creates
its private execution checkout. Removing the submitting linked worktree does
not change this retained source; the shared Git repository and runtime must
remain available.

Submission arranges background execution without waiting for the job to finish.
Use `submit --follow` to observe the new job as well. Following does not own the
worker, and closing the terminal or interrupting observation does not cancel
submitted work.

Submission prints its job receipt before following. If worker startup fails
after the job was admitted, the receipt still identifies that job and includes
`worker_error`; the command then reports an error and exits unsuccessfully.
Inspect the admitted job rather than submitting it again. With `--follow`, a
second JSON result reports the final observation.

Each job starts from that exact commit in a clean private checkout. An optional
`fix` command edits tracked source before checks. By default, Telete records
those edits in one direct child commit with `Telete <telete@localhost>` as both
author and committer. The command keeps a detached HEAD. Telete stages existing
tracked paths with its own index, excluding untracked files and command staging.

Set `"amend_fix": true` to fold the edits into a replacement for the submitted
commit. The replacement keeps the original's ordered parents, author identity
and date, and message. Telete is the committer and the replacement is unsigned.
An identical tracked tree keeps the same SHA in either mode. The fix writes to
the private checkout and Telete refs.

Telete retains the resulting commit at `refs/telete/results/JOB`. It creates this
ref even when corrections produce no changes or the fix command fails. A failed
fix command stops the workflow after retaining its edits. If the fix amends the
submitted commit, `refs/telete/submitted/JOB` retains the original. Cancellation
and scratch cleanup preserve both refs until the project explicitly removes them.

`commit` in job status remains the submitted SHA. When a workflow retains
source for fixes, analysis, repair, or a batch, `resulting_commit` and
`result_ref` identify that source. Individual commands use the resulting
commit. Preparation and deployment use the combined source when batching or
integration selects a release candidate.
Commands after fixes must preserve HEAD and tracked source, except for automatic
repair and the selected batch composition stage. A violation fails the job.
Resuming the job consumes saved command evidence and reuses its result commit
instead of applying corrections again.

The supported workflow fields are:

| Field | Default | Meaning |
| --- | --- | --- |
| `fix` | absent | Apply tracked source corrections before checks. |
| `amend_fix` | `false` | Fold tracked fixes into a replacement for the submitted commit. |
| `analyze` | absent | Analyze the source with one command or an ordered command list and trigger repair on ordinary findings. |
| `check` | required | Build or check the resulting source with one command or an ordered command list. |
| `change_base` | primary branch | Select the Git revision to compare against for individual path-scoped CI. |
| `repair` | absent | Run a script to create a committed repair from analysis findings or a failed check's output. |
| `max_auto_repairs` | `1` | Limit automatic repair attempts for each job. Set `0` for manual repair on eligible failures. |
| `amend_repair` | `false` | Fold an accepted job repair into a replacement for the source that triggered repair. |
| `prepare` | absent | Prepare the selected release source after checks and any composition. |
| `deploy` | absent | Run after successful preceding stages. |
| `batch` | absent | Combine compatible deployment requests before preparation and deployment. |
| `integration` | automatic into `main` for deployments | Publish the exact release source on a local branch before deploying. |
| `wake` | absent | Run a project script periodically while work can progress. |
| `wake_interval_seconds` | `180` | Set the positive interval between wake calls. |
| `parameters` | `{}` | Pass the supplied object unchanged to commands. |

The normal order is optional fixes, optional analysis, check, optional release
composition and preparation, integration when enabled, and deployment when
selected. The repair command runs when eligible work needs repair. Deployment
can be selected without preparation. Unknown config and command fields are
rejected.

The two amend flags are independent and frozen at submission. Both govern
individual job stages. Combined release and merge repairs use their own
contracts.

Every command accepts `program`, optional literal `args`, optional `env`
overrides, and optional `timeout_seconds`. Arguments default to an empty array
and overrides to an empty object. A supplied timeout must be positive. Workflow
stages run in the private checkout and use an unbounded timeout when it is
omitted or null. Their programs can be absolute executable paths or normalized
paths relative to that checkout. See [periodic wakes](#wake-while-work-can-progress)
for the hook's working directory and timeout. The selected config authorizes
the commands it names.

Arguments and environment values are literal. Select a shell explicitly when
shell interpretation is needed. Environment names must start with an ASCII
letter or underscore and contain only ASCII letters, digits, or underscores.
Programs, arguments, and environment values cannot contain NUL. `TELETE_` names
are reserved for Telete; other environment variables belong to the project.

Commands inherit the managed worker's environment at launch and use ordinary
permissions with their configured overrides. Workflow stages also receive
`TELETE_CONTEXT`. The supervisor inherits the environment of the invocation
that starts it, and its workers inherit that environment. Jobs joining an
existing worker use that worker's environment. Telete does not select a toolchain,
rewrite home or cache locations, impose a filesystem sandbox, or promise
reproducible execution. If the project needs a particular environment, cache,
compiler target directory, or credential reference, select it in its commands
and configuration. Environment values are not resolved relative to the config
file and are not expanded by Telete.

### Select CI commands by changed path

`analyze`, `check`, and `batch.check` accept a single command object or a
nonempty array of command objects in execution order. Give each command in an
array an `id` that is unique within that stage. Add `inputs` to select a command
when at least one of its patterns matches a changed path. A command without
`inputs` runs for every candidate. If supplied, `inputs` must be a nonempty
array.

This example runs frontend and backend checks independently and shares one
analyzer for changes to either or both.

```json
{
  "repo": ".",
  "state": ".telete",
  "change_base": "main",
  "analyze": {
    "program": "ci/analyze.sh",
    "inputs": ["frontend/**/*.swift", "backend/**/*.go"]
  },
  "check": [
    {
      "id": "frontend",
      "program": "frontend/ci.sh",
      "inputs": ["frontend/**/*.swift"]
    },
    {
      "id": "backend",
      "program": "backend/ci.sh",
      "inputs": ["backend/**/*.go"]
    }
  ]
}
```

Patterns are normalized repository-relative paths and match case-sensitive
Git path bytes. Use `frontend/project.yml` for an exact path and `frontend/`
for every path under a directory. `*` matches zero or more bytes within one
component. A component of `**` matches zero or more components. For example,
`frontend/**/*.swift` includes Swift files directly in `frontend/` and in its
subdirectories. Add relevant shared files to each command that depends on them.
Telete looks at committed tree changes, including additions, deletions, edits,
mode changes, and both paths of a rename.

By default, individual path-scoped CI compares from the merge base of the
submitted commit and the repository's primary branch. Telete uses the enabled
integration branch, `origin/HEAD`, local `main`, or local `master`, in that
order. If it finds no primary branch, it uses the first parent of the submitted
commit or the empty tree for a root commit. Set `change_base` to a branch, tag,
or commit to select a comparison revision explicitly. For example, choose `main`
to cover multiple commits on a feature branch based on `main`. A selected
comparison revision must resolve to a commit and have a unique merge base with
the submitted commit. If the submitted commit is already the comparison tip,
its tree is the starting point, so any later automatic fixes can still match.
Telete freezes the base at submission and uses it for the life of the job,
including eligible release retries.

Telete selects analysis and check commands using the commit they will run on,
including committed automatic fixes. After a repair, a fresh check includes
the preceding check selection and any commands newly matched by the repaired
tree. A stage with an empty selection is reported as `skipped` and advances
to the next configured stage. Combined checks use the
[release comparison base](#check-and-repair-the-combined-candidate).

## Integrate before deployment

New deployment workflows default to automatic integration into local `main`.
Use `integration.branch` to select an existing literal local branch name.
`integration.mode` defaults to `automatic`. Select `manual` to wait after
preparation, or set `"integration": {"mode": "off"}` to deploy without branch
updates and development worktree cleanup. Check-only workflows and jobs already
recorded without integration keep their original behavior.
Use off for a promotion workflow whose deploy command requires the exact
previously prepared revision selected at submission.

For a manual release, authorize the prepared source with:

```sh
telete --config telete.json merge JOB
```

Supply any member job ID for a shared release. Authorization covers the entire
prepared batch. The command arranges background execution. Use a config from a
retained checkout to observe `status JOB` or `wait JOB` after Telete removes the
submitting worktree.

Telete builds the candidate in a private checkout using the destination branch
and the checked source. Batched candidates include the preceding release source.
If those two bases conflict, reconcile them before submitting again. The batch
merge repair hook handles conflicts with checked members during composition.
The configured batch check and preparation commands run on the candidate before
the destination branch advances. If the branch has moved and still needs the
candidate, Telete recomposes against the new tip and repeats those commands.
In manual mode, authorize the new candidate with `merge JOB`.
If the destination checkout is dirty, commit or set
aside the local edits, then run `merge JOB` to retry. Updates are local
fast-forwards.

After updating the branch, Telete can remove the original development worktree
and branch when it created them, their source has been integrated, and they are
still safe to remove. When the destination contains the replacement and the
submitted SHA is absent from its history, the submitting worktree remains in
place. Previously created worktrees without Telete ownership metadata remain
available for manual cleanup. `status` lists releases that need action under
`waiting_merge`. The release enters `merging` while Telete
applies the change.
`merged_commit` identifies the commit published to the destination and
`merge_cleanup` reports any cleanup that needs attention. Deployment uses the
prepared commit. A deployment failure preserves the integrated source. For a
batch, the target's release ref still names its last successful deployment.

## Batch deployment requests

Select `batch` to combine compatible deployment requests into one release.
A batch requires `deploy`. Set `batch.check` to validate the combined source
before preparation and deployment. Set `batch.repair` to repair the combined
source when that check reports an ordinary failure. Set `batch.max_auto_repairs`
to limit those attempts.

```json
{
  "repo": ".",
  "state": ".telete",
  "check": {"program": "ci/check.sh"},
  "prepare": {"program": "ci/prepare.sh"},
  "deploy": {"program": "ci/deploy.sh"},
  "batch": {
    "target": "production",
    "base": "main",
    "compose": {"program": "ci/compose.sh"},
    "merge_repair": {"program": "ci/merge-repair.sh"},
    "check": {"program": "ci/release-check.sh"},
    "repair": {"program": "ci/release-repair.sh"},
    "max_auto_repairs": 2
  }
}
```

`target` names the shared deployment destination, using one to 128 ASCII
letters, digits, underscores, or hyphens. `base` selects the initial release
source and is resolved to a commit at submission. After a successful batched
deployment, the next group uses that target's last successful release instead.
Telete pins the submitted bootstrap base at `refs/telete/jobs/base-JOB` until
request cleanup.
Use the same target for commands that deploy to the same destination. Compatible
requests have the same target, composition, merge repair, batch check, batch
repair and its limit, preparation, integration, deployment, and parameters.
Individual fixes, analysis, checks, and repair limits may differ.

With `batch.check`, the first member runs preliminary CI using its individual
analysis and check commands. These commands are read-only for tracked source.
The first passing or skipped check, or an ordinary analysis or check failure,
closes the group over compatible requests already admitted to the queue.
Composition then uses each member's submitted commit. The other members proceed
directly to the shared release, and source-changing repairs happen on the
combined candidate.
Without `batch.check`, each member runs its individual fixes, analysis, repair,
and check as configured. The first passing or skipped check closes membership,
and the group waits for the other members to complete their own CI.

An incompatible request for the same target closes the compatible segment.
Later submissions enter the next group, even if the first group has not
deployed yet. A group waiting for members does not occupy the execution slot.
A member awaiting repair keeps its group waiting while other CI can run.
Telete does not silently omit failed members or let a later release for the same
target overtake a pending one.

Cancelling any frozen member cancels the group at a safe boundary. Complete an
interrupted repair handoff on any member before cancelling. A group with a
failed member and a member awaiting repair stays pending until explicit
cancellation, preserving the repair evidence.

The first ready job identifies the release. The configured `compose` command
runs in its private checkout, starting at the group's release base. Its context
contains `inputs.batch.base` and `inputs.batch.members` in queue order. Every
member includes `job_id`, its composition input `commit`, `submitted_commit`,
`analyzed_commit`, `repaired_commit`, and `parameters`. The composition input
is the submitted commit with `batch.check` and the individually checked commit
otherwise. A combined-release composer can use the member parameters to select
the systems to validate. Project commands own the merge policy, conflicts,
release identifiers, and package format.

The compose command must leave a clean, detached HEAD at the combined commit
and write that full commit ID to `outputs.directory/commit`. The commit must
descend from the release base and every member's composition input. Telete
retains it at `refs/telete/releases/RELEASE`. These ancestry checks establish
which source was included. Configured commands own the release's domain success
claims.

For example, a project using `jq` can make this `ci/compose.sh` executable and
commit it in its base source:

```sh
#!/bin/sh
set -eu
jq -r '.inputs.batch.members[].commit' "$TELETE_CONTEXT" |
while IFS= read -r revision; do
    git -c user.name=Telete -c user.email=telete@localhost \
        -c core.hooksPath=/dev/null -c commit.gpgSign=false \
        merge --no-edit "$revision"
done
git rev-parse HEAD > "$(jq -r '.outputs.directory' "$TELETE_CONTEXT")/commit"
```

### Repair a composition conflict

Set `batch.merge_repair` to run a command when an ordinary nonzero `compose`
exit leaves an unresolved Git merge of one member. The
command runs in the same checkout and reads the compose command's captured
standard output followed by its standard error. Its context provides the
pre-merge HEAD as `inputs.merge.head` and the member commit as
`inputs.merge.member`.

Resolve the conflict and commit the merge in that checkout. Leave a clean
tracked tree at detached HEAD. The merge commit must have exactly two parents,
in order: the pre-merge HEAD and the member commit. Telete runs `compose` again
from the repaired HEAD with a new execution identity and preserves the completed
member checks. Make the compose command continue from its current HEAD. Another
member conflict can invoke the hook again. A known hook failure or an invalid
merge commit fails the release.

### Check and repair the combined candidate

`batch.check` runs at stage `release_check` on the composed candidate. With
`inputs` configured, Telete compares the candidate's tree with the recorded
release base, which is the last successful deployment for the target or the
initial `batch.base`. A new composition gets a fresh selection. Each command
receives the candidate as `source.commit` and the frozen `inputs.batch.members`
list. Include any analysis, tests, or builds required to validate that candidate.
Each command must preserve the selected commit and tracked source.

To skip expensive builds after a lint failure, set `batch.check` to an
ordered list. For example, use this fragment in the batch configuration.

```json
{
  "check": [
    {"id": "lint", "program": "ci/lint.sh"},
    {"id": "build", "program": "ci/build.sh"}
  ]
}
```

The first failure stops the attempt. After a repair the fresh check starts
with lint. If a single script runs both commands, that script controls
whether a failed lint stops the build.

When the check exits with an ordinary failure, Telete may run the configured
`batch.repair` command at stage `release_repair` in the same checkout. Standard
input contains that check's captured stdout followed by stderr. The repair
must leave a clean tracked tree at detached HEAD with a new commit descended
from the failed candidate. Telete retains that commit as the candidate and
runs a fresh batch check with the preceding selection and any newly matched
commands. The repair command can inspect [prior attempts](#use-prior-repair-attempts)
for this composition.

`batch.max_auto_repairs` is a nonnegative integer that defaults to `1` and is
frozen at submission. Set it to `0` to disable the combined repair command.
Each recorded repair execution uses one attempt for that composition. When
the destination branch moves and Telete recomposes, the new composition gets
the full limit. Known repair command failures and invalid repair commits fail
the release. An ordinary combined check failure also fails the release if the
hook is absent or its limit is exhausted. Merge conflict repairs follow the
`batch.merge_repair` contract. Before preparation, every selected combined check
must pass or the stage must record an empty selection. Any project manifest
that records the candidate SHA must account for source changes made by repair.

### Observe the release

Status distinguishes each member's source from `release_commit`, and
`release_id` links members to their shared outcome. Members wait in
`waiting_release` with the leader's `release_phase`. The leader runs `composing`,
optionally `repairing_merge`, then any `checking_release` and `repairing_release`,
preparation, integration when enabled, and deployment.
`wait` and `submit --follow` observe the requested deployment through that shared
outcome. Individual submitted, analyzed, and repaired identities remain intact.
The `release` object in job status includes the frozen members, shared phase,
candidate commit when available, and any blocker or next action. For a job
action such as `merge`, `repair`, or `recover`, `release.blocker.job`
identifies the job to act on. Queue-wide status lists live shared releases
under `releases`. A failure summary records the failing job, stage, and reason.
Its diagnostic path is available while the log is retained.
Detailed job status reports the combined repair count and limit in
`release.automatic_repair`. The failure reason identifies an exhausted limit.

Run `telete --config telete.json retry JOB` with any member ID to queue a new
attempt of a known failed release. The receipt links each new job to its original
member. Repeating the request from any original member returns the same
attempt. If that attempt fails, use one of its member IDs to retry it.
The retry includes the frozen membership and repair limits, starts with fresh
repair counts, and composes against the release base and integration branch
selected when it runs. With combined CI it
uses the original submitted commits. A retry of individual CI regenerates
check outputs for previously checked members from their checked commits, and
runs CI for any member without a passing check. Private analysis and fix outputs
from the old attempt are subject to normal cleanup. A failure from an older
Telete worker may lack enough retained input to retry.

A successful composition is required for deployment. The existing cancellation
and command recovery rules apply to release work. Missing terminal evidence
never authorizes replay. Release refs survive checkout cleanup, and
`refs/telete/releases/targets/TARGET` retains the latest confirmed release source.
Successful completion markers preserve the checked, merged, and shared release
identities when present. A shared failure retains the leader and actual failed-member
diagnostics until a newer workflow succeeds or fails. Bounded settled receipts
retain the shared failure summary and retry information. Preserve durable
packages and release records in project outputs.

Telete 0.5 reads earlier queue records. Let a 0.4 worker settle before submitting
batched workflows, and keep 0.5 or later while batching records remain.
Let an earlier worker settle before using batch checks or release retries.

## Command results and context

Check success requires successful completion of every selected command for the
selected commit. A failed check command stops the attempt. If no commands
match, Telete records the stage as `skipped` and advances the workflow.
Preparation and deployment success likewise require successful completion of
their selected commands. An ordinary analysis failure or an ordinary check
failure with analysis or repair configured enters the repair flow. An eligible
composition conflict triggers a configured merge repair. Other failures stop
the job. Commands own output formats and any stronger claim about the systems
they change.

Before launching a command, Telete records its execution identity, selected
executable, arguments, working directory, explicit environment overrides,
timeout, any standard input, and context. The inherited environment is not
frozen or retained.
`TELETE_CONTEXT` names the private JSON context file. Recorded context must match
before launch. Retaining the exact command lets recovery reconcile the same
execution instead of constructing another command from current settings.
Detailed status for live jobs shows the comparison base, selected command IDs,
and their results. After cleanup, Telete keeps a compact completion marker.

The context contains the job and operation identity, stage, checkout,
`source.commit`, parameters, inputs, and outputs. Commands from a stage array
also receive their configured `command_id`. For a workflow with fixes,
analysis, repair, or batching,
`source.submitted_commit` preserves the submitted SHA and `source.result_ref`
names the retained result. `source.commit` identifies the submitted source in
the fix command and the resulting source in later individual commands.
Composition selects the starting HEAD. Merge repair selects the pre-merge HEAD.
Batch check and repair, preparation, and deployment select the combined release
source.
`source.checked_commit` preserves the individual source for batched commands
and for integrated preparation and deployment. `source.release_id` identifies
a frozen group.

`outputs.directory` names the private output directory for the command. With
fixes selected, `inputs.fix` is null during fixes and names the completed fix
command's output directory in subsequent commands. When preparation was selected and succeeded,
`inputs.preparation` contains its absolute output directory; otherwise it is
null. Telete
defines no package or installation format.

With analysis selected, `source.analyzed_commit` identifies the analyzed source
from the analysis stage onward. After accepted repairs, `source.repaired_commit`
identifies the accepted revision. `source.commit` selects the effective source
for individual commands, including the replacement when `amend_repair` folds
the repair into its base. For a single analysis object, `inputs.analysis` is
null during analysis and names its output directory in later stages when
available. With an analysis array, `inputs.analysis_outputs` maps completed
analysis command IDs to their output directories. Analysis outputs remain
available after agent repair.

Workflow stage standard input is closed except during automatic, batch, and
merge repair.
A known terminal exit remains known if output collection fails. Collection
failure is a separate observation.
A program that fails to start has a recorded start-error result. Neither failure
authorizes another launch under the same execution identity.

## Repair a failed analysis or check

The optional `analyze` stage runs after automatic fixes and before `check`.
Each selected command must preserve the same commit and tracked source. A known
nonzero exit without a signal, timeout, start error, or output collection error
is an ordinary finding. Telete collects ordinary findings in command order and
enters repair after the analysis commands finish. A process or
source-preservation failure stops the workflow. An ordinary `check` failure
also triggers repair if `analyze` or `repair` is configured. The commands own the
meaning of their findings.

### Automatic repair

Set the optional `repair` command in the workflow, for example
`"repair": {"program": "ci/repair.sh"}`. `max_auto_repairs` sets a nonnegative
integer limit, defaults to `1`, and is frozen at submission. Analysis and all
checks share the same limit for that job. Set `0` to send eligible failures
directly to manual repair. The job shows `repairing` while the command uses the
execution slot. Standard input contains the failing check command's captured
stdout followed immediately by its captured stderr, or each analysis finding's
captured stdout and stderr in execution order.

The script runs in the job's private checkout. It must exit successfully
with a clean tracked tree and a new descendant commit at detached HEAD.
Telete accepts that commit through the same handoff as `repair JOB REVISION`
and requeues the job for a fresh check using the accepted source. The original
analysis evidence remains available. A known script failure or invalid repair
commit fails the job and retains diagnostics. Each
recorded automatic repair execution uses one attempt. Recovery reconciles the
same execution and counts it once. Missing terminal evidence leaves it blocked.
An eligible failure enters `awaiting_repair` when the hook is absent or the
job has used all its attempts.

### Use prior repair attempts

For `repair` and `release_repair`, read `inputs.repair` from `TELETE_CONTEXT`.
The one-based `attempt` counts the current invocation. The `limit` is frozen
at submission. The `history` array lists up to four previous accepted automatic
repairs, oldest first. The first attempt has an empty array. The `omitted`
count gives the number of older attempts. Analysis and check failures share
the job's history. Combined repairs start a new history with each composition.
Merge conflict repairs use `inputs.merge` separately.

Each entry records the prior `attempt`, triggering `stage`, repair `operation`
and its private `output_directory`. The `failures` array gives each failed
command's `operation`, `command_id` (null if unconfigured) and
`diagnostic_path` in execution order. One analysis can have several findings.
The `before_commit` is the failed source, `accepted_commit` is the tip supplied
by the repair and `after_commit` is the effective source of the next check.
An amendment can produce a different SHA or keep the original SHA. Use the
operation IDs to distinguish attempts.

For example, this Bash repair script passes earlier findings and edits to
a project helper before the current diagnostics. The helper reads the report
as data, resolves the constraints together and commits its changes.

```bash
set -euo pipefail
{
  while IFS= read -r entry; do
    printf 'Earlier attempt %s\n' "$(jq -r .attempt <<<"$entry")"
    while IFS= read -r log; do
      cat "$log"
      printf '\n'
    done < <(jq -r '.failures[].diagnostic_path' <<<"$entry")
    git diff --no-ext-diff "$(jq -r .before_commit <<<"$entry")" \
      "$(jq -r .after_commit <<<"$entry")" --
  done < <(jq -c '.inputs.repair.history[]' "$TELETE_CONTEXT")
  printf 'Current findings\n'
  cat
} | ci/repair-and-commit.sh
```

Telete sends only the current diagnostics on standard input. The project
decides which prior findings and edits to use. It can save a short note in
`outputs.directory` for a later attempt. History references existing files
and commits and adds no retention.

### Manual repair

An `awaiting_repair` job releases the execution slot so other queued jobs can run.
The waiting job retains its checkout, source ref, findings, and latest failure
outputs until explicit repair or cancellation. Waiting alone does not keep a
worker running. `status` lists these jobs under `awaiting_repair`. Detailed job
status reports the count and limit in `automatic_repair` and gives `repair`
as the next action. The repair status explains whether the hook is absent or
the limit is exhausted. `wait` returns a terminal observation with exit 1 while
the job remains pending.

Base repairs on the current job source named by `result_ref`, commit them in a
development checkout, then hand off the exact revision:

```sh
telete --config telete.json repair JOB REVISION
```

The revision defaults to `HEAD` in the configured repository. It must be a new
commit descended from the current job source. Telete accepts the repair, updates
the job's result ref, and queues the same job at `check`. It preserves the
submitted and analyzed identities and the automatic repair count and limit.
An interrupted repair can be completed by
repeating `repair` with the same revision. Complete an interrupted repair before
cancelling its job. A different revision is rejected once an interrupted repair
identity has been recorded.

Set `"amend_repair": true` to use the accepted tip's final tree in a replacement
for the job source that triggered repair. This applies to automatic and manual
repairs, with the same commit metadata rules as `amend_fix`. An identical tree
keeps the source SHA and still gets a fresh check. `repaired_commit` identifies
the accepted input, retained at `refs/telete/repairs/JOB/REPAIR_SHA`. `resulting_commit`
identifies the source selected for the next check. With both flags enabled,
fixes and repairs fold into one replacement for the submitted commit. With
only `amend_repair`, repairs fold into the separate fix commit if one exists,
or into the submitted commit otherwise.

If analysis failed, its status becomes `accepted_after_repair` and the original
result remains recorded. Later commands receive the repaired source and any
original analysis outputs. Those outputs describe the originally analyzed
commit. Project commands own their final build and artifact identity rules.

Telete 0.5 reads existing 0.3 and 0.4 queue records. Let commands from an earlier
worker settle before submitting newly supported workflows. Keep 0.4 or later
while analysis or manual repair records remain, and 0.5 or later while batching
records remain. Jobs configured for automatic repair or merge repair require a
build that supports the selected hook.

Use `cancel JOB` to discard a waiting job at its safe boundary. Use `recover JOB`
to reconcile an uncertain command using matching terminal evidence.

## Wake while work can progress

Set `wake` to a command object such as `{"program": "/usr/local/bin/telete-wake"}`.
Use an absolute executable path that remains available after a development
checkout is removed. Submission saves the command and `wake_interval_seconds`
with the job. The interval defaults to 180 seconds. The hook runs from a
private runtime directory, outside the workflow checkout, execution slot, and
command gate. Its timeout defaults to 30 seconds.

The first wake is due after one interval of eligibility. Jobs can wake while
queued for normal capacity, actively running, or waiting for batch members
that can still progress. Wake calls suspend when progress requires manual
repair, manual integration, recovery, or release of a queue hold. A pause or
maintenance hold prevents new claims and allows already-running work to
continue waking. When stalled work can progress again, a fresh interval
starts. Wake calls end when work settles.

Jobs use their own hook and interval until batch membership freezes. The
release leader then owns wakes for the whole batch and keeps its next due
time when eligible. A leader without `wake` leaves the batch silent. Follower
calls already in flight can finish.

`TELETE_WAKE_CONTEXT` is the absolute path to a private JSON snapshot for the
invocation. It contains `owner_job_id`, `phase`, `release_id` when batched,
and `members` in queue order. Each member contains `job_id`, the full
`submitted_commit`, and `worktree_path`, the absolute source worktree path
recorded at submission. That path can move or disappear. `resulting_commit`
and `composition_commit` identify the known effective job source and the
selected input to release composition. Unavailable values are null. A solo
wake has one member.

Telete skips missed calls and allows one in-flight invocation per owner.
It records each invocation before launch. An uncertain invocation remains
recorded through restart. Future calls wait until Telete confirms the old
process has stopped. Hook failure and timeout leave the workflow outcome
intact. Inspect the latest retained result with `telete --json status JOB`
under `wake`. A frozen member's status reports the release leader's result.

Configure `wake` alongside `repair`, `batch.repair`, or `batch.merge_repair`.
When an automatic repair is ready, it keeps its place in the workflow and
waits for all previously admitted wakes in the repository to stop, including
any follower wakes still running after batch membership freezes. Telete skips
each beat that comes due while repair is waiting or running. The next eligible
scheduled beat can run after repair ends. Each repository coordinates this
independently, including in global queue mode.

Detailed job status gives a `wait_reason` while automatic repair waits for
wakes. Release status reports `wake` in `release.blocker.kind`. The attempt
is counted when the repair execution is recorded. Manual `repair JOB REVISION`
accepts an already-committed repair for a waiting job.

## Operate and recover work

Telete manages a background worker while unfinished work exists. The worker
waits while pause, maintenance holds, or unresolved work prevent progress, and
exits after the queue settles and cleanup finishes. Retained failure diagnostics
and settled-job markers alone do not keep a worker running. Users do not start,
stop, or restart workers.

A private supervisor restarts its worker if it exits unexpectedly while work
remains. Both processes exit after settlement and cleanup. This is not a login
service: if the supervisor itself is lost, or after logout or reboot, the next
queue mutation arranges execution again. Read-only observation does not restart
execution. Restarting a worker does not authorize another launch of an uncertain
command.

Use `status` or `status JOB` to inspect work, and `wait JOB` to observe a job
without submitting it again. Waiting has no timeout by default; supply
`--timeout 60` to limit observation. Both `wait` and `submit --follow` stop
observing when the job succeeds, fails, is cancelled, becomes blocked, or
waits for manual repair or integration.
Ctrl-C stops observation without cancelling the job. Add `--json` for compact
JSON output and structured operation errors. `wait` and `submit --follow` exit 0
only when the observed job succeeded. Failure, cancellation, blockage, waiting
for manual repair or integration, and an observation timeout use exit 1.
Ctrl-C uses exit 130.
Ordinary operation failures use exit 1; CLI syntax errors use exit 2.

Queue status reports `queue_mode`. In global mode, `shared_slot` gives the
holding job's ID as `job` and its runtime directory as `state_root`, or is
`null` when the slot is free. `waiting_for_shared_slot` is true when this
repository has eligible work and another repository holds the slot.

These operations act on the repository queue from every linked checkout. One
worker owns each repository queue. Pause, maintenance holds, cancellation,
recovery, and retained diagnostics apply across that repository's worktrees.

`pause` prevents new claims. `resume` permits claims when no maintenance hold or
unresolved work blocks admission. `cancel JOB` requests an intended stop at a
safe boundary. It cannot establish completion or discard uncertain effects of
an admitted command.

Use `recover JOB` to reconcile retained work. Recovery uses the saved command,
context, and terminal evidence. An existing execution identity can join only an
equal command, including context, explicit overrides, and timeout. Process disappearance
does not establish completion. Telete coordinates recovery with its worker and
continues remaining eligible work automatically; no worker restart is required.

An interrupted command without terminal evidence remains unresolved. Telete does
not automatically repeat or roll back its effects. Preserve the runtime
directory while work is active or unresolved. Deleting it loses the evidence
needed to distinguish completed effects from uncertain ones.

The broker serializes command execution within a repository. Equal gate
identities join the same recorded result only for the same command. Missing
terminal evidence blocks the affected repository. If the interrupted command
held the global slot, Telete holds it until it can confirm the command and its
process group have stopped, then lets other eligible repositories proceed.
`gates` exposes current diagnostic records.

Diagnostics are for current operation, not historical browsing. The latest failed
workflow retains its details and private checkout until a newer workflow
finishes successfully or fails. Cancellation does not supersede that failure.
For a failed shared release, these details include its leader and the actual
failed member's diagnostics.
Successful and cancelled jobs release their scratch files and full execution
records; superseded failures do likewise.

Telete retains at most 128 small settled-job markers containing job ID, phase,
queue sequence, and update time. Jobs with completed fixes or a successful
batched check also retain the
submitted commit, resulting commit, and result ref. Jobs with analysis also retain
the analyzed and accepted repair identities. Batched members also retain
`release_id` and `release_commit`. Integration retains `merged_commit` when
present. Markers contain no command,
parameters, environment, or output. Old markers are pruned, and `wait JOB` then
reports that the job is unavailable. Archive any project outputs through the
configured commands when they need a longer lifetime.
The retention limits apply per repository, across its worktrees.

## Coordinate maintenance

Use `maintenance hold --owner OWNER`, `maintenance status`, and
`maintenance release --owner OWNER` to coordinate queue admission during
maintenance. Release only the owner acquired by that operation. A release does
not clear operator pause or resolve an interrupted job. Pausing admission does
not drain the queue. Resuming or releasing the final hold allows eligible work
to continue automatically.

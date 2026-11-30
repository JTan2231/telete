# Telete instructions

Do not overcomplicate or overarchitect things.

Telete runs a serial queue for committed repository workflows on macOS. Every
public command selects a project config. The config owns the source repository,
commands, parameters, and initial runtime path. The first queue mutation binds
the Git common directory to one runtime path; all linked worktrees and configs
then use that shared queue. Worktree creation creates a Git branch and
worktree and records its ownership in Git metadata. It does not inspect or
change queue state. Create private runtime state on demand. No init command or
pre-existing state is required.

Telete manages worker startup and shutdown. Submission runs in the background;
following only observes work, and interrupting observation does not cancel it.
Keep one worker while unfinished work exists, including paused or blocked work,
and stop it after settlement and cleanup. Users do not manage a worker lifecycle.
A private supervisor restarts its worker; losing that supervisor or restarting
the machine requires a later queue mutation to arrange execution again.

Resolve the submitted revision once, defaulting to HEAD. An optional fix command
runs first and may edit tracked source. By default Telete commits those edits as
a direct child with Telete as author and committer. `amend_fix` folds them into a
replacement for the submitted commit. Preserve the submitted identity and the
resulting checked identity separately. Retain generated commits under normal
Git refs after scratch cleanup. Use the resulting commit for checks and release
composition. A completed analysis can wait for explicit committed agent
repairs. Waiting releases the queue slot and retains its source and diagnostics.
Continue accepted repairs after analysis. `amend_repair` folds the accepted tree
into a replacement for the source that triggered repair. Preserve analyzed and
accepted repair identities separately from the effective source.
Freeze automatic repair limits at submission. Count each recorded attempt once
per job, or per composition for combined batch repair. An eligible individual
failure at the limit waits for manual repair. An eligible combined check failure
at the limit fails the release.
By default, integrate the prepared release source into the configured local
branch before deployment. Support manual integration and disabled integration.
Clean up only Telete-created development worktrees that still safely match
their submitted work. Preserve a separate successful-deployment identity.
Preserve stage order and exact command correlation.
An interrupted command without terminal evidence remains unresolved; recovery
must not replay uncertain effects.

Configured commands own their checks, preparation, deployment, output formats,
credentials, caches, environment choices, and stronger domain success claims.
Commands use ordinary inherited environment and permissions. Reserve TELETE_
variables for Telete's context. Do not add implicit runtime environment policy or
reproducibility guarantees.

Telete owns operational queue state, private checkouts, and current execution
diagnostics. Keep retention minimal and bounded; successful runs need only a
small marker. Do not turn runtime state into a historical job archive. Keep
source and operational records private. Use ordinary Rust data types and runtime
correlation checks.

Keep dependencies standalone and the implementation focused on the configured
workflow lifecycle. Test changes with focused local Rust checks.

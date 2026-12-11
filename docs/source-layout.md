# Source layout

Telete is one standalone Rust package. `Cargo.toml` declares its dependencies and
`Cargo.lock` pins their versions. Build the command with
`cargo build --locked --bin telete`.

`src/main.rs` defines the CLI. The manager coordinates the queue lifecycle; the
store holds runtime state. The Git module uses bundled libgit2 to create private
checkouts and retain Telete-authored automatic corrections as child commits.
Invocation, process, and broker modules resolve commands, supervise execution,
and correlate results. Path helpers manage private local storage. The workflow
module validates project JSON configuration and resolves its repository and
initial runtime paths. The repository queue module resolves the shared runtime
binding in Git's common directory and registers it in the account's private
queue catalog. The activity module discovers queues and streams observations.
The activity snapshot projects a read-only journal transaction using the
manager's scheduling, release, and wake checks. The scheduler record is sampled
once per refresh. By default, repository workers share one
execution slot for the macOS account. Each repository has its own private
supervisor and worker. Development worktree creation adds a linked checkout
without opening or changing runtime state.

`ci.sh` selects this repository's `ci/workflow.json` project config, which points
to `.telete/` for runtime state. `ci/check.sh` checks formatting, runs Clippy and
tests, and checks compilation of the production CLI. After checks succeed,
`ci/install.sh` builds the release binary and installs it and the manual under
`~/.local/`, or a selected `--prefix`. The same installer supports bootstrapping
directly.

Run the unit suite with `cargo test`. Run the complete suite in parallel with
`cargo test --locked --target host-tuple --features scenario-tests`. The explicit
target puts the scenario executable under `target/<host>/debug/`. Each CLI
scenario owns a private temporary catalog and scheduler, even when CI already
holds the account's execution slot.

`Cargo.toml` owns the package version. Before committing a release,
`ci/bump-version.sh [patch|minor|major]` updates that version, its lockfile entry,
and the manual header together; patch is the default. Deployment installs the
version from the submitted commit without changing it.

An optional project `fix` command runs before analysis and checks. Optional
analysis runs once and can wait for explicit committed agent repairs while other
jobs use the queue. Repair continuation preserves original analysis evidence and
continues with the accepted source. Telete retains automatic
edits under a result ref and identifies both submitted and checked source.
Configured commands own formatter, linter, and release-version policy.

Optional deployment batching closes a group of admitted compatible requests
after the opening job's CI. With a batch check configured, the manager composes
the submitted commits and checks and repairs the combined source. Other batched
workflows compose the members' individually checked commits. With integration
enabled, the manager advances the configured local branch to the prepared
commit and cleans up eligible Telete-created worktrees before deploying it.
Git helpers retain release commits and the latest successful source for each
target. The shared report exposes the same release state from every member.
The retry manager admits a new attempt for the frozen inputs of a failed
release.

Read [Operate Telete](queue-operate.md) for the command and execution contract.

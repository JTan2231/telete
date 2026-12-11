#!/bin/sh
set -eu

repo=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd -P)
cd "$repo"
cargo fmt --all --check
cargo clippy --locked --target host-tuple --features scenario-tests --all-targets -- -D warnings -D clippy::all -D clippy::pedantic
cargo test --locked --target host-tuple --features scenario-tests
cargo check --locked --target host-tuple --bin telete

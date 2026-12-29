set windows-shell := ["cmd.exe", "/c"]

default:
    @just --list

verify:
    cargo fmt --all -- --check
    cargo --config "build.warnings='deny'" clippy --all-targets --all-features --locked

test:
    cargo nextest run --locked

run *args:
    cargo run --locked -p ene-host -- {{args}}

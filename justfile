set windows-shell := ["cmd.exe", "/c"]

default:
    @just --list

fmt:
    cargo fmt --all

verify:
    cargo fmt --all -- --check
    cargo clippy --workspace --all-targets --locked -- -D warnings

test:
    cargo nextest run --workspace --locked

build:
    cargo build --workspace --locked

[windows]
installer-windows:
    powershell.exe -NoProfile -ExecutionPolicy Bypass -File packaging/windows/build-windows-installer.ps1

run:
    cargo build --locked -p ene-host -p ene-web-search
    cargo run --locked -p ene-client

run-host:
    cargo build --locked -p ene-web-search
    cargo run --locked -p ene-host

run-client:
    cargo run --locked -p ene-client -- --connect-only

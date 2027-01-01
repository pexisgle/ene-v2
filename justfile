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

# Regenerate schemas/openapi.json and schemas/asyncapi.json from the host's routes.
schemas:
    cargo run --locked -p ene-host -- openapi --output schemas/openapi.json
    cargo run --locked -p ene-host -- asyncapi --output schemas/asyncapi.json

# Regenerate crates/ene-client-sdk/src/http/generated.rs from schemas/openapi.json.
codegen:
    cargo run --locked -p ene-codegen -- --openapi schemas/openapi.json --out crates/ene-client-sdk/src/http/generated.rs

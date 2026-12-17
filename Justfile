default:
  just --list

fmt:
  cargo fmt --all

check:
  cargo fmt --all --check
  cargo clippy --workspace --all-targets -- -D warnings

test:
  cargo test --workspace

build:
  cargo build --workspace

run:
  cargo run -p nils-cli --bin nils

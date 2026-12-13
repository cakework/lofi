default:
    @just --list

# Everything the CI check runs, in order.
ci: check release

check: fmt lint test

fmt:
    cargo fmt --all --check

lint:
    cargo clippy --workspace --all-targets --locked --offline -- -D warnings

# Unit, integration, and end-to-end suites; lofi/e2e is one workspace test target.
test:
    cargo test --workspace --locked --offline

e2e:
    cargo test -p lofi --test e2e --locked --offline

# A release build, then the same binary installed and run from its install root.
release:
    cargo build --release --locked --offline
    cargo install --path lofi --locked --offline --root target/install-smoke
    target/install-smoke/bin/lofi --version

# Downloads the crates the offline recipes need; run once after a fresh clone.
fetch:
    cargo fetch --locked

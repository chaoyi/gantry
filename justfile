# Server image the end-to-end tests run; GANTRY_TEST_IMAGE overrides the tag
e2e_image := env('GANTRY_TEST_IMAGE', 'gantry:e2e')
# Paths given to a recipe narrow the run; without them pytest runs all of tests/
pytest := 'uv run --isolated --no-project --with-requirements tests/requirements.txt pytest -c tests/pytest.ini'

default:
    @just --list

# Rust unit tests
test:
    cargo test --workspace

# Python tests that need no Docker: the gantry-test runner against a scripted peer
[positional-arguments]
test-py-unit *args:
    {{pytest}} tests/test_watch_client.py "$@"

check:
    cargo fmt --check
    cargo clippy --workspace --all-targets -- -D warnings
    cd cue && cue vet ./...

# Build the server image from this checkout, then run the Docker end-to-end tests
[positional-arguments]
e2e *args: e2e-image
    GANTRY_TEST_IMAGE={{e2e_image}} {{pytest}} "$@"

# Build the debug server image under the e2e tag
e2e-image:
    docker build --build-arg PROFILE=dev -t {{e2e_image}} .

# Run the end-to-end tests against an e2e image built earlier
[positional-arguments]
e2e-run *args:
    GANTRY_TEST_IMAGE={{e2e_image}} {{pytest}} "$@"

# Check bounded requests and reachability witnesses with TLC
spec:
    @bash spec/check.sh spec

# Require the documented counterexample for every regression model
spec-bugs:
    @bash spec/check.sh bugs

# Start the interactive readiness demo
demo:
    #!/usr/bin/env bash
    set -euo pipefail
    cd tests/fixtures/demo
    docker compose build
    docker compose up --no-start
    docker compose start gantry
    echo "  http://localhost:9090"
    docker compose logs -f gantry

demo-down:
    cd tests/fixtures/demo && docker compose down --timeout 5

# Randomized operations against the running demo (just demo)
fuzz seed='42' rounds='50':
    uv run --isolated --no-project --with-requirements tests/requirements.txt python tests/fuzz_ops.py {{seed}} {{rounds}}

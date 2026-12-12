verify: verify-py verify-rs parity-verify verify-binding-wheel

verify-py:
    #!/usr/bin/env bash
    set -euo pipefail
    uv sync --locked
    git ls-files -z --cached --others --exclude-standard -- '*.py' '*.pyi' '*.ipynb' ':(glob)**/pyproject.toml' | (
        files=()
        while IFS= read -r -d '' path; do
            if [[ -f "$path" ]]; then files+=("$path"); fi
        done
        if [[ -z "${files[0]-}" ]]; then exit 0; fi
        uv run --locked ruff format --check --force-exclude -- "${files[@]}"
        uv run --locked ruff check --force-exclude -- "${files[@]}"
    )
    uv run mypy
    uv run pytest

verify-rs:
    cargo fmt --all --check
    cargo clippy --locked --workspace --all-targets -- -D warnings
    cargo nextest run --locked --offline --workspace --no-tests=pass
    cargo test --locked --offline --workspace --doc
    cargo deny check

verify-binding-wheel:
    ./tools/verify-binding-wheel.sh

audit:
    uv run pip-audit
    cargo audit

parity-manifest := "crates/glitch-parity/Cargo.toml"

parity-verify:
    cargo fmt --manifest-path {{parity-manifest}} --check
    CARGO_TARGET_DIR="$PWD/target" cargo clippy --locked --manifest-path {{parity-manifest}} --all-targets -- -D warnings
    CARGO_TARGET_DIR="$PWD/target" cargo nextest run --locked --manifest-path {{parity-manifest}} --offline -p glitch-parity
    cargo deny --locked --manifest-path {{parity-manifest}} check

lab-bench:
    uv run --locked pytest -k lab_invariants --durations=0
    cargo nextest run --locked --offline -p glitch-lab -E 'test(lab_invariants)' --status-level pass

reference-cli page *flags:
    cargo build --locked -p glitch-cli --bin glitch
    python3 tools/reference_cli.py "$(cargo metadata --no-deps --format-version 1 | python3 -c 'import json, sys; print(json.load(sys.stdin)["target_directory"])')/debug/glitch" {{ page }} {{ flags }}

check-feeds-container *flags:
    bash deploy/check-feeds-container.sh {{ flags }}

#!/bin/sh
set -eu
cd "$(dirname "$0")"
export CARGO_INCREMENTAL=0 OPENBLAS_NUM_THREADS=1 OMP_NUM_THREADS=1
if [ ! -x .venv/bin/python ]; then python3 -m venv .venv; fi
.venv/bin/pip install --disable-pip-version-check -r requirements.txt
cargo build --manifest-path native/Cargo.toml --release --locked -j 1
exec .venv/bin/python -u run.py "$@"

# Flattened accessibility snapshots

Compare the release build with the previous shipping implementation at
903ba1a52b4a4529ab4e30dc8fcfc208fa01b844. This uses real Chromium (1920×1080,
site isolation, three cold sessions on two pinned CPUs). Both clients attach
before navigation. The receiver checks the ordered edits against a fresh full
capture on every turn, including modal close, iframe actions, and DOM edits.
The discovery denominator includes only eligible open controls; closed roots
are a refusal case, not a discovery opportunity.

From repository root (choose two allowed CPU IDs):

~~~sh
base=$(mktemp -d)
git worktree add --detach "$base" 903ba1a52b4a4529ab4e30dc8fcfc208fa01b844
mkdir -p "$base/bench/snapshot"
cp -r bench/snapshot/native "$base/bench/snapshot/"
cargo build --locked --release --manifest-path "$base/bench/snapshot/native/Cargo.toml" --bin shipping_ax
export AX_SHIPPING_BINARY="$base/bench/snapshot/native/target/release/shipping_ax"
cargo build --locked --release --manifest-path bench/snapshot/native/Cargo.toml --bin candidate_ax
python3 -m venv bench/snapshot/.venv
bench/snapshot/.venv/bin/pip install -r bench/snapshot/requirements.txt
bench/snapshot/.venv/bin/python bench/snapshot/run.py --cpus 0,1 --out bench/snapshot/results/recheck
~~~

Use a normal Chromium sandbox. Add --no-chrome-sandbox only if the isolated,
loopback-only benchmark environment cannot run the Chromium sandbox itself.

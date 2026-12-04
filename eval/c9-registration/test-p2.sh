#!/usr/bin/env bash
set -euo pipefail
umask 077

usage() {
    printf '%s\n' \
        'Usage: test-p2.sh <judge-config-name|env> <private-run-root> [--live]' \
        'Run from a clean Linux checkout. --live runs a paid development-set smoke test.' \
        'Set HATCH_C9_TEMPERATURE_ZERO=1 only if the judge accepts temperature=0.'
}

if [[ ${1:-} == --help || ${1:-} == -h ]]; then
    usage
    exit 0
fi
if [[ $# -lt 2 || $# -gt 3 || ( $# -eq 3 && ${3:-} != --live ) ]]; then
    usage >&2
    exit 2
fi
if [[ $(uname -s) != Linux ]]; then
    printf '%s\n' 'Run this script on the Linux test server.' >&2
    exit 2
fi

repo=$(git -C "$(dirname -- "${BASH_SOURCE[0]}")" rev-parse --show-toplevel)
cd -- "$repo"
if [[ -n $(git status --porcelain) ]]; then
    printf '%s\n' 'Use a clean checkout at the revision you want to verify.' >&2
    exit 2
fi
private_root=$(realpath -m -- "$2")
case "$private_root/" in
    "$repo/"*) printf '%s\n' 'Use a private run root outside the checkout.' >&2; exit 2 ;;
esac
mkdir -p -- "$private_root"
run=$(mktemp -d "$private_root/c9-p2.XXXXXXXX")
git rev-parse HEAD > "$run/commit.txt"
printf 'Private C9 P2 output: %s\n' "$run"

python3 -B eval/c9-registration/pack.py > "$run/pack.json"
cargo test --locked -p hatch-eval --lib c9_judge::tests
cargo test --locked -p hatch-cli --bin hatch commands::eval_c9_judge::tests
cargo test --locked -p hatch-llm --test openai_responses_retry

target=$(realpath -m -- "${CARGO_TARGET_DIR:-$repo/target}")
cargo build --locked -p hatch-cli --target-dir "$target"
hatch="$target/debug/hatch"
options=(--model "$1" --input eval/c9-registration/development.jsonl
    --max-calls 80 --max-tokens 800 --timeout-secs 30 --retry-transient)
if [[ ${HATCH_C9_TEMPERATURE_ZERO:-0} == 1 ]]; then
    options+=(--temperature-zero)
fi
"$hatch" eval-c9-judge "${options[@]}" --out "$run/preflight"
if [[ ${3:-} == --live ]]; then
    "$hatch" eval-c9-judge "${options[@]}" --live --out "$run/live"
fi

python3 - "$run" <<'PY'
import json
import sys
from pathlib import Path

root = Path(sys.argv[1])
preflight = json.loads((root / "preflight/judge-run.json").read_text())
if preflight["status"] != "preflight" or preflight["judge_usage"]["calls"] != 0:
    raise SystemExit("Preflight did not finish without model calls.")
if (root / "live").is_dir():
    live = json.loads((root / "live/judge-run.json").read_text())
    rows = [json.loads(line) for line in (root / "live/judge-report.jsonl").read_text().splitlines()]
    if (live["status"] != "completed"
            or live["configuration_id"] != preflight["configuration_id"]
            or live["input_sha256"] != preflight["input_sha256"]
            or live["outcomes"]["unprocessed"] != 0
            or len(rows) != live["input_cases"]
            or len({row["id"] for row in rows}) != len(rows)
            or rows[-1]["judge_usage"] != live["judge_usage"]
            or live["outcomes"]["judged"] == 0):
        raise SystemExit("Live smoke did not produce a complete, matching judge report.")
    print(json.dumps({"outcomes": live["outcomes"], "judge_usage": live["judge_usage"]}))
PY

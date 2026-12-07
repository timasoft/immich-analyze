#!/bin/bash
# Checks how entrypoint.sh maps environment variables to arguments, using a stub
# immich-analyze that prints one argument per line.
# Usage: tests/entrypoint_test.sh
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
stub_dir="$(mktemp -d)"
trap 'rm -rf "$stub_dir"' EXIT
# shellcheck disable=SC2016 # the stub expands these, not this script
printf '#!/bin/sh\nfor a in "$@"; do printf "ARG:%%s\\n" "$a"; done\n' >"$stub_dir/immich-analyze"
chmod +x "$stub_dir/immich-analyze"

failures=0

# run VAR=value...: runs the entry point in a clean environment.
run() {
    env -i PATH="$stub_dir:$PATH" "$@" bash "$root/entrypoint.sh" 2>&1
}

# expect NAME "space separated args" VAR=value...: compares the exact argument list.
expect() {
    local name="$1" want="$2" got
    shift 2
    got="$(run IMMICH_API_URL=http://immich IMMICH_API_KEY=k "$@" | sed -n 's/^ARG://p' | paste -sd' ' -)" || true
    if [[ "$got" == "$want" ]]; then
        echo "ok   $name"
    else
        echo "FAIL $name: want [$want] got [$got]"
        failures=$((failures + 1))
    fi
}

# expect_output NAME STATUS SUBSTRING VAR=value...: checks exit status and output.
expect_output() {
    local name="$1" want_status="$2" want="$3" out status=0
    shift 3
    out="$(run "$@")" || status=$?
    if [[ "$status" == "$want_status" && "$out" == *"$want"* ]]; then
        echo "ok   $name"
    else
        echo "FAIL $name: status $status, output: $out"
        failures=$((failures + 1))
    fi
}

expect "default mode is combined" "--combined"
expect "monitor mode" "--monitor" IMMICH_ANALYZE_MODE=monitor
expect "batch mode has no flag" "" IMMICH_ANALYZE_MODE=batch
expect "values with spaces stay one argument" "--combined --prompt a b c" "IMMICH_ANALYZE_PROMPT=a b c"
expect "hosts win over the deprecated name" "--combined --hosts new" IMMICH_ANALYZE_HOSTS=new IMMICH_ANALYZE_OLLAMA_HOSTS=old
expect "deprecated hosts name" "--combined --hosts old" IMMICH_ANALYZE_OLLAMA_HOSTS=old
expect "overwrite policy wins" "--combined --overwrite-policy missing-ai" IMMICH_ANALYZE_OVERWRITE_POLICY=missing-ai IMMICH_ANALYZE_OVERWRITE_EXISTING=true
expect "legacy overwrite switch" "--combined --overwrite-existing" IMMICH_ANALYZE_OVERWRITE_EXISTING=true
expect "all value options" "--combined --interface llamacpp --model-name m --thumbnail-size preview" \
    IMMICH_ANALYZE_INTERFACE=llamacpp IMMICH_ANALYZE_MODEL_NAME=m IMMICH_ANALYZE_THUMBNAIL_SIZE=preview
expect "all switches" "--combined --enrich-prompt --preserve-human --disable-ai-wrapper --no-final-output --immich-notifications --no-wait-for-immich --no-preflight-model-check" \
    IMMICH_ANALYZE_ENRICH_PROMPT=true IMMICH_ANALYZE_PRESERVE_HUMAN=true IMMICH_ANALYZE_DISABLE_AI_WRAPPER=true \
    IMMICH_ANALYZE_NO_FINAL_OUTPUT=true IMMICH_ANALYZE_IMMICH_NOTIFICATIONS=true \
    IMMICH_ANALYZE_WAIT_FOR_IMMICH=false IMMICH_ANALYZE_PREFLIGHT_MODEL_CHECK=false
expect "all numbers" "--combined --max-concurrent 1 --unavailable-duration 2 --timeout 3 --health-port 4 --api-poll-interval 5 --max-retries 6 --retry-delay-seconds 7 --breaker-failure-threshold 11 --breaker-max-cooldown 12 --wait-timeout 8 --wait-retry-interval 9 --max-image-size 10" \
    IMMICH_ANALYZE_MAX_CONCURRENT=1 IMMICH_ANALYZE_UNAVAILABLE_DURATION=2 IMMICH_ANALYZE_TIMEOUT=3 IMMICH_ANALYZE_HEALTH_PORT=4 \
    IMMICH_ANALYZE_API_POLL_INTERVAL=5 IMMICH_ANALYZE_MAX_RETRIES=6 IMMICH_ANALYZE_RETRY_DELAY_SECONDS=7 \
    IMMICH_ANALYZE_BREAKER_FAILURE_THRESHOLD=11 IMMICH_ANALYZE_BREAKER_MAX_COOLDOWN=12 \
    IMMICH_ANALYZE_WAIT_TIMEOUT=8 IMMICH_ANALYZE_WAIT_RETRY_INTERVAL=9 IMMICH_ANALYZE_MAX_IMAGE_SIZE=10
expect "bad number is skipped" "--combined" IMMICH_ANALYZE_TIMEOUT=5m

expect_output "bad number warns" 0 "ignoring IMMICH_ANALYZE_TIMEOUT" IMMICH_API_URL=u IMMICH_API_KEY=k IMMICH_ANALYZE_TIMEOUT=5m
expect_output "missing credentials" 1 "must be set"
expect_output "unknown mode" 1 "must be one of" IMMICH_API_URL=u IMMICH_API_KEY=k IMMICH_ANALYZE_MODE=nope
expect_output "outdated access mode" 1 "outdated" IMMICH_ANALYZE_DATA_ACCESS_MODE=database

if ((failures > 0)); then
    echo "$failures test(s) failed"
    exit 1
fi
echo "all entrypoint tests passed"

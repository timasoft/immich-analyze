#!/bin/bash
# Container entry point: translates IMMICH_ANALYZE_* environment variables into
# immich-analyze command line arguments, then replaces itself with the binary.
#
# IMMICH_API_URL, IMMICH_API_KEY, IMMICH_ANALYZE_API_KEY,
# IMMICH_ANALYZE_MONITOR_RETRY_ATTEMPTS, IMMICH_ANALYZE_LIMIT_TAGS and
# IMMICH_ANALYZE_IMMICH_TIMEOUT are read from the environment by the binary
# itself, so they are not turned into arguments here.
set -euo pipefail

export RUST_LOG="${RUST_LOG:-info}"

args=()

# Prints an error and stops the container.
die() {
    echo "ERROR: $*" >&2
    exit 1
}

# add_value ENV_NAME FLAG: passes "FLAG value" when the variable is non-empty.
add_value() {
    local value="${!1:-}"
    if [[ -n "$value" ]]; then
        args+=("$2" "$value")
    fi
}

# add_number ENV_NAME FLAG: like add_value, but only for non-negative integers.
# Anything else is reported and skipped, leaving the binary's default in effect.
add_number() {
    local value="${!1:-}"
    if [[ -z "$value" ]]; then
        return
    fi
    if [[ "$value" =~ ^[0-9]+$ ]]; then
        args+=("$2" "$value")
    else
        echo "WARNING: ignoring $1: not a non-negative integer (got: $value)" >&2
    fi
}

# add_switch ENV_NAME TRIGGER FLAG: passes FLAG when the variable equals TRIGGER.
add_switch() {
    if [[ "${!1:-}" == "$2" ]]; then
        args+=("$3")
    fi
}

# --- Validation --------------------------------------------------------------
if [[ -n "${IMMICH_ANALYZE_DATA_ACCESS_MODE:-}" && "${IMMICH_ANALYZE_DATA_ACCESS_MODE}" != "immich-api" ]]; then
    die "IMMICH_ANALYZE_DATA_ACCESS_MODE is outdated; remove it (Immich API mode is always used)"
fi

if [[ -z "${IMMICH_API_URL:-}" || -z "${IMMICH_API_KEY:-}" ]]; then
    die "IMMICH_API_URL and IMMICH_API_KEY must be set"
fi

# --- Mode --------------------------------------------------------------------
mode="${IMMICH_ANALYZE_MODE:-combined}"
case "$mode" in
    monitor) args+=("--monitor") ;;
    combined) args+=("--combined") ;;
    batch) ;; # batch is the binary's default and has no flag
    *) die "IMMICH_ANALYZE_MODE must be one of: monitor, combined, batch (got: $mode)" ;;
esac

# --- Options with values -----------------------------------------------------
add_value IMMICH_ANALYZE_INTERFACE --interface
if [[ -n "${IMMICH_ANALYZE_HOSTS:-}" ]]; then
    add_value IMMICH_ANALYZE_HOSTS --hosts
else
    add_value IMMICH_ANALYZE_OLLAMA_HOSTS --hosts # deprecated name
fi
add_value IMMICH_ANALYZE_MODEL_NAME --model-name
add_value IMMICH_ANALYZE_THUMBNAIL_SIZE --thumbnail-size
add_value IMMICH_ANALYZE_PROMPT --prompt

if [[ -n "${IMMICH_ANALYZE_OVERWRITE_POLICY:-}" ]]; then
    add_value IMMICH_ANALYZE_OVERWRITE_POLICY --overwrite-policy
else
    add_switch IMMICH_ANALYZE_OVERWRITE_EXISTING true --overwrite-existing
fi

# --- Switches ----------------------------------------------------------------
add_switch IMMICH_ANALYZE_ENRICH_PROMPT true --enrich-prompt
add_switch IMMICH_ANALYZE_PRESERVE_HUMAN true --preserve-human
add_switch IMMICH_ANALYZE_DISABLE_AI_WRAPPER true --disable-ai-wrapper
add_switch IMMICH_ANALYZE_NO_FINAL_OUTPUT true --no-final-output
add_switch IMMICH_ANALYZE_IMMICH_NOTIFICATIONS true --immich-notifications
add_switch IMMICH_ANALYZE_WAIT_FOR_IMMICH false --no-wait-for-immich
add_switch IMMICH_ANALYZE_PREFLIGHT_MODEL_CHECK false --no-preflight-model-check

# --- Numeric options ---------------------------------------------------------
add_number IMMICH_ANALYZE_MAX_CONCURRENT --max-concurrent
add_number IMMICH_ANALYZE_UNAVAILABLE_DURATION --unavailable-duration
add_number IMMICH_ANALYZE_TIMEOUT --timeout
add_number IMMICH_ANALYZE_HEALTH_PORT --health-port
add_number IMMICH_ANALYZE_API_POLL_INTERVAL --api-poll-interval
add_number IMMICH_ANALYZE_MAX_RETRIES --max-retries
add_number IMMICH_ANALYZE_RETRY_DELAY_SECONDS --retry-delay-seconds
add_number IMMICH_ANALYZE_BREAKER_FAILURE_THRESHOLD --breaker-failure-threshold
add_number IMMICH_ANALYZE_BREAKER_MAX_COOLDOWN --breaker-max-cooldown
add_number IMMICH_ANALYZE_WAIT_TIMEOUT --wait-timeout
add_number IMMICH_ANALYZE_WAIT_RETRY_INTERVAL --wait-retry-interval
add_number IMMICH_ANALYZE_MAX_IMAGE_SIZE --max-image-size

echo "Running immich-analyze with args: ${args[*]}"

# exec so the binary receives container signals directly.
exec immich-analyze "${args[@]}"

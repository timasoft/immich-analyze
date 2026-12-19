#!/bin/bash
set -e

# Set log level for debugging
export RUST_LOG="${RUST_LOG:-info}"

# Validate required environment variables
if [ -n "${IMMICH_ANALYZE_DATA_ACCESS_MODE:-}" ] && [ "${IMMICH_ANALYZE_DATA_ACCESS_MODE}" != "immich-api" ]; then
    echo "ERROR: IMMICH_ANALYZE_DATA_ACCESS_MODE is outdated; remove it (Immich API mode is always used)"
    exit 1
fi

if [ -z "${IMMICH_API_URL:-}" ] || [ -z "${IMMICH_API_KEY:-}" ]; then
    echo "ERROR: IMMICH_API_URL and IMMICH_API_KEY must be set"
    exit 1
fi

# Build safe arguments array
args=()

# Add mode (comma-separated combination of api, batch, and monitor).
# Strip whitespace first so an empty or whitespace-only value falls back to the default.
MODE="${IMMICH_ANALYZE_MODE//[[:space:]]/}"
MODE="${MODE:-batch,monitor}"
want_api=0
want_batch=0
want_monitor=0
combined_deprecated=0
IFS=',' read -ra modes <<< "$MODE"
for mode in "${modes[@]}"; do
    case "$mode" in
        api)
            want_api=1
            ;;
        batch)
            want_batch=1
            ;;
        monitor)
            want_monitor=1
            ;;
        combined)
            combined_deprecated=1
            want_batch=1
            want_monitor=1
            ;;
        *)
            echo "ERROR: IMMICH_ANALYZE_MODE must be a comma-separated combination of: api, batch, monitor, combined (deprecated alias for batch + monitor); got: $MODE" >&2
            exit 1
            ;;
    esac
done

if [ "$combined_deprecated" -eq 1 ]; then
    echo "WARNING: IMMICH_ANALYZE_MODE=combined is deprecated; use IMMICH_ANALYZE_MODE=batch,monitor instead" >&2
fi

if [ "$want_api" -eq 1 ]; then
    args+=("--api")
fi
if [ "$want_batch" -eq 1 ]; then
    args+=("--batch")
fi
if [ "$want_monitor" -eq 1 ]; then
    args+=("--monitor")
fi

# Add optional configuration safely
if [ -n "$IMMICH_ANALYZE_INTERFACE" ]; then
    args+=("--interface" "$IMMICH_ANALYZE_INTERFACE")
fi

if [ -n "$IMMICH_ANALYZE_HOSTS" ]; then
    args+=("--hosts" "$IMMICH_ANALYZE_HOSTS")
elif [ -n "$IMMICH_ANALYZE_OLLAMA_HOSTS" ]; then
    # Backwards compatibility
    args+=("--hosts" "$IMMICH_ANALYZE_OLLAMA_HOSTS")
fi

# api_key are read from env by clap - no need to pass explicitly

if [ -n "$IMMICH_ANALYZE_MODEL_NAME" ]; then
    args+=("--model-name" "$IMMICH_ANALYZE_MODEL_NAME")
fi

if [ -n "$IMMICH_ANALYZE_THUMBNAIL_SIZE" ]; then
    args+=("--thumbnail-size" "$IMMICH_ANALYZE_THUMBNAIL_SIZE")
fi

if [ -n "$IMMICH_ANALYZE_PROMPT" ]; then
    args+=("--prompt" "$IMMICH_ANALYZE_PROMPT")
fi

if [ -n "$IMMICH_ANALYZE_OVERWRITE_POLICY" ]; then
    args+=("--overwrite-policy" "$IMMICH_ANALYZE_OVERWRITE_POLICY")
elif [ "${IMMICH_ANALYZE_OVERWRITE_EXISTING:-false}" = "true" ]; then
    args+=("--overwrite-existing")
fi

if [ -n "$IMMICH_ANALYZE_LANG" ]; then
    args+=("--lang" "$IMMICH_ANALYZE_LANG")
fi

if [ "${IMMICH_ANALYZE_ENRICH_PROMPT:-false}" = "true" ]; then
    args+=("--enrich-prompt")
fi

if [ "${IMMICH_ANALYZE_WAIT_FOR_SMART_SEARCH:-false}" = "true" ]; then
    args+=("--wait-for-smart-search")
fi

if [ "${IMMICH_ANALYZE_PRESERVE_HUMAN:-false}" = "true" ]; then
    args+=("--preserve-human")
fi

if [ "${IMMICH_ANALYZE_DISABLE_AI_WRAPPER:-false}" = "true" ]; then
    args+=("--disable-ai-wrapper")
fi

if [ "${IMMICH_ANALYZE_NO_FINAL_OUTPUT:-false}" = "true" ]; then
    args+=("--no-final-output")
fi

if [[ "${IMMICH_ANALYZE_WAIT_FOR_IMMICH:-true}" = "false" ]]; then
    args+=("--no-wait-for-immich")
fi

if [[ "${IMMICH_ANALYZE_PREFLIGHT_MODEL_CHECK:-true}" = "false" ]]; then
    args+=("--no-preflight-model-check")
fi

# Numeric validations
if [[ "$IMMICH_ANALYZE_MAX_CONCURRENT" =~ ^[0-9]+$ ]]; then
    args+=("--max-concurrent" "$IMMICH_ANALYZE_MAX_CONCURRENT")
fi

if [[ "$IMMICH_ANALYZE_QUEUE_CAPACITY" =~ ^[0-9]+$ ]]; then
    args+=("--queue-capacity" "$IMMICH_ANALYZE_QUEUE_CAPACITY")
fi

if [[ "$IMMICH_ANALYZE_UNAVAILABLE_DURATION" =~ ^[0-9]+$ ]]; then
    args+=("--unavailable-duration" "$IMMICH_ANALYZE_UNAVAILABLE_DURATION")
fi

if [[ "$IMMICH_ANALYZE_TIMEOUT" =~ ^[0-9]+$ ]]; then
    args+=("--timeout" "$IMMICH_ANALYZE_TIMEOUT")
fi

if [[ "$IMMICH_ANALYZE_HEALTH_PORT" =~ ^[0-9]+$ ]]; then
    args+=("--health-port" "$IMMICH_ANALYZE_HEALTH_PORT")
fi

if [[ "$IMMICH_ANALYZE_API_MAX_ASSETS" =~ ^[0-9]+$ ]]; then
    args+=("--api-max-assets" "$IMMICH_ANALYZE_API_MAX_ASSETS")
fi

if [[ "$IMMICH_ANALYZE_API_MAX_BODY_SIZE" =~ ^[0-9]+$ ]]; then
    args+=("--api-max-body-size" "$IMMICH_ANALYZE_API_MAX_BODY_SIZE")
fi

if [[ "$IMMICH_ANALYZE_API_POLL_INTERVAL" =~ ^[0-9]+$ ]]; then
    args+=("--api-poll-interval" "$IMMICH_ANALYZE_API_POLL_INTERVAL")
fi

if [[ "$IMMICH_ANALYZE_SMART_SEARCH_POLL_INTERVAL" =~ ^[0-9]+$ ]]; then
    args+=("--smart-search-poll-interval" "$IMMICH_ANALYZE_SMART_SEARCH_POLL_INTERVAL")
fi

if [[ "$IMMICH_ANALYZE_SMART_SEARCH_PROGRESS_LOG_INTERVAL" =~ ^[0-9]+$ ]]; then
    args+=("--smart-search-progress-log-interval" "$IMMICH_ANALYZE_SMART_SEARCH_PROGRESS_LOG_INTERVAL")
fi

if [[ "$IMMICH_ANALYZE_MAX_RETRIES" =~ ^[0-9]+$ ]]; then
    args+=("--max-retries" "$IMMICH_ANALYZE_MAX_RETRIES")
fi

if [[ "$IMMICH_ANALYZE_RETRY_DELAY_SECONDS" =~ ^[0-9]+$ ]]; then
    args+=("--retry-delay-seconds" "$IMMICH_ANALYZE_RETRY_DELAY_SECONDS")
fi

if [[ "$IMMICH_ANALYZE_WAIT_TIMEOUT" =~ ^[0-9]+$ ]]; then
    args+=("--wait-timeout" "$IMMICH_ANALYZE_WAIT_TIMEOUT")
fi

if [[ "$IMMICH_ANALYZE_WAIT_RETRY_INTERVAL" =~ ^[0-9]+$ ]]; then
    args+=("--wait-retry-interval" "$IMMICH_ANALYZE_WAIT_RETRY_INTERVAL")
fi

if [[ "$IMMICH_ANALYZE_MAX_IMAGE_SIZE" =~ ^[0-9]+$ ]]; then
    args+=("--max-image-size" "$IMMICH_ANALYZE_MAX_IMAGE_SIZE")
fi

echo "Running immich-analyze with args: ${args[@]}"

# Execute with proper signal handling
exec immich-analyze "${args[@]}"

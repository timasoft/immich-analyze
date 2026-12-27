# Configuration

Reference for environment variables, command line arguments, and behavior settings. See the [README](../README.md) for installation and quick start.

## Environment Variables (Docker)

### Immich API Access Configuration

| Variable | Description | Default | Required For |
|----------|-------------|---------|-------------|
| `IMMICH_API_URL` | Immich API base URL | - | Required |
| `IMMICH_API_KEY` | Immich API authentication key(s) (comma-separated for multi-user setups) | - | Required |

### AI Service Configuration

| Variable | Description | Default |
|----------|-------------|---------|
| `IMMICH_ANALYZE_INTERFACE` | AI service interface type (`ollama`, `llamacpp`, `openrouter`, or `mistral`) | `ollama` |
| `IMMICH_ANALYZE_HOSTS` | Comma-separated AI service host URLs | `http://localhost:11434` (`https://openrouter.ai/api` on `openrouter`, `https://api.mistral.ai` on `mistral`) |
| `IMMICH_ANALYZE_API_KEY` | API key for llama.cpp server, OpenRouter, or Mistral authentication | *(none)* |
| `IMMICH_ANALYZE_MODEL_NAME` | Model name for image analysis | `qwen3-vl:4b-thinking-q4_K_M` |
| `IMMICH_ANALYZE_PROMPT` | Prompt for generating image descriptions | *See below* |
| `IMMICH_ANALYZE_ENRICH_PROMPT` | Enable prompt enrichment with asset metadata | `false` |
| `IMMICH_ANALYZE_API_POLL_INTERVAL` | API poll interval in seconds | `10` |

### Application Settings

| Variable | Description | Default |
|----------|-------------|---------|
| `IMMICH_ANALYZE_MODE` | Comma-separated modes: `api`, `batch`, `monitor`; deprecated `combined` is an alias for `batch,monitor` | `batch,monitor` |
| `IMMICH_ANALYZE_API_BIND` | API listen address | `0.0.0.0:8080` |
| `IMMICH_ANALYZE_API_TOKEN` | Bearer token required for analysis; separate from Immich and AI provider keys | none |
| `IMMICH_ANALYZE_API_MAX_ASSETS` | Maximum asset references accepted per API request | `100` |
| `IMMICH_ANALYZE_API_MAX_BODY_SIZE` | Maximum size in bytes of the JSON request body accepted by the API | `65536` |
| `IMMICH_ANALYZE_OVERWRITE_EXISTING` | If true, overwrite existing descriptions (alias for `--overwrite-policy all`) | `false` |
| `IMMICH_ANALYZE_OVERWRITE_POLICY` | Overwrite policy: `none` (skip any with description), `all` (process everything), `missing-ai` (process only if no `[AI]...[/AI]` block). Overrides `IMMICH_ANALYZE_OVERWRITE_EXISTING` | `none` |
| `IMMICH_ANALYZE_PRESERVE_HUMAN` | If true, preserve human text outside `[AI]...[/AI]` blocks by only replacing the AI block. Incompatible with `--disable-ai-wrapper` | `false` |
| `IMMICH_ANALYZE_LANG` | Interface language for the application (en, ru) | `en` |
| `IMMICH_ANALYZE_THUMBNAIL_SIZE` | Which Immich thumbnail rendition to analyze: `preview` (higher resolution, slower), `thumbnail` (lower resolution, faster) or `fullsize` (highest resolution, slowest) | `preview` |
| `IMMICH_ANALYZE_MAX_IMAGE_SIZE` | Downscale images whose longest edge exceeds this many pixels before sending them to the AI service (preserves aspect ratio). `0` disables downscaling | `0` |
| `IMMICH_ANALYZE_MAX_CONCURRENT` | Max concurrent AI requests | `4` |
| `IMMICH_ANALYZE_QUEUE_CAPACITY` | Max jobs queued for the shared worker (`0` = unbounded); API requests that do not fit receive HTTP 429 | `100` |
| `IMMICH_ANALYZE_UNAVAILABLE_DURATION` | Host availability check interval in seconds | `60` |
| `IMMICH_ANALYZE_TIMEOUT` | AI request timeout in seconds | `300` |
| `IMMICH_ANALYZE_DISABLE_AI_WRAPPER` | If true, disable `[AI]...[/AI]` wrapper, storing description as plain text. Incompatible with `--preserve-human`. When combined with `missing-ai` overwrite policy, every asset will be re-analyzed (no `[AI]` tag to detect) | `false` |
| `IMMICH_ANALYZE_NO_FINAL_OUTPUT` | If true, disable final output with analysis results and statistics after batch processing | `false` |
| `IMMICH_ANALYZE_MAX_RETRIES` | Maximum retry attempts (0 = infinite) | `0` |
| `IMMICH_ANALYZE_RETRY_DELAY_SECONDS` | Delay between retry cycles in seconds | `5` |
| `IMMICH_ANALYZE_HEALTH_PORT` | Port for health check HTTP server (0 to disable) | `3000` |
| `IMMICH_ANALYZE_WAIT_FOR_SMART_SEARCH` | Pause analysis while Immich's Smart Search queue has waiting or active jobs. Useful when Immich's machine learning and the AI backend share one GPU. Requires an API key with `job.read` permission | `false` |
| `IMMICH_ANALYZE_SMART_SEARCH_POLL_INTERVAL` | Interval in seconds between Immich Smart Search status checks while analysis is paused | `60` |
| `IMMICH_ANALYZE_SMART_SEARCH_PROGRESS_LOG_INTERVAL` | Interval in seconds between progress log messages while waiting for Immich Smart Search to go idle (0 to disable) | `300` |
| `IMMICH_ANALYZE_WAIT_FOR_IMMICH` | Wait for Immich to become available on startup | `true` |
| `IMMICH_ANALYZE_WAIT_TIMEOUT` | Maximum time in seconds to wait for Immich (0 = no limit) | `120` |
| `IMMICH_ANALYZE_WAIT_RETRY_INTERVAL` | Interval in seconds between retry attempts when waiting | `5` |
| `IMMICH_ANALYZE_PREFLIGHT_MODEL_CHECK` | Verify on startup that the configured model is served by at least one of the AI hosts | `true` |
| `RUST_LOG` | Logging level (`error`, `warn`, `info`, `debug`, `trace`) | `info` |

> **Default prompt**: `Create a detailed description for the image for proper image search functionality. In the response, provide only the description without introductory words. Also specify the image format (Wallpaper, Screenshot, Drawing, City photo, Selfie, etc.). The format must be correct. If in doubt, name the most likely option and don't think too long.`

> **Backwards Compatibility**: The deprecated `IMMICH_ANALYZE_OLLAMA_HOSTS` variable is still supported and will be automatically mapped to `IMMICH_ANALYZE_HOSTS` when `IMMICH_ANALYZE_INTERFACE=ollama`.

## Command Line Arguments

```txt
Usage: immich-analyze [OPTIONS]

Options:
  -b, --batch
          Process existing assets in the library once
  -m, --monitor
          Monitor the Immich library for new assets
  -a, --api
          Run the on-demand HTTP API
      --api-bind <API_BIND>
          HTTP address for the on-demand API server [env: IMMICH_ANALYZE_API_BIND=] [default: 0.0.0.0:8080]
      --api-token <API_TOKEN>
          Bearer token required by POST /analyze (required with --api) [env: IMMICH_ANALYZE_API_TOKEN]
      --api-max-assets <API_MAX_ASSETS>
          Maximum number of asset references accepted per API request (0 = no limit) [default: 100]
      --api-max-body-size <API_MAX_BODY_SIZE>
          Maximum size in bytes of the JSON request body accepted by the API (0 = no limit) [default: 65536]
  -o, --overwrite-existing
          Overwrite existing asset descriptions (process all assets regardless of existing descriptions) (same as --overwrite-policy all)
  -O, --overwrite-policy <OVERWRITE_POLICY>
          Overwrite policy [default: none]: none (skip any with description), all (process everything), missing-ai (process only if no `[AI]...[/AI]` block). Takes precedence over --overwrite-existing [possible values: none, all, missing-ai]
  -p, --preserve-human
          When overwriting or adding, preserve human-entered text by only replacing the `[AI]...[/AI]` block
      --immich-api-url <IMMICH_API_URL>
          Immich API base URL (required) [env: IMMICH_API_URL=]
      --immich-api-keys <IMMICH_API_KEYS>
          Immich API authentication key(s) (required). Provide multiple keys comma-separated for multi-user setups [env: IMMICH_API_KEY]
      --api-poll-interval <API_POLL_INTERVAL>
          API poll interval in seconds [default: 10]
      --thumbnail-size <THUMBNAIL_SIZE>
          Which Immich thumbnail rendition to analyze: preview (higher resolution, slower analysis), thumbnail (lower resolution, faster) or fullsize (highest resolution, slowest) [default: preview] [possible values: preview, thumbnail, fullsize]
      --max-image-size <MAX_IMAGE_SIZE>
          Downscale images whose longest edge exceeds this many pixels before sending them to the AI service (preserves aspect ratio). 0 disables downscaling [default: 0]
      --model-name <MODEL_NAME>
          Model name for image analysis [default: qwen3-vl:4b-thinking-q4_K_M]
      --interface <INTERFACE>
          AI service interface type [default: ollama] [possible values: ollama, llamacpp, openrouter, mistral]
      --hosts <HOSTS>
          Host URLs (Ollama, llama.cpp server, OpenRouter, or Mistral) [default: http://localhost:11434]
      --api-key <API_KEY>
          API key for authentication (llama.cpp server, OpenRouter, or Mistral) [env: IMMICH_ANALYZE_API_KEY]
      --no-preflight-model-check
          Disable the startup model existence check against the configured AI hosts
      --max-concurrent <MAX_CONCURRENT>
          Maximum number of concurrent requests [default: 4]
      --queue-capacity <QUEUE_CAPACITY>
          Maximum number of jobs queued for the shared worker (0 = unbounded). API requests that do not fit return 429 [default: 100]
      --unavailable-duration <UNAVAILABLE_DURATION>
          Host availability check interval in seconds [default: 60]
      --timeout <TIMEOUT>
          HTTP request timeout in seconds [default: 300]
      --prompt <PROMPT>
          Prompt for generating image description [default: "Create a detailed description for the image for proper image search functionality. In the response, provide only the description without introductory words. Also specify the image format (Wallpaper, Screenshot, Drawing, City photo, Selfie, etc.). The format must be correct. If in doubt, name the most likely option and don't think too long."]
      --lang <LANG>
          Interface language (ru, en) [default: ""]
      --max-retries <MAX_RETRIES>
          Maximum number of retry attempts (0 = infinite) [default: 0]
      --retry-delay-seconds <RETRY_DELAY_SECONDS>
          Delay between retry cycles in seconds (fixed) [default: 5]
      --enrich-prompt
          Enable prompt enrichment with asset metadata (date, location, camera info)
      --disable-ai-wrapper
          Disable `[AI]...[/AI]` wrapper around AI-generated description
      --no-final-output
          Disable final output with analysis results and statistics after batch processing
      --no-wait-for-immich
          Disable waiting for Immich to become available on startup
      --wait-for-smart-search
          Pause analysis while Immich's Smart Search queue has waiting or active jobs (useful when Immich's machine learning and the AI backend share one GPU)
      --smart-search-poll-interval <SMART_SEARCH_POLL_INTERVAL>
          Interval in seconds between Immich Smart Search status checks while analysis is paused [default: 60]
      --smart-search-progress-log-interval <SMART_SEARCH_PROGRESS_LOG_INTERVAL>
          Interval in seconds between progress log messages while waiting for Immich Smart Search to go idle (0 to disable) [default: 300]
      --wait-timeout <WAIT_TIMEOUT>
          Maximum time in seconds to wait for Immich to become available (0 = no limit) [default: 120]
      --wait-retry-interval <WAIT_RETRY_INTERVAL>
          Interval in seconds between retry attempts when waiting for Immich [default: 5]
      --health-port <HEALTH_PORT>
          Port for health check HTTP server (0 to disable) [default: 3000]
  -h, --help
          Print help (see more with '--help')
  -V, --version
          Print version
```

> **Note**: `IMMICH_API_URL` and `IMMICH_API_KEY` are read from environment variables by clap - no need to pass them as command-line arguments. `IMMICH_API_KEY` supports multiple comma-separated keys for multi-user setups.

> **Mode flags**: `--api`, `--batch`, and `--monitor` are independent and can be combined. `--batch --monitor` processes the existing library and keeps monitoring for new assets. The deprecated `--combined` alias is hidden and conflicts with both `--batch` and `--monitor`.

> **Docker mode env**: `IMMICH_ANALYZE_MODE` accepts the same modes as a comma-separated combination, e.g. `api,monitor` or `batch,monitor`. The deprecated `combined` value remains functional and expands to `batch,monitor`, but logs a warning.

## Behavior Notes

### Selective updates and AI wrapper

- `--preserve-human` only replaces the `[AI]...[/AI]` block and keeps human-written text outside it. If no `[AI]...[/AI]` block exists, the AI block is appended.
- `--overwrite-policy missing-ai` skips only assets that already have an `[AI]...[/AI]` block, so human-only and empty descriptions are processed.
- `--disable-ai-wrapper` stores plain text without the `[AI]...[/AI]` wrapper. It is incompatible with `--preserve-human`, and combined with `missing-ai` every asset will be re-analyzed because there is no `[AI]` tag to detect.

### Retries, failover, and blocked assets

- Multiple AI service hosts are tried with automatic failover; unavailable hosts are tracked and retried after `--unavailable-duration`.
- Retry cycles are controlled by `--max-retries` (0 = infinite) and `--retry-delay-seconds`. Only retryable errors (5xx HTTP, timeouts, host unavailable) trigger retries; non-retryable errors (invalid UUID, empty response, JSON parsing) fail immediately.
- Permanent provider rejections (for example a content-policy block returning `{"error":{"code":400,"message":"...PROHIBITED_CONTENT..."}}`) are **not retried**. The provider's reason is logged, and the asset is recorded as an `[AI] IMMICH-ANALYZE:BLOCKED: <reason> [/AI]` marker description so later batch/monitor runs skip it instead of repeating the same rejected request.
- To re-attempt blocked assets, run with `--overwrite-policy all` (not recommended because it reanalyzes ALL photos and overwrites their descriptions), or clear the marker descriptions in Immich.

### Prompt enrichment

`--enrich-prompt` (Docker: `IMMICH_ANALYZE_ENRICH_PROMPT=true`) adds asset metadata fetched via the Immich API to the prompt: EXIF metadata, location, camera info, recognized people with ages, tags, resolution, and MIME type.

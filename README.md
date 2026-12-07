# Immich Analyze

Writes AI descriptions for the photos and videos in your [Immich](https://immich.app) library, so you can find them with Immich's search. It uses a vision model served by **Ollama**, a **llama.cpp server**, or **OpenRouter**, and it works entirely through the Immich API, with no access to the database or files.

> **This is a fork** of [timasoft/immich-analyze](https://github.com/timasoft/immich-analyze), maintained independently at [upmcplanetracker/immich-analyze](https://github.com/upmcplanetracker/immich-analyze). Changes made here are not sent upstream, and upstream releases are not tracked. Please report problems with this fork in this repository, not to the original author.

## Thank you

Immich Analyze was created by [**timasoft**](https://github.com/timasoft), who designed and built the application this fork is based on: the AI backends, host failover, operating modes, prompt enrichment and much more. Thank you for building it and for releasing it as free software. The original project, with its own releases, lives in [the upstream repository](https://github.com/timasoft/immich-analyze).

## How this fork was made

I am in no way a programmer, and I don't understand Rust at all. The changes in this fork were 100% coded by Claude (Anthropic's AI). I take no credit for the code, so please review it with that in mind.

## How it differs from upstream

The fork started from upstream 0.6.1 in November 2026 and has been changed significantly since. The changes cover multi-user (multiple API key) support, keeping human-written descriptions, reliability (retries, circuit breakers, clean shutdown), progress logging, optional Immich notifications, and the container image. Nix support and the Russian localization were removed. This README describes the fork as it is now. For the details of each change, see the [commit history](https://github.com/upmcplanetracker/immich-analyze/commits/main), and for versions, see the [tags](https://github.com/upmcplanetracker/immich-analyze/tags) (`immich-analyze --version` shows the version you are running).

## How it works

There are three modes (`IMMICH_ANALYZE_MODE`):

| Mode | What it does |
|---|---|
| `combined` (default) | Goes through the whole library once, and at the same time watches for new uploads. Both share the `IMMICH_ANALYZE_MAX_CONCURRENT` limit and take turns. |
| `batch` | Goes through the whole library once, then exits. |
| `monitor` | Only watches for new uploads, every `IMMICH_ANALYZE_API_POLL_INTERVAL` seconds. |

For each asset, the app:

1. checks whether it needs a description (see [Existing descriptions](#existing-descriptions)). Skipped assets cost one metadata request.
2. downloads Immich's thumbnail of it. The default is the small `thumbnail` rendition.
3. sends it to the AI host with the prompt, optionally enriched with the asset's metadata.
4. writes the answer back to the asset's description, wrapped in `[AI]...[/AI]`.

New uploads are only analyzed once Immich has generated their thumbnail. During a large phone backup that can take a while, so the monitor waits up to 6 hours for each one.

## Install

You need a running Immich, an Immich API key (see [API key permissions](#api-key-permissions)), and a vision model. A good start with Ollama is the default, `qwen3-vl:4b-thinking-q4_K_M` (`ollama pull qwen3-vl:4b-thinking-q4_K_M`).

The image `ghcr.io/upmcplanetracker/immich-analyze` is published for `linux/amd64` and `linux/arm64`.

### Rootless Podman with Quadlet (recommended)

1. Create the settings file, readable only by you, since it holds API keys:

   ```bash
   mkdir -p ~/immich-analyze ~/.config/containers/systemd
   install -m 600 /dev/null ~/immich-analyze/immich-analyze.env
   ```

   `~/immich-analyze/immich-analyze.env` (don't put quotes around values):

   ```ini
   IMMICH_API_URL=http://immich-server:2283
   IMMICH_API_KEY=user1_key,user2_key
   IMMICH_ANALYZE_INTERFACE=ollama
   IMMICH_ANALYZE_HOSTS=http://ollama:11434
   IMMICH_ANALYZE_MODE=combined
   IMMICH_ANALYZE_MAX_CONCURRENT=1
   TZ=America/New_York
   ```

2. Create `~/.config/containers/systemd/immich-analyze.container`:

   ```ini
   [Unit]
   Description=Immich Analyze
   Wants=network-online.target
   After=network-online.target

   [Container]
   ContainerName=immich-analyze
   Image=ghcr.io/upmcplanetracker/immich-analyze:latest
   EnvironmentFile=%h/immich-analyze/immich-analyze.env
   # Join the network your Immich and AI containers use, for example:
   # Network=immich.network
   NoNewPrivileges=true
   DropCapability=all
   HealthCmd=curl -fsS http://127.0.0.1:3000/health
   HealthInterval=30s

   [Service]
   Restart=always
   TimeoutStartSec=900

   [Install]
   WantedBy=default.target
   ```

3. Start it and follow the log:

   ```bash
   loginctl enable-linger "$USER"   # keep user services running after logout
   systemctl --user daemon-reload
   systemctl --user start immich-analyze.service
   journalctl --user -u immich-analyze.service -f
   ```

### Docker Compose

Add this to your Immich `docker-compose.yml`, and put `IMMICH_API_URL` and `IMMICH_API_KEY` in `.env`:

```yaml
services:
  immich-analyze:
    image: ghcr.io/upmcplanetracker/immich-analyze:latest
    container_name: immich-analyze
    restart: unless-stopped
    env_file:
      - .env
    environment:
      - TZ=America/New_York
      - IMMICH_ANALYZE_INTERFACE=ollama   # or llamacpp, openrouter
      - IMMICH_ANALYZE_HOSTS=http://ollama:11434
```

Then run `docker compose up -d immich-analyze`.

### Other ways to run it

- **Build the image yourself:** `podman build --format docker -t localhost/immich-analyze:latest .`. The `--format docker` option keeps the image's health check.
- **Without a container:** `cargo install --locked --git https://github.com/upmcplanetracker/immich-analyze`. This needs current stable Rust and a C compiler. Settings are then command-line options instead of environment variables, and `immich-analyze --help` lists them all.

### Stopping, health check

`podman stop`, `systemctl --user stop`, `docker stop` and Ctrl+C stop the app right away in every mode. An analysis in progress is abandoned, and since each description is written in a single request, none is left half-written.

The health endpoint (`:3000/health`) turns unhealthy only after the app has shown no activity for `IMMICH_ANALYZE_TIMEOUT` + 60 seconds. Waiting for a slow model, a retry, or a paused host all count as activity.

## Settings

All settings are environment variables. Only the first two are required.

**Immich**

| Variable | Meaning | Default |
|---|---|---|
| `IMMICH_API_URL` | Immich address, e.g. `http://immich-server:2283`. A path prefix such as `https://example.com/immich` is kept | required |
| `IMMICH_API_KEY` | API key, or several separated by commas (one per user, see [Several users](#several-users)) | required |
| `IMMICH_ANALYZE_IMMICH_TIMEOUT` | Seconds allowed for each Immich request, including thumbnail downloads | `60` |
| `IMMICH_ANALYZE_WAIT_FOR_IMMICH` | Wait for Immich to come up at startup | `true` |
| `IMMICH_ANALYZE_WAIT_TIMEOUT` / `_WAIT_RETRY_INTERVAL` | How long to wait (0 = forever), and how often to check, in seconds | `120` / `5` |
| `IMMICH_ANALYZE_IMMICH_NOTIFICATIONS` | Notify users in Immich's web UI when the library pass finishes, see [Immich notifications](#immich-notifications) | `false` |

**AI host and model**

| Variable | Meaning | Default |
|---|---|---|
| `IMMICH_ANALYZE_INTERFACE` | `ollama`, `llamacpp` or `openrouter` | `ollama` |
| `IMMICH_ANALYZE_HOSTS` | AI host URLs, separated by commas. If one fails, the others take over | `http://localhost:11434`, or `https://openrouter.ai/api` for OpenRouter |
| `IMMICH_ANALYZE_API_KEY` | Key for a llama.cpp server with authentication, or for OpenRouter (`sk-or-…`) | none |
| `IMMICH_ANALYZE_MODEL_NAME` | Model name | `qwen3-vl:4b-thinking-q4_K_M` |
| `IMMICH_ANALYZE_PROMPT` | The prompt (default below) | see below |
| `IMMICH_ANALYZE_ENRICH_PROMPT` | Add the asset's metadata to the prompt, see [Prompt enrichment](#prompt-enrichment) | `false` |
| `IMMICH_ANALYZE_LIMIT_TAGS` | With enrichment: the most tag text added to the prompt, in characters (0 = no limit) | `300` |
| `IMMICH_ANALYZE_THUMBNAIL_SIZE` | Image sent to the model: `thumbnail` (fast), `preview`, or `fullsize` (slow) | `thumbnail` |
| `IMMICH_ANALYZE_MAX_IMAGE_SIZE` | Shrink images whose longest side is larger than this many pixels (0 = never) | `0` |
| `IMMICH_ANALYZE_PREFLIGHT_MODEL_CHECK` | At startup, check that a host serves the model. Hosts without it are skipped for the run | `true` |

The default prompt is: *Create a detailed description for the image for proper image search functionality. In the response, provide only the description without introductory words. Also specify the image format (Wallpaper, Screenshot, Drawing, City photo, Selfie, etc.). The format must be correct. If in doubt, name the most likely option and don't think too long.*

**What gets analyzed**

| Variable | Meaning | Default |
|---|---|---|
| `IMMICH_ANALYZE_MODE` | `combined`, `batch` or `monitor` | `combined` |
| `IMMICH_ANALYZE_OVERWRITE_POLICY` | `none`, `missing-ai` or `all`, see [Existing descriptions](#existing-descriptions) | `none` |
| `IMMICH_ANALYZE_PRESERVE_HUMAN` | With `all`, keep human-written text and replace only the `[AI]` block | `false` |
| `IMMICH_ANALYZE_DISABLE_AI_WRAPPER` | Store plain text without `[AI]` markers. Later runs can then no longer tell AI text from human text | `false` |
| `IMMICH_ANALYZE_OVERWRITE_EXISTING` | Older name for `IMMICH_ANALYZE_OVERWRITE_POLICY=all` | `false` |

**Speed, retries and failures**

| Variable | Meaning | Default |
|---|---|---|
| `IMMICH_ANALYZE_MAX_CONCURRENT` | Assets analyzed at the same time | `4` |
| `IMMICH_ANALYZE_TIMEOUT` | Seconds allowed for one analysis, including time spent queued in the model server | `300` |
| `IMMICH_ANALYZE_MAX_RETRIES` | Rounds through all hosts for one asset before it counts as failed (0 = keep trying) | `0` |
| `IMMICH_ANALYZE_RETRY_DELAY_SECONDS` | First wait between retry rounds. It doubles each round | `5` |
| `IMMICH_ANALYZE_MONITOR_RETRY_ATTEMPTS` | Monitor: how many times a new upload that failed for a passing reason is retried later (0 = never) | `5` |
| `IMMICH_ANALYZE_BREAKER_FAILURE_THRESHOLD` | Failures in a row before a host is paused, see [Failing hosts](#failing-hosts-and-shared-gpus) | `3` |
| `IMMICH_ANALYZE_UNAVAILABLE_DURATION` | First pause for a failing host, in seconds. It doubles each time | `60` |
| `IMMICH_ANALYZE_BREAKER_MAX_COOLDOWN` | Longest pause or retry wait, in seconds | `600` |
| `IMMICH_ANALYZE_API_POLL_INTERVAL` | Seconds between checks for new uploads | `10` |

**Logs and health**

| Variable | Meaning | Default |
|---|---|---|
| `TZ` | Time zone for log timestamps, e.g. `America/New_York` | UTC |
| `RUST_LOG` | `error`, `warn`, `info` or `debug` | `info` |
| `IMMICH_ANALYZE_NO_FINAL_OUTPUT` | Skip the results list and statistics at the end of the library pass | `false` |
| `IMMICH_ANALYZE_HEALTH_PORT` | Health endpoint port (0 = off) | `3000` |

## API key permissions

Create the key in Immich under *Account Settings → API Keys*. It needs:

| Permission | Why |
|---|---|
| `asset.read` | List assets and read their descriptions and metadata |
| `asset.view` | Download thumbnails (also `asset.download` for `fullsize`) |
| `asset.update` | Write the descriptions |
| `user.read` (recommended) | Show whose photo each log line is about, and find the admin for notifications |
| `notification.create` (optional, admin key only) | Only for [Immich notifications](#immich-notifications) |

## Several users

Immich only lets the owner of an asset change its description. To describe everyone's photos, give the app one key per user in `IMMICH_API_KEY`, separated by commas.

- Each asset is read and written with its owner's key. Assets shared with several users (partner sharing) are only processed once.
- If one key fails, for example because it expired or lacks a permission, the others keep working. At startup, the log shows how many assets each key found (`Immich key #2: 1038 assets listed`). If a key shows `0 assets`, check its permissions.
- Assets whose owner has no key here can't be written, so they show up as failures.
- With `user.read`, log lines name the owner (`Finished processing: [Melissa] 82e3…`), and the statistics at the end show totals for each user.

## Existing descriptions

Descriptions written by the app are wrapped in `[AI]...[/AI]`, so later runs can tell them apart from text a person typed in Immich. `IMMICH_ANALYZE_OVERWRITE_POLICY` decides which assets are analyzed:

| Existing description | `none` (default) | `missing-ai` | `all` | `all` + `PRESERVE_HUMAN` |
|---|---|---|---|---|
| empty | analyzed | analyzed | analyzed | analyzed |
| only human text | skipped | human text kept, `[AI]` block added | human text replaced | human text kept, `[AI]` block added |
| has an `[AI]` block | skipped | skipped | all of it replaced | only the `[AI]` block replaced |
| blocked by the provider | skipped | skipped | tried again | tried again |

In short:
- **Describe each photo once and never touch existing descriptions:** `none`.
- **Also describe photos that only have a human caption, and keep the caption:** `missing-ai`.
- **Redo all AI descriptions with a new model or prompt, and keep captions:** `all` with `IMMICH_ANALYZE_PRESERVE_HUMAN=true`.

Some providers refuse certain images for good (for example a `PROHIBITED_CONTENT` content-policy block). Such an asset gets the description `[AI] IMMICH-ANALYZE:BLOCKED: <reason> [/AI]`, so it isn't sent again on every run. To try it again, use `all` or delete that description in Immich.

## Prompt enrichment

With `IMMICH_ANALYZE_ENRICH_PROMPT=true`, the prompt also includes what Immich knows about the asset: date taken, place, camera, recognized people with their ages, tags, resolution, file type, and any human-written description. A previous `[AI]` block is never included. This usually gives more specific descriptions.

Assets with many tags could make the prompt too long, so the tag line is limited to `IMMICH_ANALYZE_LIMIT_TAGS` characters (300). Tags that are only a date (`2024-03-15`, `2024/March`) are left out first, and tags are never cut in half. Only the prompt is affected; your tags in Immich are not changed.

## Immich notifications

With `IMMICH_ANALYZE_IMMICH_NOTIFICATIONS=true`, the app posts a notification to the bell in Immich's web UI when a pass over the library finishes:

- Each user whose photos got a description sees their own count, e.g. *391 of your photos and videos got an AI description (3 failed). The pass took 4h 05m.*
- The admin also sees the totals: *All users: 1203 described, 3 failed (Eric: 812, Melissa: 391).*
- Nothing is sent if no photo got a description. New uploads picked up between passes don't send notifications.

Immich only lets admins create notifications. One key must therefore belong to an admin and have `notification.create`, and that key sends the notifications for everyone. Each key also needs `user.read`. At startup, the log says which key will send them, or warns that none can.

## Logs

Every line has a timestamp in your `TZ` time zone. The pass over the library counts down like this:

```
INFO  [ 84%] 100626/119085 (2h 38m, ETA: 6h 12m)
INFO      Finished processing: [Melissa] 5d2a7c90-… (took 40s)
```

New uploads are counted the same way, per batch of uploads, and the monitor says when it has nothing to do:

```
INFO  Monitor: detected 3 new asset(s) (3 in this run)
INFO  Monitor [ 67%] 2/3 (40s, ETA: 40s)
INFO      Finished processing: [Eric] 0b9e1f2c-… (took 40s)
INFO  Monitor: all caught up, waiting for new uploads (checking every 10s, next check at 16:47:01; next log update at 17:47:01)
```

While idle, the monitor logs a "still watching" line about once an hour, at the first check after the hour is up. Each of these lines says when the next one is due ("next log update at …"), so a quiet log in between means nothing new was uploaded, not that the container is stuck. At the end of a library pass, the app lists what it described, what failed, and what was blocked, followed by the statistics. Skipped assets are only counted. `RUST_LOG=debug` adds request details. API keys are never logged.

## Failing hosts and shared GPUs

Each AI host has its own circuit breaker. After `IMMICH_ANALYZE_BREAKER_FAILURE_THRESHOLD` failures in a row (errors, timeouts, no connection), the host is paused, for 60 s at first and longer each time, up to 10 min. Then one test request decides whether it is back. A "too many requests" (429) answer only pauses the host for as long as the host asks, and never counts as a failure. If every host is paused, the app waits instead of sending requests anyway, and it still reports healthy while waiting.

**If the model runs on a local GPU that other apps also use** (Ollama, llama.cpp, or a LiteLLM proxy in front of them), the timeout also counts time spent waiting in the model server's queue. To avoid pausing a host that is only busy:

- set `IMMICH_ANALYZE_MAX_CONCURRENT=1`, since extra requests only wait in the model server's queue.
- set `IMMICH_ANALYZE_TIMEOUT` to your slowest single analysis plus the longest request another app might put in front of it (e.g. `900`). Make sure any proxy in between allows at least as long.

With OpenRouter, the defaults are fine.

## Troubleshooting

- **Nothing gets described:** check the key permissions, and that `curl $IMMICH_API_URL/api/server/ping` answers `pong` from inside the container's network.
- **A key lists 0 assets:** that key lacks `asset.read`, or it belongs to a user with no assets.
- **Model not found at startup:** check the model name against `curl http://ollama:11434/api/tags` (Ollama) or the server's model list.
- **Slow analysis:** keep the `thumbnail` size. If descriptions miss detail, try `IMMICH_ANALYZE_THUMBNAIL_SIZE=preview` with `IMMICH_ANALYZE_MAX_IMAGE_SIZE=1024`.
- **Hosts keep getting paused:** see [Failing hosts and shared GPUs](#failing-hosts-and-shared-gpus).
- **Need more detail:** run with `RUST_LOG=debug`.

## Development

```bash
cargo fmt --all --check
cargo clippy --all-targets -- -Dwarnings
cargo test
tests/entrypoint_test.sh
```

To publish an image, push a `v*` tag. The **Docker** workflow builds amd64 and arm64 and pushes one multi-arch tag. It can also be started by hand from the Actions tab to rebuild an existing tag.

## License

[GPL-3.0-or-later](LICENSE), the same license as the original project.

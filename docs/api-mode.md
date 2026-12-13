# On-demand API mode

Set `IMMICH_ANALYZE_MODE=api` in Docker, or run the binary with `--api`. On its own, this mode **never scans the library or polls for new images**. It only processes asset IDs submitted to `POST /analyze`, using the normal thumbnail, AI analysis, overwrite policy and Immich description write-back pipeline. It can be combined with `--batch` and/or `--monitor` to run those modes alongside the HTTP server. Startup still checks Immich/model availability using the existing settings.

## Bearer token

Generate a token with `openssl rand -hex 32` and put it in your `.env` file as `IMMICH_ANALYZE_API_TOKEN=...`. Keep your existing Immich URL/key, model/provider settings and Docker networks.

## Docker Compose

Add the following to your existing Compose service (a complete service example is available in [compose.api.yml](../compose.api.yml)):

```yaml
services:
  immich-analyze:
    image: ghcr.io/timasoft/immich-analyze:main
    restart: unless-stopped
    ports:
      - "127.0.0.1:8080:8080"
    environment:
      IMMICH_ANALYZE_MODE: api
      IMMICH_ANALYZE_API_TOKEN: ${IMMICH_ANALYZE_API_TOKEN:?Set an API bearer token}
      # Retain your existing IMMICH_API_URL, IMMICH_API_KEY,
      # IMMICH_ANALYZE_HOSTS, model/interface and other settings here.
```

Then run `docker compose up -d immich-analyze`.

## Submit assets

Submit one or more existing Immich assets. Export the token into your shell before using this command; Compose's `.env` is not automatically exported.

```bash
curl --fail-with-body http://localhost:8080/analyze \
  -H "Authorization: Bearer $IMMICH_ANALYZE_API_TOKEN" \
  -H 'Content-Type: application/json' \
  -d '{"asset_ids":["550e8400-e29b-41d4-a716-446655440000"]}'
```

Alternatively, submit Immich photo/API links in `urls`, or combine both fields:

```json
{"urls":["https://immich.example.com/photos/550e8400-e29b-41d4-a716-446655440000"]}
```

Links must contain `/photos/<UUID>` or `/assets/<UUID>` in their path. They are parsed only for the asset ID; **no URL downloads occur**. Every image is fetched from your configured `IMMICH_API_URL`, so IDs must belong to that instance and be accessible to its configured API keys. Arbitrary image URLs and shared-album links without an asset ID are not supported.

## Response

The call is synchronous and returns `{"results":[...]}` after processing finishes. Each result includes `asset_id`, `status` (`analyzed`, `skipped`, `blocked`, or `error`), and either `description` or `error`. HTTP 200 can contain individual asset failures; inspect the result statuses. Malformed, oversized, or otherwise invalid requests return the same `{"error":"..."}` shape, and unauthenticated requests receive `401` with `WWW-Authenticate: Bearer`.

Descriptions follow the existing overwrite policy: already-described assets are skipped by default. Use `IMMICH_ANALYZE_OVERWRITE_POLICY=missing-ai` and `IMMICH_ANALYZE_PRESERVE_HUMAN=true` to preserve human descriptions while adding AI blocks.

## Limits and behavior

Requests accept at most `--api-max-assets` references (default 100; `IMMICH_ANALYZE_API_MAX_ASSETS` with Docker) and a JSON body of at most `--api-max-body-size` bytes (default 65536, i.e. 64 KiB; `IMMICH_ANALYZE_API_MAX_BODY_SIZE` with Docker); either limit is disabled when set to 0. Duplicates within a request are processed once. Invalid payloads are rejected before processing begins.

Combining modes does not coordinate work between pipelines. Each pipeline tracks its own in-flight assets; batch and API each apply `MAX_CONCURRENT` independently, and monitor has no equivalent cap. An asset submitted through the API while batch or monitor is processing it can therefore be analyzed and written twice, and running multiple modes can push AI concurrency above a single mode's limit. Only combine modes when that overlap is acceptable, or route work through a single mode.

Only one API request batch runs at a time, with the usual `MAX_CONCURRENT` setting controlling concurrency within it. A concurrent request receives HTTP 429 and should be retried later. Missing/incorrect tokens receive HTTP 401.

Use finite `IMMICH_ANALYZE_MAX_RETRIES` (for example `3`) for bounded AI retry cycles, and allow enough time in any client/reverse-proxy timeout for the batch to finish. There is no persistent job queue; interrupted requests can be resubmitted using the existing overwrite policy.

`--wait-for-smart-search` (Docker: `IMMICH_ANALYZE_WAIT_FOR_SMART_SEARCH=true`) is honored per submitted asset: analysis waits until Immich's `smartSearch` queue has no waiting or active jobs, so a request may stay open while indexing runs. It requires an Immich API key with `job.read`.

On SIGINT/SIGTERM the API server stops accepting requests and finishes in-flight ones, batch processing is cancelled, and monitoring stops. Assets interrupted by shutdown may not receive a description; run again with the same overwrite policy to finish them.

## Health checks

`GET /health` on the API port needs no token. The existing Docker health check on port 3000 becomes healthy once the API listener is bound and stays healthy while API mode is intentionally idle.

The sample publishes port 8080 only on localhost. Other containers on the same Docker network can call `http://immich-analyze:8080/analyze` with the bearer token.

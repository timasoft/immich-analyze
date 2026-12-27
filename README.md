# Immich Analyze

AI-powered image description generator for Immich photo management system

## Overview

Immich Analyze automatically generates detailed descriptions for images in your Immich library using AI vision models via **Ollama**, **llama.cpp server**, **OpenRouter**, or **Mistral**. This enhances search capabilities and organization by providing semantic understanding of image content.

The application uses the Immich API (requires `IMMICH_API_URL` + `IMMICH_API_KEY`; supports multiple comma-separated keys for multi-user setups)

**Documentation:** [Configuration reference](docs/configuration.md) | [On-demand API mode](docs/api-mode.md)

## Features

- AI-powered image analysis using Ollama, llama.cpp server, OpenRouter, or Mistral with vision-capable models
- Multiple operation modes: on-demand HTTP API, batch processing, API monitoring, or any combination of these
- Multi-host support with automatic failover for AI service endpoints
- Immich API integration
- Concurrent processing with configurable parallelism
- Configurable retry logic with max retries and delay between attempts
- Internationalization support (English and Russian)
- Docker container support
- Prompt enrichment: optionally enrich AI prompts with asset metadata (EXIF, location, camera info, people with ages, tags, resolution, MIME type)
- Selective description updates: use `--preserve-human` with any overwrite policy to preserve human-written text outside `[AI]...[/AI]` blocks; use `--overwrite-policy missing-ai` to process only assets without existing AI blocks
- Structured logging via `env_logger` (configure with `RUST_LOG` environment variable)
- Wait for Immich to become available on startup (configurable timeout)
- Startup model existence check against the configured AI hosts (skippable via `--no-preflight-model-check` / `IMMICH_ANALYZE_PREFLIGHT_MODEL_CHECK=false`). When enabled, any host that does not serve the configured model is blacklisted for the current run and will not be used until the app is restarted; a missing model on *all* hosts aborts startup

## Prerequisites

- Immich instance with an API endpoint and API key
- AI service running a vision-capable model:
  - **Ollama** server (e.g., `qwen3-vl:4b-thinking-q4_K_M`), OR
  - **llama.cpp server** with OpenAI-compatible API endpoint, OR
  - **OpenRouter** cloud API (OpenAI-compatible endpoint), OR
  - **Mistral** cloud API (OpenAI-compatible endpoint)

## Installation

### Docker Compose (Recommended)

To integrate Immich Analyze into your Immich setup, use the following `docker-compose.yaml` file:

```yaml
services:
  # Optional: Ollama service (you can use external Ollama or llama.cpp server instead)
  # This section is optional - remove it if you want to use external AI service
  ollama:
    image: ollama/ollama:latest
    container_name: ollama
    restart: unless-stopped
    ports:
      - "11434:11434"
    volumes:
      - ./ollama:/root/.ollama
    # Optional: GPU acceleration for NVIDIA cards
    # deploy:
    #   resources:
    #     reservations:
    #       devices:
    #         - driver: nvidia
    #           count: 1
    #           capabilities: [gpu]

  immich-analyze:
    image: ghcr.io/timasoft/immich-analyze:main
    container_name: immich-analyze
    restart: unless-stopped
    volumes:
      - /etc/localtime:/etc/localtime:ro
    env_file:
      - .env
    environment:
      # AI service configuration
      - IMMICH_ANALYZE_INTERFACE=ollama  # or "llamacpp", "openrouter", or "mistral"
      - IMMICH_ANALYZE_HOSTS=http://ollama:11434
      # For llama.cpp server with authentication:
      # - IMMICH_ANALYZE_INTERFACE=llamacpp
      # - IMMICH_ANALYZE_HOSTS=http://llamacpp-server:8080
      # - IMMICH_ANALYZE_API_KEY=your-api-key-here
      # For OpenRouter (host defaults to https://openrouter.ai/api):
      # - IMMICH_ANALYZE_INTERFACE=openrouter
      # - IMMICH_ANALYZE_API_KEY=sk-or-xxx
      # For Mistral (host defaults to https://api.mistral.ai):
      # - IMMICH_ANALYZE_INTERFACE=mistral
      # - IMMICH_ANALYZE_API_KEY=your-mistral-api-key
      # Or use multiple hosts with automatic failover:
      # - IMMICH_ANALYZE_HOSTS=http://primary:11434,http://backup:11434
    depends_on:
      # Comment the next line if using external AI service
      - ollama
```

**Important notes about configuration:**

- You must provide API credentials (`IMMICH_API_URL`, `IMMICH_API_KEY`) for Immich API access
- The `ollama` service is **optional** - you can remove it and use an external Ollama, llama.cpp server, OpenRouter, or Mistral instead
- Set `IMMICH_ANALYZE_INTERFACE` to `ollama` (default), `llamacpp`, `openrouter`, or `mistral` depending on your backend
- If using external service, modify `IMMICH_ANALYZE_HOSTS` to point to your server(s)
- For llama.cpp server, provide `IMMICH_ANALYZE_API_KEY` if authentication is enabled
- For OpenRouter, provide `IMMICH_ANALYZE_API_KEY` (starts with `sk-or-`); the host defaults to `https://openrouter.ai/api`
- For Mistral, provide `IMMICH_ANALYZE_API_KEY`; the host defaults to `https://api.mistral.ai`
- After adding the Ollama service, you need to pull the model manually by executing:
  ```bash
  docker exec -it ollama ollama pull qwen3-vl:4b-thinking-q4_K_M
  ```
- For GPU acceleration with NVIDIA cards, uncomment the deploy section and ensure you have NVIDIA Container Toolkit installed

Make sure to:
1. Add the service(s) to your existing `docker-compose.yml` file
2. Add the required environment variables to your `.env` file

After adding the service, run:
```bash
docker-compose up -d immich-analyze
# If using internal Ollama service:
# docker-compose up -d ollama
```

### Nix

If you're using Nix or NixOS, you can build and run the application directly:

**Batch + monitor mode:**
```bash
IMMICH_API_URL=http://localhost:2283 IMMICH_API_KEY=your_key nix run github:timasoft/immich-analyze -- --batch --monitor
```

### From Source

1. Install Rust toolchain:
   ```bash
   curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
   ```

2. Install the project:
   ```bash
   cargo install immich-analyze
   ```

3. Run the application:

   **Batch + monitor mode:**
   ```bash
   IMMICH_API_URL=http://localhost:2283 IMMICH_API_KEY=your_key immich-analyze --batch --monitor
   ```

## Usage Examples

**Basic Batch Processing via Immich API**
```bash
IMMICH_API_URL=http://immich:2283 \
IMMICH_API_KEY=your_api_key \
immich-analyze \
  --interface ollama \
  --hosts "http://ollama-server:11434"
```

**Multi-User Batch Processing (Multiple API Keys)**
```bash
IMMICH_API_URL=http://immich:2283 \
IMMICH_API_KEY=user1_key,user2_key,user3_key \
immich-analyze \
  --interface ollama \
  --hosts "http://ollama-server:11434"
```

**Batch + Monitor Mode with API Access and llama.cpp**
```bash
IMMICH_API_URL=http://immich:2283 \
IMMICH_API_KEY=your_api_key \
IMMICH_ANALYZE_API_KEY=your-llamacpp-api-key \
immich-analyze \
  --batch --monitor \
  --interface llamacpp \
  --hosts "http://llamacpp-primary:8080,http://llamacpp-secondary:8080" \
  --api-poll-interval 30
```

**Batch Processing with Prompt Enrichment**
```bash
IMMICH_API_URL=http://immich:2283 \
IMMICH_API_KEY=your_api_key \
immich-analyze \
  --interface ollama \
  --hosts "http://ollama-server:11434" \
  --enrich-prompt
```

All settings and behavior notes are listed in [docs/configuration.md](docs/configuration.md).

## Model Recommendations

### For Ollama:
- `qwen3-vl:4b-thinking-q4_K_M` (Default) - Good balance of speed and accuracy
- `qwen3-vl:30b-a3b-thinking-q4_K_M` - Higher accuracy for complex images
- `qwen3-vl:2b-instruct-q4_K_M` - Faster processing for simpler descriptions

### For llama.cpp Server:
- Any GGUF vision model served via llama.cpp's OpenAI-compatible API
- Recommended: `qwen3-vl-4b-instruct-q4_k_m.gguf` or similar quantized variants

### For OpenRouter:
- Any vision-capable model available on OpenRouter
- The host defaults to `https://openrouter.ai/api`; supply your API key via `IMMICH_ANALYZE_API_KEY` or `--api-key`

### For Mistral:
- Any vision-capable model available on Mistral
- The host defaults to `https://api.mistral.ai`; supply your API key via `IMMICH_ANALYZE_API_KEY` or `--api-key`

Install Ollama models using:
```bash
ollama pull qwen3-vl:4b-thinking-q4_K_M
```

## Architecture

The application integrates with your Immich instance by analyzing preview images and storing generated descriptions. It supports three independent operation modes that can be combined:

- **Batch Mode** (`--batch`): Process all existing images in your library once. This is also the default when no mode flags are supplied.
- **Monitor Mode** (`--monitor`): Automatically process new images as they're added to Immich.
- **API Mode** (`--api`): Process assets submitted to `POST /analyze` on demand.
- **Combinations**: Pass any combination of the three flags. For example, `--batch --monitor` processes existing images in the background while monitoring for new additions, and `--api --batch --monitor` runs all three modes together. The deprecated hidden `--combined` flag is an alias for `--batch --monitor`.
- **Smart Search cooperation**: With `--wait-for-smart-search`, each analysis waits until Immich's `smartSearch` queue has no waiting or active jobs before downloading the thumbnail.

### Immich API
- Uses Immich REST API for all data operations
- No direct database or filesystem access required
- Polls Immich API for new assets at configurable interval (`--api-poll-interval`)
- Requires `IMMICH_API_URL` and `IMMICH_API_KEY` environment variables (supports multiple comma-separated keys)

#### Required API Key Permissions

The API key used must have the following permissions enabled in the Immich admin panel:

| Endpoint                     | Method | Permission                                      | Purpose                                     |
|------------------------------|--------|-------------------------------------------------|---------------------------------------------|
| `/api/search/metadata`       | POST   | `asset.read`                                    | List/search assets for batch processing     |
| `/api/assets/{id}/thumbnail` | GET    | `asset.view` (+ `asset.download` on `fullsize`) | Download thumbnail images for AI analysis   |
| `/api/assets/{id}`           | PUT    | `asset.update`                                  | Write generated descriptions back to assets |
| `/api/assets/{id}`           | GET    | `asset.read`                                    | Check asset existence and read metadata     |
| `/api/jobs`                  | GET    | `job.read`                                      | Read Smart Search queue status when enabled |

> **Note**: Ensure all three permissions (`asset.read`, `asset.view`, `asset.update`) are enabled. `job.read` is additionally required for `--wait-for-smart-search`.

## Troubleshooting

### Enable verbose logging
Set the `RUST_LOG` environment variable to see detailed logs:
```bash
RUST_LOG=debug immich-analyze --batch --monitor ...
```

### Check AI service status
- For Ollama: `systemctl status ollama` or `curl http://localhost:11434/api/tags`
- For llama.cpp: `curl http://localhost:8080/health`

### Slow analysis on local vision backends

By default `immich-analyze` sends the Immich **preview** rendition to the AI service. If your `preview-size` is set high, local backends such as Ollama or `llama.cpp` have to encode large multimodal patches.

Use the thumbnail instead of the preview:
```bash
immich-analyze --thumbnail-size thumbnail ...
# or via env var in Docker:
# IMMICH_ANALYZE_THUMBNAIL_SIZE=thumbnail
```
Thumbnails are analyzed faster but at lower image quality, which may reduce the accuracy of the generated descriptions.

Downscale the image locally before sending it:
```bash
immich-analyze --max-image-size 1024 ...
# or via env var in Docker:
# IMMICH_ANALYZE_MAX_IMAGE_SIZE=1024
```

### Permanent provider rejections

See [Behavior Notes](docs/configuration.md#behavior-notes) for retry/failover and content-policy rejection behavior.

## TODO:
- [x] Add llama.cpp support
- [x] Add support for Immich API
- [x] ~~Add waiting list~~ Add retry logic
- [x] Rename ignore-existing option/variable to overwrite-existing
- [x] Add support for multiple Immich API keys
- [x] Add tests
- [ ] Add JWT support
- [ ] Add NixOS service module
- [ ] Add video support

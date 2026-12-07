# Immich Analyze

Writes AI descriptions for the photos and videos in your [Immich](https://immich.app) library, so you can find them with Immich's search. It uses a vision model served by **Ollama**, a **llama.cpp server**, or **OpenRouter**, and works entirely through the Immich API.

> **Fork of [timasoft/immich-analyze](https://github.com/timasoft/immich-analyze).** Thank you to [timasoft](https://github.com/timasoft), who designed and built the application this fork is based on and released it as free software. This fork is maintained independently: changes aren't sent upstream and upstream releases aren't tracked, so please report problems with it here.

> [!WARNING]
> **AI-written code.** I am not a programmer and don't understand Rust. The changes in this fork were 100% coded by Claude (Anthropic's AI). I take no credit for the code, so please review it with that in mind.

## Quick start

You need a running Immich, an Immich API key ([permissions](docs/CONFIGURATION.md#api-key-permissions)) and a vision model. Add this to your Immich `docker-compose.yml`, with `IMMICH_API_URL` and `IMMICH_API_KEY` in `.env`:

```yaml
services:
  immich-analyze:
    image: ghcr.io/upmcplanetracker/immich-analyze:latest   # linux/amd64, linux/arm64
    container_name: immich-analyze
    restart: unless-stopped
    env_file:
      - .env
    environment:
      - TZ=America/New_York
      - IMMICH_ANALYZE_INTERFACE=ollama   # or llamacpp, openrouter
      - IMMICH_ANALYZE_HOSTS=http://ollama:11434
```

Then run `docker compose up -d immich-analyze`. A rootless Podman Quadlet setup is in the docs.

If the log stops partway or the summary is missing under Podman Quadlet, systemd's journal hit its log limit. Add `LogRateLimitIntervalSec=0` to the `[Service]` section of the `.container` file to fix it.

## Documentation

Everything else is in **[docs/CONFIGURATION.md](docs/CONFIGURATION.md)**:

- [How it works and operating modes](docs/CONFIGURATION.md#how-it-works)
- [Install: Podman Quadlet, Compose, building from source](docs/CONFIGURATION.md#install)
- [All settings](docs/CONFIGURATION.md#settings)
- [Several users](docs/CONFIGURATION.md#several-users) and [existing descriptions](docs/CONFIGURATION.md#existing-descriptions)
- [Troubleshooting](docs/CONFIGURATION.md#troubleshooting) and [development](docs/CONFIGURATION.md#development)

## License

[GPL-3.0-or-later](LICENSE), the same license as the original project.

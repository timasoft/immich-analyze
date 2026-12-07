use crate::prompt_enricher::DEFAULT_TAG_LIMIT;
use clap::{Parser, ValueEnum};
use std::num::NonZeroU32;

#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq, Default)]
#[value(rename_all = "lower")]
pub enum Interface {
    #[default]
    Ollama,
    Llamacpp,
    OpenRouter,
}

#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ThumbnailSize {
    /// Preview rendition (higher resolution, slower analysis)
    Preview,
    /// Thumbnail rendition (lower resolution, faster analysis; the default)
    #[default]
    Thumbnail,
    /// Fullsize rendition (highest resolution, slowest analysis)
    Fullsize,
}

impl std::fmt::Display for ThumbnailSize {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Preview => write!(f, "preview"),
            Self::Thumbnail => write!(f, "thumbnail"),
            Self::Fullsize => write!(f, "fullsize"),
        }
    }
}

#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OverwritePolicy {
    /// Only analyze assets without any description
    #[default]
    None,
    /// Analyze every asset; the description is replaced (only its `[AI]` block with --preserve-human)
    All,
    /// Analyze assets without an `[AI]...[/AI]` block (empty or human-only descriptions); human
    /// text is kept and the `[AI]` block appended
    MissingAi,
}

#[derive(Parser, Debug, Clone)]
#[command(author, version = crate::VERSION, about, long_about = None)]
#[expect(clippy::struct_excessive_bools)]
pub struct Args {
    /// Enable API monitoring mode
    #[arg(short, long)]
    pub monitor: bool,
    /// Enable combined mode: process existing images then monitor for new ones
    #[arg(short, long)]
    pub combined: bool,
    /// Analyze every asset, even those that already have a description (same as
    /// --overwrite-policy all). Existing descriptions are replaced unless --preserve-human is set
    #[arg(short, long)]
    pub overwrite_existing: bool,
    /// Which assets to analyze [default: none]:
    /// none (only assets without any description),
    /// all (every asset; replaces the description, or only its `[AI]` block with --preserve-human),
    /// missing-ai (assets without an `[AI]...[/AI]` block; human-written text is always kept and
    /// the `[AI]` block appended).
    /// Takes precedence over --overwrite-existing.
    #[arg(short = 'O', long, value_enum)]
    pub overwrite_policy: Option<OverwritePolicy>,
    /// Keep human-written text: replace only the `[AI]...[/AI]` block, or append one when there
    /// is none. Matters with --overwrite-policy all; missing-ai always keeps human text and none
    /// only analyzes assets without a description
    #[arg(short, long, conflicts_with = "disable_ai_wrapper")]
    pub preserve_human: bool,
    /// Immich API base URL (required)
    #[arg(long, env = "IMMICH_API_URL")]
    pub immich_api_url: Option<String>,
    /// Immich API authentication key(s) (required).
    /// Provide multiple keys comma-separated for multi-user setups.
    #[arg(
        long,
        env = "IMMICH_API_KEY",
        value_delimiter = ',',
        hide_env_values = true
    )]
    pub immich_api_keys: Vec<String>,
    /// API poll interval in seconds
    #[arg(long, default_value_t = 10)]
    pub api_poll_interval: u32,
    /// Monitor mode: how many times to retry an asset that failed with a transient error
    /// (Immich or AI host unreachable, 5xx, timeout), with exponential backoff. 0 disables retries
    #[arg(
        long,
        env = "IMMICH_ANALYZE_MONITOR_RETRY_ATTEMPTS",
        default_value_t = 5
    )]
    pub monitor_retry_attempts: u32,
    /// Which Immich thumbnail rendition to analyze: thumbnail (lower
    /// resolution, faster; the default), preview (higher resolution, slower
    /// analysis) or fullsize (highest resolution, slowest)
    #[arg(long, value_enum, default_value_t = ThumbnailSize::Thumbnail)]
    pub thumbnail_size: ThumbnailSize,
    /// Downscale images whose longest edge exceeds this many pixels before sending
    /// them to the AI service (preserves aspect ratio). 0 disables downscaling
    #[arg(long, default_value_t = 0)]
    pub max_image_size: u32,
    /// Model name for image analysis
    #[arg(long, default_value = "qwen3-vl:4b-thinking-q4_K_M")]
    pub model_name: String,
    /// AI service interface type
    #[arg(long, value_enum, default_value = "ollama")]
    pub interface: Interface,
    #[expect(clippy::doc_markdown)]
    /// Host URLs (Ollama, llama.cpp server, or OpenRouter)
    #[arg(
        long,
        value_delimiter = ',',
        default_value = "http://localhost:11434",
        default_value_if("interface", "openrouter", "https://openrouter.ai/api")
    )]
    pub hosts: Vec<String>,
    #[expect(clippy::doc_markdown)]
    /// API key for authentication (llama.cpp server or OpenRouter)
    #[arg(long, env = "IMMICH_ANALYZE_API_KEY", hide_env_values = true)]
    pub api_key: Option<String>,
    /// Disable the startup model existence check against the configured AI hosts
    #[arg(long, default_value_t = false)]
    pub no_preflight_model_check: bool,
    /// Maximum number of concurrent requests
    #[arg(long, default_value_t = 4)]
    pub max_concurrent: usize,
    /// Circuit breaker cooldown in seconds after a host first trips; doubles on each further
    /// trip up to --breaker-max-cooldown
    #[arg(long, default_value_t = 60)]
    pub unavailable_duration: u64,
    /// Consecutive failures (5xx, timeout, connection error) that open a host's circuit
    /// breaker. HTTP 429 never counts: it only pauses the host for Retry-After
    #[arg(long, default_value_t = NonZeroU32::new(3).unwrap_or(NonZeroU32::MIN))]
    pub breaker_failure_threshold: NonZeroU32,
    /// Upper limit in seconds for circuit breaker cooldowns, 429 pauses, Retry-After values
    /// and the backoff between retry cycles
    #[arg(long, default_value_t = 600)]
    pub breaker_max_cooldown: u64,
    /// AI request timeout in seconds (one analysis, including time queued in the model server).
    /// The health endpoint allows this plus 60 s without activity
    #[arg(long, default_value_t = 300)]
    pub timeout: u64,
    /// Timeout in seconds for each Immich API request, including the thumbnail download.
    /// Raise it for --thumbnail-size fullsize over a slow connection
    #[arg(long, env = "IMMICH_ANALYZE_IMMICH_TIMEOUT", default_value_t = 60)]
    pub immich_timeout: u64,
    /// Prompt for generating image description
    #[arg(
        long,
        default_value = concat!(
            "Create a detailed description for the image for proper image search functionality. ",
            "In the response, provide only the description without introductory words. ",
            "Also specify the image format (Wallpaper, Screenshot, Drawing, City photo, Selfie, etc.). ",
            "The format must be correct. If in doubt, name the most likely option and don't think too long."
        )
    )]
    pub prompt: String,
    /// Maximum number of retry attempts (0 = infinite)
    #[arg(long, default_value_t = 0)]
    pub max_retries: u32,
    /// Initial delay between retry cycles in seconds; doubles on each cycle (with jitter) up
    /// to --breaker-max-cooldown. Also the first pause after a 429 without Retry-After
    #[arg(long, default_value_t = 5)]
    pub retry_delay_seconds: u64,
    /// Enable prompt enrichment with asset metadata (date, location, camera info)
    #[arg(long, default_value_t = false)]
    pub enrich_prompt: bool,
    /// With --enrich-prompt: maximum characters of tag text added to the prompt. Tags that are
    /// entirely a date (2024-03-15, 2024/March) are dropped first. 0 disables filtering and the limit
    #[arg(long, env = "IMMICH_ANALYZE_LIMIT_TAGS", default_value_t = DEFAULT_TAG_LIMIT)]
    pub limit_tags: usize,
    /// Store the AI text without the `[AI]...[/AI]` wrapper. The whole description is then
    /// replaced (human text included), and later runs cannot tell AI text from human text
    #[arg(long, default_value_t = false, conflicts_with = "preserve_human")]
    pub disable_ai_wrapper: bool,
    /// Send a notification to the bell in Immich's web UI when the batch pass finishes: each
    /// user whose assets got a description is told how many, and the admin gets the totals.
    /// Needs a key that belongs to an Immich admin, with the `notification.create` permission
    #[arg(long, default_value_t = false)]
    pub immich_notifications: bool,
    /// Disable final output with analysis results and statistics after batch processing
    #[arg(long, default_value_t = false)]
    pub no_final_output: bool,
    /// Disable waiting for Immich to become available on startup
    #[arg(long, default_value_t = false)]
    pub no_wait_for_immich: bool,
    /// Maximum time in seconds to wait for Immich to become available (0 = no limit)
    #[arg(long, default_value_t = 120)]
    pub wait_timeout: u64,
    /// Interval in seconds between retry attempts when waiting for Immich
    #[arg(long, default_value_t = 5)]
    pub wait_retry_interval: u64,
    /// Port for health check HTTP server (0 to disable)
    #[arg(long, default_value_t = 3000)]
    pub health_port: u16,
}

impl Args {
    #[must_use]
    pub fn effective_overwrite_policy(&self) -> OverwritePolicy {
        match self.overwrite_policy {
            Some(policy) => policy,
            None if self.overwrite_existing => OverwritePolicy::All,
            None => OverwritePolicy::default(),
        }
    }
}

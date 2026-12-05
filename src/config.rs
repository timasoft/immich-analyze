use crate::{
    args::{Args, OverwritePolicy, ThumbnailSize},
    host_manager::HostManager,
    immich_api::ApiProvider,
    prompt_enricher::DEFAULT_TAG_LIMIT,
};

#[derive(Debug, Clone)]
#[expect(
    clippy::module_name_repetitions,
    reason = "a config type in the `config` module reads better with the `Config` suffix"
)]
pub struct MonitorConfig {
    pub overwrite_policy: OverwritePolicy,
    pub api_poll_interval: u32,
    pub monitor_retry_attempts: u32,
    pub enrich_prompt: bool,
    /// Maximum characters of tag text in an enriched prompt (`--limit-tags`).
    pub tag_limit: usize,
    pub preserve_human: bool,
    pub disable_ai_wrapper: bool,
    pub thumbnail_size: ThumbnailSize,
    /// Maximum number of assets processed at once (same `--max-concurrent` as batch mode).
    pub max_concurrent: usize,
}

impl MonitorConfig {
    #[must_use]
    pub fn from_args(args: &Args) -> Self {
        Self {
            overwrite_policy: args.effective_overwrite_policy(),
            api_poll_interval: args.api_poll_interval,
            monitor_retry_attempts: args.monitor_retry_attempts,
            enrich_prompt: args.enrich_prompt,
            tag_limit: args.limit_tags,
            preserve_human: args.preserve_human,
            disable_ai_wrapper: args.disable_ai_wrapper,
            thumbnail_size: args.thumbnail_size,
            max_concurrent: args.max_concurrent.max(1),
        }
    }
}

#[derive(Clone)]
pub struct ProcessingContext<'a> {
    pub immich_api_provider: &'a ApiProvider,
    pub prompt: &'a str,
    pub host_manager: &'a HostManager,
    pub overwrite_policy: OverwritePolicy,
    pub enrich_prompt: bool,
    /// Maximum characters of tag text in an enriched prompt; `0` means unlimited.
    pub tag_limit: usize,
    pub preserve_human: bool,
    pub disable_ai_wrapper: bool,
}

impl<'a> ProcessingContext<'a> {
    #[must_use]
    pub const fn new(
        immich_api_provider: &'a ApiProvider,
        prompt: &'a str,
        host_manager: &'a HostManager,
        overwrite_policy: OverwritePolicy,
        enrich_prompt: bool,
        preserve_human: bool,
        disable_ai_wrapper: bool,
    ) -> Self {
        Self {
            immich_api_provider,
            prompt,
            host_manager,
            overwrite_policy,
            enrich_prompt,
            tag_limit: DEFAULT_TAG_LIMIT,
            preserve_human,
            disable_ai_wrapper,
        }
    }

    /// Whether human-written text in an existing description survives the update.
    ///
    /// True with `--preserve-human`, and always with the `missing-ai` policy: that policy only
    /// picks assets whose description has no `[AI]` block, i.e. human-only text, and must not
    /// replace it. False with `--disable-ai-wrapper`, where the stored AI text has no markers and
    /// could not be told apart from human text on the next run.
    #[must_use]
    pub fn keeps_human_text(&self) -> bool {
        !self.disable_ai_wrapper
            && (self.preserve_human || self.overwrite_policy == OverwritePolicy::MissingAi)
    }

    /// Replaces the default tag limit, see [`crate::prompt_enricher::PromptContext::selected_tags`].
    #[must_use]
    pub const fn with_tag_limit(mut self, tag_limit: usize) -> Self {
        self.tag_limit = tag_limit;
        self
    }
}

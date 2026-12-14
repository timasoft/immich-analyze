use crate::{
    args::{Args, OverwritePolicy, ThumbnailSize},
    host_manager::HostManager,
    immich_api::ApiProvider,
};

#[derive(Debug, Clone)]
#[expect(
    clippy::module_name_repetitions,
    reason = "a config type in the `config` module reads better with the `Config` suffix"
)]
#[expect(clippy::struct_excessive_bools)]
pub struct MonitorConfig {
    pub lang: String,
    pub overwrite_policy: OverwritePolicy,
    pub api_poll_interval: u32,
    pub enrich_prompt: bool,
    pub preserve_human: bool,
    pub disable_ai_wrapper: bool,
    pub thumbnail_size: ThumbnailSize,
    pub wait_for_smart_search: bool,
    pub smart_search_poll_interval: u64,
    pub smart_search_progress_log_interval: u64,
}

impl MonitorConfig {
    #[must_use]
    pub fn from_args(args: &Args, lang: &str) -> Self {
        Self {
            lang: lang.to_owned(),
            overwrite_policy: args.effective_overwrite_policy(),
            api_poll_interval: args.api_poll_interval,
            enrich_prompt: args.enrich_prompt,
            preserve_human: args.preserve_human,
            disable_ai_wrapper: args.disable_ai_wrapper,
            thumbnail_size: args.thumbnail_size,
            wait_for_smart_search: args.wait_for_smart_search,
            smart_search_poll_interval: args.smart_search_poll_interval,
            smart_search_progress_log_interval: args.smart_search_progress_log_interval,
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
            preserve_human,
            disable_ai_wrapper,
        }
    }
}

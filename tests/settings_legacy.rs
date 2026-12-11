//! A settings file saved by an older version (without the processing fields) is still read:
//! the missing fields keep their default value.

use immich_analyze::args::{OverwritePolicy, ThumbnailSize};
use immich_analyze::settings::{self, Tunables};

#[test]
fn old_settings_file_keeps_defaults_for_missing_fields() {
    let dir = std::env::temp_dir().join(format!("immich-analyze-legacy-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temporary directory");
    let file = dir.join("settings.json");
    std::fs::write(
        &file,
        r#"{"prompt":"saved prompt","model_name":"saved-model","parallel":2,"reasoning_effort":"minimal"}"#,
    )
    .expect("settings file");

    let defaults = Tunables {
        prompt: "default prompt".to_owned(),
        model_name: "default-model".to_owned(),
        parallel: 4,
        reasoning_effort: None,
        enrich_prompt: true,
        overwrite_policy: OverwritePolicy::MissingAi,
        thumbnail_size: ThumbnailSize::Thumbnail,
        max_image_size: 1024,
        timeout: 600,
        max_retries: 3,
        retry_delay: 7,
    };
    let effective = settings::init(defaults, Some(file));

    assert_eq!(effective.prompt, "saved prompt");
    assert_eq!(effective.model_name, "saved-model");
    assert_eq!(effective.parallel, 2);
    assert_eq!(effective.reasoning_effort.as_deref(), Some("minimal"));
    assert!(effective.enrich_prompt);
    assert_eq!(effective.thumbnail_size, ThumbnailSize::Thumbnail);
    assert_eq!(effective.max_retries, 3);
    assert_eq!(effective.retry_delay, 7);

    let _ignored: std::io::Result<()> = std::fs::remove_dir_all(&dir);
}

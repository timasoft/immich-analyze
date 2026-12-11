//! Settings changed at runtime: saved to the settings file, read back at the next start, and
//! applied to the processing slots (and waiting for them to be free). One test, because settings are process-wide.

use immich_analyze::args::{OverwritePolicy, ThumbnailSize};
use immich_analyze::settings::{self, Tunables};
use std::time::Duration;

fn tunables(prompt: &str, parallel: usize) -> Tunables {
    Tunables {
        prompt: prompt.to_owned(),
        model_name: "model-a".to_owned(),
        parallel,
        reasoning_effort: None,
        enrich_prompt: false,
        overwrite_policy: OverwritePolicy::MissingAi,
        thumbnail_size: ThumbnailSize::Preview,
        max_image_size: 1024,
        timeout: 300,
        max_retries: 0,
        retry_delay: 5,
    }
}

#[tokio::test]
async fn settings_are_saved_applied_and_reset() {
    let dir = std::env::temp_dir().join(format!("immich-analyze-settings-{}", std::process::id()));
    let file = dir.join("settings.json");
    let _ignored: std::io::Result<()> = std::fs::remove_dir_all(&dir);

    let effective = settings::init(tunables("default prompt", 1), Some(file.clone()));
    assert_eq!(effective.prompt, "default prompt");
    assert_eq!(settings::prompt_or("fallback"), "default prompt");

    // One slot: a second one waits until the first is dropped.
    let first = settings::acquire_slot().await;
    assert!(
        tokio::time::timeout(Duration::from_millis(100), settings::acquire_slot())
            .await
            .is_err()
    );

    let mut changed = tunables("new prompt", 2);
    changed.model_name = "model-b".to_owned();
    changed.reasoning_effort = Some("minimal".to_owned());
    settings::update(&changed).expect("valid settings");
    assert_eq!(settings::prompt_or("fallback"), "new prompt");
    assert_eq!(settings::model_or("fallback"), "model-b");
    assert_eq!(settings::reasoning_effort().as_deref(), Some("minimal"));

    // Two slots now: a second one is granted while the first is still held.
    let second = tokio::time::timeout(Duration::from_millis(100), settings::acquire_slot())
        .await
        .expect("a second slot is free after raising the limit");

    // Waiting for idle lasts until every slot is given back.
    let idle = tokio::spawn(settings::wait_until_idle());
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!idle.is_finished());
    drop(first);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!idle.is_finished());
    drop(second);
    tokio::time::timeout(Duration::from_millis(500), idle)
        .await
        .expect("idle once both slots are free")
        .expect("task did not panic");

    let saved: Tunables =
        serde_json::from_str(&std::fs::read_to_string(&file).expect("settings file written"))
            .expect("valid JSON");
    assert_eq!(saved, changed);

    assert!(settings::update(&tunables("", 2)).is_err());
    assert_eq!(settings::prompt_or("fallback"), "new prompt");

    settings::reset().expect("reset");
    assert_eq!(settings::prompt_or("fallback"), "default prompt");
    assert!(!file.exists());

    let _ignored: std::io::Result<()> = std::fs::remove_dir_all(&dir);
}

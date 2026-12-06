//! Settings that can be changed while running, from the status page.
//!
//! They cover the prompt, the model, how many assets are processed in parallel, the reasoning
//! effort sent to the model, and how assets are processed (prompt enrichment, overwrite policy,
//! image sizes, timeout, retries).
//!
//! The command line and environment give the defaults ([`init`]). Changes made on the status
//! page ([`update`]) apply to the next assets and are saved to an optional JSON file, which
//! takes precedence over the defaults at the next start until it is reset ([`reset`]).

use crate::args::{OverwritePolicy, ThumbnailSize};
use log::{info, warn};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{OnceLock, PoisonError, RwLock};
use tokio::sync::Notify;

/// Highest number of assets processed in parallel that can be set.
pub const MAX_PARALLEL: usize = 32;
/// Longest prompt accepted from the status page, in characters.
pub const MAX_PROMPT_CHARS: usize = 20_000;
/// Reasoning efforts that can be requested; how a model reacts to each is up to the model.
pub const REASONING_EFFORTS: [&str; 5] = ["none", "minimal", "low", "medium", "high"];

/// The settings that can be changed while running.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tunables {
    /// Prompt sent with every image.
    pub prompt: String,
    /// Model requested from the AI hosts.
    pub model_name: String,
    /// How many assets are processed at the same time.
    pub parallel: usize,
    /// Reasoning effort sent with each request (llama.cpp and `OpenRouter`); `None` leaves
    /// the host's default.
    #[serde(default)]
    pub reasoning_effort: Option<String>,
    /// Add the asset's metadata (date, place, people, camera…) to the prompt.
    pub enrich_prompt: bool,
    /// Which assets to (re)describe.
    pub overwrite_policy: OverwritePolicy,
    /// Immich rendition downloaded for the analysis.
    pub thumbnail_size: ThumbnailSize,
    /// Longest edge of the image sent to the model, in pixels.
    pub max_image_size: u32,
    /// Timeout of one request to the model, in seconds.
    pub timeout: u64,
    /// Attempts per asset when every host fails (0 = no limit).
    pub max_retries: u32,
    /// Delay between attempts, in seconds.
    pub retry_delay: u64,
}

impl Tunables {
    /// Checks values received from the status page.
    ///
    /// # Errors
    /// Returns a message describing the first invalid value.
    pub fn validate(&self) -> Result<(), String> {
        if self.prompt.trim().is_empty() {
            return Err("The prompt is empty".to_owned());
        }
        if self.prompt.chars().count() > MAX_PROMPT_CHARS {
            return Err(format!(
                "The prompt is longer than {MAX_PROMPT_CHARS} characters"
            ));
        }
        if self.model_name.trim().is_empty() {
            return Err("The model name is empty".to_owned());
        }
        if !(1..=MAX_PARALLEL).contains(&self.parallel) {
            return Err(format!(
                "The number of assets in parallel must be between 1 and {MAX_PARALLEL}"
            ));
        }
        if !(128..=8192).contains(&self.max_image_size) {
            return Err("The image size must be between 128 and 8192 pixels".to_owned());
        }
        if !(10..=3600).contains(&self.timeout) {
            return Err("The timeout must be between 10 and 3600 seconds".to_owned());
        }
        if self.max_retries > 20 {
            return Err("The number of attempts must be between 0 (no limit) and 20".to_owned());
        }
        if self.retry_delay > 600 {
            return Err("The delay between attempts must be at most 600 seconds".to_owned());
        }
        if let Some(effort) = &self.reasoning_effort
            && !REASONING_EFFORTS.contains(&effort.as_str())
        {
            return Err(format!(
                "Unknown reasoning effort '{effort}' (expected one of: {})",
                REASONING_EFFORTS.join(", ")
            ));
        }
        Ok(())
    }
}

struct Store {
    defaults: Tunables,
    current: Tunables,
    file: Option<PathBuf>,
    saved: bool,
}

static STORE: OnceLock<RwLock<Store>> = OnceLock::new();
static IN_USE: AtomicUsize = AtomicUsize::new(0);
static SLOT_FREED: Notify = Notify::const_new();

/// Reads a saved settings file. Fields missing from it (saved by an older version) keep their
/// default value.
fn load(path: &Path, defaults: &Tunables) -> Option<Tunables> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return None,
        Err(err) => {
            warn!("Cannot read settings file {}: {err}", path.display());
            return None;
        }
    };
    let merged = serde_json::from_str::<serde_json::Value>(&text).and_then(|saved| {
        let mut merged = serde_json::to_value(defaults)?;
        if let (Some(target), serde_json::Value::Object(fields)) = (merged.as_object_mut(), saved) {
            target.extend(fields);
        }
        serde_json::from_value::<Tunables>(merged)
    });
    match merged {
        Ok(saved) => match saved.validate() {
            Ok(()) => {
                info!(
                    "Using settings saved from the status page in {}",
                    path.display()
                );
                Some(saved)
            }
            Err(err) => {
                warn!("Ignoring settings file {}: {err}", path.display());
                None
            }
        },
        Err(err) => {
            warn!("Ignoring settings file {}: {err}", path.display());
            None
        }
    }
}

fn save(path: &Path, tunables: &Tunables) -> Result<(), String> {
    let json = serde_json::to_string_pretty(tunables).map_err(|err| err.to_string())?;
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent).map_err(|err| format!("{}: {err}", parent.display()))?;
    }
    // Write next to the file, then rename: a crash never leaves a half-written file.
    let temporary = path.with_extension("json.tmp");
    std::fs::write(&temporary, json).map_err(|err| format!("{}: {err}", temporary.display()))?;
    std::fs::rename(&temporary, path).map_err(|err| format!("{}: {err}", path.display()))
}

/// Sets the defaults (from the command line or environment) and loads the settings saved in
/// `file`, if any. Returns the settings in effect.
pub fn init(defaults: Tunables, file: Option<PathBuf>) -> Tunables {
    let saved = file.as_deref().and_then(|path| load(path, &defaults));
    let store = Store {
        saved: saved.is_some(),
        current: saved.unwrap_or_else(|| defaults.clone()),
        defaults,
        file,
    };
    let current = store.current.clone();
    if STORE.set(RwLock::new(store)).is_err() {
        warn!("Settings were already initialized; keeping the first ones");
    }
    current
}

fn read<T>(get: impl FnOnce(&Store) -> T) -> Option<T> {
    STORE
        .get()
        .map(|lock| get(&lock.read().unwrap_or_else(PoisonError::into_inner)))
}

/// The prompt in effect, or `fallback` if settings were never initialized.
#[must_use]
pub fn prompt_or(fallback: &str) -> String {
    read(|store| store.current.prompt.clone()).unwrap_or_else(|| fallback.to_owned())
}

/// The model in effect, or `fallback` if settings were never initialized.
#[must_use]
pub fn model_or(fallback: &str) -> String {
    read(|store| store.current.model_name.clone()).unwrap_or_else(|| fallback.to_owned())
}

/// The reasoning effort in effect, if one is set.
#[must_use]
pub fn reasoning_effort() -> Option<String> {
    read(|store| store.current.reasoning_effort.clone()).flatten()
}

/// A setting in effect, or `fallback` if settings were never initialized.
pub fn get<T>(pick: impl FnOnce(&Tunables) -> T, fallback: T) -> T {
    read(|store| pick(&store.current)).unwrap_or(fallback)
}

fn parallel() -> usize {
    read(|store| store.current.parallel).unwrap_or(usize::MAX)
}

/// Replaces the settings in effect and saves them to the settings file, if there is one.
///
/// # Errors
/// Returns a message if a value is invalid, settings were never initialized, or the file
/// cannot be written (the new settings are then in effect but not saved).
pub fn update(tunables: &Tunables) -> Result<(), String> {
    tunables.validate()?;
    let lock = STORE
        .get()
        .ok_or_else(|| "Settings are not available".to_owned())?;
    let file = {
        let mut store = lock.write().unwrap_or_else(PoisonError::into_inner);
        store.current = tunables.clone();
        store.saved = store.file.is_some();
        store.file.clone()
    };
    SLOT_FREED.notify_waiters();
    info!(
        "Settings changed from the status page: model {}, {} in parallel, reasoning effort {}",
        tunables.model_name,
        tunables.parallel,
        tunables.reasoning_effort.as_deref().unwrap_or("default")
    );
    file.map_or(Ok(()), |path| save(&path, tunables))
}

/// Goes back to the defaults and deletes the settings file.
///
/// # Errors
/// Returns a message if settings were never initialized or the file cannot be deleted.
pub fn reset() -> Result<(), String> {
    let lock = STORE
        .get()
        .ok_or_else(|| "Settings are not available".to_owned())?;
    let file = {
        let mut store = lock.write().unwrap_or_else(PoisonError::into_inner);
        store.current = store.defaults.clone();
        store.saved = false;
        store.file.clone()
    };
    SLOT_FREED.notify_waiters();
    info!("Settings reset to their defaults from the status page");
    match file.map(std::fs::remove_file) {
        Some(Err(err)) if err.kind() != std::io::ErrorKind::NotFound => Err(err.to_string()),
        _ => Ok(()),
    }
}

#[derive(Serialize)]
struct View<'a> {
    current: &'a Tunables,
    defaults: &'a Tunables,
    saved: bool,
    persistent: bool,
    max_parallel: usize,
    reasoning_efforts: [&'static str; 5],
}

/// Returns the JSON document served at `/api/settings`.
#[must_use]
pub fn view_json() -> String {
    read(|store| {
        serde_json::to_string(&View {
            current: &store.current,
            defaults: &store.defaults,
            saved: store.saved,
            persistent: store.file.is_some(),
            max_parallel: MAX_PARALLEL,
            reasoning_efforts: REASONING_EFFORTS,
        })
        .unwrap_or_else(|_| "{}".to_owned())
    })
    .unwrap_or_else(|| "null".to_owned())
}

/// A processing slot; dropping it frees the slot.
#[derive(Debug)]
pub struct Slot(());

impl Drop for Slot {
    fn drop(&mut self) {
        // A slot only exists after a successful increment, so this never goes below zero.
        IN_USE.fetch_sub(1, Ordering::SeqCst);
        SLOT_FREED.notify_waiters();
    }
}

/// Waits for a free processing slot. At most [`Tunables::parallel`] slots are held at once,
/// and a change of that number takes effect on the next slots.
pub async fn acquire_slot() -> Slot {
    loop {
        let notified = std::pin::pin!(SLOT_FREED.notified());
        let mut notified = notified;
        notified.as_mut().enable();
        let used = IN_USE.load(Ordering::SeqCst);
        if used < parallel() {
            if IN_USE
                .compare_exchange(
                    used,
                    used.saturating_add(1),
                    Ordering::SeqCst,
                    Ordering::SeqCst,
                )
                .is_ok()
            {
                return Slot(());
            }
            // Another task took a slot meanwhile: look again.
            continue;
        }
        notified.await;
    }
}

/// Waits until no processing slot is held: every asset that was being processed is done.
pub async fn wait_until_idle() {
    loop {
        let notified = std::pin::pin!(SLOT_FREED.notified());
        let mut notified = notified;
        notified.as_mut().enable();
        if IN_USE.load(Ordering::SeqCst) == 0 {
            return;
        }
        notified.await;
    }
}

#[cfg(test)]
mod tests {
    use super::{MAX_PARALLEL, Tunables};
    use crate::args::{OverwritePolicy, ThumbnailSize};

    fn valid() -> Tunables {
        Tunables {
            prompt: "Describe the image".to_owned(),
            model_name: "model".to_owned(),
            parallel: 4,
            reasoning_effort: Some("minimal".to_owned()),
            enrich_prompt: true,
            overwrite_policy: OverwritePolicy::MissingAi,
            thumbnail_size: ThumbnailSize::Preview,
            max_image_size: 1024,
            timeout: 600,
            max_retries: 0,
            retry_delay: 5,
        }
    }

    #[test]
    fn validate_accepts_sensible_values() {
        assert_eq!(valid().validate(), Ok(()));
    }

    #[test]
    fn validate_rejects_bad_values() {
        let mut empty_prompt = valid();
        empty_prompt.prompt = "  ".to_owned();
        assert!(empty_prompt.validate().is_err());

        let mut too_many = valid();
        too_many.parallel = MAX_PARALLEL.saturating_add(1);
        assert!(too_many.validate().is_err());

        let mut none = valid();
        none.parallel = 0;
        assert!(none.validate().is_err());

        let mut effort = valid();
        effort.reasoning_effort = Some("extreme".to_owned());
        assert!(effort.validate().is_err());

        let mut tiny = valid();
        tiny.max_image_size = 16;
        assert!(tiny.validate().is_err());

        let mut short = valid();
        short.timeout = 1;
        assert!(short.validate().is_err());
    }
}

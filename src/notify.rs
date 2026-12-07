//! Optional notifications in Immich's web UI (the bell), sent when a batch pass finishes
//! (`--immich-notifications`).
//!
//! Every user whose assets got a description is told how many, and the admin is also told the
//! totals for every user. Nothing is sent when no asset changed. Immich only lets admins create
//! notifications, so they all go out through the first key that belongs to an admin
//! ([`ApiProvider::admin_key`]); the other keys need no extra permission.

use crate::{
    asset_processing::{RunCounts, result_category},
    error::AnalysisError,
    host_manager::ImageAnalysisResult,
    immich_api::{ApiProvider, ImmichNotification, KeyUser},
    progress::format_duration,
};
use log::{info, warn};
use reqwest::StatusCode;
use std::{collections::BTreeMap, time::Duration};
use uuid::Uuid;

/// Title of the notification sent when a batch pass finishes.
pub const BATCH_TITLE: &str = "immich-analyze: library pass finished";

/// Tallies batch results per Immich user who owns the asset
/// ([`ApiProvider::asset_owner_user`]). Assets whose owner is unknown are left out.
#[must_use]
pub fn counts_per_user(
    results: &[(String, Result<ImageAnalysisResult, AnalysisError>)],
    immich_api_provider: &ApiProvider,
) -> BTreeMap<Uuid, RunCounts> {
    let mut per_user: BTreeMap<Uuid, RunCounts> = BTreeMap::new();
    for (asset_id, result) in results {
        let Some(owner) = Uuid::parse_str(asset_id)
            .ok()
            .and_then(|id| immich_api_provider.asset_owner_user(&id))
        else {
            continue;
        };
        per_user
            .entry(owner)
            .or_default()
            .record(result_category(asset_id, result));
    }
    per_user
}

/// Builds the notifications for a finished batch pass.
///
/// * Each user with at least one described asset gets their own count, e.g.
///   `812 of your photos and videos got an AI description (3 failed). The pass took 4h 05m.`
/// * The admin (`admin`) also gets the totals for every user, even with no assets of their own.
/// * Nothing is sent when no asset was described.
///
/// `users` supplies the names for the admin's per-user breakdown. The level is `warning` when
/// the recipient's count (the admin: the total) includes failures, `success` otherwise.
#[must_use]
pub fn batch_notifications(
    per_user: &BTreeMap<Uuid, RunCounts>,
    users: &[KeyUser],
    admin: Option<Uuid>,
    elapsed: Duration,
) -> Vec<ImmichNotification> {
    let total = per_user
        .values()
        .fold(RunCounts::default(), RunCounts::plus);
    if total.successful == 0 {
        return Vec::new();
    }
    let took = format_duration(elapsed);
    let mut notifications = Vec::new();

    for (user_id, counts) in per_user {
        if counts.successful == 0 || Some(*user_id) == admin {
            continue;
        }
        notifications.push(notification(
            *user_id,
            format!("{}. The pass took {took}.", own_sentence(counts)),
            counts.failed,
        ));
    }

    if let Some(admin_id) = admin {
        let own = per_user.get(&admin_id).copied().unwrap_or_default();
        let own_part = if own.successful > 0 {
            own_sentence(&own)
        } else {
            "None of your photos and videos changed".to_owned()
        };
        let others_have_changes = per_user
            .iter()
            .any(|(user_id, counts)| *user_id != admin_id && counts.successful > 0);
        let all_part = if others_have_changes {
            format!(" All users: {}.", totals_sentence(per_user, &total, users))
        } else {
            String::new()
        };
        notifications.push(notification(
            admin_id,
            format!("{own_part}.{all_part} The pass took {took}."),
            total.failed,
        ));
    }
    notifications
}

/// `812 of your photos and videos got an AI description (3 failed)`.
fn own_sentence(counts: &RunCounts) -> String {
    let failed = if counts.failed > 0 {
        format!(" ({} failed)", counts.failed)
    } else {
        String::new()
    };
    format!(
        "{} of your photos and videos got an AI description{failed}",
        counts.successful
    )
}

/// `1203 described, 5 failed (Eric: 812, Melissa: 391)`.
fn totals_sentence(
    per_user: &BTreeMap<Uuid, RunCounts>,
    total: &RunCounts,
    users: &[KeyUser],
) -> String {
    let breakdown = per_user
        .iter()
        .filter(|(_, counts)| counts.successful > 0)
        .map(|(user_id, counts)| format!("{}: {}", user_name(*user_id, users), counts.successful))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "{} described, {} failed ({breakdown})",
        total.successful, total.failed
    )
}

/// The user's display name, or the start of their ID when unknown.
fn user_name(user_id: Uuid, users: &[KeyUser]) -> String {
    users
        .iter()
        .find(|user| user.id == user_id)
        .and_then(|user| user.name.clone())
        .unwrap_or_else(|| {
            let id = user_id.to_string();
            format!("user {}", id.get(..8).unwrap_or(&id))
        })
}

fn notification(user_id: Uuid, description: String, failed: u32) -> ImmichNotification {
    ImmichNotification {
        user_id,
        title: BATCH_TITLE.to_owned(),
        description,
        level: if failed > 0 { "warning" } else { "success" },
        kind: "Custom",
    }
}

/// Logs at startup whether notifications can be sent, so a missing admin key shows up before
/// a long batch pass instead of after it.
pub fn log_notification_setup(immich_api_provider: &ApiProvider) {
    match immich_api_provider.admin_key() {
        Some(key) => info!(
            "Immich notifications on: sent with key #{} when the batch pass finishes",
            immich_api_provider.key_label(key)
        ),
        None => warn!(
            "Immich notifications are on, but no API key belongs to an Immich admin (or the \
             keys lack user.read, so that cannot be checked); no notifications will be sent"
        ),
    }
}

/// Sends the notifications for a finished batch pass (see [`batch_notifications`]).
/// Best-effort: failures are logged and never stop the run.
pub async fn send_batch_notifications(
    results: &[(String, Result<ImageAnalysisResult, AnalysisError>)],
    immich_api_provider: &ApiProvider,
    elapsed: Duration,
) {
    let Some(admin_key) = immich_api_provider.admin_key() else {
        return;
    };
    let admin = immich_api_provider.key_user(admin_key).map(|user| user.id);
    let users = immich_api_provider.key_users();
    let notifications = batch_notifications(
        &counts_per_user(results, immich_api_provider),
        &users,
        admin,
        elapsed,
    );
    if notifications.is_empty() {
        info!("No assets changed; no Immich notifications sent");
        return;
    }
    for notification in &notifications {
        let name = user_name(notification.user_id, &users);
        match immich_api_provider.create_notification(notification).await {
            Ok(()) => info!("Sent Immich notification to {name}"),
            Err(err) => {
                let hint = if matches!(
                    err,
                    AnalysisError::HttpError {
                        status: StatusCode::FORBIDDEN,
                        ..
                    }
                ) {
                    " (give the admin's API key the notification.create permission)"
                } else {
                    ""
                };
                warn!(
                    "Could not send the Immich notification to {name}{hint}: {}",
                    err.user_message()
                );
            }
        }
    }
}

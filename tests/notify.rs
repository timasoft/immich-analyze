//! Tests for the optional Immich notifications (`--immich-notifications`): which messages are
//! built for a finished batch pass, and that they are posted with the admin's key.

use immich_analyze::{
    asset_processing::RunCounts,
    error::AnalysisError,
    host_manager::ImageAnalysisResult,
    immich_api::{ApiProvider, KeyUser},
    notify::{BATCH_TITLE, batch_notifications, counts_per_user, send_batch_notifications},
};
use serde_json::{Value, json};
use std::{collections::BTreeMap, time::Duration};
use uuid::Uuid;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{header, method, path},
};

const ERIC: Uuid = Uuid::from_u128(0x1000);
const MELISSA: Uuid = Uuid::from_u128(0x2000);
const ADMIN_KEY: &str = "key-eric";
const USER_KEY: &str = "key-melissa";
const ASSET_ERIC: Uuid = Uuid::from_u128(0x1001);
const ASSET_MELISSA: Uuid = Uuid::from_u128(0x2001);
const ASSET_MELISSA_B: Uuid = Uuid::from_u128(0x2002);

fn users() -> Vec<KeyUser> {
    vec![
        KeyUser {
            id: ERIC,
            name: Some("Eric".to_owned()),
            is_admin: true,
        },
        KeyUser {
            id: MELISSA,
            name: Some("Melissa".to_owned()),
            is_admin: false,
        },
    ]
}

const fn counts(successful: u32, failed: u32, skipped: u32) -> RunCounts {
    RunCounts {
        successful,
        failed,
        skipped,
        blocked: 0,
    }
}

const PASS: Duration = Duration::from_mins(245);

#[test]
fn each_user_gets_their_own_count_and_the_admin_gets_the_totals() {
    let per_user = BTreeMap::from([(ERIC, counts(812, 0, 4000)), (MELISSA, counts(391, 3, 900))]);

    let sent = batch_notifications(&per_user, &users(), Some(ERIC), PASS);

    assert_eq!(sent.len(), 2);
    let melissa = sent.iter().find(|n| n.user_id == MELISSA).expect("Melissa");
    assert_eq!(melissa.title, BATCH_TITLE);
    assert_eq!(
        melissa.description,
        "391 of your photos and videos got an AI description (3 failed). The pass took 4h 05m."
    );
    assert_eq!(melissa.level, "warning", "her own count includes failures");
    assert_eq!(melissa.kind, "Custom");

    let eric = sent.iter().find(|n| n.user_id == ERIC).expect("Eric");
    assert_eq!(
        eric.description,
        "812 of your photos and videos got an AI description. All users: 1203 described, 3 failed (Eric: 812, Melissa: 391). The pass took 4h 05m."
    );
    assert_eq!(
        eric.level, "warning",
        "the admin's level follows the totals"
    );
}

#[test]
fn nothing_is_sent_when_no_asset_changed() {
    let per_user = BTreeMap::from([(ERIC, counts(0, 2, 4000)), (MELISSA, counts(0, 0, 900))]);
    assert!(batch_notifications(&per_user, &users(), Some(ERIC), PASS).is_empty());
}

#[test]
fn users_without_changes_are_left_out_but_the_admin_still_hears_about_others() {
    let per_user = BTreeMap::from([(ERIC, counts(0, 0, 4000)), (MELISSA, counts(5, 0, 900))]);

    let sent = batch_notifications(&per_user, &users(), Some(ERIC), PASS);

    assert_eq!(sent.len(), 2);
    let eric = sent.iter().find(|n| n.user_id == ERIC).expect("Eric");
    assert_eq!(
        eric.description,
        "None of your photos and videos changed. All users: 5 described, 0 failed (Melissa: 5). The pass took 4h 05m."
    );
    assert_eq!(eric.level, "success");
}

#[test]
fn a_single_user_gets_no_redundant_totals() {
    let per_user = BTreeMap::from([(ERIC, counts(42, 0, 10))]);

    let sent = batch_notifications(&per_user, &users(), Some(ERIC), Duration::from_secs(90));

    assert_eq!(sent.len(), 1);
    let eric = sent.first().expect("one");
    assert_eq!(
        eric.description,
        "42 of your photos and videos got an AI description. The pass took 1m 30s."
    );
    assert_eq!(eric.level, "success");
}

#[test]
fn unknown_users_are_named_by_their_id() {
    let stranger = Uuid::parse_str("abcdef12-0000-4000-8000-000000000000").expect("uuid");
    let per_user = BTreeMap::from([(ERIC, counts(1, 0, 0)), (stranger, counts(2, 0, 0))]);

    let sent = batch_notifications(&per_user, &users(), Some(ERIC), PASS);

    let eric = sent.iter().find(|n| n.user_id == ERIC).expect("Eric");
    assert!(
        eric.description.contains("(Eric: 1, user abcdef12: 2)"),
        "{}",
        eric.description
    );
}

async fn mount_users(server: &MockServer) {
    for (key, id, name, admin) in [
        (ADMIN_KEY, ERIC, "Eric", true),
        (USER_KEY, MELISSA, "Melissa", false),
    ] {
        Mock::given(method("GET"))
            .and(path("/api/users/me"))
            .and(header("x-api-key", key))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": id, "name": name, "isAdmin": admin
            })))
            .mount(server)
            .await;
    }
}

async fn mount_listing(server: &MockServer, key: &str, assets: &[(Uuid, Uuid)]) {
    let items: Vec<Value> = assets
        .iter()
        .map(|(id, owner)| json!({ "id": id, "ownerId": owner, "thumbhash": "aGFzaA==" }))
        .collect();
    Mock::given(method("POST"))
        .and(path("/api/search/metadata"))
        .and(header("x-api-key", key))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({ "assets": { "items": items, "nextPage": null } })),
        )
        .mount(server)
        .await;
}

fn described(asset_id: Uuid) -> (String, Result<ImageAnalysisResult, AnalysisError>) {
    (
        asset_id.to_string(),
        Ok(ImageAnalysisResult {
            asset_id,
            description: "a cat".to_owned(),
        }),
    )
}

/// Both notifications go out through the admin's key, addressed to each user by ID.
#[tokio::test]
async fn notifications_are_posted_with_the_admin_key() {
    let server = MockServer::start().await;
    mount_users(&server).await;
    mount_listing(&server, ADMIN_KEY, &[(ASSET_ERIC, ERIC)]).await;
    mount_listing(
        &server,
        USER_KEY,
        &[(ASSET_MELISSA, MELISSA), (ASSET_MELISSA_B, MELISSA)],
    )
    .await;
    Mock::given(method("POST"))
        .and(path("/api/admin/notifications"))
        .and(header("x-api-key", ADMIN_KEY))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({})))
        .expect(2)
        .mount(&server)
        .await;

    let provider = ApiProvider::new(&server.uri(), &[ADMIN_KEY.to_owned(), USER_KEY.to_owned()])
        .expect("valid provider");
    provider.resolve_key_names().await;
    provider.get_assets().await.expect("listing succeeds");
    assert_eq!(provider.admin_key(), Some(0));

    let results = vec![
        described(ASSET_ERIC),
        described(ASSET_MELISSA),
        (
            ASSET_MELISSA_B.to_string(),
            Err(AnalysisError::AlreadyProcessed {
                asset_id: ASSET_MELISSA_B,
            }),
        ),
    ];
    assert_eq!(
        counts_per_user(&results, &provider),
        BTreeMap::from([(ERIC, counts(1, 0, 0)), (MELISSA, counts(1, 0, 1))])
    );

    send_batch_notifications(&results, &provider, PASS).await;

    let posted: Vec<Value> = server
        .received_requests()
        .await
        .expect("request recording enabled")
        .into_iter()
        .filter(|request| request.url.path() == "/api/admin/notifications")
        .map(|request| serde_json::from_slice(&request.body).expect("JSON body"))
        .collect();
    let melissa = posted
        .iter()
        .find(|body| body.get("userId") == Some(&json!(MELISSA)))
        .expect("Melissa notified");
    assert_eq!(melissa.get("title"), Some(&json!(BATCH_TITLE)));
    assert_eq!(melissa.get("type"), Some(&json!("Custom")));
    assert_eq!(melissa.get("level"), Some(&json!("success")));
    assert!(
        posted
            .iter()
            .any(|body| body.get("userId") == Some(&json!(ERIC))),
        "Eric notified"
    );
}

/// Without an admin key nothing is posted, and a refused post does not stop the run.
#[tokio::test]
async fn no_admin_key_means_no_posts() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/users/me"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": MELISSA, "name": "Melissa", "isAdmin": false
        })))
        .mount(&server)
        .await;
    mount_listing(&server, USER_KEY, &[(ASSET_MELISSA, MELISSA)]).await;
    Mock::given(method("POST"))
        .and(path("/api/admin/notifications"))
        .respond_with(ResponseTemplate::new(403))
        .expect(0)
        .mount(&server)
        .await;

    let provider = ApiProvider::new(&server.uri(), &[USER_KEY.to_owned()]).expect("valid provider");
    provider.resolve_key_names().await;
    provider.get_assets().await.expect("listing succeeds");
    assert_eq!(provider.admin_key(), None);

    send_batch_notifications(&[described(ASSET_MELISSA)], &provider, PASS).await;
}

/// A 403 (key without `notification.create`) is reported as an HTTP error, not a panic.
#[tokio::test]
async fn a_refused_notification_is_an_http_error() {
    let server = MockServer::start().await;
    mount_users(&server).await;
    Mock::given(method("POST"))
        .and(path("/api/admin/notifications"))
        .respond_with(ResponseTemplate::new(403).set_body_string("missing permission"))
        .mount(&server)
        .await;
    let provider =
        ApiProvider::new(&server.uri(), &[ADMIN_KEY.to_owned()]).expect("valid provider");
    provider.resolve_key_names().await;

    let notification = batch_notifications(
        &BTreeMap::from([(ERIC, counts(1, 0, 0))]),
        &users(),
        Some(ERIC),
        PASS,
    );
    let err = provider
        .create_notification(notification.first().expect("one"))
        .await
        .expect_err("refused");
    assert!(
        matches!(err, AnalysisError::HttpError { status, .. } if status.as_u16() == 403),
        "{err:?}"
    );
}

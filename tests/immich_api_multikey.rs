//! HTTP round-trip tests for multi-key (multi-user) behavior of
//! [`immich_analyze::immich_api::ApiProvider`], against a mock Immich server.
//!
//! Immich answers a key that cannot see an asset with
//! `400 {"message":"Not found or no asset.read access"}`; these tests model two users, each with
//! their own key, and check that assets of the second user are found, routed to the right key
//! first, and that one failing key does not hide the other key's assets.

use immich_analyze::{
    args::OverwritePolicy,
    asset_processing::{RunCounts, counts_per_owner},
    error::AnalysisError,
    host_manager::ImageAnalysisResult,
    immich_api::ApiProvider,
    utils::{OverwriteDecision, check_overwrite_policy},
};
use serde_json::{Value, json};
use uuid::Uuid;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{header, method, path},
};

const KEY_ONE: &str = "key-one";
const KEY_TWO: &str = "key-two";
const USER_ONE: Uuid = Uuid::from_u128(0x1000);
const USER_TWO: Uuid = Uuid::from_u128(0x2000);
const ASSET_ONE: Uuid = Uuid::from_u128(0x1001);
const ASSET_TWO: Uuid = Uuid::from_u128(0x2001);
const ASSET_TWO_B: Uuid = Uuid::from_u128(0x2002);

fn provider(server: &MockServer) -> ApiProvider {
    ApiProvider::new(&server.uri(), &[KEY_ONE.to_owned(), KEY_TWO.to_owned()])
        .expect("valid provider configuration")
}

fn search_page(assets: &[(Uuid, Uuid)]) -> Value {
    let items: Vec<Value> = assets
        .iter()
        .map(|(id, owner)| json!({ "id": id, "ownerId": owner, "thumbhash": "aGFzaA==" }))
        .collect();
    json!({ "assets": { "items": items, "nextPage": null } })
}

fn not_found_for(permission: &str) -> ResponseTemplate {
    ResponseTemplate::new(400).set_body_json(json!({
        "message": format!("Not found or no {permission} access"),
        "error": "Bad Request",
        "statusCode": 400
    }))
}

fn asset_body(id: Uuid, owner: Uuid, description: Option<&str>) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({
        "id": id,
        "ownerId": owner,
        "exifInfo": { "description": description }
    }))
}

async fn mount_search(server: &MockServer, key: &str, response: ResponseTemplate) {
    Mock::given(method("POST"))
        .and(path("/api/search/metadata"))
        .and(header("x-api-key", key))
        .respond_with(response)
        .mount(server)
        .await;
}

async fn mount_asset(
    server: &MockServer,
    http_method: &str,
    asset: Uuid,
    key: &str,
    response: ResponseTemplate,
    expected_calls: Option<u64>,
) {
    let base = Mock::given(method(http_method))
        .and(path(format!("/api/assets/{asset}")))
        .and(header("x-api-key", key))
        .respond_with(response);
    let mock = match expected_calls {
        Some(calls) => base.expect(calls),
        None => base,
    };
    mock.mount(server).await;
}

/// Regression: the first key's "not found" used to end the existence check, so every asset of
/// user #2 was reported as missing and silently skipped.
#[tokio::test]
async fn asset_of_second_key_is_not_reported_missing() {
    let server = MockServer::start().await;
    mount_asset(
        &server,
        "GET",
        ASSET_TWO,
        KEY_ONE,
        not_found_for("asset.read"),
        None,
    )
    .await;
    mount_asset(
        &server,
        "GET",
        ASSET_TWO,
        KEY_TWO,
        asset_body(ASSET_TWO, USER_TWO, None),
        None,
    )
    .await;
    let api = provider(&server);

    assert!(api.asset_exists(&ASSET_TWO).await.expect("lookup works"));
    let decision = check_overwrite_policy(&api, &ASSET_TWO, OverwritePolicy::None)
        .await
        .expect("asset is visible to key #2");
    assert_eq!(decision, OverwriteDecision::AnalyzeFresh);
}

#[tokio::test]
async fn asset_is_missing_only_when_every_key_says_so() {
    let server = MockServer::start().await;
    mount_asset(
        &server,
        "GET",
        ASSET_TWO,
        KEY_ONE,
        not_found_for("asset.read"),
        None,
    )
    .await;
    mount_asset(
        &server,
        "GET",
        ASSET_TWO,
        KEY_TWO,
        ResponseTemplate::new(404),
        None,
    )
    .await;
    let api = provider(&server);

    assert!(!api.asset_exists(&ASSET_TWO).await.expect("lookup works"));
    assert!(matches!(
        check_overwrite_policy(&api, &ASSET_TWO, OverwritePolicy::None).await,
        Err(AnalysisError::AssetNotFound { .. })
    ));
}

#[tokio::test]
async fn transient_error_is_not_masked_by_another_keys_not_found() {
    let server = MockServer::start().await;
    mount_asset(
        &server,
        "GET",
        ASSET_ONE,
        KEY_ONE,
        ResponseTemplate::new(502),
        None,
    )
    .await;
    mount_asset(
        &server,
        "GET",
        ASSET_ONE,
        KEY_TWO,
        not_found_for("asset.read"),
        None,
    )
    .await;
    let api = provider(&server);

    let err = api
        .get_asset_metadata(&ASSET_ONE)
        .await
        .expect_err("no key succeeded");
    assert!(
        err.is_retryable(),
        "the 502 must win over the 400, got: {err:?}"
    );
}

#[tokio::test]
async fn listed_assets_are_read_with_their_own_key_first() {
    let server = MockServer::start().await;
    mount_search(
        &server,
        KEY_ONE,
        ResponseTemplate::new(200).set_body_json(search_page(&[(ASSET_ONE, USER_ONE)])),
    )
    .await;
    mount_search(
        &server,
        KEY_TWO,
        ResponseTemplate::new(200).set_body_json(search_page(&[(ASSET_TWO, USER_TWO)])),
    )
    .await;
    // Key #1 must not be asked about user #2's asset at all.
    mount_asset(
        &server,
        "GET",
        ASSET_TWO,
        KEY_ONE,
        not_found_for("asset.read"),
        Some(0),
    )
    .await;
    mount_asset(
        &server,
        "GET",
        ASSET_TWO,
        KEY_TWO,
        asset_body(ASSET_TWO, USER_TWO, Some("hi")),
        Some(1),
    )
    .await;
    let api = provider(&server);

    let assets = api.get_assets().await.expect("listing works");
    assert_eq!(assets.len(), 2);
    assert_eq!(
        api.get_description(&ASSET_TWO).await.expect("readable"),
        Some("hi".to_owned())
    );
}

#[tokio::test]
async fn one_failing_key_does_not_hide_the_other_keys_assets() {
    let server = MockServer::start().await;
    mount_search(&server, KEY_ONE, ResponseTemplate::new(401)).await;
    mount_search(
        &server,
        KEY_TWO,
        ResponseTemplate::new(200).set_body_json(search_page(&[(ASSET_TWO, USER_TWO)])),
    )
    .await;
    let api = provider(&server);

    let listing = api.list_assets(None).await.expect("one key still works");
    assert_eq!(listing.failed_keys, 1);
    let ids: Vec<Uuid> = listing.assets.iter().map(|asset| asset.id).collect();
    assert_eq!(ids, vec![ASSET_TWO]);
}

#[tokio::test]
async fn listing_fails_only_when_every_key_fails() {
    let server = MockServer::start().await;
    mount_search(&server, KEY_ONE, ResponseTemplate::new(401)).await;
    mount_search(&server, KEY_TWO, ResponseTemplate::new(503)).await;
    let api = provider(&server);

    assert!(matches!(
        api.get_assets().await,
        Err(AnalysisError::HttpError { .. })
    ));
}

#[tokio::test]
async fn assets_visible_to_several_keys_are_listed_once() {
    let server = MockServer::start().await;
    // Key #1's user has key #2's user as a partner: both assets show up in key #1's search.
    mount_search(
        &server,
        KEY_ONE,
        ResponseTemplate::new(200)
            .set_body_json(search_page(&[(ASSET_ONE, USER_ONE), (ASSET_TWO, USER_TWO)])),
    )
    .await;
    mount_search(
        &server,
        KEY_TWO,
        ResponseTemplate::new(200).set_body_json(search_page(&[(ASSET_TWO, USER_TWO)])),
    )
    .await;
    let api = provider(&server);

    let ids: Vec<Uuid> = api
        .get_assets()
        .await
        .expect("listing works")
        .iter()
        .map(|asset| asset.id)
        .collect();
    assert_eq!(ids, vec![ASSET_ONE, ASSET_TWO]);
}

#[tokio::test]
async fn single_owner_listing_routes_writes_past_a_partner_key() {
    let server = MockServer::start().await;
    // Key #1 sees user #2's asset through partner sharing (read-only); key #2 lists only its own.
    mount_search(
        &server,
        KEY_ONE,
        ResponseTemplate::new(200)
            .set_body_json(search_page(&[(ASSET_ONE, USER_ONE), (ASSET_TWO, USER_TWO)])),
    )
    .await;
    mount_search(
        &server,
        KEY_TWO,
        ResponseTemplate::new(200).set_body_json(search_page(&[(ASSET_TWO, USER_TWO)])),
    )
    .await;
    mount_asset(
        &server,
        "PUT",
        ASSET_TWO,
        KEY_ONE,
        not_found_for("asset.update"),
        Some(0),
    )
    .await;
    mount_asset(
        &server,
        "PUT",
        ASSET_TWO,
        KEY_TWO,
        ResponseTemplate::new(200),
        Some(1),
    )
    .await;
    let api = provider(&server);

    api.get_assets().await.expect("listing works");
    api.update_description(&ASSET_TWO, "[AI]\nx\n[/AI]")
        .await
        .expect("key #2 owns the asset");
}

#[tokio::test]
async fn a_successful_write_teaches_the_owner_key_for_that_users_other_assets() {
    let server = MockServer::start().await;
    // Mutual partners: both keys list both users' assets, so listings alone can't tell owners.
    let both = search_page(&[
        (ASSET_ONE, USER_ONE),
        (ASSET_TWO, USER_TWO),
        (ASSET_TWO_B, USER_TWO),
    ]);
    mount_search(
        &server,
        KEY_ONE,
        ResponseTemplate::new(200).set_body_json(both.clone()),
    )
    .await;
    mount_search(
        &server,
        KEY_TWO,
        ResponseTemplate::new(200).set_body_json(both),
    )
    .await;
    // First write of a user #2 asset probes key #1 once; the second one goes straight to key #2.
    mount_asset(
        &server,
        "PUT",
        ASSET_TWO,
        KEY_ONE,
        not_found_for("asset.update"),
        Some(1),
    )
    .await;
    mount_asset(
        &server,
        "PUT",
        ASSET_TWO,
        KEY_TWO,
        ResponseTemplate::new(200),
        Some(1),
    )
    .await;
    mount_asset(
        &server,
        "PUT",
        ASSET_TWO_B,
        KEY_ONE,
        not_found_for("asset.update"),
        Some(0),
    )
    .await;
    mount_asset(
        &server,
        "PUT",
        ASSET_TWO_B,
        KEY_TWO,
        ResponseTemplate::new(200),
        Some(1),
    )
    .await;
    let api = provider(&server);

    api.get_assets().await.expect("listing works");
    api.update_description(&ASSET_TWO, "a")
        .await
        .expect("falls through to key #2");
    api.update_description(&ASSET_TWO_B, "b")
        .await
        .expect("routed to key #2");
}

#[tokio::test]
async fn write_that_no_key_may_perform_reports_the_http_error() {
    let server = MockServer::start().await;
    mount_asset(
        &server,
        "PUT",
        ASSET_TWO,
        KEY_ONE,
        not_found_for("asset.update"),
        None,
    )
    .await;
    mount_asset(
        &server,
        "PUT",
        ASSET_TWO,
        KEY_TWO,
        not_found_for("asset.update"),
        None,
    )
    .await;
    let api = provider(&server);

    // A failed write is a real failure (counted, logged), not a silent "asset not found" skip.
    assert!(matches!(
        api.update_description(&ASSET_TWO, "x").await,
        Err(AnalysisError::HttpError { .. })
    ));
}

/// Each key is labelled with its Immich user's name; a key without `user.read` keeps its number.
#[tokio::test]
async fn key_labels_show_the_user_name_when_the_key_may_read_it() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/users/me"))
        .and(header("x-api-key", KEY_ONE))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "name": "Eric" })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/users/me"))
        .and(header("x-api-key", KEY_TWO))
        .respond_with(
            ResponseTemplate::new(403)
                .set_body_json(json!({ "message": "Missing required permission: user.read" })),
        )
        .mount(&server)
        .await;

    let provider = provider(&server);
    assert_eq!(provider.key_label(0), "1", "unnamed before resolving");

    provider.resolve_key_names().await;
    assert_eq!(provider.key_label(0), "1 (Eric)");
    assert_eq!(provider.key_label(1), "2", "falls back to the plain number");
    assert_eq!(
        provider.key_label(7),
        "8",
        "out-of-range keys still get a number"
    );
}

/// Mounts `/api/users/me` so key #1 is "Eric" and key #2 lacks `user.read` (stays unnamed).
async fn mount_user_names(server: &MockServer) {
    Mock::given(method("GET"))
        .and(path("/api/users/me"))
        .and(header("x-api-key", KEY_ONE))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "name": "Eric" })))
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/users/me"))
        .and(header("x-api-key", KEY_TWO))
        .respond_with(ResponseTemplate::new(403))
        .mount(server)
        .await;
}

/// Log lines name the owning user before the asset ID, so a multi-user run shows whose photo
/// each line is about; an unnamed key falls back to its number, an unlisted asset to its ID.
#[tokio::test]
async fn asset_labels_name_the_owning_key() {
    let server = MockServer::start().await;
    mount_user_names(&server).await;
    mount_search(
        &server,
        KEY_ONE,
        ResponseTemplate::new(200).set_body_json(search_page(&[(ASSET_ONE, USER_ONE)])),
    )
    .await;
    mount_search(
        &server,
        KEY_TWO,
        ResponseTemplate::new(200).set_body_json(search_page(&[(ASSET_TWO, USER_TWO)])),
    )
    .await;
    let provider = provider(&server);
    provider.resolve_key_names().await;
    provider.get_assets().await.expect("listing succeeds");

    assert_eq!(
        provider.asset_label(&ASSET_ONE),
        format!("[Eric] {ASSET_ONE}")
    );
    assert_eq!(
        provider.asset_label(&ASSET_TWO),
        format!("[key #2] {ASSET_TWO}")
    );
    assert_eq!(
        provider.asset_label(&ASSET_TWO_B),
        ASSET_TWO_B.to_string(),
        "an asset no listing reported keeps its bare ID"
    );
}

/// With one key there is nobody to tell apart, so labels stay the bare ID.
#[tokio::test]
async fn single_key_labels_are_the_bare_id() {
    let server = MockServer::start().await;
    mount_search(
        &server,
        KEY_ONE,
        ResponseTemplate::new(200).set_body_json(search_page(&[(ASSET_ONE, USER_ONE)])),
    )
    .await;
    let provider = ApiProvider::new(&server.uri(), &[KEY_ONE.to_owned()]).expect("valid provider");
    provider.get_assets().await.expect("listing succeeds");

    assert_eq!(provider.asset_label(&ASSET_ONE), ASSET_ONE.to_string());
    assert_eq!(provider.asset_owner_label(&ASSET_ONE), None);
}

/// The end-of-run summary counts each key's outcomes separately.
#[tokio::test]
async fn batch_results_are_counted_per_key() {
    let server = MockServer::start().await;
    mount_user_names(&server).await;
    mount_search(
        &server,
        KEY_ONE,
        ResponseTemplate::new(200).set_body_json(search_page(&[(ASSET_ONE, USER_ONE)])),
    )
    .await;
    mount_search(
        &server,
        KEY_TWO,
        ResponseTemplate::new(200).set_body_json(search_page(&[
            (ASSET_TWO, USER_TWO),
            (ASSET_TWO_B, USER_TWO),
        ])),
    )
    .await;
    let provider = provider(&server);
    provider.resolve_key_names().await;
    provider.get_assets().await.expect("listing succeeds");

    let results = vec![
        (
            ASSET_ONE.to_string(),
            Err(AnalysisError::AlreadyProcessed {
                asset_id: ASSET_ONE,
            }),
        ),
        (
            ASSET_TWO.to_string(),
            Ok(ImageAnalysisResult {
                description: "a cat".to_owned(),
                asset_id: ASSET_TWO,
            }),
        ),
        (
            ASSET_TWO_B.to_string(),
            Err(AnalysisError::AiRequestTimeout),
        ),
    ];

    let per_owner = counts_per_owner(&results, &provider);

    assert_eq!(
        per_owner.get("Eric"),
        Some(&RunCounts {
            skipped: 1,
            ..RunCounts::default()
        })
    );
    let second = per_owner.get("key #2").expect("key #2 has results");
    assert_eq!((second.successful, second.failed), (1, 1));
    assert_eq!(second.total(), 2);
}

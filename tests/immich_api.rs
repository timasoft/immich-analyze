//! Tests for [`immich_analyze::immich_api`]: provider configuration, payload deserialization,
//! and the provider methods against a mock Immich server.

use axum::{
    Json, Router,
    extract::RawQuery,
    http::{HeaderMap, StatusCode},
    response::IntoResponse as _,
    routing::{get, post, put},
};
use immich_analyze::{
    args::ThumbnailSize,
    error::{AnalysisError, Subject},
    immich_api::{ApiProvider, AssetMetadata, AssetResponse},
};
use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::sync::Mutex;
use uuid::Uuid;

const ASSET_ID: &str = "5a3f2b1c-0000-4000-8000-000000000001";
const THUMBNAIL_BYTES: &[u8] = b"\xff\xd8\xff\xe0fake-jpeg-bytes";

/// Serves `routes` on an ephemeral port, returning the base URL and the server task handle.
async fn spawn_mock_immich(routes: Router) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("listener");
    let base = format!("http://{}", listener.local_addr().expect("address"));
    let server = tokio::spawn(async move {
        axum::serve(listener, routes).await.expect("mock server");
    });
    (base, server)
}

fn provider_with_keys(base: &str, keys: &[&str]) -> ApiProvider {
    ApiProvider::new(
        base,
        &keys.iter().map(|key| (*key).to_owned()).collect::<Vec<_>>(),
    )
    .expect("provider")
}

fn parse_uuid(value: &str) -> Uuid {
    Uuid::parse_str(value).expect("uuid")
}

/// Serves four assets: one with a description, one without EXIF info, one with an empty
/// description, and one with an explicit null description.
fn description_mock(described: Uuid, no_exif: Uuid, empty: Uuid, null_desc: Uuid) -> Router {
    Router::new()
        .route(
            &format!("/api/assets/{described}"),
            get(move || async move {
                Json(serde_json::json!({
                    "id": described.to_string(),
                    "exifInfo": {"description": "Sunset"}
                }))
            }),
        )
        .route(
            &format!("/api/assets/{no_exif}"),
            get(move || async move { Json(serde_json::json!({"id": no_exif.to_string()})) }),
        )
        .route(
            &format!("/api/assets/{empty}"),
            get(move || async move {
                Json(serde_json::json!({
                    "id": empty.to_string(),
                    "exifInfo": {"description": ""}
                }))
            }),
        )
        .route(
            &format!("/api/assets/{null_desc}"),
            get(move || async move {
                Json(serde_json::json!({
                    "id": null_desc.to_string(),
                    "exifInfo": {"description": null}
                }))
            }),
        )
}

const FULL_METADATA: &str = r#"{
    "originalFileName": "IMG_0001.HEIC",
    "type": "IMAGE",
    "fileCreatedAt": "2024-05-01T10:00:00.000Z",
    "localDateTime": "2024-05-01T13:00:00.000Z",
    "width": 4032,
    "height": 3024,
    "originalMimeType": "image/heic",
    "people": [
        { "name": "Ann", "birthDate": "1990-01-15" },
        { "name": "Guest" }
    ],
    "tags": [{ "value": "family" }, { "value": "beach" }],
    "exifInfo": {
        "description": "Sunset on the Tagus",
        "city": "Lisbon",
        "state": "Lisboa",
        "country": "Portugal",
        "make": "Apple",
        "model": "iPhone 15 Pro",
        "dateTimeOriginal": "2024-04-30T18:22:00.000Z",
        "lensModel": "iPhone 15 Pro back camera",
        "exposureTime": "1/250",
        "fNumber": 2.8,
        "focalLength": 35.4,
        "iso": 400,
        "rating": 4,
        "timeZone": "Europe/Lisbon"
    }
}"#;

#[test]
fn provider_needs_a_parseable_url_and_at_least_one_key() {
    assert!(matches!(
        ApiProvider::new("not a url", &["key".to_owned()]),
        Err(AnalysisError::InvalidConfig { .. })
    ));
    assert!(matches!(
        ApiProvider::new("https://immich.example.com", &[]),
        Err(AnalysisError::InvalidConfig { .. })
    ));
    assert!(ApiProvider::new("https://immich.example.com", &["key".to_owned()]).is_ok());
    assert!(
        ApiProvider::new(
            "https://immich.example.com/",
            &["key-one".to_owned(), "key-two".to_owned()]
        )
        .is_ok()
    );
}

#[test]
fn api_keys_that_cannot_be_http_headers_are_rejected() {
    let with_newline = ApiProvider::new("https://immich.example.com", &["bad\nkey".to_owned()]);
    let with_space = ApiProvider::new("https://immich.example.com", &["bad key".to_owned()]);

    assert!(matches!(with_newline, Err(AnalysisError::InvalidApiKey)));
    assert!(with_space.is_ok(), "spaces are valid header values");
}

#[test]
fn the_debug_representation_never_leaks_api_keys() {
    let provider = ApiProvider::new(
        "https://immich.example.com",
        &["super-secret-key".to_owned()],
    )
    .expect("valid configuration");

    let rendered = format!("{provider:?}");

    assert!(!rendered.contains("super-secret-key"));
    assert!(rendered.contains("immich.example.com"));
    assert!(rendered.contains("1 clients"));
}

#[test]
fn asset_metadata_is_read_from_a_full_immich_payload() {
    let metadata: AssetMetadata =
        serde_json::from_str(FULL_METADATA).expect("camelCase payload deserializes");

    assert_eq!(
        metadata.original_file_name.as_deref(),
        Some("IMG_0001.HEIC")
    );
    assert_eq!(metadata.r#type.as_deref(), Some("IMAGE"));
    assert_eq!(
        metadata.file_created_at.as_deref(),
        Some("2024-05-01T10:00:00.000Z")
    );
    assert_eq!(
        metadata.local_date_time.as_deref(),
        Some("2024-05-01T13:00:00.000Z")
    );
    assert_eq!(metadata.width, Some(4032_i32));
    assert_eq!(metadata.height, Some(3024_i32));
    assert_eq!(metadata.original_mime_type.as_deref(), Some("image/heic"));

    let people: Vec<(&str, Option<&str>)> = metadata
        .people
        .iter()
        .map(|person| (person.name.as_str(), person.birth_date.as_deref()))
        .collect();
    assert_eq!(people, [("Ann", Some("1990-01-15")), ("Guest", None)]);

    let tags: Vec<&str> = metadata.tags.iter().map(|tag| tag.value.as_str()).collect();
    assert_eq!(tags, ["family", "beach"]);

    let exif = metadata.exif_info.expect("exif info is present");
    assert_eq!(exif.description.as_deref(), Some("Sunset on the Tagus"));
    assert_eq!(exif.city.as_deref(), Some("Lisbon"));
    assert_eq!(exif.state.as_deref(), Some("Lisboa"));
    assert_eq!(exif.country.as_deref(), Some("Portugal"));
    assert_eq!(exif.make.as_deref(), Some("Apple"));
    assert_eq!(exif.model.as_deref(), Some("iPhone 15 Pro"));
    assert_eq!(
        exif.date_time_original.as_deref(),
        Some("2024-04-30T18:22:00.000Z")
    );
    assert_eq!(
        exif.lens_model.as_deref(),
        Some("iPhone 15 Pro back camera")
    );
    assert_eq!(exif.exposure_time.as_deref(), Some("1/250"));
    assert_eq!(exif.f_number, Some(2.8_f64));
    assert_eq!(exif.focal_length, Some(35.4_f64));
    assert_eq!(exif.iso, Some(400));
    assert_eq!(exif.rating, Some(4));
    assert_eq!(exif.time_zone.as_deref(), Some("Europe/Lisbon"));
}

#[test]
fn missing_metadata_fields_fall_back_to_empty_values() {
    let metadata: AssetMetadata =
        serde_json::from_str(r#"{"originalFileName": "photo.jpg"}"#).expect("partial payload");

    assert_eq!(metadata.original_file_name.as_deref(), Some("photo.jpg"));
    assert!(metadata.r#type.is_none());
    assert!(metadata.file_created_at.is_none());
    assert!(metadata.local_date_time.is_none());
    assert!(metadata.width.is_none());
    assert!(metadata.height.is_none());
    assert!(metadata.original_mime_type.is_none());
    assert!(metadata.exif_info.is_none());
    assert!(metadata.people.is_empty());
    assert!(metadata.tags.is_empty());
}

#[test]
fn asset_response_parses_the_id_and_the_exif_description() {
    let asset: AssetResponse = serde_json::from_str(
        r#"{"id": "5a3f2b1c-0000-4000-8000-000000000001", "exifInfo": {"description": "Sunset"}}"#,
    )
    .expect("asset payload deserializes");

    assert_eq!(asset.id, "5a3f2b1c-0000-4000-8000-000000000001");
    assert_eq!(
        asset.exif_info.and_then(|exif| exif.description).as_deref(),
        Some("Sunset")
    );
}

#[test]
fn assets_without_exif_data_parse_without_exif_info() {
    let asset: AssetResponse =
        serde_json::from_str(r#"{"id": "5a3f2b1c-0000-4000-8000-000000000001"}"#)
            .expect("asset payload without exif deserializes");

    assert!(asset.exif_info.is_none());
}

#[test]
fn asset_payloads_without_an_id_are_rejected() {
    assert!(serde_json::from_str::<AssetResponse>(r#"{"exifInfo": null}"#).is_err());
}

#[tokio::test]
async fn asset_owned_by_the_second_key_user_is_found() {
    let mock = Router::new().route(
        &format!("/api/assets/{ASSET_ID}"),
        get(|headers: HeaderMap| async move {
            match headers
                .get("x-api-key")
                .and_then(|value| value.to_str().ok())
            {
                Some("key-one") => StatusCode::NOT_FOUND,
                Some("key-two") => StatusCode::OK,
                _ => StatusCode::UNAUTHORIZED,
            }
        }),
    );
    let (base, server) = spawn_mock_immich(mock).await;
    let provider = provider_with_keys(&base, &["key-one", "key-two"]);

    assert!(
        provider
            .asset_exists(&Uuid::parse_str(ASSET_ID).expect("uuid"))
            .await
            .expect("existence check"),
        "the second key sees the asset, so it exists"
    );

    server.abort();
}

#[tokio::test]
async fn asset_missing_for_every_key_is_reported_as_missing() {
    let mock = Router::new().route(
        &format!("/api/assets/{ASSET_ID}"),
        get(|| async { StatusCode::NOT_FOUND }),
    );
    let (base, server) = spawn_mock_immich(mock).await;
    let provider = provider_with_keys(&base, &["key-one", "key-two"]);

    assert!(
        !provider
            .asset_exists(&Uuid::parse_str(ASSET_ID).expect("uuid"))
            .await
            .expect("existence check"),
        "every key agrees the asset is gone"
    );

    server.abort();
}

#[tokio::test]
async fn asset_missing_when_a_key_returns_400_not_found() {
    let mock = Router::new().route(
        &format!("/api/assets/{ASSET_ID}"),
        get(|| async { (StatusCode::BAD_REQUEST, "Not found") }),
    );
    let (base, server) = spawn_mock_immich(mock).await;
    let provider = provider_with_keys(&base, &["key-one"]);

    assert!(
        !provider
            .asset_exists(&Uuid::parse_str(ASSET_ID).expect("uuid"))
            .await
            .expect("existence check"),
        "a 400 with a 'Not found' body means the asset is gone"
    );

    server.abort();
}

#[tokio::test]
async fn ambiguous_failures_assume_the_asset_exists() {
    let mock = Router::new().route(
        &format!("/api/assets/{ASSET_ID}"),
        get(|headers: HeaderMap| async move {
            match headers
                .get("x-api-key")
                .and_then(|value| value.to_str().ok())
            {
                Some("key-one") => StatusCode::NOT_FOUND,
                _ => StatusCode::INTERNAL_SERVER_ERROR,
            }
        }),
    );
    let (base, server) = spawn_mock_immich(mock).await;
    let provider = provider_with_keys(&base, &["key-one", "key-two"]);

    assert!(
        provider
            .asset_exists(&Uuid::parse_str(ASSET_ID).expect("uuid"))
            .await
            .expect("existence check"),
        "an ambiguous answer must not skip a valid asset"
    );

    server.abort();
}

#[tokio::test]
async fn wait_until_ready_succeeds_when_the_server_answers_pong() {
    let mock = Router::new().route("/api/server/ping", get(|| async { "pong" }));
    let (base, server) = spawn_mock_immich(mock).await;
    let provider = provider_with_keys(&base, &["key-one"]);

    provider
        .wait_until_ready(5, 1)
        .await
        .expect("the server answers pong immediately");

    server.abort();
}

#[tokio::test]
async fn wait_until_ready_times_out_when_the_server_never_answers_pong() {
    let failing = Router::new().route(
        "/api/server/ping",
        get(|| async { StatusCode::SERVICE_UNAVAILABLE }),
    );
    let chatty = Router::new().route("/api/server/ping", get(|| async { "server is starting" }));
    let (failing_base, failing_server) = spawn_mock_immich(failing).await;
    let (chatty_base, chatty_server) = spawn_mock_immich(chatty).await;

    for base in [&failing_base, &chatty_base] {
        let provider = provider_with_keys(base, &["key-one"]);
        let error = provider
            .wait_until_ready(1, 1)
            .await
            .expect_err("the deadline must stop the wait");
        assert!(
            matches!(error, AnalysisError::HttpClientError { asset_id: None, .. }),
            "{error}"
        );
    }

    failing_server.abort();
    chatty_server.abort();
}

#[tokio::test]
async fn smart_search_idle_reports_true_only_when_no_jobs_are_queued() {
    let poll_count = Arc::new(AtomicUsize::new(0));
    let mock = Router::new().route(
        "/api/jobs",
        get({
            let poll_log = Arc::clone(&poll_count);
            move || {
                let polls = Arc::clone(&poll_log);
                async move {
                    let poll = polls.fetch_add(1, Ordering::Relaxed);
                    let (active, waiting): (u64, u64) = match poll {
                        0 => (0, 0),
                        1 => (0, 1),
                        _ => (1, 0),
                    };
                    Json(serde_json::json!({
                        "smartSearch": {"jobCounts": {"active": active, "waiting": waiting}}
                    }))
                }
            }
        }),
    );
    let (base, server) = spawn_mock_immich(mock).await;
    let provider = provider_with_keys(&base, &["key-one"]);

    assert!(
        provider.smart_search_idle().await.expect("idle queue"),
        "no waiting or active jobs means idle"
    );
    assert!(
        !provider.smart_search_idle().await.expect("waiting jobs"),
        "a waiting job means busy"
    );
    assert!(
        !provider.smart_search_idle().await.expect("active jobs"),
        "an active job means busy"
    );

    server.abort();
}

#[tokio::test]
async fn smart_search_idle_reports_http_and_json_failures() {
    let forbidden = Router::new().route(
        "/api/jobs",
        get(|| async { (StatusCode::FORBIDDEN, "missing job.read permission") }),
    );
    let malformed = Router::new().route("/api/jobs", get(|| async { "{not json" }));
    let (forbidden_base, forbidden_server) = spawn_mock_immich(forbidden).await;
    let (malformed_base, malformed_server) = spawn_mock_immich(malformed).await;

    let provider = provider_with_keys(&forbidden_base, &["key-one"]);
    let error = provider
        .smart_search_idle()
        .await
        .expect_err("403 is reported");
    assert_eq!(
        error,
        AnalysisError::HttpError {
            status: StatusCode::FORBIDDEN,
            subject: Subject::Jobs,
            response: "missing job.read permission".to_owned(),
        }
    );

    let provider = provider_with_keys(&malformed_base, &["key-one"]);
    let error = provider
        .smart_search_idle()
        .await
        .expect_err("a broken payload is reported");
    assert!(
        matches!(
            error,
            AnalysisError::JsonParsing {
                subject: Subject::Jobs,
                ..
            }
        ),
        "{error}"
    );

    forbidden_server.abort();
    malformed_server.abort();
}

#[tokio::test]
async fn smart_search_idle_falls_back_to_the_next_key() {
    let mock = Router::new().route(
        "/api/jobs",
        get(|headers: HeaderMap| async move {
            match headers
                .get("x-api-key")
                .and_then(|value| value.to_str().ok())
            {
                Some("key-one") => StatusCode::UNAUTHORIZED.into_response(),
                _ => Json(serde_json::json!({
                    "smartSearch": {"jobCounts": {"active": 0_u64, "waiting": 0_u64}}
                }))
                .into_response(),
            }
        }),
    );
    let (base, server) = spawn_mock_immich(mock).await;
    let provider = provider_with_keys(&base, &["key-one", "key-two"]);

    assert!(
        provider
            .smart_search_idle()
            .await
            .expect("the second key answers"),
        "the idle answer of the second key must be used"
    );

    server.abort();
}

#[tokio::test]
async fn wait_for_smart_search_idle_polls_until_the_queue_is_idle() {
    let poll_count = Arc::new(AtomicUsize::new(0));
    let mock = Router::new().route(
        "/api/jobs",
        get({
            let poll_log = Arc::clone(&poll_count);
            move || {
                let polls = Arc::clone(&poll_log);
                async move {
                    let poll = polls.fetch_add(1, Ordering::Relaxed);
                    Json(serde_json::json!({
                        "smartSearch": {
                            "jobCounts": {"active": 0_u64, "waiting": u64::from(poll == 0)}
                        }
                    }))
                }
            }
        }),
    );
    let (base, server) = spawn_mock_immich(mock).await;
    let provider = provider_with_keys(&base, &["key-one"]);

    tokio::time::timeout(
        Duration::from_secs(5),
        provider.wait_for_smart_search_idle(0, 0),
    )
    .await
    .expect("the wait must return once the queue goes idle");

    assert_eq!(
        poll_count.load(Ordering::Relaxed),
        2,
        "the wait must keep polling until the queue goes idle"
    );

    server.abort();
}

#[tokio::test]
async fn wait_for_smart_search_idle_keeps_polling_after_a_retryable_failure() {
    let poll_count = Arc::new(AtomicUsize::new(0));
    let mock = Router::new().route(
        "/api/jobs",
        get({
            let poll_log = Arc::clone(&poll_count);
            move || {
                let polls = Arc::clone(&poll_log);
                async move {
                    if polls.fetch_add(1, Ordering::Relaxed) == 0 {
                        (StatusCode::SERVICE_UNAVAILABLE, "starting").into_response()
                    } else {
                        Json(serde_json::json!({
                            "smartSearch": {"jobCounts": {"active": 0_u64, "waiting": 0_u64}}
                        }))
                        .into_response()
                    }
                }
            }
        }),
    );
    let (base, server) = spawn_mock_immich(mock).await;
    let provider = provider_with_keys(&base, &["key-one"]);

    tokio::time::timeout(
        Duration::from_secs(5),
        provider.wait_for_smart_search_idle(0, 0),
    )
    .await
    .expect("the wait must return once the retryable failure clears");

    assert_eq!(
        poll_count.load(Ordering::Relaxed),
        2,
        "a retryable status must not disable the wait"
    );

    server.abort();
}

#[tokio::test]
async fn wait_for_smart_search_idle_disables_itself_after_a_permanent_failure() {
    let poll_count = Arc::new(AtomicUsize::new(0));
    let mock = Router::new().route(
        "/api/jobs",
        get({
            let poll_log = Arc::clone(&poll_count);
            move || {
                let polls = Arc::clone(&poll_log);
                async move {
                    polls.fetch_add(1, Ordering::Relaxed);
                    (StatusCode::FORBIDDEN, "missing job.read permission")
                }
            }
        }),
    );
    let (base, server) = spawn_mock_immich(mock).await;
    let provider = provider_with_keys(&base, &["key-one"]);

    tokio::time::timeout(
        Duration::from_secs(5),
        provider.wait_for_smart_search_idle(0, 0),
    )
    .await
    .expect("a permanent failure must end the wait");
    tokio::time::timeout(
        Duration::from_secs(5),
        provider.wait_for_smart_search_idle(0, 0),
    )
    .await
    .expect("a disabled wait must return immediately");

    assert_eq!(
        poll_count.load(Ordering::Relaxed),
        1,
        "a permanent failure must disable further polling for the run"
    );

    server.abort();
}

#[tokio::test]
async fn wait_for_smart_search_idle_coalesces_queued_waiters() {
    let poll_count = Arc::new(AtomicUsize::new(0));
    let mock = Router::new().route(
        "/api/jobs",
        get({
            let poll_log = Arc::clone(&poll_count);
            move || {
                let polls = Arc::clone(&poll_log);
                async move {
                    let poll = polls.fetch_add(1, Ordering::Relaxed);
                    Json(serde_json::json!({
                        "smartSearch": {
                            "jobCounts": {"active": 0_u64, "waiting": u64::from(poll < 3)}
                        }
                    }))
                }
            }
        }),
    );
    let (base, server) = spawn_mock_immich(mock).await;
    let provider = provider_with_keys(&base, &["key-one"]);

    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(
            provider.wait_for_smart_search_idle(0, 0),
            provider.wait_for_smart_search_idle(0, 0),
        );
    })
    .await
    .expect("both waiters must return once the queue goes idle");

    assert_eq!(
        poll_count.load(Ordering::Relaxed),
        4,
        "the queued waiter must reuse the idle confirmation instead of polling again"
    );

    server.abort();
}

#[tokio::test]
async fn get_assets_collects_ids_across_pages() {
    let first_id = Uuid::from_u128(1);
    let second_id = Uuid::from_u128(2);
    let third_id = Uuid::from_u128(3);
    let mock = Router::new().route(
        "/api/search/metadata",
        post(move |Json(body): Json<serde_json::Value>| async move {
            let page = body
                .get("page")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(1);
            let response = if page == 1 {
                serde_json::json!({
                    "assets": {
                        "items": [
                            {"id": first_id.to_string(), "thumbhash": "hash-one"},
                            {"id": second_id.to_string(), "thumbhash": "hash-two"},
                        ],
                        "nextPage": "2",
                    }
                })
            } else {
                serde_json::json!({
                    "assets": {
                        "items": [{"id": third_id.to_string(), "thumbhash": "hash-three"}]
                    }
                })
            };
            Json(response)
        }),
    );
    let (base, server) = spawn_mock_immich(mock).await;
    let provider = provider_with_keys(&base, &["key-one"]);

    let assets = provider.get_assets().await.expect("paginated search");

    assert_eq!(assets.len(), 3);
    assert_eq!(assets.first().expect("first asset").id, first_id);
    assert_eq!(assets.get(1).expect("second asset").id, second_id);
    assert_eq!(assets.get(2).expect("third asset").id, third_id);

    server.abort();
}

#[tokio::test]
async fn get_assets_unions_the_libraries_of_every_key() {
    let first_id = Uuid::from_u128(1);
    let second_id = Uuid::from_u128(2);
    let mock = Router::new().route(
        "/api/search/metadata",
        post(move |headers: HeaderMap| async move {
            let asset_id = match headers
                .get("x-api-key")
                .and_then(|value| value.to_str().ok())
            {
                Some("key-one") => first_id,
                Some("key-two") => second_id,
                _ => return StatusCode::UNAUTHORIZED.into_response(),
            };
            Json(serde_json::json!({
                "assets": {"items": [{"id": asset_id.to_string(), "thumbhash": "hash"}]}
            }))
            .into_response()
        }),
    );
    let (base, server) = spawn_mock_immich(mock).await;
    let provider = provider_with_keys(&base, &["key-one", "key-two"]);

    let assets = provider.get_assets().await.expect("multi-key search");

    let ids: Vec<Uuid> = assets.iter().map(|asset| asset.id).collect();
    assert_eq!(
        ids,
        [first_id, second_id],
        "each key must contribute the assets it can see"
    );

    server.abort();
}

#[tokio::test]
async fn get_assets_skips_items_without_a_thumbhash() {
    let kept = Uuid::from_u128(1);
    let mock = Router::new().route(
        "/api/search/metadata",
        post(move || async move {
            Json(serde_json::json!({
                "assets": {
                    "items": [
                        {"id": kept.to_string(), "thumbhash": "hash"},
                        {"id": Uuid::from_u128(2).to_string()},
                        {"id": Uuid::from_u128(3).to_string(), "thumbhash": ""},
                        {"id": Uuid::from_u128(4).to_string(), "thumbhash": null},
                    ]
                }
            }))
        }),
    );
    let (base, server) = spawn_mock_immich(mock).await;
    let provider = provider_with_keys(&base, &["key-one"]);

    let assets = provider.get_assets().await.expect("search");

    assert_eq!(assets.len(), 1, "only the asset with a thumbhash is kept");
    assert_eq!(assets.first().expect("asset").id, kept);

    server.abort();
}

#[tokio::test]
async fn get_assets_rejects_malformed_asset_ids() {
    let mock = Router::new().route(
        "/api/search/metadata",
        post(|| async {
            Json(serde_json::json!({
                "assets": {"items": [{"id": "not-a-uuid", "thumbhash": "hash"}]}
            }))
        }),
    );
    let (base, server) = spawn_mock_immich(mock).await;
    let provider = provider_with_keys(&base, &["key-one"]);

    let error = provider
        .get_assets()
        .await
        .expect_err("a malformed id aborts the search");

    assert_eq!(
        error,
        AnalysisError::InvalidUuid {
            asset_id: "not-a-uuid".to_owned()
        }
    );

    server.abort();
}

#[tokio::test]
async fn get_assets_reports_http_and_json_failures() {
    let failing = Router::new().route(
        "/api/search/metadata",
        post(|| async { (StatusCode::INTERNAL_SERVER_ERROR, "search exploded") }),
    );
    let malformed = Router::new().route("/api/search/metadata", post(|| async { "{not json" }));
    let (failing_base, failing_server) = spawn_mock_immich(failing).await;
    let (malformed_base, malformed_server) = spawn_mock_immich(malformed).await;

    let provider = provider_with_keys(&failing_base, &["key-one"]);
    let error = provider.get_assets().await.expect_err("500 is reported");
    assert_eq!(
        error,
        AnalysisError::HttpError {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            subject: Subject::AssetsList,
            response: "search exploded".to_owned(),
        }
    );

    let provider = provider_with_keys(&malformed_base, &["key-one"]);
    let error = provider
        .get_assets()
        .await
        .expect_err("a broken payload is reported");
    assert!(
        matches!(
            error,
            AnalysisError::JsonParsing {
                subject: Subject::AssetsList,
                ..
            }
        ),
        "{error}"
    );

    failing_server.abort();
    malformed_server.abort();
}

#[tokio::test]
async fn get_assets_since_timestamp_sends_the_created_after_filter() {
    let request_bodies = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
    let mock = Router::new().route(
        "/api/search/metadata",
        post({
            let body_log = Arc::clone(&request_bodies);
            move |Json(body): Json<serde_json::Value>| {
                let bodies = Arc::clone(&body_log);
                async move {
                    bodies.lock().await.push(body);
                    Json(serde_json::json!({"assets": {"items": []}}))
                }
            }
        }),
    );
    let (base, server) = spawn_mock_immich(mock).await;
    let provider = provider_with_keys(&base, &["key-one"]);

    assert!(
        provider
            .get_assets()
            .await
            .expect("plain search")
            .is_empty()
    );
    assert!(
        provider
            .get_assets_since_timestamp("2024-01-01T00:00:00.000Z")
            .await
            .expect("filtered search")
            .is_empty()
    );

    let bodies = request_bodies.lock().await;
    let plain = bodies.first().expect("plain search body");
    let filtered = bodies.get(1).expect("filtered search body");
    assert_eq!(
        plain.get("page").and_then(serde_json::Value::as_u64),
        Some(1)
    );
    assert_eq!(
        plain.get("size").and_then(serde_json::Value::as_u64),
        Some(1000)
    );
    assert_eq!(plain.get("withExif"), Some(&serde_json::json!(true)));
    assert_eq!(plain.get("createdAfter"), None);
    assert_eq!(
        filtered
            .get("createdAfter")
            .and_then(serde_json::Value::as_str),
        Some("2024-01-01T00:00:00.000Z")
    );
    drop(bodies);

    server.abort();
}

#[tokio::test]
async fn get_thumbnail_bytes_returns_the_requested_rendition() {
    let request_queries = Arc::new(Mutex::new(Vec::<String>::new()));
    let mock = Router::new().route(
        "/api/assets/{id}/thumbnail",
        get({
            let query_log = Arc::clone(&request_queries);
            move |RawQuery(query): RawQuery| {
                let queries = Arc::clone(&query_log);
                async move {
                    queries.lock().await.push(query.unwrap_or_default());
                    (StatusCode::OK, THUMBNAIL_BYTES)
                }
            }
        }),
    );
    let (base, server) = spawn_mock_immich(mock).await;
    let provider = provider_with_keys(&base, &["key-one"]);

    let bytes = provider
        .get_thumbnail_bytes(&parse_uuid(ASSET_ID), ThumbnailSize::Preview)
        .await
        .expect("thumbnail download");

    assert_eq!(bytes.as_ref(), THUMBNAIL_BYTES);
    assert_eq!(request_queries.lock().await.as_slice(), ["size=preview"]);

    server.abort();
}

#[tokio::test]
async fn get_thumbnail_bytes_reports_http_failures() {
    let mock = Router::new().route(
        "/api/assets/{id}/thumbnail",
        get(|| async { (StatusCode::NOT_FOUND, "gone") }),
    );
    let (base, server) = spawn_mock_immich(mock).await;
    let provider = provider_with_keys(&base, &["key-one"]);
    let asset_id = parse_uuid(ASSET_ID);

    let error = provider
        .get_thumbnail_bytes(&asset_id, ThumbnailSize::Thumbnail)
        .await
        .expect_err("404 is reported");

    assert_eq!(
        error,
        AnalysisError::HttpError {
            status: StatusCode::NOT_FOUND,
            subject: Subject::Asset(asset_id),
            response: "gone".to_owned(),
        }
    );

    server.abort();
}

#[tokio::test]
async fn get_thumbnail_bytes_falls_back_to_the_next_key() {
    let mock = Router::new().route(
        "/api/assets/{id}/thumbnail",
        get(|headers: HeaderMap| async move {
            match headers
                .get("x-api-key")
                .and_then(|value| value.to_str().ok())
            {
                Some("key-one") => StatusCode::UNAUTHORIZED.into_response(),
                _ => (StatusCode::OK, THUMBNAIL_BYTES).into_response(),
            }
        }),
    );
    let (base, server) = spawn_mock_immich(mock).await;
    let provider = provider_with_keys(&base, &["key-one", "key-two"]);

    let bytes = provider
        .get_thumbnail_bytes(&parse_uuid(ASSET_ID), ThumbnailSize::Preview)
        .await
        .expect("the second key succeeds");

    assert_eq!(bytes.as_ref(), THUMBNAIL_BYTES);

    server.abort();
}

#[tokio::test]
async fn update_description_sends_the_new_description() {
    let update_bodies = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
    let mock = Router::new().route(
        &format!("/api/assets/{ASSET_ID}"),
        put({
            let body_log = Arc::clone(&update_bodies);
            move |Json(body): Json<serde_json::Value>| {
                let bodies = Arc::clone(&body_log);
                async move {
                    bodies.lock().await.push(body);
                    StatusCode::NO_CONTENT
                }
            }
        }),
    );
    let (base, server) = spawn_mock_immich(mock).await;
    let provider = provider_with_keys(&base, &["key-one"]);

    provider
        .update_description(&parse_uuid(ASSET_ID), "A sunset over the Tagus")
        .await
        .expect("description update");

    let bodies = update_bodies.lock().await;
    assert_eq!(bodies.len(), 1);
    assert_eq!(
        bodies.first().expect("update body"),
        &serde_json::json!({"description": "A sunset over the Tagus"})
    );

    server.abort();
}

#[tokio::test]
async fn update_description_reports_http_failures() {
    let mock = Router::new().route(
        &format!("/api/assets/{ASSET_ID}"),
        put(|| async { (StatusCode::FORBIDDEN, "missing asset.update permission") }),
    );
    let (base, server) = spawn_mock_immich(mock).await;
    let provider = provider_with_keys(&base, &["key-one"]);
    let asset_id = parse_uuid(ASSET_ID);

    let error = provider
        .update_description(&asset_id, "new description")
        .await
        .expect_err("403 is reported");

    assert_eq!(
        error,
        AnalysisError::HttpError {
            status: StatusCode::FORBIDDEN,
            subject: Subject::Asset(asset_id),
            response: "missing asset.update permission".to_owned(),
        }
    );

    server.abort();
}

#[tokio::test]
async fn update_description_falls_back_to_the_next_key() {
    let mock = Router::new().route(
        &format!("/api/assets/{ASSET_ID}"),
        put(|headers: HeaderMap| async move {
            match headers
                .get("x-api-key")
                .and_then(|value| value.to_str().ok())
            {
                Some("key-one") => StatusCode::UNAUTHORIZED.into_response(),
                _ => StatusCode::NO_CONTENT.into_response(),
            }
        }),
    );
    let (base, server) = spawn_mock_immich(mock).await;
    let provider = provider_with_keys(&base, &["key-one", "key-two"]);

    provider
        .update_description(&parse_uuid(ASSET_ID), "retry with the second key")
        .await
        .expect("the second key succeeds");

    server.abort();
}

#[tokio::test]
async fn has_description_detects_non_empty_descriptions() {
    let described = parse_uuid(ASSET_ID);
    let no_exif = Uuid::from_u128(2);
    let empty = Uuid::from_u128(3);
    let null_desc = Uuid::from_u128(4);
    let (base, server) =
        spawn_mock_immich(description_mock(described, no_exif, empty, null_desc)).await;
    let provider = provider_with_keys(&base, &["key-one"]);

    assert!(
        provider
            .has_description(&described)
            .await
            .expect("described asset"),
        "a non-empty description counts as described"
    );
    assert!(
        !provider
            .has_description(&no_exif)
            .await
            .expect("asset without exif"),
        "missing exif info means no description"
    );
    assert!(
        !provider
            .has_description(&empty)
            .await
            .expect("empty description"),
        "an empty description does not count"
    );
    assert!(
        !provider
            .has_description(&null_desc)
            .await
            .expect("null description"),
        "an explicit null description does not count"
    );

    server.abort();
}

#[tokio::test]
async fn asset_reads_fall_back_to_the_next_key() {
    let mock = Router::new().route(
        &format!("/api/assets/{ASSET_ID}"),
        get(|headers: HeaderMap| async move {
            match headers
                .get("x-api-key")
                .and_then(|value| value.to_str().ok())
            {
                Some("key-one") => StatusCode::UNAUTHORIZED.into_response(),
                _ => Json(serde_json::json!({
                    "id": ASSET_ID,
                    "originalFileName": "IMG_0001.HEIC",
                    "exifInfo": {"description": "Sunset"}
                }))
                .into_response(),
            }
        }),
    );
    let (base, server) = spawn_mock_immich(mock).await;
    let provider = provider_with_keys(&base, &["key-one", "key-two"]);
    let asset_id = parse_uuid(ASSET_ID);

    assert!(
        provider
            .has_description(&asset_id)
            .await
            .expect("has_description falls back"),
        "the second key sees the description"
    );
    let metadata = provider
        .get_asset_metadata(&asset_id)
        .await
        .expect("get_asset_metadata falls back");
    assert_eq!(
        metadata.original_file_name.as_deref(),
        Some("IMG_0001.HEIC")
    );
    assert_eq!(
        provider
            .get_description(&asset_id)
            .await
            .expect("get_description falls back"),
        Some("Sunset".to_owned())
    );

    server.abort();
}

#[tokio::test]
async fn asset_reads_report_http_failures() {
    let mock = Router::new().route(
        &format!("/api/assets/{ASSET_ID}"),
        get(|| async { (StatusCode::NOT_FOUND, "gone") }),
    );
    let (base, server) = spawn_mock_immich(mock).await;
    let provider = provider_with_keys(&base, &["key-one"]);
    let asset_id = parse_uuid(ASSET_ID);
    let expected = AnalysisError::HttpError {
        status: StatusCode::NOT_FOUND,
        subject: Subject::Asset(asset_id),
        response: "gone".to_owned(),
    };

    assert_eq!(
        provider
            .has_description(&asset_id)
            .await
            .expect_err("has_description reports 404"),
        expected
    );
    assert_eq!(
        provider
            .get_asset_metadata(&asset_id)
            .await
            .expect_err("get_asset_metadata reports 404"),
        expected
    );

    server.abort();
}

#[tokio::test]
async fn asset_reads_report_a_broken_payload() {
    let asset_id = parse_uuid(ASSET_ID);
    let mock = Router::new().route(
        &format!("/api/assets/{ASSET_ID}"),
        get(|| async { "{not json" }),
    );
    let (base, server) = spawn_mock_immich(mock).await;
    let provider = provider_with_keys(&base, &["key-one"]);

    for error in [
        provider
            .has_description(&asset_id)
            .await
            .expect_err("has_description reports a broken payload"),
        provider
            .get_asset_metadata(&asset_id)
            .await
            .expect_err("get_asset_metadata reports a broken payload"),
    ] {
        assert!(
            matches!(
                error,
                AnalysisError::JsonParsing {
                    subject: Subject::Asset(id),
                    ..
                } if id == asset_id
            ),
            "{error}"
        );
    }

    server.abort();
}

#[tokio::test]
async fn get_description_returns_non_empty_descriptions_only() {
    let described = parse_uuid(ASSET_ID);
    let no_exif = Uuid::from_u128(2);
    let empty = Uuid::from_u128(3);
    let null_desc = Uuid::from_u128(4);
    let (base, server) =
        spawn_mock_immich(description_mock(described, no_exif, empty, null_desc)).await;
    let provider = provider_with_keys(&base, &["key-one"]);

    assert_eq!(
        provider
            .get_description(&described)
            .await
            .expect("described asset"),
        Some("Sunset".to_owned())
    );
    assert_eq!(
        provider
            .get_description(&no_exif)
            .await
            .expect("asset without exif"),
        None
    );
    assert_eq!(
        provider
            .get_description(&empty)
            .await
            .expect("empty description"),
        None
    );
    assert_eq!(
        provider
            .get_description(&null_desc)
            .await
            .expect("null description"),
        None
    );

    server.abort();
}

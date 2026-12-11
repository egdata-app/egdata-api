//! Unversioned HTTP routes and their anonymous middleware stack.
mod builds;
mod catalog;
mod common;
mod offer_discovery;
mod offer_history;
mod offer_prices;
mod offer_relations;
mod offers;
mod profiles;
mod search;
mod sitemaps;
mod stats;
mod system;
mod top_reads;
pub use common::spread;
pub use egdata_http_core::shared::changelog::resolve_changelog_context_safely;
mod account_admin;
mod auth;
mod og_editorial;
mod root_and_ops;

#[cfg(test)]
pub use egdata_api_test_support as test_support;

use axum::{
    Router,
    body::Body,
    extract::Request,
    handler::Handler,
    http::{StatusCode, header},
    middleware::Next,
    response::Response,
    routing::{MethodRouter, any, delete, get, patch, post, put},
};
use egdata_core::v1::serialization::node_json;
use egdata_http_core::middleware::{
    edge_cache::edge_cache_headers,
    rate_limit::{RateLimitTier, general_rate_limit, rate_limit_tier},
    request_logger::request_debug_logger,
    response_etag::response_etag,
    route_template::route_template,
};
/// Shared modules re-exported so intra-crate paths mirror the pre-split layout.
pub use egdata_http_core::state;
use egdata_http_core::state::AppState;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

/// Legacy route collector that wraps each path in `any(...)` (`AllowHeader::Skip`)
/// so unmatched HTTP methods match Hono's plain `404 Not Found` without `Allow`.
pub struct Routes {
    prefix: String,
    methods: BTreeMap<String, MethodRouter<AppState>>,
    pub operations: BTreeMap<(String, String), String>,
}

impl Routes {
    pub fn new(prefix: &str) -> Self {
        Self {
            prefix: prefix.into(),
            methods: BTreeMap::new(),
            operations: BTreeMap::new(),
        }
    }

    #[track_caller]
    fn insert_method(mut self, verb: &str, path: &str, mr: MethodRouter<AppState>) -> Self {
        let full = format!("{}{path}", self.prefix);
        self.operations.insert(
            (verb.into(), full.clone()),
            egdata_openapi::registration_source(),
        );
        let merged = match self.methods.remove(&full) {
            Some(existing) => existing.merge(mr),
            None => mr,
        };
        self.methods.insert(full, merged);
        self
    }

    #[track_caller]
    pub fn get<T: 'static>(self, path: &str, handler: impl Handler<T, AppState>) -> Self {
        self.insert_method("GET", path, get(handler))
    }

    #[track_caller]
    pub fn post<T: 'static>(self, path: &str, handler: impl Handler<T, AppState>) -> Self {
        self.insert_method("POST", path, post(handler))
    }

    #[track_caller]
    pub fn put<T: 'static>(self, path: &str, handler: impl Handler<T, AppState>) -> Self {
        self.insert_method("PUT", path, put(handler))
    }

    #[allow(dead_code)]
    #[track_caller]
    pub fn patch<T: 'static>(self, path: &str, handler: impl Handler<T, AppState>) -> Self {
        self.insert_method("PATCH", path, patch(handler))
    }

    #[allow(dead_code)]
    #[track_caller]
    pub fn delete<T: 'static>(self, path: &str, handler: impl Handler<T, AppState>) -> Self {
        self.insert_method("DELETE", path, delete(handler))
    }

    pub fn merge(mut self, other: Self) -> Self {
        for (path, mr) in other.methods {
            let merged = match self.methods.remove(&path) {
                Some(existing) => existing.merge(mr),
                None => mr,
            };
            self.methods.insert(path, merged);
        }
        self.operations.extend(other.operations);
        self
    }

    fn into_router(self, state: &AppState) -> Router<AppState> {
        let mut router = Router::new();
        for (path, mr) in self.methods {
            let bound = mr.fallback(not_found).with_state(state.clone());
            router = router.route(&path, hono_methods(bound));
        }
        router
    }
}

// Axum normally synthesizes Allow on its method fallback. Hono returns an ordinary 404.
fn hono_methods(bound: MethodRouter<()>) -> MethodRouter<AppState> {
    any(move |req: Request| {
        let svc = bound.clone();
        async move {
            let mut response = svc.call(req, ()).await;
            if response.extensions().get::<HonoFallback>().is_some() {
                response.headers_mut().remove(header::ALLOW);
            }
            response
        }
    })
}

fn ordinary_routes() -> Routes {
    system::routes()
        .merge(sitemaps::routes())
        .merge(stats::routes())
        .merge(builds::routes())
        .merge(catalog::routes())
        .merge(offers::routes())
        .merge(offer_history::routes())
        .merge(offer_discovery::routes())
        .merge(offer_prices::routes())
        .merge(offer_relations::routes())
        .merge(search::routes())
        .merge(profiles::routes())
        .merge(top_reads::routes())
        .merge(og_editorial::routes())
        .merge(root_and_ops::routes())
        .merge(account_admin::routes())
        .merge(auth::routes())
}

fn challenge_route() -> Routes {
    Routes::new("").post(
        "/auth/challenge",
        egdata_http_core::middleware::anti_abuse::challenge,
    )
}

pub fn registration_sources() -> BTreeMap<(String, String), String> {
    ordinary_routes().merge(challenge_route()).operations
}

pub fn inventory() -> Value {
    let contract = egdata_openapi::build_legacy_document();
    let mut documented = BTreeSet::new();
    for (path, item) in contract["paths"].as_object().unwrap() {
        for (method, operation) in item.as_object().unwrap() {
            if operation.get("operationId").is_some() {
                documented.insert((method.to_ascii_uppercase(), path.to_string()));
            }
        }
    }
    let registered: BTreeSet<_> = registration_sources().into_keys().collect();
    let format_route = |(method, path): &(String, String)| format!("{method} {path}");
    serde_json::json!({"documented":documented.len(),"implemented":registered.intersection(&documented).count(),
        "missingHandlers":documented.difference(&registered).map(format_route).collect::<Vec<_>>(),
        "additionalRoutes":registered.difference(&documented).map(format_route).collect::<Vec<_>>()})
}

pub fn router(state: &AppState) -> Router<AppState> {
    let mut ordinary = ordinary_routes()
        .into_router(state)
        .fallback(not_found)
        .method_not_allowed_fallback(not_found)
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            specific_rate_limit,
        ))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            general_rate_limit,
        ))
        .layer(axum::middleware::from_fn(edge_cache_headers))
        .layer(axum::middleware::from_fn(route_template))
        .layer(axum::middleware::from_fn(request_debug_logger))
        .layer(axum::middleware::from_fn(response_etag));
    // Only the registered POST short-circuits. Other methods traverse the ordinary
    // fallback, including its ETag and anonymous quota middleware, just as in Hono.
    for (path, methods) in challenge_route().methods {
        let fallback = ordinary.clone().with_state(state.clone());
        let bound = methods.fallback_service(fallback).with_state(state.clone());
        ordinary = ordinary.route(&path, hono_methods(bound));
    }
    ordinary.layer(axum::middleware::from_fn_with_state(
        state.clone(),
        egdata_http_core::middleware::anti_abuse::middleware,
    ))
}

#[derive(Clone)]
struct HonoFallback;

pub async fn fallback_headers(req: Request, next: Next) -> Response {
    let mut response = next.run(req).await;
    if response.extensions().get::<HonoFallback>().is_some() {
        response.headers_mut().remove(header::ALLOW);
    }
    response
}

async fn not_found() -> Response {
    Response::builder()
        .status(StatusCode::NOT_FOUND)
        .extension(HonoFallback)
        .header(header::CONTENT_TYPE, "text/plain; charset=UTF-8")
        .body(Body::from("404 Not Found"))
        .unwrap()
}

async fn specific_rate_limit(
    state: axum::extract::State<AppState>,
    req: Request,
    next: Next,
) -> Response {
    let path = req.uri().path();
    let segments = path.trim_start_matches('/').split('/').collect::<Vec<_>>();
    let tier = match segments.as_slice() {
        ["search", "v2", "search"] => RateLimitTier::Search,
        ["catalog", ..] | ["builds", "resolve-launcher-records"] => RateLimitTier::Bulk,
        ["offers"] if req.method() == axum::http::Method::GET => RateLimitTier::OffersList,
        ["search", "natural-language"]
        | ["search", _, "count"]
        | ["multisearch" | "profiles" | "sellers", ..]
        | ["offers" | "sandboxes", _, "og" | "og.webp"]
        | ["game-awards" | "free-games", "og"]
        | ["collections", _, _, "og"] => RateLimitTier::Heavy,
        _ => return next.run(req).await,
    };
    rate_limit_tier(state, tier, req, next).await
}

pub fn json_response(status: StatusCode, value: &Value) -> Response {
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(node_json(value)))
        .unwrap()
}

pub fn internal_error() -> Response {
    Response::builder()
        .status(StatusCode::INTERNAL_SERVER_ERROR)
        .header(header::CONTENT_TYPE, "text/plain; charset=UTF-8")
        .body(Body::from("Internal Server Error"))
        .unwrap()
}

#[cfg(test)]
#[tokio::test]
async fn legacy_challenge_http_node_oracle() {
    use crate::state::{AntiAbuseMode, ApiConfig};
    use egdata_api_test_support::capture_response;
    use egdata_api_test_support::test_app_state;
    use tower::ServiceExt;

    let cases: Vec<Value> = serde_json::from_str(include_str!(
        "../../egdata-api/tests/fixtures/legacy-challenge-http-node.json"
    ))
    .unwrap();
    for case in cases {
        let mode = if case["mode"] == "off" {
            AntiAbuseMode::Off
        } else {
            AntiAbuseMode::Enforce
        };
        let state = test_app_state(ApiConfig {
            anti_abuse_mode: mode,
            anti_abuse_secret: Some("fixture-only-secret-for-handshake-comparison".into()),
            ..Default::default()
        });
        let app = egdata_api::runtime::application(state);
        let req = Request::builder()
            .method(case["request"]["method"].as_str().unwrap())
            .uri("/auth/challenge")
            .body(Body::from(
                case["request"]["rawBody"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
            ))
            .unwrap();
        let before = chrono::Utc::now().timestamp_millis();
        let mut actual = capture_response(app.oneshot(req).await.unwrap()).await;
        let after = chrono::Utc::now().timestamp_millis();
        if actual["status"] == 200 {
            assert!(actual["body"]["challenge"].as_str().unwrap().len() > 32);
            actual["body"]["challenge"] = serde_json::json!("<issued challenge>");
            let lifetime = case["response"]["body"]["expiresAt"].as_i64().unwrap();
            let expiry = actual["body"]["expiresAt"].as_i64().unwrap();
            assert!((before + lifetime..=after + lifetime).contains(&expiry));
            actual["body"]["expiresAt"] = serde_json::json!(lifetime);
        }
        assert_eq!(actual, case["response"], "{}", case["name"]);
    }
}

#[cfg(test)]
#[tokio::test]
async fn legacy_search_routes_support_scry_and_shadow_modes() {
    use crate::state::{ApiConfig, SearchBackend};
    use async_trait::async_trait;
    use egdata_api_test_support::{capture_response, test_app_state};
    use egdata_core::error::CoreError;
    use egdata_core::ports::{OpenSearchPort, ScryPort};
    use std::sync::{Arc, Mutex};
    use tower::ServiceExt;

    #[derive(Default)]
    struct MockScry {
        calls: Mutex<Vec<String>>,
        requests: Mutex<Vec<(String, Value)>>,
    }

    #[async_trait]
    impl ScryPort for MockScry {
        async fn search_offers(&self, req: &Value) -> Result<Value, CoreError> {
            self.calls.lock().unwrap().push("offers".into());
            self.requests
                .lock()
                .unwrap()
                .push(("offers".into(), req.clone()));
            Ok(serde_json::json!({
                "total": 1,
                "hits": [{"id": "o1", "title": "Fortnite"}],
                "hasMore": false,
                "facets": {
                    "offerType": [{"key": "BASE_GAME", "docCount": 1}],
                    "priceStats": {"count": 1, "min": 0, "max": 0, "avg": 0.0, "sum": 0}
                },
                "tookMs": 2
            }))
        }
        async fn search_facets(&self, _: &Value) -> Result<Value, CoreError> {
            Ok(serde_json::json!({ "facets": {}, "tookMs": 0 }))
        }
        async fn autocomplete(
            &self,
            _: &str,
            _: usize,
            _: &str,
            _: &str,
            _: Option<&str>,
        ) -> Result<Value, CoreError> {
            Ok(serde_json::json!({ "hits": [] }))
        }
        async fn multisearch_offers(&self, req: &Value) -> Result<Value, CoreError> {
            self.calls.lock().unwrap().push("ms_offers".into());
            self.requests
                .lock()
                .unwrap()
                .push(("ms_offers".into(), req.clone()));
            Ok(serde_json::json!({
                "total": 1,
                "hits": [{"id": "o1", "title": "Fortnite"}],
                "tookMs": 1
            }))
        }
        async fn multisearch_items(&self, _: &Value) -> Result<Value, CoreError> {
            self.calls.lock().unwrap().push("ms_items".into());
            Ok(serde_json::json!({
                "total": 1,
                "hits": [{"id": "i1", "customAttributes": {"FolderName": {"value": "game"}}}],
                "tookMs": 1
            }))
        }
        async fn multisearch_sellers(&self, _: &Value) -> Result<Value, CoreError> {
            self.calls.lock().unwrap().push("ms_sellers".into());
            Ok(serde_json::json!({
                "total": 1,
                "hits": [{"id": "s1", "name": "Epic", "seller": {"_id": "s1", "name": "Epic"}}],
                "tookMs": 1
            }))
        }
        async fn search_free_games(&self, req: &Value) -> Result<Value, CoreError> {
            self.calls.lock().unwrap().push("free_games".into());
            self.requests
                .lock()
                .unwrap()
                .push(("free_games".into(), req.clone()));
            Ok(serde_json::json!({
                "total": 1,
                "hits": [{"id": "fg1", "title": "Free Game"}],
                "tookMs": 1
            }))
        }
        async fn search_hardware(&self, _: &Value) -> Result<Value, CoreError> {
            Ok(serde_json::json!({ "hits": [] }))
        }
        async fn search_semantic(&self, _: &Value) -> Result<Value, CoreError> {
            Ok(serde_json::json!({ "hits": [] }))
        }
        async fn search_changelog(&self, _: &Value) -> Result<Value, CoreError> {
            self.calls.lock().unwrap().push("changelog".into());
            Ok(serde_json::json!({
                "total": 1,
                "hits": [{"_id": "cl1"}],
                "tookMs": 1
            }))
        }
    }

    struct MockOpenSearch;

    #[async_trait]
    impl OpenSearchPort for MockOpenSearch {
        async fn search(&self, index: &str, _: &Value) -> Result<Value, CoreError> {
            if index == "egdata.items" {
                Ok(serde_json::json!({
                    "took": 2,
                    "hits": { "total": { "value": 1 }, "hits": [{ "_id": "i1", "_source": { "id": "i1", "customAttributes": null } }] }
                }))
            } else if index == "egdata.changelog" {
                Ok(serde_json::json!({
                    "took": 3,
                    "hits": { "total": { "value": 1 }, "hits": [{ "_id": "cl1", "_source": { "metadata": { "contextType": "offer", "contextId": "o1" } } }] }
                }))
            } else {
                Ok(serde_json::json!({
                    "took": 4,
                    "hits": { "total": { "value": 1 }, "hits": [{ "_id": "o1", "_source": { "id": "o1", "prices": { "US": {} } } }] },
                    "aggregations": { "sellers": { "buckets": [{ "key": "s1", "doc_count": 1 }] } }
                }))
            }
        }
    }

    // 1) Primary Scry mode across legacy routes
    let scry = Arc::new(MockScry::default());
    let mut state = test_app_state(ApiConfig {
        search_backend: SearchBackend::Scry,
        ..Default::default()
    });
    state.scry = scry.clone();
    let app = egdata_api::runtime::application(state);

    let v2_res = capture_response(
        app.clone()
            .oneshot(
                Request::get("/search/v2/search?facets=full&title=fort&limit=5")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(v2_res["status"], 200);
    assert_eq!(v2_res["body"]["offers"][0]["id"], "o1");
    assert_eq!(v2_res["body"]["aggregations"]["price_stats"]["count"], 1);

    let ms_offers = capture_response(
        app.clone()
            .oneshot(
                Request::get(
                    "/multisearch/offers?query=fort&onSale=true&priceMin=100&priceMax=5000",
                )
                .body(Body::empty())
                .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(ms_offers["status"], 200);
    assert_eq!(ms_offers["body"]["hits"][0]["id"], "o1");

    let ms_items = capture_response(
        app.clone()
            .oneshot(
                Request::get("/multisearch/items?query=item&type=EXECUTABLE")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(ms_items["status"], 200);
    assert_eq!(ms_items["body"]["hits"][0]["id"], "i1");

    let ms_sellers = capture_response(
        app.clone()
            .oneshot(
                Request::get("/multisearch/sellers?query=epic")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(ms_sellers["status"], 200);
    assert_eq!(ms_sellers["body"]["hits"][0]["_id"], "s1");

    let fg_res = capture_response(
        app.clone()
            .oneshot(
                Request::get("/free-games/search?tags=Action&categories=games&limit=5&page=1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(fg_res["status"], 200);
    assert_eq!(fg_res["body"]["elements"][0]["id"], "fg1");

    // Verify page=2 forwards Scry offset pagination across legacy routes
    for path in [
        "/search/v2/search?page=2&limit=5",
        "/multisearch/offers?query=fort&page=2&limit=5",
        "/free-games/search?page=2&limit=5",
    ] {
        let res = capture_response(
            app.clone()
                .oneshot(Request::get(path).body(Body::empty()).unwrap())
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(res["status"], 200, "failed on {path}");
    }
    let recorded_reqs = scry.requests.lock().unwrap().clone();
    let v2_p2 = recorded_reqs
        .iter()
        .rev()
        .find(|(kind, _)| kind == "offers")
        .map(|(_, req)| req)
        .unwrap();
    assert_eq!(v2_p2["offset"], serde_json::json!(5));
    assert_eq!(v2_p2["limit"], serde_json::json!(5));
    let ms_p2 = recorded_reqs
        .iter()
        .rev()
        .find(|(kind, _)| kind == "ms_offers")
        .map(|(_, req)| req)
        .unwrap();
    assert_eq!(ms_p2["filters"]["offset"], serde_json::json!(5));
    assert_eq!(ms_p2["filters"]["limit"], serde_json::json!(5));
    let fg_p2 = recorded_reqs
        .iter()
        .rev()
        .find(|(kind, _)| kind == "free_games")
        .map(|(_, req)| req)
        .unwrap();
    assert_eq!(fg_p2["offset"], serde_json::json!(5));
    assert_eq!(fg_p2["limit"], serde_json::json!(5));

    // Zero-limit free-games page preserves elements=[] while retaining total and limit=0
    let fg_zero = capture_response(
        app.clone()
            .oneshot(
                Request::get("/free-games/search?page=2&limit=0")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(fg_zero["status"], 200);
    assert_eq!(fg_zero["body"]["elements"], serde_json::json!([]));
    assert_eq!(fg_zero["body"]["limit"], serde_json::json!(0));
    assert_eq!(fg_zero["body"]["total"], serde_json::json!(1));

    // Unparseable pagination normalizes safely to defaults in Scry mode
    let fg_nan = capture_response(
        app.clone()
            .oneshot(
                Request::get("/free-games/search?limit=abc")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(fg_nan["status"], 200);
    assert_eq!(fg_nan["body"]["elements"][0]["id"], "fg1");

    // Unrepresentable offset returns 500 in Scry mode rather than wrapping or panicking
    let fg_overflow = app
        .oneshot(
            Request::get("/free-games/search?page=1844674407370955163&limit=10")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(fg_overflow.status(), StatusCode::INTERNAL_SERVER_ERROR);

    // 2) Shadow mode across legacy routes fires background Scry comparisons
    let shadow_scry = Arc::new(MockScry::default());
    let mut shadow_state = test_app_state(ApiConfig {
        search_backend: SearchBackend::Shadow,
        scry_shadow_sample_rate: 1.0,
        scry_shadow_timeout_ms: 500,
        ..Default::default()
    });
    shadow_state.scry = shadow_scry.clone();
    shadow_state.opensearch = Arc::new(MockOpenSearch);
    let shadow_app = egdata_api::runtime::application(shadow_state);

    for path in [
        "/search/v2/search?facets=full&title=fort&limit=5",
        "/multisearch/offers?query=fort",
        "/multisearch/items?query=item",
        "/multisearch/sellers?query=epic",
        "/free-games/search?limit=5&page=1",
        "/free-games/search?page=1844674407370955163&limit=10",
        "/search/changelog?query=price&page=1",
    ] {
        let res = shadow_app
            .clone()
            .oneshot(Request::get(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK, "failed on {path}");
    }
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    let recorded = shadow_scry.calls.lock().unwrap().clone();
    for expected in [
        "offers",
        "ms_offers",
        "ms_items",
        "ms_sellers",
        "free_games",
        "changelog",
    ] {
        assert!(
            recorded.iter().any(|c| c == expected),
            "expected shadow call {expected}, got {recorded:?}"
        );
    }
}

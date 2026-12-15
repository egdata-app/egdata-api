//! Aggregated compatibility data for Epic offers (`GET /v1/offers/{id}/compatibility`).
//!
//! Combines GeForce NOW (`geforce_now_offers`), ProtonDB & Steam Deck
//! (`offer_compatibility`), and PCGamingWiki (`pcgamingwiki_offers`) records
//! into a single cached `/v1` response.

use std::collections::BTreeMap;

use axum::{
    extract::{Path, Request, State},
    response::Response,
};
use bson::doc;
use egdata_core::v1::{ProblemError, require_id_param};
use serde_json::{Map, Value, json};

use super::{
    RouteGroup,
    helpers::{parse_strict_query_uri, read_response},
    offer_prices, offers,
};
use crate::state::AppState;

const TTL: u64 = 3600;

const VIDEO_FIELDS: &[&str] = &[
    "widescreen",
    "multimonitor",
    "ultrawide",
    "fourK",
    "fov",
    "windowed",
    "borderless",
    "anisotropic",
    "antialiasing",
    "upscaling",
    "frameRate",
    "vsync",
    "hdr",
    "rayTracing",
    "colorBlind",
];

const INPUT_FIELDS: &[&str] = &[
    "keyRemapping",
    "mouseAcceleration",
    "mouseSensitivity",
    "controllerSupport",
    "fullController",
    "controllerRemapping",
    "xinput",
    "dualshock4",
    "dualsense",
    "hapticFeedback",
    "adaptiveTriggers",
];

const NETWORK_FIELDS: &[&str] = &[
    "crossplay",
    "localPlayers",
    "lanPlayers",
    "onlinePlayers",
    "matchmaking",
    "p2p",
    "dedicatedServers",
];

const CLOUD_SAVES_FIELDS: &[&str] = &["epicGamesLauncher", "steam"];

pub fn route_group(prefix: &str) -> RouteGroup {
    RouteGroup::new(prefix).get("/offers/{id}/compatibility", get_offer_compatibility)
}

async fn get_offer_compatibility(
    State(state): State<AppState>,
    Path(raw_id): Path<String>,
    request: Request,
) -> Response {
    let result = match require_id_param(Some(&raw_id), "id") {
        Ok(id) => load_offer_compatibility(&state, request.uri(), &id).await,
        Err(error) => Err(error),
    };
    read_response(&request, result)
}

async fn load_offer_compatibility(
    state: &AppState,
    uri: &axum::http::Uri,
    id: &str,
) -> Result<(Value, Value), ProblemError> {
    parse_strict_query_uri(uri, &[])?;

    let cache_parts = BTreeMap::from([("id", json!(id))]);
    let data = offers::cached(
        state,
        "offer-details.compatibility",
        cache_parts,
        TTL,
        || async {
            offer_prices::require(state, id, Some(doc! { "id": 1 })).await?;
            let filter = doc! { "offerId": id };
            let (gfn_doc, compat_doc, pcgw_doc) = tokio::try_join!(
                offer_prices::one(state, "geforce_now_offers", filter.clone(), None),
                offer_prices::one(state, "offer_compatibility", filter.clone(), None),
                offer_prices::one(state, "pcgamingwiki_offers", filter, None),
            )?;
            Ok(build_payload(id, &gfn_doc, &compat_doc, &pcgw_doc))
        },
    )
    .await?;

    Ok((data, json!({})))
}

fn as_integer(value: &Value) -> Option<i64> {
    if let Some(i) = value.as_i64() {
        return Some(i);
    }
    value.as_f64().and_then(|f| {
        if f.is_finite() && f.fract() == 0.0 && f >= i64::MIN as f64 && f <= i64::MAX as f64 {
            Some(f as i64)
        } else {
            None
        }
    })
}

fn as_number(value: &Value) -> Option<f64> {
    value.as_f64().filter(|f| f.is_finite())
}

fn opt_str(obj: &Value, key: &str) -> Value {
    obj.get(key)
        .and_then(Value::as_str)
        .map(|s| Value::String(s.to_owned()))
        .unwrap_or(Value::Null)
}

fn req_str(obj: &Value, key: &str) -> String {
    obj.get(key)
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned()
}

fn string_array(obj: &Value, key: &str) -> Vec<String> {
    obj.get(key)
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn build_nullable_object(section: Option<&Value>, keys: &[&str]) -> Value {
    let mut map = Map::with_capacity(keys.len());
    for &key in keys {
        let val = section
            .and_then(|obj| obj.get(key))
            .and_then(Value::as_str)
            .map(|s| Value::String(s.to_owned()))
            .unwrap_or(Value::Null);
        map.insert(key.to_owned(), val);
    }
    Value::Object(map)
}

fn resolve_steam_app_id(gfn_doc: &Value, compat_doc: &Value, pcgw_doc: &Value) -> Option<i64> {
    compat_doc
        .get("steamAppId")
        .and_then(as_integer)
        .or_else(|| pcgw_doc.get("steamAppId").and_then(as_integer))
        .or_else(|| {
            gfn_doc
                .get("steamAppIds")
                .and_then(Value::as_array)
                .and_then(|arr| arr.first())
                .and_then(as_integer)
        })
}

fn build_geforce_now(gfn_doc: &Value) -> Value {
    if !gfn_doc.is_object() {
        return Value::Null;
    }
    json!({
        "available": gfn_doc.get("available").and_then(Value::as_bool).unwrap_or(false),
        "status": req_str(gfn_doc, "status"),
        "gfnAppId": req_str(gfn_doc, "gfnAppId"),
        "gfnTitle": req_str(gfn_doc, "gfnTitle"),
        "gfnVariantId": opt_str(gfn_doc, "gfnVariantId"),
        "osTypes": string_array(gfn_doc, "osTypes"),
        "availableStores": string_array(gfn_doc, "availableStores"),
        "matchMethod": req_str(gfn_doc, "matchMethod"),
        "confidence": gfn_doc.get("confidence").and_then(as_number).unwrap_or(0.0),
        "lastSeenAt": opt_str(gfn_doc, "lastSeenAt"),
        "updatedAt": opt_str(gfn_doc, "updatedAt"),
    })
}

fn build_protondb(compat_doc: &Value) -> Value {
    let Some(proton) = compat_doc.get("protondb").filter(|v| v.is_object()) else {
        return Value::Null;
    };
    json!({
        "tier": req_str(proton, "tier"),
        "trendingTier": opt_str(proton, "trendingTier"),
        "bestReportedTier": opt_str(proton, "bestReportedTier"),
        "score": proton.get("score").and_then(as_number),
        "confidence": opt_str(proton, "confidence"),
        "total": proton.get("total").and_then(as_integer),
        "fetchedAt": opt_str(proton, "fetchedAt"),
    })
}

fn build_steam_deck(compat_doc: &Value) -> Value {
    let Some(deck) = compat_doc.get("steamDeck").filter(|v| v.is_object()) else {
        return Value::Null;
    };
    let items: Vec<Value> = deck
        .get("items")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter(|item| item.is_object())
                .map(|item| {
                    json!({
                        "displayType": item.get("displayType").and_then(as_integer).unwrap_or(0),
                        "locToken": req_str(item, "locToken"),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    json!({
        "category": deck.get("category").and_then(as_integer).unwrap_or(0),
        "categoryLabel": req_str(deck, "categoryLabel"),
        "steamosCategory": deck.get("steamosCategory").and_then(as_integer),
        "machineCategory": deck.get("machineCategory").and_then(as_integer),
        "frameCategory": deck.get("frameCategory").and_then(as_integer),
        "items": items,
        "fetchedAt": opt_str(deck, "fetchedAt"),
    })
}

fn build_pcgamingwiki(pcgw_doc: &Value) -> Value {
    if !pcgw_doc.is_object() {
        return Value::Null;
    }
    json!({
        "pageId": pcgw_doc.get("pageId").and_then(as_integer).unwrap_or(0),
        "pageTitle": req_str(pcgw_doc, "pageTitle"),
        "pageUrl": req_str(pcgw_doc, "pageUrl"),
        "availableOnEgs": pcgw_doc.get("availableOnEgs").and_then(Value::as_bool).unwrap_or(false),
        "drm": string_array(pcgw_doc, "drm"),
        "engines": string_array(pcgw_doc, "engines"),
        "video": build_nullable_object(pcgw_doc.get("video"), VIDEO_FIELDS),
        "input": build_nullable_object(pcgw_doc.get("input"), INPUT_FIELDS),
        "network": build_nullable_object(pcgw_doc.get("network"), NETWORK_FIELDS),
        "cloudSaves": build_nullable_object(pcgw_doc.get("cloudSaves"), CLOUD_SAVES_FIELDS),
        "fetchedAt": opt_str(pcgw_doc, "fetchedAt"),
        "updatedAt": opt_str(pcgw_doc, "updatedAt"),
    })
}

fn build_payload(offer_id: &str, gfn_doc: &Value, compat_doc: &Value, pcgw_doc: &Value) -> Value {
    json!({
        "offerId": offer_id,
        "steamAppId": resolve_steam_app_id(gfn_doc, compat_doc, pcgw_doc),
        "geforceNow": build_geforce_now(gfn_doc),
        "protondb": build_protondb(compat_doc),
        "steamDeck": build_steam_deck(compat_doc),
        "pcgamingwiki": build_pcgamingwiki(pcgw_doc),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{state::ApiConfig, test_support::test_app_state};
    use async_trait::async_trait;
    use axum::{body::Body, http::StatusCode};
    use bson::{DateTime as BsonDateTime, Document};
    use egdata_core::{
        error::CoreError,
        ports::{MongoFindOptions, MongoStorePort, ResponseCachePort},
    };
    use std::{
        collections::HashMap,
        sync::{Arc, Mutex},
    };
    use tower::ServiceExt;

    #[derive(Default)]
    struct MockMongo {
        offer: Option<Document>,
        gfn: Option<Document>,
        compat: Option<Document>,
        pcgw: Option<Document>,
        fail_collection: Option<&'static str>,
        find_one_calls: Mutex<Vec<String>>,
    }

    #[async_trait]
    impl MongoStorePort for MockMongo {
        async fn find_one(
            &self,
            collection: &str,
            _filter: Document,
            _projection: Option<Document>,
        ) -> Result<Option<Document>, CoreError> {
            self.find_one_calls
                .lock()
                .unwrap()
                .push(collection.to_owned());
            if self.fail_collection == Some(collection) {
                return Err(CoreError::Internal("simulated mongo failure".into()));
            }
            match collection {
                "offers" => Ok(self.offer.clone()),
                "geforce_now_offers" => Ok(self.gfn.clone()),
                "offer_compatibility" => Ok(self.compat.clone()),
                "pcgamingwiki_offers" => Ok(self.pcgw.clone()),
                _ => Ok(None),
            }
        }

        async fn find_many(
            &self,
            _collection: &str,
            _filter: Document,
            _options: MongoFindOptions,
        ) -> Result<Vec<Document>, CoreError> {
            Ok(vec![])
        }

        async fn aggregate(
            &self,
            _collection: &str,
            _pipeline: Vec<Document>,
        ) -> Result<Vec<Document>, CoreError> {
            Ok(vec![])
        }

        async fn count_documents(
            &self,
            _collection: &str,
            _filter: Document,
        ) -> Result<u64, CoreError> {
            Ok(0)
        }

        async fn distinct(
            &self,
            _collection: &str,
            _field: &str,
            _filter: Document,
        ) -> Result<Vec<bson::Bson>, CoreError> {
            Ok(vec![])
        }

        async fn insert_one(&self, _c: &str, _d: Document) -> Result<(), CoreError> {
            Ok(())
        }

        async fn update_one(
            &self,
            _c: &str,
            _f: Document,
            _u: Document,
            _up: bool,
        ) -> Result<u64, CoreError> {
            Ok(0)
        }

        async fn delete_one(&self, _c: &str, _f: Document) -> Result<u64, CoreError> {
            Ok(0)
        }

        async fn ping(&self) -> Result<bool, CoreError> {
            Ok(true)
        }
    }

    #[derive(Default)]
    struct MockCache {
        entries: Mutex<HashMap<String, String>>,
    }

    #[async_trait]
    impl ResponseCachePort for MockCache {
        async fn get(&self, key: &str) -> Result<Option<String>, CoreError> {
            Ok(self.entries.lock().unwrap().get(key).cloned())
        }

        async fn set(&self, key: &str, value: &str, _ttl_seconds: u64) -> Result<(), CoreError> {
            self.entries
                .lock()
                .unwrap()
                .insert(key.to_owned(), value.to_owned());
            Ok(())
        }

        async fn del(&self, key: &str) -> Result<(), CoreError> {
            self.entries.lock().unwrap().remove(key);
            Ok(())
        }

        async fn ping(&self) -> Result<bool, CoreError> {
            Ok(true)
        }
    }

    fn make_app(mongo: Arc<MockMongo>, cache: Arc<MockCache>) -> axum::Router {
        let mut state = test_app_state(ApiConfig::default());
        state.mongo = mongo;
        state.cache = cache;
        crate::routes().router.with_state(state)
    }

    fn req(uri: &str) -> Request {
        Request::get(uri)
            .header("x-egdata-key-id", "key_test")
            .header("x-egdata-key-tier", "free")
            .header("x-request-id", "req_compat_test")
            .body(Body::empty())
            .unwrap()
    }

    async fn read_json(resp: Response) -> Value {
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    fn sample_ts() -> BsonDateTime {
        BsonDateTime::from_millis(1_765_000_000_000)
    }

    fn sample_gfn_doc() -> Document {
        doc! {
            "offerId": "offer-1",
            "namespace": "ns-1",
            "offerTitle": "Cyberpunk 2077",
            "gfnAppId": "100493111",
            "gfnTitle": "Cyberpunk 2077",
            "gfnVariantId": "var-epic-1",
            "status": "AVAILABLE",
            "available": true,
            "osTypes": ["WINDOWS"],
            "availableStores": ["EPIC", "STEAM", "GOG"],
            "steamAppIds": [1091500_i32],
            "matchMethod": "exact_title",
            "confidence": 0.98_f64,
            "lastSeenAt": sample_ts(),
            "updatedAt": sample_ts(),
        }
    }

    fn sample_compat_doc() -> Document {
        doc! {
            "offerId": "offer-1",
            "steamAppId": 1091500_i64,
            "protondb": {
                "tier": "gold",
                "trendingTier": "platinum",
                "bestReportedTier": "platinum",
                "score": 0.84_f64,
                "confidence": "strong",
                "total": 4200_i32,
                "fetchedAt": sample_ts(),
            },
            "steamDeck": {
                "category": 3_i32,
                "categoryLabel": "verified",
                "steamosCategory": 3_i32,
                "machineCategory": 3_i32,
                "frameCategory": 2_i32,
                "items": [
                    {
                        "displayType": 4_i32,
                        "locToken": "#SteamDeckVerified_TestResult_DefaultControllerConfigFullyFunctional",
                    },
                    {
                        "displayType": 4_i32,
                        "locToken": "#SteamDeckVerified_TestResult_InterfaceTextIsLegible",
                    },
                ],
                "fetchedAt": sample_ts(),
            },
        }
    }

    fn sample_pcgw_doc() -> Document {
        doc! {
            "offerId": "offer-1",
            "pageId": 54321_i32,
            "pageTitle": "Cyberpunk 2077",
            "pageUrl": "https://www.pcgamingwiki.com/wiki/Cyberpunk_2077",
            "availableOnEgs": true,
            "drm": ["DRM-free"],
            "engines": ["REDengine 4"],
            "steamAppId": 1091500_i32,
            "video": {
                "widescreen": "true",
                "multimonitor": "true",
                "ultrawide": "true",
                "fourK": "true",
                "fov": "true",
                "windowed": "true",
                "borderless": "true",
                "anisotropic": "true",
                "antialiasing": "TAA, DLAA",
                "upscaling": "DLSS, FSR, XeSS",
                "frameRate": "true",
                "vsync": "true",
                "hdr": "true",
                "rayTracing": "true",
                "colorBlind": "true",
            },
            "input": {
                "keyRemapping": "true",
                "mouseAcceleration": "false",
                "mouseSensitivity": "true",
                "controllerSupport": "true",
                "fullController": "true",
                "controllerRemapping": "false",
                "xinput": "true",
                "dualshock4": "true",
                "dualsense": "true",
                "hapticFeedback": "true",
                "adaptiveTriggers": "true",
            },
            "network": {
                "crossplay": "false",
                "localPlayers": "1",
                "lanPlayers": "0",
                "onlinePlayers": "0",
                "matchmaking": "false",
                "p2p": "false",
                "dedicatedServers": "false",
            },
            "cloudSaves": {
                "epicGamesLauncher": "true",
                "steam": "true",
            },
            "fetchedAt": sample_ts(),
            "updatedAt": sample_ts(),
        }
    }

    #[test]
    fn numeric_helpers_handle_int_double_and_non_integer_values() {
        assert_eq!(as_integer(&json!(42)), Some(42));
        assert_eq!(as_integer(&json!(1091500.0)), Some(1091500));
        assert_eq!(as_integer(&json!(12.5)), None);
        assert_eq!(as_integer(&json!("42")), None);
        assert_eq!(as_number(&json!(1)), Some(1.0));
        assert_eq!(as_number(&json!(0.85)), Some(0.85));
        assert_eq!(as_number(&Value::Null), None);
    }

    #[test]
    fn steam_app_id_fallback_chain_prefers_compat_then_pcgw_then_gfn() {
        let gfn = json!({ "steamAppIds": [300.0, 301] });
        let pcgw = json!({ "steamAppId": 200 });
        let compat = json!({ "steamAppId": 100 });

        assert_eq!(resolve_steam_app_id(&gfn, &compat, &pcgw), Some(100));
        assert_eq!(resolve_steam_app_id(&gfn, &Value::Null, &pcgw), Some(200));
        assert_eq!(
            resolve_steam_app_id(&gfn, &Value::Null, &Value::Null),
            Some(300)
        );
        assert_eq!(
            resolve_steam_app_id(&json!({ "steamAppIds": [] }), &Value::Null, &Value::Null),
            None
        );
    }

    #[tokio::test]
    async fn full_payload_returns_all_three_sources() {
        let mongo = Arc::new(MockMongo {
            offer: Some(doc! { "id": "offer-1" }),
            gfn: Some(sample_gfn_doc()),
            compat: Some(sample_compat_doc()),
            pcgw: Some(sample_pcgw_doc()),
            ..Default::default()
        });
        let cache = Arc::new(MockCache::default());
        let app = make_app(mongo, cache);

        let resp = app
            .oneshot(req("/v1/offers/offer-1/compatibility"))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = read_json(resp).await;
        let data = &body["data"];

        assert_eq!(data["offerId"], "offer-1");
        assert_eq!(data["steamAppId"], 1091500);

        assert_eq!(data["geforceNow"]["available"], true);
        assert_eq!(data["geforceNow"]["status"], "AVAILABLE");
        assert_eq!(data["geforceNow"]["gfnAppId"], "100493111");
        assert_eq!(data["geforceNow"]["gfnTitle"], "Cyberpunk 2077");
        assert_eq!(data["geforceNow"]["gfnVariantId"], "var-epic-1");
        assert_eq!(data["geforceNow"]["osTypes"], json!(["WINDOWS"]));
        assert_eq!(
            data["geforceNow"]["availableStores"],
            json!(["EPIC", "STEAM", "GOG"])
        );
        assert_eq!(data["geforceNow"]["matchMethod"], "exact_title");
        assert_eq!(data["geforceNow"]["confidence"], 0.98);
        assert!(data["geforceNow"]["lastSeenAt"].is_string());
        assert!(data["geforceNow"]["updatedAt"].is_string());

        assert_eq!(data["protondb"]["tier"], "gold");
        assert_eq!(data["protondb"]["trendingTier"], "platinum");
        assert_eq!(data["protondb"]["bestReportedTier"], "platinum");
        assert_eq!(data["protondb"]["score"], 0.84);
        assert_eq!(data["protondb"]["confidence"], "strong");
        assert_eq!(data["protondb"]["total"], 4200);
        assert!(data["protondb"]["fetchedAt"].is_string());

        assert_eq!(data["steamDeck"]["category"], 3);
        assert_eq!(data["steamDeck"]["categoryLabel"], "verified");
        assert_eq!(data["steamDeck"]["steamosCategory"], 3);
        assert_eq!(data["steamDeck"]["machineCategory"], 3);
        assert_eq!(data["steamDeck"]["frameCategory"], 2);
        assert_eq!(data["steamDeck"]["items"].as_array().unwrap().len(), 2);
        assert_eq!(data["steamDeck"]["items"][0]["displayType"], 4);
        assert!(data["steamDeck"]["fetchedAt"].is_string());

        assert_eq!(data["pcgamingwiki"]["pageId"], 54321);
        assert_eq!(data["pcgamingwiki"]["pageTitle"], "Cyberpunk 2077");
        assert_eq!(
            data["pcgamingwiki"]["pageUrl"],
            "https://www.pcgamingwiki.com/wiki/Cyberpunk_2077"
        );
        assert_eq!(data["pcgamingwiki"]["availableOnEgs"], true);
        assert_eq!(data["pcgamingwiki"]["drm"], json!(["DRM-free"]));
        assert_eq!(data["pcgamingwiki"]["engines"], json!(["REDengine 4"]));
        assert_eq!(data["pcgamingwiki"]["video"]["hdr"], "true");
        assert_eq!(data["pcgamingwiki"]["input"]["dualsense"], "true");
        assert_eq!(data["pcgamingwiki"]["network"]["crossplay"], "false");
        assert_eq!(
            data["pcgamingwiki"]["cloudSaves"]["epicGamesLauncher"],
            "true"
        );
        assert_eq!(data["pcgamingwiki"]["cloudSaves"]["steam"], "true");
        assert!(data["pcgamingwiki"]["fetchedAt"].is_string());
        assert!(data["pcgamingwiki"]["updatedAt"].is_string());
    }

    #[tokio::test]
    async fn offer_with_no_compatibility_records_returns_all_nulls() {
        let mongo = Arc::new(MockMongo {
            offer: Some(doc! { "id": "offer-empty" }),
            ..Default::default()
        });
        let cache = Arc::new(MockCache::default());
        let app = make_app(mongo, cache);

        let resp = app
            .oneshot(req("/v1/offers/offer-empty/compatibility"))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = read_json(resp).await;
        assert_eq!(
            body["data"],
            json!({
                "offerId": "offer-empty",
                "steamAppId": null,
                "geforceNow": null,
                "protondb": null,
                "steamDeck": null,
                "pcgamingwiki": null,
            })
        );
    }

    #[tokio::test]
    async fn partial_records_handle_missing_subdocuments_and_double_ids() {
        let mongo = Arc::new(MockMongo {
            offer: Some(doc! { "id": "offer-partial" }),
            gfn: Some(doc! {
                "offerId": "offer-partial",
                "available": false,
                "status": "MAINTENANCE",
                "gfnAppId": "999",
                "gfnTitle": "Partial Game",
                "matchMethod": "steam_id",
                "confidence": 1_i32,
                "steamAppIds": [777.0_f64],
            }),
            compat: Some(doc! {
                "offerId": "offer-partial",
                "protondb": bson::Bson::Null,
                "steamDeck": {
                    "category": 2.0_f64,
                    "categoryLabel": "playable",
                    "items": [
                        { "displayType": 3.0_f64, "locToken": "#Token1" },
                        "ignored-non-object"
                    ],
                },
            }),
            pcgw: Some(doc! {
                "offerId": "offer-partial",
                "pageId": 888.0_f64,
                "pageTitle": "Partial Game",
                "pageUrl": "https://www.pcgamingwiki.com/wiki/Partial_Game",
                "steamAppId": 555.0_f64,
                "video": { "widescreen": "true" },
            }),
            ..Default::default()
        });
        let cache = Arc::new(MockCache::default());
        let app = make_app(mongo, cache);

        let resp = app
            .oneshot(req("/v1/offers/offer-partial/compatibility"))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let data = read_json(resp).await["data"].clone();

        // Fallback to pcgamingwiki_offers.steamAppId since offer_compatibility lacked steamAppId
        assert_eq!(data["steamAppId"], 555);
        assert_eq!(data["protondb"], Value::Null);
        assert_eq!(data["geforceNow"]["gfnVariantId"], Value::Null);
        assert_eq!(data["geforceNow"]["osTypes"], json!([]));
        assert_eq!(data["geforceNow"]["confidence"], 1.0);
        assert_eq!(data["steamDeck"]["category"], 2);
        assert_eq!(data["steamDeck"]["steamosCategory"], Value::Null);
        assert_eq!(
            data["steamDeck"]["items"],
            json!([{ "displayType": 3, "locToken": "#Token1" }])
        );
        assert_eq!(data["pcgamingwiki"]["pageId"], 888);
        assert_eq!(data["pcgamingwiki"]["availableOnEgs"], false);
        assert_eq!(data["pcgamingwiki"]["video"]["widescreen"], "true");
        assert_eq!(data["pcgamingwiki"]["video"]["hdr"], Value::Null);
        assert_eq!(data["pcgamingwiki"]["input"]["xinput"], Value::Null);
        assert_eq!(data["pcgamingwiki"]["network"]["crossplay"], Value::Null);
        assert_eq!(
            data["pcgamingwiki"]["cloudSaves"]["epicGamesLauncher"],
            Value::Null
        );
    }

    #[tokio::test]
    async fn missing_offer_returns_404() {
        let mongo = Arc::new(MockMongo::default());
        let cache = Arc::new(MockCache::default());
        let app = make_app(mongo, cache);

        let resp = app
            .oneshot(req("/v1/offers/does-not-exist/compatibility"))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        let body = read_json(resp).await;
        assert_eq!(body["code"], "OFFER_NOT_FOUND");
        assert_eq!(body["detail"], "No offer exists with this ID.");
    }

    #[tokio::test]
    async fn invalid_id_and_unknown_query_param_return_400() {
        let mongo = Arc::new(MockMongo {
            offer: Some(doc! { "id": "offer-1" }),
            ..Default::default()
        });
        let cache = Arc::new(MockCache::default());
        let app = make_app(mongo, cache);

        let unknown_query = app
            .clone()
            .oneshot(req("/v1/offers/offer-1/compatibility?foo=bar"))
            .await
            .unwrap();
        assert_eq!(unknown_query.status(), StatusCode::BAD_REQUEST);

        let empty_id = app
            .oneshot(req("/v1/offers/%20%20/compatibility"))
            .await
            .unwrap();
        assert_eq!(empty_id.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn response_is_served_from_cache_on_second_request() {
        let mongo = Arc::new(MockMongo {
            offer: Some(doc! { "id": "offer-1" }),
            gfn: Some(sample_gfn_doc()),
            ..Default::default()
        });
        let cache = Arc::new(MockCache::default());
        let app = make_app(mongo.clone(), cache);

        let first = app
            .clone()
            .oneshot(req("/v1/offers/offer-1/compatibility"))
            .await
            .unwrap();
        assert_eq!(first.status(), StatusCode::OK);
        let first_calls = mongo.find_one_calls.lock().unwrap().len();
        assert_eq!(first_calls, 4);

        let second = app
            .oneshot(req("/v1/offers/offer-1/compatibility"))
            .await
            .unwrap();
        assert_eq!(second.status(), StatusCode::OK);
        assert_eq!(mongo.find_one_calls.lock().unwrap().len(), first_calls);
        assert_eq!(
            read_json(first).await["data"],
            read_json(second).await["data"]
        );
    }

    #[tokio::test]
    async fn mongo_error_propagates_as_500() {
        for failing_collection in [
            "offers",
            "geforce_now_offers",
            "offer_compatibility",
            "pcgamingwiki_offers",
        ] {
            let mongo = Arc::new(MockMongo {
                offer: Some(doc! { "id": "offer-1" }),
                fail_collection: Some(failing_collection),
                ..Default::default()
            });
            let cache = Arc::new(MockCache::default());
            let app = make_app(mongo, cache);

            let resp = app
                .oneshot(req("/v1/offers/offer-1/compatibility"))
                .await
                .unwrap();
            assert_eq!(
                resp.status(),
                StatusCode::INTERNAL_SERVER_ERROR,
                "expected 500 when {failing_collection} fails"
            );
        }
    }
}

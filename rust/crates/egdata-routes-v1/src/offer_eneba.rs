//! Eneba PC key affiliate links for Epic offers (`GET /v1/offers/{id}/eneba`).

use std::collections::BTreeMap;

use axum::{
    extract::{Path, Request, State},
    response::Response,
};
use bson::doc;
use egdata_core::v1::{
    ProblemError, ProblemIssue, bad_request, canonical_country, require_id_param, serialize_value,
};
use serde_json::{Value, json};

use super::{
    RouteGroup,
    helpers::{parse_strict_query_uri, read_response},
    offer_prices, offers,
};
use crate::state::AppState;

const TTL: u64 = 300;

const VALID_PLATFORMS: &[&str] = &[
    "epic",
    "steam",
    "gog",
    "ubisoft",
    "ea",
    "windows",
    "rockstar",
    "battlenet",
    "bethesda",
    "zenimax",
    "other_pc",
];

pub fn route_group(prefix: &str) -> RouteGroup {
    RouteGroup::new(prefix).get("/offers/{id}/eneba", get_offer_eneba)
}

async fn get_offer_eneba(
    State(state): State<AppState>,
    Path(raw_id): Path<String>,
    request: Request,
) -> Response {
    let result = match require_id_param(Some(&raw_id), "id") {
        Ok(id) => load_offer_eneba(&state, request.uri(), &id).await,
        Err(error) => Err(error),
    };
    read_response(&request, result)
}

fn parse_platform(raw: Option<&str>) -> Result<Option<String>, ProblemError> {
    let Some(raw_value) = raw else {
        return Ok(None);
    };
    let normalized = raw_value.trim().to_ascii_lowercase();
    if VALID_PLATFORMS.contains(&normalized.as_str()) {
        return Ok(Some(normalized));
    }
    Err(bad_request(
        "INVALID_PLATFORM",
        format!("Unknown Eneba PC platform '{raw_value}'."),
        Some(vec![ProblemIssue {
            pointer: Some("/platform".into()),
            parameter: Some("platform".into()),
            code: "INVALID_VALUE".into(),
            message: format!(
                "Invalid platform '{raw_value}'. Expected one of: {}.",
                VALID_PLATFORMS.join(", ")
            ),
        }]),
    ))
}

fn eneba_link_locale(raw: Option<&str>) -> Option<&'static str> {
    let raw = raw?.trim();
    if raw.is_empty() {
        return None;
    }
    let normalized = raw.to_ascii_lowercase().replace('_', "-");
    if matches!(
        normalized.as_str(),
        "latam"
            | "es-419"
            | "es-mx"
            | "es-ar"
            | "es-co"
            | "es-cl"
            | "es-pe"
            | "es-uy"
            | "es-cr"
            | "es-ec"
            | "es-bo"
            | "es-py"
            | "es-ve"
            | "es-gt"
            | "es-hn"
            | "es-ni"
            | "es-pa"
            | "es-sv"
            | "es-do"
            | "es-pr"
            | "es-cu"
    ) {
        return Some("latam");
    }
    if matches!(normalized.as_str(), "us" | "en-us") {
        return Some("us");
    }
    let primary = normalized.split('-').next().unwrap_or("");
    match primary {
        "es" => Some("es"),
        "pt" => Some("pt"),
        "de" => Some("de"),
        "pl" => Some("pl"),
        "lt" => Some("lt"),
        "fr" => Some("fr"),
        "ro" => Some("ro"),
        "sv" => Some("sv"),
        "it" => Some("it"),
        _ => None,
    }
}

fn platform_priority(platform: &str) -> usize {
    VALID_PLATFORMS
        .iter()
        .position(|&candidate| candidate == platform)
        .unwrap_or(VALID_PLATFORMS.len())
}

fn is_activatable(product: &Value, country_code: &str) -> bool {
    product
        .get("activatableCountries")
        .and_then(Value::as_array)
        .is_some_and(|countries| {
            countries.iter().any(|entry| {
                entry
                    .as_str()
                    .is_some_and(|code| code == "*" || code.eq_ignore_ascii_case(country_code))
            })
        })
}

fn build_eneba_url(slug: &str, link_locale: Option<&str>, af_id: Option<&str>) -> String {
    let clean_slug = slug.trim().trim_start_matches('/');
    let locale_segment = link_locale
        .map(|locale| format!("{locale}/"))
        .unwrap_or_default();
    let base = format!("https://www.eneba.com/{locale_segment}{clean_slug}");
    match af_id.map(str::trim).filter(|id| !id.is_empty()) {
        Some(id) => format!("{base}?af_id={}", urlencoding::encode(id)),
        None => base,
    }
}

async fn load_offer_eneba(
    state: &AppState,
    uri: &axum::http::Uri,
    id: &str,
) -> Result<(Value, Value), ProblemError> {
    let query = parse_strict_query_uri(uri, &["country", "locale", "platform"])?;
    let country = canonical_country(query.get("country").map(String::as_str))?;
    let platform = parse_platform(query.get("platform").map(String::as_str))?;
    let link_locale = eneba_link_locale(query.get("locale").map(String::as_str));
    let af_id = state
        .config
        .eneba_affiliate_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let affiliate_configured = af_id.is_some();

    let cache_parts = BTreeMap::from([
        ("id", json!(id)),
        ("country", json!(country)),
        ("locale", json!(link_locale)),
        ("platform", json!(platform)),
        ("affiliateConfigured", json!(affiliate_configured)),
    ]);

    let data = offers::cached(state, "offer-details.eneba", cache_parts, TTL, || async {
        offer_prices::require(state, id, Some(doc! { "id": 1 })).await?;
        let link_doc = offer_prices::one(
            state,
            "eneba_offer_links",
            doc! { "offerId": id, "status": "approved" },
            None,
        )
        .await?;

        Ok(build_payload(
            id,
            &country,
            platform.as_deref(),
            link_locale,
            af_id.as_deref(),
            &link_doc,
        ))
    })
    .await?;

    let count = data["offers"].as_array().map_or(0, Vec::len);
    let meta = json!({
        "count": count,
        "country": country,
        "affiliateConfigured": affiliate_configured,
    });
    Ok((data, meta))
}

fn build_payload(
    offer_id: &str,
    country: &str,
    platform_filter: Option<&str>,
    link_locale: Option<&str>,
    af_id: Option<&str>,
    link_doc: &Value,
) -> Value {
    if link_doc.is_null() {
        return json!({
            "offerId": offer_id,
            "available": false,
            "country": country,
            "edition": Value::Null,
            "matchMethod": Value::Null,
            "confidence": Value::Null,
            "availablePlatforms": [],
            "lowestPriceEur": Value::Null,
            "bestOffer": Value::Null,
            "offers": [],
            "updatedAt": Value::Null,
        });
    }

    let raw_products = link_doc
        .get("matchedProducts")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();

    let mut filtered: Vec<Value> = raw_products
        .iter()
        .filter(|product| {
            let matches_platform = platform_filter.is_none_or(|expected| {
                product
                    .get("platform")
                    .and_then(Value::as_str)
                    .is_some_and(|actual| actual == expected)
            });
            matches_platform && is_activatable(product, country)
        })
        .map(|product| {
            let mut item = serialize_value(product);
            let slug = product.get("slug").and_then(Value::as_str).unwrap_or("");
            if let Some(obj) = item.as_object_mut() {
                obj.insert(
                    "url".into(),
                    Value::String(build_eneba_url(slug, link_locale, af_id)),
                );
            }
            item
        })
        .collect();

    filtered.sort_by(|a, b| {
        let prio_a = platform_priority(a.get("platform").and_then(Value::as_str).unwrap_or(""));
        let prio_b = platform_priority(b.get("platform").and_then(Value::as_str).unwrap_or(""));
        prio_a
            .cmp(&prio_b)
            .then_with(|| {
                let price_a = a
                    .get("priceAmount")
                    .and_then(Value::as_f64)
                    .unwrap_or(f64::INFINITY);
                let price_b = b
                    .get("priceAmount")
                    .and_then(Value::as_f64)
                    .unwrap_or(f64::INFINITY);
                price_a.total_cmp(&price_b)
            })
            .then_with(|| {
                let slug_a = a.get("slug").and_then(Value::as_str).unwrap_or("");
                let slug_b = b.get("slug").and_then(Value::as_str).unwrap_or("");
                slug_a.cmp(slug_b)
            })
    });

    let mut available_platforms: Vec<String> = Vec::new();
    let mut lowest_price_eur: Option<f64> = None;
    for item in &filtered {
        if let Some(plat) = item.get("platform").and_then(Value::as_str)
            && !available_platforms.iter().any(|existing| existing == plat)
        {
            available_platforms.push(plat.to_owned());
        }
        if let Some(price) = item.get("priceAmount").and_then(Value::as_f64) {
            lowest_price_eur = Some(match lowest_price_eur {
                Some(current) => current.min(price),
                None => price,
            });
        }
    }

    let best_offer = filtered.first().cloned().unwrap_or(Value::Null);
    let available = !filtered.is_empty();
    let updated_at = link_doc
        .get("updatedAt")
        .map(serialize_value)
        .unwrap_or(Value::Null);

    json!({
        "offerId": offer_id,
        "available": available,
        "country": country,
        "edition": link_doc.get("edition").cloned().unwrap_or(Value::Null),
        "matchMethod": link_doc.get("matchMethod").cloned().unwrap_or(Value::Null),
        "confidence": link_doc.get("confidence").cloned().unwrap_or(Value::Null),
        "availablePlatforms": available_platforms,
        "lowestPriceEur": lowest_price_eur,
        "bestOffer": best_offer,
        "offers": filtered,
        "updatedAt": updated_at,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{state::ApiConfig, test_support::test_app_state};
    use async_trait::async_trait;
    use axum::{body::Body, http::StatusCode};
    use bson::Document;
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
        eneba_link: Option<Document>,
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
                "eneba_offer_links" => Ok(self.eneba_link.clone()),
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

    fn make_app(mongo: Arc<MockMongo>, cache: Arc<MockCache>, af_id: Option<&str>) -> axum::Router {
        let mut cfg = ApiConfig::default();
        if let Some(id) = af_id {
            cfg.eneba_affiliate_id = Some(id.to_owned());
        }
        let mut state = test_app_state(cfg);
        state.mongo = mongo;
        state.cache = cache;
        crate::routes().router.with_state(state)
    }

    fn req(uri: &str) -> Request {
        Request::get(uri)
            .header("x-egdata-key-id", "key_test")
            .header("x-egdata-key-tier", "free")
            .header("x-request-id", "req_eneba_test")
            .body(Body::empty())
            .unwrap()
    }

    async fn read_json(resp: Response) -> Value {
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    fn sample_link_doc() -> Document {
        doc! {
            "offerId": "offer-1",
            "namespace": "ns-1",
            "offerTitle": "Alan Wake 2",
            "edition": "standard",
            "matchMethod": "exact_publisher",
            "confidence": 1.0_f64,
            "status": "approved",
            "matchedProducts": [
                {
                    "slug": "steam-alan-wake-2-europe",
                    "title": "Alan Wake 2 Steam Key EUROPE",
                    "platform": "steam",
                    "platformLabel": "Steam",
                    "region": "europe",
                    "activatableCountries": ["ES", "DE", "FR"],
                    "priceAmount": 19.99_f64,
                    "priceCurrency": "EUR",
                    "imageLink": "https://img/steam.jpg",
                    "link": "https://www.eneba.com/steam-alan-wake-2-europe",
                    "edition": "standard",
                },
                {
                    "slug": "epic-games-alan-wake-2-global",
                    "title": "Alan Wake 2 Epic Games Key GLOBAL",
                    "platform": "epic",
                    "platformLabel": "Epic Games",
                    "region": "global",
                    "activatableCountries": ["*"],
                    "priceAmount": 24.99_f64,
                    "priceCurrency": "EUR",
                    "imageLink": "https://img/epic.jpg",
                    "link": "https://www.eneba.com/epic-games-alan-wake-2-global",
                    "edition": "standard",
                },
                {
                    "slug": "steam-alan-wake-2-us",
                    "title": "Alan Wake 2 Steam Key UNITED STATES",
                    "platform": "steam",
                    "platformLabel": "Steam",
                    "region": "united_states",
                    "activatableCountries": ["US"],
                    "priceAmount": 18.50_f64,
                    "priceCurrency": "EUR",
                    "imageLink": "https://img/us.jpg",
                    "link": "https://www.eneba.com/steam-alan-wake-2-us",
                    "edition": "standard",
                },
            ],
            "updatedAt": bson::DateTime::from_millis(1_765_274_400_000),
        }
    }

    #[tokio::test]
    async fn returns_filtered_sorted_offers_with_affiliate_urls_and_caches_responses() {
        let mongo = Arc::new(MockMongo {
            offer: Some(doc! { "id": "offer-1" }),
            eneba_link: Some(sample_link_doc()),
            ..Default::default()
        });
        let cache = Arc::new(MockCache::default());
        let app = make_app(mongo.clone(), cache, Some("egdata ref"));

        // Filtered by country=ES and locale=es-ES -> keeps global epic + europe steam (excludes US)
        let resp = app
            .clone()
            .oneshot(req("/v1/offers/offer-1/eneba?country=es&locale=es-ES"))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = read_json(resp).await;
        assert_eq!(body["data"]["available"], true);
        assert_eq!(body["data"]["country"], "ES");
        assert_eq!(body["data"]["availablePlatforms"], json!(["epic", "steam"]));
        assert_eq!(body["data"]["lowestPriceEur"], 19.99);
        assert_eq!(
            body["data"]["bestOffer"]["slug"],
            "epic-games-alan-wake-2-global"
        );
        assert_eq!(
            body["data"]["bestOffer"]["url"],
            "https://www.eneba.com/es/epic-games-alan-wake-2-global?af_id=egdata%20ref"
        );
        assert_eq!(body["meta"]["count"], 2);
        assert_eq!(body["meta"]["affiliateConfigured"], true);
        assert_eq!(mongo.find_one_calls.lock().unwrap().len(), 2);

        // Cache hit avoids second Mongo lookup
        let hit = app
            .clone()
            .oneshot(req("/v1/offers/offer-1/eneba?country=ES&locale=es"))
            .await
            .unwrap();
        assert_eq!(hit.status(), StatusCode::OK);
        assert_eq!(mongo.find_one_calls.lock().unwrap().len(), 2);

        // Platform filter + LATAM locale
        let steam_only = app
            .clone()
            .oneshot(req(
                "/v1/offers/offer-1/eneba?country=US&locale=es-MX&platform=steam",
            ))
            .await
            .unwrap();
        assert_eq!(steam_only.status(), StatusCode::OK);
        let steam_body = read_json(steam_only).await;
        assert_eq!(steam_body["data"]["availablePlatforms"], json!(["steam"]));
        assert_eq!(steam_body["data"]["lowestPriceEur"], 18.5);
        assert_eq!(
            steam_body["data"]["bestOffer"]["url"],
            "https://www.eneba.com/latam/steam-alan-wake-2-us?af_id=egdata%20ref"
        );
    }

    #[tokio::test]
    async fn defaults_country_to_us_handles_unconfigured_affiliate_and_empty_matches() {
        let mongo = Arc::new(MockMongo {
            offer: Some(doc! { "id": "offer-1" }),
            eneba_link: Some(sample_link_doc()),
            ..Default::default()
        });
        let app = make_app(mongo, Arc::new(MockCache::default()), None);

        // Without country or affiliate ID -> defaults to US (excludes europe-only SKU), clean URLs
        let us_default_resp = app
            .clone()
            .oneshot(req("/v1/offers/offer-1/eneba"))
            .await
            .unwrap();
        assert_eq!(us_default_resp.status(), StatusCode::OK);
        let us_default_body = read_json(us_default_resp).await;
        assert_eq!(us_default_body["data"]["country"], "US");
        assert_eq!(us_default_body["meta"]["country"], "US");
        assert_eq!(us_default_body["meta"]["count"], 2);
        assert_eq!(us_default_body["data"]["lowestPriceEur"], 18.5);
        assert_eq!(us_default_body["meta"]["affiliateConfigured"], false);
        assert_eq!(
            us_default_body["data"]["bestOffer"]["url"],
            "https://www.eneba.com/epic-games-alan-wake-2-global"
        );

        // Country with no activatable keys for platform=windows -> 200 available=false
        let none_resp = app
            .oneshot(req("/v1/offers/offer-1/eneba?country=JP&platform=windows"))
            .await
            .unwrap();
        assert_eq!(none_resp.status(), StatusCode::OK);
        let none_body = read_json(none_resp).await;
        assert_eq!(none_body["data"]["available"], false);
        assert_eq!(none_body["data"]["country"], "JP");
        assert!(none_body["data"]["bestOffer"].is_null());
        assert_eq!(none_body["data"]["offers"], json!([]));
        assert_eq!(none_body["meta"]["count"], 0);

        // Existing offer without approved eneba_offer_links doc -> 200 available=false, country=US
        let unmatched_app = make_app(
            Arc::new(MockMongo {
                offer: Some(doc! { "id": "offer-unmatched" }),
                eneba_link: None,
                ..Default::default()
            }),
            Arc::new(MockCache::default()),
            None,
        );
        let unmatched_resp = unmatched_app
            .oneshot(req("/v1/offers/offer-unmatched/eneba"))
            .await
            .unwrap();
        assert_eq!(unmatched_resp.status(), StatusCode::OK);
        let unmatched_body = read_json(unmatched_resp).await;
        assert_eq!(unmatched_body["data"]["available"], false);
        assert_eq!(unmatched_body["data"]["country"], "US");
        assert_eq!(unmatched_body["meta"]["country"], "US");
        assert!(unmatched_body["data"]["edition"].is_null());
        assert_eq!(unmatched_body["meta"]["count"], 0);
    }

    #[tokio::test]
    async fn validates_inputs_handles_missing_offer_and_propagates_mongo_errors() {
        let missing_app = make_app(
            Arc::new(MockMongo::default()),
            Arc::new(MockCache::default()),
            None,
        );
        let missing = missing_app
            .clone()
            .oneshot(req("/v1/offers/does-not-exist/eneba"))
            .await
            .unwrap();
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);
        assert_eq!(read_json(missing).await["code"], "OFFER_NOT_FOUND");

        let bad_id = missing_app
            .clone()
            .oneshot(req("/v1/offers/%20/eneba"))
            .await
            .unwrap();
        assert_eq!(bad_id.status(), StatusCode::BAD_REQUEST);

        let extra_param = missing_app
            .clone()
            .oneshot(req("/v1/offers/offer-1/eneba?extra=1"))
            .await
            .unwrap();
        assert_eq!(extra_param.status(), StatusCode::BAD_REQUEST);

        let bad_country = missing_app
            .clone()
            .oneshot(req("/v1/offers/offer-1/eneba?country=ZZ"))
            .await
            .unwrap();
        assert_eq!(bad_country.status(), StatusCode::BAD_REQUEST);
        assert_eq!(read_json(bad_country).await["code"], "INVALID_COUNTRY");

        let bad_platform = missing_app
            .oneshot(req("/v1/offers/offer-1/eneba?platform=xbox"))
            .await
            .unwrap();
        assert_eq!(bad_platform.status(), StatusCode::BAD_REQUEST);
        assert_eq!(read_json(bad_platform).await["code"], "INVALID_PLATFORM");

        let db_err_offers = make_app(
            Arc::new(MockMongo {
                fail_collection: Some("offers"),
                ..Default::default()
            }),
            Arc::new(MockCache::default()),
            None,
        );
        assert_eq!(
            db_err_offers
                .oneshot(req("/v1/offers/offer-1/eneba"))
                .await
                .unwrap()
                .status(),
            StatusCode::INTERNAL_SERVER_ERROR
        );

        let db_err_links = make_app(
            Arc::new(MockMongo {
                offer: Some(doc! { "id": "offer-1" }),
                fail_collection: Some("eneba_offer_links"),
                ..Default::default()
            }),
            Arc::new(MockCache::default()),
            None,
        );
        assert_eq!(
            db_err_links
                .oneshot(req("/v1/offers/offer-1/eneba"))
                .await
                .unwrap()
                .status(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
    }

    #[test]
    fn maps_supported_eneba_link_locales() {
        for (input, expected) in [
            (None, None),
            (Some("   "), None),
            (Some("en"), None),
            (Some("ja-JP"), None),
            (Some("en-US"), Some("us")),
            (Some("us"), Some("us")),
            (Some("es"), Some("es")),
            (Some("es_ES"), Some("es")),
            (Some("es-419"), Some("latam")),
            (Some("es-MX"), Some("latam")),
            (Some("pt-BR"), Some("pt")),
            (Some("de-DE"), Some("de")),
            (Some("pl"), Some("pl")),
            (Some("lt"), Some("lt")),
            (Some("fr-FR"), Some("fr")),
            (Some("ro"), Some("ro")),
            (Some("sv-SE"), Some("sv")),
            (Some("it-IT"), Some("it")),
        ] {
            assert_eq!(eneba_link_locale(input), expected, "input={input:?}");
        }
    }
}

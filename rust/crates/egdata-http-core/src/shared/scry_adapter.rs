//! Adapters translating `/v1` search, hardware, free-games, and changelog requests/responses
//! to Scry and performing asynchronous shadow comparison when `SEARCH_BACKEND=shadow`.

use std::collections::{BTreeMap, HashSet};
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use egdata_core::hardware::{
    CompatibilityMode, HardwareCapabilities, RequirementTier,
};
use serde_json::{Map, Value, json};

use crate::state::SearchBackend;

/// Returns a distinct Redis cache namespace for Scry primary reads/writes while
/// keeping OpenSearch and Shadow keys unchanged.
pub fn backend_cache_namespace(base: &str, backend: SearchBackend) -> String {
    if backend == SearchBackend::Scry {
        format!("scry.{base}")
    } else {
        base.to_owned()
    }
}

pub fn require_scry_hits(resp: &Value) -> Option<&Vec<Value>> {
    resp.get("hits").and_then(Value::as_array)
}

pub fn require_scry_facets(resp: &Value) -> Option<&Value> {
    resp.get("facets").filter(|v| v.is_object())
}

pub fn require_scry_next_cursor_array(
    resp: &Value,
    has_more: bool,
) -> Result<Option<&Vec<Value>>, &'static str> {
    if !has_more {
        return Ok(None);
    }
    resp.get("nextSearchAfter")
        .and_then(Value::as_array)
        .filter(|arr| !arr.is_empty())
        .map(Some)
        .ok_or("missing nextSearchAfter")
}

static SHADOW_PRNG_STATE: AtomicU64 = AtomicU64::new(0x9E37_79B9_7F4A_7C15);

/// Fast lock-free sampler returning `true` with probability `rate` in `[0.0, 1.0]`.
pub fn should_sample_shadow(rate: f64) -> bool {
    if !rate.is_finite() || rate <= 0.0 {
        return false;
    }
    if rate >= 1.0 {
        return true;
    }
    let prev = SHADOW_PRNG_STATE.fetch_add(1, Ordering::Relaxed);
    let mixed = prev
        .wrapping_mul(6_364_136_223_846_793_005)
        .wrapping_add(1_442_695_040_888_963_407);
    let unit = ((mixed >> 11) as f64) / ((1_u64 << 53) as f64);
    unit < rate
}

#[derive(Debug, Clone, Default)]
pub struct ShadowSummary {
    pub total: Option<u64>,
    pub took_ms: u64,
    pub top_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ShadowComparisonMetrics {
    pub os_total: Option<u64>,
    pub scry_total: Option<u64>,
    pub top_10_jaccard: f64,
    pub exact_top_n_order: bool,
    pub os_took_ms: u64,
    pub scry_took_ms: u64,
}

pub fn extract_top_ids_from_hits(hits: &[Value], max: usize) -> Vec<String> {
    hits.iter()
        .take(max)
        .filter_map(|hit| {
            hit.get("id")
                .or_else(|| hit.get("_id"))
                .or_else(|| hit.pointer("/_source/id"))
                .or_else(|| hit.pointer("/offer/id"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        })
        .collect()
}

pub fn extract_scry_total(resp: &Value) -> Option<u64> {
    resp.get("total")
        .and_then(Value::as_u64)
        .or_else(|| resp.get("count").and_then(Value::as_u64))
}

pub fn extract_scry_took_ms(resp: &Value) -> u64 {
    resp.get("tookMs").and_then(Value::as_u64).unwrap_or(0)
}

pub fn extract_scry_top_ids(resp: &Value, max: usize) -> Vec<String> {
    resp.get("hits")
        .and_then(Value::as_array)
        .map(|hits| extract_top_ids_from_hits(hits, max))
        .unwrap_or_default()
}

pub fn compute_shadow_metrics(os: &ShadowSummary, scry_resp: &Value) -> ShadowComparisonMetrics {
    let os_ids: Vec<&str> = os.top_ids.iter().take(10).map(String::as_str).collect();
    let scry_owned = extract_scry_top_ids(scry_resp, 10);
    let scry_ids: Vec<&str> = scry_owned.iter().map(String::as_str).collect();

    let os_set: HashSet<&str> = os_ids.iter().copied().collect();
    let scry_set: HashSet<&str> = scry_ids.iter().copied().collect();
    let union_len = os_set.union(&scry_set).count();
    let top_10_jaccard = if union_len == 0 {
        1.0
    } else {
        (os_set.intersection(&scry_set).count() as f64) / (union_len as f64)
    };

    ShadowComparisonMetrics {
        os_total: os.total,
        scry_total: extract_scry_total(scry_resp),
        top_10_jaccard,
        exact_top_n_order: os_ids == scry_ids,
        os_took_ms: os.took_ms,
        scry_took_ms: extract_scry_took_ms(scry_resp),
    }
}

/// Fires a non-blocking shadow Scry request bounded by `timeout_ms` and logs parity metrics.
pub fn spawn_shadow_compare<F>(
    route: &'static str,
    sample_rate: f64,
    timeout_ms: u64,
    os_summary: ShadowSummary,
    fut: F,
) where
    F: Future<Output = Result<Value, egdata_core::error::CoreError>> + Send + 'static,
{
    if !should_sample_shadow(sample_rate) {
        return;
    }
    let timeout = Duration::from_millis(timeout_ms.max(1));
    tokio::spawn(async move {
        match tokio::time::timeout(timeout, fut).await {
            Ok(Ok(scry_resp)) => {
                let metrics = compute_shadow_metrics(&os_summary, &scry_resp);
                tracing::info!(
                    target: "scry_shadow",
                    route,
                    os_total = metrics.os_total,
                    scry_total = metrics.scry_total,
                    top_10_jaccard = metrics.top_10_jaccard,
                    exact_top_n_order = metrics.exact_top_n_order,
                    os_took_ms = metrics.os_took_ms,
                    scry_took_ms = metrics.scry_took_ms,
                    "scry shadow comparison"
                );
            }
            Ok(Err(err)) => {
                tracing::warn!(
                    target: "scry_shadow",
                    route,
                    error = %err,
                    "scry shadow request failed"
                );
            }
            Err(_) => {
                tracing::warn!(
                    target: "scry_shadow",
                    route,
                    timeout_ms = timeout.as_millis() as u64,
                    "scry shadow request timed out"
                );
            }
        }
    });
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FacetShadowMetrics {
    pub facets_match: bool,
    pub mismatched_sections: Vec<&'static str>,
    pub os_took_ms: u64,
    pub scry_took_ms: u64,
}

fn normalized_bucket_counts(section: &Value) -> BTreeMap<String, u64> {
    let mut counts = BTreeMap::new();
    let Some(buckets) = section.get("buckets").and_then(Value::as_array) else {
        return counts;
    };
    for bucket in buckets {
        let Some(key) = bucket.get("key").and_then(Value::as_str) else {
            continue;
        };
        let count = bucket
            .get("doc_count")
            .or_else(|| bucket.get("docCount"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        counts.insert(key.to_owned(), count);
    }
    counts
}

pub fn compute_facet_shadow_metrics(
    os_facets: &Value,
    scry_resp: &Value,
    os_took_ms: u64,
) -> FacetShadowMetrics {
    let scry_os = scry_resp
        .get("facets")
        .map(scry_facets_to_opensearch)
        .unwrap_or_else(|| json!({}));
    let mut mismatched = Vec::new();
    for field in [
        "offerType",
        "technologies",
        "tags",
        "developer",
        "publisher",
        "seller",
    ] {
        let os_has = os_facets.get(field).is_some();
        let scry_has = scry_os.get(field).is_some();
        if !os_has && !scry_has {
            continue;
        }
        let os_counts = os_facets
            .get(field)
            .map(normalized_bucket_counts)
            .unwrap_or_default();
        let scry_counts = scry_os
            .get(field)
            .map(normalized_bucket_counts)
            .unwrap_or_default();
        if os_counts != scry_counts {
            mismatched.push(field);
        }
    }
    FacetShadowMetrics {
        facets_match: mismatched.is_empty(),
        mismatched_sections: mismatched,
        os_took_ms,
        scry_took_ms: extract_scry_took_ms(scry_resp),
    }
}

/// Fires a non-blocking shadow Scry facet comparison and logs bucket parity.
pub fn spawn_shadow_facets_compare<F>(
    route: &'static str,
    sample_rate: f64,
    timeout_ms: u64,
    os_took_ms: u64,
    os_facets: Value,
    fut: F,
) where
    F: Future<Output = Result<Value, egdata_core::error::CoreError>> + Send + 'static,
{
    if !should_sample_shadow(sample_rate) {
        return;
    }
    let timeout = Duration::from_millis(timeout_ms.max(1));
    tokio::spawn(async move {
        match tokio::time::timeout(timeout, fut).await {
            Ok(Ok(scry_resp)) => {
                let metrics = compute_facet_shadow_metrics(&os_facets, &scry_resp, os_took_ms);
                tracing::info!(
                    target: "scry_shadow",
                    route,
                    facets_match = metrics.facets_match,
                    mismatched_sections = ?metrics.mismatched_sections,
                    os_took_ms = metrics.os_took_ms,
                    scry_took_ms = metrics.scry_took_ms,
                    "scry shadow facet comparison"
                );
            }
            Ok(Err(err)) => {
                tracing::warn!(
                    target: "scry_shadow",
                    route,
                    error = %err,
                    "scry shadow facet request failed"
                );
            }
            Err(_) => {
                tracing::warn!(
                    target: "scry_shadow",
                    route,
                    timeout_ms = timeout.as_millis() as u64,
                    "scry shadow facet request timed out"
                );
            }
        }
    });
}

/// Translates Scry's `FacetResults` JSON into OpenSearch's `{ buckets: [{ key, doc_count }] }` + `priceStats`.
pub fn scry_facets_to_opensearch(facets: &Value) -> Value {
    let Some(obj) = facets.as_object() else {
        return json!({});
    };
    let mut out = Map::new();
    for field in [
        "offerType",
        "technologies",
        "tags",
        "developer",
        "publisher",
        "seller",
    ] {
        if let Some(Value::Array(items)) = obj.get(field) {
            let buckets: Vec<Value> = items
                .iter()
                .filter_map(|item| {
                    let key = item.get("key")?.as_str()?;
                    let count = item
                        .get("docCount")
                        .or_else(|| item.get("doc_count"))
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    Some(json!({ "key": key, "doc_count": count }))
                })
                .collect();
            out.insert(field.to_owned(), json!({ "buckets": buckets }));
        }
    }
    if let Some(stats) = obj.get("priceStats").filter(|v| !v.is_null()) {
        out.insert("priceStats".to_owned(), stats.clone());
    }
    Value::Object(out)
}

/// Returns true if a decoded cursor tuple matches Scry's 4-element changelog format
/// `[timestampMs, contextId, contextType, id]`.
pub fn is_scry_changelog_cursor_tuple(tuple: &[Value]) -> bool {
    tuple.len() == 4
        && tuple[0].as_i64().is_some()
        && tuple[1].is_string()
        && tuple[2].is_string()
        && tuple[3].is_string()
}

/// Converts Scry `ChangelogCursor { timestamp, contextId, contextType, id }` into a 4-tuple
/// `[timestamp, contextId, contextType, id]` compatible with `encode_cursor_with_filter_order`.
pub fn scry_changelog_cursor_to_tuple(cursor: &Value) -> Option<Vec<Value>> {
    let obj = cursor.as_object()?;
    let ts = obj.get("timestamp")?.as_i64()?;
    let context_id = obj
        .get("contextId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let context_type = obj
        .get("contextType")
        .and_then(Value::as_str)
        .unwrap_or("");
    let id = obj.get("id").and_then(Value::as_str).unwrap_or("");
    Some(vec![
        json!(ts),
        json!(context_id),
        json!(context_type),
        json!(id),
    ])
}

fn parse_timestamp_ms(value: &Value) -> Option<i64> {
    if let Some(ms) = value.as_i64() {
        return Some(ms);
    }
    if let Some(ms) = value.as_f64().filter(|n| n.is_finite()) {
        return Some(ms as i64);
    }
    if let Some(s) = value.as_str() {
        if let Ok(ms) = s.parse::<i64>() {
            return Some(ms);
        }
        if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(s) {
            return Some(dt.timestamp_millis());
        }
    }
    None
}

/// Converts a decoded changelog cursor tuple into Scry's `ChangelogCursor` object.
pub fn tuple_to_scry_changelog_cursor(tuple: &[Value]) -> Option<Value> {
    let ts = tuple.first().and_then(parse_timestamp_ms)?;
    if tuple.len() >= 4 {
        Some(json!({
            "timestamp": ts,
            "contextId": tuple[1].as_str().unwrap_or(""),
            "contextType": tuple[2].as_str().unwrap_or(""),
            "id": tuple[3].as_str().unwrap_or(""),
        }))
    } else if tuple.len() == 3 {
        Some(json!({
            "timestamp": ts,
            "contextId": tuple[1].as_str().unwrap_or(""),
            "contextType": tuple[2].as_str().unwrap_or(""),
            "id": "",
        }))
    } else {
        Some(json!({
            "timestamp": ts,
            "contextId": "",
            "contextType": "",
            "id": tuple.get(1).and_then(Value::as_str).unwrap_or(""),
        }))
    }
}

#[allow(clippy::too_many_arguments)]
pub fn build_offer_search_request(
    normalized: &Map<String, Value>,
    sort_by: Option<&str>,
    sort_dir: &str,
    facets: &str,
    fields: &str,
    region: &str,
    locale: &str,
    limit: u32,
    search_after: Option<&[Value]>,
    now_ms: i64,
) -> Value {
    let mut req = Map::new();
    for key in [
        "title",
        "offerType",
        "seller",
        "developerDisplayName",
        "publisherDisplayName",
        "refundType",
    ] {
        if let Some(v) = normalized.get(key).and_then(Value::as_str) {
            req.insert(key.to_owned(), json!(v));
        }
    }
    for key in ["tags", "categories", "customAttributes", "technologies"] {
        if let Some(arr) = normalized.get(key).and_then(Value::as_array)
            && !arr.is_empty()
        {
            req.insert(key.to_owned(), Value::Array(arr.clone()));
        }
    }
    for key in [
        "isCodeRedemptionOnly",
        "excludeBlockchain",
        "onSale",
        "pastGiveaways",
        "isLowestPrice",
        "isLowestPriceEver",
    ] {
        if let Some(b) = normalized.get(key).and_then(Value::as_bool) {
            req.insert(key.to_owned(), json!(b));
        }
    }
    if let Some(price) = normalized.get("price").filter(|v| v.is_object()) {
        req.insert("price".to_owned(), price.clone());
    }
    if let Some(sort) = sort_by.filter(|s| !s.is_empty()) {
        req.insert("sortBy".to_owned(), json!(sort));
    }
    req.insert("sortDir".to_owned(), json!(sort_dir));
    req.insert("facets".to_owned(), json!(facets));
    req.insert("fields".to_owned(), json!(fields));
    req.insert("region".to_owned(), json!(region));
    req.insert("locale".to_owned(), json!(locale));
    req.insert("limit".to_owned(), json!(limit));
    req.insert("nowMs".to_owned(), json!(now_ms));
    if let Some(after) = search_after {
        req.insert("searchAfter".to_owned(), json!(after));
    }
    Value::Object(req)
}

pub fn build_facet_search_request(
    normalized: &Map<String, Value>,
    sort_by: Option<&str>,
    sort_dir: &str,
    sections: &[String],
    region: &str,
    locale: &str,
    now_ms: i64,
) -> Value {
    let mut base = build_offer_search_request(
        normalized,
        sort_by,
        sort_dir,
        "full",
        "full",
        region,
        locale,
        20,
        None,
        now_ms,
    );
    if let Some(obj) = base.as_object_mut() {
        obj.insert("sections".to_owned(), json!(sections));
    }
    base
}

pub fn hardware_caps_to_json(caps: &HardwareCapabilities) -> Value {
    json!({
        "hardwareId": caps.hardware_id,
        "kind": caps.kind,
        "name": caps.name,
        "platform": caps.platform.as_str(),
        "gpuScore": caps.gpu_score.as_ref().map(|s| json!({
            "methodVersion": s.method_version,
            "point": s.point,
            "lower": s.lower,
            "upper": s.upper,
        })),
        "cpuScore": caps.cpu_score.as_ref().map(|s| json!({
            "methodVersion": s.method_version,
            "point": s.point,
            "lower": s.lower,
            "upper": s.upper,
        })),
        "vramBytes": caps.vram_bytes,
        "isUnifiedMemory": caps.is_unified_memory,
        "maxDirectxVersion": caps.max_directx_version,
        "maxDirectxFeatureLevel": caps.max_directx_feature_level,
        "maxVulkanVersion": caps.max_vulkan_version,
        "maxMetalVersion": caps.max_metal_version,
        "maxOpenglVersion": caps.max_opengl_version,
    })
}

#[allow(clippy::too_many_arguments)]
pub fn build_hardware_search_request(
    caps: &HardwareCapabilities,
    tier: RequirementTier,
    mode: CompatibilityMode,
    include_generic: bool,
    offer_types: Option<&[String]>,
    title: Option<&str>,
    sort_by: &str,
    region: &str,
    locale: &str,
    limit: u32,
    search_after: Option<&[Value]>,
) -> Value {
    let mut req = Map::new();
    req.insert("hardware".to_owned(), hardware_caps_to_json(caps));
    req.insert("tier".to_owned(), json!(tier.as_str()));
    req.insert("mode".to_owned(), json!(mode.as_str()));
    req.insert("includeGeneric".to_owned(), json!(include_generic));
    if let Some(types) = offer_types {
        let non_empty: Vec<&str> = types
            .iter()
            .map(String::as_str)
            .filter(|s| !s.is_empty())
            .collect();
        if !non_empty.is_empty() {
            req.insert("offerTypes".to_owned(), json!(non_empty));
            if non_empty.len() == 1 {
                req.insert("offerType".to_owned(), json!(non_empty[0]));
            }
        }
    }
    if let Some(t) = title.filter(|s| !s.is_empty()) {
        req.insert("title".to_owned(), json!(t));
    }
    req.insert("sortBy".to_owned(), json!(sort_by));
    req.insert("sortDir".to_owned(), json!("desc"));
    req.insert("region".to_owned(), json!(region));
    req.insert("locale".to_owned(), json!(locale));
    req.insert("limit".to_owned(), json!(limit));
    if let Some(after) = search_after {
        req.insert("searchAfter".to_owned(), json!(after));
    }
    Value::Object(req)
}

pub fn with_scry_offset(mut req: Value, offset: usize) -> Value {
    if offset > 0 {
        req["offset"] = json!(offset);
    }
    req
}

pub fn map_free_games_sort(sort_by: &str) -> &str {
    match sort_by {
        "giveaway.endDate" => "giveawayDate",
        "price.price.discountPrice" => "price",
        other => other,
    }
}

#[allow(clippy::too_many_arguments)]
pub fn build_free_games_search_request(
    title: Option<&str>,
    offer_type: Option<&str>,
    tags: &[String],
    categories: &[String],
    sort_by: &str,
    sort_dir: &str,
    region: &str,
    locale: &str,
    limit: u32,
    search_after: Option<&[Value]>,
    now_ms: i64,
) -> Value {
    let mut req = Map::new();
    if let Some(t) = title.filter(|s| !s.is_empty()) {
        req.insert("title".to_owned(), json!(t));
    }
    if let Some(ot) = offer_type.filter(|s| !s.is_empty()) {
        req.insert("offerType".to_owned(), json!(ot));
    }
    if !tags.is_empty() {
        req.insert("tags".to_owned(), json!(tags));
    }
    if !categories.is_empty() {
        req.insert("categories".to_owned(), json!(categories));
    }
    req.insert("pastGiveaways".to_owned(), json!(true));
    req.insert("sortBy".to_owned(), json!(map_free_games_sort(sort_by)));
    req.insert("sortDir".to_owned(), json!(sort_dir));
    req.insert("facets".to_owned(), json!("none"));
    req.insert("fields".to_owned(), json!("full"));
    req.insert("region".to_owned(), json!(region));
    req.insert("locale".to_owned(), json!(locale));
    req.insert("limit".to_owned(), json!(limit));
    req.insert("nowMs".to_owned(), json!(now_ms));
    if let Some(after) = search_after {
        req.insert("searchAfter".to_owned(), json!(after));
    }
    Value::Object(req)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_scry_facets_to_opensearch_buckets() {
        let scry_facets = json!({
            "offerType": [{"key": "BASE_GAME", "docCount": 120}, {"key": "DLC", "docCount": 40}],
            "technologies": [{"key": "Unreal Engine", "docCount": 33}],
            "priceStats": {"count": 120, "min": 0, "max": 6999, "avg": 1500.5, "sum": 180060},
            "tags": [{"key": "Action", "docCount": 50}],
        });
        let os = scry_facets_to_opensearch(&scry_facets);
        assert_eq!(
            os["offerType"]["buckets"],
            json!([{"key": "BASE_GAME", "doc_count": 120}, {"key": "DLC", "doc_count": 40}])
        );
        assert_eq!(
            os["technologies"]["buckets"],
            json!([{"key": "Unreal Engine", "doc_count": 33}])
        );
        assert_eq!(os["priceStats"]["max"], json!(6999));
        assert_eq!(os["tags"]["buckets"][0]["doc_count"], json!(50));
    }

    #[test]
    fn round_trips_changelog_4_tuple_cursor() {
        let scry_cursor = json!({
            "timestamp": 1767312000000_i64,
            "contextId": "offer-abc",
            "contextType": "offer",
            "id": "log-999"
        });
        let tuple = scry_changelog_cursor_to_tuple(&scry_cursor).unwrap();
        assert_eq!(
            tuple,
            vec![
                json!(1767312000000_i64),
                json!("offer-abc"),
                json!("offer"),
                json!("log-999")
            ]
        );
        assert!(is_scry_changelog_cursor_tuple(&tuple));
        assert!(!is_scry_changelog_cursor_tuple(&[json!("2026-01-01T00:00:00Z"), json!("id")]));
        let decoded = tuple_to_scry_changelog_cursor(&tuple).unwrap();
        assert_eq!(decoded, scry_cursor);
    }

    #[test]
    fn computes_shadow_jaccard_and_exact_order() {
        let os = ShadowSummary {
            total: Some(100),
            took_ms: 42,
            top_ids: vec!["a".into(), "b".into(), "c".into()],
        };
        let scry_same = json!({
            "total": 100,
            "tookMs": 3,
            "hits": [{"id": "a"}, {"id": "b"}, {"id": "c"}],
        });
        let m1 = compute_shadow_metrics(&os, &scry_same);
        assert_eq!(m1.top_10_jaccard, 1.0);
        assert!(m1.exact_top_n_order);

        let scry_reordered = json!({
            "total": 99,
            "tookMs": 4,
            "hits": [{"id": "b"}, {"id": "a"}, {"id": "d"}],
        });
        let m2 = compute_shadow_metrics(&os, &scry_reordered);
        assert!((m2.top_10_jaccard - 0.5).abs() < 1e-9);
        assert!(!m2.exact_top_n_order);
        assert_eq!(m2.os_total, Some(100));
        assert_eq!(m2.scry_total, Some(99));
    }

    #[test]
    fn shadow_sampler_respects_boundaries() {
        for _ in 0..20 {
            assert!(!should_sample_shadow(0.0));
            assert!(!should_sample_shadow(-0.5));
            assert!(should_sample_shadow(1.0));
            assert!(should_sample_shadow(2.0));
        }
    }

    #[test]
    fn validates_scry_payload_shapes_and_namespaces() {
        assert_eq!(
            backend_cache_namespace("search.offers", SearchBackend::Scry),
            "scry.search.offers"
        );
        assert_eq!(
            backend_cache_namespace("search.offers", SearchBackend::Opensearch),
            "search.offers"
        );
        assert_eq!(
            backend_cache_namespace("search.offers", SearchBackend::Shadow),
            "search.offers"
        );

        assert!(require_scry_hits(&Value::Null).is_none());
        assert_eq!(require_scry_hits(&json!({"hits": []})).unwrap().len(), 0);
        assert!(require_scry_facets(&Value::Null).is_none());
        assert!(require_scry_facets(&json!({"facets": {}})).is_some());

        assert_eq!(
            require_scry_next_cursor_array(&json!({}), false).unwrap(),
            None
        );
        assert!(require_scry_next_cursor_array(&json!({"nextSearchAfter": null}), true).is_err());
        assert!(require_scry_next_cursor_array(&json!({"nextSearchAfter": []}), true).is_err());
        assert_eq!(
            require_scry_next_cursor_array(&json!({"nextSearchAfter": ["o1"]}), true)
                .unwrap()
                .unwrap(),
            &vec![json!("o1")]
        );
    }

    #[test]
    fn compares_facet_bucket_counts_in_shadow_mode() {
        let os_facets = json!({
            "offerType": {"buckets": [{"key": "BASE_GAME", "doc_count": 2}]}
        });
        let scry_match = json!({
            "tookMs": 3,
            "facets": {"offerType": [{"key": "BASE_GAME", "docCount": 2}]}
        });
        let m_eq = compute_facet_shadow_metrics(&os_facets, &scry_match, 12);
        assert!(m_eq.facets_match);
        assert!(m_eq.mismatched_sections.is_empty());

        let scry_diff = json!({
            "tookMs": 4,
            "facets": {"offerType": [{"key": "BASE_GAME", "docCount": 5}]}
        });
        let m_diff = compute_facet_shadow_metrics(&os_facets, &scry_diff, 12);
        assert!(!m_diff.facets_match);
        assert_eq!(m_diff.mismatched_sections, vec!["offerType"]);
    }

    #[test]
    fn with_scry_offset_sets_offset_only_when_nonzero() {
        let base = json!({ "limit": 10 });
        let unchanged = with_scry_offset(base.clone(), 0);
        assert_eq!(unchanged, base);
        assert!(unchanged.get("offset").is_none());

        let paged = with_scry_offset(base, 20);
        assert_eq!(paged["limit"], json!(10));
        assert_eq!(paged["offset"], json!(20));
    }

    #[test]
    fn build_hardware_search_request_supports_multiple_offer_types() {
        let caps = HardwareCapabilities {
            hardware_id: "hw_gpu_test".to_owned(),
            kind: "gpu".to_owned(),
            name: "Test GPU".to_owned(),
            platform: egdata_core::hardware::HardwarePlatform::Windows,
            gpu_score: None,
            cpu_score: None,
            vram_bytes: None,
            is_unified_memory: false,
            max_directx_version: None,
            max_directx_feature_level: None,
            max_vulkan_version: None,
            max_metal_version: None,
            max_opengl_version: None,
        };
        let multi = vec!["BASE_GAME".to_owned(), "DLC".to_owned()];
        let multi_req = build_hardware_search_request(
            &caps,
            RequirementTier::Minimum,
            CompatibilityMode::Playable,
            true,
            Some(&multi),
            Some("Fortnite"),
            "releaseDate",
            "US",
            "en-US",
            25,
            None,
        );
        assert_eq!(multi_req["offerTypes"], json!(["BASE_GAME", "DLC"]));
        assert!(multi_req.get("offerType").is_none());

        let single = vec!["BASE_GAME".to_owned()];
        let single_req = build_hardware_search_request(
            &caps,
            RequirementTier::Minimum,
            CompatibilityMode::Playable,
            true,
            Some(&single),
            None,
            "releaseDate",
            "US",
            "en-US",
            25,
            None,
        );
        assert_eq!(single_req["offerTypes"], json!(["BASE_GAME"]));
        assert_eq!(single_req["offerType"], json!("BASE_GAME"));

        let empty: Vec<String> = Vec::new();
        let empty_req = build_hardware_search_request(
            &caps,
            RequirementTier::Minimum,
            CompatibilityMode::Playable,
            true,
            Some(&empty),
            None,
            "releaseDate",
            "US",
            "en-US",
            25,
            None,
        );
        assert!(empty_req.get("offerTypes").is_none());
        assert!(empty_req.get("offerType").is_none());
    }
}

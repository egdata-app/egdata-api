//! Hardware catalog, offer, and item resolution endpoints (`hardware_catalog` & `offer_requirements`).

use std::collections::{BTreeMap, BTreeSet};

use axum::{
    extract::{Path, Request, State},
    http::Uri,
    response::Response,
};
use bson::{Bson, Document, doc};
use egdata_core::{
    hardware::{
        CompatibilityMode, HardwarePlatform, RequirementTier, build_hardware_compatibility_filters,
        default_platform_for_hardware, extract_hardware_capabilities,
        serialize_public_performance_estimates,
    },
    ports::MongoFindOptions,
    v1::{
        CursorBinding, MongoSortField, NullsOrder, ProblemError, ProblemIssue, SortDirection,
        bad_request, bson_to_serialized_json,
        cursor::{decode_search_cursor, encode_search_cursor},
        localization_meta, mongo_keyset_filter, mongo_sort_spec, not_found, page_meta,
        parse_boolean, parse_csv, parse_pagination_map, regional_params, require_id_param,
        serialization::{bson_date_value, serialize_json_offer, stored_identifier},
        serialize_offer, service_unavailable, trim_page,
    },
};
use serde_json::{Map, Value, json};

use super::{
    RouteGroup,
    catalog_list::{
        ITEM_SORT, PageRead, binding, counted_page, decode_for, encode_for, filter_after,
    },
    helpers::{
        V1RequestContext, json_success, parse_validated_query, problem_response, v1_cache_get,
        v1_cache_key, v1_cache_set,
    },
    item_serialization::stored_item,
    offer_price_history::stored_date,
    offers::ordered,
    scry_adapter::{
        ShadowSummary, backend_cache_namespace, build_hardware_search_request,
        extract_top_ids_from_hits, require_scry_hits, require_scry_next_cursor_array,
        spawn_shadow_compare,
    },
    system::{
        cursor_date_bson, cursor_scalar_bson, fetch_prices_by_offer_id, internal_error,
        localize_offers,
    },
};
use crate::state::{AppState, SearchBackend};

const HARDWARE_EXISTS_TTL: u64 = 300;
const HARDWARE_MISSING_TTL: u64 = 60;
const HARDWARE_LIST_TTL: u64 = 300;
const HARDWARE_RELATIONS_TTL: u64 = 60;

/// Mounts the `/v1/hardware` endpoints under `prefix` (`/v1`).
pub fn route_group(prefix: &str) -> RouteGroup {
    RouteGroup::new(prefix)
        .get("/hardware", list)
        .get("/hardware/{id}", detail)
        .get(
            "/hardware/{id}/offers",
            |State(state), Path(id): Path<String>, request: Request| async move {
                offers(state, id, request).await
            },
        )
        .get(
            "/hardware/{id}/items",
            |State(state), Path(id): Path<String>, request: Request| async move {
                items(state, id, request).await
            },
        )
}

fn req_id(request: &Request) -> String {
    request
        .extensions()
        .get::<V1RequestContext>()
        .map(|ctx| ctx.request_id.clone())
        .unwrap_or_default()
}

fn finish(request: &Request, result: Result<(Value, Option<Value>), ProblemError>) -> Response {
    let rid = req_id(request);
    match result {
        Ok((data, meta)) => json_success(request.method(), request.uri().path(), &rid, data, meta),
        Err(error) => problem_response(&error, request.uri().path(), Some(&rid)),
    }
}

fn query_issue(parameter: &str, code: &str, message: impl Into<String>) -> ProblemIssue {
    ProblemIssue {
        parameter: Some(parameter.into()),
        pointer: Some(format!("/{parameter}")),
        code: code.into(),
        message: message.into(),
    }
}

fn invalid_query(parameter: &str, code: &str, message: impl Into<String>) -> ProblemError {
    let msg = message.into();
    bad_request(
        "INVALID_QUERY",
        msg.clone(),
        Some(vec![query_issue(parameter, code, msg)]),
    )
}

fn optional_bounded_param(
    query: &BTreeMap<String, String>,
    name: &str,
    max_utf16: usize,
) -> Result<Option<String>, ProblemError> {
    let Some(raw) = query.get(name) else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(invalid_query(
            name,
            "TOO_SMALL",
            format!("The `{name}` parameter must be a non-empty string."),
        ));
    }
    if trimmed.encode_utf16().count() > max_utf16 {
        return Err(invalid_query(
            name,
            "TOO_BIG",
            format!("Too big: expected string to have <={max_utf16} characters"),
        ));
    }
    Ok(Some(trimmed.to_string()))
}

fn optional_enum_param(
    query: &BTreeMap<String, String>,
    name: &str,
    allowed: &[&str],
) -> Result<Option<String>, ProblemError> {
    let Some(raw) = query.get(name) else {
        return Ok(None);
    };
    let normalized = raw.trim().to_ascii_lowercase();
    if allowed.contains(&normalized.as_str()) {
        Ok(Some(normalized))
    } else {
        let joined = allowed
            .iter()
            .map(|value| format!("'{value}'"))
            .collect::<Vec<_>>()
            .join(" or ");
        Err(invalid_query(
            name,
            "INVALID_ENUM",
            format!("The `{name}` parameter must be {joined}."),
        ))
    }
}

fn parse_bounded_query(
    uri: &Uri,
    allowed_keys: &[&str],
    bounds: &[(&str, usize)],
) -> Result<BTreeMap<String, String>, ProblemError> {
    parse_validated_query(uri, allowed_keys, |params| {
        bounds
            .iter()
            .filter(|(key, max)| {
                params
                    .get(*key)
                    .is_some_and(|value| value.encode_utf16().count() > *max)
            })
            .map(|(key, max)| {
                query_issue(
                    key,
                    "TOO_BIG",
                    format!("Too big: expected string to have <={max} characters"),
                )
            })
            .collect()
    })
}

fn serialize_hardware_entry(doc: &Document) -> Value {
    let field = |name: &str| doc.get(name).map_or(Value::Null, bson_to_serialized_json);
    let aliases = match doc.get("aliases") {
        Some(Bson::Array(entries)) => entries
            .iter()
            .filter_map(|entry| match entry {
                Bson::String(text) | Bson::Symbol(text) => Some(Value::String(text.clone())),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    };
    let specs = match doc.get("verifiedSpecs") {
        Some(verified @ Bson::Document(_)) => bson_to_serialized_json(verified),
        _ => match doc.get("aiProposedSpecs") {
            Some(Bson::Document(ai)) => match ai.get("specs") {
                Some(proposed @ Bson::Document(_)) => bson_to_serialized_json(proposed),
                _ => Value::Null,
            },
            _ => Value::Null,
        },
    };
    let researched_specs = match doc.get("researchedSpecs") {
        Some(spec @ Bson::Document(_)) => bson_to_serialized_json(spec),
        _ => Value::Null,
    };
    let performance_estimates = serialize_public_performance_estimates(doc);
    json!({
        "id": doc.get("_id").and_then(stored_identifier).map_or(Value::Null, Value::String),
        "kind": field("kind"),
        "name": field("name"),
        "normalizedName": field("normalizedName"),
        "aliases": aliases,
        "manufacturer": field("manufacturer"),
        "model": field("model"),
        "variant": field("variant"),
        "verificationStatus": field("verificationStatus"),
        "specs": specs,
        "researchedSpecs": researched_specs,
        "performanceEstimates": performance_estimates,
        "createdAt": doc.get("createdAt").map_or(Value::Null, bson_date_value),
        "updatedAt": doc.get("updatedAt").map_or(Value::Null, bson_date_value),
    })
}

fn combine_filters(a: Document, b: Document) -> Document {
    if a.is_empty() {
        b
    } else if b.is_empty() {
        a
    } else {
        doc! { "$and": [a, b] }
    }
}

fn non_empty_trimmed(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|s| !s.is_empty())
}

fn push_string_id(set: &mut BTreeSet<String>, value: Option<&Bson>) {
    if let Some(id) = value.and_then(|v| match v {
        Bson::String(text) | Bson::Symbol(text) => Some(text.as_str()),
        _ => None,
    }) && !id.is_empty()
    {
        set.insert(id.to_owned());
    }
}

async fn cached_json<F, Fut>(
    state: &AppState,
    operation: &str,
    parts: BTreeMap<&str, Value>,
    ttl: u64,
    loader: F,
) -> Result<Value, ProblemError>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<Value, ProblemError>>,
{
    let key = v1_cache_key(operation, &parts);
    if let Some(hit) = v1_cache_get(state.cache.as_ref(), &key).await {
        return Ok(hit);
    }
    let value = loader().await?;
    v1_cache_set(state.cache.as_ref(), &key, &value, ttl).await;
    Ok(value)
}

async fn list(State(state): State<AppState>, request: Request) -> Response {
    let result = list_impl(&state, request.uri()).await;
    finish(&request, result)
}

async fn list_impl(state: &AppState, uri: &Uri) -> Result<(Value, Option<Value>), ProblemError> {
    let query = parse_bounded_query(
        uri,
        &[
            "kind",
            "manufacturer",
            "verificationStatus",
            "q",
            "limit",
            "cursor",
        ],
        &[],
    )?;
    let kind = optional_enum_param(&query, "kind", &["cpu", "gpu", "soc"])?;
    let manufacturer = optional_bounded_param(&query, "manufacturer", 64)?;
    let verification_status = optional_bounded_param(&query, "verificationStatus", 32)?;
    let search = optional_bounded_param(&query, "q", 100)?;
    let page = parse_pagination_map(&query, 100)?;

    let mut base = Document::new();
    if let Some(ref kind) = kind {
        base.insert("kind", doc! { "$eq": kind });
    }
    if let Some(ref manufacturer) = manufacturer {
        base.insert(
            "manufacturer",
            doc! { "$regex": format!("^{}$", regex::escape(manufacturer)), "$options": "i" },
        );
    }
    if let Some(ref verification_status) = verification_status {
        base.insert("verificationStatus", doc! { "$eq": verification_status });
    }
    if let Some(ref search) = search {
        let rx = doc! { "$regex": regex::escape(search), "$options": "i" };
        base.insert(
            "$or",
            vec![
                doc! { "name": rx.clone() },
                doc! { "normalizedName": rx.clone() },
                doc! { "model": rx.clone() },
                doc! { "aliases": rx },
            ],
        );
    }

    let filters = BTreeMap::from([
        ("kind".into(), json!(kind)),
        ("manufacturer".into(), json!(manufacturer)),
        ("verificationStatus".into(), json!(verification_status)),
        ("q".into(), json!(search)),
    ]);
    let bind = binding(
        "hardware.list",
        Some(filters),
        "normalizedName:asc,_id:asc",
        "",
        "",
        page.limit,
    );

    let sort = [
        MongoSortField::new("normalizedName", SortDirection::Asc, NullsOrder::Last),
        MongoSortField::new("_id", SortDirection::Asc, NullsOrder::Last),
    ];

    let cache_parts = BTreeMap::from([
        ("kind", json!(kind)),
        ("manufacturer", json!(manufacturer)),
        ("verificationStatus", json!(verification_status)),
        ("q", json!(search)),
        ("limit", json!(page.limit)),
        ("cursor", json!(page.cursor)),
    ]);
    let count_parts = [
        ("kind", json!(kind)),
        ("manufacturer", json!(manufacturer)),
        ("verificationStatus", json!(verification_status)),
        ("q", json!(search)),
    ];

    let cached = cached_json(
        state,
        "hardware.list",
        cache_parts,
        HARDWARE_LIST_TTL,
        || async {
            let after = page
                .cursor
                .as_deref()
                .map(|token| {
                    let tuple = decode_for(state, token, &bind)?;
                    let bson_values: Vec<Bson> = tuple.iter().map(cursor_scalar_bson).collect();
                    mongo_keyset_filter(&sort, &bson_values)
                })
                .transpose()?;
            let filter = match after {
                Some(after) => combine_filters(base.clone(), after),
                None => base.clone(),
            };
            let (rows, total) = counted_page(
                state,
                "hardware.list",
                &count_parts,
                HARDWARE_LIST_TTL,
                "hardware_catalog",
                Some(base),
                PageRead::Find(
                    filter,
                    MongoFindOptions {
                        sort: Some(mongo_sort_spec(&sort)),
                        limit: Some(i64::from(page.limit) + 1),
                        ..Default::default()
                    },
                ),
            )
            .await?;
            let trimmed = trim_page(rows, page.limit as usize);
            let next = if let Some(last) = trimmed.items.last().filter(|_| trimmed.has_more) {
                let tuple = vec![
                    last.get("normalizedName")
                        .and_then(stored_identifier)
                        .into(),
                    last.get("_id").and_then(stored_identifier).into(),
                ];
                Some(encode_for(state, &bind, &tuple)?)
            } else {
                None
            };
            let data: Vec<Value> = trimmed.items.iter().map(serialize_hardware_entry).collect();
            Ok(json!({
                "data": data,
                "pagination": page_meta(page.limit, trimmed.has_more, next).with_total(total),
            }))
        },
    )
    .await?;

    let count = cached["data"].as_array().map_or(0, Vec::len);
    Ok((
        cached["data"].clone(),
        Some(json!({
            "count": count,
            "pagination": cached["pagination"],
        })),
    ))
}

async fn detail(
    State(state): State<AppState>,
    Path(id): Path<String>,
    request: Request,
) -> Response {
    let result = detail_impl(&state, &id, request.uri()).await;
    finish(&request, result)
}

async fn detail_impl(
    state: &AppState,
    raw_id: &str,
    uri: &Uri,
) -> Result<(Value, Option<Value>), ProblemError> {
    parse_bounded_query(uri, &[], &[])?;
    let id = require_id_param(Some(raw_id), "id")?;
    let cache_key = v1_cache_key("hardware.get", &BTreeMap::from([("id", json!(id))]));
    let entry = if let Some(hit) = v1_cache_get(state.cache.as_ref(), &cache_key).await {
        hit
    } else {
        let found = state
            .mongo
            .find_one("hardware_catalog", doc! { "_id": { "$eq": &id } }, None)
            .await
            .map_err(|_| internal_error())?;
        let (value, ttl) = match found {
            Some(doc) => (serialize_hardware_entry(&doc), HARDWARE_EXISTS_TTL),
            None => (Value::Null, HARDWARE_MISSING_TTL),
        };
        v1_cache_set(state.cache.as_ref(), &cache_key, &value, ttl).await;
        value
    };
    if entry.is_null() {
        return Err(not_found(
            "HARDWARE_NOT_FOUND",
            format!("No hardware catalog entry matches '{id}'."),
        ));
    }
    Ok((entry, None))
}

async fn load_hardware_doc(state: &AppState, id: &str) -> Result<Document, ProblemError> {
    let found = state
        .mongo
        .find_one("hardware_catalog", doc! { "_id": { "$eq": id } }, None)
        .await
        .map_err(|_| internal_error())?;
    found.ok_or_else(|| {
        not_found(
            "HARDWARE_NOT_FOUND",
            format!("No hardware catalog entry matches '{id}'."),
        )
    })
}

async fn require_hardware(state: &AppState, id: &str) -> Result<Option<String>, ProblemError> {
    let cache_key = v1_cache_key("hardware.exists", &BTreeMap::from([("id", json!(id))]));
    let status = if let Some(hit) = v1_cache_get(state.cache.as_ref(), &cache_key).await {
        hit
    } else {
        let found = state
            .mongo
            .find_one(
                "hardware_catalog",
                doc! { "_id": { "$eq": id } },
                Some(doc! { "_id": 1, "kind": 1 }),
            )
            .await
            .map_err(|_| internal_error())?;
        let (value, ttl) = match found {
            Some(doc) => (
                json!({
                    "found": true,
                    "kind": doc.get_str("kind").ok().map(str::to_ascii_lowercase),
                }),
                HARDWARE_EXISTS_TTL,
            ),
            None => (json!({ "found": false }), HARDWARE_MISSING_TTL),
        };
        v1_cache_set(state.cache.as_ref(), &cache_key, &value, ttl).await;
        value
    };
    if status["found"].as_bool() != Some(true) {
        return Err(not_found(
            "HARDWARE_NOT_FOUND",
            format!("No hardware catalog entry matches '{id}'."),
        ));
    }
    Ok(status["kind"].as_str().map(str::to_owned))
}

async fn resolve_offer_ids(
    state: &AppState,
    hardware_id: &str,
    kind: Option<&str>,
    platform: Option<&str>,
    tier: Option<&str>,
) -> Result<Vec<String>, ProblemError> {
    let tiers: &[&str] = match tier {
        Some("minimum") => &["minimum"],
        Some("recommended") => &["recommended"],
        _ => &["minimum", "recommended"],
    };
    let kinds: &[&str] = match kind {
        Some("cpu") => &["cpu"],
        Some("gpu") => &["gpu"],
        _ => &["cpu", "gpu"],
    };
    let mut hw_clauses = Vec::with_capacity(tiers.len() * kinds.len());
    for t in tiers {
        for k in kinds {
            hw_clauses.push(doc! {
                format!("requirements.{t}.{k}.alternatives.hardwareId"): hardware_id
            });
        }
    }
    let mut filter = doc! {
        "processing.state": { "$nin": ["stale", "failed"] },
    };
    if let Some(platform) = platform {
        filter.insert("platform", platform);
    }
    if let [clause] = hw_clauses.as_slice() {
        filter.extend(clause.clone());
    } else {
        filter.insert("$or", hw_clauses);
    }
    let rows = state
        .mongo
        .find_many(
            "offer_requirements",
            filter,
            MongoFindOptions {
                projection: Some(doc! { "offerId": 1, "_id": 0 }),
                ..Default::default()
            },
        )
        .await
        .map_err(|_| internal_error())?;
    let mut offer_ids = BTreeSet::new();
    for row in rows {
        push_string_id(&mut offer_ids, row.get("offerId"));
    }
    Ok(offer_ids.into_iter().collect())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OfferSort {
    LastModified,
    Release,
    Creation,
}

impl OfferSort {
    fn parse(raw: Option<&str>) -> Result<Self, ProblemError> {
        let Some(raw) = raw else {
            return Ok(Self::LastModified);
        };
        match raw.trim() {
            "lastModifiedDate" => Ok(Self::LastModified),
            "releaseDate" => Ok(Self::Release),
            "creationDate" => Ok(Self::Creation),
            _ => Err(invalid_query(
                "sort",
                "INVALID_ENUM",
                "The `sort` parameter must be 'lastModifiedDate', 'releaseDate' or 'creationDate'.",
            )),
        }
    }

    const fn as_str(self) -> &'static str {
        match self {
            Self::LastModified => "lastModifiedDate",
            Self::Release => "releaseDate",
            Self::Creation => "creationDate",
        }
    }

    const fn ordering(self) -> &'static str {
        match self {
            Self::LastModified => "lastModifiedDate:desc,id:asc",
            Self::Release => "releaseDate:desc,id:asc",
            Self::Creation => "creationDate:desc,id:asc",
        }
    }

    fn mongo_fields(self) -> [MongoSortField; 2] {
        match self {
            Self::LastModified => [
                MongoSortField::new("lastModifiedDate", SortDirection::Desc, NullsOrder::Last),
                MongoSortField::new("id", SortDirection::Asc, NullsOrder::Last),
            ],
            Self::Release => [
                MongoSortField::new("releaseDate", SortDirection::Desc, NullsOrder::Last),
                MongoSortField::new("id", SortDirection::Asc, NullsOrder::Last),
            ],
            Self::Creation => [
                MongoSortField::new("creationDate", SortDirection::Desc, NullsOrder::Last),
                MongoSortField::new("id", SortDirection::Asc, NullsOrder::Last),
            ],
        }
    }

    fn opensearch_sort(self) -> Value {
        match self {
            Self::LastModified => json!([
                { "lastModifiedDate": { "order": "desc", "missing": "_last" } },
                { "id.keyword": { "order": "asc", "missing": "_last" } }
            ]),
            Self::Release => json!([
                { "releaseDate": { "order": "desc", "missing": "_last" } },
                { "id.keyword": { "order": "asc", "missing": "_last" } }
            ]),
            Self::Creation => json!([
                { "creationDate": { "order": "desc", "missing": "_last" } },
                { "id.keyword": { "order": "asc", "missing": "_last" } }
            ]),
        }
    }
}

fn decode_offer_cursor(
    state: &AppState,
    cursor: Option<&str>,
    bind: &CursorBinding,
    sort: OfferSort,
) -> Result<Option<Document>, ProblemError> {
    let Some(token) = cursor else {
        return Ok(None);
    };
    let tuple = decode_for(state, token, bind)?;
    let fields = sort.mongo_fields();
    let bson_tuple: Vec<Bson> = tuple
        .iter()
        .enumerate()
        .map(|(index, value)| {
            if index == 0 {
                cursor_date_bson(value)
            } else {
                cursor_scalar_bson(value)
            }
        })
        .collect();
    mongo_keyset_filter(&fields, &bson_tuple).map(Some)
}

fn next_offer_cursor(
    state: &AppState,
    bind: &CursorBinding,
    rows: &[Document],
    has_more: bool,
    sort: OfferSort,
) -> Result<Option<String>, ProblemError> {
    let Some(last) = rows.last().filter(|_| has_more) else {
        return Ok(None);
    };
    let primary = last.get(sort.as_str()).and_then(stored_date).into();
    let id = last
        .get("id")
        .and_then(stored_identifier)
        .filter(|s| !s.is_empty())
        .into();
    encode_for(state, bind, &[primary, id]).map(Some)
}

fn decode_item_cursor(
    state: &AppState,
    cursor: Option<&str>,
    bind: &CursorBinding,
) -> Result<Option<Document>, ProblemError> {
    cursor
        .map(|token| {
            let tuple = decode_for(state, token, bind)?;
            filter_after(&*ITEM_SORT, &tuple)
        })
        .transpose()
}

fn next_item_cursor(
    state: &AppState,
    bind: &CursorBinding,
    rows: &[Document],
    has_more: bool,
) -> Result<Option<String>, ProblemError> {
    let Some(last) = rows.last().filter(|_| has_more) else {
        return Ok(None);
    };
    let tuple = vec![
        last.get("lastModifiedDate").and_then(stored_date).into(),
        last.get("id")
            .and_then(stored_identifier)
            .filter(|s| !s.is_empty())
            .into(),
    ];
    encode_for(state, bind, &tuple).map(Some)
}

async fn offers(state: AppState, raw_id: String, request: Request) -> Response {
    let result = offers_impl(&state, &raw_id, request.uri()).await;
    finish(&request, result)
}

fn extract_opensearch_total(response: &Value) -> Value {
    let total = &response["hits"]["total"];
    if total.is_number() {
        total.clone()
    } else {
        total
            .get("value")
            .filter(|v| v.is_number())
            .cloned()
            .unwrap_or(Value::Null)
    }
}

async fn offers_impl(
    state: &AppState,
    raw_id: &str,
    uri: &Uri,
) -> Result<(Value, Option<Value>), ProblemError> {
    let id = require_id_param(Some(raw_id), "id")?;
    let query = parse_bounded_query(
        uri,
        &[
            "platform",
            "tier",
            "mode",
            "includeGeneric",
            "offerType",
            "title",
            "sort",
            "country",
            "locale",
            "limit",
            "cursor",
        ],
        &[("offerType", 500), ("title", 200)],
    )?;
    let platform = optional_enum_param(&query, "platform", &["windows", "macos"])?;
    let tier = optional_enum_param(&query, "tier", &["minimum", "recommended"])?;
    let mode = optional_enum_param(
        &query,
        "mode",
        &["playable", "strict", "borderline", "exact"],
    )?
    .unwrap_or_else(|| "playable".to_owned());
    let include_generic = parse_boolean(
        query.get("includeGeneric").map(String::as_str),
        "includeGeneric",
    )?
    .unwrap_or(true);
    let offer_types = parse_csv(query.get("offerType").map(String::as_str));
    let title = non_empty_trimmed(query.get("title").map(String::as_str)).map(str::to_owned);
    let sort = OfferSort::parse(query.get("sort").map(String::as_str))?;
    let region = regional_params(
        query.get("country").map(String::as_str),
        query.get("locale").map(String::as_str),
    )?;
    let page = parse_pagination_map(&query, 100)?;

    let cached = if mode == "exact" {
        let filters = BTreeMap::from([
            ("hardwareId".into(), json!(id)),
            ("mode".into(), json!("exact")),
            ("platform".into(), json!(platform)),
            ("tier".into(), json!(tier)),
            ("offerType".into(), json!(offer_types)),
            ("title".into(), json!(title)),
            ("sort".into(), json!(sort.as_str())),
        ]);
        let bind = binding(
            "hardware.offers",
            Some(filters),
            sort.ordering(),
            &region.country,
            &region.locale,
            page.limit,
        );
        let kind = require_hardware(state, &id).await?;
        let cache_parts = BTreeMap::from([
            ("hardwareId", json!(id)),
            ("mode", json!("exact")),
            ("platform", json!(platform)),
            ("tier", json!(tier)),
            ("offerType", json!(offer_types)),
            ("title", json!(title)),
            ("sort", json!(sort.as_str())),
            ("region", json!(region.region)),
            ("locale", json!(region.locale)),
            ("limit", json!(page.limit)),
            ("cursor", json!(page.cursor)),
        ]);
        let count_parts = [
            ("hardwareId", json!(id)),
            ("mode", json!("exact")),
            ("platform", json!(platform)),
            ("tier", json!(tier)),
            ("offerType", json!(offer_types)),
            ("title", json!(title)),
        ];
        let compatibility = json!({
            "platform": platform,
            "tier": tier,
            "mode": "exact",
            "includeGeneric": false,
            "hasScore": false,
        });

        cached_json(
            state,
            "hardware.offers",
            cache_parts,
            HARDWARE_RELATIONS_TTL,
            || async {
                let after = decode_offer_cursor(state, page.cursor.as_deref(), &bind, sort)?;
                let offer_ids = resolve_offer_ids(
                    state,
                    &id,
                    kind.as_deref(),
                    platform.as_deref(),
                    tier.as_deref(),
                )
                .await?;
                if offer_ids.is_empty() {
                    return Ok(json!({
                        "offers": [],
                        "pagination": page_meta(page.limit, false, None).with_total(json!(0)),
                        "localization": {},
                        "compatibility": compatibility,
                    }));
                }
                let mut base = doc! { "id": { "$in": offer_ids } };
                if let Some(ref types) = offer_types {
                    base.insert("offerType", doc! { "$in": types });
                }
                if let Some(ref title) = title {
                    base.insert(
                        "title",
                        doc! { "$regex": regex::escape(title), "$options": "i" },
                    );
                }
                let filter = match after {
                    Some(after) => combine_filters(base.clone(), after),
                    None => base.clone(),
                };
                let sort_fields = sort.mongo_fields();
                let (rows, total) = counted_page(
                    state,
                    "hardware.offers",
                    &count_parts,
                    HARDWARE_RELATIONS_TTL,
                    "offers",
                    Some(base),
                    PageRead::Find(
                        filter,
                        MongoFindOptions {
                            sort: Some(mongo_sort_spec(&sort_fields)),
                            limit: Some(i64::from(page.limit) + 1),
                            ..Default::default()
                        },
                    ),
                )
                .await?;
                let trimmed = trim_page(rows, page.limit as usize);
                let next = next_offer_cursor(state, &bind, &trimmed.items, trimmed.has_more, sort)?;
                let json_rows: Vec<Value> = trimmed
                    .items
                    .into_iter()
                    .map(|doc| bson_to_serialized_json(&Bson::Document(doc)))
                    .collect();
                let page_ids: Vec<String> = json_rows
                    .iter()
                    .filter_map(|row| {
                        row["id"]
                            .as_str()
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned)
                    })
                    .collect();
                let prices = fetch_prices_by_offer_id(state, &page_ids, &region.region).await?;
                let raw: Vec<Value> = json_rows
                    .iter()
                    .map(|row| {
                        let mut out = ordered(row);
                        out["price"] = prices
                            .get(row["id"].as_str().unwrap_or(""))
                            .cloned()
                            .unwrap_or(Value::Null);
                        out
                    })
                    .collect();
                let localized = localize_offers(state, &raw, &region.locale).await?;
                let offers: Vec<Value> = localized
                    .iter()
                    .map(|offer| serialize_offer(offer, offer.get("price"), true))
                    .collect();
                Ok(json!({
                    "offers": offers,
                    "pagination": page_meta(page.limit, trimmed.has_more, next).with_total(total),
                    "localization": localization_meta(localized.first()),
                    "compatibility": compatibility,
                }))
            },
        )
        .await?
    } else {
        let compat_mode = match mode.as_str() {
            "strict" => CompatibilityMode::Strict,
            "borderline" => CompatibilityMode::Borderline,
            _ => CompatibilityMode::Playable,
        };
        let hardware_doc = load_hardware_doc(state, &id).await?;
        let effective_platform = platform
            .as_deref()
            .and_then(HardwarePlatform::parse)
            .unwrap_or_else(|| default_platform_for_hardware(&hardware_doc));
        let effective_tier = tier
            .as_deref()
            .and_then(RequirementTier::parse)
            .unwrap_or(RequirementTier::Minimum);
        let caps = extract_hardware_capabilities(&hardware_doc, effective_platform);
        let has_score = match caps.kind.as_str() {
            "cpu" => caps.cpu_score.is_some(),
            "soc" => caps.gpu_score.is_some() || caps.cpu_score.is_some(),
            _ => caps.gpu_score.is_some(),
        };
        let filters = BTreeMap::from([
            ("hardwareId".into(), json!(id)),
            ("mode".into(), json!(compat_mode.as_str())),
            ("platform".into(), json!(effective_platform.as_str())),
            ("tier".into(), json!(effective_tier.as_str())),
            ("includeGeneric".into(), json!(include_generic)),
            ("offerType".into(), json!(offer_types)),
            ("title".into(), json!(title)),
            ("sort".into(), json!(sort.as_str())),
        ]);
        let bind = binding(
            "hardware.offers",
            Some(filters),
            sort.ordering(),
            &region.country,
            &region.locale,
            page.limit,
        );
        let cache_parts = BTreeMap::from([
            ("hardwareId", json!(id)),
            ("mode", json!(compat_mode.as_str())),
            ("platform", json!(effective_platform.as_str())),
            ("tier", json!(effective_tier.as_str())),
            ("includeGeneric", json!(include_generic)),
            ("offerType", json!(offer_types)),
            ("title", json!(title)),
            ("sort", json!(sort.as_str())),
            ("region", json!(region.region)),
            ("locale", json!(region.locale)),
            ("limit", json!(page.limit)),
            ("cursor", json!(page.cursor)),
        ]);
        let compatibility = json!({
            "platform": effective_platform.as_str(),
            "tier": effective_tier.as_str(),
            "mode": compat_mode.as_str(),
            "includeGeneric": include_generic,
            "hasScore": has_score,
        });

        let cache_ns = backend_cache_namespace("hardware.offers", state.config.search_backend);
        cached_json(
            state,
            &cache_ns,
            cache_parts,
            HARDWARE_RELATIONS_TTL,
            || async {
                let search_after = page
                    .cursor
                    .as_deref()
                    .map(|token| {
                        decode_search_cursor(
                            token,
                            &bind,
                            state.config.v1_cursor_secret.as_deref(),
                            (state.now)().timestamp_millis(),
                        )
                    })
                    .transpose()?;
                let scry_req = build_hardware_search_request(
                    &caps,
                    effective_tier,
                    compat_mode,
                    include_generic,
                    offer_types.as_deref(),
                    title.as_deref(),
                    sort.as_str(),
                    &region.region,
                    &region.locale,
                    page.limit,
                    search_after.as_deref(),
                );
                if state.config.search_backend == SearchBackend::Scry {
                    let scry_resp = state.scry.search_hardware(&scry_req).await.map_err(|_| {
                        service_unavailable(
                            "SEARCH_UNAVAILABLE",
                            "The hardware compatibility search index is temporarily unavailable.",
                        )
                    })?;
                    let offers = require_scry_hits(&scry_resp)
                        .ok_or_else(|| {
                            service_unavailable(
                                "SEARCH_UNAVAILABLE",
                                "The hardware compatibility search index is temporarily unavailable.",
                            )
                        })?
                        .clone();
                    let total = scry_resp.get("total").cloned().unwrap_or(json!(0));
                    let has_more = scry_resp
                        .get("hasMore")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let next = require_scry_next_cursor_array(&scry_resp, has_more)
                        .map_err(|_| {
                            service_unavailable(
                                "SEARCH_UNAVAILABLE",
                                "The hardware compatibility search index is temporarily unavailable.",
                            )
                        })?
                        .map(|sort_values| {
                            encode_search_cursor(
                                &bind,
                                sort_values,
                                state.config.v1_cursor_secret.as_deref(),
                                (state.now)().timestamp_millis(),
                                &[],
                            )
                        })
                        .transpose()?;
                    return Ok(json!({
                        "offers": offers,
                        "pagination": page_meta(page.limit, has_more, next).with_total(total),
                        "localization": localization_meta(offers.first()),
                        "compatibility": compatibility,
                    }));
                }
                let mut os_filters = build_hardware_compatibility_filters(
                    &caps,
                    effective_tier,
                    compat_mode,
                    include_generic,
                );
                if let Some(ref types) = offer_types {
                    os_filters.push(json!({ "terms": { "offerType.keyword": types } }));
                }
                let mut must = Vec::new();
                if let Some(ref title_query) = title {
                    must.push(json!({
                        "multi_match": {
                            "query": title_query,
                            "fields": ["title^3", "description", "id"]
                        }
                    }));
                }
                let mut body = json!({
                    "size": i64::from(page.limit) + 1,
                    "track_total_hits": true,
                    "query": {
                        "bool": {
                            "must": must,
                            "filter": os_filters,
                        }
                    },
                    "sort": sort.opensearch_sort()
                });
                if let Some(after) = search_after {
                    body["search_after"] = json!(after);
                }
                let response = state
                    .opensearch
                    .search("egdata.offers", &body)
                    .await
                    .map_err(|_| {
                        service_unavailable(
                            "SEARCH_UNAVAILABLE",
                            "The hardware compatibility search index is temporarily unavailable.",
                        )
                    })?;
                let hits = response
                    .pointer("/hits/hits")
                    .and_then(Value::as_array)
                    .ok_or_else(internal_error)?;
                let total = extract_opensearch_total(&response);
                let limit_usize = page.limit as usize;
                let has_more = hits.len() > limit_usize;
                let page_hits = &hits[..hits.len().min(limit_usize)];
                let next = if let Some(last) = page_hits.last().filter(|_| has_more) {
                    let sort_values: Vec<Value> =
                        match last["sort"].as_array().filter(|s| !s.is_empty()) {
                            Some(sort) => sort.clone(),
                            None => vec![
                                last["_source"]
                                    .get(sort.as_str())
                                    .cloned()
                                    .unwrap_or(Value::Null),
                                last["_source"].get("id").cloned().unwrap_or(Value::Null),
                            ],
                        };
                    Some(encode_search_cursor(
                        &bind,
                        &sort_values,
                        state.config.v1_cursor_secret.as_deref(),
                        (state.now)().timestamp_millis(),
                        &[],
                    )?)
                } else {
                    None
                };
                if page_hits.is_empty() {
                    if state.config.search_backend == SearchBackend::Shadow {
                        let scry = state.scry.clone();
                        let summary = ShadowSummary {
                            total: total.as_u64(),
                            took_ms: response["took"].as_u64().unwrap_or(0),
                            top_ids: Vec::new(),
                        };
                        spawn_shadow_compare(
                            "hardware.offers",
                            state.config.scry_shadow_sample_rate,
                            state.config.scry_shadow_timeout_ms,
                            summary,
                            async move { scry.search_hardware(&scry_req).await },
                        );
                    }
                    return Ok(json!({
                        "offers": [],
                        "pagination": page_meta(page.limit, false, None).with_total(total),
                        "localization": {},
                        "compatibility": compatibility,
                    }));
                }
                let sources: Vec<Value> = page_hits.iter().map(|h| h["_source"].clone()).collect();
                let page_ids: Vec<String> = sources
                    .iter()
                    .filter_map(|row| {
                        row["id"]
                            .as_str()
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned)
                    })
                    .collect();
                let prices = fetch_prices_by_offer_id(state, &page_ids, &region.region).await?;
                let raw: Vec<Value> = sources
                    .iter()
                    .map(|row| {
                        let mut out = ordered(row);
                        out["price"] = prices
                            .get(row["id"].as_str().unwrap_or(""))
                            .cloned()
                            .unwrap_or(Value::Null);
                        out
                    })
                    .collect();
                let localized = localize_offers(state, &raw, &region.locale).await?;
                let offers: Vec<Value> = localized
                    .iter()
                    .map(|offer| serialize_json_offer(offer, offer.get("price"), true))
                    .collect();
                if state.config.search_backend == SearchBackend::Shadow {
                    let scry = state.scry.clone();
                    let summary = ShadowSummary {
                        total: total.as_u64(),
                        took_ms: response["took"].as_u64().unwrap_or(0),
                        top_ids: extract_top_ids_from_hits(&offers, 10),
                    };
                    spawn_shadow_compare(
                        "hardware.offers",
                        state.config.scry_shadow_sample_rate,
                        state.config.scry_shadow_timeout_ms,
                        summary,
                        async move { scry.search_hardware(&scry_req).await },
                    );
                }
                Ok(json!({
                    "offers": offers,
                    "pagination": page_meta(page.limit, has_more, next).with_total(total),
                    "localization": localization_meta(localized.first()),
                    "compatibility": compatibility,
                }))
            },
        )
        .await?
    };

    let data = cached["offers"].clone();
    let mut meta = Map::new();
    meta.insert("count".into(), json!(data.as_array().map_or(0, Vec::len)));
    meta.insert("country".into(), json!(region.country));
    meta.insert("region".into(), json!(region.region));
    meta.insert("locale".into(), json!(region.locale));
    if let Some(loc) = cached["localization"].as_object() {
        for (k, v) in loc {
            meta.insert(k.clone(), v.clone());
        }
    }
    meta.insert("pagination".into(), cached["pagination"].clone());
    meta.insert("compatibility".into(), cached["compatibility"].clone());
    Ok((data, Some(Value::Object(meta))))
}

async fn items(state: AppState, raw_id: String, request: Request) -> Response {
    let result = items_impl(&state, &raw_id, request.uri()).await;
    finish(&request, result)
}

async fn items_impl(
    state: &AppState,
    raw_id: &str,
    uri: &Uri,
) -> Result<(Value, Option<Value>), ProblemError> {
    let id = require_id_param(Some(raw_id), "id")?;
    let query = parse_bounded_query(
        uri,
        &[
            "platform",
            "tier",
            "entitlementType",
            "status",
            "platforms",
            "title",
            "limit",
            "cursor",
        ],
        &[
            ("entitlementType", 500),
            ("status", 500),
            ("platforms", 500),
            ("title", 200),
        ],
    )?;
    let platform = optional_enum_param(&query, "platform", &["windows", "macos"])?;
    let tier = optional_enum_param(&query, "tier", &["minimum", "recommended"])?;
    let entitlement_types = parse_csv(query.get("entitlementType").map(String::as_str));
    let statuses = parse_csv(query.get("status").map(String::as_str));
    let platforms = parse_csv(query.get("platforms").map(String::as_str));
    let title = non_empty_trimmed(query.get("title").map(String::as_str)).map(str::to_owned);
    let page = parse_pagination_map(&query, 100)?;

    let filters = BTreeMap::from([
        ("hardwareId".into(), json!(id)),
        ("platform".into(), json!(platform)),
        ("tier".into(), json!(tier)),
        ("entitlementType".into(), json!(entitlement_types)),
        ("status".into(), json!(statuses)),
        ("platforms".into(), json!(platforms)),
        ("title".into(), json!(title)),
    ]);
    let bind = binding(
        "hardware.items",
        Some(filters),
        "lastModifiedDate:desc,id:asc",
        "",
        "",
        page.limit,
    );

    let kind = require_hardware(state, &id).await?;
    let cache_parts = BTreeMap::from([
        ("hardwareId", json!(id)),
        ("platform", json!(platform)),
        ("tier", json!(tier)),
        ("entitlementType", json!(entitlement_types)),
        ("status", json!(statuses)),
        ("platforms", json!(platforms)),
        ("title", json!(title)),
        ("limit", json!(page.limit)),
        ("cursor", json!(page.cursor)),
    ]);
    let count_parts = [
        ("hardwareId", json!(id)),
        ("platform", json!(platform)),
        ("tier", json!(tier)),
        ("entitlementType", json!(entitlement_types)),
        ("status", json!(statuses)),
        ("platforms", json!(platforms)),
        ("title", json!(title)),
    ];

    let cached = cached_json(
        state,
        "hardware.items",
        cache_parts,
        HARDWARE_RELATIONS_TTL,
        || async {
            let after = decode_item_cursor(state, page.cursor.as_deref(), &bind)?;
            let offer_ids = resolve_offer_ids(
                state,
                &id,
                kind.as_deref(),
                platform.as_deref(),
                tier.as_deref(),
            )
            .await?;
            if offer_ids.is_empty() {
                return Ok(json!({
                    "data": [],
                    "pagination": page_meta(page.limit, false, None).with_total(json!(0)),
                }));
            }

            let (offer_docs, subitem_docs) = tokio::try_join!(
                async {
                    state
                        .mongo
                        .find_many(
                            "offers",
                            doc! { "id": { "$in": &offer_ids } },
                            MongoFindOptions {
                                projection: Some(doc! { "items.id": 1, "_id": 0 }),
                                ..Default::default()
                            },
                        )
                        .await
                        .map_err(|_| internal_error())
                },
                async {
                    state
                        .mongo
                        .find_many(
                            "offersubitems",
                            doc! { "_id": { "$in": &offer_ids } },
                            MongoFindOptions {
                                projection: Some(doc! { "subItems.id": 1, "_id": 0 }),
                                ..Default::default()
                            },
                        )
                        .await
                        .map_err(|_| internal_error())
                }
            )?;

            let mut item_ids = BTreeSet::new();
            for offer_doc in offer_docs {
                if let Ok(entries) = offer_doc.get_array("items") {
                    for entry in entries {
                        if let Some(subdoc) = entry.as_document() {
                            push_string_id(&mut item_ids, subdoc.get("id"));
                        }
                    }
                }
            }
            for sub_doc in subitem_docs {
                if let Ok(entries) = sub_doc.get_array("subItems") {
                    for entry in entries {
                        if let Some(subdoc) = entry.as_document() {
                            push_string_id(&mut item_ids, subdoc.get("id"));
                        }
                    }
                }
            }

            let membership = if item_ids.is_empty() {
                doc! { "linkedOffers": { "$in": &offer_ids } }
            } else {
                let ids: Vec<String> = item_ids.into_iter().collect();
                doc! {
                    "$or": [
                        { "id": { "$in": ids } },
                        { "linkedOffers": { "$in": &offer_ids } },
                    ]
                }
            };

            let mut extra = Document::new();
            if let Some(ref types) = entitlement_types {
                extra.insert("entitlementType", doc! { "$in": types });
            }
            if let Some(ref statuses) = statuses {
                extra.insert("status", doc! { "$in": statuses });
            }
            if let Some(ref platforms) = platforms {
                extra.insert(
                    "releaseInfo",
                    doc! { "$elemMatch": { "platform": { "$in": platforms } } },
                );
            }
            if let Some(ref title) = title {
                extra.insert(
                    "title",
                    doc! { "$regex": regex::escape(title), "$options": "i" },
                );
            }

            let base = combine_filters(membership, extra);
            let filter = match after {
                Some(after) => combine_filters(base.clone(), after),
                None => base.clone(),
            };

            let (rows, total) = counted_page(
                state,
                "hardware.items",
                &count_parts,
                HARDWARE_RELATIONS_TTL,
                "items",
                Some(base),
                PageRead::Find(
                    filter,
                    MongoFindOptions {
                        sort: Some(mongo_sort_spec(&*ITEM_SORT)),
                        limit: Some(i64::from(page.limit) + 1),
                        ..Default::default()
                    },
                ),
            )
            .await?;
            let trimmed = trim_page(rows, page.limit as usize);
            let next = next_item_cursor(state, &bind, &trimmed.items, trimmed.has_more)?;
            let data: Vec<Value> = trimmed.items.iter().map(stored_item).collect();
            Ok(json!({
                "data": data,
                "pagination": page_meta(page.limit, trimmed.has_more, next).with_total(total),
            }))
        },
    )
    .await?;

    let data = cached["data"].clone();
    let count = data.as_array().map_or(0, Vec::len);
    Ok((
        data,
        Some(json!({
            "count": count,
            "pagination": cached["pagination"],
        })),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{state::ApiConfig, test_support::test_app_state};
    use async_trait::async_trait;
    use axum::{Router, body::Body, http::StatusCode};
    use egdata_core::{
        error::CoreError,
        hardware::HARDWARE_SCORE_METHOD_VERSION,
        ports::{MongoFindOptions, MongoStorePort, OpenSearchPort, ResponseCachePort},
    };
    use http_body_util::BodyExt;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};
    use tower::ServiceExt;

    #[derive(Default)]
    struct MockCache {
        store: Mutex<HashMap<String, String>>,
    }

    #[async_trait]
    impl ResponseCachePort for MockCache {
        async fn get(&self, key: &str) -> Result<Option<String>, CoreError> {
            Ok(self.store.lock().unwrap().get(key).cloned())
        }
        async fn set(&self, key: &str, value: &str, _ttl: u64) -> Result<(), CoreError> {
            self.store
                .lock()
                .unwrap()
                .insert(key.to_string(), value.to_string());
            Ok(())
        }
        async fn del(&self, key: &str) -> Result<(), CoreError> {
            self.store.lock().unwrap().remove(key);
            Ok(())
        }
        async fn ping(&self) -> Result<bool, CoreError> {
            Ok(true)
        }
    }

    #[derive(Clone, Default)]
    struct MockMongo {
        hardware: Vec<Document>,
        offer_requirements: Vec<Document>,
        offers: Vec<Document>,
        offersubitems: Vec<Document>,
        items: Vec<Document>,
        prices: Vec<Document>,
        fail_collection: Option<String>,
        recorded_filters: Arc<Mutex<Vec<(String, Document)>>>,
    }

    impl MockMongo {
        fn docs_for(&self, collection: &str) -> &[Document] {
            match collection {
                "hardware_catalog" => &self.hardware,
                "offer_requirements" => &self.offer_requirements,
                "offers" => &self.offers,
                "offersubitems" => &self.offersubitems,
                "items" => &self.items,
                "pricev2" => &self.prices,
                _ => &[],
            }
        }
    }

    fn matches_filter(doc: &Document, filter: &Document) -> bool {
        for (key, cond) in filter {
            match key.as_str() {
                "$and" => {
                    let Some(arr) = cond.as_array() else {
                        return false;
                    };
                    if !arr
                        .iter()
                        .all(|sub| sub.as_document().is_some_and(|d| matches_filter(doc, d)))
                    {
                        return false;
                    }
                }
                "$or" => {
                    let Some(arr) = cond.as_array() else {
                        return false;
                    };
                    if !arr
                        .iter()
                        .any(|sub| sub.as_document().is_some_and(|d| matches_filter(doc, d)))
                    {
                        return false;
                    }
                }
                _ => {
                    if !matches_field(doc, key, cond) {
                        return false;
                    }
                }
            }
        }
        true
    }

    fn extract_path<'a>(doc: &'a Document, path: &str) -> Vec<&'a Bson> {
        fn walk<'a>(val: &'a Bson, parts: &[&str], out: &mut Vec<&'a Bson>) {
            if parts.is_empty() {
                out.push(val);
                return;
            }
            match val {
                Bson::Document(d) => {
                    if let Some(next) = d.get(parts[0]) {
                        walk(next, &parts[1..], out);
                    }
                }
                Bson::Array(arr) => {
                    for item in arr {
                        walk(item, parts, out);
                    }
                }
                _ => {}
            }
        }
        let parts: Vec<&str> = path.split('.').collect();
        let mut out = Vec::new();
        if let Some(first) = doc.get(parts[0]) {
            walk(first, &parts[1..], &mut out);
        }
        out
    }

    fn bson_contains(haystack: &Bson, needle: &Bson) -> bool {
        if haystack == needle {
            return true;
        }
        if let Bson::Array(arr) = haystack {
            return arr.iter().any(|el| el == needle);
        }
        false
    }

    fn matches_field(doc: &Document, path: &str, cond: &Bson) -> bool {
        let values = extract_path(doc, path);
        let Some(op_doc) = cond.as_document() else {
            return values.iter().any(|v| bson_contains(v, cond));
        };
        for (op, expected) in op_doc {
            let ok = match op.as_str() {
                "$eq" => values.iter().any(|v| bson_contains(v, expected)),
                "$in" => expected.as_array().is_some_and(|arr| {
                    values
                        .iter()
                        .any(|v| arr.iter().any(|item| bson_contains(v, item)))
                }),
                "$nin" => expected.as_array().is_some_and(|arr| {
                    !values
                        .iter()
                        .any(|v| arr.iter().any(|item| bson_contains(v, item)))
                }),
                "$gt" => values
                    .iter()
                    .any(|v| cmp_bson(v, expected) == Some(std::cmp::Ordering::Greater)),
                "$lt" => values
                    .iter()
                    .any(|v| cmp_bson(v, expected) == Some(std::cmp::Ordering::Less)),
                "$regex" => {
                    let pattern = expected.as_str().unwrap_or("");
                    let case_insensitive = op_doc
                        .get_str("$options")
                        .is_ok_and(|opts| opts.contains('i'));
                    let rx = regex::RegexBuilder::new(pattern)
                        .case_insensitive(case_insensitive)
                        .build()
                        .unwrap();
                    values.iter().any(|v| match v {
                        Bson::String(s) => rx.is_match(s),
                        Bson::Array(arr) => arr
                            .iter()
                            .any(|el| el.as_str().is_some_and(|s| rx.is_match(s))),
                        _ => false,
                    })
                }
                "$options" => true,
                "$elemMatch" => expected.as_document().is_some_and(|sub| {
                    values.iter().any(|v| match v {
                        Bson::Array(arr) => arr
                            .iter()
                            .any(|el| el.as_document().is_some_and(|d| matches_filter(d, sub))),
                        Bson::Document(d) => matches_filter(d, sub),
                        _ => false,
                    })
                }),
                "$exists" => {
                    let want = expected.as_bool().unwrap_or(true);
                    want != values.is_empty()
                }
                _ => true,
            };
            if !ok {
                return false;
            }
        }
        true
    }

    fn cmp_bson(a: &Bson, b: &Bson) -> Option<std::cmp::Ordering> {
        match (a, b) {
            (Bson::String(x), Bson::String(y)) => Some(x.cmp(y)),
            (Bson::DateTime(x), Bson::DateTime(y)) => Some(x.cmp(y)),
            (Bson::Int32(x), Bson::Int32(y)) => Some(x.cmp(y)),
            (Bson::Int64(x), Bson::Int64(y)) => Some(x.cmp(y)),
            _ => None,
        }
    }

    #[async_trait]
    impl MongoStorePort for MockMongo {
        async fn find_one(
            &self,
            collection: &str,
            filter: Document,
            _projection: Option<Document>,
        ) -> Result<Option<Document>, CoreError> {
            if self.fail_collection.as_deref() == Some(collection) {
                return Err(CoreError::Internal("db failure".into()));
            }
            self.recorded_filters
                .lock()
                .unwrap()
                .push((collection.to_string(), filter.clone()));
            Ok(self
                .docs_for(collection)
                .iter()
                .find(|doc| matches_filter(doc, &filter))
                .cloned())
        }

        async fn find_many(
            &self,
            collection: &str,
            filter: Document,
            options: MongoFindOptions,
        ) -> Result<Vec<Document>, CoreError> {
            if self.fail_collection.as_deref() == Some(collection) {
                return Err(CoreError::Internal("db failure".into()));
            }
            self.recorded_filters
                .lock()
                .unwrap()
                .push((collection.to_string(), filter.clone()));
            let mut rows: Vec<Document> = self
                .docs_for(collection)
                .iter()
                .filter(|doc| matches_filter(doc, &filter))
                .cloned()
                .collect();
            if let Some(sort) = options.sort {
                rows.sort_by(|a, b| {
                    for (field, dir_val) in &sort {
                        let dir = dir_val.as_i32().unwrap_or(1);
                        let va = a.get(field);
                        let vb = b.get(field);
                        let ord = match (va, vb) {
                            (Some(x), Some(y)) => {
                                cmp_bson(x, y).unwrap_or(std::cmp::Ordering::Equal)
                            }
                            (None, Some(_)) => std::cmp::Ordering::Less,
                            (Some(_), None) => std::cmp::Ordering::Greater,
                            (None, None) => std::cmp::Ordering::Equal,
                        };
                        let directed = if dir < 0 { ord.reverse() } else { ord };
                        if directed != std::cmp::Ordering::Equal {
                            return directed;
                        }
                    }
                    std::cmp::Ordering::Equal
                });
            }
            if let Some(limit) = options.limit {
                rows.truncate(limit.max(0) as usize);
            }
            Ok(rows)
        }

        async fn aggregate(&self, _c: &str, _p: Vec<Document>) -> Result<Vec<Document>, CoreError> {
            Ok(vec![])
        }

        async fn count_documents(
            &self,
            collection: &str,
            filter: Document,
        ) -> Result<u64, CoreError> {
            if self.fail_collection.as_deref() == Some(collection) {
                return Err(CoreError::Internal("db failure".into()));
            }
            Ok(self
                .docs_for(collection)
                .iter()
                .filter(|doc| matches_filter(doc, &filter))
                .count() as u64)
        }

        async fn distinct(&self, _c: &str, _f: &str, _d: Document) -> Result<Vec<Bson>, CoreError> {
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

    #[derive(Clone, Default)]
    struct MockOpenSearch {
        responses: Arc<Mutex<Vec<Result<Value, CoreError>>>>,
        recorded: Arc<Mutex<Vec<(String, Value)>>>,
    }

    impl MockOpenSearch {
        fn with_responses(responses: Vec<Result<Value, CoreError>>) -> Self {
            Self {
                responses: Arc::new(Mutex::new(responses)),
                recorded: Arc::new(Mutex::new(Vec::new())),
            }
        }
    }

    #[async_trait]
    impl OpenSearchPort for MockOpenSearch {
        async fn search(&self, index: &str, body: &Value) -> Result<Value, CoreError> {
            self.recorded
                .lock()
                .unwrap()
                .push((index.to_owned(), body.clone()));
            let mut queue = self.responses.lock().unwrap();
            if queue.is_empty() {
                Ok(json!({ "hits": { "total": { "value": 0, "relation": "eq" }, "hits": [] } }))
            } else {
                queue.remove(0)
            }
        }
    }

    fn make_app_with_opensearch(
        mongo: MockMongo,
        cache: Arc<MockCache>,
        opensearch: MockOpenSearch,
    ) -> Router {
        let mut state = test_app_state(ApiConfig::default());
        state.mongo = Arc::new(mongo);
        state.cache = cache;
        state.opensearch = Arc::new(opensearch);
        crate::router(&state).with_state(state)
    }

    fn make_app(mongo: MockMongo, cache: Arc<MockCache>) -> Router {
        make_app_with_opensearch(mongo, cache, MockOpenSearch::default())
    }

    fn req(uri: &str) -> axum::http::Request<Body> {
        Request::builder()
            .uri(uri)
            .header("x-egdata-key-id", "key_test1234")
            .header("x-egdata-key-tier", "free")
            .header("x-request-id", "req_hardware_test")
            .body(Body::empty())
            .unwrap()
    }

    async fn read_json(resp: Response) -> Value {
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).unwrap()
    }

    fn sample_hardware() -> Vec<Document> {
        let ts = bson::DateTime::from_millis(1_790_000_000_000);
        vec![
            doc! {
                "_id": "hw_cpu_core-i5-2400s",
                "kind": "cpu",
                "name": "Core i5-2400S",
                "normalizedName": "core i5-2400s",
                "aliases": ["core i5-2400s", "intel core i5-2400s", 42],
                "manufacturer": "Intel",
                "model": "Core i5-2400S",
                "variant": { "formFactor": "desktop", "vramBytes": null },
                "originatingRequirements": [{ "offerId": "stale-offer" }],
                "aiProposedSpecs": {
                    "model": "gpt-6-luna",
                    "promptVersion": "2026-10-02-v2",
                    "specs": { "cores": 4, "threads": 4 }
                },
                "verificationStatus": "unverified",
                "verifiedSpecs": null,
                "proposedMerges": [],
                "createdAt": ts,
                "updatedAt": ts,
                "__v": 1,
            },
            doc! {
                "_id": "hw_gpu_geforce-gtx-680",
                "kind": "gpu",
                "name": "GeForce GTX 680",
                "normalizedName": "geforce gtx 680",
                "aliases": ["geforce gtx 680", "gtx 680"],
                "manufacturer": "NVIDIA",
                "model": "GeForce GTX 680",
                "variant": { "formFactor": "desktop", "vramBytes": 2_147_483_648_i64 },
                "aiProposedSpecs": { "specs": { "architecture": "Kepler" } },
                "verificationStatus": "verified",
                "verifiedSpecs": { "architecture": "Kepler", "vramGb": 2 },
                "researchedSpecs": {
                    "vramBytes": {
                        "value": 2_147_483_648_i64,
                        "sourceUrls": ["https://www.techpowerup.com/gpu-specs/geforce-gtx-680.c342"],
                        "evidence": "2 GB GDDR5",
                        "observedAt": "2026-10-03T12:00:00Z",
                        "verification": "sourced"
                    },
                    "graphicsFeatures": {
                        "value": ["DirectX:11", "DirectX-feature-level:11_0", "Vulkan:1.2", "OpenGL:4.6"],
                        "sourceUrls": ["https://www.techpowerup.com/gpu-specs/geforce-gtx-680.c342"],
                        "evidence": "DX 11_0",
                        "observedAt": "2026-10-03T12:00:00Z",
                        "verification": "sourced"
                    }
                },
                "performanceEstimates": [{
                    "component": "gpu",
                    "platform": "windows",
                    "point": 45.0,
                    "lower": 33.75,
                    "upper": 56.25,
                    "label": "estimated",
                    "rationale": "Kepler flagship relative to GTX 1060 6 GB",
                    "sourceUrls": ["https://www.techpowerup.com/gpu-specs/geforce-gtx-680.c342"],
                    "modelVersion": "gpt-6-luna",
                    "promptVersion": "2026-10-03-v1",
                    "methodVersion": HARDWARE_SCORE_METHOD_VERSION,
                    "observedAt": "2026-10-03T12:00:00Z"
                }],
                "createdAt": ts,
                "updatedAt": ts,
            },
            doc! {
                "_id": "hw_other_mystery",
                "kind": "npu",
                "name": "Mystery Unit",
                "normalizedName": "mystery unit",
                "verificationStatus": "unverified",
                "createdAt": ts,
                "updatedAt": ts,
            },
        ]
    }

    #[test]
    fn serialize_hardware_entry_prefers_verified_specs_and_hides_internal_fields() {
        let docs = sample_hardware();
        let cpu = serialize_hardware_entry(&docs[0]);
        assert_eq!(cpu["id"], "hw_cpu_core-i5-2400s");
        assert_eq!(cpu["specs"], json!({ "cores": 4, "threads": 4 }));
        assert_eq!(cpu["researchedSpecs"], Value::Null);
        assert_eq!(cpu["performanceEstimates"], json!([]));
        assert_eq!(
            cpu["aliases"],
            json!(["core i5-2400s", "intel core i5-2400s"])
        );
        assert!(cpu.get("_id").is_none());
        assert!(cpu.get("aiProposedSpecs").is_none());
        assert!(cpu.get("originatingRequirements").is_none());
        assert!(cpu.get("proposedMerges").is_none());
        assert!(cpu.get("__v").is_none());

        let gpu = serialize_hardware_entry(&docs[1]);
        assert_eq!(
            gpu["specs"],
            json!({ "architecture": "Kepler", "vramGb": 2 })
        );
        assert_eq!(
            gpu["researchedSpecs"]["vramBytes"]["value"],
            2_147_483_648_i64
        );
        assert_eq!(gpu["performanceEstimates"][0]["point"], 45.0);
        assert_eq!(
            gpu["performanceEstimates"][0]["methodVersion"],
            HARDWARE_SCORE_METHOD_VERSION
        );
        assert!(gpu["performanceEstimates"][0].get("modelVersion").is_none());
        assert!(
            gpu["performanceEstimates"][0]
                .get("promptVersion")
                .is_none()
        );

        let minimal = serialize_hardware_entry(&docs[2]);
        assert_eq!(minimal["aliases"], json!([]));
        assert_eq!(minimal["specs"], Value::Null);
        assert_eq!(minimal["researchedSpecs"], Value::Null);
        assert_eq!(minimal["performanceEstimates"], json!([]));
        assert_eq!(minimal["manufacturer"], Value::Null);
    }

    #[tokio::test]
    async fn hardware_list_filters_pagination_cache_and_validation() {
        let app = make_app(
            MockMongo {
                hardware: sample_hardware(),
                ..Default::default()
            },
            Arc::new(MockCache::default()),
        );

        let page1 = app
            .clone()
            .oneshot(req("/v1/hardware?limit=1"))
            .await
            .unwrap();
        assert_eq!(page1.status(), StatusCode::OK);
        let body1 = read_json(page1).await;
        assert_eq!(body1["meta"]["count"], 1);
        assert_eq!(body1["meta"]["pagination"]["total"], 3);
        assert_eq!(body1["meta"]["pagination"]["hasMore"], true);
        assert_eq!(body1["data"][0]["id"], "hw_cpu_core-i5-2400s");
        let cursor = body1["meta"]["pagination"]["nextCursor"]
            .as_str()
            .unwrap()
            .to_string();

        // Cache hit on identical page1 request
        let cached_page1 = app
            .clone()
            .oneshot(req("/v1/hardware?limit=1"))
            .await
            .unwrap();
        assert_eq!(cached_page1.status(), StatusCode::OK);

        // Second page via cursor
        let page2 = app
            .clone()
            .oneshot(req(&format!("/v1/hardware?limit=1&cursor={cursor}")))
            .await
            .unwrap();
        assert_eq!(page2.status(), StatusCode::OK);
        let body2 = read_json(page2).await;
        assert_eq!(body2["data"][0]["id"], "hw_gpu_geforce-gtx-680");

        // Filtered query: kind + manufacturer + verificationStatus + q
        let filtered = app
            .clone()
            .oneshot(req(
                "/v1/hardware?kind=gpu&manufacturer=nvidia&verificationStatus=verified&q=gtx%20680",
            ))
            .await
            .unwrap();
        assert_eq!(filtered.status(), StatusCode::OK);
        let fbody = read_json(filtered).await;
        assert_eq!(fbody["meta"]["count"], 1);
        assert_eq!(fbody["data"][0]["id"], "hw_gpu_geforce-gtx-680");

        // Validation errors
        for bad_uri in [
            "/v1/hardware?kind=tpu",
            "/v1/hardware?manufacturer=",
            &format!("/v1/hardware?manufacturer={}", "a".repeat(65)),
            "/v1/hardware?q=",
            "/v1/hardware?unknown=1",
            "/v1/hardware?cursor=not-a-valid-cursor",
        ] {
            let resp = app.clone().oneshot(req(bad_uri)).await.unwrap();
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{bad_uri}");
        }

        // Mongo failure -> 500
        let fail_app = make_app(
            MockMongo {
                fail_collection: Some("hardware_catalog".into()),
                ..Default::default()
            },
            Arc::new(MockCache::default()),
        );
        let err = fail_app.oneshot(req("/v1/hardware")).await.unwrap();
        assert_eq!(err.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[tokio::test]
    async fn hardware_detail_handles_hit_cache_404_validation_and_error() {
        let app = make_app(
            MockMongo {
                hardware: sample_hardware(),
                ..Default::default()
            },
            Arc::new(MockCache::default()),
        );

        let ok = app
            .clone()
            .oneshot(req("/v1/hardware/hw_gpu_geforce-gtx-680"))
            .await
            .unwrap();
        assert_eq!(ok.status(), StatusCode::OK);
        let ok_body = read_json(ok).await;
        assert_eq!(ok_body["data"]["id"], "hw_gpu_geforce-gtx-680");

        // Cache hit
        let hit = app
            .clone()
            .oneshot(req("/v1/hardware/hw_gpu_geforce-gtx-680"))
            .await
            .unwrap();
        assert_eq!(hit.status(), StatusCode::OK);

        // 404 + cached 404
        for _ in 0..2 {
            let missing = app
                .clone()
                .oneshot(req("/v1/hardware/hw_gpu_missing"))
                .await
                .unwrap();
            assert_eq!(missing.status(), StatusCode::NOT_FOUND);
            assert_eq!(read_json(missing).await["code"], "HARDWARE_NOT_FOUND");
        }

        // Unknown query parameter -> 400
        let bad = app
            .clone()
            .oneshot(req("/v1/hardware/hw_gpu_geforce-gtx-680?foo=bar"))
            .await
            .unwrap();
        assert_eq!(bad.status(), StatusCode::BAD_REQUEST);

        // Mongo failure -> 500
        let fail_app = make_app(
            MockMongo {
                fail_collection: Some("hardware_catalog".into()),
                ..Default::default()
            },
            Arc::new(MockCache::default()),
        );
        let err = fail_app
            .oneshot(req("/v1/hardware/hw_gpu_geforce-gtx-680"))
            .await
            .unwrap();
        assert_eq!(err.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }

    fn relation_mock() -> MockMongo {
        let t1 = bson::DateTime::from_millis(1_790_000_000_000);
        let t2 = bson::DateTime::from_millis(1_780_000_000_000);
        MockMongo {
            hardware: sample_hardware(),
            offer_requirements: vec![
                doc! {
                    "namespace": "ns1",
                    "offerId": "offer-1",
                    "platform": "windows",
                    "processing": { "state": "normalized" },
                    "requirements": {
                        "minimum": {
                            "cpu": { "alternatives": [{ "hardwareId": "hw_cpu_core-i5-2400s" }] },
                            "gpu": { "alternatives": [{ "hardwareId": "hw_gpu_geforce-gtx-680" }] },
                        },
                        "recommended": {
                            "cpu": { "alternatives": [] },
                            "gpu": { "alternatives": [{ "hardwareId": "hw_other_mystery" }] },
                        }
                    }
                },
                doc! {
                    "namespace": "ns2",
                    "offerId": "offer-2",
                    "platform": "macos",
                    "processing": { "state": "normalized" },
                    "requirements": {
                        "minimum": { "gpu": { "alternatives": [] } },
                        "recommended": {
                            "gpu": { "alternatives": [{ "hardwareId": "hw_gpu_geforce-gtx-680" }] },
                        }
                    }
                },
                doc! {
                    "namespace": "ns3",
                    "offerId": "offer-stale",
                    "platform": "windows",
                    "processing": { "state": "stale" },
                    "requirements": {
                        "minimum": {
                            "gpu": { "alternatives": [{ "hardwareId": "hw_gpu_geforce-gtx-680" }] },
                        }
                    }
                },
            ],
            offers: vec![
                doc! {
                    "_id": "1",
                    "id": "offer-1",
                    "namespace": "ns1",
                    "title": "Alpha Game",
                    "offerType": "BASE_GAME",
                    "creationDate": t2,
                    "releaseDate": t2,
                    "lastModifiedDate": t1,
                    "items": [{ "id": "item-1", "namespace": "ns1" }],
                },
                doc! {
                    "_id": "2",
                    "id": "offer-2",
                    "namespace": "ns2",
                    "title": "Beta DLC",
                    "offerType": "DLC",
                    "creationDate": t1,
                    "releaseDate": t1,
                    "lastModifiedDate": t2,
                    "items": [],
                },
            ],
            offersubitems: vec![doc! {
                "_id": "offer-2",
                "subItems": [{ "id": "item-sub-2", "namespace": "ns2" }],
            }],
            items: vec![
                doc! {
                    "_id": "i1",
                    "id": "item-1",
                    "namespace": "ns1",
                    "title": "Alpha Base Item",
                    "entitlementType": "EXECUTABLE",
                    "status": "ACTIVE",
                    "releaseInfo": [{ "appId": "app1", "platform": ["Windows"] }],
                    "lastModifiedDate": t1,
                },
                doc! {
                    "_id": "i2",
                    "id": "item-sub-2",
                    "namespace": "ns2",
                    "title": "Beta Sub Item",
                    "entitlementType": "AUDIENCE",
                    "status": "ACTIVE",
                    "releaseInfo": [{ "appId": "app2", "platform": ["Mac"] }],
                    "lastModifiedDate": t2,
                },
                doc! {
                    "_id": "i3",
                    "id": "item-linked-2",
                    "namespace": "ns2",
                    "title": "Beta Linked Item",
                    "entitlementType": "EXECUTABLE",
                    "status": "SUNSET",
                    "linkedOffers": ["offer-2"],
                    "releaseInfo": [{ "appId": "app3", "platform": ["Windows", "Mac"] }],
                    "lastModifiedDate": t2,
                },
            ],
            prices: vec![doc! {
                "offerId": "offer-1",
                "region": "US",
                "price": { "discountPrice": 1999, "originalPrice": 1999 }
            }],
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn hardware_offers_resolves_filters_paginates_and_handles_empty_and_errors() {
        let app = make_app(relation_mock(), Arc::new(MockCache::default()));

        // Paginated GPU offers in exact mode (excludes stale offer-stale)
        let page1 = app
            .clone()
            .oneshot(req(
                "/v1/hardware/hw_gpu_geforce-gtx-680/offers?mode=exact&limit=1&country=US&locale=en-US",
            ))
            .await
            .unwrap();
        assert_eq!(page1.status(), StatusCode::OK);
        let b1 = read_json(page1).await;
        assert_eq!(b1["meta"]["count"], 1);
        assert_eq!(b1["meta"]["pagination"]["total"], 2);
        assert_eq!(b1["meta"]["compatibility"]["mode"], "exact");
        assert_eq!(b1["data"][0]["id"], "offer-1");

        // Cache hit on offers
        let cached_page1 = app
            .clone()
            .oneshot(req(
                "/v1/hardware/hw_gpu_geforce-gtx-680/offers?mode=exact&limit=1&country=US&locale=en-US",
            ))
            .await
            .unwrap();
        assert_eq!(cached_page1.status(), StatusCode::OK);
        let cursor = b1["meta"]["pagination"]["nextCursor"]
            .as_str()
            .unwrap()
            .to_string();

        let page2 = app
            .clone()
            .oneshot(req(&format!(
                "/v1/hardware/hw_gpu_geforce-gtx-680/offers?mode=exact&limit=1&country=US&locale=en-US&cursor={cursor}"
            )))
            .await
            .unwrap();
        assert_eq!(page2.status(), StatusCode::OK);
        let b2 = read_json(page2).await;
        assert_eq!(b2["data"][0]["id"], "offer-2");

        // Exact mode sort=releaseDate flips order (offer-2 has newer releaseDate t1) and paginates
        let by_release_p1 = app
            .clone()
            .oneshot(req(
                "/v1/hardware/hw_gpu_geforce-gtx-680/offers?mode=exact&sort=releaseDate&limit=1",
            ))
            .await
            .unwrap();
        assert_eq!(by_release_p1.status(), StatusCode::OK);
        let rel1 = read_json(by_release_p1).await;
        assert_eq!(rel1["data"][0]["id"], "offer-2");
        let rel_cursor = rel1["meta"]["pagination"]["nextCursor"]
            .as_str()
            .unwrap()
            .to_string();
        let by_release_p2 = app
            .clone()
            .oneshot(req(&format!(
                "/v1/hardware/hw_gpu_geforce-gtx-680/offers?mode=exact&sort=releaseDate&limit=1&cursor={rel_cursor}"
            )))
            .await
            .unwrap();
        assert_eq!(by_release_p2.status(), StatusCode::OK);
        assert_eq!(read_json(by_release_p2).await["data"][0]["id"], "offer-1");

        // Exact mode sort=creationDate flips order (offer-2 has newer creationDate t1)
        let by_creation = app
            .clone()
            .oneshot(req(
                "/v1/hardware/hw_gpu_geforce-gtx-680/offers?mode=exact&sort=creationDate&limit=2",
            ))
            .await
            .unwrap();
        assert_eq!(by_creation.status(), StatusCode::OK);
        let cb = read_json(by_creation).await;
        assert_eq!(cb["data"][0]["id"], "offer-2");
        assert_eq!(cb["data"][1]["id"], "offer-1");

        // Filter by platform, tier, offerType, title
        let filtered = app
            .clone()
            .oneshot(req(
                "/v1/hardware/hw_gpu_geforce-gtx-680/offers?mode=exact&platform=macos&tier=recommended&offerType=DLC&title=beta",
            ))
            .await
            .unwrap();
        assert_eq!(filtered.status(), StatusCode::OK);
        let fb = read_json(filtered).await;
        assert_eq!(fb["meta"]["count"], 1);
        assert_eq!(fb["data"][0]["id"], "offer-2");

        // Non-cpu/gpu kind falls back to querying both cpu & gpu paths
        let other = app
            .clone()
            .oneshot(req("/v1/hardware/hw_other_mystery/offers?mode=exact"))
            .await
            .unwrap();
        assert_eq!(other.status(), StatusCode::OK);
        assert_eq!(read_json(other).await["data"][0]["id"], "offer-1");

        // Empty match returns empty page with totalCount 0
        let empty = app
            .clone()
            .oneshot(req(
                "/v1/hardware/hw_cpu_core-i5-2400s/offers?mode=exact&platform=macos",
            ))
            .await
            .unwrap();
        assert_eq!(empty.status(), StatusCode::OK);
        let eb = read_json(empty).await;
        assert_eq!(eb["data"], json!([]));
        assert_eq!(eb["meta"]["pagination"]["total"], 0);

        // Invalid cursor even when empty -> 400
        let bad_cur = app
            .clone()
            .oneshot(req(
                "/v1/hardware/hw_cpu_core-i5-2400s/offers?mode=exact&platform=macos&cursor=bad",
            ))
            .await
            .unwrap();
        assert_eq!(bad_cur.status(), StatusCode::BAD_REQUEST);

        // Invalid enum / bounds -> 400
        for bad_uri in [
            "/v1/hardware/hw_gpu_geforce-gtx-680/offers?platform=linux",
            "/v1/hardware/hw_gpu_geforce-gtx-680/offers?tier=ultra",
            "/v1/hardware/hw_gpu_geforce-gtx-680/offers?mode=turbo",
            "/v1/hardware/hw_gpu_geforce-gtx-680/offers?sort=title",
            "/v1/hardware/hw_gpu_geforce-gtx-680/offers?sort=bogus",
            "/v1/hardware/hw_gpu_geforce-gtx-680/offers?includeGeneric=maybe",
            &format!(
                "/v1/hardware/hw_gpu_geforce-gtx-680/offers?title={}",
                "x".repeat(201)
            ),
        ] {
            let resp = app.clone().oneshot(req(bad_uri)).await.unwrap();
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{bad_uri}");
        }

        // Missing hardware -> 404 (both exact and default playable mode)
        for missing_uri in [
            "/v1/hardware/hw_missing/offers?mode=exact",
            "/v1/hardware/hw_missing/offers",
        ] {
            let missing = app.clone().oneshot(req(missing_uri)).await.unwrap();
            assert_eq!(missing.status(), StatusCode::NOT_FOUND, "{missing_uri}");
        }

        // Mongo failure on offer_requirements -> 500
        let mut fail_mongo = relation_mock();
        fail_mongo.fail_collection = Some("offer_requirements".into());
        let fail_app = make_app(fail_mongo, Arc::new(MockCache::default()));
        let err = fail_app
            .oneshot(req("/v1/hardware/hw_gpu_geforce-gtx-680/offers?mode=exact"))
            .await
            .unwrap();
        assert_eq!(err.status(), StatusCode::INTERNAL_SERVER_ERROR);

        // Mongo failure on hardware_catalog in compatibility mode -> 500
        let mut fail_hw = relation_mock();
        fail_hw.fail_collection = Some("hardware_catalog".into());
        let fail_hw_app = make_app(fail_hw, Arc::new(MockCache::default()));
        let hw_err = fail_hw_app
            .oneshot(req("/v1/hardware/hw_gpu_geforce-gtx-680/offers"))
            .await
            .unwrap();
        assert_eq!(hw_err.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[tokio::test]
    async fn hardware_offers_compatibility_modes_query_opensearch_and_paginate() {
        let mut mongo = relation_mock();
        mongo.hardware.push(doc! {
            "_id": "hw_soc_apple-m1_8gpu",
            "kind": "soc",
            "name": "Apple M1",
            "normalizedName": "apple m1",
            "manufacturer": "Apple",
            "variant": {
                "formFactor": "mobile",
                "appleSiliconConfig": { "chip": "M1", "cores": 8, "gpuCores": 8 }
            },
            "researchedSpecs": {
                "graphicsFeatures": { "value": ["Metal:3.0"] }
            },
            "performanceEstimates": [
                {
                    "component": "gpu",
                    "platform": "macos",
                    "point": 100.0,
                    "lower": 75.0,
                    "upper": 125.0,
                    "label": "estimated",
                    "methodVersion": HARDWARE_SCORE_METHOD_VERSION
                },
                {
                    "component": "cpu",
                    "platform": "macos",
                    "point": 100.0,
                    "lower": 75.0,
                    "upper": 125.0,
                    "label": "estimated",
                    "methodVersion": HARDWARE_SCORE_METHOD_VERSION
                }
            ]
        });

        let os = MockOpenSearch::with_responses(vec![
            // Page 1 (2 hits returned for limit=1 -> hasMore=true, object total)
            Ok(json!({
                "hits": {
                    "total": { "value": 2, "relation": "eq" },
                    "hits": [
                        {
                            "_source": {
                                "id": "offer-1",
                                "namespace": "ns1",
                                "title": "Alpha Game",
                                "offerType": "BASE_GAME",
                                "lastModifiedDate": "2026-09-21T00:00:00.000Z"
                            },
                            "sort": ["2026-09-21T00:00:00.000Z", "offer-1"]
                        },
                        {
                            "_source": {
                                "id": "offer-2",
                                "namespace": "ns2",
                                "title": "Beta DLC",
                                "offerType": "DLC",
                                "lastModifiedDate": "2026-09-20T00:00:00.000Z"
                            },
                            "sort": ["2026-09-20T00:00:00.000Z", "offer-2"]
                        }
                    ]
                }
            })),
            // Page 2 (1 hit, numeric total)
            Ok(json!({
                "hits": {
                    "total": 2,
                    "hits": [
                        {
                            "_source": {
                                "id": "offer-2",
                                "namespace": "ns2",
                                "title": "Beta DLC",
                                "offerType": "DLC",
                                "lastModifiedDate": "2026-09-20T00:00:00.000Z"
                            }
                        }
                    ]
                }
            })),
            // Strict mode with offerType & title (hit without sort array -> fallback cursor tuple)
            Ok(json!({
                "hits": {
                    "total": { "value": 2, "relation": "eq" },
                    "hits": [
                        {
                            "_source": {
                                "id": "offer-1",
                                "namespace": "ns1",
                                "title": "Alpha Game",
                                "offerType": "BASE_GAME",
                                "lastModifiedDate": "2026-09-21T00:00:00.000Z"
                            }
                        },
                        {
                            "_source": {
                                "id": "offer-2",
                                "namespace": "ns2",
                                "title": "Alpha Sequel",
                                "offerType": "BASE_GAME",
                                "lastModifiedDate": "2026-09-20T00:00:00.000Z"
                            }
                        }
                    ]
                }
            })),
            // Borderline mode on CPU
            Ok(json!({
                "hits": { "total": { "value": 0, "relation": "eq" }, "hits": [] }
            })),
            // SoC default macOS platform inference
            Ok(json!({
                "hits": { "total": { "value": 0, "relation": "eq" }, "hits": [] }
            })),
            // Compatibility mode sort=releaseDate
            Ok(json!({
                "hits": { "total": { "value": 0, "relation": "eq" }, "hits": [] }
            })),
            // Compatibility mode sort=creationDate
            Ok(json!({
                "hits": { "total": { "value": 0, "relation": "eq" }, "hits": [] }
            })),
            // OpenSearch failure -> 503
            Err(CoreError::Internal("opensearch down".into())),
            // Malformed OpenSearch payload -> 500
            Ok(json!({ "unexpected": true })),
        ]);
        let recorded = os.recorded.clone();
        let app = make_app_with_opensearch(mongo, Arc::new(MockCache::default()), os);

        // Default playable mode on scored GPU (GTX 680: point=45, lower=33.75, upper=56.25)
        let page1 = app
            .clone()
            .oneshot(req(
                "/v1/hardware/hw_gpu_geforce-gtx-680/offers?limit=1&country=US&locale=en-US",
            ))
            .await
            .unwrap();
        assert_eq!(page1.status(), StatusCode::OK);
        let b1 = read_json(page1).await;
        assert_eq!(b1["meta"]["count"], 1);
        assert_eq!(b1["meta"]["pagination"]["total"], 2);
        assert_eq!(b1["meta"]["pagination"]["hasMore"], true);
        assert_eq!(
            b1["meta"]["compatibility"],
            json!({
                "platform": "windows",
                "tier": "minimum",
                "mode": "playable",
                "includeGeneric": true,
                "hasScore": true
            })
        );
        assert_eq!(b1["data"][0]["id"], "offer-1");
        let cursor = b1["meta"]["pagination"]["nextCursor"]
            .as_str()
            .unwrap()
            .to_string();

        // Second page uses search_after
        let page2 = app
            .clone()
            .oneshot(req(&format!(
                "/v1/hardware/hw_gpu_geforce-gtx-680/offers?limit=1&country=US&locale=en-US&cursor={cursor}"
            )))
            .await
            .unwrap();
        assert_eq!(page2.status(), StatusCode::OK);
        let b2 = read_json(page2).await;
        assert_eq!(b2["data"][0]["id"], "offer-2");
        assert_eq!(b2["meta"]["pagination"]["total"], 2);
        assert_eq!(b2["meta"]["pagination"]["hasMore"], false);

        // Strict mode with includeGeneric=false, recommended tier, offerType, title
        let strict = app
            .clone()
            .oneshot(req(
                "/v1/hardware/hw_gpu_geforce-gtx-680/offers?mode=strict&tier=recommended&includeGeneric=false&offerType=BASE_GAME&title=alpha&limit=1",
            ))
            .await
            .unwrap();
        assert_eq!(strict.status(), StatusCode::OK);
        let sb = read_json(strict).await;
        assert_eq!(sb["meta"]["compatibility"]["mode"], "strict");
        assert_eq!(sb["meta"]["compatibility"]["tier"], "recommended");
        assert_eq!(sb["meta"]["compatibility"]["includeGeneric"], false);
        assert!(sb["meta"]["pagination"]["nextCursor"].is_string());

        // Borderline mode on unscored CPU -> empty hits, hasScore=false
        let cpu_empty = app
            .clone()
            .oneshot(req(
                "/v1/hardware/hw_cpu_core-i5-2400s/offers?mode=borderline",
            ))
            .await
            .unwrap();
        assert_eq!(cpu_empty.status(), StatusCode::OK);
        let cb = read_json(cpu_empty).await;
        assert_eq!(cb["data"], json!([]));
        assert_eq!(cb["meta"]["compatibility"]["mode"], "borderline");
        assert_eq!(cb["meta"]["compatibility"]["hasScore"], false);

        // SoC automatically defaults platform to macos
        let soc = app
            .clone()
            .oneshot(req("/v1/hardware/hw_soc_apple-m1_8gpu/offers"))
            .await
            .unwrap();
        assert_eq!(soc.status(), StatusCode::OK);
        let soc_body = read_json(soc).await;
        assert_eq!(soc_body["meta"]["compatibility"]["platform"], "macos");
        assert_eq!(soc_body["meta"]["compatibility"]["hasScore"], true);

        // OpenSearch compatibility sort=releaseDate and sort=creationDate
        let os_rel = app
            .clone()
            .oneshot(req(
                "/v1/hardware/hw_gpu_geforce-gtx-680/offers?sort=releaseDate",
            ))
            .await
            .unwrap();
        assert_eq!(os_rel.status(), StatusCode::OK);
        let os_creation = app
            .clone()
            .oneshot(req(
                "/v1/hardware/hw_gpu_geforce-gtx-680/offers?sort=creationDate",
            ))
            .await
            .unwrap();
        assert_eq!(os_creation.status(), StatusCode::OK);

        // Invalid search cursor -> 400
        let bad_cur = app
            .clone()
            .oneshot(req(
                "/v1/hardware/hw_gpu_geforce-gtx-680/offers?cursor=not-a-valid-cursor",
            ))
            .await
            .unwrap();
        assert_eq!(bad_cur.status(), StatusCode::BAD_REQUEST);

        // OpenSearch failure -> 503 SEARCH_UNAVAILABLE
        let down = app
            .clone()
            .oneshot(req(
                "/v1/hardware/hw_gpu_geforce-gtx-680/offers?platform=macos",
            ))
            .await
            .unwrap();
        assert_eq!(down.status(), StatusCode::SERVICE_UNAVAILABLE);

        // Malformed OpenSearch response -> 500
        let bad_os = app
            .clone()
            .oneshot(req(
                "/v1/hardware/hw_gpu_geforce-gtx-680/offers?platform=macos&tier=recommended",
            ))
            .await
            .unwrap();
        assert_eq!(bad_os.status(), StatusCode::INTERNAL_SERVER_ERROR);

        // Inspect recorded OpenSearch queries
        let queries = recorded.lock().unwrap();
        assert_eq!(queries[0].0, "egdata.offers");
        let q0 = queries[0].1.to_string();
        assert!(
            q0.contains(r#""requirements.windows.minimum.computed.gpuScore.point":{"lte":45.0}"#)
        );
        assert!(q0.contains("effectiveVramBytes"));
        assert!(q0.contains("directxVersion"));
        assert_eq!(
            queries[1].1["search_after"],
            json!(["2026-09-21T00:00:00.000Z", "offer-1"])
        );
        let q2 = queries[2].1.to_string();
        assert!(q2.contains(
            r#""requirements.windows.recommended.computed.gpuScore.upper":{"lte":33.75}"#
        ));
        assert!(q2.contains("offerType.keyword"));
        assert!(q2.contains("multi_match"));
        assert!(!q2.contains("gpuGenericOnly"));
        let q4 = queries[4].1.to_string();
        assert!(q4.contains("requirements.macos.minimum.computed.gpuScore.point"));
        assert!(q4.contains("requirements.macos.minimum.computed.cpuScore.point"));
        assert_eq!(
            queries[5].1["sort"],
            json!([
                { "releaseDate": { "order": "desc", "missing": "_last" } },
                { "id.keyword": { "order": "asc", "missing": "_last" } }
            ])
        );
        assert_eq!(
            queries[6].1["sort"],
            json!([
                { "creationDate": { "order": "desc", "missing": "_last" } },
                { "id.keyword": { "order": "asc", "missing": "_last" } }
            ])
        );
    }

    #[tokio::test]
    async fn hardware_items_resolves_direct_sub_and_linked_items_with_filters() {
        let app = make_app(relation_mock(), Arc::new(MockCache::default()));

        // All items linked to offers referencing gtx-680 (item-1, item-sub-2, item-linked-2)
        let page1 = app
            .clone()
            .oneshot(req("/v1/hardware/hw_gpu_geforce-gtx-680/items?limit=2"))
            .await
            .unwrap();
        assert_eq!(page1.status(), StatusCode::OK);
        let b1 = read_json(page1).await;
        assert_eq!(b1["meta"]["count"], 2);
        assert_eq!(b1["meta"]["pagination"]["total"], 3);

        // Cache hit on items
        let cached_page1 = app
            .clone()
            .oneshot(req("/v1/hardware/hw_gpu_geforce-gtx-680/items?limit=2"))
            .await
            .unwrap();
        assert_eq!(cached_page1.status(), StatusCode::OK);
        let cursor = b1["meta"]["pagination"]["nextCursor"]
            .as_str()
            .unwrap()
            .to_string();

        let page2 = app
            .clone()
            .oneshot(req(&format!(
                "/v1/hardware/hw_gpu_geforce-gtx-680/items?limit=2&cursor={cursor}"
            )))
            .await
            .unwrap();
        assert_eq!(page2.status(), StatusCode::OK);
        let b2 = read_json(page2).await;
        assert_eq!(b2["meta"]["count"], 1);

        // Filter by platform, tier, entitlementType, status, platforms, title
        let filtered = app
            .clone()
            .oneshot(req(
                "/v1/hardware/hw_gpu_geforce-gtx-680/items?platform=macos&tier=recommended&entitlementType=EXECUTABLE&status=SUNSET&platforms=Windows&title=Linked",
            ))
            .await
            .unwrap();
        assert_eq!(filtered.status(), StatusCode::OK);
        let fb = read_json(filtered).await;
        assert_eq!(fb["meta"]["count"], 1);
        assert_eq!(fb["data"][0]["id"], "item-linked-2");

        // Empty offer_requirements match
        let empty = app
            .clone()
            .oneshot(req(
                "/v1/hardware/hw_cpu_core-i5-2400s/items?tier=recommended",
            ))
            .await
            .unwrap();
        assert_eq!(empty.status(), StatusCode::OK);
        let eb = read_json(empty).await;
        assert_eq!(eb["data"], json!([]));
        assert_eq!(eb["meta"]["pagination"]["total"], 0);

        // Invalid cursor even when empty -> 400
        let bad_cur = app
            .clone()
            .oneshot(req(
                "/v1/hardware/hw_cpu_core-i5-2400s/items?tier=recommended&cursor=bad",
            ))
            .await
            .unwrap();
        assert_eq!(bad_cur.status(), StatusCode::BAD_REQUEST);

        // Invalid enum / bounds -> 400
        for bad_uri in [
            "/v1/hardware/hw_gpu_geforce-gtx-680/items?platform=linux",
            "/v1/hardware/hw_gpu_geforce-gtx-680/items?tier=ultra",
            &format!(
                "/v1/hardware/hw_gpu_geforce-gtx-680/items?title={}",
                "x".repeat(201)
            ),
        ] {
            let resp = app.clone().oneshot(req(bad_uri)).await.unwrap();
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{bad_uri}");
        }

        // Linked-offers-only path (no direct items and no subitems)
        let mut linked_only = relation_mock();
        linked_only.offers.clear();
        linked_only.offersubitems.clear();
        let linked_app = make_app(linked_only, Arc::new(MockCache::default()));
        let linked_resp = linked_app
            .oneshot(req("/v1/hardware/hw_gpu_geforce-gtx-680/items"))
            .await
            .unwrap();
        assert_eq!(linked_resp.status(), StatusCode::OK);
        let lb = read_json(linked_resp).await;
        assert_eq!(lb["data"][0]["id"], "item-linked-2");

        // Missing hardware -> 404
        let missing = app
            .clone()
            .oneshot(req("/v1/hardware/hw_missing/items"))
            .await
            .unwrap();
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);

        // Mongo failure on offersubitems -> 500
        let mut fail_mongo = relation_mock();
        fail_mongo.fail_collection = Some("offersubitems".into());
        let fail_app = make_app(fail_mongo, Arc::new(MockCache::default()));
        let err = fail_app
            .oneshot(req("/v1/hardware/hw_gpu_geforce-gtx-680/items"))
            .await
            .unwrap();
        assert_eq!(err.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[tokio::test]
    async fn hardware_offers_forwards_multiple_offer_types_to_scry() {
        #[derive(Default)]
        struct MockScry {
            requests: Mutex<Vec<Value>>,
        }

        #[async_trait]
        impl egdata_core::ports::ScryPort for MockScry {
            async fn search_offers(&self, _: &Value) -> Result<Value, CoreError> {
                Ok(json!({ "hits": [] }))
            }
            async fn search_facets(&self, _: &Value) -> Result<Value, CoreError> {
                Ok(json!({ "facets": {} }))
            }
            async fn autocomplete(
                &self,
                _: &str,
                _: usize,
                _: &str,
                _: &str,
                _: Option<&str>,
            ) -> Result<Value, CoreError> {
                Ok(json!({ "hits": [] }))
            }
            async fn multisearch_offers(&self, _: &Value) -> Result<Value, CoreError> {
                Ok(json!({ "hits": [] }))
            }
            async fn multisearch_items(&self, _: &Value) -> Result<Value, CoreError> {
                Ok(json!({ "hits": [] }))
            }
            async fn multisearch_sellers(&self, _: &Value) -> Result<Value, CoreError> {
                Ok(json!({ "hits": [] }))
            }
            async fn search_free_games(&self, _: &Value) -> Result<Value, CoreError> {
                Ok(json!({ "hits": [] }))
            }
            async fn search_hardware(&self, req: &Value) -> Result<Value, CoreError> {
                self.requests.lock().unwrap().push(req.clone());
                Ok(json!({
                    "total": 1,
                    "hasMore": false,
                    "hits": [{ "id": "offer-1", "title": "Game", "offerType": "BASE_GAME" }],
                    "tookMs": 2
                }))
            }
            async fn search_semantic(&self, _: &Value) -> Result<Value, CoreError> {
                Ok(json!({ "hits": [] }))
            }
            async fn search_changelog(&self, _: &Value) -> Result<Value, CoreError> {
                Ok(json!({ "hits": [] }))
            }
        }

        let scry = Arc::new(MockScry::default());
        let mut state = test_app_state(ApiConfig {
            search_backend: SearchBackend::Scry,
            ..Default::default()
        });
        state.mongo = Arc::new(relation_mock());
        state.cache = Arc::new(MockCache::default());
        state.scry = scry.clone();
        let app = crate::router(&state).with_state(state);

        let resp = app
            .oneshot(req(
                "/v1/hardware/hw_gpu_geforce-gtx-680/offers?offerType=BASE_GAME,DLC",
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = read_json(resp).await;
        assert_eq!(body["data"][0]["id"], "offer-1");

        let recorded = scry.requests.lock().unwrap();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0]["offerTypes"], json!(["BASE_GAME", "DLC"]));
        assert!(recorded[0].get("offerType").is_none());
    }
}

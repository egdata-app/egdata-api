//! Historical promotional sale lookup (`GET /v1/sales/history`).
//!
//! Aggregates discounted offers from `pricev2_historical` for a named
//! promotional rule, caches the regional sale summary in Redis, and serves
//! cursor-paginated localized offers with both live and historical sale pricing.

use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap};

use axum::{
    extract::{Request, State},
    http::Uri,
    response::Response,
};
use bson::{Bson, Document, doc};
use chrono::{DateTime, Utc};
use egdata_core::{ports::MongoFindOptions, v1::*};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{
    RouteGroup,
    helpers::{parse_validated_query, read_response, v1_cache_get, v1_cache_key, v1_cache_set},
    offers,
    system::{
        internal_error, localize_ordered_rows, serialize_stored_localized_offer, stored_string_key,
        stored_text,
    },
};
use crate::state::AppState;

const SUMMARY_TTL: u64 = 3600;
const MAX_NAME_LEN: usize = 200;
const MAX_Q_LEN: usize = 120;
const MAX_PAGE_LIMIT: u32 = 50;
const OFFER_PROJECTION_CHUNK_SIZE: usize = 2000;
const COVER_CANDIDATE_LIMIT: usize = 50;
const WIDE_IMAGE_TYPES: &[&str] = &[
    "OfferImageWide",
    "DieselGameBoxWide",
    "DieselStoreFrontWide",
    "Featured",
];
const SORT_FIELDS: &[&str] = &["discountPct", "price", "releaseDate", "title"];
const SORT_DIRS: &[&str] = &["asc", "desc"];

pub fn route_group(prefix: &str) -> RouteGroup {
    RouteGroup::new(prefix).get("/sales/history", get_sale_history)
}

async fn get_sale_history(State(state): State<AppState>, request: Request) -> Response {
    let result = load_sale_history(&state, request.uri()).await;
    read_response(&request, result)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SortBy {
    DiscountPct,
    Price,
    ReleaseDate,
    Title,
}

impl SortBy {
    fn parse(raw: Option<&str>) -> Option<Self> {
        match raw {
            None | Some("discountPct") => Some(Self::DiscountPct),
            Some("price") => Some(Self::Price),
            Some("releaseDate") => Some(Self::ReleaseDate),
            Some("title") => Some(Self::Title),
            Some(_) => None,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::DiscountPct => "discountPct",
            Self::Price => "price",
            Self::ReleaseDate => "releaseDate",
            Self::Title => "title",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SortDir {
    Asc,
    Desc,
}

impl SortDir {
    fn parse(raw: Option<&str>) -> Option<Self> {
        match raw {
            None | Some("desc") => Some(Self::Desc),
            Some("asc") => Some(Self::Asc),
            Some(_) => None,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Asc => "asc",
            Self::Desc => "desc",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SaleHistorySummary {
    start_date: Option<String>,
    end_date: Option<String>,
    cover_image: Option<String>,
    items: Vec<SaleHistoryItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SaleHistoryItem {
    offer_id: String,
    original_price: i64,
    discount_price: i64,
    discount: i64,
    discount_pct: i64,
    currency_code: String,
}

#[derive(Debug, Clone)]
struct SaleSortableEntry<'a> {
    item: &'a SaleHistoryItem,
    title: Option<String>,
    title_lower: Option<String>,
    release_date_ms: Option<i64>,
}

#[derive(Debug, Clone)]
struct CursorKey {
    discount_pct: i64,
    discount_price: i64,
    release_date_ms: Option<i64>,
    title: Option<String>,
    title_lower: Option<String>,
    offer_id: String,
}

fn validate_query_params(params: &BTreeMap<String, String>) -> Vec<ProblemIssue> {
    let mut issues = Vec::new();
    let mut push_issue = |field: &str, code: &str, message: String| {
        issues.push(ProblemIssue {
            parameter: Some(field.into()),
            pointer: Some(format!("/{field}")),
            code: code.into(),
            message,
        });
    };

    match params.get("name").map(|s| trim_js_whitespace(s)) {
        None => push_issue(
            "name",
            "INVALID_TYPE",
            "Invalid input: expected string, received undefined".into(),
        ),
        Some("") => push_issue(
            "name",
            "TOO_SMALL",
            "Too small: expected string to have >=1 characters".into(),
        ),
        Some(trimmed) if trimmed.encode_utf16().count() > MAX_NAME_LEN => push_issue(
            "name",
            "TOO_BIG",
            format!("Too big: expected string to have <={MAX_NAME_LEN} characters"),
        ),
        Some(_) => {}
    }

    if params
        .get("q")
        .is_some_and(|raw| trim_js_whitespace(raw).encode_utf16().count() > MAX_Q_LEN)
    {
        push_issue(
            "q",
            "TOO_BIG",
            format!("Too big: expected string to have <={MAX_Q_LEN} characters"),
        );
    }

    if let Some(sort_by) = params.get("sortBy")
        && !SORT_FIELDS.contains(&sort_by.as_str())
    {
        push_issue(
            "sortBy",
            "INVALID_VALUE",
            "Invalid option: expected one of \"discountPct\"|\"price\"|\"releaseDate\"|\"title\""
                .into(),
        );
    }

    if let Some(sort_dir) = params.get("sortDir")
        && !SORT_DIRS.contains(&sort_dir.as_str())
    {
        push_issue(
            "sortDir",
            "INVALID_VALUE",
            "Invalid option: expected one of \"asc\"|\"desc\"".into(),
        );
    }

    issues
}

async fn load_sale_history(state: &AppState, uri: &Uri) -> Result<(Value, Value), ProblemError> {
    let query = parse_validated_query(
        uri,
        &[
            "name", "q", "sortBy", "sortDir", "country", "locale", "limit", "cursor",
        ],
        validate_query_params,
    )?;

    let name = query
        .get("name")
        .map(|s| trim_js_whitespace(s).to_owned())
        .unwrap_or_default();
    let q = query
        .get("q")
        .map(|s| trim_js_whitespace(s))
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let sort_by =
        SortBy::parse(query.get("sortBy").map(String::as_str)).unwrap_or(SortBy::DiscountPct);
    let sort_dir =
        SortDir::parse(query.get("sortDir").map(String::as_str)).unwrap_or(SortDir::Desc);
    let region = regional_params(
        query.get("country").map(String::as_str),
        query.get("locale").map(String::as_str),
    )?;
    let page = parse_pagination_map(&query, MAX_PAGE_LIMIT)?;

    let binding = offers::binding(
        "sales.history",
        BTreeMap::from([("name".into(), json!(name)), ("q".into(), json!(q))]),
        &format!("{}:{},offerId:asc", sort_by.as_str(), sort_dir.as_str()),
        &region,
        page.limit,
    );

    let cursor_tuple = page
        .cursor
        .as_deref()
        .map(|raw| {
            cursor::decode_search_cursor(
                raw,
                &binding,
                state.config.v1_cursor_secret.as_deref(),
                (state.now)().timestamp_millis(),
            )
        })
        .transpose()?;
    let cursor_key = cursor_tuple
        .as_deref()
        .map(|tuple| parse_cursor_key(tuple, sort_by))
        .transpose()?;

    let summary = load_or_cache_summary(state, &name, &region.region).await?;

    let mut entries = if q.is_some() || matches!(sort_by, SortBy::Title | SortBy::ReleaseDate) {
        let projections = fetch_offer_projections(state, &summary.items).await?;
        let q_lower = q.as_deref().map(str::to_lowercase);
        summary
            .items
            .iter()
            .filter_map(|item| {
                let (title, release_date_ms) = projections
                    .get(&item.offer_id)
                    .cloned()
                    .unwrap_or((None, None));
                let title_lower = title.as_deref().map(str::to_lowercase);
                if let Some(ref needle) = q_lower
                    && !title_lower
                        .as_deref()
                        .is_some_and(|hay| hay.contains(needle))
                {
                    return None;
                }
                Some(SaleSortableEntry {
                    item,
                    title,
                    title_lower,
                    release_date_ms,
                })
            })
            .collect::<Vec<_>>()
    } else {
        summary
            .items
            .iter()
            .map(|item| SaleSortableEntry {
                item,
                title: None,
                title_lower: None,
                release_date_ms: None,
            })
            .collect::<Vec<_>>()
    };

    entries.sort_by(|a, b| cmp_entries(a, b, sort_by, sort_dir));
    let total = entries.len();

    let post_cursor: Vec<SaleSortableEntry<'_>> = if let Some(ref key) = cursor_key {
        entries
            .into_iter()
            .filter(|entry| cmp_entry_to_cursor(entry, key, sort_by, sort_dir) == Ordering::Greater)
            .take(page.limit as usize + 1)
            .collect()
    } else {
        entries.into_iter().take(page.limit as usize + 1).collect()
    };

    let trimmed = trim_page(post_cursor, page.limit as usize);
    let page_ids: Vec<&str> = trimmed
        .items
        .iter()
        .map(|entry| entry.item.offer_id.as_str())
        .collect();

    let (ordered_offers, prices_by_id) =
        fetch_page_offers_and_prices(state, &page_ids, &region.region).await?;

    let mut ordered_rows = Vec::with_capacity(trimmed.items.len());
    for entry in &trimmed.items {
        if let Some(offer_doc) = ordered_offers.get(&entry.item.offer_id) {
            ordered_rows.push((entry.item, offer_doc));
        }
    }

    let offer_refs: Vec<&Document> = ordered_rows.iter().map(|(_, doc)| *doc).collect();
    let localized = if offer_refs.is_empty() {
        Vec::new()
    } else {
        localize_ordered_rows(state, &offer_refs, &region.locale).await?
    };

    let mut data = Vec::with_capacity(ordered_rows.len());
    for ((item, offer_doc), localized_val) in ordered_rows.iter().zip(&localized) {
        let live_price = prices_by_id.get(&item.offer_id).cloned();
        let mut serialized =
            serialize_stored_localized_offer(offer_doc, localized_val, live_price)?;
        serialized["salePrice"] = json!({
            "originalPrice": item.original_price,
            "discountPrice": item.discount_price,
            "discount": item.discount,
            "discountPct": item.discount_pct,
            "currencyCode": item.currency_code,
        });
        data.push(serialized);
    }

    let cover_image = summary.cover_image.clone().or_else(|| {
        ordered_rows
            .iter()
            .filter(|(_, doc)| doc.get("offerType").and_then(stored_text) == Some("BASE_GAME"))
            .find_map(|(_, doc)| extract_wide_image_url(doc))
    });

    let next_cursor = if trimmed.has_more
        && let Some(last) = trimmed.items.last()
    {
        let sort_val = match sort_by {
            SortBy::DiscountPct => json!(last.item.discount_pct),
            SortBy::Price => json!(last.item.discount_price),
            SortBy::ReleaseDate => last
                .release_date_ms
                .map(|ms| json!(ms))
                .unwrap_or(Value::Null),
            SortBy::Title => last.title.as_ref().map(|t| json!(t)).unwrap_or(Value::Null),
        };
        Some(cursor::encode_search_cursor(
            &binding,
            &[sort_val, json!(last.item.offer_id)],
            state.config.v1_cursor_secret.as_deref(),
            (state.now)().timestamp_millis(),
            &[],
        )?)
    } else {
        None
    };

    let sum_pct: i64 = summary.items.iter().map(|i| i.discount_pct).sum();
    let average_discount_pct =
        ((sum_pct as f64 / summary.items.len() as f64) * 10.0).round() / 10.0;

    let meta = json!({
        "country": region.country,
        "region": region.region,
        "locale": region.locale,
        "sale": {
            "name": name,
            "startDate": summary.start_date,
            "endDate": summary.end_date,
            "offerCount": summary.items.len(),
            "averageDiscountPct": average_discount_pct,
            "coverImage": cover_image,
        },
        "pagination": page_meta(page.limit, trimmed.has_more, next_cursor).with_total(total),
    });

    Ok((Value::Array(data), meta))
}

async fn load_or_cache_summary(
    state: &AppState,
    name: &str,
    region: &str,
) -> Result<SaleHistorySummary, ProblemError> {
    let cache_key = v1_cache_key(
        "sale-history.summary",
        &BTreeMap::from([("name", json!(name)), ("region", json!(region))]),
    );
    if let Some(cached) = v1_cache_get(state.cache.as_ref(), &cache_key).await
        && let Ok(summary) = serde_json::from_value::<SaleHistorySummary>(cached)
        && !summary.items.is_empty()
    {
        return Ok(summary);
    }

    let summary = compute_sale_summary(state, name, region).await?;
    if let Ok(value) = serde_json::to_value(&summary) {
        v1_cache_set(state.cache.as_ref(), &cache_key, &value, SUMMARY_TTL).await;
    }
    Ok(summary)
}

async fn compute_sale_summary(
    state: &AppState,
    name: &str,
    region: &str,
) -> Result<SaleHistorySummary, ProblemError> {
    let pipeline = vec![
        doc! {
            "$match": {
                "appliedRules.name": name,
                "region": region,
                "price.discount": { "$gt": 0 },
                "price.originalPrice": { "$gt": 0 },
                "price.discountPrice": { "$gt": 0 },
            }
        },
        doc! {
            "$group": {
                "_id": "$offerId",
                "originalPrice": { "$max": "$price.originalPrice" },
                "discountPrice": { "$min": "$price.discountPrice" },
                "currencyCode": { "$first": "$price.currencyCode" },
                "minUpdatedAt": { "$min": "$updatedAt" },
                "maxUpdatedAt": { "$max": "$updatedAt" },
                "ruleStartDate": { "$min": { "$min": "$appliedRules.startDate" } },
                "ruleEndDate": { "$max": { "$max": "$appliedRules.endDate" } },
            }
        },
    ];

    let rows = state
        .mongo
        .aggregate("pricev2_historical", pipeline)
        .await
        .map_err(|_| internal_error())?;

    let mut items = Vec::with_capacity(rows.len());
    let mut earliest_rule_start: Option<DateTime<Utc>> = None;
    let mut latest_rule_end: Option<DateTime<Utc>> = None;
    let mut earliest_updated: Option<DateTime<Utc>> = None;
    let mut latest_updated: Option<DateTime<Utc>> = None;

    for row in &rows {
        let Some(id_bson) = row
            .get("_id")
            .filter(|v| !matches!(v, Bson::Null | Bson::Undefined))
        else {
            continue;
        };
        let offer_id = stored_string_key(Some(id_bson))?;
        let offer_id = offer_id.trim().to_owned();
        if offer_id.is_empty() {
            continue;
        }
        let Some(original_price) = bson_i64(row.get("originalPrice")).filter(|&v| v > 0) else {
            continue;
        };
        let Some(discount_price) = bson_i64(row.get("discountPrice")).filter(|&v| v > 0) else {
            continue;
        };
        let discount = (original_price - discount_price).max(0);
        let discount_pct = ((discount as f64 / original_price as f64) * 100.0).round() as i64;
        let currency_code = row
            .get("currencyCode")
            .and_then(stored_text)
            .unwrap_or("")
            .to_owned();

        if let Some(dt) = bson_to_utc(row.get("ruleStartDate")) {
            earliest_rule_start = Some(match earliest_rule_start {
                Some(prev) => prev.min(dt),
                None => dt,
            });
        }
        if let Some(dt) = bson_to_utc(row.get("ruleEndDate")) {
            latest_rule_end = Some(match latest_rule_end {
                Some(prev) => prev.max(dt),
                None => dt,
            });
        }
        if let Some(dt) = bson_to_utc(row.get("minUpdatedAt")) {
            earliest_updated = Some(match earliest_updated {
                Some(prev) => prev.min(dt),
                None => dt,
            });
        }
        if let Some(dt) = bson_to_utc(row.get("maxUpdatedAt")) {
            latest_updated = Some(match latest_updated {
                Some(prev) => prev.max(dt),
                None => dt,
            });
        }

        items.push(SaleHistoryItem {
            offer_id,
            original_price,
            discount_price,
            discount,
            discount_pct,
            currency_code,
        });
    }

    if items.is_empty() {
        return Err(not_found(
            "SALE_NOT_FOUND",
            "No historical sale found with this name.",
        ));
    }

    let start_date = earliest_rule_start
        .or(earliest_updated)
        .map(serialization::js_iso_datetime);
    let end_date = latest_rule_end
        .or(latest_updated)
        .map(serialization::js_iso_datetime);
    let cover_image = fetch_cover_image(state, &items).await?;

    Ok(SaleHistorySummary {
        start_date,
        end_date,
        cover_image,
        items,
    })
}

async fn fetch_cover_image(
    state: &AppState,
    items: &[SaleHistoryItem],
) -> Result<Option<String>, ProblemError> {
    let mut ranked: Vec<&SaleHistoryItem> = items.iter().collect();
    ranked.sort_by(|a, b| {
        b.discount_pct
            .cmp(&a.discount_pct)
            .then_with(|| b.original_price.cmp(&a.original_price))
            .then_with(|| a.offer_id.cmp(&b.offer_id))
    });
    let candidate_ids: Vec<&str> = ranked
        .into_iter()
        .take(COVER_CANDIDATE_LIMIT)
        .map(|item| item.offer_id.as_str())
        .collect();
    if candidate_ids.is_empty() {
        return Ok(None);
    }

    let docs = state
        .mongo
        .find_many(
            "offers",
            doc! {
                "id": { "$in": &candidate_ids },
                "offerType": "BASE_GAME",
            },
            MongoFindOptions {
                projection: Some(doc! { "id": 1, "offerType": 1, "keyImages": 1 }),
                ..Default::default()
            },
        )
        .await
        .map_err(|_| internal_error())?;

    let mut urls_by_id: HashMap<String, String> = HashMap::new();
    for doc in &docs {
        if let Some(id) = doc.get("id").and_then(stored_text)
            && let Some(url) = extract_wide_image_url(doc)
        {
            urls_by_id.insert(id.to_owned(), url);
        }
    }

    Ok(candidate_ids
        .into_iter()
        .find_map(|id| urls_by_id.remove(id)))
}

fn extract_wide_image_url(doc: &Document) -> Option<String> {
    let images = doc.get_array("keyImages").ok()?;
    for &wanted_type in WIDE_IMAGE_TYPES {
        for image in images {
            let Some(obj) = image.as_document() else {
                continue;
            };
            if obj.get("type").and_then(stored_text) == Some(wanted_type)
                && let Some(url) = obj.get("url").and_then(stored_text)
                && !url.is_empty()
            {
                return Some(url.to_owned());
            }
        }
    }
    None
}

async fn fetch_offer_projections(
    state: &AppState,
    items: &[SaleHistoryItem],
) -> Result<HashMap<String, (Option<String>, Option<i64>)>, ProblemError> {
    let mut projections = HashMap::with_capacity(items.len());
    let ids: Vec<&str> = items.iter().map(|i| i.offer_id.as_str()).collect();
    for chunk in ids.chunks(OFFER_PROJECTION_CHUNK_SIZE) {
        let docs = state
            .mongo
            .find_many(
                "offers",
                doc! { "id": { "$in": chunk } },
                MongoFindOptions {
                    projection: Some(doc! { "id": 1, "title": 1, "releaseDate": 1 }),
                    ..Default::default()
                },
            )
            .await
            .map_err(|_| internal_error())?;
        for doc in docs {
            let Some(id) = doc.get("id").and_then(stored_text) else {
                continue;
            };
            let title = doc.get("title").and_then(stored_text).map(str::to_owned);
            let release_date_ms =
                bson_to_utc(doc.get("releaseDate")).map(|dt| dt.timestamp_millis());
            projections.insert(id.to_owned(), (title, release_date_ms));
        }
    }
    Ok(projections)
}

async fn fetch_page_offers_and_prices(
    state: &AppState,
    page_ids: &[&str],
    region: &str,
) -> Result<(HashMap<String, Document>, HashMap<String, Document>), ProblemError> {
    if page_ids.is_empty() {
        return Ok((HashMap::new(), HashMap::new()));
    }
    let (offer_docs, price_docs) = tokio::try_join!(
        state.mongo.find_many(
            "offers",
            doc! { "id": { "$in": page_ids } },
            MongoFindOptions::default(),
        ),
        state.mongo.find_many(
            "pricev2",
            doc! { "offerId": { "$in": page_ids }, "region": region },
            MongoFindOptions::default(),
        ),
    )
    .map_err(|_| internal_error())?;

    let mut offers_by_id = HashMap::with_capacity(offer_docs.len());
    for doc in offer_docs {
        if let Some(id) = doc.get("id").and_then(stored_text) {
            offers_by_id.insert(id.to_owned(), doc);
        }
    }
    let mut prices_by_id = HashMap::with_capacity(price_docs.len());
    for doc in price_docs {
        if let Some(id) = doc.get("offerId").and_then(stored_text) {
            prices_by_id.insert(id.to_owned(), doc);
        }
    }
    Ok((offers_by_id, prices_by_id))
}

fn cmp_ordered<T: Ord>(a: T, b: T, dir: SortDir) -> Ordering {
    match dir {
        SortDir::Asc => a.cmp(&b),
        SortDir::Desc => b.cmp(&a),
    }
}

fn cmp_opt_ordered<T: Ord>(a: Option<T>, b: Option<T>, dir: SortDir) -> Ordering {
    match (a, b) {
        (Some(a), Some(b)) => cmp_ordered(a, b, dir),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    }
}

fn cmp_opt_ref_ordered(a: Option<&str>, b: Option<&str>, dir: SortDir) -> Ordering {
    match (a, b) {
        (Some(a), Some(b)) => cmp_ordered(a, b, dir),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    }
}

fn cmp_entries(
    a: &SaleSortableEntry<'_>,
    b: &SaleSortableEntry<'_>,
    sort_by: SortBy,
    sort_dir: SortDir,
) -> Ordering {
    let primary = match sort_by {
        SortBy::DiscountPct => cmp_ordered(a.item.discount_pct, b.item.discount_pct, sort_dir),
        SortBy::Price => cmp_ordered(a.item.discount_price, b.item.discount_price, sort_dir),
        SortBy::ReleaseDate => cmp_opt_ordered(a.release_date_ms, b.release_date_ms, sort_dir),
        SortBy::Title => {
            cmp_opt_ref_ordered(a.title_lower.as_deref(), b.title_lower.as_deref(), sort_dir)
                .then_with(|| cmp_opt_ref_ordered(a.title.as_deref(), b.title.as_deref(), sort_dir))
        }
    };
    primary.then_with(|| a.item.offer_id.cmp(&b.item.offer_id))
}

fn cmp_entry_to_cursor(
    entry: &SaleSortableEntry<'_>,
    cursor: &CursorKey,
    sort_by: SortBy,
    sort_dir: SortDir,
) -> Ordering {
    let primary = match sort_by {
        SortBy::DiscountPct => cmp_ordered(entry.item.discount_pct, cursor.discount_pct, sort_dir),
        SortBy::Price => cmp_ordered(entry.item.discount_price, cursor.discount_price, sort_dir),
        SortBy::ReleaseDate => {
            cmp_opt_ordered(entry.release_date_ms, cursor.release_date_ms, sort_dir)
        }
        SortBy::Title => cmp_opt_ref_ordered(
            entry.title_lower.as_deref(),
            cursor.title_lower.as_deref(),
            sort_dir,
        )
        .then_with(|| {
            cmp_opt_ref_ordered(entry.title.as_deref(), cursor.title.as_deref(), sort_dir)
        }),
    };
    primary.then_with(|| entry.item.offer_id.cmp(&cursor.offer_id))
}

fn invalid_cursor() -> ProblemError {
    bad_request(
        "INVALID_CURSOR",
        "The cursor is malformed. Use the `nextCursor` value from a previous response.",
        None,
    )
}

fn parse_cursor_key(tuple: &[Value], sort_by: SortBy) -> Result<CursorKey, ProblemError> {
    if tuple.len() != 2 {
        return Err(invalid_cursor());
    }
    let Some(offer_id) = tuple[1].as_str().filter(|s| !s.is_empty()) else {
        return Err(invalid_cursor());
    };
    let mut key = CursorKey {
        discount_pct: 0,
        discount_price: 0,
        release_date_ms: None,
        title: None,
        title_lower: None,
        offer_id: offer_id.to_owned(),
    };
    match sort_by {
        SortBy::DiscountPct => {
            key.discount_pct = tuple[0].as_i64().ok_or_else(invalid_cursor)?;
        }
        SortBy::Price => {
            key.discount_price = tuple[0].as_i64().ok_or_else(invalid_cursor)?;
        }
        SortBy::ReleaseDate => {
            if !tuple[0].is_null() {
                key.release_date_ms = Some(tuple[0].as_i64().ok_or_else(invalid_cursor)?);
            }
        }
        SortBy::Title => {
            if !tuple[0].is_null() {
                let title = tuple[0].as_str().ok_or_else(invalid_cursor)?;
                key.title_lower = Some(title.to_lowercase());
                key.title = Some(title.to_owned());
            }
        }
    }
    Ok(key)
}

fn bson_i64(value: Option<&Bson>) -> Option<i64> {
    match value {
        Some(Bson::Int32(n)) => Some(i64::from(*n)),
        Some(Bson::Int64(n)) => Some(*n),
        Some(Bson::Double(f)) if f.is_finite() => Some(*f as i64),
        Some(Bson::Decimal128(d)) => d.to_string().parse::<i64>().ok(),
        _ => None,
    }
}

fn bson_to_utc(value: Option<&Bson>) -> Option<DateTime<Utc>> {
    match value {
        Some(Bson::DateTime(dt)) => Some(dt.to_chrono()),
        Some(Bson::String(s) | Bson::Symbol(s)) => serialization::parse_stored_timestamp(s),
        Some(Bson::Document(doc)) => doc.get("$date").and_then(|v| bson_to_utc(Some(v))),
        Some(Bson::Int64(ms)) => DateTime::from_timestamp_millis(*ms),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{state::ApiConfig, test_support::test_app_state};
    use async_trait::async_trait;
    use axum::{body::Body, http::StatusCode};
    use bson::DateTime as BsonDateTime;
    use egdata_core::{
        error::CoreError,
        ports::{MongoFindOptions, MongoStorePort, ResponseCachePort},
    };
    use std::str::FromStr;
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering as AtomicOrdering},
    };
    use tower::ServiceExt;

    #[derive(Default)]
    struct MockMongo {
        aggregate_rows: Mutex<Vec<Document>>,
        offers: Mutex<Vec<Document>>,
        prices: Mutex<Vec<Document>>,
        aggregate_calls: AtomicUsize,
        find_many_offers_calls: AtomicUsize,
        fail_aggregate: bool,
        fail_offers_find: bool,
        fail_prices_find: bool,
    }

    impl MockMongo {
        fn with_sample_data() -> Self {
            let mock = Self::default();
            *mock.aggregate_rows.lock().unwrap() = vec![
                doc! {
                    "_id": "offer-1",
                    "originalPrice": 6000_i32,
                    "discountPrice": 1500_i32,
                    "currencyCode": "USD",
                    "minUpdatedAt": BsonDateTime::from_millis(1_732_100_000_000),
                    "maxUpdatedAt": BsonDateTime::from_millis(1_732_200_000_000),
                    "ruleStartDate": BsonDateTime::from_millis(1_732_000_000_000),
                    "ruleEndDate": BsonDateTime::from_millis(1_733_000_000_000),
                },
                doc! {
                    "_id": "offer-2",
                    "originalPrice": 4000_i32,
                    "discountPrice": 2000_i32,
                    "currencyCode": "USD",
                    "minUpdatedAt": BsonDateTime::from_millis(1_732_050_000_000),
                    "maxUpdatedAt": BsonDateTime::from_millis(1_732_500_000_000),
                    "ruleStartDate": BsonDateTime::from_millis(1_731_900_000_000),
                    "ruleEndDate": BsonDateTime::from_millis(1_733_100_000_000),
                },
                doc! {
                    "_id": "offer-3",
                    "originalPrice": 2000_i32,
                    "discountPrice": 1500_i32,
                    "currencyCode": "USD",
                    "minUpdatedAt": BsonDateTime::from_millis(1_732_150_000_000),
                    "maxUpdatedAt": BsonDateTime::from_millis(1_732_400_000_000),
                },
            ];
            *mock.offers.lock().unwrap() = vec![
                doc! {
                    "id": "offer-1",
                    "namespace": "ns-1",
                    "title": "Beta Quest",
                    "offerType": "DLC",
                    "releaseDate": BsonDateTime::from_millis(1_700_000_000_000),
                    "keyImages": [
                        { "type": "OfferImageWide", "url": "https://cdn.example/dlc-wide.png" }
                    ],
                },
                doc! {
                    "id": "offer-2",
                    "namespace": "ns-2",
                    "title": "Alpha Chronicles",
                    "offerType": "BASE_GAME",
                    "releaseDate": BsonDateTime::from_millis(1_720_000_000_000),
                    "keyImages": [
                        { "type": "Featured", "url": "https://cdn.example/alpha-featured.png" },
                        { "type": "DieselGameBoxWide", "url": "https://cdn.example/alpha-wide.png" }
                    ],
                },
                doc! {
                    "id": "offer-3",
                    "namespace": "ns-3",
                    "title": "Zeta Horizon",
                    "offerType": "BASE_GAME",
                    "releaseDate": BsonDateTime::from_millis(1_680_000_000_000),
                    "keyImages": [
                        { "type": "OfferImageWide", "url": "https://cdn.example/zeta-wide.png" }
                    ],
                },
            ];
            *mock.prices.lock().unwrap() = vec![
                doc! {
                    "offerId": "offer-1",
                    "region": "US",
                    "price": { "originalPrice": 6000_i32, "discountPrice": 6000_i32, "discount": 0_i32, "currencyCode": "USD" },
                    "updatedAt": BsonDateTime::from_millis(1_740_000_000_000),
                },
                doc! {
                    "offerId": "offer-2",
                    "region": "US",
                    "price": { "originalPrice": 4000_i32, "discountPrice": 4000_i32, "discount": 0_i32, "currencyCode": "USD" },
                    "updatedAt": BsonDateTime::from_millis(1_740_000_000_000),
                },
            ];
            mock
        }
    }

    fn matches_in_and_eq(doc: &Document, filter: &Document) -> bool {
        for (key, value) in filter {
            if let Some(sub) = value.as_document()
                && let Ok(arr) = sub.get_array("$in")
            {
                let Some(doc_val) = doc.get(key) else {
                    return false;
                };
                if !arr.contains(doc_val) {
                    return false;
                }
                continue;
            }
            if doc.get(key) != Some(value) {
                return false;
            }
        }
        true
    }

    #[async_trait]
    impl MongoStorePort for MockMongo {
        async fn find_one(
            &self,
            _collection: &str,
            _filter: Document,
            _projection: Option<Document>,
        ) -> Result<Option<Document>, CoreError> {
            Ok(None)
        }

        async fn find_many(
            &self,
            collection: &str,
            filter: Document,
            _options: MongoFindOptions,
        ) -> Result<Vec<Document>, CoreError> {
            match collection {
                "offers" => {
                    self.find_many_offers_calls
                        .fetch_add(1, AtomicOrdering::Relaxed);
                    if self.fail_offers_find {
                        return Err(CoreError::Internal("simulated offers error".into()));
                    }
                    Ok(self
                        .offers
                        .lock()
                        .unwrap()
                        .iter()
                        .filter(|d| matches_in_and_eq(d, &filter))
                        .cloned()
                        .collect())
                }
                "pricev2" => {
                    if self.fail_prices_find {
                        return Err(CoreError::Internal("simulated prices error".into()));
                    }
                    Ok(self
                        .prices
                        .lock()
                        .unwrap()
                        .iter()
                        .filter(|d| matches_in_and_eq(d, &filter))
                        .cloned()
                        .collect())
                }
                _ => Ok(vec![]),
            }
        }

        async fn aggregate(
            &self,
            collection: &str,
            _pipeline: Vec<Document>,
        ) -> Result<Vec<Document>, CoreError> {
            if collection == "pricev2_historical" {
                self.aggregate_calls.fetch_add(1, AtomicOrdering::Relaxed);
                if self.fail_aggregate {
                    return Err(CoreError::Internal("simulated aggregate error".into()));
                }
                return Ok(self.aggregate_rows.lock().unwrap().clone());
            }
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
        ) -> Result<Vec<Bson>, CoreError> {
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
        let mut state = test_app_state(ApiConfig {
            v1_cursor_secret: Some("test-cursor-secret-0123456789abcdef".into()),
            ..Default::default()
        });
        state.mongo = mongo;
        state.cache = cache;
        crate::routes().router.with_state(state)
    }

    fn req(uri: &str) -> Request {
        Request::get(uri)
            .header("x-egdata-key-id", "key_test")
            .header("x-egdata-key-tier", "free")
            .header("x-request-id", "req_sale_history_test")
            .body(Body::empty())
            .unwrap()
    }

    async fn read_json(resp: Response) -> Value {
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[tokio::test]
    async fn validation_rejects_missing_blank_too_long_and_invalid_sort_params() {
        let app = make_app(
            Arc::new(MockMongo::default()),
            Arc::new(MockCache::default()),
        );

        for uri in [
            "/v1/sales/history",
            "/v1/sales/history?name=%20%20%20",
            &format!("/v1/sales/history?name={}", "a".repeat(201)),
            &format!("/v1/sales/history?name=WinterSale&q={}", "b".repeat(121)),
            "/v1/sales/history?name=WinterSale&sortBy=bogus",
            "/v1/sales/history?name=WinterSale&sortDir=sideways",
            "/v1/sales/history?name=WinterSale&unknown=1",
        ] {
            let resp = app.clone().oneshot(req(uri)).await.unwrap();
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "uri={uri}");
            let body = read_json(resp).await;
            assert_eq!(body["code"], "INVALID_QUERY", "uri={uri}");
        }
    }

    #[tokio::test]
    async fn returns_404_when_no_historical_sale_matches() {
        let mongo = Arc::new(MockMongo::default());
        let cache = Arc::new(MockCache::default());
        let app = make_app(mongo, cache.clone());

        let resp = app
            .oneshot(req("/v1/sales/history?name=NonExistentSale"))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        let body = read_json(resp).await;
        assert_eq!(body["code"], "SALE_NOT_FOUND");
        assert!(cache.entries.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn returns_sale_summary_cover_image_and_hits_cache_on_repeat() {
        let mongo = Arc::new(MockMongo::with_sample_data());
        let cache = Arc::new(MockCache::default());
        let app = make_app(mongo.clone(), cache.clone());

        let resp1 = app
            .clone()
            .oneshot(req("/v1/sales/history?name=Holiday%20Sale%202024"))
            .await
            .unwrap();
        assert_eq!(resp1.status(), StatusCode::OK);
        let body1 = read_json(resp1).await;

        assert_eq!(mongo.aggregate_calls.load(AtomicOrdering::Relaxed), 1);
        assert_eq!(body1["meta"]["country"], "US");
        assert_eq!(body1["meta"]["region"], "US");
        assert_eq!(body1["meta"]["locale"], "en-US");
        assert_eq!(body1["meta"]["sale"]["name"], "Holiday Sale 2024");
        assert_eq!(body1["meta"]["sale"]["offerCount"], 3);
        // (75 + 50 + 25) / 3 = 50.0
        assert_eq!(body1["meta"]["sale"]["averageDiscountPct"], 50);
        // Top-discounted BASE_GAME is offer-2 (50% vs offer-3 25%); offer-1 is DLC.
        // DieselGameBoxWide beats Featured on offer-2.
        assert_eq!(
            body1["meta"]["sale"]["coverImage"],
            "https://cdn.example/alpha-wide.png"
        );
        assert_eq!(
            body1["meta"]["sale"]["startDate"],
            "2024-11-18T03:20:00.000Z"
        );
        assert_eq!(body1["meta"]["sale"]["endDate"], "2024-12-02T00:40:00.000Z");
        assert_eq!(body1["meta"]["pagination"]["total"], 3);
        assert_eq!(body1["meta"]["pagination"]["hasMore"], false);

        // Default order is discountPct:desc -> offer-1 (75%), offer-2 (50%), offer-3 (25%)
        let ids: Vec<&str> = body1["data"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, vec!["offer-1", "offer-2", "offer-3"]);
        assert_eq!(body1["data"][0]["salePrice"]["discountPct"], 75);
        assert_eq!(body1["data"][0]["salePrice"]["discount"], 4500);
        assert_eq!(body1["data"][0]["salePrice"]["currencyCode"], "USD");
        // Live pricev2 attached where available
        assert_eq!(body1["data"][0]["price"]["price"]["discountPrice"], 6000);

        // Repeat request uses cached summary without re-running aggregation
        let resp2 = app
            .oneshot(req("/v1/sales/history?name=Holiday%20Sale%202024"))
            .await
            .unwrap();
        assert_eq!(resp2.status(), StatusCode::OK);
        assert_eq!(mongo.aggregate_calls.load(AtomicOrdering::Relaxed), 1);
    }

    #[tokio::test]
    async fn supports_all_four_sort_fields_in_asc_and_desc_and_q_filter() {
        let mongo = Arc::new(MockMongo::with_sample_data());
        let cache = Arc::new(MockCache::default());
        let app = make_app(mongo, cache);

        let expected_orders = [
            ("discountPct", "desc", vec!["offer-1", "offer-2", "offer-3"]),
            ("discountPct", "asc", vec!["offer-3", "offer-2", "offer-1"]),
            ("price", "desc", vec!["offer-2", "offer-1", "offer-3"]),
            ("price", "asc", vec!["offer-1", "offer-3", "offer-2"]),
            ("title", "asc", vec!["offer-2", "offer-1", "offer-3"]),
            ("title", "desc", vec!["offer-3", "offer-1", "offer-2"]),
            ("releaseDate", "desc", vec!["offer-2", "offer-1", "offer-3"]),
            ("releaseDate", "asc", vec!["offer-3", "offer-1", "offer-2"]),
        ];

        for (sort_by, sort_dir, expected_ids) in expected_orders {
            let uri = format!(
                "/v1/sales/history?name=Holiday%20Sale&sortBy={sort_by}&sortDir={sort_dir}"
            );
            let resp = app.clone().oneshot(req(&uri)).await.unwrap();
            assert_eq!(resp.status(), StatusCode::OK, "uri={uri}");
            let body = read_json(resp).await;
            let ids: Vec<&str> = body["data"]
                .as_array()
                .unwrap()
                .iter()
                .map(|item| item["id"].as_str().unwrap())
                .collect();
            assert_eq!(ids, expected_ids, "sortBy={sort_by} sortDir={sort_dir}");
        }

        // Case-insensitive title filtering via `q`
        let filtered_resp = app
            .clone()
            .oneshot(req("/v1/sales/history?name=Holiday%20Sale&q=alpha"))
            .await
            .unwrap();
        assert_eq!(filtered_resp.status(), StatusCode::OK);
        let filtered_body = read_json(filtered_resp).await;
        assert_eq!(filtered_body["meta"]["sale"]["offerCount"], 3);
        assert_eq!(filtered_body["meta"]["pagination"]["total"], 1);
        assert_eq!(filtered_body["data"][0]["id"], "offer-2");
    }

    #[tokio::test]
    async fn cursor_pagination_advances_pages_and_rejects_mismatched_or_invalid_cursors() {
        let mongo = Arc::new(MockMongo::with_sample_data());
        let cache = Arc::new(MockCache::default());
        let app = make_app(mongo, cache);

        let page1_resp = app
            .clone()
            .oneshot(req("/v1/sales/history?name=Holiday%20Sale&limit=2"))
            .await
            .unwrap();
        assert_eq!(page1_resp.status(), StatusCode::OK);
        let page1 = read_json(page1_resp).await;
        assert_eq!(page1["meta"]["pagination"]["hasMore"], true);
        assert_eq!(page1["meta"]["pagination"]["total"], 3);
        assert_eq!(page1["data"].as_array().unwrap().len(), 2);
        assert_eq!(page1["data"][0]["id"], "offer-1");
        assert_eq!(page1["data"][1]["id"], "offer-2");

        let next_cursor = page1["meta"]["pagination"]["nextCursor"].as_str().unwrap();
        let page2_uri = format!(
            "/v1/sales/history?name=Holiday%20Sale&limit=2&cursor={}",
            url::form_urlencoded::byte_serialize(next_cursor.as_bytes()).collect::<String>()
        );
        let page2_resp = app.clone().oneshot(req(&page2_uri)).await.unwrap();
        assert_eq!(page2_resp.status(), StatusCode::OK);
        let page2 = read_json(page2_resp).await;
        assert_eq!(page2["meta"]["pagination"]["hasMore"], false);
        assert_eq!(page2["meta"]["pagination"]["nextCursor"], Value::Null);
        assert_eq!(page2["data"].as_array().unwrap().len(), 1);
        assert_eq!(page2["data"][0]["id"], "offer-3");

        // Cursor from discountPct rejected on sortBy=title
        let mismatch_uri = format!(
            "/v1/sales/history?name=Holiday%20Sale&limit=2&sortBy=title&cursor={}",
            url::form_urlencoded::byte_serialize(next_cursor.as_bytes()).collect::<String>()
        );
        let mismatch_resp = app.clone().oneshot(req(&mismatch_uri)).await.unwrap();
        assert_eq!(mismatch_resp.status(), StatusCode::BAD_REQUEST);
        assert_eq!(read_json(mismatch_resp).await["code"], "CURSOR_MISMATCH");

        // Malformed cursor rejected
        let bad_resp = app
            .oneshot(req(
                "/v1/sales/history?name=Holiday%20Sale&cursor=not.a.cursor",
            ))
            .await
            .unwrap();
        assert_eq!(bad_resp.status(), StatusCode::BAD_REQUEST);
        assert_eq!(read_json(bad_resp).await["code"], "INVALID_CURSOR");
    }

    #[tokio::test]
    async fn falls_back_to_updated_at_when_rule_dates_are_absent_and_handles_mongo_errors() {
        let mongo = Arc::new(MockMongo::default());
        *mongo.aggregate_rows.lock().unwrap() = vec![doc! {
            "_id": "offer-x",
            "originalPrice": 1000_i64,
            "discountPrice": 500_i64,
            "currencyCode": "EUR",
            "minUpdatedAt": "2024-07-01T00:00:00.000Z",
            "maxUpdatedAt": "2024-07-15T12:00:00.000Z",
        }];
        *mongo.offers.lock().unwrap() = vec![doc! {
            "id": "offer-x",
            "namespace": "ns-x",
            "title": "Fallback Offer",
            "offerType": "BASE_GAME",
            "keyImages": [{ "type": "DieselStoreFrontWide", "url": "https://cdn.example/sf-wide.png" }],
        }];
        let cache = Arc::new(MockCache::default());
        let app = make_app(mongo, cache);

        let resp = app
            .oneshot(req("/v1/sales/history?name=Summer%20Sale&country=DE"))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = read_json(resp).await;
        assert_eq!(body["meta"]["region"], "EURO");
        assert_eq!(
            body["meta"]["sale"]["startDate"],
            "2024-07-01T00:00:00.000Z"
        );
        assert_eq!(body["meta"]["sale"]["endDate"], "2024-07-15T12:00:00.000Z");
        assert_eq!(
            body["meta"]["sale"]["coverImage"],
            "https://cdn.example/sf-wide.png"
        );

        // Mongo aggregate error -> 500
        let err_mongo = Arc::new(MockMongo {
            fail_aggregate: true,
            ..Default::default()
        });
        let err_app = make_app(err_mongo, Arc::new(MockCache::default()));
        let err_resp = err_app
            .oneshot(req("/v1/sales/history?name=Broken%20Sale"))
            .await
            .unwrap();
        assert_eq!(err_resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(read_json(err_resp).await["code"], "INTERNAL_ERROR");

        // Mongo offers error -> 500
        let err_offers_mongo = Arc::new(MockMongo::with_sample_data());
        let mut offers_fail = MockMongo::with_sample_data();
        offers_fail.fail_offers_find = true;
        drop(err_offers_mongo);
        let err_offers_app = make_app(Arc::new(offers_fail), Arc::new(MockCache::default()));
        let err_offers_resp = err_offers_app
            .oneshot(req("/v1/sales/history?name=Broken%20Offers"))
            .await
            .unwrap();
        assert_eq!(err_offers_resp.status(), StatusCode::INTERNAL_SERVER_ERROR);

        // Mongo prices error -> 500
        let mut prices_fail = MockMongo::with_sample_data();
        prices_fail.fail_prices_find = true;
        let err_prices_app = make_app(Arc::new(prices_fail), Arc::new(MockCache::default()));
        let err_prices_resp = err_prices_app
            .oneshot(req("/v1/sales/history?name=Broken%20Prices"))
            .await
            .unwrap();
        assert_eq!(err_prices_resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[tokio::test]
    async fn handles_title_and_release_date_cursors_empty_q_matches_and_cursor_validation() {
        let mongo = Arc::new(MockMongo::with_sample_data());
        // Add an offer with missing title/releaseDate and an offer missing from `offers`
        mongo.aggregate_rows.lock().unwrap().push(doc! {
            "_id": "offer-4-missing-meta",
            "originalPrice": bson::Decimal128::from_str("1000").unwrap(),
            "discountPrice": 500.0_f64,
            "currencyCode": "USD",
            "minUpdatedAt": { "$date": 1_732_160_000_000_i64 },
            "maxUpdatedAt": { "$date": "2024-11-22T00:00:00.000Z" },
        });
        mongo.offers.lock().unwrap().push(doc! {
            "id": "offer-4-missing-meta",
            "namespace": "ns-4",
            "offerType": "DLC",
        });

        let cache = Arc::new(MockCache::default());
        let app = make_app(mongo, cache);

        // Title cursor pagination (page 1 -> page 2, nulls last)
        let title_p1 = read_json(
            app.clone()
                .oneshot(req(
                    "/v1/sales/history?name=Sale&sortBy=title&sortDir=asc&limit=2",
                ))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(title_p1["meta"]["pagination"]["hasMore"], true);
        let c1 = title_p1["meta"]["pagination"]["nextCursor"]
            .as_str()
            .unwrap();
        let title_p2 = read_json(
            app.clone()
                .oneshot(req(&format!(
                    "/v1/sales/history?name=Sale&sortBy=title&sortDir=asc&limit=2&cursor={}",
                    url::form_urlencoded::byte_serialize(c1.as_bytes()).collect::<String>()
                )))
                .await
                .unwrap(),
        )
        .await;
        let p2_ids: Vec<&str> = title_p2["data"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v["id"].as_str().unwrap())
            .collect();
        assert_eq!(p2_ids, vec!["offer-3", "offer-4-missing-meta"]);

        // Release date cursor pagination (page 1 -> page 2)
        let rd_p1 = read_json(
            app.clone()
                .oneshot(req(
                    "/v1/sales/history?name=Sale&sortBy=releaseDate&sortDir=desc&limit=2",
                ))
                .await
                .unwrap(),
        )
        .await;
        let rd_c1 = rd_p1["meta"]["pagination"]["nextCursor"].as_str().unwrap();
        let rd_p2 = read_json(
            app.clone()
                .oneshot(req(&format!(
                    "/v1/sales/history?name=Sale&sortBy=releaseDate&sortDir=desc&limit=2&cursor={}",
                    url::form_urlencoded::byte_serialize(rd_c1.as_bytes()).collect::<String>()
                )))
                .await
                .unwrap(),
        )
        .await;
        let rd_p2_ids: Vec<&str> = rd_p2["data"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v["id"].as_str().unwrap())
            .collect();
        assert_eq!(rd_p2_ids, vec!["offer-3", "offer-4-missing-meta"]);

        // Price cursor pagination
        let pr_p1 = read_json(
            app.clone()
                .oneshot(req(
                    "/v1/sales/history?name=Sale&sortBy=price&sortDir=asc&limit=2",
                ))
                .await
                .unwrap(),
        )
        .await;
        let pr_c1 = pr_p1["meta"]["pagination"]["nextCursor"].as_str().unwrap();
        let pr_p2_resp = app
            .clone()
            .oneshot(req(&format!(
                "/v1/sales/history?name=Sale&sortBy=price&sortDir=asc&limit=2&cursor={}",
                url::form_urlencoded::byte_serialize(pr_c1.as_bytes()).collect::<String>()
            )))
            .await
            .unwrap();
        assert_eq!(pr_p2_resp.status(), StatusCode::OK);

        // `q` matching 0 offers returns empty data with total=0 while preserving sale metadata
        let empty_q = read_json(
            app.clone()
                .oneshot(req("/v1/sales/history?name=Sale&q=NoSuchTitleAnywhere"))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(empty_q["data"], json!([]));
        assert_eq!(empty_q["meta"]["pagination"]["total"], 0);
        assert_eq!(empty_q["meta"]["pagination"]["hasMore"], false);
        assert_eq!(empty_q["meta"]["sale"]["offerCount"], 4);

        // Direct unit checks for parse_cursor_key and extract_wide_image_url edge cases
        assert!(parse_cursor_key(&[json!(10)], SortBy::DiscountPct).is_err());
        assert!(parse_cursor_key(&[json!(10), json!("")], SortBy::DiscountPct).is_err());
        assert!(parse_cursor_key(&[json!("bad"), json!("o1")], SortBy::DiscountPct).is_err());
        assert!(parse_cursor_key(&[json!("bad"), json!("o1")], SortBy::Price).is_err());
        assert!(parse_cursor_key(&[json!("bad"), json!("o1")], SortBy::ReleaseDate).is_err());
        assert!(parse_cursor_key(&[json!(123), json!("o1")], SortBy::Title).is_err());
        assert!(parse_cursor_key(&[Value::Null, json!("o1")], SortBy::ReleaseDate).is_ok());
        assert!(parse_cursor_key(&[Value::Null, json!("o1")], SortBy::Title).is_ok());
        assert_eq!(
            extract_wide_image_url(&doc! {
                "keyImages": [
                    null,
                    { "type": "OfferImageWide", "url": "" },
                    { "type": "Featured", "url": "https://cdn.example/feat.png" }
                ]
            }),
            Some("https://cdn.example/feat.png".to_string())
        );
        assert_eq!(extract_wide_image_url(&doc! {}), None);
    }
}

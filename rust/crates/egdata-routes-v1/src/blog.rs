//! Blog article listing and detail routes (`GET /v1/blog`, `GET /v1/blog/{slug}`).

use std::collections::BTreeMap;
use std::sync::LazyLock;

use axum::{
    extract::{Path, Request, State},
    http::{HeaderMap, HeaderValue, Method, Uri, header},
    response::Response,
};
use bson::{Bson, Document, doc};
use chrono::DateTime;
use egdata_core::{
    bson_json::bson_to_js_json,
    ports::MongoFindOptions,
    v1::{
        CursorBinding, CursorSortTuple, CursorSortValue, MongoSortField, NullsOrder, ProblemError,
        ProblemIssue, SortDirection, bad_request, decode_cursor_with, encode_cursor_with,
        mongo_keyset_filter, mongo_sort_spec, not_found, page_meta, parse_pagination_map,
        require_id_param,
        serialization::{bson_iso_or_null, stored_identifier},
        trim_js_whitespace, trim_page,
    },
};
use egdata_http_core::middleware::origin_auth::sha256_secure_eq;
use serde_json::{Map, Value, json};

use super::{
    RouteGroup,
    catalog_list::{PageRead, counted_page},
    helpers::{
        V1RequestContext, json_envelope_response, parse_strict_query_uri, parse_validated_query,
        problem_response, v1_cache_get, v1_cache_key, v1_cache_set,
    },
    system::internal_error,
};
use crate::state::AppState;

const COLLECTION: &str = "blog-articles";
const LIST_TTL: u64 = 60;
const DETAIL_TTL: u64 = 120;
const LIST_ORDERING: &str = "publishedAt:desc,date:desc,_id:desc";
const MAX_TAG_LENGTH: usize = 100;
const MAX_OFFER_ID_LENGTH: usize = 128;

pub const BLOG_ARTICLE_TYPES: &[&str] = &[
    "free-games",
    "deals",
    "news",
    "rankings",
    "backend-spotlight",
    "roundup",
    "monthly-stats",
];

static BLOG_SORT: LazyLock<[MongoSortField; 3]> = LazyLock::new(|| {
    [
        MongoSortField::new("publishedAt", SortDirection::Desc, NullsOrder::Last),
        MongoSortField::new("date", SortDirection::Desc, NullsOrder::Last),
        MongoSortField::new("_id", SortDirection::Desc, NullsOrder::Last),
    ]
});

/// Mounts the blog routes under `prefix` (`/v1`).
pub fn route_group(prefix: &str) -> RouteGroup {
    RouteGroup::new(prefix)
        .get("/blog", list_articles)
        .get("/blog/sitemap.xml", get_blog_sitemap)
        .get("/blog/{slug}", get_article)
}

fn request_id(request: &Request) -> String {
    request
        .extensions()
        .get::<V1RequestContext>()
        .map(|ctx| ctx.request_id.clone())
        .unwrap_or_default()
}

fn finish(request: &Request, result: Result<Value, ProblemError>, no_store: bool) -> Response {
    let req_id = request_id(request);
    let mut response = match result {
        Ok(envelope) => {
            json_envelope_response(request.method(), request.uri().path(), &req_id, envelope)
        }
        Err(error) => problem_response(&error, request.uri().path(), Some(&req_id)),
    };
    if no_store {
        response.headers_mut().insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("private, no-store"),
        );
    }
    response
}

fn validate_list_query(params: &BTreeMap<String, String>) -> Vec<ProblemIssue> {
    let mut issues = Vec::new();
    if let Some(article_type) = params.get("articleType")
        && !BLOG_ARTICLE_TYPES.contains(&article_type.as_str())
    {
        let choices = BLOG_ARTICLE_TYPES
            .iter()
            .map(|value| format!("\"{value}\""))
            .collect::<Vec<_>>()
            .join("|");
        issues.push(ProblemIssue {
            parameter: Some("articleType".into()),
            pointer: Some("/articleType".into()),
            code: "INVALID_VALUE".into(),
            message: format!("Invalid option: expected one of {choices}"),
        });
    }
    for (field, max_len) in [("tag", MAX_TAG_LENGTH), ("offerId", MAX_OFFER_ID_LENGTH)] {
        if let Some(raw) = params.get(field) {
            let trimmed = trim_js_whitespace(raw);
            if trimmed.is_empty() {
                issues.push(ProblemIssue {
                    parameter: Some(field.into()),
                    pointer: Some(format!("/{field}")),
                    code: "TOO_SMALL".into(),
                    message: "Too small: expected string to have >=1 characters".into(),
                });
            } else if trimmed.encode_utf16().count() > max_len {
                issues.push(ProblemIssue {
                    parameter: Some(field.into()),
                    pointer: Some(format!("/{field}")),
                    code: "TOO_BIG".into(),
                    message: format!("Too big: expected string to have <={max_len} characters"),
                });
            }
        }
    }
    issues
}

fn parse_cursor_datetime(value: &CursorSortValue) -> Result<Bson, ProblemError> {
    match value {
        CursorSortValue::Null => Ok(Bson::Null),
        CursorSortValue::String(raw) => DateTime::parse_from_rfc3339(raw)
            .map(|dt| Bson::DateTime(bson::DateTime::from_chrono(dt.to_utc())))
            .map_err(|_| bad_request("INVALID_CURSOR", "The cursor sort tuple is invalid.", None)),
        CursorSortValue::Number(_) => Err(bad_request(
            "INVALID_CURSOR",
            "The cursor sort tuple is invalid.",
            None,
        )),
    }
}

fn parse_cursor_id(value: &CursorSortValue) -> Result<Bson, ProblemError> {
    match value {
        CursorSortValue::Null => Ok(Bson::Null),
        CursorSortValue::String(raw) => Ok(Bson::String(raw.clone())),
        CursorSortValue::Number(_) => Err(bad_request(
            "INVALID_CURSOR",
            "The cursor sort tuple is invalid.",
            None,
        )),
    }
}

fn cursor_keyset_filter(tuple: &[CursorSortValue]) -> Result<Document, ProblemError> {
    if tuple.len() != 3 {
        return Err(bad_request(
            "INVALID_CURSOR",
            "The cursor sort tuple is invalid.",
            None,
        ));
    }
    let bson_tuple = [
        parse_cursor_datetime(&tuple[0])?,
        parse_cursor_datetime(&tuple[1])?,
        parse_cursor_id(&tuple[2])?,
    ];
    mongo_keyset_filter(&*BLOG_SORT, &bson_tuple)
}

fn doc_date_iso(doc: &Document, field: &str) -> Option<String> {
    doc.get(field).and_then(bson_iso_or_null)
}

fn doc_cursor_tuple(doc: &Document) -> CursorSortTuple {
    vec![
        CursorSortValue::from(doc_date_iso(doc, "publishedAt")),
        CursorSortValue::from(doc_date_iso(doc, "date")),
        CursorSortValue::from(doc.get("_id").and_then(stored_identifier)),
    ]
}

fn serialize_string_array(value: Option<&Bson>) -> Value {
    match value {
        Some(Bson::Array(items)) => Value::Array(items.iter().map(bson_to_js_json).collect()),
        _ => Value::Array(Vec::new()),
    }
}

fn serialize_games(value: Option<&Bson>) -> Value {
    let Some(Bson::Array(items)) = value else {
        return Value::Array(Vec::new());
    };
    let games = items
        .iter()
        .filter_map(|entry| entry.as_document())
        .map(|game| {
            json!({
                "offerId": game.get("offerId").map(bson_to_js_json).unwrap_or(Value::Null),
                "namespace": game.get("namespace").map(bson_to_js_json).unwrap_or(Value::Null),
                "title": game.get("title").map(bson_to_js_json).unwrap_or(Value::Null),
            })
        })
        .collect();
    Value::Array(games)
}

fn serialize_sources(value: Option<&Bson>) -> Value {
    let Some(Bson::Array(items)) = value else {
        return Value::Array(Vec::new());
    };
    let sources = items
        .iter()
        .filter_map(|entry| entry.as_document())
        .map(|source| {
            json!({
                "label": source.get("label").map(bson_to_js_json).unwrap_or(Value::Null),
                "url": source.get("url").map(bson_to_js_json).unwrap_or(Value::Null),
            })
        })
        .collect();
    Value::Array(sources)
}

fn serialize_promotion(value: Option<&Bson>) -> Option<Value> {
    let promo = value.and_then(Bson::as_document)?;
    let str_or_null = |key: &str| {
        promo
            .get(key)
            .and_then(Bson::as_str)
            .map_or(Value::Null, |s| Value::String(s.to_owned()))
    };
    Some(json!({
        "kind": str_or_null("kind"),
        "partner": str_or_null("partner"),
        "disclosure": str_or_null("disclosure"),
    }))
}

fn serialize_blog_article(doc: &Document, include_content: bool) -> Value {
    let field = |name: &str| doc.get(name).map(bson_to_js_json).unwrap_or(Value::Null);
    let date = |name: &str| doc_date_iso(doc, name).map_or(Value::Null, Value::String);
    let promotion = serialize_promotion(doc.get("promotion"));
    let is_promoted = doc
        .get("isPromoted")
        .and_then(Bson::as_bool)
        .unwrap_or(promotion.is_some());
    let mut out = Map::with_capacity(if include_content { 19 } else { 18 });
    out.insert(
        "_id".into(),
        doc.get("_id")
            .and_then(stored_identifier)
            .map_or(Value::Null, Value::String),
    );
    out.insert("slug".into(), field("slug"));
    out.insert("title".into(), field("title"));
    out.insert("summary".into(), field("summary"));
    if include_content {
        out.insert("content".into(), field("content"));
    }
    out.insert("coverImage".into(), field("coverImage"));
    out.insert("articleType".into(), field("articleType"));
    out.insert("tags".into(), serialize_string_array(doc.get("tags")));
    out.insert("games".into(), serialize_games(doc.get("games")));
    out.insert("sources".into(), serialize_sources(doc.get("sources")));
    out.insert("readingTimeMinutes".into(), field("readingTimeMinutes"));
    out.insert("status".into(), field("status"));
    out.insert("date".into(), date("date"));
    out.insert("publishedAt".into(), date("publishedAt"));
    out.insert("version".into(), field("version"));
    out.insert("isPromoted".into(), Value::Bool(is_promoted));
    out.insert("promotion".into(), promotion.unwrap_or(Value::Null));
    out.insert("createdAt".into(), date("createdAt"));
    out.insert("updatedAt".into(), date("updatedAt"));
    Value::Object(out)
}

async fn list_articles(State(state): State<AppState>, request: Request) -> Response {
    let uri = request.uri().clone();
    let result = load_article_list(&state, &uri).await;
    finish(&request, result, false)
}

async fn get_blog_sitemap(
    State(state): State<AppState>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    ctx: Option<axum::Extension<V1RequestContext>>,
) -> Result<Response, crate::helpers::V1ErrorResponse> {
    let req_id = crate::system::extract_request_id(ctx.as_ref(), &headers);
    parse_strict_query_uri(&uri, &[])
        .map_err(|error| crate::system::err_resp(error, &uri, req_id.clone()))?;

    let urlset = egdata_http_core::shared::system::load_blog_sitemap_urlset(&state)
        .await
        .map_err(|error| crate::system::err_resp(error, &uri, req_id.clone()))?;
    let body = format!("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n{urlset}");
    Ok(crate::system::xml_response(&method, &req_id, body))
}

async fn load_article_list(state: &AppState, uri: &Uri) -> Result<Value, ProblemError> {
    let query = parse_validated_query(
        uri,
        &["limit", "cursor", "articleType", "tag", "offerId"],
        validate_list_query,
    )?;
    let page = parse_pagination_map(&query, 100)?;
    let article_type = query.get("articleType").cloned();
    let tag = query
        .get("tag")
        .map(|raw| trim_js_whitespace(raw).to_string());
    let offer_id = query
        .get("offerId")
        .map(|raw| trim_js_whitespace(raw).to_string());

    let mut cursor_filters = BTreeMap::new();
    if let Some(ref value) = article_type {
        cursor_filters.insert("articleType".into(), json!(value));
    }
    if let Some(ref value) = tag {
        cursor_filters.insert("tag".into(), json!(value));
    }
    if let Some(ref value) = offer_id {
        cursor_filters.insert("offerId".into(), json!(value));
    }

    let binding = CursorBinding {
        operation: "blog.list".into(),
        filters: Some(cursor_filters),
        ordering: LIST_ORDERING.into(),
        country: String::new(),
        locale: String::new(),
        limit: page.limit,
    };

    let now_ms = (state.now)().timestamp_millis();
    let keyset = page
        .cursor
        .as_deref()
        .map(|token| {
            let tuple = decode_cursor_with(
                token,
                &binding,
                state.config.v1_cursor_secret.as_deref(),
                now_ms,
            )?;
            cursor_keyset_filter(&tuple)
        })
        .transpose()?;

    let cache_parts = BTreeMap::from([
        ("articleType", json!(article_type)),
        ("tag", json!(tag)),
        ("offerId", json!(offer_id)),
        ("limit", json!(page.limit)),
        ("cursor", json!(page.cursor)),
    ]);
    let cache_key = v1_cache_key("blog.list", &cache_parts);
    if let Some(hit) = v1_cache_get(state.cache.as_ref(), &cache_key).await {
        return Ok(hit);
    }

    let mut base_filter = doc! { "status": "published" };
    if let Some(ref value) = article_type {
        base_filter.insert("articleType", value);
    }
    if let Some(ref value) = tag {
        base_filter.insert("tags", value);
    }
    if let Some(ref value) = offer_id {
        base_filter.insert("games.offerId", value);
    }

    let query_filter = match keyset {
        Some(ks) => doc! { "$and": [base_filter.clone(), ks] },
        None => base_filter.clone(),
    };

    let options = MongoFindOptions {
        projection: Some(doc! { "content": 0, "sessionId": 0, "__v": 0 }),
        sort: Some(mongo_sort_spec(&*BLOG_SORT)),
        limit: Some(i64::from(page.limit) + 1),
        ..Default::default()
    };

    let count_parts = [
        ("articleType", json!(article_type)),
        ("tag", json!(tag)),
        ("offerId", json!(offer_id)),
    ];
    let (rows, total) = counted_page(
        state,
        "blog.list",
        &count_parts,
        LIST_TTL,
        COLLECTION,
        Some(base_filter),
        PageRead::Find(query_filter, options),
    )
    .await?;

    let trimmed = trim_page(rows, page.limit as usize);
    let next_cursor = if let Some(last) = trimmed.items.last().filter(|_| trimmed.has_more) {
        Some(encode_cursor_with(
            &binding,
            &doc_cursor_tuple(last),
            state.config.v1_cursor_secret.as_deref(),
            now_ms,
        )?)
    } else {
        None
    };

    let data: Vec<Value> = trimmed
        .items
        .iter()
        .map(|doc| serialize_blog_article(doc, false))
        .collect();
    let pagination = page_meta(page.limit, trimmed.has_more, next_cursor).with_total(total);
    let envelope = json!({
        "data": data,
        "meta": {
            "pagination": pagination,
            "filters": {
                "articleType": article_type,
                "tag": tag,
                "offerId": offer_id,
            }
        }
    });
    v1_cache_set(state.cache.as_ref(), &cache_key, &envelope, LIST_TTL).await;
    Ok(envelope)
}

async fn get_article(
    State(state): State<AppState>,
    Path(slug): Path<String>,
    request: Request,
) -> Response {
    let query = match parse_strict_query_uri(request.uri(), &["preview"]) {
        Ok(query) => query,
        Err(error) => return finish(&request, Err(error), false),
    };
    let preview_token = query.get("preview").map(String::as_str);
    let is_preview = preview_token.is_some();
    let result = load_article_detail(&state, &slug, preview_token).await;
    finish(&request, result, is_preview)
}

async fn load_article_detail(
    state: &AppState,
    raw_slug: &str,
    preview_token: Option<&str>,
) -> Result<Value, ProblemError> {
    let slug = require_id_param(Some(raw_slug), "slug")?;
    let projection = Some(doc! { "sessionId": 0, "__v": 0 });

    if let Some(token) = preview_token {
        let authorized = state
            .config
            .blog_preview_secret
            .as_deref()
            .is_some_and(|secret| !token.is_empty() && sha256_secure_eq(token, secret));
        if !authorized {
            return Err(ProblemError::new(
                403,
                "INVALID_PREVIEW_SECRET",
                "The provided blog preview token is invalid.",
            ));
        }
        let article = state
            .mongo
            .find_one(
                COLLECTION,
                doc! { "slug": &slug, "status": { "$in": ["draft", "published"] } },
                projection,
            )
            .await
            .map_err(|_| internal_error())?
            .ok_or_else(|| {
                not_found(
                    "BLOG_ARTICLE_NOT_FOUND",
                    "No blog article exists with this slug.",
                )
            })?;
        return Ok(json!({
            "data": serialize_blog_article(&article, true),
            "meta": {
                "preview": true
            }
        }));
    }

    let cache_key = v1_cache_key("blog.detail", &BTreeMap::from([("slug", json!(slug))]));
    if let Some(hit) = v1_cache_get(state.cache.as_ref(), &cache_key).await {
        return Ok(hit);
    }

    let article = state
        .mongo
        .find_one(
            COLLECTION,
            doc! { "slug": &slug, "status": "published" },
            projection,
        )
        .await
        .map_err(|_| internal_error())?
        .ok_or_else(|| {
            not_found(
                "BLOG_ARTICLE_NOT_FOUND",
                "No published blog article exists with this slug.",
            )
        })?;
    let envelope = json!({
        "data": serialize_blog_article(&article, true),
        "meta": {
            "preview": false
        }
    });
    v1_cache_set(state.cache.as_ref(), &cache_key, &envelope, DETAIL_TTL).await;
    Ok(envelope)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::ApiConfig;
    use crate::test_support::test_app_state;
    use async_trait::async_trait;
    use axum::{body::Body, http::StatusCode};
    use egdata_core::error::CoreError;
    use egdata_core::ports::{MongoStorePort, ResponseCachePort};
    use http_body_util::BodyExt;
    use std::collections::HashMap;
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    };
    use tower::ServiceExt;

    #[derive(Default)]
    struct MemoryCache(Mutex<HashMap<String, String>>);

    #[async_trait]
    impl ResponseCachePort for MemoryCache {
        async fn get(&self, key: &str) -> Result<Option<String>, CoreError> {
            Ok(self.0.lock().unwrap().get(key).cloned())
        }
        async fn set(&self, key: &str, value: &str, _ttl: u64) -> Result<(), CoreError> {
            self.0
                .lock()
                .unwrap()
                .insert(key.to_string(), value.to_string());
            Ok(())
        }
        async fn del(&self, key: &str) -> Result<(), CoreError> {
            self.0.lock().unwrap().remove(key);
            Ok(())
        }
        async fn ping(&self) -> Result<bool, CoreError> {
            Ok(true)
        }
    }

    #[derive(Clone)]
    struct BlogMongoDouble {
        docs: Vec<Document>,
        fail_find_one: bool,
        fail_find_many: bool,
        fail_count: bool,
        find_one_calls: Arc<AtomicUsize>,
        find_many_calls: Arc<AtomicUsize>,
    }

    impl BlogMongoDouble {
        fn new(docs: Vec<Document>) -> Self {
            Self {
                docs,
                fail_find_one: false,
                fail_find_many: false,
                fail_count: false,
                find_one_calls: Arc::new(AtomicUsize::new(0)),
                find_many_calls: Arc::new(AtomicUsize::new(0)),
            }
        }
    }

    fn bson_rank(value: &Bson) -> u8 {
        match value {
            Bson::Null | Bson::Undefined => 0,
            Bson::Int32(_) | Bson::Int64(_) | Bson::Double(_) => 1,
            Bson::String(_) => 2,
            Bson::DateTime(_) => 3,
            _ => 4,
        }
    }

    fn cmp_bson(left: &Bson, right: &Bson) -> std::cmp::Ordering {
        let lr = bson_rank(left);
        let rr = bson_rank(right);
        if lr != rr {
            return lr.cmp(&rr);
        }
        match (left, right) {
            (Bson::Null | Bson::Undefined, Bson::Null | Bson::Undefined) => {
                std::cmp::Ordering::Equal
            }
            (Bson::String(a), Bson::String(b)) => a.cmp(b),
            (Bson::DateTime(a), Bson::DateTime(b)) => {
                a.timestamp_millis().cmp(&b.timestamp_millis())
            }
            (Bson::Int64(a), Bson::Int64(b)) => a.cmp(b),
            (Bson::Int32(a), Bson::Int32(b)) => a.cmp(b),
            _ => std::cmp::Ordering::Equal,
        }
    }

    fn matches_value(doc_val: Option<&Bson>, cond: &Bson) -> bool {
        if let Bson::Document(ops) = cond {
            return ops.iter().all(|(op, operand)| match op.as_str() {
                "$eq" => match doc_val {
                    Some(v) => cmp_bson(v, operand) == std::cmp::Ordering::Equal,
                    None => matches!(operand, Bson::Null),
                },
                "$lt" => match doc_val {
                    Some(v) if !matches!(v, Bson::Null | Bson::Undefined) => {
                        bson_rank(v) == bson_rank(operand)
                            && cmp_bson(v, operand) == std::cmp::Ordering::Less
                    }
                    _ => false,
                },
                "$in" => {
                    let Bson::Array(choices) = operand else {
                        return false;
                    };
                    choices.iter().any(|c| matches_value(doc_val, c))
                }
                _ => false,
            });
        }
        match doc_val {
            None | Some(Bson::Null | Bson::Undefined) => matches!(cond, Bson::Null),
            Some(Bson::Array(arr)) => arr.iter().any(|item| matches_value(Some(item), cond)),
            Some(v) => cmp_bson(v, cond) == std::cmp::Ordering::Equal,
        }
    }

    fn matches_filter(doc: &Document, filter: &Document) -> bool {
        for (key, value) in filter {
            match key.as_str() {
                "$and" => {
                    let Bson::Array(clauses) = value else {
                        return false;
                    };
                    if !clauses
                        .iter()
                        .all(|c| c.as_document().is_some_and(|d| matches_filter(doc, d)))
                    {
                        return false;
                    }
                }
                "$or" => {
                    let Bson::Array(clauses) = value else {
                        return false;
                    };
                    if !clauses
                        .iter()
                        .any(|c| c.as_document().is_some_and(|d| matches_filter(doc, d)))
                    {
                        return false;
                    }
                }
                "games.offerId" => {
                    let matched = doc.get_array("games").ok().is_some_and(|games| {
                        games.iter().any(|g| {
                            g.as_document()
                                .is_some_and(|gd| matches_value(gd.get("offerId"), value))
                        })
                    });
                    if !matched {
                        return false;
                    }
                }
                field => {
                    if !matches_value(doc.get(field), value) {
                        return false;
                    }
                }
            }
        }
        true
    }

    fn apply_projection(doc: &Document, projection: Option<&Document>) -> Document {
        let Some(proj) = projection else {
            return doc.clone();
        };
        let mut out = doc.clone();
        for (key, val) in proj {
            if matches!(val, Bson::Int32(0) | Bson::Int64(0) | Bson::Boolean(false)) {
                out.remove(key);
            }
        }
        out
    }

    #[async_trait]
    impl MongoStorePort for BlogMongoDouble {
        async fn find_one(
            &self,
            collection: &str,
            filter: Document,
            projection: Option<Document>,
        ) -> Result<Option<Document>, CoreError> {
            assert_eq!(collection, COLLECTION);
            self.find_one_calls.fetch_add(1, Ordering::Relaxed);
            if self.fail_find_one {
                return Err(CoreError::Internal("mongo down".into()));
            }
            Ok(self
                .docs
                .iter()
                .find(|doc| matches_filter(doc, &filter))
                .map(|doc| apply_projection(doc, projection.as_ref())))
        }

        async fn find_many(
            &self,
            collection: &str,
            filter: Document,
            options: MongoFindOptions,
        ) -> Result<Vec<Document>, CoreError> {
            assert_eq!(collection, COLLECTION);
            self.find_many_calls.fetch_add(1, Ordering::Relaxed);
            if self.fail_find_many {
                return Err(CoreError::Internal("mongo down".into()));
            }
            let mut rows: Vec<Document> = self
                .docs
                .iter()
                .filter(|doc| matches_filter(doc, &filter))
                .cloned()
                .collect();
            if let Some(sort) = options.sort {
                rows.sort_by(|a, b| {
                    for (field, dir) in &sort {
                        let av = a.get(field).unwrap_or(&Bson::Null);
                        let bv = b.get(field).unwrap_or(&Bson::Null);
                        let ord = cmp_bson(av, bv);
                        if ord != std::cmp::Ordering::Equal {
                            return if matches!(dir, Bson::Int32(-1) | Bson::Int64(-1)) {
                                ord.reverse()
                            } else {
                                ord
                            };
                        }
                    }
                    std::cmp::Ordering::Equal
                });
            }
            if let Some(skip) = options.skip {
                rows = rows.into_iter().skip(skip as usize).collect();
            }
            if let Some(limit) = options.limit {
                rows.truncate(limit as usize);
            }
            Ok(rows
                .into_iter()
                .map(|doc| apply_projection(&doc, options.projection.as_ref()))
                .collect())
        }

        async fn aggregate(&self, _: &str, _: Vec<Document>) -> Result<Vec<Document>, CoreError> {
            Ok(Vec::new())
        }

        async fn count_documents(
            &self,
            collection: &str,
            filter: Document,
        ) -> Result<u64, CoreError> {
            assert_eq!(collection, COLLECTION);
            if self.fail_count {
                return Err(CoreError::Internal("count failed".into()));
            }
            Ok(self
                .docs
                .iter()
                .filter(|doc| matches_filter(doc, &filter))
                .count() as u64)
        }

        async fn distinct(&self, _: &str, _: &str, _: Document) -> Result<Vec<Bson>, CoreError> {
            Ok(Vec::new())
        }
        async fn insert_one(&self, _: &str, _: Document) -> Result<(), CoreError> {
            Ok(())
        }
        async fn update_one(
            &self,
            _: &str,
            _: Document,
            _: Document,
            _: bool,
        ) -> Result<u64, CoreError> {
            Ok(0)
        }
        async fn delete_one(&self, _: &str, _: Document) -> Result<u64, CoreError> {
            Ok(0)
        }
        async fn ping(&self) -> Result<bool, CoreError> {
            Ok(true)
        }
    }

    fn dt(rfc3339: &str) -> bson::DateTime {
        bson::DateTime::from_chrono(DateTime::parse_from_rfc3339(rfc3339).unwrap().to_utc())
    }

    struct SampleArticle<'a> {
        id: &'a str,
        slug: &'a str,
        article_type: &'a str,
        status: &'a str,
        published_at: Option<&'a str>,
        date: &'a str,
        tags: &'a [&'a str],
        offer_id: &'a str,
    }

    fn sample_doc(spec: SampleArticle<'_>) -> Document {
        let mut d = doc! {
            "_id": spec.id,
            "slug": spec.slug,
            "title": format!("Title {}", spec.slug),
            "summary": format!("Summary for {}", spec.slug),
            "content": format!("<p>Body of {}</p>", spec.slug),
            "coverImage": format!("https://cdn1.epicgames.com/{}.jpg", spec.slug),
            "articleType": spec.article_type,
            "tags": spec.tags.iter().map(|t| Bson::String((*t).into())).collect::<Vec<_>>(),
            "games": [
                {
                    "offerId": spec.offer_id,
                    "namespace": "ns-1",
                    "title": format!("Game {}", spec.offer_id)
                }
            ],
            "sources": [
                {
                    "label": "Epic Games Store",
                    "url": "https://store.epicgames.com/"
                }
            ],
            "readingTimeMinutes": 4_i32,
            "status": spec.status,
            "date": dt(spec.date),
            "sessionId": "discord-session-secret-123",
            "version": 1_i32,
            "createdAt": dt("2026-11-01T10:00:00Z"),
            "updatedAt": dt("2026-11-02T12:00:00Z"),
            "__v": 0_i32,
        };
        if let Some(pub_at) = spec.published_at {
            d.insert("publishedAt", dt(pub_at));
        }
        d
    }

    fn sample_articles() -> Vec<Document> {
        vec![
            sample_doc(SampleArticle {
                id: "art-3",
                slug: "weekly-free-games-nov",
                article_type: "free-games",
                status: "published",
                published_at: Some("2026-11-20T16:00:00Z"),
                date: "2026-11-20T00:00:00Z",
                tags: &["freebies", "pc"],
                offer_id: "offer-free-1",
            }),
            sample_doc(SampleArticle {
                id: "art-2",
                slug: "black-friday-deals-2026",
                article_type: "deals",
                status: "published",
                published_at: Some("2026-11-18T12:00:00Z"),
                date: "2026-11-18T00:00:00Z",
                tags: &["sales", "pc"],
                offer_id: "offer-deal-2",
            }),
            sample_doc(SampleArticle {
                id: "art-1",
                slug: "backend-spotlight-autumn",
                article_type: "backend-spotlight",
                status: "published",
                published_at: None,
                date: "2026-11-15T00:00:00Z",
                tags: &["backend"],
                offer_id: "offer-free-1",
            }),
            sample_doc(SampleArticle {
                id: "art-draft",
                slug: "upcoming-december-roundup",
                article_type: "roundup",
                status: "draft",
                published_at: None,
                date: "2026-12-01T00:00:00Z",
                tags: &["roundup"],
                offer_id: "offer-draft-1",
            }),
            sample_doc(SampleArticle {
                id: "art-arch",
                slug: "old-archived-post",
                article_type: "news",
                status: "archived",
                published_at: Some("2026-01-01T00:00:00Z"),
                date: "2026-01-01T00:00:00Z",
                tags: &["archive"],
                offer_id: "offer-old-1",
            }),
        ]
    }

    fn make_app(mongo: BlogMongoDouble, preview_secret: Option<&str>) -> axum::Router {
        let config = ApiConfig {
            blog_preview_secret: preview_secret.map(str::to_string),
            ..Default::default()
        };
        let mut state = test_app_state(config);
        state.mongo = Arc::new(mongo);
        state.cache = Arc::new(MemoryCache::default());
        state.now = || {
            DateTime::parse_from_rfc3339("2026-12-06T12:00:00Z")
                .unwrap()
                .to_utc()
        };
        crate::router(&state).with_state(state)
    }

    fn req(method: &str, uri: &str) -> Request {
        Request::builder()
            .method(method)
            .uri(uri)
            .header("x-egdata-key-id", "key_blogtest")
            .header("x-egdata-key-tier", "free")
            .header("x-request-id", "req_blog_12345")
            .body(Body::empty())
            .unwrap()
    }

    async fn read_json(resp: Response) -> Value {
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[tokio::test]
    async fn lists_published_articles_omitting_content_and_paginates_with_cursors() {
        let mongo = BlogMongoDouble::new(sample_articles());
        let calls = mongo.find_many_calls.clone();
        let app = make_app(mongo, Some("discord-secret"));

        // Page 1 (limit=2)
        let resp = app
            .clone()
            .oneshot(req("GET", "/v1/blog?limit=2"))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = read_json(resp).await;
        let items = body["data"].as_array().unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0]["slug"], "weekly-free-games-nov");
        assert_eq!(items[1]["slug"], "black-friday-deals-2026");
        assert!(items[0].get("content").is_none());
        assert!(items[0].get("sessionId").is_none());
        assert_eq!(items[0]["publishedAt"], "2026-11-20T16:00:00.000Z");
        assert_eq!(items[0]["games"][0]["offerId"], "offer-free-1");
        assert_eq!(items[0]["sources"][0]["label"], "Epic Games Store");
        assert_eq!(body["meta"]["pagination"]["limit"], 2);
        assert_eq!(body["meta"]["pagination"]["hasMore"], true);
        assert_eq!(body["meta"]["pagination"]["total"], 3);
        let next_cursor = body["meta"]["pagination"]["nextCursor"].as_str().unwrap();

        // Repeat page 1 -> served from cache without hitting Mongo again
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        let cached_resp = app
            .clone()
            .oneshot(req("GET", "/v1/blog?limit=2"))
            .await
            .unwrap();
        assert_eq!(cached_resp.status(), StatusCode::OK);
        assert_eq!(calls.load(Ordering::Relaxed), 1);

        // Page 2 using cursor -> returns the published article with null publishedAt
        let resp2 = app
            .clone()
            .oneshot(req(
                "GET",
                &format!("/v1/blog?limit=2&cursor={next_cursor}"),
            ))
            .await
            .unwrap();
        assert_eq!(resp2.status(), StatusCode::OK);
        let body2 = read_json(resp2).await;
        let items2 = body2["data"].as_array().unwrap();
        assert_eq!(items2.len(), 1);
        assert_eq!(items2[0]["slug"], "backend-spotlight-autumn");
        assert_eq!(items2[0]["publishedAt"], Value::Null);
        assert_eq!(body2["meta"]["pagination"]["hasMore"], false);
        assert_eq!(body2["meta"]["pagination"]["nextCursor"], Value::Null);
        assert_eq!(body2["meta"]["pagination"]["total"], 3);

        // Cursor bound to filters: reusing it with a filter fails with 400 CURSOR_MISMATCH
        let mismatch = app
            .clone()
            .oneshot(req(
                "GET",
                &format!("/v1/blog?limit=2&articleType=deals&cursor={next_cursor}"),
            ))
            .await
            .unwrap();
        assert_eq!(mismatch.status(), StatusCode::BAD_REQUEST);
        assert_eq!(read_json(mismatch).await["code"], "CURSOR_MISMATCH");

        // HEAD returns 200 with empty body
        let head = app.oneshot(req("HEAD", "/v1/blog?limit=2")).await.unwrap();
        assert_eq!(head.status(), StatusCode::OK);
        assert!(
            head.into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn filters_by_article_type_tag_and_offer_id_and_validates_query() {
        let app = make_app(BlogMongoDouble::new(sample_articles()), None);

        let by_type = app
            .clone()
            .oneshot(req("GET", "/v1/blog?articleType=deals"))
            .await
            .unwrap();
        assert_eq!(by_type.status(), StatusCode::OK);
        let body = read_json(by_type).await;
        assert_eq!(body["data"].as_array().unwrap().len(), 1);
        assert_eq!(body["data"][0]["slug"], "black-friday-deals-2026");
        assert_eq!(body["meta"]["filters"]["articleType"], "deals");

        let by_tag = app
            .clone()
            .oneshot(req("GET", "/v1/blog?tag=pc"))
            .await
            .unwrap();
        assert_eq!(by_tag.status(), StatusCode::OK);
        assert_eq!(read_json(by_tag).await["data"].as_array().unwrap().len(), 2);

        let by_offer = app
            .clone()
            .oneshot(req("GET", "/v1/blog?offerId=offer-free-1"))
            .await
            .unwrap();
        assert_eq!(by_offer.status(), StatusCode::OK);
        assert_eq!(
            read_json(by_offer).await["data"].as_array().unwrap().len(),
            2
        );

        let combined = app
            .clone()
            .oneshot(req(
                "GET",
                "/v1/blog?articleType=free-games&tag=pc&offerId=offer-free-1",
            ))
            .await
            .unwrap();
        assert_eq!(combined.status(), StatusCode::OK);
        let combined_body = read_json(combined).await;
        assert_eq!(combined_body["data"].as_array().unwrap().len(), 1);
        assert_eq!(combined_body["data"][0]["slug"], "weekly-free-games-nov");

        // Validation failures
        for (uri, expected_code) in [
            ("/v1/blog?unknown=1", "INVALID_QUERY"),
            ("/v1/blog?articleType=invalid-kind", "INVALID_QUERY"),
            ("/v1/blog?tag=", "INVALID_QUERY"),
            (
                &format!("/v1/blog?tag={}", "a".repeat(101)),
                "INVALID_QUERY",
            ),
            ("/v1/blog?offerId=", "INVALID_QUERY"),
            (
                &format!("/v1/blog?offerId={}", "o".repeat(129)),
                "INVALID_QUERY",
            ),
            ("/v1/blog?limit=0", "INVALID_LIMIT"),
            ("/v1/blog?limit=101", "INVALID_LIMIT"),
            ("/v1/blog?cursor=not-a-valid-cursor", "INVALID_CURSOR"),
        ] {
            let resp = app.clone().oneshot(req("GET", uri)).await.unwrap();
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "uri={uri}");
            assert_eq!(read_json(resp).await["code"], expected_code, "uri={uri}");
        }
    }

    #[tokio::test]
    async fn detail_serves_published_article_caches_it_and_handles_draft_preview() {
        let mongo = BlogMongoDouble::new(sample_articles());
        let calls = mongo.find_one_calls.clone();
        let app = make_app(mongo, Some("discord-preview-secret"));

        // Published article (normal public path)
        let resp = app
            .clone()
            .oneshot(req("GET", "/v1/blog/weekly-free-games-nov"))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = read_json(resp).await;
        assert_eq!(body["data"]["slug"], "weekly-free-games-nov");
        assert_eq!(
            body["data"]["content"],
            "<p>Body of weekly-free-games-nov</p>"
        );
        assert!(body["data"].get("sessionId").is_none());
        assert_eq!(body["meta"]["preview"], false);
        assert_eq!(calls.load(Ordering::Relaxed), 1);

        // Second request hits Redis cache
        let cached = app
            .clone()
            .oneshot(req("GET", "/v1/blog/weekly-free-games-nov"))
            .await
            .unwrap();
        assert_eq!(cached.status(), StatusCode::OK);
        assert_eq!(calls.load(Ordering::Relaxed), 1);

        // Draft without preview -> 404
        let draft_hidden = app
            .clone()
            .oneshot(req("GET", "/v1/blog/upcoming-december-roundup"))
            .await
            .unwrap();
        assert_eq!(draft_hidden.status(), StatusCode::NOT_FOUND);
        assert_eq!(
            read_json(draft_hidden).await["code"],
            "BLOG_ARTICLE_NOT_FOUND"
        );

        // Archived without preview -> 404
        let archived_hidden = app
            .clone()
            .oneshot(req("GET", "/v1/blog/old-archived-post"))
            .await
            .unwrap();
        assert_eq!(archived_hidden.status(), StatusCode::NOT_FOUND);

        // Draft with invalid preview secret -> 403 + private, no-store
        let bad_secret = app
            .clone()
            .oneshot(req(
                "GET",
                "/v1/blog/upcoming-december-roundup?preview=wrong",
            ))
            .await
            .unwrap();
        assert_eq!(bad_secret.status(), StatusCode::FORBIDDEN);
        assert_eq!(
            bad_secret.headers()[header::CACHE_CONTROL],
            "private, no-store"
        );
        assert_eq!(
            read_json(bad_secret).await["code"],
            "INVALID_PREVIEW_SECRET"
        );

        // Draft with empty preview param -> 403 + private, no-store
        let empty_secret = app
            .clone()
            .oneshot(req("GET", "/v1/blog/upcoming-december-roundup?preview="))
            .await
            .unwrap();
        assert_eq!(empty_secret.status(), StatusCode::FORBIDDEN);
        assert_eq!(
            empty_secret.headers()[header::CACHE_CONTROL],
            "private, no-store"
        );

        // Draft with valid preview secret -> 200 + private, no-store + never cached
        let before_preview = calls.load(Ordering::Relaxed);
        let preview_resp = app
            .clone()
            .oneshot(req(
                "GET",
                "/v1/blog/upcoming-december-roundup?preview=discord-preview-secret",
            ))
            .await
            .unwrap();
        assert_eq!(preview_resp.status(), StatusCode::OK);
        assert_eq!(
            preview_resp.headers()[header::CACHE_CONTROL],
            "private, no-store"
        );
        let preview_body = read_json(preview_resp).await;
        assert_eq!(preview_body["data"]["slug"], "upcoming-december-roundup");
        assert_eq!(preview_body["data"]["status"], "draft");
        assert_eq!(
            preview_body["data"]["content"],
            "<p>Body of upcoming-december-roundup</p>"
        );
        assert_eq!(preview_body["meta"]["preview"], true);
        assert_eq!(calls.load(Ordering::Relaxed), before_preview + 1);

        // Second preview call hits Mongo again (never cached)
        let preview_again = app
            .clone()
            .oneshot(req(
                "GET",
                "/v1/blog/upcoming-december-roundup?preview=discord-preview-secret",
            ))
            .await
            .unwrap();
        assert_eq!(preview_again.status(), StatusCode::OK);
        assert_eq!(calls.load(Ordering::Relaxed), before_preview + 2);

        // Published article with valid preview secret -> 200 + private, no-store + bypasses cache
        let pub_preview = app
            .clone()
            .oneshot(req(
                "GET",
                "/v1/blog/weekly-free-games-nov?preview=discord-preview-secret",
            ))
            .await
            .unwrap();
        assert_eq!(pub_preview.status(), StatusCode::OK);
        assert_eq!(
            pub_preview.headers()[header::CACHE_CONTROL],
            "private, no-store"
        );
        assert_eq!(read_json(pub_preview).await["meta"]["preview"], true);
        assert_eq!(calls.load(Ordering::Relaxed), before_preview + 3);

        // Archived article even with valid preview secret -> 404 + private, no-store
        let arch_preview = app
            .clone()
            .oneshot(req(
                "GET",
                "/v1/blog/old-archived-post?preview=discord-preview-secret",
            ))
            .await
            .unwrap();
        assert_eq!(arch_preview.status(), StatusCode::NOT_FOUND);
        assert_eq!(
            arch_preview.headers()[header::CACHE_CONTROL],
            "private, no-store"
        );

        // Unknown query param on detail -> 400
        let unknown = app
            .clone()
            .oneshot(req("GET", "/v1/blog/weekly-free-games-nov?foo=bar"))
            .await
            .unwrap();
        assert_eq!(unknown.status(), StatusCode::BAD_REQUEST);
        assert_eq!(read_json(unknown).await["code"], "INVALID_QUERY");

        // Too-long slug -> 400
        let long_slug = app
            .oneshot(req("GET", &format!("/v1/blog/{}", "s".repeat(201))))
            .await
            .unwrap();
        assert_eq!(long_slug.status(), StatusCode::BAD_REQUEST);
        assert_eq!(read_json(long_slug).await["code"], "INVALID_PARAMETER");
    }

    #[tokio::test]
    async fn detail_rejects_preview_when_secret_is_not_configured() {
        let app = make_app(BlogMongoDouble::new(sample_articles()), None);
        let resp = app
            .oneshot(req(
                "GET",
                "/v1/blog/upcoming-december-roundup?preview=anything",
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        assert_eq!(resp.headers()[header::CACHE_CONTROL], "private, no-store");
        assert_eq!(read_json(resp).await["code"], "INVALID_PREVIEW_SECRET");
    }

    #[tokio::test]
    async fn returns_500_when_mongo_fails_and_handles_sparse_docs_and_bad_cursor_tuples() {
        // Mongo failure on list find_many
        let mut fail_list = BlogMongoDouble::new(sample_articles());
        fail_list.fail_find_many = true;
        let resp = make_app(fail_list, None)
            .oneshot(req("GET", "/v1/blog"))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);

        // Mongo failure on list count_documents
        let mut fail_count = BlogMongoDouble::new(sample_articles());
        fail_count.fail_count = true;
        let resp = make_app(fail_count, None)
            .oneshot(req("GET", "/v1/blog"))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);

        // Mongo failure on detail (public & preview)
        let mut fail_detail = BlogMongoDouble::new(sample_articles());
        fail_detail.fail_find_one = true;
        let app = make_app(fail_detail, Some("secret"));
        assert_eq!(
            app.clone()
                .oneshot(req("GET", "/v1/blog/any-slug"))
                .await
                .unwrap()
                .status(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
        assert_eq!(
            app.oneshot(req("GET", "/v1/blog/any-slug?preview=secret"))
                .await
                .unwrap()
                .status(),
            StatusCode::INTERNAL_SERVER_ERROR
        );

        // Direct unit coverage for cursor tuple edge cases & sparse doc serialization
        assert!(cursor_keyset_filter(&[]).is_err());
        assert!(parse_cursor_datetime(&CursorSortValue::String("not-a-date".into())).is_err());
        assert!(parse_cursor_datetime(&CursorSortValue::from_i64(42)).is_err());
        assert_eq!(
            parse_cursor_datetime(&CursorSortValue::Null).unwrap(),
            Bson::Null
        );
        assert_eq!(parse_cursor_id(&CursorSortValue::Null).unwrap(), Bson::Null);
        assert!(parse_cursor_id(&CursorSortValue::from_i64(42)).is_err());

        let sparse = serialize_blog_article(&doc! { "_id": "sparse-1", "slug": "s" }, false);
        assert_eq!(sparse["tags"], json!([]));
        assert_eq!(sparse["games"], json!([]));
        assert_eq!(sparse["sources"], json!([]));
        assert_eq!(sparse["publishedAt"], Value::Null);
        assert_eq!(sparse["isPromoted"], false);
        assert_eq!(sparse["promotion"], Value::Null);
        assert!(sparse.get("content").is_none());

        // Cursor encode failure when cursor secret is unconfigured
        let cfg = ApiConfig {
            v1_cursor_secret: None,
            ..Default::default()
        };
        let mut state = test_app_state(cfg);
        state.mongo = Arc::new(BlogMongoDouble::new(sample_articles()));
        state.cache = Arc::new(MemoryCache::default());
        let app_no_cursor = crate::router(&state).with_state(state);
        let resp = app_no_cursor
            .oneshot(req("GET", "/v1/blog?limit=1"))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(read_json(resp).await["code"], "CURSOR_NOT_CONFIGURED");
    }

    #[tokio::test]
    async fn blog_sitemap_returns_xml_handles_head_bad_query_and_mongo_errors() {
        let app = make_app(BlogMongoDouble::new(sample_articles()), None);

        let resp = app
            .clone()
            .oneshot(req("GET", "/v1/blog/sitemap.xml"))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers().get(header::CONTENT_TYPE).unwrap(),
            "application/xml; charset=utf-8"
        );
        assert_eq!(
            resp.headers().get(header::CACHE_CONTROL).unwrap(),
            "private, max-age=3600, stale-while-revalidate=604800"
        );
        let body = String::from_utf8(
            resp.into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .to_vec(),
        )
        .unwrap();
        assert!(body.starts_with("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<urlset"));
        assert!(body.contains("https://egdata.app/blog</loc>"));
        assert!(body.contains("https://egdata.app/blog/weekly-free-games-nov</loc>"));
        assert!(body.contains("https://egdata.app/blog/black-friday-deals-2026</loc>"));
        assert!(body.contains("https://egdata.app/blog/backend-spotlight-autumn</loc>"));
        assert!(!body.contains("upcoming-december-roundup"));
        assert!(!body.contains("old-archived-post"));

        let head_resp = app
            .clone()
            .oneshot(req("HEAD", "/v1/blog/sitemap.xml"))
            .await
            .unwrap();
        assert_eq!(head_resp.status(), StatusCode::OK);
        assert!(
            head_resp
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .is_empty()
        );

        let bad_query = app
            .oneshot(req("GET", "/v1/blog/sitemap.xml?foo=1"))
            .await
            .unwrap();
        assert_eq!(bad_query.status(), StatusCode::BAD_REQUEST);
        assert_eq!(read_json(bad_query).await["code"], "INVALID_QUERY");

        let mut fail_mongo = BlogMongoDouble::new(sample_articles());
        fail_mongo.fail_find_many = true;
        let fail_resp = make_app(fail_mongo, None)
            .oneshot(req("GET", "/v1/blog/sitemap.xml"))
            .await
            .unwrap();
        assert_eq!(fail_resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(read_json(fail_resp).await["code"], "INTERNAL_ERROR");
    }

    fn ext_json_to_bson(value: &Value) -> Bson {
        match value {
            Value::Null => Bson::Null,
            Value::Bool(b) => Bson::Boolean(*b),
            Value::Number(n) => {
                if let Some(i) = n.as_i64() {
                    if let Ok(i32_val) = i32::try_from(i) {
                        Bson::Int32(i32_val)
                    } else {
                        Bson::Int64(i)
                    }
                } else {
                    Bson::Double(n.as_f64().unwrap())
                }
            }
            Value::String(s) => Bson::String(s.clone()),
            Value::Array(items) => Bson::Array(items.iter().map(ext_json_to_bson).collect()),
            Value::Object(map) => {
                if let Some(date_str) = map.get("$date").and_then(Value::as_str)
                    && map.len() == 1
                {
                    return Bson::DateTime(dt(date_str));
                }
                let mut doc = Document::new();
                for (k, v) in map {
                    doc.insert(k.clone(), ext_json_to_bson(v));
                }
                Bson::Document(doc)
            }
        }
    }

    #[tokio::test]
    async fn serializes_promotion_and_is_promoted_fields() {
        let absent = serialize_blog_article(&doc! { "_id": "a1", "slug": "absent" }, true);
        assert_eq!(absent["isPromoted"], false);
        assert_eq!(absent["promotion"], Value::Null);

        let with_promo_doc = serialize_blog_article(
            &doc! {
                "_id": "a2",
                "slug": "affiliate-post",
                "promotion": {
                    "kind": "affiliate",
                    "partner": "Eneba"
                }
            },
            false,
        );
        assert_eq!(with_promo_doc["isPromoted"], true);
        assert_eq!(
            with_promo_doc["promotion"],
            json!({
                "kind": "affiliate",
                "partner": "Eneba",
                "disclosure": null
            })
        );

        let explicit_promoted_only = serialize_blog_article(
            &doc! {
                "_id": "a3",
                "slug": "explicit-only",
                "isPromoted": true
            },
            true,
        );
        assert_eq!(explicit_promoted_only["isPromoted"], true);
        assert_eq!(explicit_promoted_only["promotion"], Value::Null);

        let explicit_false_with_promo = serialize_blog_article(
            &doc! {
                "_id": "a4",
                "slug": "explicit-false",
                "isPromoted": false,
                "promotion": {
                    "kind": "sponsored",
                    "partner": "PartnerCo",
                    "disclosure": "Sponsored post"
                }
            },
            false,
        );
        assert_eq!(explicit_false_with_promo["isPromoted"], false);
        assert_eq!(
            explicit_false_with_promo["promotion"],
            json!({
                "kind": "sponsored",
                "partner": "PartnerCo",
                "disclosure": "Sponsored post"
            })
        );

        let mut promoted_doc = sample_doc(SampleArticle {
            id: "art-promo",
            slug: "eneba-deals-roundup",
            article_type: "deals",
            status: "published",
            published_at: Some("2026-11-21T12:00:00Z"),
            date: "2026-11-21T00:00:00Z",
            tags: &["deals"],
            offer_id: "offer-promo-1",
        });
        promoted_doc.insert(
            "promotion",
            doc! {
                "kind": "affiliate",
                "partner": "Eneba",
                "disclosure": "Affiliate links inside."
            },
        );
        let mut explicit_doc = sample_doc(SampleArticle {
            id: "art-explicit",
            slug: "sponsored-no-details",
            article_type: "news",
            status: "published",
            published_at: Some("2026-11-20T12:00:00Z"),
            date: "2026-11-20T00:00:00Z",
            tags: &["news"],
            offer_id: "offer-explicit-1",
        });
        explicit_doc.insert("isPromoted", true);

        let app = make_app(BlogMongoDouble::new(vec![promoted_doc, explicit_doc]), None);

        let list_resp = app.clone().oneshot(req("GET", "/v1/blog")).await.unwrap();
        assert_eq!(list_resp.status(), StatusCode::OK);
        let list_body = read_json(list_resp).await;
        let items = list_body["data"].as_array().unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0]["slug"], "eneba-deals-roundup");
        assert_eq!(items[0]["isPromoted"], true);
        assert_eq!(
            items[0]["promotion"],
            json!({
                "kind": "affiliate",
                "partner": "Eneba",
                "disclosure": "Affiliate links inside."
            })
        );
        assert_eq!(items[1]["slug"], "sponsored-no-details");
        assert_eq!(items[1]["isPromoted"], true);
        assert_eq!(items[1]["promotion"], Value::Null);

        let detail_resp = app
            .oneshot(req("GET", "/v1/blog/eneba-deals-roundup"))
            .await
            .unwrap();
        assert_eq!(detail_resp.status(), StatusCode::OK);
        let detail_body = read_json(detail_resp).await;
        assert_eq!(detail_body["data"]["isPromoted"], true);
        assert_eq!(
            detail_body["data"]["promotion"],
            json!({
                "kind": "affiliate",
                "partner": "Eneba",
                "disclosure": "Affiliate links inside."
            })
        );
    }

    #[tokio::test]
    async fn blog_http_matches_oracle_fixture() {
        let cases: Vec<Value> = serde_json::from_str(include_str!(
            "../../egdata-api/tests/fixtures/blog-v1-http-node.json"
        ))
        .unwrap();

        for case in cases {
            let docs: Vec<Document> = case["input"]["articles"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .map(|v| ext_json_to_bson(v).as_document().unwrap().clone())
                        .collect()
                })
                .unwrap_or_default();
            let preview_secret = case["input"]["previewSecret"].as_str();
            let app = make_app(BlogMongoDouble::new(docs), preview_secret);

            let request = Request::builder()
                .method(case["request"]["method"].as_str().unwrap())
                .uri(case["request"]["path"].as_str().unwrap())
                .header("x-egdata-key-id", "key_oracle")
                .header("x-egdata-key-tier", "free")
                .header("x-request-id", "req_node_oracle")
                .body(Body::empty())
                .unwrap();

            let actual =
                egdata_api_test_support::capture_response(app.oneshot(request).await.unwrap())
                    .await;
            let name = &case["name"];
            assert_eq!(actual, case["response"], "{name}");
        }
    }
}

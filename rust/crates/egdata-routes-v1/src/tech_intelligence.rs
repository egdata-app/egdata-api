//! Technology directory, transition feed, deep build inspection, and offer tech-audit routes.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use axum::{
    extract::{Path, Request, State},
    http::{Method, Uri},
    response::Response,
};
use bson::{Bson, Document, doc, oid::ObjectId};
use chrono::{DateTime, SecondsFormat, Utc};
use egdata_core::{
    build_inspector::{
        BuildInspectionReport, InspectorAccumulator, SdkVersionFinding, build_inspector_platform,
        diff_build_technologies, merge_anti_cheat_audits,
    },
    builds::{
        BuildDocument, BuildTechnology, ManifestStatus, build_manifest_status,
        effective_build_platform,
    },
    ports::MongoFindOptions,
    v1::{
        ProblemError, ProblemIssue, bad_request, not_found, parse_integer, require_id_param,
        serialize_value,
    },
};
use futures::StreamExt;
use serde_json::{Value, json};

use super::{
    RouteGroup,
    helpers::{
        V1RequestContext, json_success, parse_strict_query_uri, parse_validated_query,
        problem_response, v1_cache_get, v1_cache_key, v1_cache_set,
    },
};
use crate::state::AppState;

const TECH_LIST_TTL: u64 = 3600;
const TRANSITIONS_TTL: u64 = 600;
const INSPECT_TTL: u64 = 86_400;
const AUDIT_TTL: u64 = 3600;

/// Mounts the four tech-intelligence routes under `prefix` (`/v1`).
pub fn route_group(prefix: &str) -> RouteGroup {
    RouteGroup::new(prefix)
        .get("/technologies", list_technologies)
        .get("/technologies/transitions", list_technology_transitions)
        .get("/builds/{id}/inspect", inspect_build)
        .get("/offers/{id}/tech-audit", get_offer_tech_audit)
}

fn request_id(request: &Request) -> String {
    request
        .extensions()
        .get::<V1RequestContext>()
        .map(|ctx| ctx.request_id.clone())
        .unwrap_or_default()
}

fn finish(
    method: &Method,
    uri: &Uri,
    req_id: &str,
    result: Result<(Value, Value), ProblemError>,
) -> Response {
    match result {
        Ok((data, meta)) => json_success(method, uri.path(), req_id, data, Some(meta)),
        Err(error) => problem_response(&error, uri.path(), Some(req_id)),
    }
}

fn invalid_build_id(id: &str) -> ProblemError {
    ProblemError::new(
        400,
        "INVALID_BUILD_ID",
        format!("The build identifier '{id}' is not a valid build id."),
    )
    .with_errors(vec![ProblemIssue {
        pointer: None,
        parameter: Some("id".into()),
        code: "INVALID".into(),
        message: "Expected a 24-character hexadecimal build id.".into(),
    }])
}

fn optional_trimmed_param(
    query: &BTreeMap<String, String>,
    name: &str,
    max_utf16: usize,
) -> Result<Option<String>, ProblemError> {
    let Some(raw) = query.get(name) else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(bad_request(
            "INVALID_QUERY",
            format!("The `{name}` parameter must be a non-empty string."),
            Some(vec![ProblemIssue {
                pointer: Some(format!("/{name}")),
                parameter: Some(name.into()),
                code: "TOO_SMALL".into(),
                message: "Expected a non-empty string.".into(),
            }]),
        ));
    }
    if trimmed.encode_utf16().count() > max_utf16 {
        return Err(bad_request(
            "INVALID_QUERY",
            format!("The `{name}` parameter must have <={max_utf16} characters."),
            Some(vec![ProblemIssue {
                pointer: Some(format!("/{name}")),
                parameter: Some(name.into()),
                code: "TOO_BIG".into(),
                message: format!("Too big: expected string to have <={max_utf16} characters"),
            }]),
        ));
    }
    Ok(Some(trimmed.to_string()))
}

fn bson_to_utc(value: Option<&Bson>) -> Option<DateTime<Utc>> {
    match value {
        Some(Bson::DateTime(dt)) => Some(dt.to_chrono()),
        Some(Bson::String(raw)) => raw.parse::<DateTime<Utc>>().ok(),
        _ => None,
    }
}

fn format_utc(dt: DateTime<Utc>) -> String {
    dt.to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn files_filter_for_build(build: &BuildDocument) -> Document {
    match build.manifest_id.as_deref().filter(|id| !id.is_empty()) {
        Some(manifest_id) => doc! { "manifestId": { "$eq": manifest_id, "$type": "string" } },
        None => doc! { "manifestHash": &build.hash },
    }
}

fn files_projection() -> Document {
    doc! {
        "_id": 0,
        "fileName": 1,
        "fileHash": 1,
        "fileSize": 1,
        "fileMetaFlags": 1,
        "mimeType": 1,
        "installTags": 1,
    }
}

async fn inspect_verified_build(
    state: &AppState,
    build: &BuildDocument,
) -> Result<BuildInspectionReport, ProblemError> {
    let mut acc = InspectorAccumulator::new(build_inspector_platform(build));
    if build_manifest_status(build) != ManifestStatus::Verified {
        return Ok(acc.finish());
    }
    let options = MongoFindOptions {
        projection: Some(files_projection()),
        batch_size: Some(5_000),
        ..Default::default()
    };
    let mut stream = state
        .mongo
        .find_stream("files", files_filter_for_build(build), options)
        .await
        .map_err(|_| super::system::internal_error())?;

    while let Some(item) = stream.next().await {
        let doc = item.map_err(|_| super::system::internal_error())?;
        acc.feed_document(&doc);
    }
    Ok(acc.finish())
}

async fn list_technologies(State(state): State<AppState>, request: Request) -> Response {
    let method = request.method().clone();
    let uri = request.uri().clone();
    let req_id = request_id(&request);
    let result = list_technologies_inner(&state, &uri).await;
    finish(&method, &uri, &req_id, result)
}

async fn list_technologies_inner(
    state: &AppState,
    uri: &Uri,
) -> Result<(Value, Value), ProblemError> {
    let query = parse_strict_query_uri(uri, &["section", "platform", "limit"])?;
    let section = optional_trimmed_param(&query, "section", 64)?;
    let platform = optional_trimmed_param(&query, "platform", 32)?;
    let limit = parse_integer(
        query.get("limit").map(String::as_str),
        "limit",
        Some(1),
        Some(100),
    )?
    .unwrap_or(50) as usize;

    let cache_key = v1_cache_key(
        "technologies.list",
        &BTreeMap::from([
            ("limit", json!(limit)),
            (
                "platform",
                platform.as_ref().map_or(Value::Null, |p| json!(p)),
            ),
            (
                "section",
                section.as_ref().map_or(Value::Null, |s| json!(s)),
            ),
        ]),
    );
    if let Some(cached) = v1_cache_get(state.cache.as_ref(), &cache_key).await {
        return Ok((cached["data"].clone(), cached["meta"].clone()));
    }

    let mut filter = doc! {
        "manifestStatus": "verified",
        "technologies.0": { "$exists": true },
    };
    if let Some(ref plat) = platform {
        filter.insert("platform", plat);
    }

    let rows = state
        .mongo
        .find_many(
            "builds",
            filter,
            MongoFindOptions {
                projection: Some(doc! {
                    "appName": 1,
                    "technologies": 1,
                    "firstSeenAt": 1,
                    "updatedAt": 1,
                    "platform": 1,
                }),
                ..Default::default()
            },
        )
        .await
        .map_err(|_| super::system::internal_error())?;

    #[derive(Default)]
    struct TechAggregate {
        build_count: u64,
        apps: HashSet<String>,
        platforms: BTreeSet<String>,
        latest_seen_at: Option<DateTime<Utc>>,
    }

    let mut groups: HashMap<(String, String), TechAggregate> = HashMap::new();
    for row in rows {
        let app_name = row.get_str("appName").unwrap_or_default().to_string();
        let row_platform = row
            .get_str("platform")
            .ok()
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let seen_at = [
            bson_to_utc(row.get("firstSeenAt")),
            bson_to_utc(row.get("updatedAt")),
        ]
        .into_iter()
        .flatten()
        .max();

        let Ok(techs) = row.get_array("technologies") else {
            continue;
        };
        for item in techs {
            let Some(tech_doc) = item.as_document() else {
                continue;
            };
            let Ok(sec) = tech_doc.get_str("section") else {
                continue;
            };
            let Ok(tech_name) = tech_doc.get_str("technology") else {
                continue;
            };
            if let Some(ref wanted_section) = section
                && !sec.eq_ignore_ascii_case(wanted_section)
            {
                continue;
            }
            let entry = groups
                .entry((sec.to_string(), tech_name.to_string()))
                .or_default();
            entry.build_count = entry.build_count.saturating_add(1);
            if !app_name.is_empty() {
                entry.apps.insert(app_name.clone());
            }
            if let Some(ref p) = row_platform {
                entry.platforms.insert(p.clone());
            }
            if let Some(dt) = seen_at
                && entry.latest_seen_at.is_none_or(|prev| dt > prev)
            {
                entry.latest_seen_at = Some(dt);
            }
        }
    }

    let mut aggregated: Vec<Value> = groups
        .into_iter()
        .map(|((sec, tech_name), agg)| {
            json!({
                "section": sec,
                "technology": tech_name,
                "buildCount": agg.build_count,
                "appCount": agg.apps.len() as u64,
                "platforms": agg.platforms.into_iter().collect::<Vec<_>>(),
                "latestSeenAt": agg.latest_seen_at.map(format_utc),
            })
        })
        .collect();

    aggregated.sort_by(|a, b| {
        let a_apps = a["appCount"].as_u64().unwrap_or(0);
        let b_apps = b["appCount"].as_u64().unwrap_or(0);
        let a_builds = a["buildCount"].as_u64().unwrap_or(0);
        let b_builds = b["buildCount"].as_u64().unwrap_or(0);
        let a_tech = a["technology"].as_str().unwrap_or("");
        let b_tech = b["technology"].as_str().unwrap_or("");
        let a_sec = a["section"].as_str().unwrap_or("");
        let b_sec = b["section"].as_str().unwrap_or("");
        b_apps
            .cmp(&a_apps)
            .then_with(|| b_builds.cmp(&a_builds))
            .then_with(|| a_tech.cmp(b_tech))
            .then_with(|| a_sec.cmp(b_sec))
    });

    let total_technologies = aggregated.len();
    aggregated.truncate(limit);

    let data = Value::Array(aggregated);
    let meta = json!({
        "count": data.as_array().map_or(0, Vec::len),
        "totalTechnologies": total_technologies,
    });
    v1_cache_set(
        state.cache.as_ref(),
        &cache_key,
        &json!({ "data": data, "meta": meta }),
        TECH_LIST_TTL,
    )
    .await;

    Ok((data, meta))
}

async fn list_technology_transitions(State(state): State<AppState>, request: Request) -> Response {
    let method = request.method().clone();
    let uri = request.uri().clone();
    let req_id = request_id(&request);
    let result = list_technology_transitions_inner(&state, &uri).await;
    finish(&method, &uri, &req_id, result)
}

async fn list_technology_transitions_inner(
    state: &AppState,
    uri: &Uri,
) -> Result<(Value, Value), ProblemError> {
    let query = parse_validated_query(
        uri,
        &["technology", "direction", "days", "limit"],
        |params| {
            if let Some(dir) = params.get("direction")
                && !matches!(dir.as_str(), "added" | "removed" | "all")
            {
                return vec![ProblemIssue {
                    pointer: Some("/direction".into()),
                    parameter: Some("direction".into()),
                    code: "INVALID_VALUE".into(),
                    message: "Invalid option: expected one of \"added\"|\"removed\"|\"all\"".into(),
                }];
            }
            Vec::new()
        },
    )?;

    let technology = optional_trimmed_param(&query, "technology", 100)?;
    let direction = query.get("direction").map(String::as_str).unwrap_or("all");
    let days = parse_integer(
        query.get("days").map(String::as_str),
        "days",
        Some(1),
        Some(90),
    )?
    .unwrap_or(30);
    let limit = parse_integer(
        query.get("limit").map(String::as_str),
        "limit",
        Some(1),
        Some(50),
    )?
    .unwrap_or(20) as usize;

    let cache_key = v1_cache_key(
        "technologies.transitions",
        &BTreeMap::from([
            ("days", json!(days)),
            ("direction", json!(direction)),
            ("limit", json!(limit)),
            (
                "technology",
                technology.as_ref().map_or(Value::Null, |t| json!(t)),
            ),
        ]),
    );
    if let Some(cached) = v1_cache_get(state.cache.as_ref(), &cache_key).await {
        return Ok((cached["data"].clone(), cached["meta"].clone()));
    }

    let cutoff = (state.now)() - chrono::Duration::days(days);
    let rows = state
        .mongo
        .find_many(
            "builds",
            doc! {
                "manifestStatus": "verified",
                "previousObservedBuildId": { "$ne": Bson::Null },
                "firstSeenAt": { "$gte": bson::DateTime::from_chrono(cutoff) },
            },
            MongoFindOptions {
                sort: Some(doc! { "firstSeenAt": -1, "_id": -1 }),
                limit: Some(250),
                ..Default::default()
            },
        )
        .await
        .map_err(|_| super::system::internal_error())?;

    let current_builds: Vec<BuildDocument> = rows
        .into_iter()
        .filter_map(|doc| bson::from_document::<BuildDocument>(doc).ok())
        .collect();

    let prev_ids: Vec<ObjectId> = current_builds
        .iter()
        .filter_map(|b| b.previous_observed_build_id)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();

    let prev_map: HashMap<ObjectId, BuildDocument> = if prev_ids.is_empty() {
        HashMap::new()
    } else {
        let prev_rows = state
            .mongo
            .find_many(
                "builds",
                doc! { "_id": { "$in": prev_ids } },
                MongoFindOptions::default(),
            )
            .await
            .map_err(|_| super::system::internal_error())?;
        prev_rows
            .into_iter()
            .filter_map(|doc| bson::from_document::<BuildDocument>(doc).ok())
            .map(|b| (b.id, b))
            .collect()
    };

    struct MatchedTransition {
        current: BuildDocument,
        previous: BuildDocument,
        added: Vec<BuildTechnology>,
        removed: Vec<BuildTechnology>,
        size_deltas: egdata_core::build_inspector::BuildSizeDeltas,
    }

    let filter_techs = |list: Vec<BuildTechnology>| -> Vec<BuildTechnology> {
        match technology {
            Some(ref wanted) => list
                .into_iter()
                .filter(|t| t.technology.eq_ignore_ascii_case(wanted))
                .collect(),
            None => list,
        }
    };

    let mut matched = Vec::new();
    for curr in current_builds {
        let Some(prev_id) = curr.previous_observed_build_id else {
            continue;
        };
        let Some(prev) = prev_map.get(&prev_id) else {
            continue;
        };
        let diff = diff_build_technologies(prev, &curr);
        let mut added = if direction == "removed" {
            Vec::new()
        } else {
            filter_techs(diff.added)
        };
        let mut removed = if direction == "added" {
            Vec::new()
        } else {
            filter_techs(diff.removed)
        };
        if direction == "added" {
            removed.clear();
        } else if direction == "removed" {
            added.clear();
        }
        if added.is_empty() && removed.is_empty() {
            continue;
        }
        matched.push(MatchedTransition {
            current: curr,
            previous: prev.clone(),
            added,
            removed,
            size_deltas: diff.size_deltas,
        });
        if matched.len() >= limit {
            break;
        }
    }

    let app_names: Vec<String> = matched
        .iter()
        .map(|m| m.current.app_name.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let offer_by_app = resolve_offers_for_apps(state, &app_names).await?;

    let items: Vec<Value> = matched
        .into_iter()
        .map(|entry| {
            let offer = offer_by_app
                .get(&entry.current.app_name)
                .cloned()
                .unwrap_or(Value::Null);
            let platform = effective_build_platform(&entry.current).to_string();
            json!({
                "buildId": entry.current.id.to_hex(),
                "previousBuildId": entry.previous.id.to_hex(),
                "appName": entry.current.app_name,
                "buildVersion": entry.current.build_version,
                "previousBuildVersion": entry.previous.build_version,
                "labelName": entry.current.label_name,
                "platform": platform,
                "firstSeenAt": entry.current.first_seen_at.map(format_utc),
                "added": entry.added,
                "removed": entry.removed,
                "sizeDeltas": entry.size_deltas,
                "offer": offer,
            })
        })
        .collect();

    let data = Value::Array(items);
    let meta = json!({
        "count": data.as_array().map_or(0, Vec::len),
        "days": days,
        "direction": direction,
        "technology": technology,
    });
    v1_cache_set(
        state.cache.as_ref(),
        &cache_key,
        &json!({ "data": data, "meta": meta }),
        TRANSITIONS_TTL,
    )
    .await;

    Ok((data, meta))
}

fn offer_summary(doc: &Document) -> Value {
    let id = doc.get_str("id").unwrap_or_default();
    let title = doc.get_str("title").unwrap_or_default();
    let namespace = doc.get_str("namespace").unwrap_or_default();
    let url_slug = doc.get_str("urlSlug").ok();
    serialize_value(&json!({
        "id": id,
        "title": title,
        "namespace": namespace,
        "urlSlug": url_slug,
    }))
}

async fn resolve_offers_for_apps(
    state: &AppState,
    app_names: &[String],
) -> Result<HashMap<String, Value>, ProblemError> {
    if app_names.is_empty() {
        return Ok(HashMap::new());
    }
    let assets = state
        .mongo
        .find_many(
            "assets",
            doc! { "artifactId": { "$in": app_names } },
            MongoFindOptions {
                projection: Some(doc! { "artifactId": 1, "itemId": 1 }),
                ..Default::default()
            },
        )
        .await
        .map_err(|_| super::system::internal_error())?;

    let mut item_ids_by_app: HashMap<String, Vec<String>> = HashMap::new();
    let mut all_item_ids: BTreeSet<String> = BTreeSet::new();
    for asset in assets {
        let Ok(app_id) = asset.get_str("artifactId") else {
            continue;
        };
        let Ok(item_id) = asset.get_str("itemId") else {
            continue;
        };
        if !app_id.is_empty() && !item_id.is_empty() {
            item_ids_by_app
                .entry(app_id.to_string())
                .or_default()
                .push(item_id.to_string());
            all_item_ids.insert(item_id.to_string());
        }
    }

    if all_item_ids.is_empty() {
        return Ok(HashMap::new());
    }

    let item_id_list: Vec<String> = all_item_ids.into_iter().collect();
    let items = state
        .mongo
        .find_many(
            "items",
            doc! { "id": { "$in": &item_id_list } },
            MongoFindOptions {
                projection: Some(doc! { "id": 1, "linkedOffers": 1 }),
                ..Default::default()
            },
        )
        .await
        .map_err(|_| super::system::internal_error())?;

    let mut linked_offers_by_item: HashMap<String, Vec<String>> = HashMap::new();
    let mut offer_ids: BTreeSet<String> = BTreeSet::new();
    for item in items {
        let Ok(item_id) = item.get_str("id") else {
            continue;
        };
        if let Ok(linked) = item.get_array("linkedOffers") {
            for offer_id_bson in linked {
                if let Some(oid) = offer_id_bson.as_str().filter(|s| !s.is_empty()) {
                    linked_offers_by_item
                        .entry(item_id.to_string())
                        .or_default()
                        .push(oid.to_string());
                    offer_ids.insert(oid.to_string());
                }
            }
        }
    }

    let offer_id_list: Vec<String> = offer_ids.into_iter().collect();
    let offers_filter = if offer_id_list.is_empty() {
        doc! { "items.id": { "$in": &item_id_list } }
    } else {
        doc! { "$or": [{ "id": { "$in": &offer_id_list } }, { "items.id": { "$in": &item_id_list } }] }
    };
    let offers = state
        .mongo
        .find_many(
            "offers",
            offers_filter,
            MongoFindOptions {
                projection: Some(doc! {
                    "id": 1,
                    "title": 1,
                    "namespace": 1,
                    "urlSlug": 1,
                    "offerType": 1,
                    "items": 1,
                }),
                ..Default::default()
            },
        )
        .await
        .map_err(|_| super::system::internal_error())?;

    let mut offers_by_id: HashMap<String, &Document> = HashMap::new();
    let mut offers_by_item: HashMap<String, Vec<&Document>> = HashMap::new();
    for offer in &offers {
        if let Ok(oid) = offer.get_str("id") {
            offers_by_id.insert(oid.to_string(), offer);
        }
        if let Ok(offer_items) = offer.get_array("items") {
            for item_doc in offer_items {
                if let Some(item_id) = item_doc.as_document().and_then(|d| d.get_str("id").ok()) {
                    offers_by_item
                        .entry(item_id.to_string())
                        .or_default()
                        .push(offer);
                }
            }
        }
    }

    let mut result = HashMap::new();
    for (app_name, item_ids) in item_ids_by_app {
        let mut candidates: Vec<&Document> = Vec::new();
        for item_id in &item_ids {
            if let Some(linked_ids) = linked_offers_by_item.get(item_id) {
                for offer_id in linked_ids {
                    if let Some(offer_doc) = offers_by_id.get(offer_id) {
                        candidates.push(offer_doc);
                    }
                }
            }
            if let Some(item_offers) = offers_by_item.get(item_id) {
                candidates.extend(item_offers.iter().copied());
            }
        }
        candidates.sort_by_key(|doc| {
            let is_base = doc.get_str("offerType").ok() == Some("BASE_GAME");
            (!is_base, doc.get_str("id").unwrap_or("").to_string())
        });
        if let Some(best) = candidates.first() {
            result.insert(app_name, offer_summary(best));
        }
    }

    Ok(result)
}

async fn inspect_build(
    State(state): State<AppState>,
    Path(id): Path<String>,
    request: Request,
) -> Response {
    let method = request.method().clone();
    let uri = request.uri().clone();
    let req_id = request_id(&request);
    let result = inspect_build_inner(&state, &id, &uri).await;
    finish(&method, &uri, &req_id, result)
}

async fn inspect_build_inner(
    state: &AppState,
    id: &str,
    uri: &Uri,
) -> Result<(Value, Value), ProblemError> {
    parse_strict_query_uri(uri, &[])?;
    let oid = ObjectId::parse_str(id).map_err(|_| invalid_build_id(id))?;
    let row = state
        .mongo
        .find_one("builds", doc! { "_id": oid }, None)
        .await
        .map_err(|_| super::system::internal_error())?
        .ok_or_else(|| {
            ProblemError::new(404, "BUILD_NOT_FOUND", format!("No build matches '{id}'."))
        })?;
    let build: BuildDocument =
        bson::from_document(row).map_err(|_| super::system::internal_error())?;

    let manifest_key = build
        .manifest_id
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or(&build.hash);
    let status = build_manifest_status(&build);
    let verified = status == ManifestStatus::Verified;

    let cache_key = v1_cache_key(
        "builds.inspect",
        &BTreeMap::from([
            ("id", json!(id)),
            ("manifest", json!(manifest_key)),
            ("status", json!(status)),
        ]),
    );
    if let Some(cached) = v1_cache_get(state.cache.as_ref(), &cache_key).await {
        return Ok((cached["data"].clone(), cached["meta"].clone()));
    }

    let report = inspect_verified_build(state, &build).await?;
    let platform = effective_build_platform(&build).to_string();
    let file_count = report.storage_breakdown.total_files;

    let data = json!({
        "buildId": build.id.to_hex(),
        "appName": build.app_name,
        "buildVersion": build.build_version,
        "labelName": build.label_name,
        "platform": platform,
        "manifestVerified": verified,
        "manifestStatus": status,
        "technologies": build.technologies.unwrap_or_default(),
        "sdkVersions": report.sdk_versions,
        "antiCheatAudit": report.anti_cheat_audit,
        "storageBreakdown": report.storage_breakdown,
    });
    let meta = json!({
        "manifestVerified": verified,
        "manifestStatus": status,
        "platform": platform,
        "fileCount": file_count,
    });

    v1_cache_set(
        state.cache.as_ref(),
        &cache_key,
        &json!({ "data": data, "meta": meta }),
        INSPECT_TTL,
    )
    .await;

    Ok((data, meta))
}

async fn get_offer_tech_audit(
    State(state): State<AppState>,
    Path(id): Path<String>,
    request: Request,
) -> Response {
    let method = request.method().clone();
    let uri = request.uri().clone();
    let req_id = request_id(&request);
    let result = match require_id_param(Some(&id), "id") {
        Ok(valid_id) => get_offer_tech_audit_inner(&state, &valid_id, &uri).await,
        Err(error) => Err(error),
    };
    finish(&method, &uri, &req_id, result)
}

async fn get_offer_tech_audit_inner(
    state: &AppState,
    id: &str,
    uri: &Uri,
) -> Result<(Value, Value), ProblemError> {
    parse_strict_query_uri(uri, &[])?;

    let cache_key = v1_cache_key("offers.techAudit", &BTreeMap::from([("id", json!(id))]));
    if let Some(cached) = v1_cache_get(state.cache.as_ref(), &cache_key).await {
        return Ok((cached["data"].clone(), cached["meta"].clone()));
    }

    let offer = state
        .mongo
        .find_one(
            "offers",
            doc! { "id": id },
            Some(doc! {
                "id": 1,
                "title": 1,
                "namespace": 1,
                "urlSlug": 1,
                "items": 1,
            }),
        )
        .await
        .map_err(|_| super::system::internal_error())?
        .ok_or_else(|| not_found("OFFER_NOT_FOUND", "No offer exists with this ID."))?;

    let sub_items = state
        .mongo
        .find_many(
            "offersubitems",
            doc! { "_id": id },
            MongoFindOptions {
                projection: Some(doc! { "_id": 1, "subItems": 1 }),
                ..Default::default()
            },
        )
        .await
        .map_err(|_| super::system::internal_error())?;

    let mut direct_item_ids: BTreeSet<String> = BTreeSet::new();
    if let Ok(arr) = offer.get_array("items") {
        for item in arr {
            if let Some(item_id) = item.as_document().and_then(|d| d.get_str("id").ok())
                && !item_id.is_empty()
            {
                direct_item_ids.insert(item_id.to_string());
            }
        }
    }
    for sub in sub_items {
        if let Ok(arr) = sub.get_array("subItems") {
            for item in arr {
                if let Some(item_id) = item.as_document().and_then(|d| d.get_str("id").ok())
                    && !item_id.is_empty()
                {
                    direct_item_ids.insert(item_id.to_string());
                }
            }
        }
    }

    let item_id_vec: Vec<String> = direct_item_ids.into_iter().collect();
    let items_filter = if item_id_vec.is_empty() {
        doc! { "linkedOffers": id }
    } else {
        doc! { "$or": [{ "id": { "$in": &item_id_vec } }, { "linkedOffers": id }] }
    };
    let item_docs = state
        .mongo
        .find_many(
            "items",
            items_filter,
            MongoFindOptions {
                projection: Some(doc! { "id": 1 }),
                ..Default::default()
            },
        )
        .await
        .map_err(|_| super::system::internal_error())?;

    let all_item_ids: Vec<String> = item_docs
        .into_iter()
        .filter_map(|d| d.get_str("id").ok().map(str::to_string))
        .filter(|s| !s.is_empty())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();

    let artifact_ids: Vec<String> = if all_item_ids.is_empty() {
        Vec::new()
    } else {
        let asset_docs = state
            .mongo
            .find_many(
                "assets",
                doc! { "itemId": { "$in": &all_item_ids } },
                MongoFindOptions {
                    projection: Some(doc! { "artifactId": 1 }),
                    ..Default::default()
                },
            )
            .await
            .map_err(|_| super::system::internal_error())?;
        asset_docs
            .into_iter()
            .filter_map(|d| d.get_str("artifactId").ok().map(str::to_string))
            .filter(|s| !s.is_empty())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    };

    let mut latest_by_platform: BTreeMap<String, BuildDocument> = BTreeMap::new();
    if !artifact_ids.is_empty() {
        let build_rows = state
            .mongo
            .find_many(
                "builds",
                doc! {
                    "appName": { "$in": &artifact_ids },
                    "manifestStatus": "verified",
                },
                MongoFindOptions {
                    sort: Some(doc! { "firstSeenAt": -1, "createdAt": -1, "_id": -1 }),
                    ..Default::default()
                },
            )
            .await
            .map_err(|_| super::system::internal_error())?;

        for row in build_rows {
            let Ok(build) = bson::from_document::<BuildDocument>(row) else {
                continue;
            };
            let plat = effective_build_platform(&build).to_string();
            latest_by_platform.entry(plat).or_insert(build);
        }
    }

    // Order platforms deterministically with Windows first.
    let mut ordered_builds: Vec<(String, BuildDocument)> = latest_by_platform.into_iter().collect();
    ordered_builds.sort_by(|(pa, _), (pb, _)| {
        let a_win = !pa.eq_ignore_ascii_case("Windows");
        let b_win = !pb.eq_ignore_ascii_case("Windows");
        a_win.cmp(&b_win).then_with(|| pa.cmp(pb))
    });

    let mut merged_techs: BTreeMap<(String, String), BuildTechnology> = BTreeMap::new();
    let mut merged_sdks: BTreeMap<(String, Option<String>, u64), SdkVersionFinding> =
        BTreeMap::new();
    let mut platform_audits: Vec<(String, BuildDocument, BuildInspectionReport)> =
        Vec::with_capacity(ordered_builds.len());

    for (plat, build) in ordered_builds {
        let report = inspect_verified_build(state, &build).await?;
        for tech in build.technologies.as_deref().unwrap_or_default() {
            merged_techs.insert(
                (tech.section.clone(), tech.technology.clone()),
                tech.clone(),
            );
        }
        for sdk in &report.sdk_versions {
            merged_sdks.insert(
                (sdk.file_name.clone(), sdk.file_hash.clone(), sdk.file_size),
                sdk.clone(),
            );
        }
        platform_audits.push((plat, build, report));
    }

    let audit_refs: Vec<(&str, &egdata_core::build_inspector::AntiCheatAudit)> = platform_audits
        .iter()
        .map(|(plat, _, report)| (plat.as_str(), &report.anti_cheat_audit))
        .collect();
    let combined_anticheat = merge_anti_cheat_audits(&audit_refs);

    let latest_patch_delta = if let Some((plat, primary, _)) = platform_audits.first()
        && let Some(prev_id) = primary.previous_observed_build_id
    {
        match state
            .mongo
            .find_one("builds", doc! { "_id": prev_id }, None)
            .await
            .map_err(|_| super::system::internal_error())?
            .and_then(|doc| bson::from_document::<BuildDocument>(doc).ok())
        {
            Some(prev_build) => {
                let diff = diff_build_technologies(&prev_build, primary);
                Some(json!({
                    "platform": plat,
                    "currentBuildId": primary.id.to_hex(),
                    "previousBuildId": prev_build.id.to_hex(),
                    "currentBuildVersion": primary.build_version,
                    "previousBuildVersion": prev_build.build_version,
                    "added": diff.added,
                    "removed": diff.removed,
                    "sizeDeltas": diff.size_deltas,
                }))
            }
            None => None,
        }
    } else {
        None
    };

    let platforms_json: Vec<Value> = platform_audits
        .into_iter()
        .map(|(plat, build, report)| {
            json!({
                "platform": plat,
                "buildId": build.id.to_hex(),
                "appName": build.app_name,
                "buildVersion": build.build_version,
                "labelName": build.label_name,
                "firstSeenAt": build.first_seen_at.map(format_utc),
                "technologies": build.technologies.unwrap_or_default(),
                "sdkVersions": report.sdk_versions,
                "antiCheatAudit": report.anti_cheat_audit,
                "storageBreakdown": report.storage_breakdown,
            })
        })
        .collect();

    let data = json!({
        "offer": offer_summary(&offer),
        "technologies": merged_techs.into_values().collect::<Vec<_>>(),
        "sdkVersions": merged_sdks.into_values().collect::<Vec<_>>(),
        "antiCheatAudit": combined_anticheat,
        "platforms": platforms_json,
        "latestPatchDelta": latest_patch_delta,
    });
    let meta = json!({
        "offerId": id,
        "platformCount": data["platforms"].as_array().map_or(0, Vec::len),
    });

    v1_cache_set(
        state.cache.as_ref(),
        &cache_key,
        &json!({ "data": data, "meta": meta }),
        AUDIT_TTL,
    )
    .await;

    Ok((data, meta))
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use bson::{Document, doc, oid::ObjectId};
    use chrono::TimeZone;
    use egdata_core::{
        error::CoreError,
        ports::{MongoDocumentStream, MongoFindOptions, MongoStorePort, ResponseCachePort},
    };
    use futures::stream;
    use http_body_util::BodyExt;
    use serde_json::{Value, json};
    use tower::ServiceExt;

    use crate::state::ApiConfig;
    use crate::test_support::test_app_state;

    #[derive(Default)]
    struct MockCache {
        store: Mutex<HashMap<String, String>>,
    }

    use std::collections::HashMap;

    #[async_trait]
    impl ResponseCachePort for MockCache {
        async fn get(&self, key: &str) -> Result<Option<String>, CoreError> {
            Ok(self.store.lock().unwrap().get(key).cloned())
        }
        async fn set(&self, key: &str, value: &str, _ttl_seconds: u64) -> Result<(), CoreError> {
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
        builds_find_one: Vec<Document>,
        builds_find_many: Arc<Mutex<VecDeque<Vec<Document>>>>,
        files_stream: Vec<Document>,
        offers_find_one: Option<Document>,
        offers_find_many: Vec<Document>,
        offersubitems_find_many: Vec<Document>,
        items_find_many: Vec<Document>,
        assets_find_many: Vec<Document>,
        fail_collection: Option<String>,
        fail_stream: bool,
        fail_stream_item: bool,
        recorded_streams: Arc<Mutex<Vec<(Document, MongoFindOptions)>>>,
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
            match collection {
                "builds" => {
                    if let Ok(oid) = filter.get_object_id("_id") {
                        return Ok(self
                            .builds_find_one
                            .iter()
                            .find(|d| d.get_object_id("_id").ok() == Some(oid))
                            .cloned());
                    }
                    Ok(self.builds_find_one.first().cloned())
                }
                "offers" => Ok(self.offers_find_one.clone()),
                _ => Ok(None),
            }
        }

        async fn find_many(
            &self,
            collection: &str,
            _filter: Document,
            _options: MongoFindOptions,
        ) -> Result<Vec<Document>, CoreError> {
            if self.fail_collection.as_deref() == Some(collection) {
                return Err(CoreError::Internal("db failure".into()));
            }
            match collection {
                "builds" => Ok(self
                    .builds_find_many
                    .lock()
                    .unwrap()
                    .pop_front()
                    .unwrap_or_default()),
                "offers" => Ok(self.offers_find_many.clone()),
                "offersubitems" => Ok(self.offersubitems_find_many.clone()),
                "items" => Ok(self.items_find_many.clone()),
                "assets" => Ok(self.assets_find_many.clone()),
                _ => Ok(Vec::new()),
            }
        }

        async fn find_stream(
            &self,
            collection: &str,
            filter: Document,
            options: MongoFindOptions,
        ) -> Result<MongoDocumentStream, CoreError> {
            self.recorded_streams
                .lock()
                .unwrap()
                .push((filter, options));
            if self.fail_stream || self.fail_collection.as_deref() == Some(collection) {
                return Err(CoreError::Internal("stream failure".into()));
            }
            if self.fail_stream_item {
                return Ok(Box::pin(stream::iter(vec![Err(CoreError::Internal(
                    "stream item failure".into(),
                ))])));
            }
            Ok(Box::pin(stream::iter(
                self.files_stream.clone().into_iter().map(Ok),
            )))
        }

        async fn aggregate(
            &self,
            _collection: &str,
            _pipeline: Vec<Document>,
        ) -> Result<Vec<Document>, CoreError> {
            Ok(Vec::new())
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
            Ok(Vec::new())
        }

        async fn insert_one(&self, _collection: &str, _doc: Document) -> Result<(), CoreError> {
            Ok(())
        }

        async fn update_one(
            &self,
            _collection: &str,
            _filter: Document,
            _update: Document,
            _upsert: bool,
        ) -> Result<u64, CoreError> {
            Ok(0)
        }

        async fn delete_one(&self, _collection: &str, _filter: Document) -> Result<u64, CoreError> {
            Ok(0)
        }

        async fn ping(&self) -> Result<bool, CoreError> {
            Ok(true)
        }
    }

    fn req(uri: &str) -> Request<Body> {
        Request::builder()
            .method("GET")
            .uri(uri)
            .header("x-egdata-key-id", "key_test")
            .header("x-egdata-key-tier", "free")
            .header("x-request-id", "req_tech_test")
            .body(Body::empty())
            .unwrap()
    }

    async fn read_json(resp: axum::response::Response) -> Value {
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).unwrap()
    }

    fn make_app(mongo: MockMongo, cache: Arc<MockCache>) -> axum::Router {
        let mut state = test_app_state(ApiConfig::default());
        state.now = || {
            chrono::Utc
                .with_ymd_and_hms(2026, 11, 29, 12, 0, 0)
                .unwrap()
        };
        state.mongo = Arc::new(mongo);
        state.cache = cache;
        crate::router(&state).with_state(state)
    }

    #[tokio::test]
    async fn list_technologies_aggregates_filters_caches_and_validates() {
        let mongo = MockMongo {
            builds_find_many: Arc::new(Mutex::new(VecDeque::from(vec![vec![
                doc! {
                    "appName": "AppOne",
                    "platform": "Windows",
                    "firstSeenAt": bson::DateTime::from_millis(1_700_000_000_000),
                    "technologies": [
                        { "section": "Engine", "technology": "Unreal Engine 5" },
                        { "section": "Upscaling", "technology": "NVIDIA DLSS" },
                    ],
                },
                doc! {
                    "appName": "AppTwo",
                    "platform": "Mac",
                    "updatedAt": "2026-01-02T00:00:00Z",
                    "technologies": [
                        { "section": "Engine", "technology": "Unreal Engine 5" },
                    ],
                },
            ]]))),
            ..Default::default()
        };
        let cache = Arc::new(MockCache::default());
        let app = make_app(mongo, cache.clone());

        // Miss -> compute -> cache set
        let resp = app
            .clone()
            .oneshot(req(
                "/v1/technologies?section=engine&platform=Windows&limit=10",
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = read_json(resp).await;
        assert_eq!(body["meta"]["totalTechnologies"], 1);
        assert_eq!(body["data"][0]["technology"], "Unreal Engine 5");
        assert_eq!(body["data"][0]["appCount"], 2);
        assert_eq!(body["data"][0]["buildCount"], 2);
        assert_eq!(body["data"][0]["platforms"], json!(["Mac", "Windows"]));

        // Cache hit
        let hit = app
            .clone()
            .oneshot(req(
                "/v1/technologies?section=engine&platform=Windows&limit=10",
            ))
            .await
            .unwrap();
        assert_eq!(hit.status(), StatusCode::OK);
        assert_eq!(read_json(hit).await["data"][0]["appCount"], 2);

        // Validation errors
        for bad_uri in [
            "/v1/technologies?unknown=1",
            "/v1/technologies?section=",
            &format!("/v1/technologies?section={}", "a".repeat(65)),
            "/v1/technologies?limit=101",
            "/v1/technologies?limit=abc",
        ] {
            let bad = app.clone().oneshot(req(bad_uri)).await.unwrap();
            assert_eq!(bad.status(), StatusCode::BAD_REQUEST, "{bad_uri}");
            assert_eq!(read_json(bad).await["code"], "INVALID_QUERY");
        }

        // DB failure
        let err_app = make_app(
            MockMongo {
                fail_collection: Some("builds".into()),
                ..Default::default()
            },
            Arc::new(MockCache::default()),
        );
        let err_resp = err_app.oneshot(req("/v1/technologies")).await.unwrap();
        assert_eq!(err_resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[tokio::test]
    async fn list_technology_transitions_computes_diffs_and_resolves_offers() {
        let prev_id = ObjectId::new();
        let curr_id = ObjectId::new();
        let curr_no_change_id = ObjectId::new();
        let prev_no_change_id = ObjectId::new();

        let mongo = MockMongo {
            builds_find_many: Arc::new(Mutex::new(VecDeque::from(vec![
                vec![
                    doc! {
                        "_id": curr_id,
                        "appName": "Art1",
                        "buildVersion": "2.0",
                        "labelName": "Live-Windows",
                        "platform": "Windows",
                        "hash": "h2",
                        "previousObservedBuildId": prev_id,
                        "firstSeenAt": bson::DateTime::from_millis(1_795_000_000_000),
                        "installedSizeBytes": 2000_i64,
                        "downloadSizeBytes": 1000_i64,
                        "technologies": [
                            { "section": "Upscaling", "technology": "NVIDIA DLSS" },
                        ],
                    },
                    doc! {
                        "_id": curr_no_change_id,
                        "appName": "Art2",
                        "buildVersion": "1.1",
                        "labelName": "Live-Windows",
                        "platform": "Windows",
                        "hash": "h3",
                        "previousObservedBuildId": prev_no_change_id,
                        "firstSeenAt": bson::DateTime::from_millis(1_795_000_000_000),
                        "technologies": [
                            { "section": "Engine", "technology": "Unity" },
                        ],
                    },
                ],
                vec![
                    doc! {
                        "_id": prev_id,
                        "appName": "Art1",
                        "buildVersion": "1.0",
                        "labelName": "Live-Windows",
                        "platform": "Windows",
                        "hash": "h1",
                        "installedSizeBytes": 1500_i64,
                        "downloadSizeBytes": 800_i64,
                        "technologies": [
                            { "section": "Audio", "technology": "FMOD" },
                        ],
                    },
                    doc! {
                        "_id": prev_no_change_id,
                        "appName": "Art2",
                        "buildVersion": "1.0",
                        "labelName": "Live-Windows",
                        "platform": "Windows",
                        "hash": "h0",
                        "technologies": [
                            { "section": "Engine", "technology": "Unity" },
                        ],
                    },
                ],
            ]))),
            assets_find_many: vec![doc! { "artifactId": "Art1", "itemId": "Item1" }],
            items_find_many: vec![doc! { "id": "Item1", "linkedOffers": ["Offer1"] }],
            offers_find_many: vec![doc! {
                "id": "Offer1",
                "title": "Cool Game",
                "namespace": "ns1",
                "urlSlug": "cool-game",
                "offerType": "BASE_GAME",
                "items": [{ "id": "Item1" }],
            }],
            ..Default::default()
        };
        let cache = Arc::new(MockCache::default());
        let app = make_app(mongo, cache);

        let resp = app
            .clone()
            .oneshot(req(
                "/v1/technologies/transitions?technology=nvidia%20dlss&direction=added&days=30&limit=10",
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = read_json(resp).await;
        assert_eq!(body["meta"]["count"], 1);
        assert_eq!(body["data"][0]["added"][0]["technology"], "NVIDIA DLSS");
        assert_eq!(body["data"][0]["removed"], json!([]));
        assert_eq!(body["data"][0]["offer"]["title"], "Cool Game");
        assert_eq!(
            body["data"][0]["sizeDeltas"]["installedSizeBytes"]["delta"],
            500
        );

        // Cache hit
        let hit = app
            .clone()
            .oneshot(req(
                "/v1/technologies/transitions?technology=nvidia%20dlss&direction=added&days=30&limit=10",
            ))
            .await
            .unwrap();
        assert_eq!(hit.status(), StatusCode::OK);

        // Validation errors
        let bad_dir = app
            .clone()
            .oneshot(req("/v1/technologies/transitions?direction=sideways"))
            .await
            .unwrap();
        assert_eq!(bad_dir.status(), StatusCode::BAD_REQUEST);
        assert_eq!(read_json(bad_dir).await["code"], "INVALID_QUERY");

        let bad_days = app
            .clone()
            .oneshot(req("/v1/technologies/transitions?days=91"))
            .await
            .unwrap();
        assert_eq!(bad_days.status(), StatusCode::BAD_REQUEST);

        // Empty results path (removed filter when no builds exist)
        let empty_app = make_app(MockMongo::default(), Arc::new(MockCache::default()));
        let empty_resp = empty_app
            .oneshot(req("/v1/technologies/transitions?direction=removed"))
            .await
            .unwrap();
        assert_eq!(empty_resp.status(), StatusCode::OK);
        assert_eq!(read_json(empty_resp).await["data"], json!([]));

        // Removed direction + offer resolved via items.id (no linkedOffers) + direction=all
        let removed_app = make_app(
            MockMongo {
                builds_find_many: Arc::new(Mutex::new(VecDeque::from(vec![
                    vec![doc! {
                        "_id": curr_id,
                        "appName": "ArtNoLink",
                        "buildVersion": "2.0",
                        "labelName": "Live-Windows",
                        "platform": "Windows",
                        "hash": "h2",
                        "previousObservedBuildId": prev_id,
                        "firstSeenAt": bson::DateTime::from_millis(1_795_000_000_000),
                        "technologies": [],
                    }],
                    vec![doc! {
                        "_id": prev_id,
                        "appName": "ArtNoLink",
                        "buildVersion": "1.0",
                        "labelName": "Live-Windows",
                        "platform": "Windows",
                        "hash": "h1",
                        "technologies": [{ "section": "Audio", "technology": "FMOD" }],
                    }],
                ]))),
                assets_find_many: vec![doc! { "artifactId": "ArtNoLink", "itemId": "ItemNoLink" }],
                items_find_many: vec![doc! { "id": "ItemNoLink" }],
                offers_find_many: vec![doc! {
                    "id": "OfferViaItems",
                    "title": "Items Game",
                    "namespace": "ns2",
                    "offerType": "BASE_GAME",
                    "items": [{ "id": "ItemNoLink" }],
                }],
                ..Default::default()
            },
            Arc::new(MockCache::default()),
        );
        let rem_resp = removed_app
            .clone()
            .oneshot(req(
                "/v1/technologies/transitions?direction=removed&limit=1",
            ))
            .await
            .unwrap();
        assert_eq!(rem_resp.status(), StatusCode::OK);
        let rem_body = read_json(rem_resp).await;
        assert_eq!(rem_body["data"][0]["removed"][0]["technology"], "FMOD");
        assert_eq!(rem_body["data"][0]["offer"]["id"], "OfferViaItems");
    }

    #[tokio::test]
    async fn inspect_build_streams_verified_handles_unverified_404_400_and_cache() {
        let verified_id = ObjectId::new();
        let unverified_id = ObjectId::new();
        let missing_id = ObjectId::new();

        let mongo = MockMongo {
            builds_find_one: vec![
                doc! {
                    "_id": verified_id,
                    "appName": "TestApp",
                    "buildVersion": "1.0",
                    "labelName": "Live-Windows",
                    "platform": "Windows",
                    "hash": "hash1",
                    "manifestId": "man1",
                    "manifestStatus": "verified",
                    "technologies": [{ "section": "Engine", "technology": "Unreal Engine 5" }],
                },
                doc! {
                    "_id": unverified_id,
                    "appName": "TestApp",
                    "buildVersion": "0.9",
                    "labelName": "Live-Windows",
                    "platform": "Windows",
                    "hash": "hash0",
                    "manifestStatus": "processing",
                    "technologies": [{ "section": "Engine", "technology": "Unreal Engine 5" }],
                },
            ],
            files_stream: vec![
                doc! {
                    "fileName": "Engine/Plugins/DLSS/v3.7.20/nvngx_dlss.dll",
                    "fileHash": "6a8818c3c2957b28f0f43f8e2e6f1e4f58f9b0a1",
                    "fileSize": 1000_i64,
                    "fileMetaFlags": 0_i32,
                },
                doc! {
                    "fileName": "EasyAntiCheat/EasyAntiCheat_EOS_Setup.exe",
                    "fileHash": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                    "fileSize": 2000_i64,
                    "fileMetaFlags": 4_i32,
                },
            ],
            ..Default::default()
        };
        let recorded_streams = mongo.recorded_streams.clone();
        let app = make_app(mongo, Arc::new(MockCache::default()));

        // Verified build inspect
        let resp = app
            .clone()
            .oneshot(req(&format!("/v1/builds/{}/inspect", verified_id.to_hex())))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        {
            let streams = recorded_streams.lock().unwrap();
            assert_eq!(streams.len(), 1);
            assert_eq!(
                streams[0].0,
                doc! { "manifestId": { "$eq": "man1", "$type": "string" } }
            );
            assert_eq!(streams[0].1.batch_size, Some(5_000));
            assert_eq!(
                streams[0]
                    .1
                    .projection
                    .as_ref()
                    .and_then(|p| p.get_i32("_id").ok()),
                Some(0)
            );
        }
        let body = read_json(resp).await;
        assert_eq!(body["data"]["manifestVerified"], true);
        assert_eq!(body["data"]["sdkVersions"][0]["detectedVersion"], "3.7.20");
        assert_eq!(
            body["data"]["antiCheatAudit"]["linuxReadiness"],
            "windows_anticheat_without_linux_module"
        );
        assert_eq!(body["data"]["storageBreakdown"]["totalFiles"], 2);

        // Cache hit
        let hit = app
            .clone()
            .oneshot(req(&format!("/v1/builds/{}/inspect", verified_id.to_hex())))
            .await
            .unwrap();
        assert_eq!(hit.status(), StatusCode::OK);

        // Unverified build returns graceful 200
        let unv = app
            .clone()
            .oneshot(req(&format!(
                "/v1/builds/{}/inspect",
                unverified_id.to_hex()
            )))
            .await
            .unwrap();
        assert_eq!(unv.status(), StatusCode::OK);
        let unv_body = read_json(unv).await;
        assert_eq!(unv_body["data"]["manifestVerified"], false);
        assert_eq!(unv_body["data"]["sdkVersions"], json!([]));

        // Invalid build id -> 400
        let bad_id = app
            .clone()
            .oneshot(req("/v1/builds/not-an-oid/inspect"))
            .await
            .unwrap();
        assert_eq!(bad_id.status(), StatusCode::BAD_REQUEST);
        assert_eq!(read_json(bad_id).await["code"], "INVALID_BUILD_ID");

        // Missing build -> 404
        let not_found_resp = app
            .clone()
            .oneshot(req(&format!("/v1/builds/{}/inspect", missing_id.to_hex())))
            .await
            .unwrap();
        assert_eq!(not_found_resp.status(), StatusCode::NOT_FOUND);
        assert_eq!(read_json(not_found_resp).await["code"], "BUILD_NOT_FOUND");

        // Extra query param -> 400
        let bad_q = app
            .clone()
            .oneshot(req(&format!(
                "/v1/builds/{}/inspect?foo=bar",
                verified_id.to_hex()
            )))
            .await
            .unwrap();
        assert_eq!(bad_q.status(), StatusCode::BAD_REQUEST);

        // Verified build without manifestId falls back to manifestHash
        let fallback_id = ObjectId::new();
        let fallback_app = make_app(
            MockMongo {
                builds_find_one: vec![doc! {
                    "_id": fallback_id,
                    "appName": "TestApp",
                    "buildVersion": "1.1",
                    "labelName": "Live-Linux",
                    "platform": "Linux",
                    "hash": "hash_only",
                    "manifestStatus": "verified",
                }],
                ..Default::default()
            },
            Arc::new(MockCache::default()),
        );
        let fb_resp = fallback_app
            .oneshot(req(&format!("/v1/builds/{}/inspect", fallback_id.to_hex())))
            .await
            .unwrap();
        assert_eq!(fb_resp.status(), StatusCode::OK);
        assert_eq!(
            read_json(fb_resp).await["data"]["antiCheatAudit"]["linuxReadiness"],
            "native_linux_or_mac"
        );

        // Stream failure -> 500
        let err_app = make_app(
            MockMongo {
                builds_find_one: vec![doc! {
                    "_id": verified_id,
                    "appName": "TestApp",
                    "buildVersion": "1.0",
                    "labelName": "Live-Windows",
                    "platform": "Windows",
                    "hash": "hash1",
                    "manifestStatus": "verified",
                }],
                fail_stream: true,
                ..Default::default()
            },
            Arc::new(MockCache::default()),
        );
        let err_resp = err_app
            .oneshot(req(&format!("/v1/builds/{}/inspect", verified_id.to_hex())))
            .await
            .unwrap();
        assert_eq!(err_resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[tokio::test]
    async fn offer_tech_audit_merges_platforms_computes_patch_delta_and_handles_404() {
        let win_id = ObjectId::new();
        let prev_win_id = ObjectId::new();
        let mac_id = ObjectId::new();

        let mongo = MockMongo {
            offers_find_one: Some(doc! {
                "id": "offer-123",
                "title": "Sample Game",
                "namespace": "ns-1",
                "urlSlug": "sample-game",
                "items": [{ "id": "item-1" }],
            }),
            offersubitems_find_many: vec![doc! {
                "_id": "offer-123",
                "subItems": [{ "id": "item-2" }],
            }],
            items_find_many: vec![doc! { "id": "item-1" }, doc! { "id": "item-2" }],
            assets_find_many: vec![
                doc! { "artifactId": "ArtWin" },
                doc! { "artifactId": "ArtMac" },
            ],
            builds_find_many: Arc::new(Mutex::new(VecDeque::from(vec![vec![
                doc! {
                    "_id": win_id,
                    "appName": "ArtWin",
                    "buildVersion": "2.0",
                    "labelName": "Live-Windows",
                    "platform": "Windows",
                    "hash": "hw2",
                    "manifestId": "mw2",
                    "manifestStatus": "verified",
                    "previousObservedBuildId": prev_win_id,
                    "installedSizeBytes": 2000_i64,
                    "technologies": [
                        { "section": "Engine", "technology": "Unreal Engine 5" },
                        { "section": "Upscaling", "technology": "NVIDIA DLSS" },
                    ],
                },
                doc! {
                    "_id": mac_id,
                    "appName": "ArtMac",
                    "buildVersion": "2.0",
                    "labelName": "Live-Mac",
                    "platform": "Mac",
                    "hash": "hm2",
                    "manifestId": "mm2",
                    "manifestStatus": "verified",
                    "technologies": [
                        { "section": "Engine", "technology": "Unreal Engine 5" },
                    ],
                },
            ]]))),
            builds_find_one: vec![doc! {
                "_id": prev_win_id,
                "appName": "ArtWin",
                "buildVersion": "1.0",
                "labelName": "Live-Windows",
                "platform": "Windows",
                "hash": "hw1",
                "manifestStatus": "verified",
                "installedSizeBytes": 1500_i64,
                "technologies": [
                    { "section": "Engine", "technology": "Unreal Engine 5" },
                ],
            }],
            files_stream: vec![doc! {
                "fileName": "Game/Binaries/Win64/nvngx_dlss.dll",
                "fileHash": "6a8818c3c2957b28f0f43f8e2e6f1e4f58f9b0a1",
                "fileSize": 1024_i64,
            }],
            ..Default::default()
        };
        let app = make_app(mongo, Arc::new(MockCache::default()));

        let resp = app
            .clone()
            .oneshot(req("/v1/offers/offer-123/tech-audit"))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = read_json(resp).await;
        assert_eq!(body["data"]["offer"]["id"], "offer-123");
        assert_eq!(body["meta"]["platformCount"], 2);
        assert_eq!(body["data"]["platforms"][0]["platform"], "Windows");
        assert_eq!(body["data"]["platforms"][1]["platform"], "Mac");
        assert_eq!(
            body["data"]["latestPatchDelta"]["added"][0]["technology"],
            "NVIDIA DLSS"
        );
        assert_eq!(
            body["data"]["latestPatchDelta"]["sizeDeltas"]["installedSizeBytes"]["delta"],
            500
        );

        // Cache hit
        let hit = app
            .clone()
            .oneshot(req("/v1/offers/offer-123/tech-audit"))
            .await
            .unwrap();
        assert_eq!(hit.status(), StatusCode::OK);

        // Invalid query param -> 400
        let bad_q = app
            .clone()
            .oneshot(req("/v1/offers/offer-123/tech-audit?extra=1"))
            .await
            .unwrap();
        assert_eq!(bad_q.status(), StatusCode::BAD_REQUEST);

        // Missing offer -> 404
        let missing_app = make_app(MockMongo::default(), Arc::new(MockCache::default()));
        let not_found_resp = missing_app
            .oneshot(req("/v1/offers/missing-offer/tech-audit"))
            .await
            .unwrap();
        assert_eq!(not_found_resp.status(), StatusCode::NOT_FOUND);
        assert_eq!(read_json(not_found_resp).await["code"], "OFFER_NOT_FOUND");

        // Blank id -> 400
        let bad_id = app
            .clone()
            .oneshot(req("/v1/offers/%20/tech-audit"))
            .await
            .unwrap();
        assert_eq!(bad_id.status(), StatusCode::BAD_REQUEST);

        // Offer with no items/assets -> 200 with empty platforms
        let empty_offer_app = make_app(
            MockMongo {
                offers_find_one: Some(doc! {
                    "id": "empty-offer",
                    "title": "Empty Offer",
                    "namespace": "ns-e",
                }),
                ..Default::default()
            },
            Arc::new(MockCache::default()),
        );
        let empty_offer_resp = empty_offer_app
            .oneshot(req("/v1/offers/empty-offer/tech-audit"))
            .await
            .unwrap();
        assert_eq!(empty_offer_resp.status(), StatusCode::OK);
        let empty_offer_body = read_json(empty_offer_resp).await;
        assert_eq!(empty_offer_body["meta"]["platformCount"], 0);
        assert_eq!(empty_offer_body["data"]["latestPatchDelta"], Value::Null);

        // DB error -> 500
        let err_offer_app = make_app(
            MockMongo {
                fail_collection: Some("offers".into()),
                ..Default::default()
            },
            Arc::new(MockCache::default()),
        );
        let err_offer_resp = err_offer_app
            .oneshot(req("/v1/offers/any-offer/tech-audit"))
            .await
            .unwrap();
        assert_eq!(err_offer_resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[tokio::test]
    async fn tech_intelligence_covers_malformed_rows_tiebreaks_and_additional_db_failures() {
        let curr_id = ObjectId::new();
        let dangling_prev_id = ObjectId::new();

        // Malformed technology entries + tie-breaks + limit truncation in /v1/technologies
        let tech_app = make_app(
            MockMongo {
                builds_find_many: Arc::new(Mutex::new(VecDeque::from(vec![vec![
                    doc! {
                        "appName": "",
                        "platform": "",
                        "technologies": [
                            "not-a-doc",
                            { "technology": "MissingSection" },
                            { "section": "Engine" },
                            { "section": "Engine", "technology": "Unity" },
                            { "section": "Audio", "technology": "FMOD" },
                            { "section": "Audio", "technology": "Wwise" },
                        ],
                    },
                    doc! {
                        "appName": "AppA",
                        "platform": "Windows",
                        "technologies": "not-an-array",
                    },
                ]]))),
                ..Default::default()
            },
            Arc::new(MockCache::default()),
        );
        let resp = tech_app
            .clone()
            .oneshot(req("/v1/technologies?limit=2"))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = read_json(resp).await;
        assert_eq!(body["meta"]["totalTechnologies"], 3);
        assert_eq!(body["meta"]["count"], 2);
        // Tie-broken alphabetically: FMOD before Unity before Wwise
        assert_eq!(body["data"][0]["technology"], "FMOD");
        assert_eq!(body["data"][1]["technology"], "Unity");

        // Invalid platform param (> 32 chars)
        let bad_plat = tech_app
            .oneshot(req(&format!(
                "/v1/technologies?platform={}",
                "p".repeat(33)
            )))
            .await
            .unwrap();
        assert_eq!(bad_plat.status(), StatusCode::BAD_REQUEST);

        // Transitions with dangling previousObservedBuildId and direction=all
        let trans_app = make_app(
            MockMongo {
                builds_find_many: Arc::new(Mutex::new(VecDeque::from(vec![
                    vec![doc! {
                        "_id": curr_id,
                        "appName": "DanglingApp",
                        "buildVersion": "2.0",
                        "labelName": "Live-Windows",
                        "platform": "Windows",
                        "hash": "hd",
                        "previousObservedBuildId": dangling_prev_id,
                        "firstSeenAt": bson::DateTime::from_millis(1_795_000_000_000),
                        "technologies": [{ "section": "Engine", "technology": "Unity" }],
                    }],
                    vec![],
                ]))),
                ..Default::default()
            },
            Arc::new(MockCache::default()),
        );
        let trans_resp = trans_app
            .oneshot(req("/v1/technologies/transitions?direction=all"))
            .await
            .unwrap();
        assert_eq!(trans_resp.status(), StatusCode::OK);
        assert_eq!(read_json(trans_resp).await["data"], json!([]));

        // DB errors across secondary collections for transitions and tech-audit
        for fail_col in ["builds", "assets", "items", "offersubitems"] {
            let err_audit = make_app(
                MockMongo {
                    offers_find_one: Some(doc! {
                        "id": "o1",
                        "title": "O1",
                        "namespace": "ns1",
                        "items": [{ "id": "i1" }],
                    }),
                    items_find_many: vec![doc! { "id": "i1" }],
                    assets_find_many: vec![doc! { "artifactId": "a1" }],
                    fail_collection: Some(fail_col.into()),
                    ..Default::default()
                },
                Arc::new(MockCache::default()),
            );
            let r = err_audit
                .oneshot(req("/v1/offers/o1/tech-audit"))
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::INTERNAL_SERVER_ERROR, "{fail_col}");
        }

        // inspect_build DB failure on builds.find_one
        let err_inspect = make_app(
            MockMongo {
                fail_collection: Some("builds".into()),
                ..Default::default()
            },
            Arc::new(MockCache::default()),
        );
        let r = err_inspect
            .oneshot(req(&format!("/v1/builds/{}/inspect", curr_id.to_hex())))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::INTERNAL_SERVER_ERROR);

        // inspect_build stream item failure -> 500
        let err_stream_item = make_app(
            MockMongo {
                builds_find_one: vec![doc! {
                    "_id": curr_id,
                    "appName": "StreamErrApp",
                    "buildVersion": "1.0",
                    "labelName": "Live-Windows",
                    "platform": "Windows",
                    "hash": "hs",
                    "manifestStatus": "verified",
                }],
                fail_stream_item: true,
                ..Default::default()
            },
            Arc::new(MockCache::default()),
        );
        let rsi = err_stream_item
            .oneshot(req(&format!("/v1/builds/{}/inspect", curr_id.to_hex())))
            .await
            .unwrap();
        assert_eq!(rsi.status(), StatusCode::INTERNAL_SERVER_ERROR);

        // tech-audit with missing previousObservedBuildId doc -> latestPatchDelta is null
        let missing_prev_audit = make_app(
            MockMongo {
                offers_find_one: Some(doc! {
                    "id": "o-miss-prev",
                    "title": "MissPrev",
                    "namespace": "ns-mp",
                    "items": [{ "id": "i-mp" }],
                }),
                items_find_many: vec![doc! { "id": "i-mp" }],
                assets_find_many: vec![doc! { "artifactId": "ArtMP" }],
                builds_find_many: Arc::new(Mutex::new(VecDeque::from(vec![vec![doc! {
                    "_id": curr_id,
                    "appName": "ArtMP",
                    "buildVersion": "2.0",
                    "labelName": "Live-Windows",
                    "platform": "Windows",
                    "hash": "hmp",
                    "manifestStatus": "verified",
                    "previousObservedBuildId": dangling_prev_id,
                }]]))),
                ..Default::default()
            },
            Arc::new(MockCache::default()),
        );
        let rmp = missing_prev_audit
            .oneshot(req("/v1/offers/o-miss-prev/tech-audit"))
            .await
            .unwrap();
        assert_eq!(rmp.status(), StatusCode::OK);
        assert_eq!(
            read_json(rmp).await["data"]["latestPatchDelta"],
            Value::Null
        );
    }
}

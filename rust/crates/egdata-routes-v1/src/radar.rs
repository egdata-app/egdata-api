//! Activity radar & shadow-drop detection route (`GET /v1/radar`).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use axum::{
    extract::{Request, State},
    http::{Method, Uri},
    response::Response,
};
use bson::{Bson, Document, doc, oid::ObjectId};
use chrono::{DateTime, Utc};
use egdata_core::{
    builds::BuildDocument,
    ports::MongoFindOptions,
    radar::{
        RadarAchievementSetInput, RadarBuildInput, RadarChangelogEntry, RadarChangelogFieldChange,
        RadarInput, RadarLens, RadarOfferRecord, evaluate_radar, offer_priority_key,
        suppress_changelog_sweeps,
    },
    v1::{ProblemError, ProblemIssue, parse_integer, regional_params},
};
use serde_json::{Value, json};

use super::{
    RouteGroup,
    helpers::{
        V1RequestContext, json_success, parse_validated_query, problem_response, v1_cache_get,
        v1_cache_key, v1_cache_set,
    },
    system::{internal_error, localize_ordered_rows},
};
use crate::state::AppState;

const RADAR_CACHE_TTL: u64 = 300;
const CHANGELOG_SCAN_LIMIT: i64 = 2000;
const BUILD_SCAN_LIMIT: i64 = 300;
const ACHIEVEMENT_SET_SCAN_LIMIT: i64 = 200;

/// Mounts the activity radar route under `prefix` (`/v1`).
pub fn route_group(prefix: &str) -> RouteGroup {
    RouteGroup::new(prefix).get("/radar", get_activity_radar)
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

fn bson_to_utc(value: Option<&Bson>) -> Option<DateTime<Utc>> {
    match value {
        Some(Bson::DateTime(dt)) => Some(dt.to_chrono()),
        Some(Bson::String(raw)) => raw.parse::<DateTime<Utc>>().ok(),
        _ => None,
    }
}

fn bson_id_to_string(value: Option<&Bson>) -> String {
    match value {
        Some(Bson::ObjectId(oid)) => oid.to_hex(),
        Some(Bson::String(s)) => s.clone(),
        _ => String::new(),
    }
}

fn parse_changelog_doc(doc: &Document, fallback_ms: i64) -> RadarChangelogEntry {
    let id = bson_id_to_string(doc.get("_id"));
    let timestamp_ms = bson_to_utc(doc.get("timestamp"))
        .map(|dt| dt.timestamp_millis())
        .unwrap_or(fallback_ms);
    let metadata = doc.get_document("metadata").ok();
    let context_type = metadata
        .and_then(|m| m.get_str("contextType").ok())
        .unwrap_or_default()
        .to_string();
    let context_id = metadata
        .and_then(|m| m.get_str("contextId").ok())
        .unwrap_or_default()
        .to_string();

    let mut changes = Vec::new();
    if let Some(arr) = metadata.and_then(|m| m.get_array("changes").ok()) {
        for item in arr {
            let Some(change_doc) = item.as_document() else {
                continue;
            };
            let change_type = change_doc
                .get_str("changeType")
                .unwrap_or_default()
                .to_string();
            let field = change_doc.get_str("field").unwrap_or_default().to_string();
            changes.push(RadarChangelogFieldChange { change_type, field });
        }
    }

    RadarChangelogEntry {
        id,
        timestamp_ms,
        context_type,
        context_id,
        changes,
    }
}

fn parse_achievement_set_doc(doc: &Document, fallback_ms: i64) -> Option<RadarAchievementSetInput> {
    let sandbox_id = doc.get_str("sandboxId").ok()?.trim().to_string();
    if sandbox_id.is_empty() {
        return None;
    }
    let achievement_set_id = doc
        .get_str("achievementSetId")
        .ok()
        .map(str::to_string)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| bson_id_to_string(doc.get("_id")));
    let is_base = doc.get_bool("isBase").unwrap_or(false);
    let achievement_count = doc
        .get_array("achievements")
        .map(|arr| arr.len())
        .unwrap_or(0);
    let timestamp_ms = [
        bson_to_utc(doc.get("updatedAt")),
        bson_to_utc(doc.get("createdAt")),
    ]
    .into_iter()
    .flatten()
    .max()
    .map(|dt| dt.timestamp_millis())
    .unwrap_or(fallback_ms);

    Some(RadarAchievementSetInput {
        achievement_set_id,
        sandbox_id,
        is_base,
        achievement_count,
        timestamp_ms,
    })
}

fn offer_lookup_filter(
    offer_ids: &BTreeSet<String>,
    item_ids: &BTreeSet<String>,
    namespaces: &BTreeSet<String>,
) -> Option<Document> {
    let mut clauses = Vec::new();
    if !offer_ids.is_empty() {
        let ids: Vec<String> = offer_ids.iter().cloned().collect();
        clauses.push(doc! { "id": { "$in": ids } });
    }
    if !item_ids.is_empty() {
        let ids: Vec<String> = item_ids.iter().cloned().collect();
        clauses.push(doc! { "items.id": { "$in": ids } });
    }
    if !namespaces.is_empty() {
        let ns: Vec<String> = namespaces.iter().cloned().collect();
        clauses.push(doc! { "namespace": { "$in": ns } });
    }
    if clauses.is_empty() {
        None
    } else if clauses.len() == 1 {
        clauses.into_iter().next()
    } else {
        Some(doc! { "$or": clauses })
    }
}

fn offer_projection() -> Document {
    doc! {
        "id": 1,
        "namespace": 1,
        "title": 1,
        "offerType": 1,
        "urlSlug": 1,
        "unsearchable": 1,
        "prePurchase": 1,
        "releaseDate": 1,
        "pcReleaseDate": 1,
        "viewableDate": 1,
        "items": 1,
        "customAttributes": 1,
    }
}

async fn get_activity_radar(State(state): State<AppState>, request: Request) -> Response {
    let method = request.method().clone();
    let uri = request.uri().clone();
    let req_id = request_id(&request);
    let result = get_activity_radar_inner(&state, &uri).await;
    finish(&method, &uri, &req_id, result)
}

async fn get_activity_radar_inner(
    state: &AppState,
    uri: &Uri,
) -> Result<(Value, Value), ProblemError> {
    let query = parse_validated_query(
        uri,
        &["lens", "hours", "limit", "country", "locale"],
        |params| {
            if let Some(raw_lens) = params.get("lens")
                && RadarLens::parse(raw_lens).is_none()
            {
                return vec![ProblemIssue {
                    pointer: Some("/lens".into()),
                    parameter: Some("lens".into()),
                    code: "INVALID_VALUE".into(),
                    message:
                        "Invalid option: expected one of \"all\"|\"unreleased\"|\"dormant\"|\"builds\""
                            .into(),
                }];
            }
            Vec::new()
        },
    )?;

    let lens = query
        .get("lens")
        .and_then(|raw| RadarLens::parse(raw))
        .unwrap_or(RadarLens::All);
    let hours = parse_integer(
        query.get("hours").map(String::as_str),
        "hours",
        Some(1),
        Some(168),
    )?
    .unwrap_or(72);
    let limit = parse_integer(
        query.get("limit").map(String::as_str),
        "limit",
        Some(1),
        Some(50),
    )?
    .unwrap_or(20) as usize;
    let region = regional_params(
        query.get("country").map(String::as_str),
        query.get("locale").map(String::as_str),
    )?;

    let cache_key = v1_cache_key(
        "radar.feed",
        &BTreeMap::from([
            ("country", json!(region.country)),
            ("hours", json!(hours)),
            ("lens", json!(lens.as_str())),
            ("limit", json!(limit)),
            ("locale", json!(region.locale)),
        ]),
    );
    if let Some(cached) = v1_cache_get(state.cache.as_ref(), &cache_key).await {
        return Ok((cached["data"].clone(), cached["meta"].clone()));
    }

    let now = (state.now)();
    let now_ms = now.timestamp_millis();
    let cutoff = now - chrono::Duration::hours(hours);
    let cutoff_bson = bson::DateTime::from_chrono(cutoff);

    let changelogs_fut = state.mongo.find_many(
        "changelogs_v2",
        doc! { "timestamp": { "$gte": cutoff_bson } },
        MongoFindOptions {
            projection: Some(doc! {
                "_id": 1,
                "timestamp": 1,
                "metadata.contextType": 1,
                "metadata.contextId": 1,
                "metadata.changes": 1,
            }),
            sort: Some(doc! { "timestamp": -1, "_id": -1 }),
            limit: Some(CHANGELOG_SCAN_LIMIT),
            ..Default::default()
        },
    );
    let builds_fut = state.mongo.find_many(
        "builds",
        doc! { "firstSeenAt": { "$gte": cutoff_bson } },
        MongoFindOptions {
            sort: Some(doc! { "firstSeenAt": -1, "_id": -1 }),
            limit: Some(BUILD_SCAN_LIMIT),
            ..Default::default()
        },
    );
    let achievements_fut = state.mongo.find_many(
        "achievementsets",
        doc! {
            "$or": [
                { "createdAt": { "$gte": cutoff_bson } },
                { "updatedAt": { "$gte": cutoff_bson } },
            ]
        },
        MongoFindOptions {
            projection: Some(doc! {
                "_id": 1,
                "achievementSetId": 1,
                "sandboxId": 1,
                "isBase": 1,
                "achievements": 1,
                "createdAt": 1,
                "updatedAt": 1,
            }),
            sort: Some(doc! { "updatedAt": -1, "_id": -1 }),
            limit: Some(ACHIEVEMENT_SET_SCAN_LIMIT),
            ..Default::default()
        },
    );

    let (changelog_docs, build_docs, achievement_docs) =
        tokio::try_join!(changelogs_fut, builds_fut, achievements_fut)
            .map_err(|_| internal_error())?;

    let changelog_entries: Vec<RadarChangelogEntry> = changelog_docs
        .iter()
        .map(|doc| parse_changelog_doc(doc, now_ms))
        .collect();
    let suppression = suppress_changelog_sweeps(&changelog_entries);

    let current_builds: Vec<BuildDocument> = build_docs
        .into_iter()
        .filter_map(|doc| bson::from_document::<BuildDocument>(doc).ok())
        .collect();

    let prev_ids: Vec<ObjectId> = current_builds
        .iter()
        .filter_map(|b| b.previous_observed_build_id)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let prev_build_map: HashMap<ObjectId, BuildDocument> = if prev_ids.is_empty() {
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
            .map_err(|_| internal_error())?;
        prev_rows
            .into_iter()
            .filter_map(|doc| bson::from_document::<BuildDocument>(doc).ok())
            .map(|b| (b.id, b))
            .collect()
    };

    let achievement_sets: Vec<RadarAchievementSetInput> = achievement_docs
        .iter()
        .filter_map(|doc| parse_achievement_set_doc(doc, now_ms))
        .collect();

    // Gather IDs from active changelogs, builds, and achievement sets for bounded offer hydration.
    let mut offer_ids: BTreeSet<String> = BTreeSet::new();
    let mut item_ids: BTreeSet<String> = BTreeSet::new();
    let mut app_names: BTreeSet<String> = BTreeSet::new();
    let mut namespaces: BTreeSet<String> = BTreeSet::new();

    for status in &suppression.statuses {
        if status.is_excluded() {
            continue;
        }
        let entry = &changelog_entries[status.index];
        let ctx_id = entry.context_id.trim();
        if ctx_id.is_empty() {
            continue;
        }
        match entry.context_type.trim().to_ascii_lowercase().as_str() {
            "offer" => {
                offer_ids.insert(ctx_id.to_string());
            }
            "item" => {
                item_ids.insert(ctx_id.to_string());
            }
            "asset" | "build" => {
                app_names.insert(ctx_id.to_string());
            }
            "sandbox" | "namespace" => {
                namespaces.insert(ctx_id.to_string());
            }
            _ => {}
        }
    }
    for build in &current_builds {
        if !build.app_name.is_empty() {
            app_names.insert(build.app_name.clone());
        }
    }
    for set in &achievement_sets {
        if !set.sandbox_id.is_empty() {
            namespaces.insert(set.sandbox_id.clone());
        }
    }

    let mut item_ids_by_app: HashMap<String, Vec<String>> = HashMap::new();
    if !app_names.is_empty() {
        let app_vec: Vec<String> = app_names.into_iter().collect();
        let assets = state
            .mongo
            .find_many(
                "assets",
                doc! { "artifactId": { "$in": app_vec } },
                MongoFindOptions {
                    projection: Some(doc! { "artifactId": 1, "itemId": 1 }),
                    ..Default::default()
                },
            )
            .await
            .map_err(|_| internal_error())?;
        for asset in assets {
            let Ok(artifact_id) = asset.get_str("artifactId") else {
                continue;
            };
            let Ok(item_id) = asset.get_str("itemId") else {
                continue;
            };
            if !artifact_id.is_empty() && !item_id.is_empty() {
                item_ids_by_app
                    .entry(artifact_id.to_string())
                    .or_default()
                    .push(item_id.to_string());
                item_ids.insert(item_id.to_string());
            }
        }
    }

    let mut linked_offers_by_item: HashMap<String, Vec<String>> = HashMap::new();
    if !item_ids.is_empty() {
        let item_vec: Vec<String> = item_ids.iter().cloned().collect();
        let items = state
            .mongo
            .find_many(
                "items",
                doc! { "id": { "$in": item_vec } },
                MongoFindOptions {
                    projection: Some(doc! { "id": 1, "linkedOffers": 1 }),
                    ..Default::default()
                },
            )
            .await
            .map_err(|_| internal_error())?;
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
    }

    let mut offer_docs_by_id: HashMap<String, Document> = HashMap::new();
    let mut staging_ids: HashSet<String> = HashSet::new();

    if let Some(filter) = offer_lookup_filter(&offer_ids, &item_ids, &namespaces) {
        let live_docs = state
            .mongo
            .find_many(
                "offers",
                filter,
                MongoFindOptions {
                    projection: Some(offer_projection()),
                    ..Default::default()
                },
            )
            .await
            .map_err(|_| internal_error())?;
        for doc in live_docs {
            if let Ok(id) = doc.get_str("id")
                && !id.is_empty()
            {
                offer_ids.insert(id.to_string());
                if let Ok(ns) = doc.get_str("namespace")
                    && !ns.is_empty()
                {
                    namespaces.insert(ns.to_string());
                }
                offer_docs_by_id.insert(id.to_string(), doc);
            }
        }
    }

    if let Some(staging_filter) = offer_lookup_filter(&offer_ids, &item_ids, &namespaces) {
        let staging_docs = state
            .mongo
            .find_many(
                "offers_staging",
                staging_filter,
                MongoFindOptions {
                    projection: Some(offer_projection()),
                    ..Default::default()
                },
            )
            .await
            .map_err(|_| internal_error())?;
        for doc in staging_docs {
            if let Ok(id) = doc.get_str("id")
                && !id.is_empty()
            {
                staging_ids.insert(id.to_string());
                offer_docs_by_id.entry(id.to_string()).or_insert(doc);
            }
        }
    }

    let ordered_docs: Vec<Document> = offer_docs_by_id.into_values().collect();
    let localized_rows = if ordered_docs.is_empty() {
        Vec::new()
    } else {
        localize_ordered_rows(state, &ordered_docs, &region.locale).await?
    };

    let mut offer_records = Vec::with_capacity(ordered_docs.len());
    let mut offer_records_by_id: HashMap<String, usize> =
        HashMap::with_capacity(ordered_docs.len());
    let mut offers_by_item: HashMap<String, Vec<usize>> = HashMap::new();

    for (idx, doc) in ordered_docs.iter().enumerate() {
        let id = doc.get_str("id").unwrap_or_default().to_string();
        let namespace = doc.get_str("namespace").unwrap_or_default().to_string();
        let raw_title = doc.get_str("title").unwrap_or_default().to_string();
        let localized_title = localized_rows
            .get(idx)
            .and_then(|v| v.get("title"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or(raw_title);
        let offer_type = doc
            .get_str("offerType")
            .ok()
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let url_slug = doc
            .get_str("urlSlug")
            .ok()
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let unsearchable = doc.get_bool("unsearchable").unwrap_or(false);
        let pre_purchase = doc.get_bool("prePurchase").unwrap_or(false);
        let release_date_ms = bson_to_utc(doc.get("releaseDate")).map(|dt| dt.timestamp_millis());
        let pc_release_date_ms =
            bson_to_utc(doc.get("pcReleaseDate")).map(|dt| dt.timestamp_millis());
        let viewable_date_ms = bson_to_utc(doc.get("viewableDate")).map(|dt| dt.timestamp_millis());
        let is_staging = staging_ids.contains(&id);

        if let Ok(items_arr) = doc.get_array("items") {
            for item_val in items_arr {
                if let Some(item_id) = item_val.as_document().and_then(|d| d.get_str("id").ok())
                    && !item_id.is_empty()
                {
                    offers_by_item
                        .entry(item_id.to_string())
                        .or_default()
                        .push(idx);
                }
            }
        }

        offer_records_by_id.insert(id.clone(), idx);
        offer_records.push(RadarOfferRecord {
            id,
            namespace,
            title: localized_title,
            offer_type,
            url_slug,
            unsearchable,
            pre_purchase,
            release_date_ms,
            pc_release_date_ms,
            viewable_date_ms,
            is_staging,
        });
    }

    let pick_best_offer = |indices: Vec<usize>| -> Option<String> {
        indices
            .into_iter()
            .filter_map(|idx| offer_records.get(idx))
            .min_by(|a, b| offer_priority_key(a).cmp(&offer_priority_key(b)))
            .map(|o| o.id.clone())
    };

    let mut item_to_offer: HashMap<String, String> = HashMap::new();
    for item_id in &item_ids {
        let mut candidate_indices: Vec<usize> = Vec::new();
        if let Some(linked_ids) = linked_offers_by_item.get(item_id) {
            for oid in linked_ids {
                if let Some(&idx) = offer_records_by_id.get(oid) {
                    candidate_indices.push(idx);
                }
            }
        }
        if let Some(item_indices) = offers_by_item.get(item_id) {
            candidate_indices.extend(item_indices.iter().copied());
        }
        if let Some(best_id) = pick_best_offer(candidate_indices) {
            item_to_offer.insert(item_id.clone(), best_id);
        }
    }

    let mut app_to_offer: HashMap<String, String> = HashMap::new();
    for (app_name, app_item_ids) in item_ids_by_app {
        let mut candidate_indices: Vec<usize> = Vec::new();
        for item_id in &app_item_ids {
            if let Some(linked_ids) = linked_offers_by_item.get(item_id) {
                for oid in linked_ids {
                    if let Some(&idx) = offer_records_by_id.get(oid) {
                        candidate_indices.push(idx);
                    }
                }
            }
            if let Some(item_indices) = offers_by_item.get(item_id) {
                candidate_indices.extend(item_indices.iter().copied());
            }
        }
        if let Some(best_id) = pick_best_offer(candidate_indices) {
            app_to_offer.insert(app_name, best_id);
        }
    }

    let build_inputs: Vec<RadarBuildInput> = current_builds
        .into_iter()
        .map(|build| {
            let previous_build = build
                .previous_observed_build_id
                .and_then(|id| prev_build_map.get(&id).cloned());
            let linked_offer_id = app_to_offer.get(&build.app_name).cloned();
            RadarBuildInput {
                build,
                previous_build,
                linked_offer_id,
            }
        })
        .collect();

    let output = evaluate_radar(RadarInput {
        now_ms,
        lens,
        limit,
        changelogs: changelog_entries,
        builds: build_inputs,
        achievement_sets,
        offers: offer_records,
        item_to_offer,
        app_to_offer,
    });

    let data = serde_json::to_value(&output.items).map_err(|_| internal_error())?;
    let meta = json!({
        "count": output.items.len(),
        "lens": lens.as_str(),
        "windowHours": hours,
        "scannedChangelogs": output.scanned_changelogs,
        "suppressedSweepEvents": output.suppressed_sweep_events,
        "scannedBuilds": output.scanned_builds,
        "scannedAchievementSets": output.scanned_achievement_sets,
    });

    v1_cache_set(
        state.cache.as_ref(),
        &cache_key,
        &json!({ "data": data, "meta": meta }),
        RADAR_CACHE_TTL,
    )
    .await;

    Ok((data, meta))
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, VecDeque};
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use bson::{Document, doc, oid::ObjectId};
    use chrono::TimeZone;
    use egdata_core::{
        error::CoreError,
        ports::{MongoFindOptions, MongoStorePort, ResponseCachePort},
    };
    use http_body_util::BodyExt;
    use serde_json::{Value, json};
    use tower::ServiceExt;

    use crate::state::ApiConfig;
    use crate::test_support::test_app_state;

    #[derive(Default)]
    struct MockCache {
        store: Mutex<HashMap<String, String>>,
    }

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
        changelogs: Vec<Document>,
        builds: Arc<Mutex<VecDeque<Vec<Document>>>>,
        achievementsets: Vec<Document>,
        assets: Vec<Document>,
        items: Vec<Document>,
        offers: Vec<Document>,
        offers_staging: Vec<Document>,
        egs_localizations: Vec<Document>,
        fail_collection: Option<String>,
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
            _filter: Document,
            _options: MongoFindOptions,
        ) -> Result<Vec<Document>, CoreError> {
            if self.fail_collection.as_deref() == Some(collection) {
                return Err(CoreError::Internal("db failure".into()));
            }
            match collection {
                "changelogs_v2" => Ok(self.changelogs.clone()),
                "builds" => Ok(self.builds.lock().unwrap().pop_front().unwrap_or_default()),
                "achievementsets" => Ok(self.achievementsets.clone()),
                "assets" => Ok(self.assets.clone()),
                "items" => Ok(self.items.clone()),
                "offers" => Ok(self.offers.clone()),
                "offers_staging" => Ok(self.offers_staging.clone()),
                "egs_localizations" => Ok(self.egs_localizations.clone()),
                _ => Ok(Vec::new()),
            }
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
            .header("x-request-id", "req_radar_test")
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
    async fn radar_fuses_sources_hydrates_staging_localizes_and_caches() {
        let now = chrono::Utc
            .with_ymd_and_hms(2026, 11, 29, 12, 0, 0)
            .unwrap();
        let now_ms = now.timestamp_millis();
        let day_ms = 86_400_000_i64;
        let curr_build_id = ObjectId::new();
        let prev_build_id = ObjectId::new();

        let mut changelogs = vec![
            doc! {
                "_id": ObjectId::new(),
                "timestamp": bson::DateTime::from_millis(now_ms - 1_800_000),
                "metadata": {
                    "contextType": "offer",
                    "contextId": "shadow-offer",
                    "changes": [
                        { "changeType": "insert", "field": "id" },
                        { "changeType": "update", "field": "releaseDate" },
                        { "changeType": "update", "field": "title" },
                        { "changeType": "update", "field": "description" },
                        { "changeType": "update", "field": "keyImages" },
                    ],
                },
            },
            doc! {
                "_id": "cl-item-str",
                "timestamp": "2026-11-29T11:00:00.000Z",
                "metadata": {
                    "contextType": "item",
                    "contextId": "item-shadow",
                    "changes": [{ "changeType": "update", "field": "viewableDate" }],
                },
            },
            doc! {
                "_id": ObjectId::new(),
                "timestamp": bson::DateTime::from_millis(now_ms - 2_000_000),
                "metadata": {
                    "contextType": "sandbox",
                    "contextId": "ns-shadow",
                    "changes": [{ "changeType": "update", "field": "pcReleaseDate" }],
                },
            },
            doc! {
                "_id": ObjectId::new(),
                "timestamp": bson::DateTime::from_millis(now_ms - 2_100_000),
                "metadata": {
                    "contextType": "asset",
                    "contextId": "ArtShadow",
                    "changes": [{ "changeType": "update", "field": "effectiveDate" }],
                },
            },
        ];
        // Automated 5-offer sweep that must be suppressed
        for i in 0..5 {
            changelogs.push(doc! {
                "_id": ObjectId::new(),
                "timestamp": bson::DateTime::from_millis(now_ms - 3_600_000 + i * 1_000),
                "metadata": {
                    "contextType": "offer",
                    "contextId": format!("sweep-offer-{i}"),
                    "changes": [
                        { "changeType": "insert", "field": "tags" },
                        { "changeType": "update", "field": "lastModifiedDate" },
                    ],
                },
            });
        }

        let mongo = MockMongo {
            changelogs,
            builds: Arc::new(Mutex::new(VecDeque::from(vec![
                vec![doc! {
                    "_id": curr_build_id,
                    "appName": "ArtShadow",
                    "buildVersion": "1.0.0",
                    "labelName": "-Windows",
                    "platform": "Windows",
                    "hash": "h-curr",
                    "previousObservedBuildId": prev_build_id,
                    "firstSeenAt": bson::DateTime::from_millis(now_ms - 3_000_000),
                    "technologies": [
                        { "section": "Upscaling", "technology": "NVIDIA DLSS" },
                    ],
                }],
                vec![doc! {
                    "_id": prev_build_id,
                    "appName": "ArtShadow",
                    "buildVersion": "0.5.0",
                    "labelName": "-Windows",
                    "platform": "Windows",
                    "hash": "h-prev",
                    "lastSeenAt": bson::DateTime::from_millis(now_ms - 120 * day_ms),
                    "technologies": [],
                }],
            ]))),
            achievementsets: vec![doc! {
                "_id": ObjectId::new(),
                "achievementSetId": "ach-1",
                "sandboxId": "ns-shadow",
                "isBase": true,
                "achievements": [{ "name": "A1", "xp": 10 }],
                "updatedAt": bson::DateTime::from_millis(now_ms - 900_000),
            }],
            assets: vec![doc! { "artifactId": "ArtShadow", "itemId": "item-shadow" }],
            items: vec![doc! { "id": "item-shadow", "linkedOffers": ["shadow-offer"] }],
            offers: vec![doc! {
                "id": "shadow-offer",
                "namespace": "ns-shadow",
                "title": "Shadow Game",
                "offerType": "BASE_GAME",
                "urlSlug": "shadow-game",
                "unsearchable": true,
                "releaseDate": bson::DateTime::from_millis(now_ms + 5 * day_ms),
                "items": [{ "id": "item-shadow" }],
            }],
            offers_staging: vec![doc! {
                "id": "shadow-offer",
                "namespace": "ns-shadow",
                "title": "Shadow Game",
            }],
            egs_localizations: vec![doc! {
                "entityType": "offer",
                "entityId": "ns-shadow:shadow-offer",
                "locale": "es-ES",
                "source": "egs",
                "data": {
                    "title": "Juego Oculto",
                },
            }],
            ..Default::default()
        };

        let cache = Arc::new(MockCache::default());
        let app = make_app(mongo, cache.clone());

        let resp = app
            .clone()
            .oneshot(req(
                "/v1/radar?lens=unreleased&hours=72&limit=10&country=ES&locale=es-ES",
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = read_json(resp).await;
        assert_eq!(body["meta"]["count"], 1);
        assert_eq!(body["meta"]["lens"], "unreleased");
        assert_eq!(body["meta"]["windowHours"], 72);
        assert_eq!(body["meta"]["scannedChangelogs"], 9);
        assert_eq!(body["meta"]["suppressedSweepEvents"], 5);
        assert_eq!(body["meta"]["scannedBuilds"], 1);
        assert_eq!(body["meta"]["scannedAchievementSets"], 1);
        assert_eq!(body["data"][0]["entityId"], "shadow-offer");
        assert_eq!(body["data"][0]["title"], "Juego Oculto");
        assert_eq!(body["data"][0]["offer"]["isStaging"], true);
        assert_eq!(body["data"][0]["score"], 215);

        // Cache hit
        let hit = app
            .clone()
            .oneshot(req(
                "/v1/radar?lens=unreleased&hours=72&limit=10&country=ES&locale=es-ES",
            ))
            .await
            .unwrap();
        assert_eq!(hit.status(), StatusCode::OK);
        assert_eq!(read_json(hit).await["data"][0]["score"], 215);

        // Empty DB returns empty data array gracefully
        let empty_app = make_app(MockMongo::default(), Arc::new(MockCache::default()));
        let empty_resp = empty_app.oneshot(req("/v1/radar")).await.unwrap();
        assert_eq!(empty_resp.status(), StatusCode::OK);
        let empty_body = read_json(empty_resp).await;
        assert_eq!(empty_body["data"], json!([]));
        assert_eq!(empty_body["meta"]["count"], 0);
        assert_eq!(empty_body["meta"]["lens"], "all");
        assert_eq!(empty_body["meta"]["windowHours"], 72);

        // Staging-only offer (not in `offers` collection) + malformed changelog/achievement rows
        let staging_only_app = make_app(
            MockMongo {
                changelogs: vec![
                    doc! {
                        "_id": ObjectId::new(),
                        "timestamp": bson::DateTime::from_millis(now_ms - 1_000),
                        "metadata": {
                            "contextType": "offer",
                            "contextId": "staging-only-1",
                            "changes": ["not-a-doc", { "changeType": "insert", "field": "id" }],
                        },
                    },
                    doc! {
                        "_id": ObjectId::new(),
                        "metadata": { "contextType": "offer", "contextId": "" },
                    },
                ],
                achievementsets: vec![doc! { "_id": ObjectId::new(), "sandboxId": "" }],
                offers_staging: vec![doc! {
                    "id": "staging-only-1",
                    "namespace": "ns-staging-only",
                    "title": "Staging Only",
                    "offerType": "BASE_GAME",
                }],
                ..Default::default()
            },
            Arc::new(MockCache::default()),
        );
        let staging_resp = staging_only_app
            .oneshot(req("/v1/radar?lens=unreleased"))
            .await
            .unwrap();
        assert_eq!(staging_resp.status(), StatusCode::OK);
        let staging_body = read_json(staging_resp).await;
        assert_eq!(staging_body["meta"]["count"], 1);
        assert_eq!(staging_body["data"][0]["entityId"], "staging-only-1");
        assert!(
            staging_body["data"][0]["offer"]["isStaging"]
                .as_bool()
                .unwrap()
        );
    }

    #[tokio::test]
    async fn radar_validates_query_parameters_and_propagates_db_errors() {
        let app = make_app(MockMongo::default(), Arc::new(MockCache::default()));

        for (bad_uri, expected_code) in [
            ("/v1/radar?unknown=1", "INVALID_QUERY"),
            ("/v1/radar?lens=invalid", "INVALID_QUERY"),
            ("/v1/radar?hours=0", "INVALID_QUERY"),
            ("/v1/radar?hours=169", "INVALID_QUERY"),
            ("/v1/radar?limit=0", "INVALID_QUERY"),
            ("/v1/radar?limit=51", "INVALID_QUERY"),
            ("/v1/radar?country=XX", "INVALID_COUNTRY"),
            ("/v1/radar?locale=invalid_locale!", "INVALID_LOCALE"),
        ] {
            let resp = app.clone().oneshot(req(bad_uri)).await.unwrap();
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{bad_uri}");
            assert_eq!(read_json(resp).await["code"], expected_code, "{bad_uri}");
        }

        for fail_col in [
            "changelogs_v2",
            "builds",
            "achievementsets",
            "assets",
            "items",
            "offers",
            "offers_staging",
        ] {
            let now = chrono::Utc
                .with_ymd_and_hms(2026, 11, 29, 12, 0, 0)
                .unwrap();
            let prev_id = ObjectId::new();
            let mongo = MockMongo {
                changelogs: vec![doc! {
                    "_id": ObjectId::new(),
                    "timestamp": bson::DateTime::from_millis(now.timestamp_millis() - 1_000),
                    "metadata": {
                        "contextType": "offer",
                        "contextId": "o1",
                        "changes": [{ "changeType": "insert", "field": "id" }],
                    },
                }],
                builds: Arc::new(Mutex::new(VecDeque::from(vec![vec![doc! {
                    "_id": ObjectId::new(),
                    "appName": "App1",
                    "buildVersion": "1.0",
                    "labelName": "Live-Windows",
                    "hash": "h1",
                    "previousObservedBuildId": prev_id,
                    "firstSeenAt": bson::DateTime::from_millis(now.timestamp_millis() - 1_000),
                }]]))),
                achievementsets: vec![doc! {
                    "_id": ObjectId::new(),
                    "sandboxId": "ns1",
                    "updatedAt": bson::DateTime::from_millis(now.timestamp_millis() - 1_000),
                }],
                assets: vec![doc! { "artifactId": "App1", "itemId": "Item1" }],
                items: vec![doc! { "id": "Item1", "linkedOffers": ["o1"] }],
                fail_collection: Some(fail_col.into()),
                ..Default::default()
            };
            let err_app = make_app(mongo, Arc::new(MockCache::default()));
            let resp = err_app.oneshot(req("/v1/radar")).await.unwrap();
            assert_eq!(
                resp.status(),
                StatusCode::INTERNAL_SERVER_ERROR,
                "collection {fail_col}"
            );
        }
    }

    fn ext_json_to_bson(value: &Value) -> bson::Bson {
        match value {
            Value::Object(map) => {
                if map.len() == 1
                    && let Some(oid_str) = map.get("$oid").and_then(Value::as_str)
                {
                    return bson::Bson::ObjectId(ObjectId::parse_str(oid_str).unwrap());
                }
                if map.len() == 1
                    && let Some(date_str) = map.get("$date").and_then(Value::as_str)
                {
                    let dt = chrono::DateTime::parse_from_rfc3339(date_str)
                        .unwrap()
                        .with_timezone(&chrono::Utc);
                    return bson::Bson::DateTime(bson::DateTime::from_chrono(dt));
                }
                let mut doc = Document::new();
                for (k, v) in map {
                    doc.insert(k, ext_json_to_bson(v));
                }
                bson::Bson::Document(doc)
            }
            Value::Array(arr) => bson::Bson::Array(arr.iter().map(ext_json_to_bson).collect()),
            other => bson::Bson::try_from(other.clone()).unwrap(),
        }
    }

    fn ext_json_docs(value: &Value) -> Vec<Document> {
        value
            .as_array()
            .into_iter()
            .flatten()
            .map(|v| ext_json_to_bson(v).as_document().unwrap().clone())
            .collect()
    }

    #[derive(Clone, Default)]
    struct OracleReplayMongo {
        build_one: Option<Document>,
        offer_one: Option<Document>,
        builds: Arc<Mutex<VecDeque<Vec<Document>>>>,
        files: Vec<Document>,
        changelogs: Vec<Document>,
        achievementsets: Vec<Document>,
        assets: Vec<Document>,
        items: Vec<Document>,
        offers: Vec<Document>,
        offers_staging: Vec<Document>,
        offersubitems: Vec<Document>,
        egs_localizations: Vec<Document>,
    }

    #[async_trait]
    impl MongoStorePort for OracleReplayMongo {
        async fn find_one(
            &self,
            collection: &str,
            _filter: Document,
            _projection: Option<Document>,
        ) -> Result<Option<Document>, CoreError> {
            match collection {
                "builds" => Ok(self.build_one.clone()),
                "offers" => Ok(self.offer_one.clone()),
                _ => Ok(None),
            }
        }

        async fn find_many(
            &self,
            collection: &str,
            _filter: Document,
            _options: MongoFindOptions,
        ) -> Result<Vec<Document>, CoreError> {
            match collection {
                "builds" => Ok(self.builds.lock().unwrap().pop_front().unwrap_or_default()),
                "changelogs_v2" => Ok(self.changelogs.clone()),
                "achievementsets" => Ok(self.achievementsets.clone()),
                "assets" => Ok(self.assets.clone()),
                "items" => Ok(self.items.clone()),
                "offers" => Ok(self.offers.clone()),
                "offers_staging" => Ok(self.offers_staging.clone()),
                "offersubitems" => Ok(self.offersubitems.clone()),
                "egs_localizations" => Ok(self.egs_localizations.clone()),
                _ => Ok(Vec::new()),
            }
        }

        async fn find_stream(
            &self,
            _collection: &str,
            _filter: Document,
            _options: MongoFindOptions,
        ) -> Result<egdata_core::ports::MongoDocumentStream, CoreError> {
            Ok(Box::pin(futures::stream::iter(
                self.files.clone().into_iter().map(Ok),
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

    #[tokio::test]
    async fn radar_and_tech_intelligence_http_match_oracle_fixture() {
        let cases: Vec<Value> = serde_json::from_str(include_str!(
            "../../egdata-api/tests/fixtures/radar-and-tech-v1-http-node.json"
        ))
        .unwrap();

        for case in cases {
            let input = &case["input"];
            let mut build_queues = VecDeque::new();
            let builds = ext_json_docs(&input["builds"]);
            if !builds.is_empty() {
                build_queues.push_back(builds);
            }
            let prev_builds = ext_json_docs(&input["prevBuilds"]);
            if !prev_builds.is_empty() {
                build_queues.push_back(prev_builds);
            }

            let mongo = OracleReplayMongo {
                build_one: input
                    .get("buildOne")
                    .filter(|v| v.is_object())
                    .map(|v| ext_json_to_bson(v).as_document().unwrap().clone()),
                offer_one: input
                    .get("offerOne")
                    .filter(|v| v.is_object())
                    .map(|v| ext_json_to_bson(v).as_document().unwrap().clone()),
                builds: Arc::new(Mutex::new(build_queues)),
                files: ext_json_docs(&input["files"]),
                changelogs: ext_json_docs(&input["changelogs"]),
                achievementsets: ext_json_docs(&input["achievementsets"]),
                assets: ext_json_docs(&input["assets"]),
                items: ext_json_docs(&input["items"]),
                offers: ext_json_docs(&input["offers"]),
                offers_staging: ext_json_docs(&input["offersStaging"]),
                offersubitems: ext_json_docs(&input["offersubitems"]),
                egs_localizations: ext_json_docs(&input["localizations"]),
            };

            let mut state = test_app_state(ApiConfig::default());
            state.now = || {
                chrono::Utc
                    .with_ymd_and_hms(2026, 11, 29, 12, 0, 0)
                    .unwrap()
            };
            state.mongo = Arc::new(mongo);
            state.cache = Arc::new(MockCache::default());
            let app = crate::router(&state).with_state(state);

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

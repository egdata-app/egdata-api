//! Offer dependency graph (`GET /v1/offers/{id}/dependencies`).
//!
//! Reads catalog dependency records (`offer_dependencies`) extracted from
//! Epic's internal catalog (`mainGameItemList`, `nsDependsOnDlcItems`,
//! `nsMajorItems`, and offer purchase/upgrade flags) and resolves item
//! references into offer summaries for both forward (`prerequisites`,
//! `dependsOnDlcs`, `supersededBy`) and reverse (`dependents`, `supersedes`)
//! lookups.

use std::collections::{BTreeMap, BTreeSet};

use axum::{
    extract::{Path, Request, State},
    response::Response,
};
use bson::{Bson, Document, doc};
use egdata_core::{
    ports::MongoFindOptions,
    v1::{ProblemError, require_id_param},
};
use serde_json::{Value, json};

use super::{
    RouteGroup,
    helpers::{parse_strict_query_uri, read_response},
    offer_prices, offers,
};
use crate::state::AppState;

const TTL: u64 = 3600;

pub fn route_group(prefix: &str) -> RouteGroup {
    RouteGroup::new(prefix).get("/offers/{id}/dependencies", get_offer_dependencies)
}

async fn get_offer_dependencies(
    State(state): State<AppState>,
    Path(raw_id): Path<String>,
    request: Request,
) -> Response {
    let result = match require_id_param(Some(&raw_id), "id") {
        Ok(id) => load_offer_dependencies(&state, request.uri(), &id).await,
        Err(error) => Err(error),
    };
    read_response(&request, result)
}

async fn find_many_docs(
    state: &AppState,
    collection: &str,
    filter: Document,
    projection: Document,
) -> Result<Vec<Value>, ProblemError> {
    offers::find(
        state,
        collection,
        filter,
        MongoFindOptions {
            projection: Some(projection),
            ..Default::default()
        },
    )
    .await
}

async fn load_offer_dependencies(
    state: &AppState,
    uri: &axum::http::Uri,
    id: &str,
) -> Result<(Value, Value), ProblemError> {
    parse_strict_query_uri(uri, &[])?;

    let cache_parts = BTreeMap::from([("id", json!(id))]);
    let data = offers::cached(
        state,
        "offer-details.dependencies",
        cache_parts,
        TTL,
        || async {
            let offer = offer_prices::require(
                state,
                id,
                Some(doc! { "id": 1, "namespace": 1, "items": 1 }),
            )
            .await?;

            let namespace = offer
                .get("namespace")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();

            let (direct_doc, linked_items) = tokio::try_join!(
                offer_prices::one(state, "offer_dependencies", doc! { "offerId": id }, None),
                find_many_docs(
                    state,
                    "items",
                    doc! { "linkedOffers": id },
                    doc! { "id": 1 },
                ),
            )?;

            let own_item_ids = collect_own_item_ids(&offer, &linked_items);

            let (dependent_docs, supersedes_docs) = if own_item_ids.is_empty() {
                (Vec::new(), Vec::new())
            } else {
                let ids_bson: Vec<Bson> = own_item_ids
                    .iter()
                    .map(|s| Bson::String(s.clone()))
                    .collect();
                tokio::try_join!(
                    find_many_docs(
                        state,
                        "offer_dependencies",
                        doc! {
                            "$or": [
                                { "prerequisiteItems.id": { "$in": ids_bson.clone() } },
                                { "dependsOnDlcItems.id": { "$in": ids_bson.clone() } },
                            ]
                        },
                        doc! { "offerId": 1 },
                    ),
                    find_many_docs(
                        state,
                        "offer_dependencies",
                        doc! { "supersededByItems.id": { "$in": ids_bson } },
                        doc! { "offerId": 1 },
                    ),
                )?
            };

            let direct_ref = direct_doc.is_object().then_some(&direct_doc);
            let prereq_items = extract_item_refs(direct_ref, "prerequisiteItems");
            let dlc_dep_items = extract_item_refs(direct_ref, "dependsOnDlcItems");
            let superseded_by_items = extract_item_refs(direct_ref, "supersededByItems");

            let mut ref_item_ids = BTreeSet::new();
            for item in prereq_items
                .iter()
                .chain(dlc_dep_items.iter())
                .chain(superseded_by_items.iter())
            {
                if let Some(item_id) = item.get("id").and_then(Value::as_str) {
                    ref_item_ids.insert(item_id.to_owned());
                }
            }

            let dependent_offer_ids = extract_offer_ids(&dependent_docs, id);
            let supersedes_offer_ids = extract_offer_ids(&supersedes_docs, id);

            let mut item_to_offer_ids: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
            let mut offer_ids_to_fetch: BTreeSet<String> = dependent_offer_ids
                .iter()
                .chain(supersedes_offer_ids.iter())
                .cloned()
                .collect();

            if !ref_item_ids.is_empty() {
                let ref_ids_bson: Vec<Bson> = ref_item_ids
                    .iter()
                    .map(|s| Bson::String(s.clone()))
                    .collect();
                let ref_items = find_many_docs(
                    state,
                    "items",
                    doc! { "id": { "$in": ref_ids_bson } },
                    doc! { "id": 1, "linkedOffers": 1 },
                )
                .await?;
                for item in &ref_items {
                    let Some(item_id) = item.get("id").and_then(Value::as_str) else {
                        continue;
                    };
                    if let Some(linked) = item.get("linkedOffers").and_then(Value::as_array) {
                        for offer_id in linked.iter().filter_map(Value::as_str) {
                            if offer_id != id {
                                item_to_offer_ids
                                    .entry(item_id.to_owned())
                                    .or_default()
                                    .insert(offer_id.to_owned());
                                offer_ids_to_fetch.insert(offer_id.to_owned());
                            }
                        }
                    }
                }
            }

            let resolved_offers = if offer_ids_to_fetch.is_empty() && ref_item_ids.is_empty() {
                Vec::new()
            } else {
                let mut clauses = Vec::new();
                if !offer_ids_to_fetch.is_empty() {
                    let ids: Vec<Bson> = offer_ids_to_fetch
                        .iter()
                        .map(|s| Bson::String(s.clone()))
                        .collect();
                    clauses.push(doc! { "id": { "$in": ids } });
                }
                if !ref_item_ids.is_empty() {
                    let ids: Vec<Bson> = ref_item_ids
                        .iter()
                        .map(|s| Bson::String(s.clone()))
                        .collect();
                    clauses.push(doc! { "items.id": { "$in": ids } });
                }
                find_many_docs(
                    state,
                    "offers",
                    doc! { "$or": clauses },
                    doc! {
                        "id": 1,
                        "namespace": 1,
                        "title": 1,
                        "offerType": 1,
                        "urlSlug": 1,
                        "keyImages": 1,
                        "items": 1,
                    },
                )
                .await?
            };

            let mut offers_by_id: BTreeMap<String, Value> = BTreeMap::new();
            for offer_doc in &resolved_offers {
                let Some(oid) = offer_doc.get("id").and_then(Value::as_str) else {
                    continue;
                };
                if oid == id {
                    continue;
                }
                offers_by_id.insert(oid.to_owned(), summarize_offer(offer_doc));
                if let Some(items) = offer_doc.get("items").and_then(Value::as_array) {
                    for item in items {
                        if let Some(item_id) = item.get("id").and_then(Value::as_str)
                            && ref_item_ids.contains(item_id)
                        {
                            item_to_offer_ids
                                .entry(item_id.to_owned())
                                .or_default()
                                .insert(oid.to_owned());
                        }
                    }
                }
            }

            let prerequisites =
                resolve_item_refs_to_offers(&prereq_items, &item_to_offer_ids, &offers_by_id);
            let depends_on_dlcs =
                resolve_item_refs_to_offers(&dlc_dep_items, &item_to_offer_ids, &offers_by_id);
            let superseded_by = resolve_item_refs_to_offers(
                &superseded_by_items,
                &item_to_offer_ids,
                &offers_by_id,
            );
            let dependents = resolve_offer_ids(&dependent_offer_ids, &offers_by_id);
            let supersedes = resolve_offer_ids(&supersedes_offer_ids, &offers_by_id);

            let (partial_prereq, allow_partial, upgrade_mode, updated_at) = match direct_ref {
                Some(doc) => (
                    doc.get("partialItemPrerequisiteCheck")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    doc.get("allowPurchaseForPartialOwned")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    doc.get("upgradeMode")
                        .and_then(Value::as_str)
                        .map(|s| Value::String(s.to_owned()))
                        .unwrap_or(Value::Null),
                    doc.get("updatedAt").cloned().unwrap_or(Value::Null),
                ),
                None => (false, false, Value::Null, Value::Null),
            };

            Ok(json!({
                "offerId": id,
                "namespace": namespace,
                "partialItemPrerequisiteCheck": partial_prereq,
                "allowPurchaseForPartialOwned": allow_partial,
                "upgradeMode": upgrade_mode,
                "prerequisiteItems": prereq_items,
                "dependsOnDlcItems": dlc_dep_items,
                "supersededByItems": superseded_by_items,
                "prerequisites": prerequisites,
                "dependsOnDlcs": depends_on_dlcs,
                "supersededBy": superseded_by,
                "dependents": dependents,
                "supersedes": supersedes,
                "updatedAt": updated_at,
            }))
        },
    )
    .await?;

    Ok((data, json!({})))
}

fn collect_own_item_ids(offer: &Value, linked_items: &[Value]) -> Vec<String> {
    let mut ids = BTreeSet::new();
    if let Some(items) = offer.get("items").and_then(Value::as_array) {
        for item in items {
            if let Some(id) = item.get("id").and_then(Value::as_str)
                && !id.is_empty()
            {
                ids.insert(id.to_owned());
            }
        }
    }
    for item in linked_items {
        if let Some(id) = item.get("id").and_then(Value::as_str)
            && !id.is_empty()
        {
            ids.insert(id.to_owned());
        }
    }
    ids.into_iter().collect()
}

fn extract_item_refs(doc: Option<&Value>, key: &str) -> Vec<Value> {
    doc.and_then(|d| d.get(key))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|entry| {
                    let id = entry.get("id").and_then(Value::as_str)?;
                    let namespace = entry.get("namespace").and_then(Value::as_str)?;
                    let mut out = json!({ "id": id, "namespace": namespace });
                    if let Some(unsearchable) = entry.get("unsearchable").and_then(Value::as_bool)
                        && let Some(obj) = out.as_object_mut()
                    {
                        obj.insert("unsearchable".to_owned(), Value::Bool(unsearchable));
                    }
                    Some(out)
                })
                .collect()
        })
        .unwrap_or_default()
}

fn extract_offer_ids(docs: &[Value], exclude_id: &str) -> BTreeSet<String> {
    docs.iter()
        .filter_map(|d| d.get("offerId").and_then(Value::as_str))
        .filter(|oid| !oid.is_empty() && *oid != exclude_id)
        .map(str::to_owned)
        .collect()
}

fn summarize_offer(offer: &Value) -> Value {
    json!({
        "id": offer.get("id").cloned().unwrap_or(Value::Null),
        "namespace": offer.get("namespace").cloned().unwrap_or(Value::Null),
        "title": offer.get("title").cloned().unwrap_or(Value::Null),
        "offerType": offer.get("offerType").cloned().unwrap_or(Value::Null),
        "urlSlug": offer.get("urlSlug").cloned().unwrap_or(Value::Null),
        "keyImages": offer.get("keyImages").cloned().unwrap_or_else(|| json!([])),
    })
}

fn resolve_item_refs_to_offers(
    refs: &[Value],
    item_to_offer_ids: &BTreeMap<String, BTreeSet<String>>,
    offers_by_id: &BTreeMap<String, Value>,
) -> Vec<Value> {
    let mut offer_ids = BTreeSet::new();
    for entry in refs {
        if let Some(item_id) = entry.get("id").and_then(Value::as_str)
            && let Some(ids) = item_to_offer_ids.get(item_id)
        {
            for oid in ids {
                offer_ids.insert(oid.clone());
            }
        }
    }
    resolve_offer_ids(&offer_ids, offers_by_id)
}

fn resolve_offer_ids(
    offer_ids: &BTreeSet<String>,
    offers_by_id: &BTreeMap<String, Value>,
) -> Vec<Value> {
    offer_ids
        .iter()
        .filter_map(|oid| offers_by_id.get(oid).cloned())
        .collect()
}

#[cfg(test)]
mod tests {
    use std::{
        collections::HashMap,
        sync::{Arc, Mutex},
    };

    use async_trait::async_trait;
    use axum::{body::Body, http::Request as HttpRequest};
    use bson::{Document, doc};
    use egdata_core::{
        error::CoreError,
        ports::{MongoFindOptions, MongoStorePort, ResponseCachePort},
    };
    use serde_json::{Value, json};
    use tower::ServiceExt;

    use super::*;
    use crate::{state::ApiConfig, test_support::test_app_state};

    #[derive(Default)]
    struct StubMongo {
        offers: Vec<Document>,
        items: Vec<Document>,
        deps: Vec<Document>,
        fail_collection: Option<&'static str>,
        calls: Mutex<usize>,
    }

    #[derive(Default)]
    struct StubCache {
        entries: Mutex<HashMap<String, String>>,
    }

    #[async_trait]
    impl ResponseCachePort for StubCache {
        async fn get(&self, key: &str) -> Result<Option<String>, CoreError> {
            Ok(self.entries.lock().unwrap().get(key).cloned())
        }
        async fn set(&self, key: &str, value: &str, _ttl_secs: u64) -> Result<(), CoreError> {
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

    fn bson_in_strings(filter: &Document, key: &str) -> Option<Vec<String>> {
        filter
            .get_document(key)
            .ok()
            .and_then(|d| d.get_array("$in").ok())
            .map(|arr| {
                arr.iter()
                    .filter_map(|b| b.as_str().map(str::to_owned))
                    .collect()
            })
    }

    #[async_trait]
    impl MongoStorePort for StubMongo {
        async fn find_one(
            &self,
            collection: &str,
            filter: Document,
            _projection: Option<Document>,
        ) -> Result<Option<Document>, CoreError> {
            *self.calls.lock().unwrap() += 1;
            if self.fail_collection == Some(collection) {
                return Err(CoreError::Internal("boom".into()));
            }
            match collection {
                "offers" => {
                    let id = filter
                        .get_str("id")
                        .ok()
                        .or_else(|| {
                            filter
                                .get_document("id")
                                .ok()
                                .and_then(|d| d.get_str("$eq").ok())
                        })
                        .or_else(|| filter.get_str("_id").ok());
                    Ok(self
                        .offers
                        .iter()
                        .find(|o| o.get_str("id").ok() == id)
                        .cloned())
                }
                "offer_dependencies" => {
                    let oid = filter.get_str("offerId").ok();
                    Ok(self
                        .deps
                        .iter()
                        .find(|d| d.get_str("offerId").ok() == oid)
                        .cloned())
                }
                _ => Ok(None),
            }
        }

        async fn find_many(
            &self,
            collection: &str,
            filter: Document,
            _options: MongoFindOptions,
        ) -> Result<Vec<Document>, CoreError> {
            *self.calls.lock().unwrap() += 1;
            if self.fail_collection == Some(collection) {
                return Err(CoreError::Internal("boom".into()));
            }
            match collection {
                "items" => {
                    if let Ok(offer_id) = filter.get_str("linkedOffers") {
                        return Ok(self
                            .items
                            .iter()
                            .filter(|it| {
                                it.get_array("linkedOffers").is_ok_and(|arr| {
                                    arr.iter().any(|v| v.as_str() == Some(offer_id))
                                })
                            })
                            .cloned()
                            .collect());
                    }
                    if let Some(ids) = bson_in_strings(&filter, "id") {
                        return Ok(self
                            .items
                            .iter()
                            .filter(|it| {
                                it.get_str("id").is_ok_and(|id| ids.iter().any(|x| x == id))
                            })
                            .cloned()
                            .collect());
                    }
                    Ok(Vec::new())
                }
                "offer_dependencies" => {
                    if let Ok(or_clauses) = filter.get_array("$or") {
                        let mut target_ids = BTreeSet::new();
                        for clause in or_clauses {
                            if let Some(doc) = clause.as_document() {
                                for key in ["prerequisiteItems.id", "dependsOnDlcItems.id"] {
                                    if let Some(ids) = bson_in_strings(doc, key) {
                                        target_ids.extend(ids);
                                    }
                                }
                            }
                        }
                        return Ok(self
                            .deps
                            .iter()
                            .filter(|d| {
                                ["prerequisiteItems", "dependsOnDlcItems"].iter().any(|k| {
                                    d.get_array(*k).is_ok_and(|arr| {
                                        arr.iter().any(|e| {
                                            e.as_document()
                                                .and_then(|ed| ed.get_str("id").ok())
                                                .is_some_and(|id| target_ids.contains(id))
                                        })
                                    })
                                })
                            })
                            .cloned()
                            .collect());
                    }
                    if let Some(ids) = bson_in_strings(&filter, "supersededByItems.id") {
                        return Ok(self
                            .deps
                            .iter()
                            .filter(|d| {
                                d.get_array("supersededByItems").is_ok_and(|arr| {
                                    arr.iter().any(|e| {
                                        e.as_document()
                                            .and_then(|ed| ed.get_str("id").ok())
                                            .is_some_and(|id| ids.iter().any(|x| x == id))
                                    })
                                })
                            })
                            .cloned()
                            .collect());
                    }
                    Ok(Vec::new())
                }
                "offers" => {
                    if let Ok(or_clauses) = filter.get_array("$or") {
                        let mut offer_ids = BTreeSet::new();
                        let mut item_ids = BTreeSet::new();
                        for clause in or_clauses {
                            if let Some(doc) = clause.as_document() {
                                if let Some(ids) = bson_in_strings(doc, "id") {
                                    offer_ids.extend(ids);
                                }
                                if let Some(ids) = bson_in_strings(doc, "items.id") {
                                    item_ids.extend(ids);
                                }
                            }
                        }
                        return Ok(self
                            .offers
                            .iter()
                            .filter(|o| {
                                let by_id = o.get_str("id").is_ok_and(|id| offer_ids.contains(id));
                                let by_item = o.get_array("items").is_ok_and(|arr| {
                                    arr.iter().any(|it| {
                                        it.as_document()
                                            .and_then(|d| d.get_str("id").ok())
                                            .is_some_and(|id| item_ids.contains(id))
                                    })
                                });
                                by_id || by_item
                            })
                            .cloned()
                            .collect());
                    }
                    Ok(Vec::new())
                }
                _ => Ok(Vec::new()),
            }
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

    fn req(uri: &str) -> HttpRequest<Body> {
        HttpRequest::get(uri)
            .header("x-egdata-key-id", "key_test")
            .header("x-egdata-key-tier", "free")
            .header("x-request-id", "req_deps_test")
            .body(Body::empty())
            .unwrap()
    }

    fn build_app(mongo: Arc<StubMongo>, cache: Option<Arc<StubCache>>) -> axum::Router {
        let mut state = test_app_state(ApiConfig::default());
        state.mongo = mongo;
        if let Some(c) = cache {
            state.cache = c;
        }
        crate::routes().router.with_state(state)
    }

    async fn read_json(resp: Response) -> (u16, Value) {
        let status = resp.status().as_u16();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        (status, body)
    }

    fn fixture_mongo() -> Arc<StubMongo> {
        Arc::new(StubMongo {
            offers: vec![
                doc! {
                    "id": "base-offer",
                    "namespace": "ns-1",
                    "title": "Base Game",
                    "offerType": "BASE_GAME",
                    "urlSlug": "base-game",
                    "keyImages": [],
                    "items": [{ "id": "base-item", "namespace": "ns-1" }],
                },
                doc! {
                    "id": "dlc-offer",
                    "namespace": "ns-1",
                    "title": "Expansion DLC",
                    "offerType": "DLC",
                    "urlSlug": "expansion-dlc",
                    "keyImages": [],
                    "items": [{ "id": "dlc-item", "namespace": "ns-1" }],
                },
                doc! {
                    "id": "prereq-dlc-offer",
                    "namespace": "ns-1",
                    "title": "Season 1 DLC",
                    "offerType": "DLC",
                    "urlSlug": "season-1-dlc",
                    "keyImages": [],
                    "items": [{ "id": "prereq-dlc-item", "namespace": "ns-1" }],
                },
                doc! {
                    "id": "ultimate-offer",
                    "namespace": "ns-1",
                    "title": "Ultimate Edition",
                    "offerType": "EDITION",
                    "urlSlug": "ultimate-edition",
                    "keyImages": [],
                    "items": [{ "id": "ultimate-item", "namespace": "ns-1" }],
                },
                doc! {
                    "id": "standalone-no-items",
                    "namespace": "ns-2",
                    "title": "Standalone",
                    "offerType": "BASE_GAME",
                    "urlSlug": "standalone",
                    "keyImages": [],
                    "items": [],
                },
            ],
            items: vec![
                doc! { "id": "base-item", "linkedOffers": ["base-offer"] },
                doc! { "id": "dlc-item", "linkedOffers": ["dlc-offer"] },
                doc! { "id": "prereq-dlc-item", "linkedOffers": ["prereq-dlc-offer"] },
                doc! { "id": "ultimate-item", "linkedOffers": ["ultimate-offer"] },
            ],
            deps: vec![doc! {
                "offerId": "dlc-offer",
                "namespace": "ns-1",
                "prerequisiteItems": [{ "id": "base-item", "namespace": "ns-1", "unsearchable": false }],
                "dependsOnDlcItems": [{ "id": "prereq-dlc-item", "namespace": "ns-1" }],
                "supersededByItems": [{ "id": "ultimate-item", "namespace": "ns-1" }],
                "partialItemPrerequisiteCheck": true,
                "allowPurchaseForPartialOwned": true,
                "upgradeMode": "UPGRADED_WITH_PRICE_FULL",
                "updatedAt": "2026-12-18T12:00:00Z",
            }],
            fail_collection: None,
            calls: Mutex::new(0),
        })
    }

    #[tokio::test]
    async fn resolves_forward_prerequisites_and_superseded_by_for_dlc() {
        let app = build_app(fixture_mongo(), None);
        let (status, body) = read_json(
            app.oneshot(req("/v1/offers/dlc-offer/dependencies"))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, 200);
        let data = &body["data"];
        assert_eq!(data["offerId"], "dlc-offer");
        assert_eq!(data["namespace"], "ns-1");
        assert_eq!(data["partialItemPrerequisiteCheck"], true);
        assert_eq!(data["allowPurchaseForPartialOwned"], true);
        assert_eq!(data["upgradeMode"], "UPGRADED_WITH_PRICE_FULL");
        assert_eq!(data["prerequisites"][0]["id"], "base-offer");
        assert_eq!(data["dependsOnDlcs"][0]["id"], "prereq-dlc-offer");
        assert_eq!(data["supersededBy"][0]["id"], "ultimate-offer");
        assert_eq!(data["dependents"], json!([]));
        assert_eq!(data["supersedes"], json!([]));
    }

    #[tokio::test]
    async fn resolves_reverse_dependents_for_base_game_and_supersedes_for_edition() {
        let app = build_app(fixture_mongo(), None);

        let (base_status, base_body) = read_json(
            app.clone()
                .oneshot(req("/v1/offers/base-offer/dependencies"))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(base_status, 200);
        assert_eq!(base_body["data"]["dependents"][0]["id"], "dlc-offer");
        assert_eq!(base_body["data"]["prerequisites"], json!([]));

        let (ult_status, ult_body) = read_json(
            app.oneshot(req("/v1/offers/ultimate-offer/dependencies"))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(ult_status, 200);
        assert_eq!(ult_body["data"]["supersedes"][0]["id"], "dlc-offer");
    }

    #[tokio::test]
    async fn handles_offer_without_items_or_dependencies() {
        let app = build_app(fixture_mongo(), None);
        let (status, body) = read_json(
            app.oneshot(req("/v1/offers/standalone-no-items/dependencies"))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, 200);
        assert_eq!(body["data"]["prerequisites"], json!([]));
        assert_eq!(body["data"]["dependents"], json!([]));
        assert_eq!(body["data"]["supersedes"], json!([]));
    }

    #[tokio::test]
    async fn returns_404_when_offer_missing_and_400_on_bad_params() {
        let app = build_app(fixture_mongo(), None);

        let (missing_status, _) = read_json(
            app.clone()
                .oneshot(req("/v1/offers/does-not-exist/dependencies"))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(missing_status, 404);

        let (bad_query_status, _) = read_json(
            app.clone()
                .oneshot(req("/v1/offers/dlc-offer/dependencies?foo=bar"))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(bad_query_status, 400);

        let (blank_id_status, _) = read_json(
            app.oneshot(req("/v1/offers/%20%20/dependencies"))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(blank_id_status, 400);
    }

    #[tokio::test]
    async fn caches_response_and_propagates_mongo_errors() {
        let mongo = fixture_mongo();
        let cache = Arc::new(StubCache::default());
        let app = build_app(mongo.clone(), Some(cache));

        let (first_status, _) = read_json(
            app.clone()
                .oneshot(req("/v1/offers/dlc-offer/dependencies"))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(first_status, 200);
        let calls_after_first = *mongo.calls.lock().unwrap();
        assert!(calls_after_first > 0);

        let (second_status, _) = read_json(
            app.oneshot(req("/v1/offers/dlc-offer/dependencies"))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(second_status, 200);
        assert_eq!(*mongo.calls.lock().unwrap(), calls_after_first);

        let failing_mongo = Arc::new(StubMongo {
            offers: vec![doc! { "id": "dlc-offer", "namespace": "ns-1", "items": [] }],
            fail_collection: Some("offer_dependencies"),
            ..Default::default()
        });
        let failing_app = build_app(failing_mongo, None);
        let (err_status, _) = read_json(
            failing_app
                .oneshot(req("/v1/offers/dlc-offer/dependencies"))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(err_status, 500);
    }
}

//! Changelog context resolution shared by the versioned catalog and legacy top reads.

use crate::state::AppState;
use bson::{Bson, Document, doc, oid::ObjectId};
use egdata_infra::bson_json::bson_doc_to_js_json;
use serde_json::Value;

use crate::shared::offers::stored_truthy;

pub async fn resolve_changelog_context_safely(state: &AppState, change: &Document) -> Value {
    let Ok(metadata) = change.get_document("metadata") else {
        return Value::Null;
    };
    let Ok(context_type) = metadata.get_str("contextType") else {
        return Value::Null;
    };
    let Some(context_id) = metadata.get("contextId").filter(|id| stored_truthy(id)) else {
        return Value::Null;
    };

    let res = match context_type {
        "offer" => {
            state
                .mongo
                .find_one(
                    "offers",
                    doc! {"id": {"$eq": context_id}},
                    Some(
                        doc! {"id": 1, "title": 1, "keyImages": 1, "offerType": 1, "namespace": 1},
                    ),
                )
                .await
        }
        "item" => {
            state
                .mongo
                .find_one(
                    "items",
                    doc! {"id": {"$eq": context_id}},
                    Some(doc! {"id": 1, "title": 1, "keyImages": 1, "namespace": 1}),
                )
                .await
        }
        "asset" => state
            .mongo
            .find_one(
                "assets",
                doc! {"$or": [{"artifactId": {"$eq": context_id}}, {"id": {"$eq": context_id}}]},
                Some(doc! {"id": 1, "artifactId": 1, "namespace": 1}),
            )
            .await,
        "build" => {
            state
                .mongo
                .find_one(
                    "builds",
                    id_or_oid_filter(context_id),
                    Some(doc! {"_id": 1, "appName": 1, "buildVersion": 1}),
                )
                .await
        }
        _ => return Value::Null,
    };

    res.ok()
        .flatten()
        .map(|doc| bson_doc_to_js_json(&doc))
        .unwrap_or(Value::Null)
}

pub fn id_or_oid_filter(id: &Bson) -> Document {
    if let Some(oid) = id
        .as_object_id()
        .or_else(|| id.as_str().and_then(|text| ObjectId::parse_str(text).ok()))
    {
        doc! {"$or": [{"_id": oid}, {"_id": {"$eq": id}}]}
    } else {
        doc! {"_id": {"$eq": id}}
    }
}

/// Returns the hydrated value for a changelog field, parsing JSON-serialized `*Raw` payloads
/// when the typed `oldValue`/`newValue` field is absent or null.
pub fn normalize_changelog_value(current: Option<&Value>, raw: Option<&Value>) -> Value {
    if let Some(val) = current.filter(|v| !v.is_null()) {
        return val.clone();
    }
    match raw {
        None | Some(Value::Null) => Value::Null,
        Some(Value::String(s)) => {
            serde_json::from_str::<Value>(s).unwrap_or_else(|_| Value::String(s.clone()))
        }
        Some(other) => other.clone(),
    }
}

/// Normalizes `oldValue` / `newValue` in-place from `oldValueRaw` / `newValueRaw` for each
/// item under `metadata.changes`, preserving `*Raw` fields and genuine `null` values.
pub fn normalize_changelog_hits(hits: &mut [Value]) {
    for hit in hits {
        let Some(changes) = hit
            .pointer_mut("/metadata/changes")
            .and_then(Value::as_array_mut)
        else {
            continue;
        };
        for change in changes {
            let Some(map) = change.as_object_mut() else {
                continue;
            };
            for (field, raw_field) in [("oldValue", "oldValueRaw"), ("newValue", "newValueRaw")] {
                if map.get(field).is_none_or(Value::is_null)
                    && let Some(raw) = map.get(raw_field).filter(|v| !v.is_null())
                {
                    let normalized = normalize_changelog_value(None, Some(raw));
                    map.insert(field.into(), normalized);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn normalize_changelog_hits_hydrates_raw_json_and_preserves_dates_and_nulls() {
        let mut hits = vec![json!({
            "_id": "cl-1",
            "metadata": {
                "changes": [
                    {
                        "changeType": "update",
                        "field": "keyImages",
                        "oldValue": null,
                        "newValue": null,
                        "oldValueRaw": "[{\"type\":\"OfferImageWide\"}]",
                        "newValueRaw": "{\"url\":\"https://cdn.example/new.png\"}"
                    },
                    {
                        "changeType": "update",
                        "field": "releaseDate",
                        "oldValue": "2026-01-01T00:00:00.000Z",
                        "newValue": "2026-02-01T00:00:00.000Z",
                        "oldValueRaw": null,
                        "newValueRaw": null
                    },
                    {
                        "changeType": "insert",
                        "field": "note",
                        "oldValue": null,
                        "newValue": null,
                        "oldValueRaw": null,
                        "newValueRaw": "plain text"
                    },
                    {
                        "changeType": "delete",
                        "field": "removedNum",
                        "oldValue": null,
                        "newValue": null,
                        "oldValueRaw": "42",
                        "newValueRaw": null
                    }
                ]
            }
        })];

        normalize_changelog_hits(&mut hits);
        let changes = hits[0]["metadata"]["changes"].as_array().unwrap();

        assert_eq!(changes[0]["oldValue"], json!([{"type": "OfferImageWide"}]));
        assert_eq!(
            changes[0]["newValue"],
            json!({"url": "https://cdn.example/new.png"})
        );
        assert_eq!(
            changes[0]["oldValueRaw"],
            json!("[{\"type\":\"OfferImageWide\"}]")
        );

        assert_eq!(changes[1]["oldValue"], json!("2026-01-01T00:00:00.000Z"));
        assert_eq!(changes[1]["newValue"], json!("2026-02-01T00:00:00.000Z"));

        assert_eq!(changes[2]["oldValue"], Value::Null);
        assert_eq!(changes[2]["newValue"], json!("plain text"));

        assert_eq!(changes[3]["oldValue"], json!(42));
        assert_eq!(changes[3]["newValue"], Value::Null);
    }
}

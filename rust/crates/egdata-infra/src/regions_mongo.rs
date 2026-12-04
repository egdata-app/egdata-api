//! MongoDB-backed loader for Epic pricing regions stored in the `regions` collection.

use bson::{Bson, Document, doc};
use egdata_core::{
    countries::{DynamicRegion, replace_active_regions},
    error::CoreError,
    ports::{MongoFindOptions, MongoStorePort},
};

/// Collection populated daily by `egdata-backend` from Epic's `/catalog/api/shared/regions`.
pub const REGIONS_COLLECTION: &str = "regions";

/// Parse a single MongoDB `regions` document into a [`DynamicRegion`].
///
/// Inactive documents (`active: false`) and documents without countries are ignored.
pub fn parse_region_document(doc: &Document) -> Option<DynamicRegion> {
    if doc.get_bool("active").ok() == Some(false) {
        return None;
    }
    let code = doc.get_str("code").ok()?.trim();
    let currency_code = doc.get_str("currencyCode").ok()?.trim();
    if code.is_empty() || currency_code.is_empty() {
        return None;
    }
    let countries: Vec<String> = doc
        .get_array("countries")
        .ok()?
        .iter()
        .filter_map(Bson::as_str)
        .map(|value| value.trim().to_ascii_uppercase())
        .filter(|value| !value.is_empty())
        .collect();
    if countries.is_empty() {
        return None;
    }
    let description = doc
        .get_str("description")
        .ok()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(code)
        .to_owned();
    Some(DynamicRegion {
        code: code.to_owned(),
        currency_code: currency_code.to_ascii_uppercase(),
        description,
        countries,
    })
}

/// Load active region definitions from the MongoDB `regions` collection.
pub async fn load_regions_from_mongo(
    mongo: &dyn MongoStorePort,
) -> Result<Vec<DynamicRegion>, CoreError> {
    let docs = mongo
        .find_many(
            REGIONS_COLLECTION,
            doc! { "active": true },
            MongoFindOptions::default(),
        )
        .await?;
    Ok(docs.iter().filter_map(parse_region_document).collect())
}

/// Refresh the process-wide active regions snapshot from MongoDB.
///
/// Returns `true` when MongoDB contained a valid active regions snapshot that was applied,
/// or `false` when the collection was empty, invalid, or unreachable (leaving the previous
/// snapshot or static fallback intact).
pub async fn sync_active_regions_from_mongo(mongo: &dyn MongoStorePort) -> bool {
    let regions = match load_regions_from_mongo(mongo).await {
        Ok(regions) => regions,
        Err(error) => {
            tracing::warn!(%error, "Failed to load pricing regions from MongoDB; keeping current snapshot");
            return false;
        }
    };
    if regions.is_empty() {
        return false;
    }
    let applied = replace_active_regions(regions);
    if !applied {
        tracing::warn!(
            "MongoDB pricing regions snapshot failed validation; keeping current snapshot"
        );
    }
    applied
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use egdata_core::countries::{RegionsSnapshot, reset_active_regions};

    struct MockMongo {
        response: Result<Vec<Document>, String>,
    }

    #[async_trait]
    impl MongoStorePort for MockMongo {
        async fn ping(&self) -> Result<bool, CoreError> {
            Ok(true)
        }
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
            _collection: &str,
            _filter: Document,
            _options: MongoFindOptions,
        ) -> Result<Vec<Document>, CoreError> {
            match &self.response {
                Ok(docs) => Ok(docs.clone()),
                Err(msg) => Err(CoreError::Internal(msg.clone())),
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
    }

    #[test]
    fn parses_valid_and_rejects_inactive_or_malformed_region_documents() {
        let valid = doc! {
            "code": "EURO",
            "currencyCode": "eur",
            "description": "Europe pricing region",
            "countries": ["de", "es", ""],
            "active": true,
        };
        assert_eq!(
            parse_region_document(&valid),
            Some(DynamicRegion {
                code: "EURO".into(),
                currency_code: "EUR".into(),
                description: "Europe pricing region".into(),
                countries: vec!["DE".into(), "ES".into()],
            })
        );

        let fallback_desc = doc! {
            "code": "US",
            "currencyCode": "USD",
            "countries": ["US"],
        };
        assert_eq!(
            parse_region_document(&fallback_desc)
                .expect("parsed")
                .description,
            "US"
        );

        assert!(
            parse_region_document(&doc! {
                "code": "BG",
                "currencyCode": "BGN",
                "description": "Bulgaria",
                "countries": [],
                "active": false,
            })
            .is_none()
        );
        assert!(
            parse_region_document(&doc! {
                "code": "",
                "currencyCode": "USD",
                "countries": ["US"],
            })
            .is_none()
        );
        assert!(
            parse_region_document(&doc! {
                "code": "EMPTY",
                "currencyCode": "USD",
                "countries": [],
                "active": true,
            })
            .is_none()
        );
    }

    #[tokio::test]
    async fn sync_handles_valid_empty_invalid_and_error_responses() {
        let valid_docs: Vec<Document> = RegionsSnapshot::from_static()
            .regions()
            .iter()
            .map(|r| {
                doc! {
                    "code": &r.code,
                    "currencyCode": &r.currency_code,
                    "description": &r.description,
                    "countries": &r.countries,
                    "active": true,
                }
            })
            .collect();

        let ok_mongo = MockMongo {
            response: Ok(valid_docs),
        };
        assert!(sync_active_regions_from_mongo(&ok_mongo).await);

        let empty_mongo = MockMongo {
            response: Ok(vec![]),
        };
        assert!(!sync_active_regions_from_mongo(&empty_mongo).await);

        let invalid_mongo = MockMongo {
            response: Ok(vec![doc! {
                "code": "US",
                "currencyCode": "USD",
                "description": "United States",
                "countries": ["US"],
                "active": true,
            }]),
        };
        assert!(!sync_active_regions_from_mongo(&invalid_mongo).await);

        let error_mongo = MockMongo {
            response: Err("connection refused".into()),
        };
        assert!(!sync_active_regions_from_mongo(&error_mongo).await);

        reset_active_regions();
    }
}

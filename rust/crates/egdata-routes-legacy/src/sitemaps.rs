use super::{
    Routes,
    catalog::integer,
    common::{Error, Result},
    system::query,
};
use crate::state::AppState;
use axum::{
    body::Body,
    extract::State,
    http::{Uri, header},
    response::Response,
};
use bson::doc;
use egdata_core::{
    ports::MongoFindOptions,
    sitemap::{OFFER_SITEMAP_PAGE_LIMIT, get_offer_sitemap_entries},
};
use egdata_http_core::shared::system::load_blog_sitemap_urlset;
use egdata_infra::bson_json::{bson_datetime_to_iso_string, bson_doc_to_js_json};

pub(super) fn routes() -> Routes {
    Routes::new("")
        .get("/sitemap.xml", paged)
        .get("/items-sitemap.xml", paged)
        .get("/items/sitemap.xml", paged)
        .get("/promotions-sitemap.xml", promotions)
        .get("/blog/sitemap.xml", blog)
}
fn xml(body: String, cache: &'static str) -> Response {
    Response::builder()
        .header(header::CONTENT_TYPE, "application/xml")
        .header(header::CACHE_CONTROL, cache)
        .body(Body::from(format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n{body}"
        )))
        .unwrap()
}
async fn paged(State(s): State<AppState>, uri: Uri) -> Result<Response> {
    let path = uri.path();
    let offer = path == "/sitemap.xml";
    let collection = if offer { "offers" } else { "items" };
    let limit = if offer {
        OFFER_SITEMAP_PAGE_LIMIT as i64
    } else {
        1000
    };
    let body = if let Some(page) = query(&uri, "page").filter(|v| !v.is_empty()) {
        let skip = integer(Some(&page), 1)
            .and_then(|p| p.checked_sub(1))
            .and_then(|p| p.checked_mul(limit))
            .and_then(|p| p.try_into().ok())
            .ok_or(Error::Internal)?;
        let docs = s
            .mongo
            .find_many(
                collection,
                doc! {},
                MongoFindOptions {
                    projection: Some(doc! {"id":1,"lastModifiedDate":1}),
                    sort: Some(doc! {"_id":1}),
                    limit: Some(limit),
                    skip: Some(skip),
                    ..Default::default()
                },
            )
            .await?;
        let mut entries = Vec::new();
        for row in &docs {
            let date = bson_datetime_to_iso_string(
                *row.get_datetime("lastModifiedDate")
                    .map_err(|_| Error::Internal)?,
            )
            .ok_or(Error::Internal)?;
            let id = row.get_str("id").unwrap_or("undefined");
            if offer {
                for entry in get_offer_sitemap_entries(id) {
                    let links = entry
                        .alternates
                        .iter()
                        .map(|a| {
                            format!(
                                "<xhtml:link rel=\"alternate\" hreflang=\"{}\" href=\"{}\" />",
                                a.hreflang, a.href
                            )
                        })
                        .collect::<Vec<_>>()
                        .join("\n        ");
                    entries.push(format!("\n      <url>\n        <loc>{}</loc>\n        {links}\n        <lastmod>{date}</lastmod>\n      </url>\n      ",entry.loc));
                }
            } else {
                entries.push(format!("<url>\n        <loc>https://egdata.app/items/{id}</loc>\n        <lastmod>{date}</lastmod>\n      </url>\n      \n      "));
            }
        }
        let xmlns = if offer {
            " xmlns:xhtml=\"http://www.w3.org/1999/xhtml\""
        } else {
            ""
        };
        format!(
            "<urlset xmlns=\"http://www.sitemaps.org/schemas/sitemap/0.9\"{xmlns}>\n  {}\n</urlset>",
            entries.join("\n")
        )
    } else {
        let count = s.mongo.count_documents(collection, doc! {}).await?;
        let entries = (1..=count.div_ceil(limit as u64))
            .map(|p| format!("<sitemap><loc>https://api.egdata.app{path}?page={p}</loc></sitemap>"))
            .collect::<String>();
        format!(
            "<sitemapindex xmlns=\"http://www.sitemaps.org/schemas/sitemap/0.9\">\n  {entries}\n</sitemapindex>"
        )
    };
    Ok(xml(
        body,
        "public, max-age=86400, stale-while-revalidate=604800",
    ))
}
async fn promotions(State(s): State<AppState>) -> Result<Response> {
    let mut body = String::from("  <urlset xmlns=\"http://www.sitemaps.org/schemas/sitemap/0.9\">");
    let mut skip = 0;
    loop {
        let tags = s
            .mongo
            .find_many(
                "tags",
                doc! {"groupName":"event","referenceCount":{"$gt":0}},
                MongoFindOptions {
                    limit: Some(1000),
                    skip: Some(skip),
                    sort: Some(doc! {"updated":-1}),
                    ..Default::default()
                },
            )
            .await?;
        for tag in &tags {
            let tag = bson_doc_to_js_json(tag);
            let id = tag
                .get("id")
                .map(|v| {
                    v.as_str()
                        .map(str::to_owned)
                        .unwrap_or_else(|| v.to_string())
                })
                .unwrap_or_else(|| "undefined".into());
            body.push_str(&format!("\n        <url>\n          <loc>https://egdata.app/promotions/{id}</loc>\n        </url>"));
        }
        if tags.len() != 1000 {
            break;
        }
        skip += 1000;
    }
    body.push_str("</urlset>");
    Ok(xml(body, "max-age=86400, stale-while-revalidate=604800"))
}

async fn blog(State(s): State<AppState>) -> Result<Response> {
    let body = load_blog_sitemap_urlset(&s).await?;
    Ok(xml(
        body,
        "public, max-age=86400, stale-while-revalidate=604800",
    ))
}

#[cfg(test)]
mod tests {
    use async_trait::async_trait;
    use axum::{body::Body, http::Request};
    use bson::{Bson, Document, doc};
    use chrono::DateTime;
    use egdata_api_test_support::{capture_response, test_app_state};
    use egdata_core::error::CoreError;
    use egdata_core::ports::{MongoFindOptions, MongoStorePort};
    use egdata_http_core::state::ApiConfig;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use tower::ServiceExt;

    struct LegacyBlogMongo {
        docs: Vec<Document>,
        fail: bool,
        calls: AtomicUsize,
    }

    #[async_trait]
    impl MongoStorePort for LegacyBlogMongo {
        async fn find_one(
            &self,
            _: &str,
            _: Document,
            _: Option<Document>,
        ) -> Result<Option<Document>, CoreError> {
            Ok(None)
        }

        async fn find_many(
            &self,
            collection: &str,
            filter: Document,
            options: MongoFindOptions,
        ) -> Result<Vec<Document>, CoreError> {
            assert_eq!(collection, "blog-articles");
            assert_eq!(filter, doc! { "status": "published" });
            self.calls.fetch_add(1, Ordering::Relaxed);
            if self.fail {
                return Err(CoreError::Internal("mongo down".into()));
            }
            let skip = options.skip.unwrap_or(0) as usize;
            let limit = options.limit.unwrap_or(i64::MAX) as usize;
            Ok(self.docs.iter().skip(skip).take(limit).cloned().collect())
        }

        async fn aggregate(&self, _: &str, _: Vec<Document>) -> Result<Vec<Document>, CoreError> {
            Ok(Vec::new())
        }

        async fn count_documents(&self, _: &str, _: Document) -> Result<u64, CoreError> {
            Ok(0)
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

    fn dt(raw: &str) -> bson::DateTime {
        bson::DateTime::from_chrono(DateTime::parse_from_rfc3339(raw).unwrap().to_utc())
    }

    #[tokio::test]
    async fn legacy_blog_sitemap_renders_published_entries_batches_empty_and_errors() {
        let mut state = test_app_state(ApiConfig::default());
        state.mongo = Arc::new(LegacyBlogMongo {
            docs: vec![
                doc! { "slug": "" },
                doc! {
                    "slug": "weekly-free-games",
                    "updatedAt": dt("2026-12-01T10:00:00Z"),
                    "publishedAt": dt("2026-11-20T16:00:00Z"),
                },
                doc! {
                    "slug": "autumn-deals",
                    "publishedAt": dt("2026-11-18T12:00:00Z"),
                },
                doc! {
                    "slug": "legacy-date-only",
                    "date": dt("2026-10-10T00:00:00Z"),
                },
                doc! { "slug": "undated" },
            ],
            fail: false,
            calls: AtomicUsize::new(0),
        });
        let app = egdata_api::runtime::application(state.clone());
        let res = capture_response(
            app.oneshot(
                Request::builder()
                    .uri("/blog/sitemap.xml")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
        )
        .await;
        assert_eq!(res["status"], 200);
        assert_eq!(res["headers"]["content-type"], "application/xml");
        assert_eq!(
            res["headers"]["cache-control"],
            "public, max-age=86400, stale-while-revalidate=604800"
        );
        let body = res["body"].as_str().unwrap();
        assert!(body.starts_with("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<urlset"));
        assert!(body.contains(
            "<loc>https://egdata.app/blog</loc>\n    <lastmod>2026-12-01T10:00:00.000Z</lastmod>"
        ));
        assert!(body.contains("https://egdata.app/blog/weekly-free-games"));
        assert!(body.contains("https://egdata.app/blog/autumn-deals"));
        assert!(body.contains("https://egdata.app/blog/legacy-date-only"));
        assert!(body.contains("https://egdata.app/blog/undated"));

        // Empty collection
        let mut empty_state = test_app_state(ApiConfig::default());
        empty_state.mongo = Arc::new(LegacyBlogMongo {
            docs: Vec::new(),
            fail: false,
            calls: AtomicUsize::new(0),
        });
        let empty_res = capture_response(
            egdata_api::runtime::application(empty_state)
                .oneshot(
                    Request::builder()
                        .uri("/blog/sitemap.xml")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(empty_res["status"], 200);
        assert!(
            empty_res["body"]
                .as_str()
                .unwrap()
                .contains("<loc>https://egdata.app/blog</loc>\n  </url>")
        );

        // Multi-batch pagination (>1000 rows)
        let mut batch_docs = Vec::with_capacity(1001);
        for i in 0..1001 {
            batch_docs.push(doc! { "slug": format!("post-{i}") });
        }
        let batch_mongo = Arc::new(LegacyBlogMongo {
            docs: batch_docs,
            fail: false,
            calls: AtomicUsize::new(0),
        });
        let mut batch_state = test_app_state(ApiConfig::default());
        batch_state.mongo = batch_mongo.clone();
        let batch_res = capture_response(
            egdata_api::runtime::application(batch_state)
                .oneshot(
                    Request::builder()
                        .uri("/blog/sitemap.xml")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(batch_res["status"], 200);
        assert_eq!(batch_mongo.calls.load(Ordering::Relaxed), 2);
        assert!(batch_res["body"].as_str().unwrap().contains("post-1000"));

        // Mongo error -> 500
        let mut err_state = test_app_state(ApiConfig::default());
        err_state.mongo = Arc::new(LegacyBlogMongo {
            docs: Vec::new(),
            fail: true,
            calls: AtomicUsize::new(0),
        });
        let err_res = capture_response(
            egdata_api::runtime::application(err_state)
                .oneshot(
                    Request::builder()
                        .uri("/blog/sitemap.xml")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(err_res["status"], 500);
    }
}

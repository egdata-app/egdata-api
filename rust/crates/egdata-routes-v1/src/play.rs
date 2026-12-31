//! Daily guessing game endpoints (`GET /v1/play/pool`, `GET /v1/play/daily`,
//! `POST /v1/play/guess`, `GET /v1/play/stats`, `POST /v1/play/sync`).

use std::collections::{BTreeMap, HashMap, HashSet};

use axum::{
    body::{Body, to_bytes},
    extract::{Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header},
    response::Response,
};
use bson::{Bson, Document, doc};
use chrono::{Duration, NaiveDate};
use egdata_core::{
    play::{
        ModeStats, PLAY_ARTWORK_HEIGHT, PLAY_ARTWORK_WIDTH, PLAY_EPOCH_DAY, PLAY_EPOCH_MONTH,
        PLAY_EPOCH_YEAR, PlayDailyModeCounters, PlayDailyRecord, PlayDailyTargets, PlayMode,
        PlayPoolEntry, SizeOrLauncher, build_mode_clues, build_screenshot_clues_with_tokens,
        compute_artwork_crop, decode_cached_image_bytes, encode_cached_image_bytes,
        evaluate_guess_history, next_reset_at, parse_play_date, puzzle_number_for_date,
        recompute_mode_stats, render_artwork_crop_html, select_daily_targets, verify_artwork_token,
    },
    ports::{MongoFindOptions, OgImageFormat},
    v1::{ProblemError, bad_request, not_found, require_json_content_type},
};
use serde_json::{Map, Value, json};
use sha1::{Digest, Sha1};

use super::{
    RouteGroup,
    helpers::{
        V1RequestContext, json_success, parse_strict_query_uri, problem_response, v1_cache_get,
        v1_cache_key, v1_cache_set,
    },
    system::internal_error,
};
use crate::state::AppState;

const PLAY_POOL_COLLECTION: &str = "play_pool";
const PLAY_DAILY_COLLECTION: &str = "play_daily";
const PLAY_PROGRESS_COLLECTION: &str = "play_user_progress";
const PLAY_STATS_COLLECTION: &str = "play_user_stats";
const POOL_CACHE_TTL: u64 = 300;
const ARTWORK_CACHE_TTL: u64 = 86_400;
const MAX_BODY_BYTES: usize = 64 * 1024;
const MAX_SYNC_ENTRIES: usize = 30;
const RECENT_HISTORY_LIMIT: i64 = 365;

/// Mounts the `/v1/play/*` routes under `prefix` (`/v1`).
pub fn route_group(prefix: &str) -> RouteGroup {
    RouteGroup::new(prefix)
        .get("/play/pool", get_pool)
        .get("/play/daily", get_daily)
        .get("/play/image", get_artwork_image)
        .post("/play/guess", submit_guess)
        .get("/play/stats", get_stats)
        .post("/play/sync", sync_progress)
}

const PLACEHOLDER_COOKIE_SECRET: &str = "your-32-char-secret-key";
const PLACEHOLDER_JWT_SECRET: &str = "test-jwt-secret";

fn artwork_signing_secret(state: &AppState) -> Result<&str, ProblemError> {
    let is_prod = state.config.node_env.eq_ignore_ascii_case("production");
    let candidates = [
        state.config.v1_cursor_secret.as_deref(),
        state.config.origin_auth_token.as_deref(),
        state.config.v1_worker_token.as_deref(),
        Some(state.config.cookie_secret.as_str()),
        Some(state.config.jwt_secret.as_str()),
    ];
    for candidate in candidates.into_iter().flatten() {
        let trimmed = candidate.trim();
        if trimmed.is_empty()
            || trimmed == PLACEHOLDER_COOKIE_SECRET
            || trimmed == PLACEHOLDER_JWT_SECRET
            || (is_prod && trimmed == egdata_core::v1::cursor::DEV_SECRET)
        {
            continue;
        }
        return Ok(trimmed);
    }
    Err(ProblemError::new(
        503,
        "PLAY_SIGNING_SECRET_UNAVAILABLE",
        "Artwork clue signing is not configured on this origin.",
    ))
}

fn request_id(request: &Request) -> String {
    request
        .extensions()
        .get::<V1RequestContext>()
        .map(|ctx| ctx.request_id.clone())
        .unwrap_or_default()
}

fn no_store(mut response: Response) -> Response {
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    response
}

fn finish(
    method: &Method,
    uri: &Uri,
    req_id: &str,
    result: Result<(Value, Value), ProblemError>,
    private: bool,
) -> Response {
    let response = match result {
        Ok((data, meta)) => json_success(method, uri.path(), req_id, data, Some(meta)),
        Err(error) => problem_response(&error, uri.path(), Some(req_id)),
    };
    if private {
        no_store(response)
    } else {
        response
    }
}

fn bson_i64(value: Option<&Bson>) -> Option<i64> {
    match value {
        Some(Bson::Int32(n)) => Some(*n as i64),
        Some(Bson::Int64(n)) => Some(*n),
        Some(Bson::Double(n)) if n.is_finite() => Some(n.round() as i64),
        _ => None,
    }
}

fn bson_u64(value: Option<&Bson>) -> Option<u64> {
    bson_i64(value).and_then(|n| u64::try_from(n).ok())
}

fn bson_string_vec(value: Option<&Bson>) -> Vec<String> {
    value
        .and_then(Bson::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|item| item.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

fn bson_opt_string(value: Option<&Bson>) -> Option<String> {
    match value {
        Some(Bson::String(s)) if !s.trim().is_empty() => Some(s.clone()),
        _ => None,
    }
}

fn parse_size_or_launcher(doc: &Document) -> Option<SizeOrLauncher> {
    let sol = doc.get_document("sizeOrLauncher").ok()?;
    match sol.get_str("kind").ok()? {
        "size" => Some(SizeOrLauncher::size(bson_u64(sol.get("bytes"))?)),
        "launcher" => Some(SizeOrLauncher::launcher(sol.get_str("launcher").ok()?)),
        _ => None,
    }
}

fn parse_pool_entry(doc: &Document) -> Option<PlayPoolEntry> {
    let offer_id =
        bson_opt_string(doc.get("offerId")).or_else(|| bson_opt_string(doc.get("_id")))?;
    let namespace = bson_opt_string(doc.get("namespace"))?;
    let title = bson_opt_string(doc.get("title"))?;
    let publisher = bson_opt_string(doc.get("publisher"))?;
    let release_year = bson_i64(doc.get("releaseYear"))? as i32;
    let base_price_usd_cents = bson_i64(doc.get("basePriceUsdCents"))?;
    let ever_free = doc.get_bool("everFree").unwrap_or(false);
    let size_or_launcher = parse_size_or_launcher(doc)?;
    let enabled = doc.get_bool("enabled").unwrap_or(true);

    Some(PlayPoolEntry {
        offer_id,
        namespace,
        title,
        slug: bson_opt_string(doc.get("slug")),
        thumbnail: bson_opt_string(doc.get("thumbnail")),
        key_image: bson_opt_string(doc.get("keyImage")),
        rank_score: bson_i64(doc.get("rankScore")).unwrap_or(0),
        enabled,
        genres: bson_string_vec(doc.get("genres")),
        publisher,
        developer: bson_opt_string(doc.get("developer")),
        release_year,
        base_price_usd_cents,
        ever_free,
        size_or_launcher,
        engine: bson_opt_string(doc.get("engine")),
        tech_highlights: bson_string_vec(doc.get("techHighlights")),
        screenshots: bson_string_vec(doc.get("screenshots")),
        emojis: bson_string_vec(doc.get("emojis")),
    })
}

fn parse_daily_counters(doc: &Document, mode: PlayMode) -> PlayDailyModeCounters {
    let Some(stats) = doc.get_document("stats").ok() else {
        return PlayDailyModeCounters::default();
    };
    let Some(entry) = stats.get_document(mode.as_str()).ok() else {
        return PlayDailyModeCounters::default();
    };
    PlayDailyModeCounters {
        solves: bson_u64(entry.get("solves")).unwrap_or(0),
        failures: bson_u64(entry.get("failures")).unwrap_or(0),
        total_guesses: bson_u64(entry.get("totalGuesses")).unwrap_or(0),
    }
}

fn parse_daily_record(doc: &Document) -> Option<PlayDailyRecord> {
    let date = bson_opt_string(doc.get("_id")).or_else(|| bson_opt_string(doc.get("date")))?;
    let puzzle_number = bson_u64(doc.get("puzzleNumber")).unwrap_or(1);
    let targets_doc = doc.get_document("targets").ok()?;
    let targets = PlayDailyTargets {
        classic: bson_opt_string(targets_doc.get("classic"))?,
        screenshot: bson_opt_string(targets_doc.get("screenshot"))?,
        emoji: bson_opt_string(targets_doc.get("emoji"))?,
    };
    let mut stats = BTreeMap::new();
    for mode in PlayMode::ALL {
        stats.insert(mode, parse_daily_counters(doc, mode));
    }
    Some(PlayDailyRecord {
        date,
        puzzle_number,
        targets,
        stats,
    })
}

fn mode_stats_to_bson(stats: &ModeStats) -> Document {
    let mut dist = Document::new();
    for (k, v) in &stats.guess_distribution {
        dist.insert(k.clone(), Bson::Int32(*v as i32));
    }
    doc! {
        "played": stats.played as i64,
        "won": stats.won as i64,
        "currentStreak": stats.current_streak as i64,
        "maxStreak": stats.max_streak as i64,
        "lastCompletedDate": stats.last_completed_date.as_deref().map(Bson::from).unwrap_or(Bson::Null),
        "lastWonDate": stats.last_won_date.as_deref().map(Bson::from).unwrap_or(Bson::Null),
        "guessDistribution": dist,
    }
}

fn today_utc(state: &AppState) -> NaiveDate {
    (state.now)().date_naive()
}

fn resolve_date_param(state: &AppState, raw: Option<&str>) -> Result<NaiveDate, ProblemError> {
    parse_play_date(raw, today_utc(state)).map_err(|msg| bad_request("INVALID_DATE", msg, None))
}

const PLAY_SESSION_HEADER: &str = "x-play-session";

fn normalize_play_session_cookie(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let cookies = egdata_infra::auth_pg::parse_cookies(trimmed);
    if egdata_infra::auth_pg::extract_session_token_cookie(&cookies).is_some()
        || egdata_infra::auth_pg::extract_session_data_cookie(&cookies).is_some()
        || trimmed.contains(';')
    {
        Some(trimmed.to_string())
    } else {
        Some(format!("better-auth.session_token={trimmed}"))
    }
}

async fn resolve_optional_user_id(state: &AppState, headers: &HeaderMap) -> Option<String> {
    if let Some(raw) = headers
        .get(PLAY_SESSION_HEADER)
        .and_then(|v| v.to_str().ok())
        && let Some(cookie) = normalize_play_session_cookie(raw)
    {
        match state.session_verifier.verify_token(&cookie).await {
            Ok(Some(session)) if !session.subject.trim().is_empty() => {
                return Some(session.subject);
            }
            Ok(_) => {}
            Err(err) => {
                tracing::warn!(
                    source = PLAY_SESSION_HEADER,
                    error = %err,
                    "Play session verification failed"
                );
            }
        }
    }

    if let Some(cookie) = headers.get(header::COOKIE).and_then(|v| v.to_str().ok())
        && !cookie.trim().is_empty()
    {
        match state.session_verifier.verify_token(cookie).await {
            Ok(Some(session)) if !session.subject.trim().is_empty() => {
                return Some(session.subject);
            }
            Ok(_) => {}
            Err(err) => {
                tracing::warn!(
                    source = "cookie",
                    error = %err,
                    "Play session verification failed"
                );
            }
        }
    }

    None
}

fn extract_optional_date_field(body: &Value) -> Result<Option<&str>, ProblemError> {
    match body.get("date") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.as_str())),
        Some(_) => Err(bad_request(
            "INVALID_DATE",
            "The `date` field must be a string in YYYY-MM-DD format.",
            None,
        )),
    }
}

fn require_user_id(user_id: Option<String>) -> Result<String, ProblemError> {
    user_id.ok_or_else(|| {
        ProblemError::new(
            401,
            "SESSION_REQUIRED",
            "An authenticated session is required for this endpoint.",
        )
    })
}

async fn load_enabled_pool(state: &AppState) -> Result<Vec<PlayPoolEntry>, ProblemError> {
    let rows = state
        .mongo
        .find_many(
            PLAY_POOL_COLLECTION,
            doc! { "enabled": true },
            MongoFindOptions {
                sort: Some(doc! { "rankScore": -1, "title": 1 }),
                ..Default::default()
            },
        )
        .await
        .map_err(|_| internal_error())?;

    Ok(rows.iter().filter_map(parse_pool_entry).collect())
}

async fn load_pool_entries_by_ids(
    state: &AppState,
    ids: &[String],
) -> Result<Vec<PlayPoolEntry>, ProblemError> {
    let unique: Vec<String> = {
        let mut seen = HashSet::new();
        ids.iter()
            .filter(|id| !id.trim().is_empty() && seen.insert((*id).clone()))
            .cloned()
            .collect()
    };
    if unique.is_empty() {
        return Ok(Vec::new());
    }
    let rows = state
        .mongo
        .find_many(
            PLAY_POOL_COLLECTION,
            doc! { "_id": { "$in": unique } },
            MongoFindOptions::default(),
        )
        .await
        .map_err(|_| internal_error())?;
    Ok(rows.iter().filter_map(parse_pool_entry).collect())
}

async fn extend_pool_map_for_ids(
    state: &AppState,
    pool_map: &mut HashMap<String, PlayPoolEntry>,
    ids: &[String],
) -> Result<(), ProblemError> {
    let missing: Vec<String> = ids
        .iter()
        .filter(|id| !pool_map.contains_key(id.as_str()))
        .cloned()
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    for entry in load_pool_entries_by_ids(state, &missing).await? {
        pool_map.insert(entry.offer_id.clone(), entry);
    }
    Ok(())
}

async fn load_or_create_daily(
    state: &AppState,
    date: NaiveDate,
    pool: &[PlayPoolEntry],
) -> Result<PlayDailyRecord, ProblemError> {
    let date_str = date.format("%Y-%m-%d").to_string();
    if let Some(existing) = state
        .mongo
        .find_one(PLAY_DAILY_COLLECTION, doc! { "_id": &date_str }, None)
        .await
        .map_err(|_| internal_error())?
        && let Some(parsed) = parse_daily_record(&existing)
    {
        return Ok(parsed);
    }

    let cutoff = (date - Duration::days(RECENT_HISTORY_LIMIT))
        .format("%Y-%m-%d")
        .to_string();
    let history_rows = state
        .mongo
        .find_many(
            PLAY_DAILY_COLLECTION,
            doc! { "_id": { "$gte": cutoff, "$lt": &date_str } },
            MongoFindOptions {
                sort: Some(doc! { "_id": -1 }),
                limit: Some(RECENT_HISTORY_LIMIT),
                ..Default::default()
            },
        )
        .await
        .map_err(|_| internal_error())?;
    let history: Vec<PlayDailyRecord> =
        history_rows.iter().filter_map(parse_daily_record).collect();

    let targets = select_daily_targets(date, pool, &history).ok_or_else(|| {
        ProblemError::new(
            503,
            "PLAY_POOL_UNAVAILABLE",
            "The curated play pool does not contain enough eligible games for today's puzzle.",
        )
    })?;
    let puzzle_number = puzzle_number_for_date(date).unwrap_or(1);
    let now_bson = bson::DateTime::from_chrono((state.now)());
    let new_doc = doc! {
        "_id": &date_str,
        "date": &date_str,
        "puzzleNumber": puzzle_number as i64,
        "targets": {
            "classic": &targets.classic,
            "screenshot": &targets.screenshot,
            "emoji": &targets.emoji,
        },
        "stats": {
            "classic": { "solves": 0_i64, "failures": 0_i64, "totalGuesses": 0_i64 },
            "screenshot": { "solves": 0_i64, "failures": 0_i64, "totalGuesses": 0_i64 },
            "emoji": { "solves": 0_i64, "failures": 0_i64, "totalGuesses": 0_i64 },
        },
        "createdAt": now_bson,
        "updatedAt": now_bson,
    };

    if state
        .mongo
        .insert_one(PLAY_DAILY_COLLECTION, new_doc)
        .await
        .is_err()
    {
        // Another concurrent request may have inserted the record first.
        if let Some(existing) = state
            .mongo
            .find_one(PLAY_DAILY_COLLECTION, doc! { "_id": &date_str }, None)
            .await
            .map_err(|_| internal_error())?
            && let Some(parsed) = parse_daily_record(&existing)
        {
            return Ok(parsed);
        }
        return Err(internal_error());
    }

    let mut stats = BTreeMap::new();
    for mode in PlayMode::ALL {
        stats.insert(mode, PlayDailyModeCounters::default());
    }
    Ok(PlayDailyRecord {
        date: date_str,
        puzzle_number,
        targets,
        stats,
    })
}

fn progress_id(user_id: &str, date: &str, mode: PlayMode) -> String {
    format!("{user_id}:{date}:{}", mode.as_str())
}

async fn compute_and_persist_user_stats(
    state: &AppState,
    user_id: &str,
    persist: bool,
) -> Result<Value, ProblemError> {
    let rows = state
        .mongo
        .find_many(
            PLAY_PROGRESS_COLLECTION,
            doc! {
                "userId": user_id,
                "status": { "$in": ["won", "lost"] },
            },
            MongoFindOptions::default(),
        )
        .await
        .map_err(|_| internal_error())?;

    let mut by_mode: BTreeMap<PlayMode, Vec<(NaiveDate, bool, usize)>> = BTreeMap::new();
    for mode in PlayMode::ALL {
        by_mode.insert(mode, Vec::new());
    }

    for row in rows {
        let Some(mode) = row.get_str("mode").ok().and_then(PlayMode::parse) else {
            continue;
        };
        let Some(date_raw) = bson_opt_string(row.get("date")) else {
            continue;
        };
        let Ok(date) = NaiveDate::parse_from_str(&date_raw, "%Y-%m-%d") else {
            continue;
        };
        let won = row.get_str("status").ok() == Some("won");
        let attempts = bson_u64(row.get("attempts")).unwrap_or(0) as usize;
        if attempts > 0
            && let Some(list) = by_mode.get_mut(&mode)
        {
            list.push((date, won, attempts));
        }
    }

    let now_bson = bson::DateTime::from_chrono((state.now)());
    let mut set_doc = Document::new();
    set_doc.insert("userId", user_id);
    set_doc.insert("updatedAt", now_bson);
    let mut out = Map::new();

    for mode in PlayMode::ALL {
        let completions = by_mode.remove(&mode).unwrap_or_default();
        let stats = recompute_mode_stats(&completions);
        set_doc.insert(
            format!("modes.{}", mode.as_str()),
            mode_stats_to_bson(&stats),
        );
        out.insert(
            mode.as_str().to_string(),
            serde_json::to_value(stats).unwrap_or(Value::Null),
        );
    }

    if persist {
        // Best-effort denormalized snapshot update; reads derive directly from play_user_progress.
        let _ = state
            .mongo
            .update_one(
                PLAY_STATS_COLLECTION,
                doc! { "_id": user_id },
                doc! {
                    "$set": set_doc,
                    "$setOnInsert": { "createdAt": now_bson },
                },
                true,
            )
            .await;
    }

    Ok(Value::Object(out))
}

async fn increment_daily_community_stats(
    state: &AppState,
    date: &str,
    mode: PlayMode,
    won: bool,
    attempts: usize,
) {
    let prefix = format!("stats.{}", mode.as_str());
    let mut inc = Document::new();
    if won {
        inc.insert(format!("{prefix}.solves"), 1_i64);
    } else {
        inc.insert(format!("{prefix}.failures"), 1_i64);
    }
    inc.insert(format!("{prefix}.totalGuesses"), attempts as i64);
    let _ = state
        .mongo
        .update_one(
            PLAY_DAILY_COLLECTION,
            doc! { "_id": date },
            doc! {
                "$inc": inc,
                "$set": { "updatedAt": bson::DateTime::from_chrono((state.now)()) },
            },
            false,
        )
        .await;
}

fn conflict_from_existing_progress(existing: Option<&Document>, offer_id: &str) -> ProblemError {
    if let Some(doc) = existing {
        if doc.get_str("status").ok() != Some("playing") {
            return ProblemError::new(
                409,
                "ROUND_COMPLETED",
                "This round has already been completed.",
            );
        }
        if bson_string_vec(doc.get("guesses"))
            .iter()
            .any(|id| id == offer_id)
        {
            return ProblemError::new(
                409,
                "DUPLICATE_GUESS",
                "This offer has already been guessed in the current round.",
            );
        }
    }
    ProblemError::new(
        409,
        "CONCURRENT_GUESS",
        "Another guess was submitted concurrently; refresh and retry.",
    )
}

async fn read_json_body(request: Request) -> Result<Value, ProblemError> {
    require_json_content_type(
        request
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
    )?;
    let bytes = to_bytes(request.into_body(), MAX_BODY_BYTES)
        .await
        .map_err(|_| {
            bad_request(
                "INVALID_BODY",
                "Request body is missing or too large.",
                None,
            )
        })?;
    serde_json::from_slice(&bytes)
        .map_err(|_| bad_request("INVALID_JSON", "Request body must be valid JSON.", None))
}

async fn get_pool(State(state): State<AppState>, request: Request) -> Response {
    let uri = request.uri().clone();
    let method = request.method().clone();
    let req_id = request_id(&request);

    let result = async {
        parse_strict_query_uri(&uri, &[])?;
        let key = v1_cache_key("play.pool", &BTreeMap::new());
        if let Some(cached) = v1_cache_get(state.cache.as_ref(), &key).await {
            let count = cached["items"].as_array().map_or(0, Vec::len);
            return Ok((cached, json!({ "count": count })));
        }

        let pool = load_enabled_pool(&state).await?;
        let items: Vec<Value> = pool
            .iter()
            .map(|entry| serde_json::to_value(entry.summary_item()).unwrap_or(Value::Null))
            .collect();
        let count = items.len();
        let payload = json!({ "items": items });
        v1_cache_set(state.cache.as_ref(), &key, &payload, POOL_CACHE_TTL).await;
        Ok::<_, ProblemError>((payload, json!({ "count": count })))
    }
    .await;

    finish(&method, &uri, &req_id, result, false)
}

async fn get_daily(State(state): State<AppState>, request: Request) -> Response {
    let uri = request.uri().clone();
    let method = request.method().clone();
    let req_id = request_id(&request);
    let headers = request.headers().clone();

    let result = async {
        let query = parse_strict_query_uri(&uri, &["date"])?;
        let date = resolve_date_param(&state, query.get("date").map(String::as_str))?;
        let pool = load_enabled_pool(&state).await?;
        let mut by_id: HashMap<String, PlayPoolEntry> = pool
            .iter()
            .cloned()
            .map(|e| (e.offer_id.clone(), e))
            .collect();
        let daily = load_or_create_daily(&state, date, &pool).await?;
        let target_ids: Vec<String> = PlayMode::ALL
            .into_iter()
            .map(|m| daily.targets.get(m).to_string())
            .collect();
        extend_pool_map_for_ids(&state, &mut by_id, &target_ids).await?;
        let user_id = resolve_optional_user_id(&state, &headers).await;

        let mut modes_json = Map::new();
        for mode in PlayMode::ALL {
            let target_id = daily.targets.get(mode);
            let target = by_id.get(target_id).ok_or_else(internal_error)?;
            let community = daily
                .stats
                .get(&mode)
                .cloned()
                .unwrap_or_default()
                .to_json();

            let (clues, progress) = if let Some(uid) = user_id.as_deref() {
                let pid = progress_id(uid, &daily.date, mode);
                let doc = state
                    .mongo
                    .find_one(PLAY_PROGRESS_COLLECTION, doc! { "_id": pid }, None)
                    .await
                    .map_err(|_| internal_error())?;
                let guess_ids = doc
                    .as_ref()
                    .map(|d| bson_string_vec(d.get("guesses")))
                    .unwrap_or_default();
                extend_pool_map_for_ids(&state, &mut by_id, &guess_ids).await?;
                let guess_entries: Vec<&PlayPoolEntry> = guess_ids
                    .iter()
                    .filter_map(|id| by_id.get(id.as_str()))
                    .collect();
                let target = by_id.get(target_id).ok_or_else(internal_error)?;
                let eval = evaluate_guess_history(mode, target, &guess_entries);
                let clues = if mode == PlayMode::Screenshot {
                    build_screenshot_clues_with_tokens(
                        &daily.date,
                        target,
                        eval.wrong_guesses,
                        eval.status != "playing",
                        artwork_signing_secret(&state)?,
                    )
                } else {
                    eval.clues
                };
                (
                    clues,
                    Some(json!({
                        "status": eval.status,
                        "attempts": eval.attempts,
                        "maxGuesses": eval.max_guesses,
                        "guesses": eval.guesses,
                        "reveal": eval.reveal,
                    })),
                )
            } else {
                let clues = if mode == PlayMode::Screenshot {
                    build_screenshot_clues_with_tokens(
                        &daily.date,
                        target,
                        0,
                        false,
                        artwork_signing_secret(&state)?,
                    )
                } else {
                    build_mode_clues(mode, target, 0)
                };
                (clues, None)
            };

            modes_json.insert(
                mode.as_str().to_string(),
                json!({
                    "maxGuesses": mode.max_guesses(),
                    "clues": clues,
                    "community": community,
                    "progress": progress,
                }),
            );
        }

        let stats = if let Some(uid) = user_id.as_deref() {
            compute_and_persist_user_stats(&state, uid, false).await?
        } else {
            Value::Null
        };

        let payload = json!({
            "date": daily.date,
            "puzzleNumber": daily.puzzle_number,
            "epochDate": format!("{PLAY_EPOCH_YEAR:04}-{PLAY_EPOCH_MONTH:02}-{PLAY_EPOCH_DAY:02}"),
            "nextResetAt": next_reset_at(date),
            "authenticated": user_id.is_some(),
            "modes": Value::Object(modes_json),
            "stats": stats,
        });
        Ok::<_, ProblemError>((payload, json!({ "date": daily.date })))
    }
    .await;

    finish(&method, &uri, &req_id, result, true)
}

async fn submit_guess(State(state): State<AppState>, request: Request) -> Response {
    let uri = request.uri().clone();
    let method = request.method().clone();
    let req_id = request_id(&request);
    let headers = request.headers().clone();

    let result = async {
        parse_strict_query_uri(&uri, &[])?;
        let user_id = resolve_optional_user_id(&state, &headers).await;
        let body = read_json_body(request).await?;

        let mode_raw = body
            .get("mode")
            .and_then(Value::as_str)
            .ok_or_else(|| bad_request("INVALID_MODE", "The `mode` field is required.", None))?;
        let mode = PlayMode::parse(mode_raw).ok_or_else(|| {
            bad_request(
                "INVALID_MODE",
                "The `mode` field must be one of: classic, screenshot, emoji.",
                None,
            )
        })?;
        let offer_id = body
            .get("offerId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| bad_request("INVALID_GUESS", "The `offerId` field is required.", None))?
            .to_string();
        let date = resolve_date_param(&state, extract_optional_date_field(&body)?)?;

        let pool = load_enabled_pool(&state).await?;
        let enabled_by_id: HashSet<&str> = pool.iter().map(|e| e.offer_id.as_str()).collect();
        if !enabled_by_id.contains(offer_id.as_str()) {
            return Err(bad_request(
                "INVALID_GUESS",
                "The specified `offerId` is not in the active play pool.",
                None,
            ));
        }
        let mut by_id: HashMap<String, PlayPoolEntry> = pool
            .iter()
            .cloned()
            .map(|e| (e.offer_id.clone(), e))
            .collect();

        let daily = load_or_create_daily(&state, date, &pool).await?;
        let target_id = daily.targets.get(mode).to_string();
        extend_pool_map_for_ids(&state, &mut by_id, std::slice::from_ref(&target_id)).await?;
        if !by_id.contains_key(target_id.as_str()) {
            return Err(internal_error());
        }

        let (had_existing, prior_attempts, mut prior_ids): (bool, usize, Vec<String>) =
            if let Some(uid) = user_id.as_deref() {
                let pid = progress_id(uid, &daily.date, mode);
                let existing = state
                    .mongo
                    .find_one(PLAY_PROGRESS_COLLECTION, doc! { "_id": pid }, None)
                    .await
                    .map_err(|_| internal_error())?;
                if let Some(doc) = existing.as_ref() {
                    let ids = bson_string_vec(doc.get("guesses"));
                    let attempts = bson_u64(doc.get("attempts"))
                        .map(|n| n as usize)
                        .unwrap_or(ids.len());
                    (true, attempts, ids)
                } else {
                    (false, 0, Vec::new())
                }
            } else if let Some(arr) = body.get("previousGuesses") {
                let items = arr.as_array().ok_or_else(|| {
                    bad_request(
                        "INVALID_PREVIOUS_GUESSES",
                        "The `previousGuesses` field must be an array of offer IDs.",
                        None,
                    )
                })?;
                let mut ids = Vec::with_capacity(items.len());
                let mut seen = HashSet::new();
                for item in items {
                    let id = item.as_str().map(str::trim).ok_or_else(|| {
                        bad_request(
                            "INVALID_PREVIOUS_GUESSES",
                            "Each entry in `previousGuesses` must be a string offer ID.",
                            None,
                        )
                    })?;
                    if !enabled_by_id.contains(id) {
                        return Err(bad_request(
                            "INVALID_PREVIOUS_GUESSES",
                            "All `previousGuesses` entries must be in the active play pool.",
                            None,
                        ));
                    }
                    if seen.insert(id.to_string()) {
                        ids.push(id.to_string());
                    }
                }
                (false, 0, ids)
            } else {
                (false, 0, Vec::new())
            };

        extend_pool_map_for_ids(&state, &mut by_id, &prior_ids).await?;
        let target = by_id.get(target_id.as_str()).ok_or_else(internal_error)?;

        let prior_entries: Vec<&PlayPoolEntry> = prior_ids
            .iter()
            .filter_map(|id| by_id.get(id.as_str()))
            .collect();
        let prior_eval = evaluate_guess_history(mode, target, &prior_entries);
        if prior_eval.status != "playing" {
            return Err(ProblemError::new(
                409,
                "ROUND_COMPLETED",
                "This round has already been completed.",
            ));
        }
        if prior_ids.iter().any(|id| id == &offer_id) {
            return Err(ProblemError::new(
                409,
                "DUPLICATE_GUESS",
                "This offer has already been guessed in the current round.",
            ));
        }

        let submitted_offer_id = offer_id.clone();
        prior_ids.push(offer_id);
        let all_entries: Vec<&PlayPoolEntry> = prior_ids
            .iter()
            .filter_map(|id| by_id.get(id.as_str()))
            .collect();
        let eval = evaluate_guess_history(mode, target, &all_entries);
        let completed_now = eval.status != "playing";
        let won = eval.status == "won";

        let stats_json = if let Some(uid) = user_id.as_deref() {
            let pid = progress_id(uid, &daily.date, mode);
            let now_bson = bson::DateTime::from_chrono((state.now)());
            let mut set_doc = doc! {
                "userId": uid,
                "date": &daily.date,
                "mode": mode.as_str(),
                "guesses": &prior_ids,
                "status": eval.status,
                "attempts": eval.attempts as i64,
                "updatedAt": now_bson,
            };
            if completed_now {
                set_doc.insert("completedAt", now_bson);
            }

            let transitioned = if !had_existing {
                let mut new_doc = set_doc;
                new_doc.insert("_id", &pid);
                new_doc.insert("createdAt", now_bson);
                state
                    .mongo
                    .insert_one(PLAY_PROGRESS_COLLECTION, new_doc)
                    .await
                    .is_ok()
            } else {
                let filter = doc! {
                    "_id": &pid,
                    "status": "playing",
                    "attempts": prior_attempts as i64,
                };
                let modified = state
                    .mongo
                    .update_one(
                        PLAY_PROGRESS_COLLECTION,
                        filter,
                        doc! { "$set": set_doc },
                        false,
                    )
                    .await
                    .map_err(|_| internal_error())?;
                modified == 1
            };

            if !transitioned {
                let latest = state
                    .mongo
                    .find_one(PLAY_PROGRESS_COLLECTION, doc! { "_id": &pid }, None)
                    .await
                    .map_err(|_| internal_error())?;
                return Err(conflict_from_existing_progress(
                    latest.as_ref(),
                    &submitted_offer_id,
                ));
            }

            if completed_now {
                increment_daily_community_stats(&state, &daily.date, mode, won, eval.attempts)
                    .await;
                compute_and_persist_user_stats(&state, uid, true).await?
            } else {
                Value::Null
            }
        } else {
            // Guest requests are stateless and unpersisted, so they never mutate community counters.
            Value::Null
        };

        let latest_guess = eval.guesses.last().cloned().unwrap_or(Value::Null);
        let clues = if mode == PlayMode::Screenshot {
            build_screenshot_clues_with_tokens(
                &daily.date,
                target,
                eval.wrong_guesses,
                completed_now,
                artwork_signing_secret(&state)?,
            )
        } else {
            eval.clues
        };
        let payload = json!({
            "mode": mode.as_str(),
            "date": daily.date,
            "puzzleNumber": daily.puzzle_number,
            "status": eval.status,
            "attempts": eval.attempts,
            "maxGuesses": eval.max_guesses,
            "guess": latest_guess,
            "guesses": eval.guesses,
            "clues": clues,
            "reveal": eval.reveal,
            "stats": stats_json,
        });
        Ok::<_, ProblemError>((
            payload,
            json!({ "mode": mode.as_str(), "date": daily.date }),
        ))
    }
    .await;

    finish(&method, &uri, &req_id, result, true)
}

async fn get_stats(State(state): State<AppState>, request: Request) -> Response {
    let uri = request.uri().clone();
    let method = request.method().clone();
    let req_id = request_id(&request);
    let headers = request.headers().clone();

    let result = async {
        parse_strict_query_uri(&uri, &[])?;
        let user_id = require_user_id(resolve_optional_user_id(&state, &headers).await)?;
        let stats = compute_and_persist_user_stats(&state, &user_id, false).await?;
        let recent_docs = state
            .mongo
            .find_many(
                PLAY_PROGRESS_COLLECTION,
                doc! { "userId": &user_id },
                MongoFindOptions {
                    sort: Some(doc! { "date": -1, "mode": 1 }),
                    limit: Some(30),
                    ..Default::default()
                },
            )
            .await
            .map_err(|_| internal_error())?;
        let recent: Vec<Value> = recent_docs
            .iter()
            .map(|d| {
                json!({
                    "date": bson_opt_string(d.get("date")),
                    "mode": bson_opt_string(d.get("mode")),
                    "status": bson_opt_string(d.get("status")),
                    "attempts": bson_u64(d.get("attempts")).unwrap_or(0),
                })
            })
            .collect();

        Ok::<_, ProblemError>((
            json!({
                "userId": user_id,
                "stats": stats,
                "recent": recent,
            }),
            json!({ "count": recent.len() }),
        ))
    }
    .await;

    finish(&method, &uri, &req_id, result, true)
}

async fn sync_progress(State(state): State<AppState>, request: Request) -> Response {
    let uri = request.uri().clone();
    let method = request.method().clone();
    let req_id = request_id(&request);
    let headers = request.headers().clone();

    let result = async {
        parse_strict_query_uri(&uri, &[])?;
        let user_id = require_user_id(resolve_optional_user_id(&state, &headers).await)?;
        let body = read_json_body(request).await?;
        let entries = body
            .get("entries")
            .and_then(Value::as_array)
            .ok_or_else(|| {
                bad_request(
                    "INVALID_SYNC",
                    "The `entries` field must be an array.",
                    None,
                )
            })?;
        if entries.len() > MAX_SYNC_ENTRIES {
            return Err(bad_request(
                "INVALID_SYNC",
                format!("At most {MAX_SYNC_ENTRIES} entries can be synced per request."),
                None,
            ));
        }

        let pool = load_enabled_pool(&state).await?;
        let enabled_by_id: HashSet<&str> = pool.iter().map(|e| e.offer_id.as_str()).collect();
        let mut by_id: HashMap<String, PlayPoolEntry> = pool
            .iter()
            .cloned()
            .map(|e| (e.offer_id.clone(), e))
            .collect();

        let mut synced = 0usize;
        let mut skipped = 0usize;
        let mut rejected = 0usize;
        let now_bson = bson::DateTime::from_chrono((state.now)());

        for entry in entries {
            let Some(date_raw) = entry.get("date").and_then(Value::as_str) else {
                rejected += 1;
                continue;
            };
            let Ok(date) = parse_play_date(Some(date_raw), today_utc(&state)) else {
                rejected += 1;
                continue;
            };
            let Some(mode) = entry
                .get("mode")
                .and_then(Value::as_str)
                .and_then(PlayMode::parse)
            else {
                rejected += 1;
                continue;
            };
            let Some(guess_arr) = entry.get("guesses").and_then(Value::as_array) else {
                rejected += 1;
                continue;
            };

            let date_str = date.format("%Y-%m-%d").to_string();
            let pid = progress_id(&user_id, &date_str, mode);
            let existing = state
                .mongo
                .find_one(PLAY_PROGRESS_COLLECTION, doc! { "_id": &pid }, None)
                .await
                .map_err(|_| internal_error())?;
            if existing.is_some() {
                skipped += 1;
                continue;
            }

            let mut seen = HashSet::new();
            let mut valid_ids = Vec::new();
            let mut valid = !guess_arr.is_empty();
            for item in guess_arr {
                let Some(id) = item.as_str().map(str::trim) else {
                    valid = false;
                    break;
                };
                if !enabled_by_id.contains(id) {
                    valid = false;
                    break;
                }
                if seen.insert(id.to_string()) {
                    valid_ids.push(id.to_string());
                }
            }
            if !valid || valid_ids.is_empty() {
                rejected += 1;
                continue;
            }

            let daily = load_or_create_daily(&state, date, &pool).await?;
            let target_id = daily.targets.get(mode).to_string();
            extend_pool_map_for_ids(&state, &mut by_id, std::slice::from_ref(&target_id)).await?;
            let Some(target) = by_id.get(target_id.as_str()) else {
                rejected += 1;
                continue;
            };
            let guess_entries: Vec<&PlayPoolEntry> = valid_ids
                .iter()
                .filter_map(|id| by_id.get(id.as_str()))
                .collect();
            let eval = evaluate_guess_history(mode, target, &guess_entries);
            valid_ids.truncate(eval.attempts);

            let mut new_doc = doc! {
                "_id": &pid,
                "userId": &user_id,
                "date": &date_str,
                "mode": mode.as_str(),
                "guesses": &valid_ids,
                "status": eval.status,
                "attempts": eval.attempts as i64,
                "createdAt": now_bson,
                "updatedAt": now_bson,
            };
            if eval.status != "playing" {
                new_doc.insert("completedAt", now_bson);
            }
            if state
                .mongo
                .insert_one(PLAY_PROGRESS_COLLECTION, new_doc)
                .await
                .is_err()
            {
                // Another concurrent sync or live guess inserted this round first.
                skipped += 1;
                continue;
            }

            if eval.status != "playing" {
                increment_daily_community_stats(
                    &state,
                    &date_str,
                    mode,
                    eval.status == "won",
                    eval.attempts,
                )
                .await;
            }

            synced += 1;
        }

        let stats = compute_and_persist_user_stats(&state, &user_id, synced > 0).await?;

        Ok::<_, ProblemError>((
            json!({
                "synced": synced,
                "skipped": skipped,
                "rejected": rejected,
                "stats": stats,
            }),
            json!({ "synced": synced, "skipped": skipped, "rejected": rejected }),
        ))
    }
    .await;

    finish(&method, &uri, &req_id, result, true)
}

fn artwork_image_response(method: &Method, req_id: &str, bytes: Vec<u8>) -> Response {
    let mut headers = HeaderMap::new();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("image/webp"));
    headers.insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_static("inline; filename=\"artwork.webp\""),
    );
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, max-age=86400, immutable"),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    if !req_id.is_empty()
        && let Ok(val) = HeaderValue::from_str(req_id)
    {
        headers.insert("x-request-id", val);
    }
    let etag = format!("\"{}\"", hex::encode(Sha1::digest(&bytes)));
    if let Ok(etag_val) = HeaderValue::from_str(&etag) {
        headers.insert(header::ETAG, etag_val);
    }
    let body = if *method == Method::HEAD {
        Body::empty()
    } else {
        Body::from(bytes)
    };
    let mut response = Response::new(body);
    *response.status_mut() = StatusCode::OK;
    *response.headers_mut() = headers;
    response
}

async fn get_artwork_image(State(state): State<AppState>, request: Request) -> Response {
    let uri = request.uri().clone();
    let method = request.method().clone();
    let req_id = request_id(&request);

    let result = async {
        let query = parse_strict_query_uri(&uri, &["t"])?;
        let token = query
            .get("t")
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                bad_request(
                    "INVALID_IMAGE_TOKEN",
                    "The `t` artwork token query parameter is required.",
                    None,
                )
            })?;
        let secret = artwork_signing_secret(&state)?;
        let (date, stage) = verify_artwork_token(token, secret).ok_or_else(|| {
            bad_request(
                "INVALID_IMAGE_TOKEN",
                "The supplied artwork token is invalid or tampered.",
                None,
            )
        })?;

        let cache_key = format!("play:artwork:v1:{date}:{stage}");
        if let Ok(Some(cached)) = state.cache.get(&cache_key).await
            && let Some(bytes) = decode_cached_image_bytes(&cached)
        {
            return Ok(artwork_image_response(&method, &req_id, bytes));
        }

        let daily_doc = state
            .mongo
            .find_one(PLAY_DAILY_COLLECTION, doc! { "_id": &date }, None)
            .await
            .map_err(|_| internal_error())?
            .ok_or_else(|| not_found("PLAY_IMAGE_NOT_FOUND", "No puzzle exists for this token."))?;
        let daily = parse_daily_record(&daily_doc).ok_or_else(internal_error)?;
        let target_id = daily.targets.screenshot;
        let pool_doc = state
            .mongo
            .find_one(PLAY_POOL_COLLECTION, doc! { "_id": &target_id }, None)
            .await
            .map_err(|_| internal_error())?
            .ok_or_else(|| {
                not_found(
                    "PLAY_IMAGE_NOT_FOUND",
                    "The artwork for this puzzle is unavailable.",
                )
            })?;
        let entry = parse_pool_entry(&pool_doc).ok_or_else(internal_error)?;
        let source_url = entry.artwork_url().ok_or_else(|| {
            not_found(
                "PLAY_IMAGE_NOT_FOUND",
                "The artwork for this puzzle is unavailable.",
            )
        })?;
        let crop = compute_artwork_crop(&date, &entry.offer_id, stage);
        let html_with = render_artwork_crop_html(Some(source_url), &crop);
        let bytes = state
            .og
            .render_required_cover_image(
                &html_with,
                source_url,
                PLAY_ARTWORK_WIDTH,
                PLAY_ARTWORK_HEIGHT,
                OgImageFormat::Webp,
            )
            .await
            .map_err(|_| {
                ProblemError::new(
                    503,
                    "PLAY_ARTWORK_UNAVAILABLE",
                    "Could not load artwork image from upstream CDN.",
                )
            })?;
        let _ = state
            .cache
            .set(
                &cache_key,
                &encode_cached_image_bytes(&bytes),
                ARTWORK_CACHE_TTL,
            )
            .await;

        Ok::<_, ProblemError>(artwork_image_response(&method, &req_id, bytes))
    }
    .await;

    match result {
        Ok(response) => response,
        Err(error) => no_store(problem_response(&error, uri.path(), Some(&req_id))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::ApiConfig;
    use crate::test_support::test_app_state;
    use async_trait::async_trait;
    use axum::{Router, body::Body, http::StatusCode};
    use chrono::{TimeZone, Utc};
    use egdata_core::error::CoreError;
    use egdata_core::ports::{
        MongoStorePort, ResponseCachePort, SessionVerifierPort, VerifiedSession,
    };
    use http_body_util::BodyExt;
    use std::sync::{Arc, Mutex};
    use tower::ServiceExt;

    async fn read_response(response: Response) -> (StatusCode, HeaderMap, Value) {
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, headers, body)
    }

    #[derive(Default)]
    struct MockPlayMongo {
        cols: Mutex<HashMap<String, Vec<Document>>>,
        progress_read_barrier: Mutex<Option<(Arc<tokio::sync::Barrier>, usize)>>,
    }

    impl MockPlayMongo {
        fn with_pool(docs: Vec<Document>) -> Self {
            let mut cols = HashMap::new();
            cols.insert(PLAY_POOL_COLLECTION.to_string(), docs);
            Self {
                cols: Mutex::new(cols),
                progress_read_barrier: Mutex::new(None),
            }
        }

        fn arm_progress_barrier(&self, barrier: Arc<tokio::sync::Barrier>) {
            *self.progress_read_barrier.lock().unwrap() = Some((barrier, 2));
        }
    }

    fn doc_matches(doc: &Document, filter: &Document) -> bool {
        for (k, v) in filter {
            if let Some(ops) = v.as_document() {
                for (op, expected) in ops {
                    match op.as_str() {
                        "$in" => {
                            let matched = expected
                                .as_array()
                                .is_some_and(|arr| arr.iter().any(|item| doc.get(k) == Some(item)));
                            if !matched {
                                return false;
                            }
                        }
                        "$gte" => {
                            let ok = match (doc.get_str(k).ok(), expected.as_str()) {
                                (Some(a), Some(b)) => a >= b,
                                _ => false,
                            };
                            if !ok {
                                return false;
                            }
                        }
                        "$lt" => {
                            let ok = match (doc.get_str(k).ok(), expected.as_str()) {
                                (Some(a), Some(b)) => a < b,
                                _ => false,
                            };
                            if !ok {
                                return false;
                            }
                        }
                        _ => {}
                    }
                }
            } else if doc.get(k) != Some(v) {
                return false;
            }
        }
        true
    }

    fn set_nested(doc: &mut Document, path: &str, value: Bson) {
        let parts: Vec<&str> = path.split('.').collect();
        if parts.len() == 1 {
            doc.insert(parts[0], value);
            return;
        }
        let head = parts[0];
        let rest = parts[1..].join(".");
        let mut child = doc
            .get_document(head)
            .cloned()
            .unwrap_or_else(|_| Document::new());
        set_nested(&mut child, &rest, value);
        doc.insert(head, child);
    }

    fn inc_nested(doc: &mut Document, path: &str, delta: i64) {
        let parts: Vec<&str> = path.split('.').collect();
        if parts.len() == 1 {
            let cur = bson_i64(doc.get(parts[0])).unwrap_or(0);
            doc.insert(parts[0], Bson::Int64(cur + delta));
            return;
        }
        let head = parts[0];
        let rest = parts[1..].join(".");
        let mut child = doc
            .get_document(head)
            .cloned()
            .unwrap_or_else(|_| Document::new());
        inc_nested(&mut child, &rest, delta);
        doc.insert(head, child);
    }

    #[async_trait]
    impl MongoStorePort for MockPlayMongo {
        async fn find_one(
            &self,
            collection: &str,
            filter: Document,
            _projection: Option<Document>,
        ) -> Result<Option<Document>, CoreError> {
            let found = {
                let cols = self.cols.lock().unwrap();
                cols.get(collection)
                    .and_then(|rows| rows.iter().find(|d| doc_matches(d, &filter)).cloned())
            };
            if collection == PLAY_PROGRESS_COLLECTION {
                let barrier = {
                    let mut guard = self.progress_read_barrier.lock().unwrap();
                    match guard.as_mut() {
                        Some((b, remaining)) if *remaining > 1 => {
                            *remaining -= 1;
                            Some(b.clone())
                        }
                        Some(_) => guard.take().map(|(b, _)| b),
                        None => None,
                    }
                };
                if let Some(b) = barrier {
                    b.wait().await;
                }
            }
            Ok(found)
        }

        async fn find_many(
            &self,
            collection: &str,
            filter: Document,
            options: MongoFindOptions,
        ) -> Result<Vec<Document>, CoreError> {
            let cols = self.cols.lock().unwrap();
            let mut rows: Vec<Document> = cols
                .get(collection)
                .map(|list| {
                    list.iter()
                        .filter(|d| doc_matches(d, &filter))
                        .cloned()
                        .collect()
                })
                .unwrap_or_default();
            if let Some(limit) = options.limit {
                rows.truncate(limit as usize);
            }
            Ok(rows)
        }

        async fn aggregate(&self, _: &str, _: Vec<Document>) -> Result<Vec<Document>, CoreError> {
            Ok(vec![])
        }

        async fn count_documents(&self, _: &str, _: Document) -> Result<u64, CoreError> {
            Ok(0)
        }

        async fn distinct(&self, _: &str, _: &str, _: Document) -> Result<Vec<Bson>, CoreError> {
            Ok(vec![])
        }

        async fn insert_one(&self, collection: &str, doc: Document) -> Result<(), CoreError> {
            let mut cols = self.cols.lock().unwrap();
            let rows = cols.entry(collection.to_string()).or_default();
            if let Some(id) = doc.get("_id")
                && rows.iter().any(|r| r.get("_id") == Some(id))
            {
                return Err(CoreError::Internal("duplicate key".into()));
            }
            rows.push(doc);
            Ok(())
        }

        async fn update_one(
            &self,
            collection: &str,
            filter: Document,
            update: Document,
            upsert: bool,
        ) -> Result<u64, CoreError> {
            let mut cols = self.cols.lock().unwrap();
            let rows = cols.entry(collection.to_string()).or_default();
            let idx = rows.iter().position(|d| doc_matches(d, &filter));
            let target = if let Some(i) = idx {
                &mut rows[i]
            } else if upsert {
                let mut doc = Document::new();
                for (k, v) in &filter {
                    if v.as_document().is_none() {
                        doc.insert(k.clone(), v.clone());
                    }
                }
                if let Ok(ins) = update.get_document("$setOnInsert") {
                    for (k, v) in ins {
                        doc.insert(k.clone(), v.clone());
                    }
                }
                rows.push(doc);
                rows.last_mut().unwrap()
            } else {
                return Ok(0);
            };
            if let Ok(set_doc) = update.get_document("$set") {
                for (k, v) in set_doc {
                    set_nested(target, k, v.clone());
                }
            }
            if let Ok(inc_doc) = update.get_document("$inc") {
                for (k, v) in inc_doc {
                    if let Some(delta) = bson_i64(Some(v)) {
                        inc_nested(target, k, delta);
                    }
                }
            }
            Ok(1)
        }

        async fn delete_one(&self, _: &str, _: Document) -> Result<u64, CoreError> {
            Ok(0)
        }

        async fn ping(&self) -> Result<bool, CoreError> {
            Ok(true)
        }
    }

    struct MockSessionVerifier;

    #[async_trait]
    impl SessionVerifierPort for MockSessionVerifier {
        async fn verify_token(&self, token: &str) -> Result<Option<VerifiedSession>, CoreError> {
            // Mirror BetterAuthVerifier: requires a named session cookie header.
            if token.contains("better-auth.session_token=good-session") {
                Ok(Some(VerifiedSession {
                    subject: "user-1".into(),
                    claims: BTreeMap::new(),
                }))
            } else {
                Ok(None)
            }
        }
    }

    fn pool_doc(id: &str, title: &str, launcher: Option<&str>) -> Document {
        let sol = if let Some(name) = launcher {
            doc! { "kind": "launcher", "bytes": Bson::Null, "launcher": name }
        } else {
            doc! { "kind": "size", "bytes": 50_000_000_000_i64, "launcher": Bson::Null }
        };
        doc! {
            "_id": id,
            "offerId": id,
            "namespace": format!("ns-{id}"),
            "title": title,
            "slug": id,
            "thumbnail": format!("https://cdn.example/{id}.jpg"),
            "keyImage": format!("https://cdn.example/{id}-wide.jpg"),
            "rankScore": 1000_i64,
            "enabled": true,
            "genres": ["Action", "RPG"],
            "publisher": "Epic",
            "developer": "Studio",
            "releaseYear": 2023_i32,
            "basePriceUsdCents": 5999_i64,
            "everFree": true,
            "sizeOrLauncher": sol,
            "engine": "Unreal",
            "techHighlights": ["EOS"],
            "screenshots": ["https://s/1.jpg", "https://s/2.jpg", "https://s/3.jpg"],
            "emojis": ["🚂", "🦉", "🧪", "🧹", "⚡"],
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
        async fn set(&self, key: &str, value: &str, _ttl: u64) -> Result<(), CoreError> {
            self.entries
                .lock()
                .unwrap()
                .insert(key.to_string(), value.to_string());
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

    fn test_app(mongo: Arc<MockPlayMongo>) -> (Router, AppState) {
        let mut state = test_app_state(ApiConfig::default());
        state.mongo = mongo;
        state.cache = Arc::new(MockCache::default());
        state.session_verifier = Arc::new(MockSessionVerifier);
        state.now = || Utc.with_ymd_and_hms(2026, 12, 27, 12, 0, 0).unwrap();
        let app = crate::router(&state).with_state(state.clone());
        (app, state)
    }

    fn req(method: &str, path: &str) -> axum::http::request::Builder {
        Request::builder()
            .method(method)
            .uri(path)
            .header("x-egdata-key-id", "key_test1234")
            .header("x-egdata-key-tier", "free")
            .header("x-request-id", "req_play_test")
    }

    #[tokio::test]
    async fn pool_daily_guess_stats_and_sync_flow() {
        let docs = vec![
            pool_doc("g1", "Game 1", None),
            pool_doc("g2", "Game 2", None),
            pool_doc("g3", "Game 3", Some("EA App")),
            pool_doc("g4", "Game 4", None),
        ];
        let mongo = Arc::new(MockPlayMongo::with_pool(docs));
        let (app, state) = test_app(mongo.clone());

        // 1. GET /v1/play/pool (miss -> cache hit)
        let (status, _, body) = read_response(
            app.clone()
                .oneshot(req("GET", "/v1/play/pool").body(Body::empty()).unwrap())
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["data"]["items"].as_array().unwrap().len(), 4);
        assert!(body["data"]["items"][0].get("genres").is_none());

        let (hit_status, _, hit_body) = read_response(
            app.clone()
                .oneshot(req("GET", "/v1/play/pool").body(Body::empty()).unwrap())
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(hit_status, StatusCode::OK);
        assert_eq!(hit_body["data"]["items"].as_array().unwrap().len(), 4);

        // 2. Reject invalid dates on daily
        let (bad_date_status, _, _) = read_response(
            app.clone()
                .oneshot(
                    req("GET", "/v1/play/daily?date=2026-12-20")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(bad_date_status, StatusCode::BAD_REQUEST);

        // 3. GET /v1/play/daily as guest materializes daily doc and hides targets
        let (daily_status, daily_headers, daily_body) = read_response(
            app.clone()
                .oneshot(req("GET", "/v1/play/daily").body(Body::empty()).unwrap())
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(daily_status, StatusCode::OK);
        assert_eq!(daily_headers["cache-control"], "private, no-store");
        assert_eq!(daily_body["data"]["date"], "2026-12-27");
        assert_eq!(daily_body["data"]["puzzleNumber"], 2);
        assert_eq!(daily_body["data"]["authenticated"], false);
        assert!(daily_body["data"].get("targets").is_none());
        assert_eq!(
            daily_body["data"]["modes"]["screenshot"]["clues"]["imageTokens"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            daily_body["data"]["modes"]["screenshot"]["clues"]["screenshots"]
                .as_array()
                .unwrap()
                .len(),
            0
        );
        assert_eq!(
            daily_body["data"]["modes"]["screenshot"]["clues"]["isFullReveal"],
            false
        );
        assert_eq!(
            daily_body["data"]["modes"]["screenshot"]["clues"]["zoomPercent"],
            22
        );
        let shot_clues_str = daily_body["data"]["modes"]["screenshot"]["clues"].to_string();
        assert!(!shot_clues_str.contains("cdn.example"));
        assert!(!shot_clues_str.contains("https://s/"));
        let classic_clues = &daily_body["data"]["modes"]["classic"]["clues"];
        assert!(classic_clues.get("developer").is_none());
        assert!(classic_clues["techHint"].is_null());
        assert!(classic_clues["emojiHint"].is_null());
        assert_eq!(
            daily_body["data"]["modes"]["emoji"]["clues"]["emojis"]
                .as_array()
                .unwrap()
                .len(),
            2
        );

        let daily_doc = mongo
            .find_one(PLAY_DAILY_COLLECTION, doc! { "_id": "2026-12-27" }, None)
            .await
            .unwrap()
            .unwrap();
        let classic_target = daily_doc
            .get_document("targets")
            .unwrap()
            .get_str("classic")
            .unwrap()
            .to_string();
        let wrong_id = ["g1", "g2", "g3", "g4"]
            .into_iter()
            .find(|id| *id != classic_target)
            .unwrap()
            .to_string();

        // 4. Guest guess (wrong -> win with previousGuesses)
        let (g_wrong_status, _, g_wrong_body) = read_response(
            app.clone()
                .oneshot(
                    req("POST", "/v1/play/guess")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(
                            json!({ "mode": "classic", "offerId": wrong_id }).to_string(),
                        ))
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(g_wrong_status, StatusCode::OK);
        assert_eq!(g_wrong_body["data"]["status"], "playing");
        assert!(g_wrong_body["data"]["reveal"].is_null());

        let (g_win_status, _, g_win_body) = read_response(
            app.clone()
                .oneshot(
                    req("POST", "/v1/play/guess")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(
                            json!({
                                "mode": "classic",
                                "offerId": classic_target,
                                "previousGuesses": [wrong_id]
                            })
                            .to_string(),
                        ))
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(g_win_status, StatusCode::OK);
        assert_eq!(g_win_body["data"]["status"], "won");
        assert_eq!(g_win_body["data"]["attempts"], 2);
        assert_eq!(g_win_body["data"]["reveal"]["offerId"], classic_target);

        // 5. Invalid guess & bad mode return 400
        let (bad_guess, _, _) = read_response(
            app.clone()
                .oneshot(
                    req("POST", "/v1/play/guess")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(
                            json!({ "mode": "classic", "offerId": "nope" }).to_string(),
                        ))
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(bad_guess, StatusCode::BAD_REQUEST);

        // 6. Authenticated guess persists progress + updates streak stats + blocks duplicates & replay
        let (auth_wrong, _, _) = read_response(
            app.clone()
                .oneshot(
                    req("POST", "/v1/play/guess")
                        .header(header::CONTENT_TYPE, "application/json")
                        .header(header::COOKIE, "better-auth.session_token=good-session")
                        .body(Body::from(
                            json!({ "mode": "classic", "offerId": wrong_id }).to_string(),
                        ))
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(auth_wrong, StatusCode::OK);

        // Authenticate via gateway-safe X-Play-Session header (raw token wrapped automatically).
        let (dup_status, _, dup_body) = read_response(
            app.clone()
                .oneshot(
                    req("POST", "/v1/play/guess")
                        .header(header::CONTENT_TYPE, "application/json")
                        .header(PLAY_SESSION_HEADER, "good-session")
                        .body(Body::from(
                            json!({ "mode": "classic", "offerId": wrong_id }).to_string(),
                        ))
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(dup_status, StatusCode::CONFLICT);
        assert_eq!(dup_body["code"], "DUPLICATE_GUESS");

        // Non-string date field returns 400 INVALID_DATE instead of defaulting to today.
        let (bad_type_date, _, bad_type_body) = read_response(
            app.clone()
                .oneshot(
                    req("POST", "/v1/play/guess")
                        .header(header::CONTENT_TYPE, "application/json")
                        .header(PLAY_SESSION_HEADER, "good-session")
                        .body(Body::from(
                            json!({ "mode": "classic", "offerId": wrong_id, "date": 123 })
                                .to_string(),
                        ))
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(bad_type_date, StatusCode::BAD_REQUEST);
        assert_eq!(bad_type_body["code"], "INVALID_DATE");

        // Raw Authorization: Bearer token is intentionally not treated as a Better Auth cookie.
        let (bearer_stats, _, _) = read_response(
            app.clone()
                .oneshot(
                    req("GET", "/v1/play/stats")
                        .header(header::AUTHORIZATION, "Bearer good-session")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(bearer_stats, StatusCode::UNAUTHORIZED);

        let (auth_win, _, auth_win_body) = read_response(
            app.clone()
                .oneshot(
                    req("POST", "/v1/play/guess")
                        .header(header::CONTENT_TYPE, "application/json")
                        .header(header::COOKIE, "better-auth.session_token=good-session")
                        .body(Body::from(
                            json!({ "mode": "classic", "offerId": classic_target }).to_string(),
                        ))
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(auth_win, StatusCode::OK);
        assert_eq!(auth_win_body["data"]["status"], "won");
        assert_eq!(auth_win_body["data"]["stats"]["classic"]["won"], 1);
        assert_eq!(
            auth_win_body["data"]["stats"]["classic"]["currentStreak"],
            1
        );

        let (completed_status, _, _) = read_response(
            app.clone()
                .oneshot(
                    req("POST", "/v1/play/guess")
                        .header(header::CONTENT_TYPE, "application/json")
                        .header(header::COOKIE, "better-auth.session_token=good-session")
                        .body(Body::from(
                            json!({ "mode": "classic", "offerId": classic_target }).to_string(),
                        ))
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(completed_status, StatusCode::CONFLICT);

        // 7. Stats requires auth
        let (unauth_stats, _, _) = read_response(
            app.clone()
                .oneshot(req("GET", "/v1/play/stats").body(Body::empty()).unwrap())
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(unauth_stats, StatusCode::UNAUTHORIZED);

        let (auth_stats, _, auth_stats_body) = read_response(
            app.clone()
                .oneshot(
                    req("GET", "/v1/play/stats")
                        .header(header::COOKIE, "better-auth.session_token=good-session")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(auth_stats, StatusCode::OK);
        assert_eq!(auth_stats_body["data"]["stats"]["classic"]["played"], 1);

        // 8. Sync requires auth, skips existing, syncs yesterday, rejects bad entry, recomputes streak=2
        let (unauth_sync, _, _) = read_response(
            app.clone()
                .oneshot(
                    req("POST", "/v1/play/sync")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(json!({ "entries": [] }).to_string()))
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(unauth_sync, StatusCode::UNAUTHORIZED);

        let d1 = NaiveDate::from_ymd_opt(2026, 12, 26).unwrap();
        let pool_entries = load_enabled_pool(&state).await.unwrap();
        let d1_rec = load_or_create_daily(&state, d1, &pool_entries)
            .await
            .unwrap();
        let (sync_status, _, sync_body) = read_response(
            app.clone()
                .oneshot(
                    req("POST", "/v1/play/sync")
                        .header(header::CONTENT_TYPE, "application/json")
                        .header(header::COOKIE, "better-auth.session_token=good-session")
                        .body(Body::from(
                            json!({
                                "entries": [
                                    { "date": "2026-12-27", "mode": "classic", "guesses": [classic_target] },
                                    { "date": "2026-12-26", "mode": "classic", "guesses": [d1_rec.targets.classic] },
                                    { "date": "bad-date", "mode": "classic", "guesses": ["g1"] },
                                    { "date": "2026-12-26", "mode": "emoji", "guesses": ["missing-id"] },
                                ]
                            })
                            .to_string(),
                        ))
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(sync_status, StatusCode::OK);
        assert_eq!(sync_body["data"]["synced"], 1);
        assert_eq!(sync_body["data"]["skipped"], 1);
        assert_eq!(sync_body["data"]["rejected"], 2);
        assert_eq!(sync_body["data"]["stats"]["classic"]["currentStreak"], 2);
        assert_eq!(sync_body["data"]["stats"]["classic"]["maxStreak"], 2);

        // 9. Authenticated GET /v1/play/daily returns user progress and stats
        let (auth_daily_status, _, auth_daily_body) = read_response(
            app.clone()
                .oneshot(
                    req("GET", "/v1/play/daily")
                        .header(header::COOKIE, "better-auth.session_token=good-session")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(auth_daily_status, StatusCode::OK);
        assert_eq!(auth_daily_body["data"]["authenticated"], true);
        assert_eq!(
            auth_daily_body["data"]["modes"]["classic"]["progress"]["status"],
            "won"
        );
        assert_eq!(auth_daily_body["data"]["stats"]["classic"]["won"], 2);

        // 10. Sync with 0 new entries reads existing stats; >30 entries returns 400
        let (noop_sync_status, _, noop_sync_body) = read_response(
            app.clone()
                .oneshot(
                    req("POST", "/v1/play/sync")
                        .header(header::CONTENT_TYPE, "application/json")
                        .header(header::COOKIE, "better-auth.session_token=good-session")
                        .body(Body::from(json!({ "entries": [] }).to_string()))
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(noop_sync_status, StatusCode::OK);
        assert_eq!(noop_sync_body["data"]["synced"], 0);
        assert_eq!(noop_sync_body["data"]["stats"]["classic"]["won"], 2);

        let too_many: Vec<Value> = (0..31)
            .map(|_| json!({ "date": "2026-12-27", "mode": "classic", "guesses": ["g1"] }))
            .collect();
        let (too_many_status, _, _) = read_response(
            app.clone()
                .oneshot(
                    req("POST", "/v1/play/sync")
                        .header(header::CONTENT_TYPE, "application/json")
                        .header(header::COOKIE, "better-auth.session_token=good-session")
                        .body(Body::from(json!({ "entries": too_many }).to_string()))
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(too_many_status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn edge_cases_modes_loss_and_empty_pool() {
        // Empty pool returns 503 PLAY_POOL_UNAVAILABLE
        let empty_mongo = Arc::new(MockPlayMongo::with_pool(vec![]));
        let (empty_app, _) = test_app(empty_mongo);
        let (empty_status, _, empty_body) = read_response(
            empty_app
                .oneshot(req("GET", "/v1/play/daily").body(Body::empty()).unwrap())
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(empty_status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(empty_body["code"], "PLAY_POOL_UNAVAILABLE");

        // Pool with enough entries to exhaust 6 wrong guesses in screenshot/emoji mode
        let docs: Vec<Document> = (0..8)
            .map(|i| pool_doc(&format!("m{i}"), &format!("Game {i}"), None))
            .collect();
        let mongo = Arc::new(MockPlayMongo::with_pool(docs));
        let (app, state) = test_app(mongo.clone());
        let pool_entries = load_enabled_pool(&state).await.unwrap();
        let d = NaiveDate::from_ymd_opt(2026, 12, 27).unwrap();
        let daily = load_or_create_daily(&state, d, &pool_entries)
            .await
            .unwrap();

        // Bad JSON and invalid mode and invalid previousGuesses
        let (bad_json, _, _) = read_response(
            app.clone()
                .oneshot(
                    req("POST", "/v1/play/guess")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from("{not-json"))
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(bad_json, StatusCode::BAD_REQUEST);

        let (bad_mode, _, _) = read_response(
            app.clone()
                .oneshot(
                    req("POST", "/v1/play/guess")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(
                            json!({ "mode": "trivia", "offerId": "m0" }).to_string(),
                        ))
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(bad_mode, StatusCode::BAD_REQUEST);

        let (bad_prev, _, _) = read_response(
            app.clone()
                .oneshot(
                    req("POST", "/v1/play/guess")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(
                            json!({
                                "mode": "emoji",
                                "offerId": "m0",
                                "previousGuesses": ["unknown-id"]
                            })
                            .to_string(),
                        ))
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(bad_prev, StatusCode::BAD_REQUEST);

        // Exhaust 6 wrong guesses in screenshot mode while authenticated -> lost + community failures = 1
        let wrong_ids: Vec<String> = (0..8)
            .map(|i| format!("m{i}"))
            .filter(|id| id != &daily.targets.screenshot)
            .take(6)
            .collect();
        mongo
            .insert_one(
                PLAY_PROGRESS_COLLECTION,
                doc! {
                    "_id": "user-1:2026-12-27:screenshot",
                    "userId": "user-1",
                    "date": "2026-12-27",
                    "mode": "screenshot",
                    "guesses": &wrong_ids[..5],
                    "status": "playing",
                    "attempts": 5_i64,
                },
            )
            .await
            .unwrap();
        let (loss_status, _, loss_body) = read_response(
            app.clone()
                .oneshot(
                    req("POST", "/v1/play/guess")
                        .header(header::CONTENT_TYPE, "application/json")
                        .header(header::COOKIE, "better-auth.session_token=good-session")
                        .body(Body::from(
                            json!({
                                "mode": "screenshot",
                                "offerId": wrong_ids[5]
                            })
                            .to_string(),
                        ))
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(loss_status, StatusCode::OK);
        assert_eq!(loss_body["data"]["status"], "lost");
        assert_eq!(
            loss_body["data"]["reveal"]["offerId"],
            daily.targets.screenshot
        );
        let updated_daily = mongo
            .find_one(PLAY_DAILY_COLLECTION, doc! { "_id": "2026-12-27" }, None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            parse_daily_counters(&updated_daily, PlayMode::Screenshot).failures,
            1
        );

        // Stateless guest completion returns win/reveal but never mutates community counters
        let (emoji_win, _, emoji_body) = read_response(
            app.clone()
                .oneshot(
                    req("POST", "/v1/play/guess")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(
                            json!({ "mode": "emoji", "offerId": daily.targets.emoji }).to_string(),
                        ))
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(emoji_win, StatusCode::OK);
        assert_eq!(emoji_body["data"]["status"], "won");
        assert_eq!(emoji_body["data"]["attempts"], 1);
        let (emoji_retry, _, _) = read_response(
            app.clone()
                .oneshot(
                    req("POST", "/v1/play/guess")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(
                            json!({ "mode": "emoji", "offerId": daily.targets.emoji }).to_string(),
                        ))
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(emoji_retry, StatusCode::OK);
        let after_guest = mongo
            .find_one(PLAY_DAILY_COLLECTION, doc! { "_id": "2026-12-27" }, None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            parse_daily_counters(&after_guest, PlayMode::Emoji).solves,
            0
        );
    }

    #[tokio::test]
    async fn concurrent_guess_cas_prevents_double_counting() {
        let docs: Vec<Document> = (0..6)
            .map(|i| pool_doc(&format!("c{i}"), &format!("Game {i}"), None))
            .collect();
        let mongo = Arc::new(MockPlayMongo::with_pool(docs));
        let (app, state) = test_app(mongo.clone());
        let pool_entries = load_enabled_pool(&state).await.unwrap();
        let d = NaiveDate::from_ymd_opt(2026, 12, 27).unwrap();
        let daily = load_or_create_daily(&state, d, &pool_entries)
            .await
            .unwrap();

        // 1. Two concurrent winning first-guess requests for classic -> exactly 1 succeeds, solves == 1
        mongo.arm_progress_barrier(Arc::new(tokio::sync::Barrier::new(2)));
        let classic_target = daily.targets.classic.clone();
        let req_a = req("POST", "/v1/play/guess")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::COOKIE, "better-auth.session_token=good-session")
            .body(Body::from(
                json!({ "mode": "classic", "offerId": classic_target }).to_string(),
            ))
            .unwrap();
        let req_b = req("POST", "/v1/play/guess")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::COOKIE, "better-auth.session_token=good-session")
            .body(Body::from(
                json!({ "mode": "classic", "offerId": classic_target }).to_string(),
            ))
            .unwrap();
        let (res_a, res_b) = tokio::join!(app.clone().oneshot(req_a), app.clone().oneshot(req_b));
        *mongo.progress_read_barrier.lock().unwrap() = None;
        let (status_a, _, _) = read_response(res_a.unwrap()).await;
        let (status_b, _, _) = read_response(res_b.unwrap()).await;
        let mut statuses = [status_a, status_b];
        statuses.sort_by_key(|s| s.as_u16());
        assert_eq!(statuses, [StatusCode::OK, StatusCode::CONFLICT]);
        let after_first = mongo
            .find_one(PLAY_DAILY_COLLECTION, doc! { "_id": "2026-12-27" }, None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            parse_daily_counters(&after_first, PlayMode::Classic).solves,
            1
        );

        // 2. Two concurrent completing subsequent-guess requests for emoji -> exactly 1 succeeds, solves == 1
        let emoji_target = daily.targets.emoji.clone();
        let wrong_emoji = (0..6)
            .map(|i| format!("c{i}"))
            .find(|id| id != &emoji_target)
            .unwrap();
        mongo
            .insert_one(
                PLAY_PROGRESS_COLLECTION,
                doc! {
                    "_id": "user-1:2026-12-27:emoji",
                    "userId": "user-1",
                    "date": "2026-12-27",
                    "mode": "emoji",
                    "guesses": [wrong_emoji],
                    "status": "playing",
                    "attempts": 1_i64,
                },
            )
            .await
            .unwrap();
        mongo.arm_progress_barrier(Arc::new(tokio::sync::Barrier::new(2)));
        let req_c = req("POST", "/v1/play/guess")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::COOKIE, "better-auth.session_token=good-session")
            .body(Body::from(
                json!({ "mode": "emoji", "offerId": emoji_target }).to_string(),
            ))
            .unwrap();
        let req_d = req("POST", "/v1/play/guess")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::COOKIE, "better-auth.session_token=good-session")
            .body(Body::from(
                json!({ "mode": "emoji", "offerId": emoji_target }).to_string(),
            ))
            .unwrap();
        let (res_c, res_d) = tokio::join!(app.clone().oneshot(req_c), app.clone().oneshot(req_d));
        *mongo.progress_read_barrier.lock().unwrap() = None;
        let (status_c, _, _) = read_response(res_c.unwrap()).await;
        let (status_d, _, _) = read_response(res_d.unwrap()).await;
        let mut statuses2 = [status_c, status_d];
        statuses2.sort_by_key(|s| s.as_u16());
        assert_eq!(statuses2, [StatusCode::OK, StatusCode::CONFLICT]);
        let after_second = mongo
            .find_one(PLAY_DAILY_COLLECTION, doc! { "_id": "2026-12-27" }, None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            parse_daily_counters(&after_second, PlayMode::Emoji).solves,
            1
        );

        // 3. Two concurrent POST /v1/play/sync calls for screenshot -> synced=1, skipped=1, solves==1
        let screenshot_target = daily.targets.screenshot.clone();
        mongo.arm_progress_barrier(Arc::new(tokio::sync::Barrier::new(2)));
        let sync_body = json!({
            "entries": [
                { "date": "2026-12-27", "mode": "screenshot", "guesses": [screenshot_target] }
            ]
        })
        .to_string();
        let req_e = req("POST", "/v1/play/sync")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::COOKIE, "better-auth.session_token=good-session")
            .body(Body::from(sync_body.clone()))
            .unwrap();
        let req_f = req("POST", "/v1/play/sync")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::COOKIE, "better-auth.session_token=good-session")
            .body(Body::from(sync_body))
            .unwrap();
        let (res_e, res_f) = tokio::join!(app.clone().oneshot(req_e), app.clone().oneshot(req_f));
        *mongo.progress_read_barrier.lock().unwrap() = None;
        let (se, _, be) = read_response(res_e.unwrap()).await;
        let (sf, _, bf) = read_response(res_f.unwrap()).await;
        assert_eq!(se, StatusCode::OK);
        assert_eq!(sf, StatusCode::OK);
        assert_eq!(
            be["data"]["synced"].as_u64().unwrap() + bf["data"]["synced"].as_u64().unwrap(),
            1
        );
        assert_eq!(
            be["data"]["skipped"].as_u64().unwrap() + bf["data"]["skipped"].as_u64().unwrap(),
            1
        );
        let after_sync = mongo
            .find_one(PLAY_DAILY_COLLECTION, doc! { "_id": "2026-12-27" }, None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            parse_daily_counters(&after_sync, PlayMode::Screenshot).solves,
            1
        );
    }

    #[tokio::test]
    async fn disabled_targets_and_prior_guesses_remain_evaluable() {
        let docs: Vec<Document> = (0..5)
            .map(|i| pool_doc(&format!("d{i}"), &format!("Game {i}"), None))
            .collect();
        let mongo = Arc::new(MockPlayMongo::with_pool(docs));
        let (app, state) = test_app(mongo.clone());
        let pool_entries = load_enabled_pool(&state).await.unwrap();
        let d = NaiveDate::from_ymd_opt(2026, 12, 27).unwrap();
        let daily = load_or_create_daily(&state, d, &pool_entries)
            .await
            .unwrap();
        let classic_target = daily.targets.classic.clone();
        let prior_wrong = (0..5)
            .map(|i| format!("d{i}"))
            .find(|id| id != &classic_target)
            .unwrap();
        let next_valid = (0..5)
            .map(|i| format!("d{i}"))
            .find(|id| id != &classic_target && id != &prior_wrong)
            .unwrap();

        // Save an in-progress round, then disable both the target and the prior wrong guess.
        mongo
            .insert_one(
                PLAY_PROGRESS_COLLECTION,
                doc! {
                    "_id": "user-1:2026-12-27:classic",
                    "userId": "user-1",
                    "date": "2026-12-27",
                    "mode": "classic",
                    "guesses": [&prior_wrong],
                    "status": "playing",
                    "attempts": 1_i64,
                },
            )
            .await
            .unwrap();
        mongo
            .update_one(
                PLAY_POOL_COLLECTION,
                doc! { "_id": &classic_target },
                doc! { "$set": { "enabled": false } },
                false,
            )
            .await
            .unwrap();
        mongo
            .update_one(
                PLAY_POOL_COLLECTION,
                doc! { "_id": &prior_wrong },
                doc! { "$set": { "enabled": false } },
                false,
            )
            .await
            .unwrap();

        // GET /v1/play/daily still succeeds and preserves the disabled prior attempt count.
        let (daily_status, _, daily_body) = read_response(
            app.clone()
                .oneshot(
                    req("GET", "/v1/play/daily")
                        .header(PLAY_SESSION_HEADER, "good-session")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(daily_status, StatusCode::OK);
        assert_eq!(
            daily_body["data"]["modes"]["classic"]["progress"]["attempts"],
            1
        );

        // Submitting a newly disabled offer is rejected, while a still-enabled offer advances the round.
        let (disabled_guess_status, _, _) = read_response(
            app.clone()
                .oneshot(
                    req("POST", "/v1/play/guess")
                        .header(header::CONTENT_TYPE, "application/json")
                        .header(PLAY_SESSION_HEADER, "good-session")
                        .body(Body::from(
                            json!({ "mode": "classic", "offerId": classic_target }).to_string(),
                        ))
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(disabled_guess_status, StatusCode::BAD_REQUEST);

        let (valid_guess_status, _, valid_guess_body) = read_response(
            app.clone()
                .oneshot(
                    req("POST", "/v1/play/guess")
                        .header(header::CONTENT_TYPE, "application/json")
                        .header(PLAY_SESSION_HEADER, "good-session")
                        .body(Body::from(
                            json!({ "mode": "classic", "offerId": next_valid }).to_string(),
                        ))
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(valid_guess_status, StatusCode::OK);
        assert_eq!(valid_guess_body["data"]["attempts"], 2);
    }

    struct MockOgRenderer {
        calls: std::sync::atomic::AtomicUsize,
        fail_required: std::sync::atomic::AtomicBool,
    }

    #[async_trait]
    impl egdata_core::ports::OgRendererPort for MockOgRenderer {
        async fn render_image(
            &self,
            _html: &str,
            _width: u32,
            _height: u32,
            _format: OgImageFormat,
        ) -> Result<Vec<u8>, CoreError> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(b"RIFFmockWEBP".to_vec())
        }

        async fn render_image_with_cover(
            &self,
            html_with_cover: &str,
            _html_without_cover: &str,
            cover_url: Option<&str>,
            _width: u32,
            _height: u32,
            _format: OgImageFormat,
        ) -> Result<Vec<u8>, CoreError> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let tag = format!(
                "RIFF:{}:{}:WEBP",
                cover_url.unwrap_or("none"),
                html_with_cover.len()
            );
            Ok(tag.into_bytes())
        }

        async fn render_required_cover_image(
            &self,
            html_with_cover: &str,
            cover_url: &str,
            _width: u32,
            _height: u32,
            _format: OgImageFormat,
        ) -> Result<Vec<u8>, CoreError> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if self.fail_required.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(CoreError::Upstream("cdn timeout".into()));
            }
            let tag = format!("RIFF:{}:{}:WEBP", cover_url, html_with_cover.len());
            Ok(tag.into_bytes())
        }
    }

    #[tokio::test]
    async fn artwork_image_endpoint_tokens_cache_disabled_and_reveal() {
        let docs: Vec<Document> = (0..4)
            .map(|i| pool_doc(&format!("a{i}"), &format!("Art {i}"), None))
            .collect();
        let mongo = Arc::new(MockPlayMongo::with_pool(docs));
        let og = Arc::new(MockOgRenderer {
            calls: std::sync::atomic::AtomicUsize::new(0),
            fail_required: std::sync::atomic::AtomicBool::new(false),
        });
        let cache = Arc::new(MockCache::default());
        let mut state = test_app_state(ApiConfig::default());
        state.mongo = mongo.clone();
        state.cache = cache.clone();
        state.session_verifier = Arc::new(MockSessionVerifier);
        state.og = og.clone();
        state.now = || Utc.with_ymd_and_hms(2026, 12, 27, 12, 0, 0).unwrap();
        let app = crate::router(&state).with_state(state.clone());

        // Missing & tampered tokens -> 400 private, no-store
        let (missing_status, missing_hdrs, missing_body) = read_response(
            app.clone()
                .oneshot(req("GET", "/v1/play/image").body(Body::empty()).unwrap())
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(missing_status, StatusCode::BAD_REQUEST);
        assert_eq!(missing_body["code"], "INVALID_IMAGE_TOKEN");
        assert_eq!(missing_hdrs["cache-control"], "private, no-store");

        let (bad_status, _, bad_body) = read_response(
            app.clone()
                .oneshot(
                    req("GET", "/v1/play/image?t=tampered.token")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(bad_status, StatusCode::BAD_REQUEST);
        assert_eq!(bad_body["code"], "INVALID_IMAGE_TOKEN");

        // Valid token before daily exists -> 404
        let secret = artwork_signing_secret(&state).unwrap();
        let tok_missing_day = egdata_core::play::sign_artwork_token("2026-12-26", 0, secret);
        let (nf_status, _, nf_body) = read_response(
            app.clone()
                .oneshot(
                    req("GET", &format!("/v1/play/image?t={tok_missing_day}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(nf_status, StatusCode::NOT_FOUND);
        assert_eq!(nf_body["code"], "PLAY_IMAGE_NOT_FOUND");

        // Materialize today's daily via GET /v1/play/daily
        let (daily_status, _, daily_body) = read_response(
            app.clone()
                .oneshot(req("GET", "/v1/play/daily").body(Body::empty()).unwrap())
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(daily_status, StatusCode::OK);
        let tok0 = daily_body["data"]["modes"]["screenshot"]["clues"]["imageTokens"][0]
            .as_str()
            .unwrap()
            .to_string();

        let daily_doc = mongo
            .find_one(PLAY_DAILY_COLLECTION, doc! { "_id": "2026-12-27" }, None)
            .await
            .unwrap()
            .unwrap();
        let shot_target = daily_doc
            .get_document("targets")
            .unwrap()
            .get_str("screenshot")
            .unwrap()
            .to_string();

        // Upstream CDN failure -> 503 PLAY_ARTWORK_UNAVAILABLE and nothing cached in Redis
        og.fail_required
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let (cdn_fail_status, cdn_fail_hdrs, cdn_fail_body) = read_response(
            app.clone()
                .oneshot(
                    req("GET", &format!("/v1/play/image?t={tok0}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(cdn_fail_status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(cdn_fail_body["code"], "PLAY_ARTWORK_UNAVAILABLE");
        assert_eq!(cdn_fail_hdrs["cache-control"], "private, no-store");
        assert!(
            cache
                .get("play:artwork:v1:2026-12-27:0")
                .await
                .unwrap()
                .is_none()
        );
        og.fail_required
            .store(false, std::sync::atomic::Ordering::SeqCst);
        let calls_after_fail = og.calls.load(std::sync::atomic::Ordering::SeqCst);

        // Disable the target in play_pool; image rendering must still work!
        mongo
            .update_one(
                PLAY_POOL_COLLECTION,
                doc! { "_id": &shot_target },
                doc! { "$set": { "enabled": false } },
                false,
            )
            .await
            .unwrap();

        let resp1 = app
            .clone()
            .oneshot(
                req("GET", &format!("/v1/play/image?t={tok0}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp1.status(), StatusCode::OK);
        assert_eq!(resp1.headers()[header::CONTENT_TYPE], "image/webp");
        assert_eq!(
            resp1.headers()[header::CACHE_CONTROL],
            "private, max-age=86400, immutable"
        );
        assert_eq!(resp1.headers()[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
        let get_etag = resp1.headers()[header::ETAG].to_str().unwrap().to_string();
        let bytes1 = resp1.into_body().collect().await.unwrap().to_bytes();
        assert!(bytes1.starts_with(b"RIFF:"));
        assert_eq!(
            og.calls.load(std::sync::atomic::Ordering::SeqCst),
            calls_after_fail + 1
        );

        // Second request hits Redis cache and skips renderer
        let resp2 = app
            .clone()
            .oneshot(
                req("GET", &format!("/v1/play/image?t={tok0}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp2.status(), StatusCode::OK);
        let bytes2 = resp2.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(bytes1, bytes2);
        assert_eq!(
            og.calls.load(std::sync::atomic::Ordering::SeqCst),
            calls_after_fail + 1
        );

        // HEAD returns 200 with empty body and identical ETag; conditional HEAD returns 304
        let head_resp = app
            .clone()
            .oneshot(
                req("HEAD", &format!("/v1/play/image?t={tok0}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(head_resp.status(), StatusCode::OK);
        assert_eq!(head_resp.headers()[header::ETAG], get_etag.as_str());
        let head_bytes = head_resp.into_body().collect().await.unwrap().to_bytes();
        assert!(head_bytes.is_empty());

        let head_304 = app
            .clone()
            .oneshot(
                req("HEAD", &format!("/v1/play/image?t={tok0}"))
                    .header(header::IF_NONE_MATCH, &get_etag)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(head_304.status(), StatusCode::NOT_MODIFIED);

        // Missing artwork URL on a stored target returns 404 PLAY_IMAGE_NOT_FOUND
        let tok_stage1 = egdata_core::play::sign_artwork_token("2026-12-27", 1, secret);
        mongo
            .update_one(
                PLAY_POOL_COLLECTION,
                doc! { "_id": &shot_target },
                doc! { "$set": { "keyImage": Bson::Null, "screenshots": [], "thumbnail": Bson::Null } },
                false,
            )
            .await
            .unwrap();
        let (no_art_status, _, no_art_body) = read_response(
            app.clone()
                .oneshot(
                    req("GET", &format!("/v1/play/image?t={tok_stage1}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(no_art_status, StatusCode::NOT_FOUND);
        assert_eq!(no_art_body["code"], "PLAY_IMAGE_NOT_FOUND");
        mongo
            .update_one(
                PLAY_POOL_COLLECTION,
                doc! { "_id": &shot_target },
                doc! { "$set": { "keyImage": format!("https://cdn.example/{shot_target}-wide.jpg") } },
                false,
            )
            .await
            .unwrap();

        // Re-enable target and verify winning unlocks stage 6 full reveal token
        mongo
            .update_one(
                PLAY_POOL_COLLECTION,
                doc! { "_id": &shot_target },
                doc! { "$set": { "enabled": true } },
                false,
            )
            .await
            .unwrap();
        let (win_status, _, win_body) = read_response(
            app.clone()
                .oneshot(
                    req("POST", "/v1/play/guess")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(
                            json!({ "mode": "screenshot", "offerId": shot_target }).to_string(),
                        ))
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(win_status, StatusCode::OK);
        assert_eq!(win_body["data"]["clues"]["isFullReveal"], true);
        assert_eq!(win_body["data"]["clues"]["currentStage"], 6);
        assert_eq!(win_body["data"]["clues"]["zoomPercent"], 100);
        assert_eq!(
            win_body["data"]["clues"]["imageTokens"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        assert_eq!(
            win_body["data"]["reveal"]["keyImage"],
            format!("https://cdn.example/{shot_target}-wide.jpg")
        );
    }

    #[test]
    fn artwork_signing_secret_fails_closed_on_defaults_and_prod_dev_secret() {
        let mut cfg = ApiConfig {
            v1_cursor_secret: None,
            origin_auth_token: None,
            v1_worker_token: None,
            cookie_secret: PLACEHOLDER_COOKIE_SECRET.into(),
            jwt_secret: PLACEHOLDER_JWT_SECRET.into(),
            ..Default::default()
        };
        let state = test_app_state(cfg.clone());
        let err = artwork_signing_secret(&state).unwrap_err();
        assert_eq!(err.status, 503);
        assert_eq!(err.code, "PLAY_SIGNING_SECRET_UNAVAILABLE");

        // DEV_SECRET is rejected in production mode.
        cfg.node_env = "production".into();
        cfg.v1_cursor_secret = Some(egdata_core::v1::cursor::DEV_SECRET.into());
        let prod_state = test_app_state(cfg.clone());
        assert_eq!(
            artwork_signing_secret(&prod_state).unwrap_err().code,
            "PLAY_SIGNING_SECRET_UNAVAILABLE"
        );

        // Real origin_auth_token succeeds even when v1_cursor_secret is DEV_SECRET in prod.
        cfg.origin_auth_token = Some("prod-random-origin-secret-value-123".into());
        let ok_state = test_app_state(cfg);
        assert_eq!(
            artwork_signing_secret(&ok_state).unwrap(),
            "prod-random-origin-secret-value-123"
        );
    }

    #[test]
    fn normalize_play_session_cookie_handles_raw_base64_padded_tokens_and_chunked_cookies() {
        assert_eq!(normalize_play_session_cookie("   "), None);
        assert_eq!(
            normalize_play_session_cookie("good-session").as_deref(),
            Some("better-auth.session_token=good-session")
        );

        // Better Auth signed session_token values end with base64 `=` padding.
        let raw_signed = "tok_abc.AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";
        assert_eq!(
            normalize_play_session_cookie(raw_signed).as_deref(),
            Some("better-auth.session_token=tok_abc.AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=")
        );

        let secure_token_only = format!("__Secure-better-auth.session_token={raw_signed}");
        assert_eq!(
            normalize_play_session_cookie(&secure_token_only).as_deref(),
            Some(secure_token_only.as_str())
        );

        let chunked = format!(
            "__Secure-better-auth.session_token={raw_signed}; __Secure-better-auth.session_data.0=aaa; __Secure-better-auth.session_data.1=bbb"
        );
        assert_eq!(
            normalize_play_session_cookie(&chunked).as_deref(),
            Some(chunked.as_str())
        );
    }

    #[tokio::test]
    async fn play_session_handles_raw_signed_token_chunked_data_and_verifier_errors() {
        use base64::{
            Engine as _,
            engine::general_purpose::{
                STANDARD as BASE64_STANDARD, URL_SAFE_NO_PAD as BASE64_URL_NO_PAD,
            },
        };
        use egdata_infra::auth_pg::{
            AuthPgError, AuthSessionRecord, AuthUserRecord, BetterAuthSession, BetterAuthVerifier,
            SessionRepository,
        };
        use hmac::{Hmac, Mac};
        use sha2::Sha256;
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct StubSessionRepo {
            calls: Arc<AtomicUsize>,
            session: Option<BetterAuthSession>,
        }

        #[async_trait]
        impl SessionRepository for StubSessionRepo {
            async fn find_session_by_token(
                &self,
                token: &str,
            ) -> Result<Option<BetterAuthSession>, AuthPgError> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                Ok(self.session.clone().filter(|s| s.session.token == token))
            }
        }

        struct FailingSessionVerifier;

        #[async_trait]
        impl SessionVerifierPort for FailingSessionVerifier {
            async fn verify_token(
                &self,
                _token: &str,
            ) -> Result<Option<VerifiedSession>, CoreError> {
                Err(CoreError::Internal("postgres column decode error".into()))
            }
        }

        let secret = "play-session-test-secret-at-least-32-bytes";
        let token = "tok_play_123";
        let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).unwrap();
        mac.update(token.as_bytes());
        let signed = format!(
            "{token}.{}",
            BASE64_STANDARD.encode(mac.finalize().into_bytes())
        );
        assert!(signed.ends_with('='));

        let now = Utc::now();
        let future = now + chrono::Duration::hours(24);
        let session = BetterAuthSession {
            session: AuthSessionRecord {
                id: "sess_play_1".into(),
                expires_at: future,
                token: token.into(),
                created_at: now,
                updated_at: now,
                ip_address: None,
                user_agent: None,
                user_id: "user_play_42".into(),
            },
            user: AuthUserRecord {
                id: "user_play_42".into(),
                name: "Player".into(),
                email: "player@example.com".into(),
                email_verified: true,
                image: None,
                created_at: now,
                updated_at: now,
            },
        };

        let make_data_cookie = |cache_exp_ms: i64| {
            let inner = serde_json::json!({
                "session": session.session,
                "user": session.user,
                "updatedAt": now.timestamp_millis(),
                "version": "1",
            });
            let inner_str = serde_json::to_string(&inner).unwrap();
            let to_sign = format!(
                "{},\"expiresAt\":{cache_exp_ms}}}",
                &inner_str[..inner_str.len() - 1]
            );
            let mut data_mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).unwrap();
            data_mac.update(to_sign.as_bytes());
            let data_sig = BASE64_URL_NO_PAD.encode(data_mac.finalize().into_bytes());
            BASE64_URL_NO_PAD.encode(format!(
                "{{\"session\":{inner_str},\"expiresAt\":{cache_exp_ms},\"signature\":\"{data_sig}\"}}"
            ))
        };

        let fresh_data_cookie =
            make_data_cookie((now + chrono::Duration::minutes(5)).timestamp_millis());
        let expired_data_cookie =
            make_data_cookie((now - chrono::Duration::minutes(1)).timestamp_millis());

        let repo_calls = Arc::new(AtomicUsize::new(0));
        let mut state = test_app_state(ApiConfig::default());
        state.session_verifier = Arc::new(BetterAuthVerifier::new(
            secret,
            StubSessionRepo {
                calls: repo_calls.clone(),
                session: Some(session),
            },
        ));

        // 1. Raw signed session_token (ending with base64 `=`) authenticates via repo fallback.
        let mut raw_headers = HeaderMap::new();
        raw_headers.insert(PLAY_SESSION_HEADER, HeaderValue::from_str(&signed).unwrap());
        assert_eq!(
            resolve_optional_user_id(&state, &raw_headers)
                .await
                .as_deref(),
            Some("user_play_42")
        );
        assert_eq!(repo_calls.load(Ordering::SeqCst), 1);

        // 2. Named __Secure- session_token without session_data authenticates via repo fallback.
        let mut token_only_headers = HeaderMap::new();
        token_only_headers.insert(
            PLAY_SESSION_HEADER,
            HeaderValue::from_str(&format!("__Secure-better-auth.session_token={signed}")).unwrap(),
        );
        assert_eq!(
            resolve_optional_user_id(&state, &token_only_headers)
                .await
                .as_deref(),
            Some("user_play_42")
        );
        assert_eq!(repo_calls.load(Ordering::SeqCst), 2);

        // 3. Fresh chunked __Secure- session_data.0/.1 authenticates via cookie cache (0 repo calls).
        let mid = fresh_data_cookie.len() / 2;
        let mut chunked_headers = HeaderMap::new();
        chunked_headers.insert(
            PLAY_SESSION_HEADER,
            HeaderValue::from_str(&format!(
                "__Secure-better-auth.session_token={signed}; __Secure-better-auth.session_data.1={}; __Secure-better-auth.session_data.0={}",
                &fresh_data_cookie[mid..],
                &fresh_data_cookie[..mid]
            ))
            .unwrap(),
        );
        assert_eq!(
            resolve_optional_user_id(&state, &chunked_headers)
                .await
                .as_deref(),
            Some("user_play_42")
        );
        assert_eq!(repo_calls.load(Ordering::SeqCst), 2);

        // 4. Expired chunked session_data.0/.1 falls back to repo and still authenticates.
        let exp_mid = expired_data_cookie.len() / 2;
        let mut expired_chunked_headers = HeaderMap::new();
        expired_chunked_headers.insert(
            PLAY_SESSION_HEADER,
            HeaderValue::from_str(&format!(
                "__Secure-better-auth.session_token={signed}; __Secure-better-auth.session_data.0={}; __Secure-better-auth.session_data.1={}",
                &expired_data_cookie[..exp_mid],
                &expired_data_cookie[exp_mid..]
            ))
            .unwrap(),
        );
        assert_eq!(
            resolve_optional_user_id(&state, &expired_chunked_headers)
                .await
                .as_deref(),
            Some("user_play_42")
        );
        assert_eq!(repo_calls.load(Ordering::SeqCst), 3);

        // 4. Verifier errors degrade cleanly to unauthenticated (logged via tracing::warn!).
        let docs = vec![
            pool_doc("g1", "Game 1", None),
            pool_doc("g2", "Game 2", None),
            pool_doc("g3", "Game 3", None),
            pool_doc("g4", "Game 4", None),
        ];
        let mongo = Arc::new(MockPlayMongo::with_pool(docs));
        let mut failing_state = test_app_state(ApiConfig::default());
        failing_state.mongo = mongo;
        failing_state.cache = Arc::new(MockCache::default());
        failing_state.session_verifier = Arc::new(FailingSessionVerifier);
        failing_state.now = || Utc.with_ymd_and_hms(2026, 12, 27, 12, 0, 0).unwrap();
        let failing_app = crate::router(&failing_state).with_state(failing_state.clone());

        assert_eq!(
            resolve_optional_user_id(&failing_state, &raw_headers).await,
            None
        );

        let (daily_status, _, daily_body) = read_response(
            failing_app
                .clone()
                .oneshot(
                    req("GET", "/v1/play/daily")
                        .header(PLAY_SESSION_HEADER, &signed)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(daily_status, StatusCode::OK);
        assert_eq!(daily_body["data"]["authenticated"], false);

        let (stats_status, _, stats_body) = read_response(
            failing_app
                .oneshot(
                    req("GET", "/v1/play/stats")
                        .header(
                            header::COOKIE,
                            format!("better-auth.session_token={signed}"),
                        )
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(stats_status, StatusCode::UNAUTHORIZED);
        assert_eq!(stats_body["code"], "SESSION_REQUIRED");
    }
}

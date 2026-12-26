//! Pure domain logic for the EGDATA Play daily guessing game.

use std::collections::{BTreeMap, HashSet};

use base64::{
    Engine as _,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use chrono::{Duration, NaiveDate};
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

type HmacSha256 = Hmac<Sha256>;

/// Rendered server-side artwork puzzle dimensions (16:9).
pub const PLAY_ARTWORK_WIDTH: u32 = 960;
pub const PLAY_ARTWORK_HEIGHT: u32 = 540;
/// Number of progressive zoom stages available while playing (`0..=5`).
pub const PLAY_ARTWORK_STAGES: u8 = 6;
/// Stage index representing the full 100% uncropped artwork revealed after completion.
pub const PLAY_ARTWORK_FULL_STAGE: u8 = 6;
/// Fraction of the full image width/height visible at each stage (`0..=5` in-play capped at 85%, `6` = 100%).
pub const PLAY_ARTWORK_VISIBLE_FRACTIONS: [f64; 7] = [0.22, 0.32, 0.44, 0.58, 0.72, 0.85, 1.00];

/// Puzzle #1 UTC date (`2026-12-26`).
pub const PLAY_EPOCH_YEAR: i32 = 2026;
pub const PLAY_EPOCH_MONTH: u32 = 12;
pub const PLAY_EPOCH_DAY: u32 = 26;

pub const CLASSIC_MAX_GUESSES: usize = 8;
pub const SCREENSHOT_MAX_GUESSES: usize = 6;
pub const EMOJI_MAX_GUESSES: usize = 6;

pub const SIZE_EXACT_TOLERANCE_BYTES: u64 = 1_000_000_000;
pub const SIZE_CLOSE_ABSOLUTE_BYTES: u64 = 5_000_000_000;
pub const PRICE_CLOSE_CENTS: i64 = 1000;
pub const YEAR_CLOSE_DELTA: i32 = 2;

/// Returns the fixed UTC epoch date for Puzzle #1.
pub fn play_epoch_date() -> NaiveDate {
    NaiveDate::from_ymd_opt(PLAY_EPOCH_YEAR, PLAY_EPOCH_MONTH, PLAY_EPOCH_DAY)
        .unwrap_or(NaiveDate::MIN)
}

/// Supported daily game modes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PlayMode {
    Classic,
    Screenshot,
    Emoji,
}

impl PlayMode {
    pub const ALL: [PlayMode; 3] = [PlayMode::Classic, PlayMode::Screenshot, PlayMode::Emoji];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Classic => "classic",
            Self::Screenshot => "screenshot",
            Self::Emoji => "emoji",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "classic" => Some(Self::Classic),
            "screenshot" => Some(Self::Screenshot),
            "emoji" => Some(Self::Emoji),
            _ => None,
        }
    }

    pub fn max_guesses(self) -> usize {
        match self {
            Self::Classic => CLASSIC_MAX_GUESSES,
            Self::Screenshot => SCREENSHOT_MAX_GUESSES,
            Self::Emoji => EMOJI_MAX_GUESSES,
        }
    }
}

/// Disk size for EGS-native installs, or external launcher name for stub/third-party titles.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum SizeOrLauncher {
    Size {
        bytes: u64,
        launcher: Option<String>,
    },
    Launcher {
        bytes: Option<u64>,
        launcher: String,
    },
}

impl SizeOrLauncher {
    pub fn size(bytes: u64) -> Self {
        Self::Size {
            bytes,
            launcher: None,
        }
    }

    pub fn launcher(name: impl Into<String>) -> Self {
        Self::Launcher {
            bytes: None,
            launcher: name.into(),
        }
    }
}

/// Match state for an individual Classic attribute cell.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TileStatus {
    Exact,
    Partial,
    Close,
    Miss,
}

/// Directional arrow hint comparing the target relative to the guess.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CompareDirection {
    Higher,
    Lower,
    Match,
    None,
}

/// Curated entry loaded from MongoDB `play_pool`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlayPoolEntry {
    pub offer_id: String,
    pub namespace: String,
    pub title: String,
    pub slug: Option<String>,
    pub thumbnail: Option<String>,
    #[serde(default)]
    pub key_image: Option<String>,
    pub rank_score: i64,
    pub enabled: bool,
    pub genres: Vec<String>,
    pub publisher: String,
    pub developer: Option<String>,
    pub release_year: i32,
    pub base_price_usd_cents: i64,
    pub ever_free: bool,
    pub size_or_launcher: SizeOrLauncher,
    pub engine: Option<String>,
    pub tech_highlights: Vec<String>,
    pub screenshots: Vec<String>,
    pub emojis: Vec<String>,
}

impl PlayPoolEntry {
    /// Returns the preferred wide key artwork URL, falling back to first screenshot or thumbnail.
    pub fn artwork_url(&self) -> Option<&str> {
        self.key_image
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                self.screenshots
                    .first()
                    .map(String::as_str)
                    .filter(|s| !s.trim().is_empty())
            })
            .or_else(|| self.thumbnail.as_deref().filter(|s| !s.trim().is_empty()))
    }

    pub fn is_eligible_for(&self, mode: PlayMode) -> bool {
        if !self.enabled {
            return false;
        }
        match mode {
            PlayMode::Classic => true,
            PlayMode::Screenshot => self.artwork_url().is_some(),
            PlayMode::Emoji => self.emojis.len() >= 4,
        }
    }

    pub fn summary_item(&self) -> PlayPoolSummaryItem {
        PlayPoolSummaryItem {
            offer_id: self.offer_id.clone(),
            title: self.title.clone(),
            thumbnail: self.thumbnail.clone(),
        }
    }
}

/// Lightweight autocomplete entry that leaks zero secret attributes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlayPoolSummaryItem {
    pub offer_id: String,
    pub title: String,
    pub thumbnail: Option<String>,
}

/// Target offer IDs for a single UTC puzzle date.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlayDailyTargets {
    pub classic: String,
    pub screenshot: String,
    pub emoji: String,
}

impl PlayDailyTargets {
    pub fn get(&self, mode: PlayMode) -> &str {
        match mode {
            PlayMode::Classic => &self.classic,
            PlayMode::Screenshot => &self.screenshot,
            PlayMode::Emoji => &self.emoji,
        }
    }
}

/// Aggregate community counters for one mode on one UTC date.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlayDailyModeCounters {
    pub solves: u64,
    pub failures: u64,
    pub total_guesses: u64,
}

impl PlayDailyModeCounters {
    pub fn average_guesses(&self) -> Option<f64> {
        let completed = self.solves.saturating_add(self.failures);
        if completed == 0 {
            None
        } else {
            let avg = self.total_guesses as f64 / completed as f64;
            Some((avg * 100.0).round() / 100.0)
        }
    }

    pub fn to_json(&self) -> Value {
        json!({
            "solves": self.solves,
            "failures": self.failures,
            "totalGuesses": self.total_guesses,
            "avgGuesses": self.average_guesses(),
        })
    }
}

/// Stored daily puzzle record from MongoDB `play_daily`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlayDailyRecord {
    pub date: String,
    pub puzzle_number: u64,
    pub targets: PlayDailyTargets,
    pub stats: BTreeMap<PlayMode, PlayDailyModeCounters>,
}

/// Returns the 1-indexed puzzle number for `date`, or `None` if before the epoch.
pub fn puzzle_number_for_date(date: NaiveDate) -> Option<u64> {
    let days = (date - play_epoch_date()).num_days();
    if days < 0 {
        None
    } else {
        Some(days as u64 + 1)
    }
}

/// Parses an optional `YYYY-MM-DD` date parameter bounded to `[epoch, today_utc]`.
pub fn parse_play_date(raw: Option<&str>, today_utc: NaiveDate) -> Result<NaiveDate, String> {
    let Some(raw) = raw else {
        return Ok(today_utc);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("The `date` parameter must use YYYY-MM-DD format.".into());
    }
    let date = NaiveDate::parse_from_str(trimmed, "%Y-%m-%d")
        .map_err(|_| "The `date` parameter must use YYYY-MM-DD format.".to_string())?;
    let epoch = play_epoch_date();
    if date < epoch {
        return Err(format!("The `date` parameter must be on or after {epoch}."));
    }
    if date > today_utc {
        return Err("The `date` parameter cannot be in the future.".into());
    }
    Ok(date)
}

/// Formats the next UTC midnight reset timestamp as RFC 3339.
pub fn next_reset_at(date: NaiveDate) -> String {
    let next = date + Duration::days(1);
    format!("{next}T00:00:00Z")
}

fn deterministic_rank_hash(date: NaiveDate, mode: PlayMode, offer_id: &str) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(format!("egdata-play:{date}:{}:{offer_id}", mode.as_str()).as_bytes());
    let digest = hasher.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

fn pick_mode_target(
    date: NaiveDate,
    mode: PlayMode,
    pool: &[PlayPoolEntry],
    recent_used: &HashSet<&str>,
    taken_today: &HashSet<String>,
) -> Option<String> {
    let mut eligible: Vec<&PlayPoolEntry> = pool
        .iter()
        .filter(|entry| entry.is_eligible_for(mode))
        .collect();
    if eligible.is_empty() {
        return None;
    }
    eligible.sort_by(|a, b| a.offer_id.cmp(&b.offer_id));

    let fresh: Vec<&PlayPoolEntry> = eligible
        .iter()
        .copied()
        .filter(|entry| {
            !recent_used.contains(entry.offer_id.as_str())
                && !taken_today.contains(entry.offer_id.as_str())
        })
        .collect();

    let not_taken: Vec<&PlayPoolEntry> = eligible
        .iter()
        .copied()
        .filter(|entry| !taken_today.contains(entry.offer_id.as_str()))
        .collect();

    let candidates = if !fresh.is_empty() {
        fresh
    } else if !not_taken.is_empty() {
        not_taken
    } else {
        eligible
    };

    candidates
        .into_iter()
        .min_by_key(|entry| deterministic_rank_hash(date, mode, &entry.offer_id))
        .map(|entry| entry.offer_id.clone())
}

/// Deterministically chooses 3 distinct targets for `date`, avoiding recent repeats per mode.
pub fn select_daily_targets(
    date: NaiveDate,
    pool: &[PlayPoolEntry],
    recent_history: &[PlayDailyRecord],
) -> Option<PlayDailyTargets> {
    let mut taken_today = HashSet::new();

    let classic_used: HashSet<&str> = recent_history
        .iter()
        .map(|r| r.targets.classic.as_str())
        .collect();
    let classic = pick_mode_target(date, PlayMode::Classic, pool, &classic_used, &taken_today)?;
    taken_today.insert(classic.clone());

    let screenshot_used: HashSet<&str> = recent_history
        .iter()
        .map(|r| r.targets.screenshot.as_str())
        .collect();
    let screenshot = pick_mode_target(
        date,
        PlayMode::Screenshot,
        pool,
        &screenshot_used,
        &taken_today,
    )?;
    taken_today.insert(screenshot.clone());

    let emoji_used: HashSet<&str> = recent_history
        .iter()
        .map(|r| r.targets.emoji.as_str())
        .collect();
    let emoji = pick_mode_target(date, PlayMode::Emoji, pool, &emoji_used, &taken_today)?;

    Some(PlayDailyTargets {
        classic,
        screenshot,
        emoji,
    })
}

/// Numeric comparison cell combining status and directional hint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DirectionalCell {
    pub status: TileStatus,
    pub direction: CompareDirection,
}

/// Full attribute comparison for a Classic mode guess.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClassicComparison {
    pub genres: TileStatus,
    pub publisher: TileStatus,
    pub release_year: DirectionalCell,
    pub base_price_usd_cents: DirectionalCell,
    pub ever_free: TileStatus,
    pub size_or_launcher: DirectionalCell,
}

fn compare_genres(guess: &[String], target: &[String]) -> TileStatus {
    let g: HashSet<String> = guess
        .iter()
        .map(|s| s.trim().to_ascii_lowercase())
        .collect();
    let t: HashSet<String> = target
        .iter()
        .map(|s| s.trim().to_ascii_lowercase())
        .collect();
    if g == t && !g.is_empty() {
        TileStatus::Exact
    } else if g.iter().any(|item| t.contains(item)) {
        TileStatus::Partial
    } else {
        TileStatus::Miss
    }
}

fn compare_size_or_launcher(guess: &SizeOrLauncher, target: &SizeOrLauncher) -> DirectionalCell {
    match (guess, target) {
        (SizeOrLauncher::Size { bytes: g, .. }, SizeOrLauncher::Size { bytes: t, .. }) => {
            let direction = if t > g {
                CompareDirection::Higher
            } else if t < g {
                CompareDirection::Lower
            } else {
                CompareDirection::Match
            };
            let diff = g.abs_diff(*t);
            let close_relative = (*t as f64 * 0.20).round() as u64;
            let status = if diff <= SIZE_EXACT_TOLERANCE_BYTES {
                TileStatus::Exact
            } else if diff <= SIZE_CLOSE_ABSOLUTE_BYTES || diff <= close_relative {
                TileStatus::Close
            } else {
                TileStatus::Miss
            };
            DirectionalCell { status, direction }
        }
        (
            SizeOrLauncher::Launcher { launcher: g, .. },
            SizeOrLauncher::Launcher { launcher: t, .. },
        ) => {
            let status = if g.trim().eq_ignore_ascii_case(t.trim()) {
                TileStatus::Exact
            } else {
                TileStatus::Partial
            };
            DirectionalCell {
                status,
                direction: CompareDirection::None,
            }
        }
        _ => DirectionalCell {
            status: TileStatus::Miss,
            direction: CompareDirection::None,
        },
    }
}

/// Evaluates a single Classic guess against the target entry.
pub fn evaluate_classic_guess(guess: &PlayPoolEntry, target: &PlayPoolEntry) -> Value {
    let correct = guess.offer_id == target.offer_id;
    let genres = compare_genres(&guess.genres, &target.genres);
    let publisher = if guess
        .publisher
        .trim()
        .eq_ignore_ascii_case(target.publisher.trim())
    {
        TileStatus::Exact
    } else {
        TileStatus::Miss
    };

    let year_dir = if target.release_year > guess.release_year {
        CompareDirection::Higher
    } else if target.release_year < guess.release_year {
        CompareDirection::Lower
    } else {
        CompareDirection::Match
    };
    let year_diff = (target.release_year - guess.release_year).abs();
    let release_year = DirectionalCell {
        status: if year_diff == 0 {
            TileStatus::Exact
        } else if year_diff <= YEAR_CLOSE_DELTA {
            TileStatus::Close
        } else {
            TileStatus::Miss
        },
        direction: year_dir,
    };

    let price_dir = if target.base_price_usd_cents > guess.base_price_usd_cents {
        CompareDirection::Higher
    } else if target.base_price_usd_cents < guess.base_price_usd_cents {
        CompareDirection::Lower
    } else {
        CompareDirection::Match
    };
    let price_diff = (target.base_price_usd_cents - guess.base_price_usd_cents).abs();
    let base_price_usd_cents = DirectionalCell {
        status: if price_diff == 0 {
            TileStatus::Exact
        } else if guess.base_price_usd_cents > 0
            && target.base_price_usd_cents > 0
            && price_diff <= PRICE_CLOSE_CENTS
        {
            TileStatus::Close
        } else {
            TileStatus::Miss
        },
        direction: price_dir,
    };

    let ever_free = if guess.ever_free == target.ever_free {
        TileStatus::Exact
    } else {
        TileStatus::Miss
    };

    let size_or_launcher =
        compare_size_or_launcher(&guess.size_or_launcher, &target.size_or_launcher);
    let comparison = ClassicComparison {
        genres,
        publisher,
        release_year,
        base_price_usd_cents,
        ever_free,
        size_or_launcher,
    };

    json!({
        "offerId": guess.offer_id,
        "title": guess.title,
        "thumbnail": guess.thumbnail,
        "correct": correct,
        "attributes": {
            "genres": guess.genres,
            "publisher": guess.publisher,
            "releaseYear": guess.release_year,
            "basePriceUsdCents": guess.base_price_usd_cents,
            "everFree": guess.ever_free,
            "sizeOrLauncher": guess.size_or_launcher,
        },
        "comparison": comparison,
    })
}

/// Evaluates a simple title-match guess for Screenshot or Emoji mode.
pub fn evaluate_simple_guess(guess: &PlayPoolEntry, target: &PlayPoolEntry) -> Value {
    json!({
        "offerId": guess.offer_id,
        "title": guess.title,
        "thumbnail": guess.thumbnail,
        "correct": guess.offer_id == target.offer_id,
    })
}

/// Returns the unlocked progressive clues for `mode` given the count of wrong guesses so far.
pub fn build_mode_clues(mode: PlayMode, target: &PlayPoolEntry, wrong_guesses: usize) -> Value {
    match mode {
        PlayMode::Classic => {
            let tech_hint = if wrong_guesses >= 3 {
                Some(json!({
                    "engine": target.engine,
                    "techHighlights": target.tech_highlights,
                }))
            } else {
                None
            };
            let emoji_hint = if wrong_guesses >= 5 && !target.emojis.is_empty() {
                Some(&target.emojis[..target.emojis.len().min(2)])
            } else {
                None
            };
            json!({
                "techHint": tech_hint,
                "emojiHint": emoji_hint,
            })
        }
        PlayMode::Screenshot => {
            let genre_hint = if wrong_guesses >= 4 {
                Some(&target.genres)
            } else {
                None
            };
            let release_year_hint = if wrong_guesses >= 5 {
                Some(target.release_year)
            } else {
                None
            };
            json!({
                "screenshots": [],
                "totalScreenshots": PLAY_ARTWORK_STAGES,
                "genreHint": genre_hint,
                "releaseYearHint": release_year_hint,
            })
        }
        PlayMode::Emoji => {
            let visible = (2 + wrong_guesses).min(target.emojis.len());
            let genre_hint = if wrong_guesses >= 3 {
                Some(&target.genres)
            } else {
                None
            };
            let release_year_hint = if wrong_guesses >= 5 {
                Some(target.release_year)
            } else {
                None
            };
            json!({
                "emojis": &target.emojis[..visible],
                "totalEmojis": target.emojis.len(),
                "genreHint": genre_hint,
                "releaseYearHint": release_year_hint,
            })
        }
    }
}

/// Full reveal summary returned only once a round is won or exhausted.
pub fn reveal_payload(target: &PlayPoolEntry) -> Value {
    json!({
        "offerId": target.offer_id,
        "namespace": target.namespace,
        "title": target.title,
        "slug": target.slug,
        "thumbnail": target.thumbnail,
        "keyImage": target.artwork_url(),
        "genres": target.genres,
        "publisher": target.publisher,
        "developer": target.developer,
        "releaseYear": target.release_year,
        "basePriceUsdCents": target.base_price_usd_cents,
        "everFree": target.ever_free,
        "sizeOrLauncher": target.size_or_launcher,
        "engine": target.engine,
        "techHighlights": target.tech_highlights,
        "screenshots": target.screenshots,
        "emojis": target.emojis,
    })
}

/// Positioning parameters used to crop and zoom an artwork image server-side.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtworkCrop {
    pub stage: u8,
    pub zoom_percent: u8,
    pub img_w: u32,
    pub img_h: u32,
    pub left: i32,
    pub top: i32,
}

/// Computes deterministic server-side crop/zoom coordinates for a daily puzzle stage.
///
/// Stages `0..=5` keep the visible fraction capped at `85%` and anchor on a deterministic
/// upper-biased focus point derived from `date` and `offer_id`. Stage `6` returns the full
/// `100%` uncropped frame for completed rounds.
pub fn compute_artwork_crop(date: &str, offer_id: &str, stage: u8) -> ArtworkCrop {
    let clamped = stage.min(PLAY_ARTWORK_FULL_STAGE);
    let visible = PLAY_ARTWORK_VISIBLE_FRACTIONS[clamped as usize];
    let zoom_percent = (visible * 100.0).round() as u8;

    if clamped >= PLAY_ARTWORK_FULL_STAGE {
        return ArtworkCrop {
            stage: PLAY_ARTWORK_FULL_STAGE,
            zoom_percent: 100,
            img_w: PLAY_ARTWORK_WIDTH,
            img_h: PLAY_ARTWORK_HEIGHT,
            left: 0,
            top: 0,
        };
    }

    let mut hasher = Sha256::new();
    hasher.update(format!("egdata-play-artwork-focus:{date}:{offer_id}").as_bytes());
    let digest = hasher.finalize();
    let u1 = u16::from_be_bytes([digest[0], digest[1]]) as f64 / 65535.0;
    let u2 = u16::from_be_bytes([digest[2], digest[3]]) as f64 / 65535.0;
    let fx = 0.25 + u1 * 0.50;
    let fy = 0.22 + u2 * 0.43;

    let scale = 1.0 / visible;
    let img_w = (PLAY_ARTWORK_WIDTH as f64 * scale).round() as u32;
    let img_h = (PLAY_ARTWORK_HEIGHT as f64 * scale).round() as u32;
    let max_x = img_w.saturating_sub(PLAY_ARTWORK_WIDTH) as f64;
    let max_y = img_h.saturating_sub(PLAY_ARTWORK_HEIGHT) as f64;
    let offset_x = (fx * img_w as f64 - (PLAY_ARTWORK_WIDTH as f64 / 2.0))
        .round()
        .clamp(0.0, max_x) as i32;
    let offset_y = (fy * img_h as f64 - (PLAY_ARTWORK_HEIGHT as f64 / 2.0))
        .round()
        .clamp(0.0, max_y) as i32;

    ArtworkCrop {
        stage: clamped,
        zoom_percent,
        img_w,
        img_h,
        left: -offset_x,
        top: -offset_y,
    }
}

fn escape_html_attr(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            other => out.push(other),
        }
    }
    out
}

/// Builds HTML markup for Takumi to render a cropped/zoomed artwork frame.
pub fn render_artwork_crop_html(source_url: Option<&str>, crop: &ArtworkCrop) -> String {
    match source_url.map(str::trim).filter(|s| !s.is_empty()) {
        Some(url) => format!(
            r#"<div style="position:relative;width:{PLAY_ARTWORK_WIDTH}px;height:{PLAY_ARTWORK_HEIGHT}px;overflow:hidden;background-color:#0f131a;"><img src="{}" style="position:absolute;left:{}px;top:{}px;width:{}px;height:{}px;object-fit:cover;" /></div>"#,
            escape_html_attr(url),
            crop.left,
            crop.top,
            crop.img_w,
            crop.img_h,
        ),
        None => format!(
            r#"<div style="width:{PLAY_ARTWORK_WIDTH}px;height:{PLAY_ARTWORK_HEIGHT}px;background-color:#0f131a;"></div>"#
        ),
    }
}

fn artwork_hmac_key(secret: &str) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(format!("egdata-play-artwork-token-v1:{secret}").as_bytes());
    let digest = hasher.finalize();
    let mut key = [0u8; 32];
    key.copy_from_slice(&digest);
    key
}

/// Signs an opaque token identifying only `(date, stage)` without leaking offer ID or title.
pub fn sign_artwork_token(date: &str, stage: u8, secret: &str) -> String {
    let payload = format!("{date}:{stage}");
    let key = artwork_hmac_key(secret);
    let mac_bytes = match HmacSha256::new_from_slice(&key) {
        Ok(mut mac) => {
            mac.update(payload.as_bytes());
            mac.finalize().into_bytes()
        }
        Err(_) => return String::new(),
    };
    format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(payload.as_bytes()),
        URL_SAFE_NO_PAD.encode(&mac_bytes[..16]),
    )
}

/// Verifies an opaque artwork token and returns `(date, stage)` if authentic and in range.
pub fn verify_artwork_token(token: &str, secret: &str) -> Option<(String, u8)> {
    let (payload_b64, sig_b64) = token.trim().split_once('.')?;
    if sig_b64.contains('.') || payload_b64.is_empty() || sig_b64.is_empty() {
        return None;
    }
    let payload_bytes = URL_SAFE_NO_PAD.decode(payload_b64).ok()?;
    let provided_sig = URL_SAFE_NO_PAD.decode(sig_b64).ok()?;
    if provided_sig.len() != 16 {
        return None;
    }

    let key = artwork_hmac_key(secret);
    let mut mac = HmacSha256::new_from_slice(&key).ok()?;
    mac.update(&payload_bytes);
    let expected = mac.finalize().into_bytes();
    let mut diff = 0u8;
    for (a, b) in provided_sig.iter().zip(&expected[..16]) {
        diff |= a ^ b;
    }
    if diff != 0 {
        return None;
    }

    let payload = std::str::from_utf8(&payload_bytes).ok()?;
    let (date, stage_raw) = payload.split_once(':')?;
    if NaiveDate::parse_from_str(date, "%Y-%m-%d").is_err() {
        return None;
    }
    let stage = stage_raw.parse::<u8>().ok()?;
    if stage > PLAY_ARTWORK_FULL_STAGE {
        return None;
    }
    Some((date.to_string(), stage))
}

/// Encodes rendered artwork bytes for Redis caching.
pub fn encode_cached_image_bytes(bytes: &[u8]) -> String {
    STANDARD.encode(bytes)
}

/// Decodes cached artwork bytes previously encoded with [`encode_cached_image_bytes`].
pub fn decode_cached_image_bytes(raw: &str) -> Option<Vec<u8>> {
    STANDARD.decode(raw.trim()).ok()
}

/// Builds Screenshot/Artwork mode clues carrying only opaque signed zoom tokens (zero raw URLs).
pub fn build_screenshot_clues_with_tokens(
    date: &str,
    target: &PlayPoolEntry,
    wrong_guesses: usize,
    finished: bool,
    secret: &str,
) -> Value {
    let unlocked_stage = wrong_guesses.min((PLAY_ARTWORK_STAGES - 1) as usize) as u8;
    let mut tokens: Vec<String> = (0..=unlocked_stage)
        .map(|s| sign_artwork_token(date, s, secret))
        .collect();
    if finished {
        tokens.push(sign_artwork_token(date, PLAY_ARTWORK_FULL_STAGE, secret));
    }
    let current_stage = if finished {
        PLAY_ARTWORK_FULL_STAGE
    } else {
        unlocked_stage
    };
    let zoom_percent =
        (PLAY_ARTWORK_VISIBLE_FRACTIONS[current_stage as usize] * 100.0).round() as u8;
    let genre_hint = if wrong_guesses >= 4 {
        Some(&target.genres)
    } else {
        None
    };
    let release_year_hint = if wrong_guesses >= 5 {
        Some(target.release_year)
    } else {
        None
    };
    json!({
        "imageTokens": tokens,
        "currentStage": current_stage,
        "totalStages": PLAY_ARTWORK_STAGES,
        "zoomPercent": zoom_percent,
        "isFullReveal": finished,
        "screenshots": [],
        "totalScreenshots": PLAY_ARTWORK_STAGES,
        "genreHint": genre_hint,
        "releaseYearHint": release_year_hint,
    })
}

/// Result of evaluating a sequence of guesses for one mode and date.
#[derive(Debug, Clone, PartialEq)]
pub struct EvaluatedProgress {
    pub status: &'static str,
    pub attempts: usize,
    pub max_guesses: usize,
    pub wrong_guesses: usize,
    pub guesses: Vec<Value>,
    pub clues: Value,
    pub reveal: Option<Value>,
}

/// Evaluates an ordered list of guesses against `target`, capping at win or `max_guesses`.
pub fn evaluate_guess_history(
    mode: PlayMode,
    target: &PlayPoolEntry,
    guesses: &[&PlayPoolEntry],
) -> EvaluatedProgress {
    let max_guesses = mode.max_guesses();
    let mut rows = Vec::new();
    let mut won = false;
    let mut wrong_guesses = 0usize;

    for guess in guesses.iter().take(max_guesses) {
        let is_correct = guess.offer_id == target.offer_id;
        let row = match mode {
            PlayMode::Classic => evaluate_classic_guess(guess, target),
            PlayMode::Screenshot | PlayMode::Emoji => evaluate_simple_guess(guess, target),
        };
        rows.push(row);
        if is_correct {
            won = true;
            break;
        }
        wrong_guesses += 1;
    }

    let attempts = rows.len();
    let status = if won {
        "won"
    } else if attempts >= max_guesses {
        "lost"
    } else {
        "playing"
    };
    let reveal = if status == "playing" {
        None
    } else {
        Some(reveal_payload(target))
    };
    let clues = build_mode_clues(mode, target, wrong_guesses);

    EvaluatedProgress {
        status,
        attempts,
        max_guesses,
        wrong_guesses,
        guesses: rows,
        clues,
        reveal,
    }
}

/// Per-mode aggregate statistics and UTC streak tracking for a user.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModeStats {
    pub played: u64,
    pub won: u64,
    pub current_streak: u64,
    pub max_streak: u64,
    pub last_completed_date: Option<String>,
    pub last_won_date: Option<String>,
    pub guess_distribution: BTreeMap<String, u32>,
}

/// Applies one completed round to `stats` in chronological order.
pub fn record_mode_completion(stats: &mut ModeStats, date: NaiveDate, won: bool, attempts: usize) {
    let date_str = date.format("%Y-%m-%d").to_string();
    if let Some(last) = stats.last_completed_date.as_deref()
        && let Ok(last_date) = NaiveDate::parse_from_str(last, "%Y-%m-%d")
        && date <= last_date
    {
        return;
    }

    stats.played += 1;
    stats.last_completed_date = Some(date_str.clone());

    if won {
        stats.won += 1;
        let continues = stats
            .last_won_date
            .as_deref()
            .and_then(|raw| NaiveDate::parse_from_str(raw, "%Y-%m-%d").ok())
            .is_some_and(|prev| prev + Duration::days(1) == date);
        stats.current_streak = if continues {
            stats.current_streak + 1
        } else {
            1
        };
        if stats.current_streak > stats.max_streak {
            stats.max_streak = stats.current_streak;
        }
        stats.last_won_date = Some(date_str);
        *stats
            .guess_distribution
            .entry(attempts.to_string())
            .or_insert(0) += 1;
    } else {
        stats.current_streak = 0;
    }
}

/// Recomputes exact mode stats from an arbitrary list of `(date, won, attempts)` completions.
pub fn recompute_mode_stats(completions: &[(NaiveDate, bool, usize)]) -> ModeStats {
    let mut dedup: BTreeMap<NaiveDate, (bool, usize)> = BTreeMap::new();
    for &(date, won, attempts) in completions {
        dedup.entry(date).or_insert((won, attempts));
    }
    let mut stats = ModeStats::default();
    for (date, (won, attempts)) in dedup {
        record_mode_completion(&mut stats, date, won, attempts);
    }
    stats
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_entry(id: &str, title: &str) -> PlayPoolEntry {
        PlayPoolEntry {
            offer_id: id.into(),
            namespace: format!("ns-{id}"),
            title: title.into(),
            slug: Some(id.into()),
            thumbnail: Some(format!("https://cdn.example/{id}.jpg")),
            key_image: Some(format!("https://cdn.example/{id}-wide.jpg")),
            rank_score: 500,
            enabled: true,
            genres: vec!["Action".into(), "RPG".into()],
            publisher: "Warner Bros. Games".into(),
            developer: Some("Avalanche Software".into()),
            release_year: 2023,
            base_price_usd_cents: 5999,
            ever_free: true,
            size_or_launcher: SizeOrLauncher::size(88_000_000_000),
            engine: Some("Unreal".into()),
            tech_highlights: vec!["Wwise".into()],
            screenshots: vec![
                "https://s/1.jpg".into(),
                "https://s/2.jpg".into(),
                "https://s/3.jpg".into(),
            ],
            emojis: vec![
                "🚂".into(),
                "🦉".into(),
                "🧪".into(),
                "🧹".into(),
                "⚡".into(),
            ],
        }
    }

    #[test]
    fn mode_helpers_and_dates() {
        assert_eq!(PlayMode::parse("Classic"), Some(PlayMode::Classic));
        assert_eq!(PlayMode::parse("screenshot"), Some(PlayMode::Screenshot));
        assert_eq!(PlayMode::parse("EMOJI"), Some(PlayMode::Emoji));
        assert_eq!(PlayMode::parse("invalid"), None);
        assert_eq!(PlayMode::Classic.max_guesses(), 8);
        assert_eq!(PlayMode::Screenshot.max_guesses(), 6);
        assert_eq!(PlayMode::Emoji.max_guesses(), 6);
        assert_eq!(PlayMode::Emoji.as_str(), "emoji");

        let epoch = play_epoch_date();
        let day3 = epoch + Duration::days(2);
        assert_eq!(puzzle_number_for_date(epoch), Some(1));
        assert_eq!(puzzle_number_for_date(day3), Some(3));
        assert_eq!(puzzle_number_for_date(epoch - Duration::days(1)), None);

        assert_eq!(parse_play_date(None, day3).unwrap(), day3);
        assert_eq!(
            parse_play_date(Some("2026-12-27"), day3).unwrap(),
            epoch + Duration::days(1)
        );
        assert!(parse_play_date(Some(""), day3).is_err());
        assert!(parse_play_date(Some("not-a-date"), day3).is_err());
        assert!(parse_play_date(Some("2026-12-25"), day3).is_err());
        assert!(parse_play_date(Some("2026-12-30"), day3).is_err());
        assert_eq!(next_reset_at(epoch), "2026-12-27T00:00:00Z");
    }

    #[test]
    fn daily_selection_is_deterministic_distinct_and_avoids_repeats() {
        let pool: Vec<PlayPoolEntry> = (0..6)
            .map(|i| sample_entry(&format!("id-{i}"), &format!("Game {i}")))
            .collect();
        let date = play_epoch_date();
        let first = select_daily_targets(date, &pool, &[]).unwrap();
        let second = select_daily_targets(date, &pool, &[]).unwrap();
        assert_eq!(first, second);
        assert_ne!(first.classic, first.screenshot);
        assert_ne!(first.classic, first.emoji);
        assert_ne!(first.screenshot, first.emoji);

        let history = vec![PlayDailyRecord {
            date: "2026-12-26".into(),
            puzzle_number: 1,
            targets: first.clone(),
            stats: BTreeMap::new(),
        }];
        let next = select_daily_targets(date + Duration::days(1), &pool, &history).unwrap();
        assert_ne!(next.classic, first.classic);
        assert_ne!(next.screenshot, first.screenshot);
        assert_ne!(next.emoji, first.emoji);

        // Fallback works when all eligible entries were already used
        let tiny_pool = vec![sample_entry("only-1", "One")];
        let fallback = select_daily_targets(date, &tiny_pool, &[]).unwrap();
        assert_eq!(fallback.classic, "only-1");
        assert_eq!(fallback.screenshot, "only-1");
        assert_eq!(fallback.emoji, "only-1");

        // Disabled or incomplete pool returns None
        let mut bad = sample_entry("bad", "Bad");
        bad.enabled = false;
        assert!(select_daily_targets(date, &[bad], &[]).is_none());
    }

    #[test]
    fn classic_comparison_covers_exact_partial_close_miss_and_launchers() {
        let target = sample_entry("target", "Hogwarts Legacy");

        // Exact win
        let exact = evaluate_classic_guess(&target, &target);
        assert_eq!(exact["correct"], true);
        assert_eq!(exact["comparison"]["genres"], "exact");
        assert_eq!(exact["comparison"]["publisher"], "exact");
        assert_eq!(exact["comparison"]["releaseYear"]["direction"], "match");
        assert_eq!(
            exact["comparison"]["basePriceUsdCents"]["direction"],
            "match"
        );
        assert_eq!(exact["comparison"]["everFree"], "exact");
        assert_eq!(exact["comparison"]["sizeOrLauncher"]["status"], "exact");
        assert_eq!(exact["comparison"]["sizeOrLauncher"]["direction"], "match");

        // Partial genre, close year (+2 -> higher), close price (+$10 -> higher), close size (<=20% -> higher)
        let mut close_guess = sample_entry("close", "Other");
        close_guess.genres = vec!["RPG".into(), "Indie".into()];
        close_guess.publisher = "Other Pub".into();
        close_guess.release_year = 2021;
        close_guess.base_price_usd_cents = 4999;
        close_guess.ever_free = false;
        close_guess.size_or_launcher = SizeOrLauncher::size(75_000_000_000);
        let close = evaluate_classic_guess(&close_guess, &target);
        assert_eq!(close["correct"], false);
        assert_eq!(close["comparison"]["genres"], "partial");
        assert_eq!(close["comparison"]["publisher"], "miss");
        assert_eq!(close["comparison"]["releaseYear"]["status"], "close");
        assert_eq!(close["comparison"]["releaseYear"]["direction"], "higher");
        assert_eq!(close["comparison"]["basePriceUsdCents"]["status"], "close");
        assert_eq!(
            close["comparison"]["basePriceUsdCents"]["direction"],
            "higher"
        );
        assert_eq!(close["comparison"]["everFree"], "miss");
        assert_eq!(close["comparison"]["sizeOrLauncher"]["status"], "close");
        assert_eq!(close["comparison"]["sizeOrLauncher"]["direction"], "higher");

        // Misses + free vs paid + size vs launcher + lower directions
        let mut miss_guess = sample_entry("miss", "Third");
        miss_guess.genres = vec!["Sports".into()];
        miss_guess.release_year = 2026;
        miss_guess.base_price_usd_cents = 0;
        miss_guess.size_or_launcher = SizeOrLauncher::launcher("EA App");
        let miss = evaluate_classic_guess(&miss_guess, &target);
        assert_eq!(miss["comparison"]["genres"], "miss");
        assert_eq!(miss["comparison"]["releaseYear"]["status"], "miss");
        assert_eq!(miss["comparison"]["releaseYear"]["direction"], "lower");
        assert_eq!(miss["comparison"]["basePriceUsdCents"]["status"], "miss");
        assert_eq!(
            miss["comparison"]["basePriceUsdCents"]["direction"],
            "higher"
        );
        assert_eq!(miss["comparison"]["sizeOrLauncher"]["status"], "miss");
        assert_eq!(miss["comparison"]["sizeOrLauncher"]["direction"], "none");

        // Launcher vs launcher exact & partial
        let ea = SizeOrLauncher::launcher("EA App");
        let hoyo = SizeOrLauncher::launcher("HoYoPlay");
        assert_eq!(compare_size_or_launcher(&ea, &ea).status, TileStatus::Exact);
        assert_eq!(
            compare_size_or_launcher(&ea, &hoyo).status,
            TileStatus::Partial
        );

        // Size vs size exact within 1 GB, miss when far
        assert_eq!(
            compare_size_or_launcher(
                &SizeOrLauncher::size(88_500_000_000),
                &target.size_or_launcher
            ),
            DirectionalCell {
                status: TileStatus::Exact,
                direction: CompareDirection::Lower
            }
        );
        assert_eq!(
            compare_size_or_launcher(
                &SizeOrLauncher::size(10_000_000_000),
                &target.size_or_launcher
            ),
            DirectionalCell {
                status: TileStatus::Miss,
                direction: CompareDirection::Higher
            }
        );
    }

    #[test]
    fn progressive_clues_and_guess_history() {
        let target = sample_entry("t", "Target");
        let wrong = sample_entry("w", "Wrong");

        let classic_2 = build_mode_clues(PlayMode::Classic, &target, 2);
        assert!(classic_2.get("developer").is_none());
        assert!(classic_2["techHint"].is_null());
        assert!(classic_2["emojiHint"].is_null());

        let classic_3 = build_mode_clues(PlayMode::Classic, &target, 3);
        assert!(classic_3.get("developer").is_none());
        assert_eq!(classic_3["techHint"]["engine"], "Unreal");
        assert!(classic_3["emojiHint"].is_null());

        assert!(build_mode_clues(PlayMode::Classic, &target, 4)["emojiHint"].is_null());

        let classic_5 = build_mode_clues(PlayMode::Classic, &target, 5);
        assert!(classic_5.get("developer").is_none());
        assert_eq!(classic_5["techHint"]["engine"], "Unreal");
        assert_eq!(classic_5["emojiHint"], json!(["🚂", "🦉"]));

        let shot_clues = build_mode_clues(PlayMode::Screenshot, &target, 0);
        assert_eq!(shot_clues["screenshots"].as_array().unwrap().len(), 0);
        assert_eq!(shot_clues["totalScreenshots"], PLAY_ARTWORK_STAGES);
        assert_eq!(
            build_mode_clues(PlayMode::Screenshot, &target, 4)["genreHint"],
            json!(["Action", "RPG"])
        );
        assert_eq!(
            build_mode_clues(PlayMode::Screenshot, &target, 5)["releaseYearHint"],
            2023
        );

        assert_eq!(
            build_mode_clues(PlayMode::Emoji, &target, 0)["emojis"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        assert_eq!(
            build_mode_clues(PlayMode::Emoji, &target, 3)["genreHint"],
            json!(["Action", "RPG"])
        );
        assert_eq!(
            build_mode_clues(PlayMode::Emoji, &target, 5)["releaseYearHint"],
            2023
        );

        let playing = evaluate_guess_history(PlayMode::Emoji, &target, &[&wrong]);
        assert_eq!(playing.status, "playing");
        assert!(playing.reveal.is_none());
        assert_eq!(playing.wrong_guesses, 1);

        let won = evaluate_guess_history(PlayMode::Emoji, &target, &[&wrong, &target, &wrong]);
        assert_eq!(won.status, "won");
        assert_eq!(won.attempts, 2);
        assert!(won.reveal.is_some());

        let lost_list = [&wrong, &wrong, &wrong, &wrong, &wrong, &wrong];
        let lost = evaluate_guess_history(PlayMode::Screenshot, &target, &lost_list);
        assert_eq!(lost.status, "lost");
        assert_eq!(lost.attempts, 6);
        assert!(lost.reveal.is_some());
    }

    #[test]
    fn streak_recomputation_and_counters() {
        let d1 = NaiveDate::from_ymd_opt(2026, 12, 26).unwrap();
        let d2 = NaiveDate::from_ymd_opt(2026, 12, 27).unwrap();
        let d3 = NaiveDate::from_ymd_opt(2026, 12, 28).unwrap();
        let d5 = NaiveDate::from_ymd_opt(2026, 12, 30).unwrap();

        let stats = recompute_mode_stats(&[
            (d5, true, 2),
            (d2, true, 4),
            (d1, true, 3),
            (d1, false, 8), // duplicate ignored
            (d3, false, 6),
        ]);
        assert_eq!(stats.played, 4);
        assert_eq!(stats.won, 3);
        assert_eq!(stats.current_streak, 1);
        assert_eq!(stats.max_streak, 2);
        assert_eq!(stats.last_completed_date.as_deref(), Some("2026-12-30"));
        assert_eq!(stats.last_won_date.as_deref(), Some("2026-12-30"));
        assert_eq!(stats.guess_distribution.get("3"), Some(&1));

        let mut counters = PlayDailyModeCounters::default();
        assert_eq!(counters.average_guesses(), None);
        counters.solves = 2;
        counters.failures = 1;
        counters.total_guesses = 10;
        assert_eq!(counters.average_guesses(), Some(3.33));
        assert_eq!(counters.to_json()["avgGuesses"], 3.33);
    }

    #[test]
    fn artwork_crop_tokens_html_and_clues() {
        let s0 = compute_artwork_crop("2026-12-26", "offer-1", 0);
        let s0_repeat = compute_artwork_crop("2026-12-26", "offer-1", 0);
        assert_eq!(s0, s0_repeat);
        assert_eq!(s0.zoom_percent, 22);
        assert!(s0.img_w > PLAY_ARTWORK_WIDTH);
        assert!(s0.img_h > PLAY_ARTWORK_HEIGHT);
        assert!(s0.left <= 0 && s0.top <= 0);
        assert!(s0.left >= -(s0.img_w as i32 - PLAY_ARTWORK_WIDTH as i32));
        assert!(s0.top >= -(s0.img_h as i32 - PLAY_ARTWORK_HEIGHT as i32));

        let s5 = compute_artwork_crop("2026-12-26", "offer-1", 5);
        assert_eq!(s5.zoom_percent, 85);
        assert!(s5.img_w < s0.img_w);

        let full = compute_artwork_crop("2026-12-26", "offer-1", 99);
        assert_eq!(full.stage, PLAY_ARTWORK_FULL_STAGE);
        assert_eq!(full.zoom_percent, 100);
        assert_eq!(full.img_w, PLAY_ARTWORK_WIDTH);
        assert_eq!(full.img_h, PLAY_ARTWORK_HEIGHT);
        assert_eq!((full.left, full.top), (0, 0));

        let html = render_artwork_crop_html(Some("https://cdn.example/a?x=1&y=\"2\""), &s0);
        assert!(html.contains("&amp;y=&quot;2&quot;"));
        assert!(html.contains("overflow:hidden"));
        let fallback_html = render_artwork_crop_html(None, &s0);
        assert!(!fallback_html.contains("<img"));

        let secret = "super-secret-artwork-signing-key-32b";
        let tok = sign_artwork_token("2026-12-26", 2, secret);
        assert!(!tok.contains("offer-1"));
        assert_eq!(
            verify_artwork_token(&tok, secret),
            Some(("2026-12-26".into(), 2))
        );
        assert!(verify_artwork_token(&tok, "wrong-secret").is_none());
        assert!(verify_artwork_token(&format!("{tok}.extra"), secret).is_none());
        assert!(verify_artwork_token("not-a-token", secret).is_none());
        let bad_stage = sign_artwork_token("2026-12-26", 7, secret);
        assert!(verify_artwork_token(&bad_stage, secret).is_none());
        let bad_date = sign_artwork_token("2026-99-99", 0, secret);
        assert!(verify_artwork_token(&bad_date, secret).is_none());
        // Tampered payload
        let (_, sig) = tok.split_once('.').unwrap();
        let forged_payload = URL_SAFE_NO_PAD.encode(b"2026-12-26:6");
        assert!(verify_artwork_token(&format!("{forged_payload}.{sig}"), secret).is_none());

        let encoded = encode_cached_image_bytes(b"RIFFtestWEBP");
        assert_eq!(
            decode_cached_image_bytes(&encoded).as_deref(),
            Some(b"RIFFtestWEBP".as_slice())
        );
        assert!(decode_cached_image_bytes("!!!not-base64!!!").is_none());

        let entry = sample_entry("secret-game", "Secret Game");
        let playing = build_screenshot_clues_with_tokens("2026-12-26", &entry, 2, false, secret);
        assert_eq!(playing["imageTokens"].as_array().unwrap().len(), 3);
        assert_eq!(playing["currentStage"], 2);
        assert_eq!(playing["zoomPercent"], 44);
        assert_eq!(playing["isFullReveal"], false);
        assert_eq!(playing["screenshots"].as_array().unwrap().len(), 0);
        let playing_str = playing.to_string();
        assert!(!playing_str.contains("cdn.example"));
        assert!(!playing_str.contains("secret-game"));

        let finished = build_screenshot_clues_with_tokens("2026-12-26", &entry, 5, true, secret);
        assert_eq!(finished["imageTokens"].as_array().unwrap().len(), 7);
        assert_eq!(finished["currentStage"], 6);
        assert_eq!(finished["zoomPercent"], 100);
        assert_eq!(finished["isFullReveal"], true);
        assert_eq!(finished["genreHint"], json!(["Action", "RPG"]));
        assert_eq!(finished["releaseYearHint"], 2023);
        assert_eq!(
            reveal_payload(&entry)["keyImage"],
            "https://cdn.example/secret-game-wide.jpg"
        );

        // Blank/whitespace image fields must not make an entry eligible for Screenshot/Artwork mode.
        let mut blank_art = sample_entry("blank-art", "Blank Art");
        blank_art.key_image = Some("   ".into());
        blank_art.screenshots = vec!["".into(), "  ".into()];
        blank_art.thumbnail = None;
        assert!(blank_art.artwork_url().is_none());
        assert!(!blank_art.is_eligible_for(PlayMode::Screenshot));
    }
}

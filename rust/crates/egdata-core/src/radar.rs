//! Activity radar & shadow-drop detection: burst-sweep noise suppression and
//! multi-source signal scoring across changelogs, builds, staging offers, and achievement sets.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use chrono::{DateTime, Duration, SecondsFormat};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::build_inspector::diff_build_technologies;
use crate::builds::{BuildDocument, effective_build_platform};

const SWEEP_WINDOW_MS: i64 = 60_000;
const SWEEP_DISTINCT_CONTEXT_THRESHOLD: usize = 5;
const DORMANT_BUILD_DAYS_THRESHOLD: i64 = 90;
const METADATA_BURST_FIELD_THRESHOLD: usize = 5;

const WEIGHT_STAGING_OR_UNRELEASED: u32 = 35;
const WEIGHT_OFFER_INSERTED: u32 = 30;
const WEIGHT_RELEASE_DATE_SHIFT: u32 = 25;
const WEIGHT_METADATA_BURST: u32 = 10;
const WEIGHT_DORMANT_BUILD_REVIVAL: u32 = 40;
const WEIGHT_NEW_BUILD_OBSERVED: u32 = 20;
const WEIGHT_STAGING_BRANCH_BUILD: u32 = 15;
const WEIGHT_BUILD_TECH_CHANGE: u32 = 15;
const WEIGHT_ACHIEVEMENT_SET_ACTIVITY: u32 = 25;

/// Signal lens controlling which scored entities appear in the radar feed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RadarLens {
    All,
    Unreleased,
    Dormant,
    Builds,
}

impl RadarLens {
    /// Parse a lens query value into a [`RadarLens`].
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "all" => Some(Self::All),
            "unreleased" => Some(Self::Unreleased),
            "dormant" => Some(Self::Dormant),
            "builds" => Some(Self::Builds),
            _ => None,
        }
    }

    /// Canonical lowercase wire name for the lens.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Unreleased => "unreleased",
            Self::Dormant => "dormant",
            Self::Builds => "builds",
        }
    }
}

/// Single field mutation inside a changelog document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RadarChangelogFieldChange {
    pub change_type: String,
    pub field: String,
}

/// Normalized changelog entry input to the burst-sweep suppressor and radar scorer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RadarChangelogEntry {
    pub id: String,
    pub timestamp_ms: i64,
    pub context_type: String,
    pub context_id: String,
    pub changes: Vec<RadarChangelogFieldChange>,
}

/// Per-entry classification emitted by [`suppress_changelog_sweeps`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SuppressedEntryStatus {
    pub index: usize,
    pub suppressed_sweep: bool,
    pub zero_signal_noise: bool,
}

impl SuppressedEntryStatus {
    /// Returns `true` when the entry should be excluded from signal scoring.
    pub fn is_excluded(&self) -> bool {
        self.suppressed_sweep || self.zero_signal_noise
    }
}

/// Output of [`suppress_changelog_sweeps`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SweepSuppressionResult {
    pub statuses: Vec<SuppressedEntryStatus>,
    pub suppressed_sweep_events: usize,
}

type ChangeSignature = (String, BTreeSet<String>);

fn canonical_change_signature(entry: &RadarChangelogEntry) -> ChangeSignature {
    let context_type = entry.context_type.trim().to_ascii_lowercase();
    let pairs: BTreeSet<String> = entry
        .changes
        .iter()
        .filter_map(|change| {
            let field = change.field.trim();
            if field.is_empty() {
                return None;
            }
            let kind = change.change_type.trim().to_ascii_lowercase();
            Some(format!("{kind}:{field}"))
        })
        .collect();
    (context_type, pairs)
}

fn is_last_modified_only(entry: &RadarChangelogEntry, sig: &ChangeSignature) -> bool {
    sig.1.is_empty()
        || entry
            .changes
            .iter()
            .filter(|change| !change.field.trim().is_empty())
            .all(|change| change.field.trim().eq_ignore_ascii_case("lastModifiedDate"))
}

/// Suppresses store-wide automated changelog sweeps (`>= 5` distinct `context_id`s sharing the
/// exact same canonical `change_signature` within a 60-second bucket) and flags solo
/// `lastModifiedDate`-only mutations as zero-signal noise.
pub fn suppress_changelog_sweeps(entries: &[RadarChangelogEntry]) -> SweepSuppressionResult {
    let mut groups: HashMap<(i64, ChangeSignature), (HashSet<String>, Vec<usize>)> = HashMap::new();
    let mut zero_noise_flags = vec![false; entries.len()];

    for (index, entry) in entries.iter().enumerate() {
        let bucket = entry.timestamp_ms.div_euclid(SWEEP_WINDOW_MS);
        let sig = canonical_change_signature(entry);
        zero_noise_flags[index] = is_last_modified_only(entry, &sig);
        let group = groups.entry((bucket, sig)).or_default();
        group.0.insert(entry.context_id.trim().to_string());
        group.1.push(index);
    }

    let mut suppressed_flags = vec![false; entries.len()];
    let mut suppressed_sweep_events = 0usize;
    for (_, (distinct_contexts, indices)) in groups {
        if distinct_contexts.len() >= SWEEP_DISTINCT_CONTEXT_THRESHOLD {
            suppressed_sweep_events += indices.len();
            for index in indices {
                suppressed_flags[index] = true;
            }
        }
    }

    let statuses = (0..entries.len())
        .map(|index| SuppressedEntryStatus {
            index,
            suppressed_sweep: suppressed_flags[index],
            zero_signal_noise: zero_noise_flags[index],
        })
        .collect();

    SweepSuppressionResult {
        statuses,
        suppressed_sweep_events,
    }
}

/// Build observation input paired with its optional previous build and resolved offer ID.
#[derive(Debug, Clone)]
pub struct RadarBuildInput {
    pub build: BuildDocument,
    pub previous_build: Option<BuildDocument>,
    pub linked_offer_id: Option<String>,
}

/// Achievement-set creation/update input within the radar window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RadarAchievementSetInput {
    pub achievement_set_id: String,
    pub sandbox_id: String,
    pub is_base: bool,
    pub achievement_count: usize,
    pub timestamp_ms: i64,
}

/// Hydrated offer record (from `offers` and/or `offers_staging`) used for linking and scoring.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RadarOfferRecord {
    pub id: String,
    pub namespace: String,
    pub title: String,
    pub offer_type: Option<String>,
    pub url_slug: Option<String>,
    pub unsearchable: bool,
    pub pre_purchase: bool,
    pub release_date_ms: Option<i64>,
    pub pc_release_date_ms: Option<i64>,
    pub viewable_date_ms: Option<i64>,
    pub is_staging: bool,
}

/// Individual scored signal contributing to a radar entity.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RadarSignal {
    pub kind: String,
    pub weight: u32,
    pub timestamp: String,
    pub summary: String,
    pub details: Value,
}

/// Lightweight hydrated offer metadata attached to a radar entity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RadarOfferSummary {
    pub id: String,
    pub namespace: String,
    pub title: String,
    pub offer_type: Option<String>,
    pub url_slug: Option<String>,
    pub unsearchable: bool,
    pub release_date: Option<String>,
    pub is_staging: bool,
}

/// Ranked activity radar item emitted by [`evaluate_radar`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RadarItem {
    pub entity_id: String,
    pub entity_type: String,
    pub namespace: Option<String>,
    pub title: Option<String>,
    pub score: u32,
    pub latest_activity_at: String,
    pub categories: Vec<String>,
    pub signals: Vec<RadarSignal>,
    pub offer: Option<RadarOfferSummary>,
}

/// Complete pure input bundle to [`evaluate_radar`].
#[derive(Debug, Clone)]
pub struct RadarInput {
    pub now_ms: i64,
    pub lens: RadarLens,
    pub limit: usize,
    pub changelogs: Vec<RadarChangelogEntry>,
    pub builds: Vec<RadarBuildInput>,
    pub achievement_sets: Vec<RadarAchievementSetInput>,
    pub offers: Vec<RadarOfferRecord>,
    pub item_to_offer: HashMap<String, String>,
    pub app_to_offer: HashMap<String, String>,
}

/// Output of [`evaluate_radar`] containing ranked items and scan counters.
#[derive(Debug, Clone, PartialEq)]
pub struct RadarOutput {
    pub items: Vec<RadarItem>,
    pub scanned_changelogs: usize,
    pub suppressed_sweep_events: usize,
    pub scanned_builds: usize,
    pub scanned_achievement_sets: usize,
}

/// Format a millisecond UTC timestamp as RFC 3339 with millisecond precision.
pub fn format_ms_utc(ms: i64) -> String {
    DateTime::from_timestamp_millis(ms)
        .unwrap_or(DateTime::UNIX_EPOCH)
        .to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// Deterministic preference key for choosing a representative offer when linking by item/namespace.
pub fn offer_priority_key(offer: &RadarOfferRecord) -> (u8, bool, &str) {
    let type_rank = match offer.offer_type.as_deref() {
        Some("BASE_GAME") if !offer.pre_purchase => 0,
        Some("BASE_GAME") => 1,
        Some("EDITION") if !offer.pre_purchase => 2,
        Some("DLC") => 3,
        _ => 4,
    };
    (type_rank, offer.is_staging, offer.id.as_str())
}

struct EntityAcc<'a> {
    entity_id: String,
    entity_type: String,
    namespace: Option<String>,
    offer: Option<&'a RadarOfferRecord>,
    latest_activity_ms: i64,
    categories: BTreeSet<String>,
    signals: BTreeMap<String, RadarSignal>,
    signal_ts: BTreeMap<String, i64>,
    signal_dormant_days: i64,
}

impl<'a> EntityAcc<'a> {
    fn new(
        entity_id: String,
        entity_type: String,
        namespace: Option<String>,
        offer: Option<&'a RadarOfferRecord>,
        ts_ms: i64,
    ) -> Self {
        Self {
            entity_id,
            entity_type,
            namespace,
            offer,
            latest_activity_ms: ts_ms,
            categories: BTreeSet::new(),
            signals: BTreeMap::new(),
            signal_ts: BTreeMap::new(),
            signal_dormant_days: -1,
        }
    }

    fn touch(&mut self, ts_ms: i64) {
        if ts_ms > self.latest_activity_ms {
            self.latest_activity_ms = ts_ms;
        }
    }

    fn add_signal(
        &mut self,
        kind: &str,
        weight: u32,
        ts_ms: i64,
        summary: String,
        details: Value,
        cats: &[&str],
    ) {
        for cat in cats {
            self.categories.insert((*cat).to_string());
        }
        let should_replace = self
            .signal_ts
            .get(kind)
            .is_none_or(|prev_ts| ts_ms >= *prev_ts);
        if should_replace {
            self.signal_ts.insert(kind.to_string(), ts_ms);
            self.signals.insert(
                kind.to_string(),
                RadarSignal {
                    kind: kind.to_string(),
                    weight,
                    timestamp: format_ms_utc(ts_ms),
                    summary,
                    details,
                },
            );
        }
    }
}

fn is_release_date_field(field: &str) -> bool {
    matches!(
        field,
        "releaseDate" | "pcReleaseDate" | "viewableDate" | "effectiveDate"
    )
}

fn resolve_entity_key<'a>(
    context_type: &str,
    context_id: &str,
    offer_by_id: &HashMap<&str, &'a RadarOfferRecord>,
    best_offer_by_ns: &HashMap<&str, &'a RadarOfferRecord>,
    item_to_offer: &HashMap<String, String>,
    app_to_offer: &HashMap<String, String>,
) -> (String, String, Option<String>, Option<&'a RadarOfferRecord>) {
    let ctx_lower = context_type.trim().to_ascii_lowercase();
    let trimmed_id = context_id.trim();
    match ctx_lower.as_str() {
        "offer" => {
            let offer = offer_by_id.get(trimmed_id).copied();
            let ns = offer.map(|o| o.namespace.clone());
            (trimmed_id.to_string(), "offer".to_string(), ns, offer)
        }
        "item" => {
            if let Some(offer_id) = item_to_offer.get(trimmed_id) {
                let offer = offer_by_id.get(offer_id.as_str()).copied();
                let ns = offer.map(|o| o.namespace.clone());
                return (offer_id.clone(), "offer".to_string(), ns, offer);
            }
            (trimmed_id.to_string(), "item".to_string(), None, None)
        }
        "asset" | "build" => {
            if let Some(offer_id) = app_to_offer.get(trimmed_id) {
                let offer = offer_by_id.get(offer_id.as_str()).copied();
                let ns = offer.map(|o| o.namespace.clone());
                return (offer_id.clone(), "offer".to_string(), ns, offer);
            }
            (trimmed_id.to_string(), ctx_lower, None, None)
        }
        "sandbox" | "namespace" => {
            if let Some(offer) = best_offer_by_ns.get(trimmed_id).copied() {
                return (
                    offer.id.clone(),
                    "offer".to_string(),
                    Some(offer.namespace.clone()),
                    Some(offer),
                );
            }
            (
                trimmed_id.to_string(),
                "sandbox".to_string(),
                Some(trimmed_id.to_string()),
                None,
            )
        }
        other => (
            trimmed_id.to_string(),
            if other.is_empty() {
                "unknown".to_string()
            } else {
                other.to_string()
            },
            None,
            None,
        ),
    }
}

/// Evaluates suppressed changelogs, builds, achievement sets, and offer hydration into ranked
/// [`RadarItem`] entries filtered by `input.lens`.
pub fn evaluate_radar(input: RadarInput) -> RadarOutput {
    let scanned_changelogs = input.changelogs.len();
    let scanned_builds = input.builds.len();
    let scanned_achievement_sets = input.achievement_sets.len();

    let suppression = suppress_changelog_sweeps(&input.changelogs);

    let mut offer_by_id: HashMap<&str, &RadarOfferRecord> = HashMap::new();
    let mut best_offer_by_ns: HashMap<&str, &RadarOfferRecord> = HashMap::new();
    for offer in &input.offers {
        if offer.id.is_empty() {
            continue;
        }
        offer_by_id.insert(offer.id.as_str(), offer);
        if !offer.namespace.is_empty() {
            best_offer_by_ns
                .entry(offer.namespace.as_str())
                .and_modify(|existing| {
                    if offer_priority_key(offer) < offer_priority_key(existing) {
                        *existing = offer;
                    }
                })
                .or_insert(offer);
        }
    }

    let mut entities: HashMap<(String, String), EntityAcc<'_>> = HashMap::new();

    // 1. Score non-suppressed, non-zero-signal changelog entries.
    for status in &suppression.statuses {
        if status.is_excluded() {
            continue;
        }
        let entry = &input.changelogs[status.index];
        if entry.context_id.trim().is_empty() {
            continue;
        }

        let (entity_id, entity_type, ns, offer) = resolve_entity_key(
            &entry.context_type,
            &entry.context_id,
            &offer_by_id,
            &best_offer_by_ns,
            &input.item_to_offer,
            &input.app_to_offer,
        );
        let key = (entity_type.clone(), entity_id.clone());
        let acc = entities.entry(key).or_insert_with(|| {
            EntityAcc::new(entity_id, entity_type, ns, offer, entry.timestamp_ms)
        });
        acc.touch(entry.timestamp_ms);

        let is_offer_context = entry.context_type.trim().eq_ignore_ascii_case("offer");
        let is_offer_inserted = is_offer_context
            && entry.changes.iter().any(|c| {
                c.change_type.trim().eq_ignore_ascii_case("insert") && c.field.trim() == "id"
            });
        if is_offer_inserted {
            let has_past_release = acc
                .offer
                .and_then(|o| o.release_date_ms)
                .is_some_and(|ms| ms <= input.now_ms);
            let cats: &[&str] = if has_past_release {
                &["catalog"]
            } else {
                &["catalog", "unreleased"]
            };
            acc.add_signal(
                "offer_inserted",
                WEIGHT_OFFER_INSERTED,
                entry.timestamp_ms,
                "New offer inserted into catalog".to_string(),
                json!({
                    "changelogId": entry.id,
                    "contextId": entry.context_id,
                    "hasPastReleaseDate": has_past_release,
                }),
                cats,
            );
        }

        let shifted_fields: BTreeSet<&str> = entry
            .changes
            .iter()
            .map(|c| c.field.trim())
            .filter(|f| is_release_date_field(f))
            .collect();
        if !shifted_fields.is_empty() {
            let fields_vec: Vec<&str> = shifted_fields.into_iter().collect();
            acc.add_signal(
                "release_date_shift",
                WEIGHT_RELEASE_DATE_SHIFT,
                entry.timestamp_ms,
                format!(
                    "Release/visibility date changed ({})",
                    fields_vec.join(", ")
                ),
                json!({
                    "changelogId": entry.id,
                    "contextType": entry.context_type,
                    "contextId": entry.context_id,
                    "fields": fields_vec,
                }),
                &["catalog"],
            );
        }

        let distinct_fields: BTreeSet<&str> = entry
            .changes
            .iter()
            .map(|c| c.field.trim())
            .filter(|f| !f.is_empty())
            .collect();
        if distinct_fields.len() >= METADATA_BURST_FIELD_THRESHOLD {
            let field_count = distinct_fields.len();
            let fields_vec: Vec<&str> = distinct_fields.into_iter().collect();
            acc.add_signal(
                "metadata_burst",
                WEIGHT_METADATA_BURST,
                entry.timestamp_ms,
                format!("Metadata burst across {field_count} fields"),
                json!({
                    "changelogId": entry.id,
                    "contextType": entry.context_type,
                    "contextId": entry.context_id,
                    "fieldCount": field_count,
                    "fields": fields_vec,
                }),
                &["catalog"],
            );
        }
    }

    // 2. Score builds observed within window.
    for build_input in &input.builds {
        let build = &build_input.build;
        let ts_ms = build
            .first_seen_at
            .or(build.created_at)
            .or(build.updated_at)
            .map(|dt| dt.timestamp_millis())
            .unwrap_or(input.now_ms);

        let linked_id = build_input
            .linked_offer_id
            .as_deref()
            .or_else(|| input.app_to_offer.get(&build.app_name).map(String::as_str));

        let (entity_id, entity_type, ns, offer) = if let Some(offer_id) = linked_id {
            let offer = offer_by_id.get(offer_id).copied();
            let ns = offer.map(|o| o.namespace.clone());
            (offer_id.to_string(), "offer".to_string(), ns, offer)
        } else {
            (build.app_name.clone(), "build".to_string(), None, None)
        };

        if entity_id.is_empty() {
            continue;
        }

        let key = (entity_type.clone(), entity_id.clone());
        let acc = entities
            .entry(key)
            .or_insert_with(|| EntityAcc::new(entity_id, entity_type, ns, offer, ts_ms));
        acc.touch(ts_ms);

        let platform = effective_build_platform(build);
        acc.add_signal(
            "new_build_observed",
            WEIGHT_NEW_BUILD_OBSERVED,
            ts_ms,
            format!("New {platform} build observed ({})", build.build_version),
            json!({
                "buildId": build.id.to_hex(),
                "appName": build.app_name,
                "buildVersion": build.build_version,
                "labelName": build.label_name,
                "platform": platform,
            }),
            &["builds"],
        );

        if !build.label_name.starts_with("Live-") {
            acc.add_signal(
                "staging_branch_build",
                WEIGHT_STAGING_BRANCH_BUILD,
                ts_ms,
                format!("Non-live branch build ({})", build.label_name),
                json!({
                    "buildId": build.id.to_hex(),
                    "appName": build.app_name,
                    "labelName": build.label_name,
                }),
                &["builds"],
            );
        }

        if let Some(prev) = &build_input.previous_build {
            let curr_seen = build
                .first_seen_at
                .or(build.created_at)
                .or(build.updated_at);
            let prev_seen = prev.last_seen_at.or(prev.updated_at).or(prev.first_seen_at);
            if let (Some(curr_dt), Some(prev_dt)) = (curr_seen, prev_seen) {
                let gap = curr_dt - prev_dt;
                if gap >= Duration::days(DORMANT_BUILD_DAYS_THRESHOLD) {
                    let dormant_days = gap.num_days();
                    if dormant_days > acc.signal_dormant_days {
                        acc.signal_dormant_days = dormant_days;
                        acc.categories.insert("dormant".to_string());
                        acc.categories.insert("builds".to_string());
                        acc.signal_ts
                            .insert("dormant_build_revival".to_string(), ts_ms);
                        acc.signals.insert(
                            "dormant_build_revival".to_string(),
                            RadarSignal {
                                kind: "dormant_build_revival".to_string(),
                                weight: WEIGHT_DORMANT_BUILD_REVIVAL,
                                timestamp: format_ms_utc(ts_ms),
                                summary: format!(
                                    "Build revived after {dormant_days} days of inactivity"
                                ),
                                details: json!({
                                    "dormantDays": dormant_days,
                                    "buildId": build.id.to_hex(),
                                    "previousBuildId": prev.id.to_hex(),
                                    "appName": build.app_name,
                                    "buildVersion": build.build_version,
                                    "previousBuildVersion": prev.build_version,
                                }),
                            },
                        );
                    }
                }
            }

            let diff = diff_build_technologies(prev, build);
            if !diff.added.is_empty() || !diff.removed.is_empty() {
                acc.add_signal(
                    "build_tech_change",
                    WEIGHT_BUILD_TECH_CHANGE,
                    ts_ms,
                    format!(
                        "Build technology stack changed (+{} / -{})",
                        diff.added.len(),
                        diff.removed.len()
                    ),
                    json!({
                        "buildId": build.id.to_hex(),
                        "previousBuildId": prev.id.to_hex(),
                        "added": diff.added,
                        "removed": diff.removed,
                    }),
                    &["builds"],
                );
            }
        }
    }

    // 3. Score achievement set activity within window.
    for set in &input.achievement_sets {
        let sandbox = set.sandbox_id.trim();
        if sandbox.is_empty() {
            continue;
        }
        let offer = best_offer_by_ns.get(sandbox).copied();
        let (entity_id, entity_type) = match offer {
            Some(o) => (o.id.clone(), "offer".to_string()),
            None => (sandbox.to_string(), "sandbox".to_string()),
        };
        let key = (entity_type.clone(), entity_id.clone());
        let acc = entities.entry(key).or_insert_with(|| {
            EntityAcc::new(
                entity_id,
                entity_type,
                Some(sandbox.to_string()),
                offer,
                set.timestamp_ms,
            )
        });
        acc.touch(set.timestamp_ms);
        acc.add_signal(
            "achievement_set_activity",
            WEIGHT_ACHIEVEMENT_SET_ACTIVITY,
            set.timestamp_ms,
            format!(
                "Achievement set updated ({} achievements)",
                set.achievement_count
            ),
            json!({
                "achievementSetId": set.achievement_set_id,
                "sandboxId": sandbox,
                "isBase": set.is_base,
                "achievementCount": set.achievement_count,
            }),
            &["catalog"],
        );
    }

    // 4. Attach staging/unreleased entity-state signal and materialize scored items.
    let mut scored: Vec<(i64, RadarItem)> = Vec::new();
    for mut acc in entities.into_values() {
        if let Some(offer) = acc.offer {
            let mut future_dates: Vec<&'static str> = Vec::new();
            if offer.release_date_ms.is_some_and(|ms| ms > input.now_ms) {
                future_dates.push("releaseDate");
            }
            if offer.pc_release_date_ms.is_some_and(|ms| ms > input.now_ms) {
                future_dates.push("pcReleaseDate");
            }
            if offer.viewable_date_ms.is_some_and(|ms| ms > input.now_ms) {
                future_dates.push("viewableDate");
            }
            if offer.is_staging || offer.unsearchable || !future_dates.is_empty() {
                let ts = acc.latest_activity_ms;
                acc.add_signal(
                    "staging_or_unreleased",
                    WEIGHT_STAGING_OR_UNRELEASED,
                    ts,
                    "Offer is staging, unsearchable, or scheduled for future release".to_string(),
                    json!({
                        "isStaging": offer.is_staging,
                        "unsearchable": offer.unsearchable,
                        "futureDates": future_dates,
                    }),
                    &["unreleased"],
                );
            }
        }

        let score: u32 = acc.signals.values().map(|s| s.weight).sum();
        if score == 0 {
            continue;
        }

        let lens_match = match input.lens {
            RadarLens::All => true,
            RadarLens::Unreleased => acc.categories.contains("unreleased"),
            RadarLens::Dormant => acc.categories.contains("dormant"),
            RadarLens::Builds => acc.categories.contains("builds"),
        };
        if !lens_match {
            continue;
        }

        let mut signals: Vec<RadarSignal> = acc.signals.into_values().collect();
        signals.sort_by(|a, b| {
            b.weight
                .cmp(&a.weight)
                .then_with(|| b.timestamp.cmp(&a.timestamp))
                .then_with(|| a.kind.cmp(&b.kind))
        });

        let offer_summary = acc.offer.map(|o| RadarOfferSummary {
            id: o.id.clone(),
            namespace: o.namespace.clone(),
            title: o.title.clone(),
            offer_type: o.offer_type.clone(),
            url_slug: o.url_slug.clone(),
            unsearchable: o.unsearchable,
            release_date: o.release_date_ms.map(format_ms_utc),
            is_staging: o.is_staging,
        });

        let title = acc.offer.map(|o| o.title.clone()).filter(|t| !t.is_empty());

        let item = RadarItem {
            entity_id: acc.entity_id,
            entity_type: acc.entity_type,
            namespace: acc.namespace,
            title,
            score,
            latest_activity_at: format_ms_utc(acc.latest_activity_ms),
            categories: acc.categories.into_iter().collect(),
            signals,
            offer: offer_summary,
        };
        scored.push((acc.latest_activity_ms, item));
    }

    scored.sort_by(|(ts_a, a), (ts_b, b)| {
        b.score
            .cmp(&a.score)
            .then_with(|| ts_b.cmp(ts_a))
            .then_with(|| a.entity_id.cmp(&b.entity_id))
    });
    scored.truncate(input.limit);

    let items = scored.into_iter().map(|(_, item)| item).collect();
    RadarOutput {
        items,
        scanned_changelogs,
        suppressed_sweep_events: suppression.suppressed_sweep_events,
        scanned_builds,
        scanned_achievement_sets,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::builds::{BuildTechnology, ManifestStatus};
    use bson::oid::ObjectId;

    fn dt(ms: i64) -> DateTime<Utc> {
        DateTime::from_timestamp_millis(ms).unwrap()
    }

    use chrono::Utc;

    fn make_build(
        app_name: &str,
        version: &str,
        label: &str,
        first_seen_ms: i64,
        last_seen_ms: i64,
        techs: Vec<(&str, &str)>,
    ) -> BuildDocument {
        BuildDocument {
            id: ObjectId::new(),
            app_name: app_name.to_string(),
            build_version: version.to_string(),
            label_name: label.to_string(),
            platform: Some("Windows".to_string()),
            hash: format!("hash-{app_name}-{version}"),
            source_manifest_hash: None,
            manifest_id: Some(format!("man-{app_name}-{version}")),
            manifest_status: Some(ManifestStatus::Verified),
            manifest_parser_version: None,
            manifest_processed_at: None,
            manifest_file_count: None,
            manifest_file_bytes: None,
            manifest_error_code: None,
            first_seen_at: Some(dt(first_seen_ms)),
            last_seen_at: Some(dt(last_seen_ms)),
            previous_observed_build_id: None,
            technologies: Some(
                techs
                    .into_iter()
                    .map(|(s, t)| BuildTechnology {
                        section: s.to_string(),
                        technology: t.to_string(),
                    })
                    .collect(),
            ),
            download_size_bytes: None,
            installed_size_bytes: None,
            created_at: None,
            updated_at: None,
        }
    }

    fn changelog(
        id: &str,
        ts_ms: i64,
        context_type: &str,
        context_id: &str,
        changes: Vec<(&str, &str)>,
    ) -> RadarChangelogEntry {
        RadarChangelogEntry {
            id: id.to_string(),
            timestamp_ms: ts_ms,
            context_type: context_type.to_string(),
            context_id: context_id.to_string(),
            changes: changes
                .into_iter()
                .map(|(change_type, field)| RadarChangelogFieldChange {
                    change_type: change_type.to_string(),
                    field: field.to_string(),
                })
                .collect(),
        }
    }

    #[test]
    fn lens_parse_and_as_str_cover_all_variants() {
        for (raw, expected) in [
            ("all", Some(RadarLens::All)),
            ("unreleased", Some(RadarLens::Unreleased)),
            ("dormant", Some(RadarLens::Dormant)),
            ("builds", Some(RadarLens::Builds)),
            ("unknown", None),
        ] {
            let parsed = RadarLens::parse(raw);
            assert_eq!(parsed, expected);
            if let Some(lens) = parsed {
                assert_eq!(lens.as_str(), raw);
            }
        }
    }

    #[test]
    fn burst_sweep_suppresses_five_distinct_contexts_and_flags_last_modified_only() {
        let base_ms = 1_795_000_020_000_i64;
        // 5 distinct offers with identical { insert:tags, update:lastModifiedDate } in same 60s bucket
        let mut entries: Vec<RadarChangelogEntry> = (0..5)
            .map(|i| {
                changelog(
                    &format!("sweep-{i}"),
                    base_ms + i * 1_000,
                    "offer",
                    &format!("offer-{i}"),
                    vec![("update", "lastModifiedDate"), ("insert", "tags")],
                )
            })
            .collect();

        // Duplicate context_id in a 4-context group should NOT trigger sweep suppression
        for i in 0..4 {
            entries.push(changelog(
                &format!("nonsweep-{i}"),
                base_ms + 120_000,
                "offer",
                &format!("ns-offer-{i}"),
                vec![("update", "releaseDate")],
            ));
        }
        entries.push(changelog(
            "nonsweep-dup",
            base_ms + 120_500,
            "offer",
            "ns-offer-0",
            vec![("update", "releaseDate")],
        ));

        // Solo lastModifiedDate-only entry -> zero_signal_noise
        entries.push(changelog(
            "solo-lmd",
            base_ms + 240_000,
            "offer",
            "offer-lmd",
            vec![("update", "lastModifiedDate")],
        ));

        // Empty-field entry -> zero_signal_noise
        entries.push(changelog(
            "empty-field",
            base_ms + 300_000,
            "offer",
            "offer-empty",
            vec![("update", "")],
        ));

        let result = suppress_changelog_sweeps(&entries);
        assert_eq!(result.suppressed_sweep_events, 5);
        for i in 0..5 {
            assert!(result.statuses[i].suppressed_sweep);
            assert!(result.statuses[i].is_excluded());
        }
        for i in 5..10 {
            assert!(!result.statuses[i].suppressed_sweep);
            assert!(!result.statuses[i].is_excluded());
        }
        assert!(!result.statuses[10].suppressed_sweep);
        assert!(result.statuses[10].zero_signal_noise);
        assert!(result.statuses[10].is_excluded());
        assert!(result.statuses[11].zero_signal_noise);
    }

    #[test]
    fn evaluate_radar_scores_multi_source_signals_fuses_entities_and_filters_lenses() {
        let now_ms = 1_796_000_000_000_i64;
        let day_ms = 86_400_000_i64;

        // Entity 1: Shadow-drop staging offer with offer_inserted + release_date_shift + metadata_burst + dormant_build_revival + new_build_observed + staging_branch_build + build_tech_change + achievement_set_activity
        let prev_build = make_build(
            "ShadowApp",
            "0.9",
            "-Windows",
            now_ms - 120 * day_ms,
            now_ms - 100 * day_ms,
            vec![("Engine", "Unreal Engine 5")],
        );
        let mut curr_build = make_build(
            "ShadowApp",
            "1.0",
            "-Windows",
            now_ms - 2 * 3_600_000,
            now_ms - 3_600_000,
            vec![("Engine", "Unreal Engine 5"), ("Upscaling", "NVIDIA DLSS")],
        );
        curr_build.previous_observed_build_id = Some(prev_build.id);

        // Entity 2: Live released game with non-dormant build only (10 days since previous)
        let prev_live = make_build(
            "LiveApp",
            "1.0",
            "Live-Windows",
            now_ms - 20 * day_ms,
            now_ms - 10 * day_ms,
            vec![("Engine", "Unity")],
        );
        let mut curr_live = make_build(
            "LiveApp",
            "1.1",
            "Live-Windows",
            now_ms - 3_600_000,
            now_ms - 3_600_000,
            vec![("Engine", "Unity")],
        );
        curr_live.previous_observed_build_id = Some(prev_live.id);

        // Entity 3: Unlinked build + unlinked sandbox + unlinked item + past-released offer insert + sweep noise
        let unlinked_build = make_build(
            "OrphanApp",
            "0.1",
            "QA-Windows",
            now_ms - 7_200_000,
            now_ms - 7_200_000,
            vec![],
        );

        let offers = vec![
            RadarOfferRecord {
                id: "shadow-offer".into(),
                namespace: "ns-shadow".into(),
                title: "Shadow Drop".into(),
                offer_type: Some("BASE_GAME".into()),
                url_slug: Some("shadow-drop".into()),
                unsearchable: true,
                pre_purchase: false,
                release_date_ms: Some(now_ms + 7 * day_ms),
                pc_release_date_ms: Some(now_ms + 7 * day_ms),
                viewable_date_ms: Some(now_ms + day_ms),
                is_staging: true,
            },
            RadarOfferRecord {
                id: "live-offer".into(),
                namespace: "ns-live".into(),
                title: "Live Game".into(),
                offer_type: Some("BASE_GAME".into()),
                url_slug: Some("live-game".into()),
                unsearchable: false,
                pre_purchase: false,
                release_date_ms: Some(now_ms - 365 * day_ms),
                pc_release_date_ms: None,
                viewable_date_ms: None,
                is_staging: false,
            },
            RadarOfferRecord {
                id: "past-insert-offer".into(),
                namespace: "ns-past".into(),
                title: "Past Insert".into(),
                offer_type: Some("ADD_ON".into()),
                url_slug: None,
                unsearchable: false,
                pre_purchase: false,
                release_date_ms: Some(now_ms - 10 * day_ms),
                pc_release_date_ms: None,
                viewable_date_ms: None,
                is_staging: false,
            },
            // Test priority selection on ns-shadow: DLC should lose to BASE_GAME
            RadarOfferRecord {
                id: "shadow-dlc".into(),
                namespace: "ns-shadow".into(),
                title: "Shadow DLC".into(),
                offer_type: Some("DLC".into()),
                url_slug: None,
                unsearchable: true,
                pre_purchase: false,
                release_date_ms: None,
                pc_release_date_ms: None,
                viewable_date_ms: None,
                is_staging: true,
            },
            // Empty id record should be ignored gracefully
            RadarOfferRecord {
                id: String::new(),
                namespace: String::new(),
                title: String::new(),
                offer_type: None,
                url_slug: None,
                unsearchable: false,
                pre_purchase: false,
                release_date_ms: None,
                pc_release_date_ms: None,
                viewable_date_ms: None,
                is_staging: false,
            },
        ];

        let mut changelogs = vec![
            changelog(
                "cl-insert",
                now_ms - 5_000_000,
                "offer",
                "shadow-offer",
                vec![("insert", "id")],
            ),
            changelog(
                "cl-burst-item",
                now_ms - 4_000_000,
                "item",
                "shadow-item",
                vec![
                    ("update", "releaseDate"),
                    ("update", "title"),
                    ("update", "description"),
                    ("update", "keyImages"),
                    ("update", "tags"),
                ],
            ),
            changelog(
                "cl-asset",
                now_ms - 4_500_000,
                "asset",
                "ShadowApp",
                vec![("update", "viewableDate")],
            ),
            changelog(
                "cl-sandbox",
                now_ms - 4_200_000,
                "sandbox",
                "ns-shadow",
                vec![("update", "pcReleaseDate")],
            ),
            changelog(
                "cl-past-insert",
                now_ms - 6_000_000,
                "offer",
                "past-insert-offer",
                vec![("insert", "id")],
            ),
            // Unlinked item with 1 minor non-scored field -> score 0, filtered out
            changelog(
                "cl-zero-score",
                now_ms - 6_000_000,
                "item",
                "unlinked-item",
                vec![("update", "title")],
            ),
            // Unknown context type & empty context_id
            changelog(
                "cl-empty-ctx",
                now_ms - 6_000_000,
                "offer",
                "",
                vec![("insert", "id")],
            ),
            changelog(
                "cl-custom-ctx",
                now_ms - 6_000_000,
                "",
                "custom-1",
                vec![("update", "effectiveDate")],
            ),
        ];
        // Add a 5-offer burst sweep on live-offer + 4 others so sweep suppression does not give live-offer catalog points
        for i in 0..5 {
            let cid = if i == 0 {
                "live-offer".to_string()
            } else {
                format!("sweep-other-{i}")
            };
            changelogs.push(changelog(
                &format!("cl-sweep-{i}"),
                now_ms - 10_000_000 + i * 500,
                "offer",
                &cid,
                vec![("insert", "tags"), ("update", "lastModifiedDate")],
            ));
        }

        let item_to_offer = HashMap::from([("shadow-item".into(), "shadow-offer".into())]);
        let app_to_offer = HashMap::from([
            ("ShadowApp".into(), "shadow-offer".into()),
            ("LiveApp".into(), "live-offer".into()),
        ]);

        let build_input = |lens: RadarLens, limit: usize| RadarInput {
            now_ms,
            lens,
            limit,
            changelogs: changelogs.clone(),
            builds: vec![
                RadarBuildInput {
                    build: curr_build.clone(),
                    previous_build: Some(prev_build.clone()),
                    linked_offer_id: None,
                },
                RadarBuildInput {
                    build: curr_live.clone(),
                    previous_build: Some(prev_live.clone()),
                    linked_offer_id: None,
                },
                RadarBuildInput {
                    build: unlinked_build.clone(),
                    previous_build: None,
                    linked_offer_id: None,
                },
            ],
            achievement_sets: vec![
                RadarAchievementSetInput {
                    achievement_set_id: "ach-shadow".into(),
                    sandbox_id: "ns-shadow".into(),
                    is_base: true,
                    achievement_count: 25,
                    timestamp_ms: now_ms - 1_000_000,
                },
                RadarAchievementSetInput {
                    achievement_set_id: "ach-unlinked".into(),
                    sandbox_id: "ns-orphan".into(),
                    is_base: true,
                    achievement_count: 10,
                    timestamp_ms: now_ms - 2_000_000,
                },
                RadarAchievementSetInput {
                    achievement_set_id: "ach-empty".into(),
                    sandbox_id: "".into(),
                    is_base: false,
                    achievement_count: 0,
                    timestamp_ms: now_ms,
                },
            ],
            offers: offers.clone(),
            item_to_offer: item_to_offer.clone(),
            app_to_offer: app_to_offer.clone(),
        };

        let all_out = evaluate_radar(build_input(RadarLens::All, 20));
        assert_eq!(all_out.suppressed_sweep_events, 5);
        assert_eq!(all_out.scanned_builds, 3);
        assert_eq!(all_out.scanned_achievement_sets, 3);

        // Top entity is shadow-offer with all 9 signals (35+30+25+10+40+20+15+15+25 = 215)
        let top = &all_out.items[0];
        assert_eq!(top.entity_id, "shadow-offer");
        assert_eq!(top.entity_type, "offer");
        assert_eq!(top.score, 215);
        assert_eq!(
            top.categories,
            vec!["builds", "catalog", "dormant", "unreleased"]
        );
        let dormant_sig = top
            .signals
            .iter()
            .find(|s| s.kind == "dormant_build_revival")
            .unwrap();
        assert_eq!(dormant_sig.details["dormantDays"], 99);
        assert!(top.offer.as_ref().unwrap().is_staging);

        // Live offer has only new_build_observed (+20), NOT catalog (because its sweep was suppressed)
        let live = all_out
            .items
            .iter()
            .find(|item| item.entity_id == "live-offer")
            .unwrap();
        assert_eq!(live.score, 20);
        assert_eq!(live.categories, vec!["builds"]);

        // Past-released offer_inserted does NOT get "unreleased" category
        let past = all_out
            .items
            .iter()
            .find(|item| item.entity_id == "past-insert-offer")
            .unwrap();
        assert_eq!(past.score, 30);
        assert_eq!(past.categories, vec!["catalog"]);

        // Orphan build and orphan sandbox are present
        assert!(
            all_out
                .items
                .iter()
                .any(|item| item.entity_id == "OrphanApp" && item.score == 35)
        );
        assert!(
            all_out
                .items
                .iter()
                .any(|item| item.entity_id == "ns-orphan" && item.score == 25)
        );

        // Lens: Unreleased -> only shadow-offer
        let unrel = evaluate_radar(build_input(RadarLens::Unreleased, 20));
        assert_eq!(unrel.items.len(), 1);
        assert_eq!(unrel.items[0].entity_id, "shadow-offer");

        // Lens: Dormant -> only shadow-offer
        let dormant = evaluate_radar(build_input(RadarLens::Dormant, 20));
        assert_eq!(dormant.items.len(), 1);
        assert_eq!(dormant.items[0].entity_id, "shadow-offer");

        // Lens: Builds -> shadow-offer, OrphanApp, live-offer (not past-insert-offer or ns-orphan)
        let builds = evaluate_radar(build_input(RadarLens::Builds, 2));
        assert_eq!(builds.items.len(), 2);
        assert_eq!(builds.items[0].entity_id, "shadow-offer");
        assert_eq!(builds.items[1].entity_id, "OrphanApp");
    }

    #[test]
    fn offer_priority_ranks_base_game_ahead_of_prepurchase_edition_dlc() {
        let base = RadarOfferRecord {
            id: "a-base".into(),
            namespace: "ns".into(),
            title: "Base".into(),
            offer_type: Some("BASE_GAME".into()),
            url_slug: None,
            unsearchable: false,
            pre_purchase: false,
            release_date_ms: None,
            pc_release_date_ms: None,
            viewable_date_ms: None,
            is_staging: false,
        };
        let pre = RadarOfferRecord {
            id: "b-pre".into(),
            offer_type: Some("BASE_GAME".into()),
            pre_purchase: true,
            ..base.clone()
        };
        let edition = RadarOfferRecord {
            id: "c-ed".into(),
            offer_type: Some("EDITION".into()),
            pre_purchase: false,
            ..base.clone()
        };
        let other = RadarOfferRecord {
            id: "d-other".into(),
            offer_type: Some("OTHERS".into()),
            pre_purchase: false,
            ..base.clone()
        };
        assert!(offer_priority_key(&base) < offer_priority_key(&pre));
        assert!(offer_priority_key(&pre) < offer_priority_key(&edition));
        assert!(offer_priority_key(&edition) < offer_priority_key(&other));
    }

    #[test]
    fn build_linked_offer_removed_tech_and_build_changelog_context_are_scored() {
        let now_ms = 1_796_000_000_000_i64;
        let prev = make_build(
            "BuildApp",
            "1.0",
            "Live-Windows",
            now_ms - 10_000_000,
            now_ms - 5_000_000,
            vec![("Audio", "FMOD")],
        );
        let mut curr = make_build(
            "BuildApp",
            "1.1",
            "Live-Windows",
            now_ms - 1_000_000,
            now_ms - 1_000_000,
            vec![],
        );
        curr.previous_observed_build_id = Some(prev.id);

        let out = evaluate_radar(RadarInput {
            now_ms,
            lens: RadarLens::Builds,
            limit: 10,
            changelogs: vec![
                changelog(
                    "cl-build-ctx",
                    now_ms - 500_000,
                    "build",
                    "UnlinkedBuildApp",
                    vec![("update", "releaseDate")],
                ),
                changelog(
                    "cl-build-ctx-older",
                    now_ms - 900_000,
                    "build",
                    "UnlinkedBuildApp",
                    vec![("update", "releaseDate")],
                ),
            ],
            builds: vec![RadarBuildInput {
                build: curr,
                previous_build: Some(prev),
                linked_offer_id: Some("direct-offer".into()),
            }],
            achievement_sets: vec![],
            offers: vec![RadarOfferRecord {
                id: "direct-offer".into(),
                namespace: "ns-direct".into(),
                title: "Direct Offer".into(),
                offer_type: Some("BASE_GAME".into()),
                url_slug: None,
                unsearchable: false,
                pre_purchase: false,
                release_date_ms: None,
                pc_release_date_ms: None,
                viewable_date_ms: None,
                is_staging: false,
            }],
            item_to_offer: HashMap::new(),
            app_to_offer: HashMap::new(),
        });

        assert_eq!(out.items.len(), 1);
        assert_eq!(out.items[0].entity_id, "direct-offer");
        assert_eq!(out.items[0].score, 35); // new_build_observed (20) + build_tech_change (15)
        assert!(
            out.items[0]
                .signals
                .iter()
                .any(|s| s.kind == "build_tech_change")
        );
    }
}

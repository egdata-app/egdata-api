//! Hardware capability extraction, score serialization, and OpenSearch compatibility filters.
//!
//! Mirrors the `gaming-relative-v1` rules in `egdata-backend` (`tier-scoring.ts` and
//! `opensearch/requirements.ts`) so public `/v1/hardware` endpoints match backend indexing.

use std::sync::OnceLock;

use bson::{Bson, Document};
use regex::Regex;
use serde_json::{Value, json};

use crate::v1::serialization::{bson_date_value, stored_identifier};

/// Canonical relative gaming score method version produced by the backend hardware research pipeline.
pub const HARDWARE_SCORE_METHOD_VERSION: &str = "gaming-relative-v1";

/// Target desktop platform for requirement compatibility evaluation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HardwarePlatform {
    Windows,
    Macos,
}

impl HardwarePlatform {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Windows => "windows",
            Self::Macos => "macos",
        }
    }

    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "windows" => Some(Self::Windows),
            "macos" => Some(Self::Macos),
            _ => None,
        }
    }
}

/// Requirement tier evaluated when filtering compatible offers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequirementTier {
    Minimum,
    Recommended,
}

impl RequirementTier {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Minimum => "minimum",
            Self::Recommended => "recommended",
        }
    }

    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "minimum" => Some(Self::Minimum),
            "recommended" => Some(Self::Recommended),
            _ => None,
        }
    }
}

/// Score-band comparison policy for OpenSearch compatibility queries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompatibilityMode {
    /// `required.point <= hardware.point`
    Playable,
    /// `required.upper <= hardware.lower` (non-overlapping conservative pass)
    Strict,
    /// `required.lower <= hardware.upper` (includes overlapping bands)
    Borderline,
}

impl CompatibilityMode {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Playable => "playable",
            Self::Strict => "strict",
            Self::Borderline => "borderline",
        }
    }
}

/// Relative gaming score band for a single hardware component on one platform.
#[derive(Debug, Clone, PartialEq)]
pub struct HardwareCapabilityScore {
    pub method_version: String,
    pub point: f64,
    pub lower: f64,
    pub upper: f64,
}

/// Extracted capability profile for a `hardware_catalog` entry on a target platform.
#[derive(Debug, Clone, PartialEq)]
pub struct HardwareCapabilities {
    pub hardware_id: String,
    pub kind: String,
    pub name: String,
    pub platform: HardwarePlatform,
    pub gpu_score: Option<HardwareCapabilityScore>,
    pub cpu_score: Option<HardwareCapabilityScore>,
    pub vram_bytes: Option<i64>,
    pub is_unified_memory: bool,
    pub max_directx_version: Option<i64>,
    pub max_directx_feature_level: Option<i64>,
    pub max_vulkan_version: Option<i64>,
    pub max_metal_version: Option<i64>,
    pub max_opengl_version: Option<i64>,
}

fn version_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)^(\d+)(?:[._](\d+)(?:[._]\d+)*)?[a-z]?$")
            .unwrap_or_else(|_| unreachable!("static graphics version regex is valid"))
    })
}

fn apple_m_any_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)\b(?:apple\s+)?m\d\b")
            .unwrap_or_else(|_| unreachable!("static Apple M-series regex is valid"))
    })
}

fn apple_m_explicit_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)\bapple\s+m\d")
            .unwrap_or_else(|_| unreachable!("static explicit Apple M-series regex is valid"))
    })
}

/// Deterministically encodes graphics API / feature-level version strings into comparable
/// integers `major * 100 + minor` (`0 <= minor <= 99`). Unparseable strings return `None`.
#[must_use]
pub fn encode_graphics_version(value: &str) -> Option<i64> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    let captures = version_regex().captures(trimmed)?;
    let major: i64 = captures.get(1)?.as_str().parse().ok()?;
    let minor: i64 = match captures.get(2) {
        Some(m) => m.as_str().parse().ok()?,
        None => 0,
    };
    if !(0..=9999).contains(&major) || !(0..=99).contains(&minor) {
        return None;
    }
    Some(major * 100 + minor)
}

fn bson_f64(value: &Bson) -> Option<f64> {
    match value {
        Bson::Double(n) => n.is_finite().then_some(*n),
        Bson::Int32(n) => Some(f64::from(*n)),
        Bson::Int64(n) => Some(*n as f64),
        _ => None,
    }
}

fn bson_non_negative_i64(value: &Bson) -> Option<i64> {
    match value {
        Bson::Int64(n) if *n >= 0 => Some(*n),
        Bson::Int32(n) if *n >= 0 => Some(i64::from(*n)),
        Bson::Double(n) if n.is_finite() && *n >= 0.0 && n.fract() == 0.0 => {
            if *n <= (i64::MAX as f64) {
                Some(*n as i64)
            } else {
                None
            }
        }
        _ => None,
    }
}

fn hardware_kind(doc: &Document) -> String {
    doc.get_str("kind")
        .map(str::to_ascii_lowercase)
        .unwrap_or_default()
}

fn hardware_name(doc: &Document) -> &str {
    doc.get_str("name").unwrap_or_default()
}

fn is_ambiguous_apple_gpu_variant(doc: &Document) -> bool {
    if hardware_kind(doc) == "cpu" {
        return false;
    }
    if !apple_m_any_regex().is_match(hardware_name(doc)) {
        return false;
    }
    let gpu_cores = doc
        .get_document("variant")
        .ok()
        .and_then(|v| v.get_document("appleSiliconConfig").ok())
        .and_then(|c| c.get("gpuCores"))
        .and_then(bson_non_negative_i64)
        .unwrap_or(0);
    gpu_cores == 0
}

fn is_unified_memory_hardware(doc: &Document) -> bool {
    let has_variant_chip = doc
        .get_document("variant")
        .ok()
        .and_then(|v| v.get_document("appleSiliconConfig").ok())
        .and_then(|c| c.get_str("chip").ok())
        .is_some_and(|s| !s.trim().is_empty());
    let has_researched_chip = doc
        .get_document("researchedSpecs")
        .ok()
        .and_then(|r| r.get("appleChip"))
        .is_some_and(|v| matches!(v, Bson::Document(_)));
    has_variant_chip || has_researched_chip || apple_m_explicit_regex().is_match(hardware_name(doc))
}

fn parse_valid_estimate(entry: &Document) -> Option<HardwareCapabilityScore> {
    let label = entry.get_str("label").ok()?;
    let method_version = entry.get_str("methodVersion").ok()?;
    if label != "estimated" || method_version != HARDWARE_SCORE_METHOD_VERSION {
        return None;
    }
    let point = entry.get("point").and_then(bson_f64)?;
    let lower = entry.get("lower").and_then(bson_f64)?;
    let upper = entry.get("upper").and_then(bson_f64)?;
    if point <= 0.0 || lower < 0.0 || upper < point {
        return None;
    }
    Some(HardwareCapabilityScore {
        method_version: method_version.to_owned(),
        point,
        lower,
        upper,
    })
}

fn get_hardware_component_estimate(
    doc: &Document,
    platform: HardwarePlatform,
    component: &str,
) -> Option<HardwareCapabilityScore> {
    let kind = hardware_kind(doc);
    if kind != component && kind != "soc" {
        return None;
    }
    if is_ambiguous_apple_gpu_variant(doc) {
        return None;
    }
    let estimates = doc.get_array("performanceEstimates").ok()?;
    for entry in estimates {
        let Some(subdoc) = entry.as_document() else {
            continue;
        };
        if subdoc.get_str("platform").ok() != Some(platform.as_str())
            || subdoc.get_str("component").ok() != Some(component)
        {
            continue;
        }
        if let Some(score) = parse_valid_estimate(subdoc) {
            return Some(score);
        }
    }
    None
}

/// Serializes public, validated gaming performance estimates for `/v1/hardware` responses,
/// omitting internal AI model/prompt version fields.
#[must_use]
pub fn serialize_public_performance_estimates(doc: &Document) -> Vec<Value> {
    let Ok(entries) = doc.get_array("performanceEstimates") else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries {
        let Some(subdoc) = entry.as_document() else {
            continue;
        };
        let Some(component) = subdoc
            .get_str("component")
            .ok()
            .filter(|c| matches!(*c, "cpu" | "gpu"))
        else {
            continue;
        };
        let Some(platform) = subdoc
            .get_str("platform")
            .ok()
            .filter(|p| matches!(*p, "windows" | "macos"))
        else {
            continue;
        };
        let Some(score) = parse_valid_estimate(subdoc) else {
            continue;
        };
        let source_urls: Vec<Value> = match subdoc.get("sourceUrls") {
            Some(Bson::Array(urls)) => urls
                .iter()
                .filter_map(|u| u.as_str().map(|s| Value::String(s.to_owned())))
                .collect(),
            _ => Vec::new(),
        };
        let rationale = subdoc
            .get_str("rationale")
            .ok()
            .map_or(Value::Null, |s| Value::String(s.to_owned()));
        let observed_at = subdoc
            .get("observedAt")
            .map_or(Value::Null, bson_date_value);
        out.push(json!({
            "component": component,
            "platform": platform,
            "methodVersion": score.method_version,
            "label": "estimated",
            "point": score.point,
            "lower": score.lower,
            "upper": score.upper,
            "rationale": rationale,
            "sourceUrls": source_urls,
            "observedAt": observed_at,
        }));
    }
    out
}

/// Selects the default platform for compatibility queries when the caller omits `platform`.
///
/// Prefers `windows`, falling back to `macos` for Apple unified-memory hardware or entries that
/// only have macOS gaming estimates.
#[must_use]
pub fn default_platform_for_hardware(doc: &Document) -> HardwarePlatform {
    let has_windows = get_hardware_component_estimate(doc, HardwarePlatform::Windows, "gpu")
        .is_some()
        || get_hardware_component_estimate(doc, HardwarePlatform::Windows, "cpu").is_some();
    if has_windows {
        return HardwarePlatform::Windows;
    }
    let has_macos = get_hardware_component_estimate(doc, HardwarePlatform::Macos, "gpu").is_some()
        || get_hardware_component_estimate(doc, HardwarePlatform::Macos, "cpu").is_some();
    if has_macos || is_unified_memory_hardware(doc) {
        HardwarePlatform::Macos
    } else {
        HardwarePlatform::Windows
    }
}

fn extract_max_feature_version(features: &[&str], prefix: &str) -> Option<i64> {
    let lower_prefix = prefix.to_ascii_lowercase();
    features
        .iter()
        .filter_map(|token| {
            let lower = token.to_ascii_lowercase();
            if lower.starts_with(&lower_prefix) {
                encode_graphics_version(&token[prefix.len()..])
            } else {
                None
            }
        })
        .max()
}

/// Extracts gaming score bands, dedicated VRAM, unified-memory status, and max graphics API
/// support from a `hardware_catalog` MongoDB document.
#[must_use]
pub fn extract_hardware_capabilities(
    doc: &Document,
    platform: HardwarePlatform,
) -> HardwareCapabilities {
    let hardware_id = doc
        .get("_id")
        .and_then(stored_identifier)
        .unwrap_or_default();
    let kind = hardware_kind(doc);
    let name = hardware_name(doc).to_owned();
    let gpu_score = get_hardware_component_estimate(doc, platform, "gpu");
    let cpu_score = get_hardware_component_estimate(doc, platform, "cpu");
    let is_unified_memory = is_unified_memory_hardware(doc);

    let researched_vram = doc
        .get_document("researchedSpecs")
        .ok()
        .and_then(|r| r.get_document("vramBytes").ok())
        .and_then(|v| v.get("value"))
        .and_then(bson_non_negative_i64);
    let variant_vram = doc
        .get_document("variant")
        .ok()
        .and_then(|v| v.get("vramBytes"))
        .and_then(bson_non_negative_i64);
    let vram_bytes = if is_unified_memory {
        None
    } else {
        researched_vram.or(variant_vram)
    };

    let features: Vec<&str> = doc
        .get_document("researchedSpecs")
        .ok()
        .and_then(|r| r.get_document("graphicsFeatures").ok())
        .and_then(|g| g.get_array("value").ok())
        .map(|arr| arr.iter().filter_map(Bson::as_str).collect())
        .unwrap_or_default();

    HardwareCapabilities {
        hardware_id,
        kind,
        name,
        platform,
        gpu_score,
        cpu_score,
        vram_bytes,
        is_unified_memory,
        max_directx_version: extract_max_feature_version(&features, "DirectX:"),
        max_directx_feature_level: extract_max_feature_version(&features, "DirectX-feature-level:"),
        max_vulkan_version: extract_max_feature_version(&features, "Vulkan:"),
        max_metal_version: extract_max_feature_version(&features, "Metal:"),
        max_opengl_version: extract_max_feature_version(&features, "OpenGL:"),
    }
}

fn score_field_and_threshold(
    score: &HardwareCapabilityScore,
    mode: CompatibilityMode,
) -> (&'static str, f64) {
    match mode {
        CompatibilityMode::Playable => ("point", score.point),
        CompatibilityMode::Strict => ("upper", score.lower),
        CompatibilityMode::Borderline => ("lower", score.upper),
    }
}

fn missing_or_at_most(field: &str, ceiling: i64) -> Value {
    json!({
        "bool": {
            "should": [
                { "bool": { "must_not": [{ "exists": { "field": field } }] } },
                { "range": { field: { "lte": ceiling } } }
            ],
            "minimum_should_match": 1
        }
    })
}

/// Builds OpenSearch `bool.filter` clauses matching offers in `egdata.offers` that are compatible
/// with the target hardware entry on the requested platform, tier, and score mode.
///
/// Mirrors `buildHardwareCompatibilityFilter` in `egdata-backend/src/opensearch/requirements.ts`.
#[must_use]
pub fn build_hardware_compatibility_filters(
    caps: &HardwareCapabilities,
    tier: RequirementTier,
    mode: CompatibilityMode,
    include_generic: bool,
) -> Vec<Value> {
    let base_path = format!("requirements.{}", caps.platform.as_str());
    let tier_path = format!("{base_path}.{}", tier.as_str());
    let mut filter = vec![
        json!({ "terms": { format!("{base_path}.state"): ["normalized", "inherited"] } }),
        json!({ "exists": { "field": &tier_path } }),
    ];

    let apply_gpu = caps.kind != "cpu";
    let apply_cpu = caps.kind == "cpu" || caps.kind == "soc";

    if apply_gpu {
        let mut gpu_should = vec![json!({
            "term": { format!("{tier_path}.gpu.alternatives.hardwareId"): &caps.hardware_id }
        })];
        if let Some(ref score) = caps.gpu_score {
            let (field, threshold) = score_field_and_threshold(score, mode);
            gpu_should.push(json!({
                "bool": {
                    "filter": [
                        { "term": { format!("{tier_path}.computed.gpuScore.methodVersion"): &score.method_version } },
                        { "range": { format!("{tier_path}.computed.gpuScore.{field}"): { "lte": threshold } } }
                    ]
                }
            }));
        }
        if include_generic {
            gpu_should
                .push(json!({ "term": { format!("{tier_path}.computed.gpuGenericOnly"): true } }));
            gpu_should.push(
                json!({ "term": { format!("{tier_path}.computed.gpuUnconstrained"): true } }),
            );
        }
        filter.push(json!({ "bool": { "should": gpu_should, "minimum_should_match": 1 } }));

        if !caps.is_unified_memory {
            filter.push(json!({
                "bool": {
                    "must_not": [{ "term": { format!("{tier_path}.computed.isUnifiedMemory"): true } }]
                }
            }));
            if let Some(vram) = caps.vram_bytes {
                filter.push(missing_or_at_most(
                    &format!("{tier_path}.computed.effectiveVramBytes"),
                    vram,
                ));
            }
        }

        let api_gates = [
            (caps.max_directx_version, "directxVersion"),
            (caps.max_directx_feature_level, "directxFeatureLevel"),
            (caps.max_vulkan_version, "vulkanVersion"),
            (caps.max_metal_version, "metalVersion"),
            (caps.max_opengl_version, "openglVersion"),
        ];
        for (max_supported, gate_field) in api_gates {
            if let Some(ceiling) = max_supported {
                filter.push(missing_or_at_most(
                    &format!("{tier_path}.computed.graphicsApiGates.{gate_field}"),
                    ceiling,
                ));
            }
        }
    }

    if apply_cpu {
        let mut cpu_should = vec![json!({
            "term": { format!("{tier_path}.cpu.alternatives.hardwareId"): &caps.hardware_id }
        })];
        if let Some(ref score) = caps.cpu_score {
            let (field, threshold) = score_field_and_threshold(score, mode);
            cpu_should.push(json!({
                "bool": {
                    "filter": [
                        { "term": { format!("{tier_path}.computed.cpuScore.methodVersion"): &score.method_version } },
                        { "range": { format!("{tier_path}.computed.cpuScore.{field}"): { "lte": threshold } } }
                    ]
                }
            }));
        }
        if include_generic {
            cpu_should
                .push(json!({ "term": { format!("{tier_path}.computed.cpuGenericOnly"): true } }));
            cpu_should.push(
                json!({ "term": { format!("{tier_path}.computed.cpuUnconstrained"): true } }),
            );
        }
        filter.push(json!({ "bool": { "should": cpu_should, "minimum_should_match": 1 } }));
    }

    filter
}

#[cfg(test)]
mod tests {
    use super::*;
    use bson::doc;

    fn sample_estimate(component: &str, platform: &str, point: f64) -> Document {
        doc! {
            "component": component,
            "platform": platform,
            "point": point,
            "lower": point * 0.75,
            "upper": point * 1.25,
            "label": "estimated",
            "rationale": "Relative gaming estimate",
            "sourceUrls": ["https://www.techpowerup.com/gpu-specs/example"],
            "modelVersion": "gpt-6-luna",
            "promptVersion": "2026-10-03-v1",
            "methodVersion": HARDWARE_SCORE_METHOD_VERSION,
            "observedAt": "2026-10-03T12:00:00Z",
        }
    }

    #[test]
    fn encode_graphics_version_matches_backend_rules() {
        assert_eq!(encode_graphics_version("11"), Some(1100));
        assert_eq!(encode_graphics_version("12_1"), Some(1201));
        assert_eq!(encode_graphics_version("9.0c"), Some(900));
        assert_eq!(encode_graphics_version("1.3.250"), Some(103));
        assert_eq!(encode_graphics_version(" 4.6 "), Some(406));
        assert_eq!(encode_graphics_version(""), None);
        assert_eq!(encode_graphics_version("   "), None);
        assert_eq!(encode_graphics_version("DirectX 12"), None);
        assert_eq!(encode_graphics_version("10000.0"), None);
        assert_eq!(encode_graphics_version("12.100"), None);
        assert_eq!(encode_graphics_version("99999999999999999999999"), None);
        assert_eq!(encode_graphics_version("1.99999999999999999999999"), None);
    }

    #[test]
    fn enum_parsers_and_display_strings_cover_all_variants() {
        assert_eq!(
            HardwarePlatform::parse("windows"),
            Some(HardwarePlatform::Windows)
        );
        assert_eq!(
            HardwarePlatform::parse("macos"),
            Some(HardwarePlatform::Macos)
        );
        assert_eq!(HardwarePlatform::parse("linux"), None);
        assert_eq!(HardwarePlatform::Windows.as_str(), "windows");
        assert_eq!(HardwarePlatform::Macos.as_str(), "macos");

        assert_eq!(
            RequirementTier::parse("minimum"),
            Some(RequirementTier::Minimum)
        );
        assert_eq!(
            RequirementTier::parse("recommended"),
            Some(RequirementTier::Recommended)
        );
        assert_eq!(RequirementTier::parse("ultra"), None);
        assert_eq!(RequirementTier::Minimum.as_str(), "minimum");
        assert_eq!(RequirementTier::Recommended.as_str(), "recommended");

        assert_eq!(CompatibilityMode::Playable.as_str(), "playable");
        assert_eq!(CompatibilityMode::Strict.as_str(), "strict");
        assert_eq!(CompatibilityMode::Borderline.as_str(), "borderline");
    }

    #[test]
    fn bson_number_helpers_handle_types_and_bounds() {
        assert_eq!(bson_f64(&Bson::Double(12.5)), Some(12.5));
        assert_eq!(bson_f64(&Bson::Double(f64::NAN)), None);
        assert_eq!(bson_f64(&Bson::Int32(42)), Some(42.0));
        assert_eq!(bson_f64(&Bson::Int64(99)), Some(99.0));
        assert_eq!(bson_f64(&Bson::String("10".into())), None);

        assert_eq!(
            bson_non_negative_i64(&Bson::Int64(8_000_000_000)),
            Some(8_000_000_000)
        );
        assert_eq!(bson_non_negative_i64(&Bson::Int64(-1)), None);
        assert_eq!(bson_non_negative_i64(&Bson::Int32(64)), Some(64));
        assert_eq!(bson_non_negative_i64(&Bson::Int32(-2)), None);
        assert_eq!(bson_non_negative_i64(&Bson::Double(2048.0)), Some(2048));
        assert_eq!(bson_non_negative_i64(&Bson::Double(2048.5)), None);
        assert_eq!(bson_non_negative_i64(&Bson::Double(1e30)), None);
        assert_eq!(bson_non_negative_i64(&Bson::Null), None);
    }

    #[test]
    fn public_estimates_hide_internal_versions_and_skip_invalid_entries() {
        let mut wrong_method = sample_estimate("gpu", "windows", 100.0);
        wrong_method.insert("methodVersion", "legacy-v0");

        let mut bad_bounds = sample_estimate("gpu", "windows", 100.0);
        bad_bounds.insert("upper", 90.0);

        let doc = doc! {
            "_id": "hw_gpu_gtx-1060_6gb",
            "kind": "gpu",
            "name": "NVIDIA GeForce GTX 1060 6 GB",
            "performanceEstimates": [
                "not-a-document",
                doc! { "component": "tpu", "platform": "windows", "label": "estimated", "methodVersion": HARDWARE_SCORE_METHOD_VERSION, "point": 50.0, "lower": 35.0, "upper": 65.0 },
                doc! { "component": "gpu", "platform": "linux", "label": "estimated", "methodVersion": HARDWARE_SCORE_METHOD_VERSION, "point": 50.0, "lower": 35.0, "upper": 65.0 },
                wrong_method,
                bad_bounds,
                sample_estimate("gpu", "windows", 100.0),
                doc! {
                    "component": "gpu",
                    "platform": "macos",
                    "point": 95.0,
                    "lower": 70.0,
                    "upper": 120.0,
                    "label": "estimated",
                    "methodVersion": HARDWARE_SCORE_METHOD_VERSION,
                },
            ]
        };

        let public = serialize_public_performance_estimates(&doc);
        assert_eq!(public.len(), 2);
        assert_eq!(public[0]["component"], "gpu");
        assert_eq!(public[0]["platform"], "windows");
        assert_eq!(public[0]["point"], 100.0);
        assert!(public[0].get("modelVersion").is_none());
        assert!(public[0].get("promptVersion").is_none());
        assert_eq!(
            public[0]["sourceUrls"],
            json!(["https://www.techpowerup.com/gpu-specs/example"])
        );
        assert_eq!(public[1]["sourceUrls"], json!([]));
        assert_eq!(public[1]["rationale"], Value::Null);
        assert_eq!(public[1]["observedAt"], Value::Null);

        assert!(serialize_public_performance_estimates(&doc! { "_id": "empty" }).is_empty());
    }

    #[test]
    fn capability_extraction_and_apple_ambiguity_and_default_platform() {
        let gpu_doc = doc! {
            "_id": "hw_gpu_geforce-gtx-660",
            "kind": "gpu",
            "name": "NVIDIA GeForce GTX 660",
            "variant": { "vramBytes": 2_147_483_648_i64 },
            "researchedSpecs": {
                "vramBytes": { "value": 2_147_483_648_i64 },
                "graphicsFeatures": {
                    "value": [
                        "DirectX:11",
                        "DirectX:12",
                        "DirectX-feature-level:11_0",
                        "Vulkan:1.2",
                        "Metal:2.0",
                        "OpenGL:4.6",
                        "OpenGL:bad",
                        "ShaderModel:5.0"
                    ]
                }
            },
            "performanceEstimates": [
                "ignore-me",
                sample_estimate("gpu", "macos", 30.0),
                sample_estimate("gpu", "windows", 35.0)
            ]
        };
        assert_eq!(
            default_platform_for_hardware(&gpu_doc),
            HardwarePlatform::Windows
        );

        let caps = extract_hardware_capabilities(&gpu_doc, HardwarePlatform::Windows);
        assert_eq!(caps.hardware_id, "hw_gpu_geforce-gtx-660");
        assert_eq!(caps.gpu_score.as_ref().map(|s| s.point), Some(35.0));
        assert!(caps.cpu_score.is_none());
        assert_eq!(caps.vram_bytes, Some(2_147_483_648));
        assert!(!caps.is_unified_memory);
        assert_eq!(caps.max_directx_version, Some(1200));
        assert_eq!(caps.max_directx_feature_level, Some(1100));
        assert_eq!(caps.max_vulkan_version, Some(102));
        assert_eq!(caps.max_metal_version, Some(200));
        assert_eq!(caps.max_opengl_version, Some(406));

        // Ambiguous Apple M1 without gpuCores stays unscored, defaults to macOS.
        let ambiguous_apple = doc! {
            "_id": "hw_soc_apple-m1",
            "kind": "soc",
            "name": "Apple M1",
            "performanceEstimates": [
                sample_estimate("gpu", "macos", 100.0),
                sample_estimate("cpu", "macos", 100.0),
            ]
        };
        assert_eq!(
            default_platform_for_hardware(&ambiguous_apple),
            HardwarePlatform::Macos
        );
        let ambiguous_caps =
            extract_hardware_capabilities(&ambiguous_apple, HardwarePlatform::Macos);
        assert!(ambiguous_caps.is_unified_memory);
        assert!(ambiguous_caps.vram_bytes.is_none());
        assert!(ambiguous_caps.gpu_score.is_none());
        assert!(ambiguous_caps.cpu_score.is_none());

        // Disambiguated Apple M1 8-GPU gets both scores and unified memory flag.
        let apple_8gpu = doc! {
            "_id": "hw_soc_apple-m1_8gpu",
            "kind": "soc",
            "name": "Apple M1",
            "variant": {
                "vramBytes": 8_589_934_592_i64,
                "appleSiliconConfig": { "chip": "M1", "cores": 8, "gpuCores": 8 }
            },
            "performanceEstimates": [
                sample_estimate("gpu", "macos", 100.0),
                sample_estimate("cpu", "macos", 100.0),
            ]
        };
        assert_eq!(
            default_platform_for_hardware(&apple_8gpu),
            HardwarePlatform::Macos
        );
        let apple_caps = extract_hardware_capabilities(&apple_8gpu, HardwarePlatform::Macos);
        assert!(apple_caps.is_unified_memory);
        assert!(apple_caps.vram_bytes.is_none());
        assert_eq!(apple_caps.gpu_score.as_ref().map(|s| s.point), Some(100.0));
        assert_eq!(apple_caps.cpu_score.as_ref().map(|s| s.point), Some(100.0));

        // macOS-only non-Apple GPU defaults to macOS; unscored generic GPU defaults to Windows.
        let mac_only = doc! {
            "_id": "hw_gpu_radeon-pro-5500m",
            "kind": "gpu",
            "name": "AMD Radeon Pro 5500M",
            "performanceEstimates": [sample_estimate("gpu", "macos", 85.0)]
        };
        assert_eq!(
            default_platform_for_hardware(&mac_only),
            HardwarePlatform::Macos
        );

        let unscored = doc! { "_id": "hw_gpu_unknown", "kind": "gpu", "name": "Unknown GPU" };
        assert_eq!(
            default_platform_for_hardware(&unscored),
            HardwarePlatform::Windows
        );
    }

    #[test]
    fn compatibility_filters_cover_gpu_cpu_soc_and_all_modes() {
        let gpu_doc = doc! {
            "_id": "hw_gpu_geforce-gtx-660",
            "kind": "gpu",
            "name": "NVIDIA GeForce GTX 660",
            "variant": { "vramBytes": 2_147_483_648_i64 },
            "researchedSpecs": {
                "graphicsFeatures": { "value": ["DirectX:11", "DirectX-feature-level:11_0", "Vulkan:1.2", "OpenGL:4.6"] }
            },
            "performanceEstimates": [sample_estimate("gpu", "windows", 35.0)]
        };
        let gpu_caps = extract_hardware_capabilities(&gpu_doc, HardwarePlatform::Windows);

        // Playable mode: point <= 35.0
        let playable = build_hardware_compatibility_filters(
            &gpu_caps,
            RequirementTier::Minimum,
            CompatibilityMode::Playable,
            true,
        );
        let playable_json = Value::Array(playable.clone());
        assert!(
            playable_json
                .to_string()
                .contains(r#""requirements.windows.minimum.computed.gpuScore.point":{"lte":35.0}"#)
        );
        assert!(playable_json.to_string().contains("gpuGenericOnly"));
        assert!(playable_json.to_string().contains("effectiveVramBytes"));
        assert!(playable_json.to_string().contains("directxVersion"));
        assert!(playable_json.to_string().contains("isUnifiedMemory"));

        // Strict mode: upper <= lower (26.25), without generic fallback
        let strict = build_hardware_compatibility_filters(
            &gpu_caps,
            RequirementTier::Recommended,
            CompatibilityMode::Strict,
            false,
        );
        let strict_str = Value::Array(strict).to_string();
        assert!(strict_str.contains(
            r#""requirements.windows.recommended.computed.gpuScore.upper":{"lte":26.25}"#
        ));
        assert!(!strict_str.contains("gpuGenericOnly"));

        // Borderline mode: lower <= upper (43.75)
        let borderline = build_hardware_compatibility_filters(
            &gpu_caps,
            RequirementTier::Minimum,
            CompatibilityMode::Borderline,
            false,
        );
        let borderline_str = Value::Array(borderline).to_string();
        assert!(
            borderline_str.contains(
                r#""requirements.windows.minimum.computed.gpuScore.lower":{"lte":43.75}"#
            )
        );

        // CPU filter uses cpuScore only, no VRAM or GPU API gates
        let cpu_doc = doc! {
            "_id": "hw_cpu_core-i5-8400",
            "kind": "cpu",
            "name": "Intel Core i5-8400",
            "performanceEstimates": [sample_estimate("cpu", "windows", 100.0)]
        };
        let cpu_caps = extract_hardware_capabilities(&cpu_doc, HardwarePlatform::Windows);
        let cpu_filters = build_hardware_compatibility_filters(
            &cpu_caps,
            RequirementTier::Minimum,
            CompatibilityMode::Playable,
            true,
        );
        let cpu_str = Value::Array(cpu_filters).to_string();
        assert!(
            cpu_str.contains(
                r#""requirements.windows.minimum.computed.cpuScore.point":{"lte":100.0}"#
            )
        );
        assert!(cpu_str.contains("cpuGenericOnly"));
        assert!(!cpu_str.contains("gpuScore"));
        assert!(!cpu_str.contains("effectiveVramBytes"));

        // SoC filter includes both GPU and CPU clauses and omits dedicated-only unified-memory exclusion
        let soc_doc = doc! {
            "_id": "hw_soc_apple-m1_8gpu",
            "kind": "soc",
            "name": "Apple M1",
            "variant": { "appleSiliconConfig": { "chip": "M1", "cores": 8, "gpuCores": 8 } },
            "researchedSpecs": { "graphicsFeatures": { "value": ["Metal:3.0"] } },
            "performanceEstimates": [
                sample_estimate("gpu", "macos", 100.0),
                sample_estimate("cpu", "macos", 100.0),
            ]
        };
        let soc_caps = extract_hardware_capabilities(&soc_doc, HardwarePlatform::Macos);
        let soc_filters = build_hardware_compatibility_filters(
            &soc_caps,
            RequirementTier::Minimum,
            CompatibilityMode::Playable,
            false,
        );
        let soc_str = Value::Array(soc_filters).to_string();
        assert!(soc_str.contains("gpuScore.point"));
        assert!(soc_str.contains("cpuScore.point"));
        assert!(soc_str.contains("metalVersion"));
        assert!(!soc_str.contains("isUnifiedMemory"));
    }
}

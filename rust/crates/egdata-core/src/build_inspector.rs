//! Static and streaming build manifest inspection: SDK fingerprinting, anti-cheat readiness,
//! storage breakdown, and technology/size diffing across observed builds.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::OnceLock;

use bson::{Bson, Document};
use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::builds::{BuildDocument, BuildTechnology, effective_build_platform};

const LARGE_PROTECTED_EXE_BYTES: u64 = 250_000_000;
const MAX_EVIDENCE_PATHS: usize = 20;
const MAX_EXECUTABLES: usize = 10;

/// Borrowed file snapshot entry fed into [`InspectorAccumulator`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InspectorFileEntry<'a> {
    pub file_name: &'a str,
    pub file_hash: Option<&'a str>,
    pub file_size: u64,
    pub file_meta_flags: u64,
    pub mime_type: Option<&'a str>,
    pub install_tags: &'a [String],
}

/// Detected SDK, upscaler, engine, audio, or online-service binary in a build manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SdkVersionFinding {
    pub file_name: String,
    pub base_name: String,
    pub category: String,
    pub technology: String,
    pub detected_version: Option<String>,
    pub file_hash: Option<String>,
    pub file_size: u64,
}

/// Anti-cheat and Linux/Proton/Heroic readiness summary for a build manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AntiCheatAudit {
    pub providers: Vec<String>,
    pub has_linux_module: bool,
    pub config_files: Vec<String>,
    pub evidence_paths: Vec<String>,
    pub linux_readiness: String,
}

/// File count and byte total for one storage classification bucket.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StorageBucket {
    pub file_count: u64,
    pub total_bytes: u64,
}

impl StorageBucket {
    fn add(&mut self, bytes: u64) {
        self.file_count = self.file_count.saturating_add(1);
        self.total_bytes = self.total_bytes.saturating_add(bytes);
    }
}

/// Deterministic storage buckets across a build manifest.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StorageBuckets {
    pub executables_and_libraries: StorageBucket,
    pub archives_and_bundles: StorageBucket,
    pub audio: StorageBucket,
    pub video: StorageBucket,
    pub shaders_and_caches: StorageBucket,
    pub config_and_localization: StorageBucket,
    pub other: StorageBucket,
}

/// Largest executable entry surfaced in [`StorageBreakdown`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecutableEntry {
    pub path: String,
    pub size_bytes: u64,
}

/// Aggregated file count and byte footprint for one manifest install tag.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InstallTagSummary {
    pub tag: String,
    pub file_count: u64,
    pub total_bytes: u64,
}

/// Storage breakdown across file categories, top executables, and install tags.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StorageBreakdown {
    pub total_files: u64,
    pub total_bytes: u64,
    pub buckets: StorageBuckets,
    pub executables: Vec<ExecutableEntry>,
    pub install_tags: Vec<InstallTagSummary>,
}

/// Complete manifest inspection report produced by [`InspectorAccumulator::finish`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BuildInspectionReport {
    pub sdk_versions: Vec<SdkVersionFinding>,
    pub anti_cheat_audit: AntiCheatAudit,
    pub storage_breakdown: StorageBreakdown,
}

/// Size comparison between a current and previous build for a single metric.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SizeDelta {
    pub current: Option<u64>,
    pub previous: Option<u64>,
    pub delta: Option<i64>,
}

/// Build size deltas across installed, download, and manifest byte totals.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BuildSizeDeltas {
    pub installed_size_bytes: SizeDelta,
    pub download_size_bytes: SizeDelta,
    pub manifest_file_bytes: SizeDelta,
}

/// Pure diff of technologies and sizes between two observed builds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BuildTechnologyDiff {
    pub added: Vec<BuildTechnology>,
    pub removed: Vec<BuildTechnology>,
    pub size_deltas: BuildSizeDeltas,
}

struct SdkSignature {
    base_name: &'static str,
    category: &'static str,
    technology: &'static str,
}

const SDK_SIGNATURES: &[SdkSignature] = &[
    SdkSignature {
        base_name: "nvngx_dlss.dll",
        category: "Upscaling",
        technology: "NVIDIA DLSS",
    },
    SdkSignature {
        base_name: "nvngx_dlssg.dll",
        category: "Frame Generation",
        technology: "NVIDIA DLSS Frame Generation",
    },
    SdkSignature {
        base_name: "nvngx_dlssd.dll",
        category: "Upscaling",
        technology: "NVIDIA DLSS Ray Reconstruction",
    },
    SdkSignature {
        base_name: "sl.interposer.dll",
        category: "Upscaling",
        technology: "NVIDIA Streamline",
    },
    SdkSignature {
        base_name: "sl.dlss_g.dll",
        category: "Frame Generation",
        technology: "NVIDIA Streamline DLSS-G",
    },
    SdkSignature {
        base_name: "amd_fidelityfx_dx12.dll",
        category: "Upscaling",
        technology: "AMD FidelityFX (DX12)",
    },
    SdkSignature {
        base_name: "amd_fidelityfx_vk.dll",
        category: "Upscaling",
        technology: "AMD FidelityFX (Vulkan)",
    },
    SdkSignature {
        base_name: "ffx_fsr2_api_x64.dll",
        category: "Upscaling",
        technology: "AMD FSR 2",
    },
    SdkSignature {
        base_name: "ffx_fsr3_x64.dll",
        category: "Upscaling",
        technology: "AMD FSR 3",
    },
    SdkSignature {
        base_name: "libxess.dll",
        category: "Upscaling",
        technology: "Intel XeSS",
    },
    SdkSignature {
        base_name: "libxess_fg.dll",
        category: "Frame Generation",
        technology: "Intel XeSS Frame Generation",
    },
    SdkSignature {
        base_name: "eossdk-win64-shipping.dll",
        category: "Online Services",
        technology: "Epic Online Services",
    },
    SdkSignature {
        base_name: "libeossdk-linux-shipping.so",
        category: "Online Services",
        technology: "Epic Online Services",
    },
    SdkSignature {
        base_name: "libeossdk-mac-shipping.dylib",
        category: "Online Services",
        technology: "Epic Online Services",
    },
    SdkSignature {
        base_name: "steam_api64.dll",
        category: "Online Services",
        technology: "Steamworks",
    },
    SdkSignature {
        base_name: "steam_api.dll",
        category: "Online Services",
        technology: "Steamworks",
    },
    SdkSignature {
        base_name: "unityplayer.dll",
        category: "Engine",
        technology: "Unity",
    },
    SdkSignature {
        base_name: "gameassembly.dll",
        category: "Engine",
        technology: "Unity IL2CPP",
    },
    SdkSignature {
        base_name: "fmod.dll",
        category: "Audio",
        technology: "FMOD",
    },
    SdkSignature {
        base_name: "fmodstudio.dll",
        category: "Audio",
        technology: "FMOD Studio",
    },
    SdkSignature {
        base_name: "aksoundengine.dll",
        category: "Audio",
        technology: "Wwise",
    },
    SdkSignature {
        base_name: "bink2w64.dll",
        category: "Video",
        technology: "Bink Video 2",
    },
];

struct KnownHashFingerprint {
    base_name: &'static str,
    sha1: &'static str,
    version: &'static str,
}

const KNOWN_SHA1_FINGERPRINTS: &[KnownHashFingerprint] = &[
    KnownHashFingerprint {
        base_name: "nvngx_dlss.dll",
        sha1: "6a8818c3c2957b28f0f43f8e2e6f1e4f58f9b0a1",
        version: "3.7.20",
    },
    KnownHashFingerprint {
        base_name: "nvngx_dlss.dll",
        sha1: "4b1d5a7c0b3e9c8f1a2d4e6f8a0b2c4d6e8f0a12",
        version: "3.5.10",
    },
    KnownHashFingerprint {
        base_name: "nvngx_dlssg.dll",
        sha1: "8c2e4f6a1b3d5e7f9a0b2c4d6e8f1a3b5c7d9e01",
        version: "3.7.10",
    },
    KnownHashFingerprint {
        base_name: "sl.interposer.dll",
        sha1: "1f2e3d4c5b6a79887766554433221100aabbccdd",
        version: "2.4.11",
    },
    KnownHashFingerprint {
        base_name: "ffx_fsr3_x64.dll",
        sha1: "99aabbccddeeff00112233445566778899aabbcc",
        version: "3.1.2",
    },
    KnownHashFingerprint {
        base_name: "libxess.dll",
        sha1: "7766554433221100ffeeddccbbaa998877665544",
        version: "1.3.1",
    },
    KnownHashFingerprint {
        base_name: "eossdk-win64-shipping.dll",
        sha1: "11223344556677889900aabbccddeeff00112233",
        version: "1.16.3",
    },
];

fn dotted_version_regex() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(?:^|[^0-9a-z])v?(\d+\.\d+(?:\.\d+){0,2})(?:$|[^0-9a-z])").ok()
    })
    .as_ref()
}

fn marker_version_regex() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(?:^|[^0-9a-z])(?:fsr|dlss|xess|ue)[_-]?(\d+(?:\.\d+)*)(?:$|[^0-9a-z])")
            .ok()
    })
    .as_ref()
}

fn lookup_sdk(base_lower: &str) -> Option<(&'static str, &'static str)> {
    if let Some(sig) = SDK_SIGNATURES
        .iter()
        .find(|sig| sig.base_name == base_lower)
    {
        return Some((sig.category, sig.technology));
    }
    if base_lower.contains("unrealengine") {
        return Some(("Engine", "Unreal Engine"));
    }
    None
}

fn lookup_known_sha1(base_lower: &str, file_hash: Option<&str>) -> Option<&'static str> {
    let hash = file_hash?.trim();
    if hash.len() != 40 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let normalized = hash.to_ascii_lowercase();
    KNOWN_SHA1_FINGERPRINTS
        .iter()
        .find(|entry| entry.base_name == base_lower && entry.sha1 == normalized)
        .map(|entry| entry.version)
}

fn extract_path_version(file_name: &str) -> Option<String> {
    if let Some(cap) = dotted_version_regex().and_then(|re| re.captures(file_name))
        && let Some(m) = cap.get(1)
    {
        return Some(m.as_str().to_string());
    }
    if let Some(cap) = marker_version_regex().and_then(|re| re.captures(file_name))
        && let Some(m) = cap.get(1)
    {
        return Some(m.as_str().to_string());
    }
    None
}

fn detect_sdk_version(
    base_lower: &str,
    file_name: &str,
    file_hash: Option<&str>,
) -> Option<String> {
    lookup_known_sha1(base_lower, file_hash)
        .map(str::to_string)
        .or_else(|| extract_path_version(file_name))
}

fn extract_u64(value: Option<&Bson>) -> u64 {
    match value {
        Some(Bson::Int32(v)) if *v >= 0 => *v as u64,
        Some(Bson::Int64(v)) if *v >= 0 => *v as u64,
        Some(Bson::Double(v)) if *v >= 0.0 && v.is_finite() && *v <= u64::MAX as f64 => *v as u64,
        _ => 0,
    }
}

fn extract_install_tags(value: Option<&Bson>) -> Vec<String> {
    match value {
        Some(Bson::Array(items)) => items
            .iter()
            .filter_map(|item| item.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect(),
        _ => Vec::new(),
    }
}

fn is_config_extension(ext: Option<&str>) -> bool {
    matches!(
        ext,
        Some("ini" | "json" | "xml" | "cfg" | "locres" | "txt" | "csv" | "yaml")
    )
}

/// Streaming constant-memory accumulator that inspects a build manifest file by file.
#[derive(Debug, Clone)]
pub struct InspectorAccumulator {
    platform: String,
    sdk_versions: Vec<SdkVersionFinding>,
    providers: BTreeSet<String>,
    has_kernel_anticheat: bool,
    has_anticheat_linux_module: bool,
    eos_linux_paths: BTreeSet<String>,
    config_files: BTreeSet<String>,
    evidence_paths: BTreeSet<String>,
    storage: StorageBreakdown,
    executables: Vec<ExecutableEntry>,
    install_tags: HashMap<String, (u64, u64)>,
}

impl InspectorAccumulator {
    /// Create a new accumulator for a build targeting `platform`.
    pub fn new(platform: impl Into<String>) -> Self {
        Self {
            platform: platform.into(),
            sdk_versions: Vec::new(),
            providers: BTreeSet::new(),
            has_kernel_anticheat: false,
            has_anticheat_linux_module: false,
            eos_linux_paths: BTreeSet::new(),
            config_files: BTreeSet::new(),
            evidence_paths: BTreeSet::new(),
            storage: StorageBreakdown::default(),
            executables: Vec::new(),
            install_tags: HashMap::new(),
        }
    }

    /// Extract file fields from a raw MongoDB `files` document and feed into the inspector.
    pub fn feed_document(&mut self, doc: &Document) {
        let Ok(file_name) = doc.get_str("fileName") else {
            return;
        };
        if file_name.is_empty() {
            return;
        }
        let file_hash = doc.get_str("fileHash").ok().filter(|s| !s.is_empty());
        let file_size = extract_u64(doc.get("fileSize"));
        let file_meta_flags = extract_u64(doc.get("fileMetaFlags"));
        let mime_type = doc.get_str("mimeType").ok().filter(|s| !s.is_empty());
        let install_tags = extract_install_tags(doc.get("installTags"));
        self.feed_entry(InspectorFileEntry {
            file_name,
            file_hash,
            file_size,
            file_meta_flags,
            mime_type,
            install_tags: &install_tags,
        });
    }

    /// Inspect a single manifest file entry incrementally.
    pub fn feed_entry(&mut self, entry: InspectorFileEntry<'_>) {
        if entry.file_name.is_empty() {
            return;
        }
        let base_name = entry
            .file_name
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or(entry.file_name);
        let base_lower = base_name.to_ascii_lowercase();
        let path_lower = entry.file_name.to_ascii_lowercase().replace('\\', "/");
        let ext = base_lower
            .rfind('.')
            .filter(|idx| *idx > 0)
            .map(|idx| &base_lower[idx + 1..]);

        self.record_sdk(&entry, base_name, &base_lower);
        self.record_anticheat(&entry, &base_lower, &path_lower, ext);
        self.record_storage(&entry, &base_lower, ext);
    }

    fn record_sdk(&mut self, entry: &InspectorFileEntry<'_>, base_name: &str, base_lower: &str) {
        if let Some((category, technology)) = lookup_sdk(base_lower) {
            let detected_version = detect_sdk_version(base_lower, entry.file_name, entry.file_hash);
            self.sdk_versions.push(SdkVersionFinding {
                file_name: entry.file_name.to_string(),
                base_name: base_name.to_string(),
                category: category.to_string(),
                technology: technology.to_string(),
                detected_version,
                file_hash: entry.file_hash.map(str::to_string),
                file_size: entry.file_size,
            });
        }
    }

    fn record_anticheat(
        &mut self,
        entry: &InspectorFileEntry<'_>,
        base_lower: &str,
        path_lower: &str,
        ext: Option<&str>,
    ) {
        let mut matched_evidence = false;

        let is_eac = path_lower.contains("easyanticheat/")
            || base_lower == "easyanticheat_eos_setup.exe"
            || base_lower == "epiceaclauncher.ini"
            || base_lower == "easyanticheat_x64.so"
            || base_lower == "easyanticheat_x86.so"
            || base_lower.starts_with("easyanticheat");
        if is_eac {
            self.providers.insert("EasyAntiCheat".to_string());
            self.has_kernel_anticheat = true;
            matched_evidence = true;
            if base_lower == "easyanticheat_x64.so" || base_lower == "easyanticheat_x86.so" {
                self.has_anticheat_linux_module = true;
            }
            if base_lower == "epiceaclauncher.ini" || is_config_extension(ext) {
                self.config_files.insert(entry.file_name.to_string());
            }
        }

        let is_battleye = path_lower.contains("battleye/")
            || base_lower == "beservice_x64.exe"
            || base_lower == "belauncher.ini"
            || base_lower == "beclient_x64.so"
            || base_lower.starts_with("beservice")
            || base_lower.starts_with("beclient");
        if is_battleye {
            self.providers.insert("BattlEye".to_string());
            self.has_kernel_anticheat = true;
            matched_evidence = true;
            if base_lower == "beclient_x64.so"
                || (ext == Some("so") && base_lower.contains("beclient"))
            {
                self.has_anticheat_linux_module = true;
            }
            if base_lower == "belauncher.ini" || is_config_extension(ext) {
                self.config_files.insert(entry.file_name.to_string());
            }
        }

        if base_lower == "vgk.sys" {
            self.providers.insert("Vanguard".to_string());
            self.has_kernel_anticheat = true;
            matched_evidence = true;
        }
        if path_lower.contains("equ8") {
            self.providers.insert("EQU8".to_string());
            self.has_kernel_anticheat = true;
            matched_evidence = true;
        }
        if path_lower.contains("nprotect") || base_lower.contains("gameguard") {
            self.providers.insert("nProtect GameGuard".to_string());
            self.has_kernel_anticheat = true;
            matched_evidence = true;
        }
        if path_lower.contains("denuvo") {
            self.providers.insert("Denuvo".to_string());
            matched_evidence = true;
        }
        if ext == Some("exe") && entry.file_size > LARGE_PROTECTED_EXE_BYTES {
            self.providers
                .insert("largeProtectedExecutable".to_string());
            matched_evidence = true;
        }
        if base_lower == "libeossdk-linux-shipping.so" {
            self.eos_linux_paths.insert(entry.file_name.to_string());
        }
        if matched_evidence {
            self.evidence_paths.insert(entry.file_name.to_string());
        }
    }

    fn record_storage(
        &mut self,
        entry: &InspectorFileEntry<'_>,
        base_lower: &str,
        ext: Option<&str>,
    ) {
        self.storage.total_files = self.storage.total_files.saturating_add(1);
        self.storage.total_bytes = self.storage.total_bytes.saturating_add(entry.file_size);

        let is_exec_flag = (entry.file_meta_flags & 4) != 0;
        let is_pe_mime = entry.mime_type.is_some_and(|m| {
            m.eq_ignore_ascii_case("application/vnd.microsoft.portable-executable")
        });
        let is_exec_ext = matches!(ext, Some("exe" | "dll" | "so" | "dylib"));

        if is_exec_ext || is_exec_flag || is_pe_mime {
            self.storage
                .buckets
                .executables_and_libraries
                .add(entry.file_size);
        } else if matches!(
            ext,
            Some(
                "pak"
                    | "utoc"
                    | "ucas"
                    | "bundle"
                    | "assets"
                    | "ress"
                    | "ba2"
                    | "vpk"
                    | "arc"
                    | "zip"
                    | "7z"
            )
        ) {
            self.storage
                .buckets
                .archives_and_bundles
                .add(entry.file_size);
        } else if matches!(
            ext,
            Some("bank" | "bnk" | "wem" | "ogg" | "wav" | "mp3" | "flac" | "fsb")
        ) {
            self.storage.buckets.audio.add(entry.file_size);
        } else if matches!(ext, Some("bk2" | "mp4" | "webm" | "mov" | "usm" | "ivf")) {
            self.storage.buckets.video.add(entry.file_size);
        } else if matches!(
            ext,
            Some("ushaderbytecode" | "upipelinecache" | "pso" | "dxil" | "spv" | "shader")
        ) {
            self.storage.buckets.shaders_and_caches.add(entry.file_size);
        } else if is_config_extension(ext) {
            self.storage
                .buckets
                .config_and_localization
                .add(entry.file_size);
        } else {
            self.storage.buckets.other.add(entry.file_size);
        }

        if base_lower.ends_with(".exe") || is_exec_flag {
            self.executables.push(ExecutableEntry {
                path: entry.file_name.to_string(),
                size_bytes: entry.file_size,
            });
            self.executables.sort_by(|a, b| {
                b.size_bytes
                    .cmp(&a.size_bytes)
                    .then_with(|| a.path.cmp(&b.path))
            });
            self.executables.truncate(MAX_EXECUTABLES);
        }

        for tag in entry.install_tags {
            let slot = self.install_tags.entry(tag.clone()).or_insert((0, 0));
            slot.0 = slot.0.saturating_add(1);
            slot.1 = slot.1.saturating_add(entry.file_size);
        }
    }

    /// Finalize accumulated manifest metrics into a deterministic [`BuildInspectionReport`].
    pub fn finish(mut self) -> BuildInspectionReport {
        self.sdk_versions
            .sort_by(|a, b| a.file_name.cmp(&b.file_name));

        let has_eos_linux = !self.eos_linux_paths.is_empty();
        let has_any_anticheat = !self.providers.is_empty();
        let has_linux_module =
            self.has_anticheat_linux_module || (has_any_anticheat && has_eos_linux);
        if has_any_anticheat {
            self.evidence_paths.extend(self.eos_linux_paths);
        }

        let platform_lower = self.platform.to_ascii_lowercase();
        let linux_readiness =
            if matches!(platform_lower.as_str(), "linux" | "mac" | "macos" | "osx") {
                "native_linux_or_mac"
            } else if self.has_kernel_anticheat && has_linux_module {
                "anticheat_linux_module_present"
            } else if self.has_kernel_anticheat {
                "windows_anticheat_without_linux_module"
            } else {
                "no_kernel_anticheat_detected"
            };

        let mut evidence_paths: Vec<String> = self.evidence_paths.into_iter().collect();
        evidence_paths.truncate(MAX_EVIDENCE_PATHS);

        let mut install_tags: Vec<InstallTagSummary> = self
            .install_tags
            .into_iter()
            .map(|(tag, (file_count, total_bytes))| InstallTagSummary {
                tag,
                file_count,
                total_bytes,
            })
            .collect();
        install_tags.sort_by(|a, b| {
            b.total_bytes
                .cmp(&a.total_bytes)
                .then_with(|| a.tag.cmp(&b.tag))
        });

        self.storage.executables = self.executables;
        self.storage.install_tags = install_tags;

        BuildInspectionReport {
            sdk_versions: self.sdk_versions,
            anti_cheat_audit: AntiCheatAudit {
                providers: self.providers.into_iter().collect(),
                has_linux_module,
                config_files: self.config_files.into_iter().collect(),
                evidence_paths,
                linux_readiness: linux_readiness.to_string(),
            },
            storage_breakdown: self.storage,
        }
    }
}

/// Merge multiple platform [`AntiCheatAudit`] reports into a single offer-level summary.
pub fn merge_anti_cheat_audits(audits: &[(&str, &AntiCheatAudit)]) -> AntiCheatAudit {
    let mut providers = BTreeSet::new();
    let mut config_files = BTreeSet::new();
    let mut evidence_paths = BTreeSet::new();
    let mut has_linux_module = false;
    let mut has_native_linux_or_mac = false;
    let mut has_anticheat_linux = false;
    let mut has_windows_without_linux = false;

    for (platform, audit) in audits {
        for p in &audit.providers {
            providers.insert(p.clone());
        }
        for c in &audit.config_files {
            config_files.insert(c.clone());
        }
        for e in &audit.evidence_paths {
            evidence_paths.insert(e.clone());
        }
        if audit.has_linux_module {
            has_linux_module = true;
        }
        if matches!(
            platform.to_ascii_lowercase().as_str(),
            "linux" | "mac" | "macos" | "osx"
        ) {
            has_native_linux_or_mac = true;
        }
        match audit.linux_readiness.as_str() {
            "anticheat_linux_module_present" => has_anticheat_linux = true,
            "windows_anticheat_without_linux_module" => has_windows_without_linux = true,
            _ => {}
        }
    }

    let linux_readiness = if has_native_linux_or_mac {
        "native_linux_or_mac"
    } else if has_anticheat_linux {
        "anticheat_linux_module_present"
    } else if has_windows_without_linux {
        "windows_anticheat_without_linux_module"
    } else {
        "no_kernel_anticheat_detected"
    };

    let mut evidence: Vec<String> = evidence_paths.into_iter().collect();
    evidence.truncate(MAX_EVIDENCE_PATHS);

    AntiCheatAudit {
        providers: providers.into_iter().collect(),
        has_linux_module,
        config_files: config_files.into_iter().collect(),
        evidence_paths: evidence,
        linux_readiness: linux_readiness.to_string(),
    }
}

fn normalized_technologies(build: &BuildDocument) -> BTreeMap<(String, String), BuildTechnology> {
    let mut map = BTreeMap::new();
    for tech in build.technologies.as_deref().unwrap_or_default() {
        map.insert(
            (tech.section.clone(), tech.technology.clone()),
            tech.clone(),
        );
    }
    map
}

fn size_delta(current: Option<u64>, previous: Option<u64>) -> SizeDelta {
    let delta = current.zip(previous).and_then(|(c, p)| {
        let ci = i64::try_from(c).ok()?;
        let pi = i64::try_from(p).ok()?;
        ci.checked_sub(pi)
    });
    SizeDelta {
        current,
        previous,
        delta,
    }
}

/// Compare two builds' recorded technologies and size metrics.
pub fn diff_build_technologies(
    previous: &BuildDocument,
    current: &BuildDocument,
) -> BuildTechnologyDiff {
    let prev_map = normalized_technologies(previous);
    let curr_map = normalized_technologies(current);

    let added = curr_map
        .iter()
        .filter(|(k, _)| !prev_map.contains_key(*k))
        .map(|(_, v)| v.clone())
        .collect();
    let removed = prev_map
        .iter()
        .filter(|(k, _)| !curr_map.contains_key(*k))
        .map(|(_, v)| v.clone())
        .collect();

    BuildTechnologyDiff {
        added,
        removed,
        size_deltas: BuildSizeDeltas {
            installed_size_bytes: size_delta(
                current.installed_size_bytes,
                previous.installed_size_bytes,
            ),
            download_size_bytes: size_delta(
                current.download_size_bytes,
                previous.download_size_bytes,
            ),
            manifest_file_bytes: size_delta(
                current.manifest_file_bytes,
                previous.manifest_file_bytes,
            ),
        },
    }
}

/// Convenience helper returning the platform string used for [`InspectorAccumulator::new`].
pub fn build_inspector_platform(build: &BuildDocument) -> &str {
    effective_build_platform(build)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bson::{doc, oid::ObjectId};

    fn dummy_build(
        technologies: Option<Vec<BuildTechnology>>,
        installed: Option<u64>,
        download: Option<u64>,
        manifest_bytes: Option<u64>,
    ) -> BuildDocument {
        BuildDocument {
            id: ObjectId::new(),
            app_name: "TestApp".into(),
            build_version: "1.0.0".into(),
            label_name: "Live-Windows".into(),
            platform: Some("Windows".into()),
            hash: "abc".into(),
            source_manifest_hash: None,
            manifest_id: Some("m1".into()),
            manifest_status: Some(crate::builds::ManifestStatus::Verified),
            manifest_parser_version: None,
            manifest_processed_at: None,
            manifest_file_count: None,
            manifest_file_bytes: manifest_bytes,
            manifest_error_code: None,
            first_seen_at: None,
            last_seen_at: None,
            previous_observed_build_id: None,
            technologies,
            download_size_bytes: download,
            installed_size_bytes: installed,
            created_at: None,
            updated_at: None,
        }
    }

    #[test]
    fn sdk_fingerprinting_covers_known_hashes_path_versions_and_all_categories() {
        let mut acc = InspectorAccumulator::new("Windows");
        let files = [
            (
                "Engine/Binaries/Win64/nvngx_dlss.dll",
                Some("6a8818c3c2957b28f0f43f8e2e6f1e4f58f9b0a1"),
                10_000_000u64,
            ),
            (
                "Engine/Plugins/DLSS/v3.7.10/nvngx_dlssg.dll",
                Some("0000000000000000000000000000000000000000"),
                5_000_000,
            ),
            ("Engine/Plugins/FSR3/ffx_fsr3_x64.dll", None, 3_000_000),
            (
                "Game/Binaries/Win64/EOS-SDK-1.16.3/EOSSDK-Win64-Shipping.dll",
                None,
                12_000_000,
            ),
            ("Game/Binaries/Win64/UnrealEngine.dll", None, 4_000_000),
            ("Game/Binaries/Win64/fmodstudio.dll", None, 1_500_000),
            ("Game/Binaries/Win64/bink2w64.dll", None, 800_000),
            (
                "Game/Binaries/Win64/libxess.dll",
                Some("7766554433221100ffeeddccbbaa998877665544"),
                6_000_000,
            ),
            ("Game/Binaries/Win64/unrecognized.dll", None, 100_000),
        ];

        for (file_name, file_hash, file_size) in files {
            acc.feed_entry(InspectorFileEntry {
                file_name,
                file_hash,
                file_size,
                file_meta_flags: 0,
                mime_type: None,
                install_tags: &[],
            });
        }

        let report = acc.finish();
        assert_eq!(report.sdk_versions.len(), 8);
        assert!(
            report
                .sdk_versions
                .windows(2)
                .all(|w| w[0].file_name <= w[1].file_name)
        );

        let dlss = report
            .sdk_versions
            .iter()
            .find(|s| s.base_name == "nvngx_dlss.dll")
            .unwrap();
        assert_eq!(dlss.category, "Upscaling");
        assert_eq!(dlss.technology, "NVIDIA DLSS");
        assert_eq!(dlss.detected_version.as_deref(), Some("3.7.20"));

        let dlssg = report
            .sdk_versions
            .iter()
            .find(|s| s.base_name == "nvngx_dlssg.dll")
            .unwrap();
        assert_eq!(dlssg.detected_version.as_deref(), Some("3.7.10"));

        let fsr3 = report
            .sdk_versions
            .iter()
            .find(|s| s.base_name == "ffx_fsr3_x64.dll")
            .unwrap();
        assert_eq!(fsr3.detected_version.as_deref(), Some("3"));

        let eos = report
            .sdk_versions
            .iter()
            .find(|s| s.base_name == "EOSSDK-Win64-Shipping.dll")
            .unwrap();
        assert_eq!(eos.detected_version.as_deref(), Some("1.16.3"));

        let ue = report
            .sdk_versions
            .iter()
            .find(|s| s.base_name == "UnrealEngine.dll")
            .unwrap();
        assert_eq!(ue.technology, "Unreal Engine");
        assert_eq!(ue.detected_version, None);
    }

    #[test]
    fn anticheat_linux_readiness_covers_all_four_states_and_evidence_cap() {
        // 1. No kernel anti-cheat detected (even with Denuvo / large exe)
        let mut acc = InspectorAccumulator::new("Windows");
        acc.feed_entry(InspectorFileEntry {
            file_name: "Game/Binaries/Win64/Game-Win64-Shipping.exe",
            file_hash: None,
            file_size: 260_000_000,
            file_meta_flags: 4,
            mime_type: None,
            install_tags: &[],
        });
        acc.feed_entry(InspectorFileEntry {
            file_name: "Game/denuvo_helper.dll",
            file_hash: None,
            file_size: 1000,
            file_meta_flags: 0,
            mime_type: None,
            install_tags: &[],
        });
        let report = acc.finish();
        assert_eq!(
            report.anti_cheat_audit.linux_readiness,
            "no_kernel_anticheat_detected"
        );
        assert_eq!(
            report.anti_cheat_audit.providers,
            vec!["Denuvo", "largeProtectedExecutable"]
        );

        // 2. Windows anti-cheat without linux module
        let mut acc = InspectorAccumulator::new("Windows");
        acc.feed_entry(InspectorFileEntry {
            file_name: "EasyAntiCheat/EasyAntiCheat_EOS_Setup.exe",
            file_hash: None,
            file_size: 1_000_000,
            file_meta_flags: 4,
            mime_type: None,
            install_tags: &[],
        });
        acc.feed_entry(InspectorFileEntry {
            file_name: "EasyAntiCheat/EpicEACLauncher.ini",
            file_hash: None,
            file_size: 200,
            file_meta_flags: 0,
            mime_type: None,
            install_tags: &[],
        });
        acc.feed_entry(InspectorFileEntry {
            file_name: "BattlEye/BEService_x64.exe",
            file_hash: None,
            file_size: 2_000_000,
            file_meta_flags: 4,
            mime_type: None,
            install_tags: &[],
        });
        acc.feed_entry(InspectorFileEntry {
            file_name: "BattlEye/BELauncher.ini",
            file_hash: None,
            file_size: 150,
            file_meta_flags: 0,
            mime_type: None,
            install_tags: &[],
        });
        acc.feed_entry(InspectorFileEntry {
            file_name: "vgk.sys",
            file_hash: None,
            file_size: 500_000,
            file_meta_flags: 0,
            mime_type: None,
            install_tags: &[],
        });
        acc.feed_entry(InspectorFileEntry {
            file_name: "EQU8/equ8_helper.dll",
            file_hash: None,
            file_size: 10_000,
            file_meta_flags: 0,
            mime_type: None,
            install_tags: &[],
        });
        acc.feed_entry(InspectorFileEntry {
            file_name: "nProtect/GameGuard.des",
            file_hash: None,
            file_size: 10_000,
            file_meta_flags: 0,
            mime_type: None,
            install_tags: &[],
        });
        let report = acc.finish();
        assert_eq!(
            report.anti_cheat_audit.linux_readiness,
            "windows_anticheat_without_linux_module"
        );
        assert!(!report.anti_cheat_audit.has_linux_module);
        assert_eq!(
            report.anti_cheat_audit.providers,
            vec![
                "BattlEye",
                "EQU8",
                "EasyAntiCheat",
                "Vanguard",
                "nProtect GameGuard"
            ]
        );
        assert_eq!(
            report.anti_cheat_audit.config_files,
            vec![
                "BattlEye/BELauncher.ini",
                "EasyAntiCheat/EpicEACLauncher.ini"
            ]
        );

        // 3. Anticheat with Linux .so module (plus EOS linux .so and >20 evidence paths cap)
        let mut acc = InspectorAccumulator::new("Windows");
        acc.feed_entry(InspectorFileEntry {
            file_name: "EasyAntiCheat/easyanticheat_x64.so",
            file_hash: None,
            file_size: 500_000,
            file_meta_flags: 0,
            mime_type: None,
            install_tags: &[],
        });
        acc.feed_entry(InspectorFileEntry {
            file_name: "BattlEye/beclient_x64.so",
            file_hash: None,
            file_size: 400_000,
            file_meta_flags: 0,
            mime_type: None,
            install_tags: &[],
        });
        acc.feed_entry(InspectorFileEntry {
            file_name: "libeossdk-linux-shipping.so",
            file_hash: None,
            file_size: 300_000,
            file_meta_flags: 0,
            mime_type: None,
            install_tags: &[],
        });
        for i in 0..25 {
            acc.feed_document(&doc! {
                "fileName": format!("EasyAntiCheat/Certificates/cert_{i:02}.bin"),
                "fileSize": 128_i64,
            });
        }
        let report = acc.finish();
        assert_eq!(
            report.anti_cheat_audit.linux_readiness,
            "anticheat_linux_module_present"
        );
        assert!(report.anti_cheat_audit.has_linux_module);
        assert_eq!(
            report.anti_cheat_audit.evidence_paths.len(),
            MAX_EVIDENCE_PATHS
        );

        // 4. Native Linux or Mac
        let acc = InspectorAccumulator::new("Linux");
        let report = acc.finish();
        assert_eq!(
            report.anti_cheat_audit.linux_readiness,
            "native_linux_or_mac"
        );
    }

    #[test]
    fn storage_breakdown_buckets_executables_install_tags_and_document_decoding() {
        let mut acc = InspectorAccumulator::new("Windows");
        let docs = vec![
            doc! {
                "fileName": "",
                "fileSize": 999_i64,
            },
            doc! {
                "fileName": "Game.exe",
                "fileSize": 100_i32,
                "fileMetaFlags": 4_i32,
                "installTags": ["core", "win64"],
            },
            doc! {
                "fileName": "launcher_no_ext",
                "fileSize": 200.0_f64,
                "fileMetaFlags": 4_i64,
                "mimeType": "application/vnd.microsoft.portable-executable",
                "installTags": ["core"],
            },
            doc! {
                "fileName": "Content/Paks/pakchunk0.pak",
                "fileSize": 5000_i64,
                "installTags": ["pak"],
            },
            doc! {
                "fileName": "Content/Audio/Master.bank",
                "fileSize": 1000_i64,
            },
            doc! {
                "fileName": "Content/Movies/Intro.bk2",
                "fileSize": 2000_i64,
            },
            doc! {
                "fileName": "Content/Shaders/Global.ushaderbytecode",
                "fileSize": 700_i64,
            },
            doc! {
                "fileName": "Config/DefaultEngine.ini",
                "fileSize": 300_i64,
            },
            doc! {
                "fileName": "Content/Textures/hero.uasset",
                "fileSize": 400_i64,
            },
        ];
        for d in &docs {
            acc.feed_document(d);
        }
        // Feed 11 executables to test top-10 truncation
        for i in 0..11 {
            acc.feed_entry(InspectorFileEntry {
                file_name: &format!("bin/tool_{i:02}.exe"),
                file_hash: None,
                file_size: 1000 + i as u64,
                file_meta_flags: 4,
                mime_type: None,
                install_tags: &[],
            });
        }
        // Invalid doc without fileName should be ignored cleanly
        acc.feed_document(&doc! { "fileSize": 10_i64 });
        acc.feed_entry(InspectorFileEntry {
            file_name: "",
            file_hash: None,
            file_size: 10,
            file_meta_flags: 0,
            mime_type: None,
            install_tags: &[],
        });

        let report = acc.finish();
        let sb = &report.storage_breakdown;
        assert_eq!(sb.total_files, 19);
        assert_eq!(sb.buckets.executables_and_libraries.file_count, 13);
        assert_eq!(sb.buckets.archives_and_bundles.file_count, 1);
        assert_eq!(sb.buckets.audio.file_count, 1);
        assert_eq!(sb.buckets.video.file_count, 1);
        assert_eq!(sb.buckets.shaders_and_caches.file_count, 1);
        assert_eq!(sb.buckets.config_and_localization.file_count, 1);
        assert_eq!(sb.buckets.other.file_count, 1);
        assert_eq!(sb.executables.len(), 10);
        assert_eq!(sb.executables[0].path, "bin/tool_10.exe");
        assert_eq!(sb.install_tags[0].tag, "pak");
        assert_eq!(sb.install_tags[0].total_bytes, 5000);
        assert_eq!(sb.install_tags[1].tag, "core");
        assert_eq!(sb.install_tags[1].file_count, 2);
        assert_eq!(sb.install_tags[1].total_bytes, 300);
    }

    #[test]
    fn diff_and_merge_helpers_compute_expected_deltas_and_readiness() {
        let prev = dummy_build(
            Some(vec![
                BuildTechnology {
                    section: "Engine".into(),
                    technology: "Unreal Engine 5".into(),
                },
                BuildTechnology {
                    section: "Audio".into(),
                    technology: "FMOD".into(),
                },
            ]),
            Some(1000),
            Some(500),
            Some(950),
        );
        let curr = dummy_build(
            Some(vec![
                BuildTechnology {
                    section: "Engine".into(),
                    technology: "Unreal Engine 5".into(),
                },
                BuildTechnology {
                    section: "Upscaling".into(),
                    technology: "NVIDIA DLSS".into(),
                },
            ]),
            Some(1200),
            Some(450),
            None,
        );
        let diff = diff_build_technologies(&prev, &curr);
        assert_eq!(diff.added.len(), 1);
        assert_eq!(diff.added[0].technology, "NVIDIA DLSS");
        assert_eq!(diff.removed.len(), 1);
        assert_eq!(diff.removed[0].technology, "FMOD");
        assert_eq!(diff.size_deltas.installed_size_bytes.delta, Some(200));
        assert_eq!(diff.size_deltas.download_size_bytes.delta, Some(-50));
        assert_eq!(diff.size_deltas.manifest_file_bytes.delta, None);
        assert_eq!(build_inspector_platform(&curr), "Windows");

        let win_audit = AntiCheatAudit {
            providers: vec!["EasyAntiCheat".into()],
            has_linux_module: false,
            config_files: vec!["EasyAntiCheat/Settings.json".into()],
            evidence_paths: vec!["EasyAntiCheat/Setup.exe".into()],
            linux_readiness: "windows_anticheat_without_linux_module".into(),
        };
        let mac_audit = AntiCheatAudit {
            providers: vec![],
            has_linux_module: false,
            config_files: vec![],
            evidence_paths: vec![],
            linux_readiness: "native_linux_or_mac".into(),
        };
        let merged = merge_anti_cheat_audits(&[("Windows", &win_audit), ("Mac", &mac_audit)]);
        assert_eq!(merged.linux_readiness, "native_linux_or_mac");
        assert_eq!(merged.providers, vec!["EasyAntiCheat"]);

        let ac_linux = AntiCheatAudit {
            providers: vec!["EasyAntiCheat".into()],
            has_linux_module: true,
            config_files: vec![],
            evidence_paths: vec!["EasyAntiCheat/easyanticheat_x64.so".into()],
            linux_readiness: "anticheat_linux_module_present".into(),
        };
        let merged_ac = merge_anti_cheat_audits(&[("Windows", &ac_linux)]);
        assert_eq!(merged_ac.linux_readiness, "anticheat_linux_module_present");
        assert!(merged_ac.has_linux_module);

        let merged_win = merge_anti_cheat_audits(&[("Windows", &win_audit)]);
        assert_eq!(
            merged_win.linux_readiness,
            "windows_anticheat_without_linux_module"
        );

        let merged_empty = merge_anti_cheat_audits(&[]);
        assert_eq!(merged_empty.linux_readiness, "no_kernel_anticheat_detected");
    }

    #[test]
    fn edge_cases_cover_hash_validation_negative_sizes_and_tiebreakers() {
        let mut acc = InspectorAccumulator::new("Windows");
        // Invalid sha1 length, non-hex 40-char sha1, negative/non-finite sizes, non-string tags
        acc.feed_document(&doc! {
            "fileName": "Game/Plugins/dlss_2/nvngx_dlss.dll",
            "fileHash": "zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz",
            "fileSize": -5_i64,
            "fileMetaFlags": -1_i32,
            "installTags": ["", " ", 123_i32],
        });
        acc.feed_document(&doc! {
            "fileName": "Game/Plugins/sl.interposer.dll",
            "fileHash": "short",
            "fileSize": f64::NAN,
        });
        // Equal-size executables tie-break alphabetically
        acc.feed_entry(InspectorFileEntry {
            file_name: "b_tool.exe",
            file_hash: None,
            file_size: 500,
            file_meta_flags: 4,
            mime_type: None,
            install_tags: &["alpha".into(), "beta".into()],
        });
        acc.feed_entry(InspectorFileEntry {
            file_name: "a_tool.exe",
            file_hash: None,
            file_size: 500,
            file_meta_flags: 4,
            mime_type: None,
            install_tags: &["alpha".into(), "beta".into()],
        });
        // BattlEye generic .so with beclient in filename + non-config EAC file
        acc.feed_entry(InspectorFileEntry {
            file_name: "BattlEye/custom_beclient_linux.so",
            file_hash: None,
            file_size: 100,
            file_meta_flags: 0,
            mime_type: None,
            install_tags: &[],
        });
        acc.feed_entry(InspectorFileEntry {
            file_name: "EasyAntiCheat/readme.bin",
            file_hash: None,
            file_size: 50,
            file_meta_flags: 0,
            mime_type: None,
            install_tags: &[],
        });
        let report = acc.finish();
        assert_eq!(report.storage_breakdown.executables[0].path, "a_tool.exe");
        assert_eq!(report.storage_breakdown.executables[1].path, "b_tool.exe");
        assert_eq!(report.storage_breakdown.install_tags[0].tag, "alpha");
        assert_eq!(report.storage_breakdown.install_tags[1].tag, "beta");
        assert!(report.anti_cheat_audit.has_linux_module);
        assert_eq!(
            report.anti_cheat_audit.linux_readiness,
            "anticheat_linux_module_present"
        );
        assert_eq!(
            report.sdk_versions[0].detected_version.as_deref(),
            Some("2")
        );

        // Size delta handles i64 overflow gracefully (returns delta: None)
        let prev = dummy_build(None, Some(u64::MAX), Some(10), Some(20));
        let curr = dummy_build(None, Some(10), Some(10), Some(20));
        let diff = diff_build_technologies(&prev, &curr);
        assert_eq!(diff.size_deltas.installed_size_bytes.delta, None);
        assert_eq!(diff.size_deltas.download_size_bytes.delta, Some(0));
    }
}

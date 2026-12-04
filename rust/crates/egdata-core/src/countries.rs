//! Country codes, Epic pricing regions, country-to-region resolution, and age-rating mappings.

use serde::Serialize;
use std::{
    collections::{BTreeMap, HashSet},
    sync::{Arc, LazyLock, RwLock},
};

/// Minimum number of active pricing regions required to accept a dynamic DB snapshot.
pub const MIN_ACTIVE_REGIONS: usize = 40;

const REQUIRED_ACTIVE_REGIONS: [&str; 2] = ["US", "EURO"];

/// Metadata for an Epic Games Store pricing region.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RegionInfo {
    pub currency_code: &'static str,
    pub description: &'static str,
    pub countries: &'static [&'static str],
}

/// Owned metadata for a runtime-loaded Epic Games Store pricing region.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DynamicRegion {
    #[serde(skip_serializing)]
    pub code: String,
    pub currency_code: String,
    pub description: String,
    pub countries: Vec<String>,
}

/// Immutable snapshot of active pricing regions and their covered country codes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegionsSnapshot {
    regions: Vec<DynamicRegion>,
    countries: Vec<String>,
}

impl RegionsSnapshot {
    /// Build a snapshot from the compiled static fallback definitions.
    pub fn from_static() -> Self {
        let regions = REGIONS
            .iter()
            .map(|&(code, info)| DynamicRegion {
                code: code.to_owned(),
                currency_code: info.currency_code.to_owned(),
                description: info.description.to_owned(),
                countries: info.countries.iter().map(|&c| c.to_owned()).collect(),
            })
            .collect();
        let countries = COUNTRIES.iter().map(|&c| c.to_owned()).collect();
        Self { regions, countries }
    }

    /// Validate and normalize a set of regions loaded from MongoDB.
    ///
    /// Returns `None` if the snapshot is incomplete, missing required regions (`US`/`EURO`),
    /// or assigns the same country to multiple active regions.
    pub fn from_dynamic(raw_regions: Vec<DynamicRegion>) -> Option<Self> {
        let mut seen_codes = HashSet::new();
        let mut seen_countries = HashSet::new();
        let mut normalized = Vec::with_capacity(raw_regions.len());

        for region in raw_regions {
            let code = region.code.trim().to_owned();
            let currency_code = region.currency_code.trim().to_ascii_uppercase();
            if code.is_empty() || currency_code.is_empty() || !seen_codes.insert(code.clone()) {
                return None;
            }

            let mut countries = Vec::with_capacity(region.countries.len());
            let mut seen_in_region = HashSet::new();
            for raw_country in region.countries {
                let country = raw_country.trim().to_ascii_uppercase();
                if country.is_empty() || !seen_in_region.insert(country.clone()) {
                    continue;
                }
                if !seen_countries.insert(country.clone()) {
                    return None;
                }
                countries.push(country);
            }
            if countries.is_empty() {
                continue;
            }

            let description = region.description.trim();
            normalized.push(DynamicRegion {
                description: if description.is_empty() {
                    code.clone()
                } else {
                    description.to_owned()
                },
                code,
                currency_code,
                countries,
            });
        }

        if normalized.len() < MIN_ACTIVE_REGIONS {
            return None;
        }
        for required in REQUIRED_ACTIVE_REGIONS {
            if !normalized.iter().any(|r| r.code == required) {
                return None;
            }
        }

        normalized.sort_by(|a, b| a.code.cmp(&b.code));
        let mut countries: Vec<String> = seen_countries.into_iter().collect();
        countries.sort();
        Some(Self {
            regions: normalized,
            countries,
        })
    }

    pub fn regions(&self) -> &[DynamicRegion] {
        &self.regions
    }

    pub fn countries(&self) -> &[String] {
        &self.countries
    }

    pub fn contains_country(&self, country: &str) -> bool {
        self.countries
            .binary_search_by(|c| c.as_str().cmp(country))
            .is_ok()
    }

    pub fn get(&self, code: &str) -> Option<&DynamicRegion> {
        self.regions.iter().find(|r| r.code == code)
    }

    pub fn by_country(&self, country: &str) -> Option<&DynamicRegion> {
        self.regions
            .iter()
            .find(|r| r.countries.iter().any(|c| c == country))
    }

    pub fn region_for_country(&self, country: &str) -> Option<&str> {
        self.by_country(country).map(|r| r.code.as_str())
    }

    pub fn codes(&self) -> Vec<String> {
        self.regions.iter().map(|r| r.code.clone()).collect()
    }

    pub fn as_map(&self) -> BTreeMap<String, DynamicRegion> {
        self.regions
            .iter()
            .map(|r| (r.code.clone(), r.clone()))
            .collect()
    }
}

static ACTIVE_REGIONS: LazyLock<RwLock<Arc<RegionsSnapshot>>> =
    LazyLock::new(|| RwLock::new(Arc::new(RegionsSnapshot::from_static())));

/// Return the currently active pricing regions snapshot (DB-backed when synced, else static fallback).
pub fn active_regions() -> Arc<RegionsSnapshot> {
    ACTIVE_REGIONS
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
}

/// Validate and atomically swap the active pricing regions snapshot.
/// Returns `true` if applied, or `false` if rejected (leaving the previous snapshot intact).
pub fn replace_active_regions(regions: Vec<DynamicRegion>) -> bool {
    let Some(snapshot) = RegionsSnapshot::from_dynamic(regions) else {
        return false;
    };
    let mut guard = ACTIVE_REGIONS
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *guard = Arc::new(snapshot);
    true
}

/// Reset the active pricing regions snapshot back to the compiled static fallback.
pub fn reset_active_regions() {
    let mut guard = ACTIVE_REGIONS
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *guard = Arc::new(RegionsSnapshot::from_static());
}

/// Look up an active pricing region by its code (e.g. `"EURO"`, `"US"`).
pub fn active_region(code: &str) -> Option<DynamicRegion> {
    active_regions().get(code).cloned()
}

/// Resolve an Epic country code to its active pricing region code, falling back to `fallback`.
pub fn active_country_to_region(country: Option<&str>, fallback: &str) -> String {
    let Some(code) = country.filter(|value| !value.is_empty()) else {
        return fallback.to_owned();
    };
    active_regions()
        .region_for_country(code)
        .unwrap_or(fallback)
        .to_owned()
}

/// Look up an active pricing region by a member ISO alpha-2 country code.
pub fn active_region_by_country(country: &str) -> Option<DynamicRegion> {
    active_regions().by_country(country).cloned()
}

/// Resolve an ISO alpha-2 country code to its active pricing region code.
pub fn active_region_for_country(country: &str) -> Option<String> {
    active_regions()
        .region_for_country(country)
        .map(str::to_owned)
}

/// Return the currency code for an active pricing region, defaulting to `"USD"`.
pub fn active_region_currency(code: &str) -> String {
    active_regions()
        .get(code)
        .map_or("USD", |region| region.currency_code.as_str())
        .to_owned()
}

/// All 251 ISO-3166-1 alpha-2 country codes recognized by the Epic Games Store API.
pub const COUNTRIES: &[&str] = &[
    "AD", "AE", "AF", "AG", "AI", "AL", "AM", "AN", "AO", "AQ", "AR", "AS", "AT", "AU", "AW", "AX",
    "AZ", "BA", "BB", "BD", "BE", "BF", "BG", "BH", "BI", "BJ", "BL", "BM", "BN", "BO", "BQ", "BR",
    "BS", "BT", "BV", "BW", "BY", "BZ", "CA", "CC", "CD", "CF", "CG", "CH", "CI", "CK", "CL", "CM",
    "CN", "CO", "CR", "CU", "CV", "CW", "CX", "CY", "CZ", "DE", "DJ", "DK", "DM", "DO", "DZ", "EC",
    "EE", "EG", "EH", "ER", "ES", "ET", "FI", "FJ", "FK", "FM", "FO", "FR", "GA", "GB", "GD", "GE",
    "GF", "GG", "GH", "GI", "GL", "GM", "GN", "GP", "GQ", "GR", "GS", "GT", "GU", "GW", "GY", "HK",
    "HM", "HN", "HR", "HT", "HU", "ID", "IE", "IL", "IM", "IN", "IO", "IQ", "IR", "IS", "IT", "JE",
    "JM", "JO", "JP", "KE", "KG", "KH", "KI", "KM", "KN", "KP", "KR", "KW", "KY", "KZ", "LA", "LB",
    "LC", "LI", "LK", "LR", "LS", "LT", "LU", "LV", "LY", "MA", "MC", "MD", "ME", "MF", "MG", "MH",
    "MK", "ML", "MM", "MN", "MO", "MP", "MQ", "MR", "MS", "MT", "MU", "MV", "MW", "MX", "MY", "MZ",
    "NA", "NC", "NE", "NF", "NG", "NI", "NL", "NO", "NP", "NR", "NU", "NZ", "OM", "PA", "PE", "PF",
    "PG", "PH", "PK", "PL", "PM", "PN", "PR", "PS", "PT", "PW", "PY", "QA", "RE", "RO", "RS", "RU",
    "RW", "SA", "SB", "SC", "SD", "SE", "SG", "SH", "SI", "SJ", "SK", "SL", "SM", "SN", "SO", "SR",
    "SS", "ST", "SV", "SX", "SY", "SZ", "TC", "TD", "TF", "TG", "TH", "TJ", "TK", "TL", "TM", "TN",
    "TO", "TR", "TT", "TV", "TW", "TZ", "UA", "UG", "UM", "US", "UY", "UZ", "VA", "VC", "VE", "VG",
    "VI", "VN", "VU", "WF", "WS", "XK", "YE", "YT", "ZA", "ZM", "ZW",
];

/// All 54 Epic pricing regions in canonical key order.
pub const REGIONS: &[(&str, RegionInfo)] = &[
    (
        "AE",
        RegionInfo {
            currency_code: "AED",
            description: "United Arab Emirates",
            countries: &["AE"],
        },
    ),
    (
        "AFRICA",
        RegionInfo {
            currency_code: "USD",
            description: "Africa",
            countries: &[
                "LR", "TZ", "DJ", "LS", "YE", "UG", "MA", "DZ", "MG", "ML", "EH", "MR", "MU", "MW",
                "MZ", "ER", "AO", "ET", "NA", "ZM", "NE", "ZW", "BF", "RW", "BI", "BJ", "SC", "SD",
                "BW", "SL", "KE", "GA", "SN", "SO", "SS", "CD", "ST", "GH", "KM", "CF", "CG", "CI",
                "GM", "SZ", "GN", "GQ", "CM", "GW", "TD", "TG", "CV", "TN",
            ],
        },
    ),
    (
        "ANZ",
        RegionInfo {
            currency_code: "USD",
            description: "Oceania",
            countries: &[
                "CC", "TV", "MP", "NR", "FJ", "HM", "FM", "NU", "PW", "CK", "GU", "SB", "WF", "CX",
                "PG", "TK", "NF", "MH", "TO", "WS", "KI", "PN", "VU",
            ],
        },
    ),
    (
        "AR",
        RegionInfo {
            currency_code: "USD",
            description: "Argentina",
            countries: &["AR"],
        },
    ),
    (
        "AU",
        RegionInfo {
            currency_code: "AUD",
            description: "Australia",
            countries: &["AU"],
        },
    ),
    (
        "BG",
        RegionInfo {
            currency_code: "BGN",
            description: "Bulgaria",
            countries: &["BG"],
        },
    ),
    (
        "BR2",
        RegionInfo {
            currency_code: "BRL",
            description: "Brazil",
            countries: &["BR"],
        },
    ),
    (
        "CA",
        RegionInfo {
            currency_code: "CAD",
            description: "Canada",
            countries: &["CA"],
        },
    ),
    (
        "CH",
        RegionInfo {
            currency_code: "CHF",
            description: "Switzerland",
            countries: &["CH", "LI"],
        },
    ),
    (
        "CIS",
        RegionInfo {
            currency_code: "USD",
            description: "CIS",
            countries: &["UZ", "TJ", "MD", "TM", "AZ", "KG", "AM", "GE"],
        },
    ),
    (
        "CL2",
        RegionInfo {
            currency_code: "CLP",
            description: "Chile",
            countries: &["CL"],
        },
    ),
    (
        "CN2",
        RegionInfo {
            currency_code: "CNY",
            description: "China",
            countries: &["CN"],
        },
    ),
    (
        "CO2",
        RegionInfo {
            currency_code: "COP",
            description: "Colombia",
            countries: &["CO"],
        },
    ),
    (
        "CR2",
        RegionInfo {
            currency_code: "CRC",
            description: "Costa Rica",
            countries: &["CR"],
        },
    ),
    (
        "CZ",
        RegionInfo {
            currency_code: "CZK",
            description: "Czechia",
            countries: &["CZ"],
        },
    ),
    (
        "DK",
        RegionInfo {
            currency_code: "DKK",
            description: "Denmark",
            countries: &["DK"],
        },
    ),
    (
        "EAST",
        RegionInfo {
            currency_code: "USD",
            description: "Middle East/Central Asia",
            countries: &[
                "MN", "PS", "JO", "AF", "SY", "IQ", "IR", "MV", "LY", "LB", "PK", "OM", "LK",
            ],
        },
    ),
    (
        "EG",
        RegionInfo {
            currency_code: "USD",
            description: "Egypt",
            countries: &["EG"],
        },
    ),
    (
        "EURO",
        RegionInfo {
            currency_code: "EUR",
            description: "Europe",
            countries: &[
                "DE", "BE", "FI", "PT", "LT", "FO", "LU", "HR", "LV", "FR", "MC", "SI", "ME", "SK",
                "SM", "IE", "MK", "EE", "AD", "GL", "MT", "IS", "AL", "GR", "IT", "VA", "ES", "AT",
                "RE", "XK", "CY", "NL", "BA",
            ],
        },
    ),
    (
        "GB",
        RegionInfo {
            currency_code: "GBP",
            description: "United Kingdom",
            countries: &["GB", "GG", "GI", "IM", "JE"],
        },
    ),
    (
        "HK2",
        RegionInfo {
            currency_code: "HKD",
            description: "Hong Kong",
            countries: &["HK"],
        },
    ),
    (
        "HU",
        RegionInfo {
            currency_code: "HUF",
            description: "Hungary",
            countries: &["HU"],
        },
    ),
    (
        "ID2",
        RegionInfo {
            currency_code: "IDR",
            description: "Indonesia",
            countries: &["ID"],
        },
    ),
    (
        "IL",
        RegionInfo {
            currency_code: "ILS",
            description: "Israel",
            countries: &["IL"],
        },
    ),
    (
        "IN2",
        RegionInfo {
            currency_code: "INR",
            description: "India",
            countries: &["IN"],
        },
    ),
    (
        "JP",
        RegionInfo {
            currency_code: "JPY",
            description: "Japan",
            countries: &["JP"],
        },
    ),
    (
        "KR2",
        RegionInfo {
            currency_code: "KRW",
            description: "South Korea",
            countries: &["KR"],
        },
    ),
    (
        "KZ",
        RegionInfo {
            currency_code: "KZT",
            description: "Kazakhstan",
            countries: &["KZ"],
        },
    ),
    (
        "LATAM",
        RegionInfo {
            currency_code: "USD",
            description: "Latin America/Caribbean",
            countries: &[
                "TT", "BB", "PR", "JM", "FK", "HN", "PY", "DM", "DO", "BM", "HT", "BO", "BS", "SH",
                "BZ", "GD", "EC", "SR", "KN", "SV", "MS", "AG", "AI", "GT", "VC", "AN", "TC", "VE",
                "PA", "GY", "CU", "AW", "LC", "NI",
            ],
        },
    ),
    (
        "MIDEAST",
        RegionInfo {
            currency_code: "USD",
            description: "Bahrain/Kuwait",
            countries: &["BH", "KW"],
        },
    ),
    (
        "MX2",
        RegionInfo {
            currency_code: "MXN",
            description: "Mexico",
            countries: &["MX"],
        },
    ),
    (
        "MY2",
        RegionInfo {
            currency_code: "MYR",
            description: "Malaysia",
            countries: &["MY"],
        },
    ),
    (
        "NG",
        RegionInfo {
            currency_code: "USD",
            description: "Nigeria",
            countries: &["NG"],
        },
    ),
    (
        "NO",
        RegionInfo {
            currency_code: "NOK",
            description: "Norway",
            countries: &["NO"],
        },
    ),
    (
        "NZ",
        RegionInfo {
            currency_code: "NZD",
            description: "New Zealand",
            countries: &["NZ"],
        },
    ),
    (
        "PE2",
        RegionInfo {
            currency_code: "PEN",
            description: "Peru",
            countries: &["PE"],
        },
    ),
    (
        "PH2",
        RegionInfo {
            currency_code: "PHP",
            description: "Philippines",
            countries: &["PH"],
        },
    ),
    (
        "PL",
        RegionInfo {
            currency_code: "PLN",
            description: "Poland",
            countries: &["PL"],
        },
    ),
    (
        "QA",
        RegionInfo {
            currency_code: "QAR",
            description: "Qatar",
            countries: &["QA"],
        },
    ),
    (
        "RO",
        RegionInfo {
            currency_code: "RON",
            description: "Romania",
            countries: &["RO"],
        },
    ),
    (
        "ROW",
        RegionInfo {
            currency_code: "USD",
            description: "Rest of World",
            countries: &[
                "RS", "BL", "BQ", "BV", "SJ", "UM", "MF", "YT", "GF", "MQ", "KP", "SX", "IO", "GP",
                "GS", "KY", "AQ", "VG", "AS", "TF", "VI", "CW", "NC", "PF", "AX", "PM",
            ],
        },
    ),
    (
        "RU",
        RegionInfo {
            currency_code: "RUB",
            description: "Russia",
            countries: &["RU", "BY"],
        },
    ),
    (
        "SA",
        RegionInfo {
            currency_code: "SAR",
            description: "Saudi Arabia",
            countries: &["SA"],
        },
    ),
    (
        "SE",
        RegionInfo {
            currency_code: "SEK",
            description: "Sweden",
            countries: &["SE"],
        },
    ),
    (
        "SEA",
        RegionInfo {
            currency_code: "USD",
            description: "Southeast Asia",
            countries: &["MM", "MO", "NP", "BD", "BT", "LA", "TL", "BN", "KH"],
        },
    ),
    (
        "SG2",
        RegionInfo {
            currency_code: "SGD",
            description: "Singapore",
            countries: &["SG"],
        },
    ),
    (
        "TH2",
        RegionInfo {
            currency_code: "THB",
            description: "Thailand",
            countries: &["TH"],
        },
    ),
    (
        "TR",
        RegionInfo {
            currency_code: "TRY",
            description: "Turkey",
            countries: &["TR"],
        },
    ),
    (
        "TW2",
        RegionInfo {
            currency_code: "TWD",
            description: "Taiwan",
            countries: &["TW"],
        },
    ),
    (
        "UA",
        RegionInfo {
            currency_code: "UAH",
            description: "Ukraine",
            countries: &["UA"],
        },
    ),
    (
        "US",
        RegionInfo {
            currency_code: "USD",
            description: "United States",
            countries: &["US"],
        },
    ),
    (
        "UY2",
        RegionInfo {
            currency_code: "UYU",
            description: "Uruguay",
            countries: &["UY"],
        },
    ),
    (
        "VN2",
        RegionInfo {
            currency_code: "VND",
            description: "Vietnam",
            countries: &["VN"],
        },
    ),
    (
        "ZA2",
        RegionInfo {
            currency_code: "ZAR",
            description: "South Africa",
            countries: &["ZA"],
        },
    ),
];

/// Age rating systems mapped to their applicable country codes.
pub const AGE_RATINGS_COUNTRIES: &[(&str, &[&str])] = &[
    ("ESRB", &["US", "CA", "MX"]),
    (
        "PEGI",
        &[
            "AD", "AL", "AT", "BE", "BG", "CY", "CZ", "DK", "EE", "ES", "FI", "FR", "GB", "GR",
            "HU", "IE", "IS", "IT", "LT", "LU", "LV", "MT", "NL", "NO", "PL", "PT", "RO", "SE",
            "SI", "SK", "CH", "IL",
        ],
    ),
    ("USK", &["DE"]),
    ("CERO", &["JP"]),
    ("ACB", &["AU"]),
    ("ClassInd", &["BR"]),
    ("GRAC", &["KR"]),
    ("RTC", &["MX"]),
    ("NMC", &["AE"]),
    ("FVLB", &["NZ"]),
    ("MDA", &["SG"]),
    ("FPB", &["ZA"]),
    ("Gmedia", &["SA"]),
    ("GCAM", &["SA"]),
    ("DGSC", &["TW"]),
    ("CSRR", &["TW"]),
];

/// Look up an Epic pricing region by its region code (e.g. `"EURO"`, `"US"`).
pub fn get_region(region: &str) -> Option<&'static RegionInfo> {
    REGIONS
        .iter()
        .find(|(key, _)| *key == region)
        .map(|(_, info)| info)
}

/// Resolve an Epic country code (e.g. `"US"`, `"FR"`, `"AR"`) to the pricing region key,
/// falling back to `fallback` (typically `"US"`) for missing or unknown input.
pub fn country_to_region<'a>(country: Option<&str>, fallback: &'a str) -> &'a str {
    let Some(code) = country.filter(|value| !value.is_empty()) else {
        return fallback;
    };

    REGIONS
        .iter()
        .find(|(_, info)| info.countries.contains(&code))
        .map(|(key, _)| *key)
        .unwrap_or(fallback)
}

/// Look up the country codes associated with an age rating system (e.g. `"ESRB"`, `"PEGI"`).
pub fn age_ratings_countries(system: &str) -> Option<&'static [&'static str]> {
    AGE_RATINGS_COUNTRIES
        .iter()
        .find(|(key, _)| *key == system)
        .map(|(_, countries)| *countries)
}

/// Return the primary age rating system for a country code, falling back to `"Generic"`.
pub fn primary_age_rating_system(country: &str) -> &'static str {
    AGE_RATINGS_COUNTRIES
        .iter()
        .find(|(_, countries)| countries.contains(&country))
        .map_or("Generic", |(system, _)| *system)
}

/// Resolve the preferred age rating system and value for `country` using `lookup`.
///
/// Countries with multiple mapped rating systems try them in preference order
/// (e.g. `Gmedia` then `GCAM` for `"SA"`, `DGSC` then `CSRR` for `"TW"`).
/// Countries with no mapped regional system check `"Generic"`.
pub fn select_age_rating<T, F>(country: &str, mut lookup: F) -> Option<(&'static str, T)>
where
    F: FnMut(&str) -> Option<T>,
{
    let mut matched_region = false;
    for &(system, countries) in AGE_RATINGS_COUNTRIES {
        if countries.contains(&country) {
            matched_region = true;
            if let Some(value) = lookup(system) {
                return Some((system, value));
            }
        }
    }
    if !matched_region {
        return lookup("Generic").map(|value| ("Generic", value));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{HashMap, HashSet};

    #[test]
    fn countries_and_regions_have_expected_cardinality() {
        assert_eq!(COUNTRIES.len(), 251);
        assert_eq!(REGIONS.len(), 54);
        assert_eq!(AGE_RATINGS_COUNTRIES.len(), 16);

        let all_countries: HashSet<&str> = COUNTRIES.iter().copied().collect();
        assert_eq!(all_countries.len(), 251);

        let region_countries: HashSet<&str> = REGIONS
            .iter()
            .flat_map(|(_, info)| info.countries.iter().copied())
            .collect();
        assert_eq!(region_countries, all_countries);
    }

    #[test]
    fn country_to_region_maps_known_countries() {
        assert_eq!(country_to_region(Some("US"), "US"), "US");
        assert_eq!(country_to_region(Some("FR"), "US"), "EURO");
        assert_eq!(country_to_region(Some("DE"), "US"), "EURO");
        assert_eq!(country_to_region(Some("ES"), "US"), "EURO");
        assert_eq!(country_to_region(Some("IT"), "US"), "EURO");
        assert_eq!(country_to_region(Some("AR"), "US"), "AR");
        assert_eq!(country_to_region(Some("AE"), "US"), "AE");
        assert_eq!(country_to_region(Some("EG"), "US"), "EG");
        assert_eq!(country_to_region(Some("NG"), "US"), "NG");
        assert_eq!(country_to_region(Some("KE"), "US"), "AFRICA");
        assert_eq!(country_to_region(Some("PK"), "US"), "EAST");
        assert_eq!(country_to_region(Some("BR"), "US"), "BR2");
    }

    #[test]
    fn country_to_region_uses_fallback_for_missing_or_unknown() {
        assert_eq!(country_to_region(Some("ZZ"), "US"), "US");
        assert_eq!(country_to_region(Some("XX"), "US"), "US");
        assert_eq!(country_to_region(None, "US"), "US");
        assert_eq!(country_to_region(Some(""), "US"), "US");
        assert_eq!(country_to_region(Some("ZZ"), "EURO"), "EURO");
        assert_eq!(country_to_region(None, "EURO"), "EURO");
    }

    #[test]
    fn get_region_and_age_ratings_lookup() {
        let euro = get_region("EURO").expect("EURO exists");
        assert_eq!(euro.currency_code, "EUR");
        assert_eq!(euro.description, "Europe");
        assert!(euro.countries.contains(&"ES"));

        let eg = get_region("EG").expect("EG exists");
        assert_eq!(eg.currency_code, "USD");
        assert_eq!(eg.description, "Egypt");
        assert_eq!(eg.countries, &["EG"]);

        let ng = get_region("NG").expect("NG exists");
        assert_eq!(ng.currency_code, "USD");
        assert_eq!(ng.description, "Nigeria");
        assert_eq!(ng.countries, &["NG"]);

        assert!(get_region("UNKNOWN").is_none());

        assert_eq!(age_ratings_countries("ESRB"), Some(&["US", "CA", "MX"][..]));
        assert_eq!(age_ratings_countries("USK"), Some(&["DE"][..]));
        assert_eq!(age_ratings_countries("Gmedia"), Some(&["SA"][..]));
        assert_eq!(age_ratings_countries("GCAM"), Some(&["SA"][..]));
        assert_eq!(age_ratings_countries("DGSC"), Some(&["TW"][..]));
        assert_eq!(age_ratings_countries("CSRR"), Some(&["TW"][..]));
        assert!(age_ratings_countries("UNKNOWN").is_none());

        assert_eq!(primary_age_rating_system("SA"), "Gmedia");
        assert_eq!(primary_age_rating_system("TW"), "DGSC");
        assert_eq!(primary_age_rating_system("AR"), "Generic");
    }

    #[test]
    fn select_age_rating_prefers_iarc_v10_with_legacy_fallback() {
        let both_sa = HashMap::from([("Gmedia", "12"), ("GCAM", "16"), ("Generic", "12+")]);
        assert_eq!(
            select_age_rating("SA", |k| both_sa.get(k).copied()),
            Some(("Gmedia", "12"))
        );

        let legacy_sa = HashMap::from([("GCAM", "16"), ("Generic", "12+")]);
        assert_eq!(
            select_age_rating("SA", |k| legacy_sa.get(k).copied()),
            Some(("GCAM", "16"))
        );

        let generic_only = HashMap::from([("Generic", "12+")]);
        assert_eq!(
            select_age_rating("SA", |k| generic_only.get(k).copied()),
            None
        );
        assert_eq!(
            select_age_rating("TW", |k| generic_only.get(k).copied()),
            None
        );
        assert_eq!(
            select_age_rating("AR", |k| generic_only.get(k).copied()),
            Some(("Generic", "12+"))
        );

        let both_tw = HashMap::from([("DGSC", "15+"), ("CSRR", "PG15")]);
        assert_eq!(
            select_age_rating("TW", |k| both_tw.get(k).copied()),
            Some(("DGSC", "15+"))
        );

        let legacy_tw = HashMap::from([("CSRR", "PG15")]);
        assert_eq!(
            select_age_rating("TW", |k| legacy_tw.get(k).copied()),
            Some(("CSRR", "PG15"))
        );
    }

    #[test]
    fn dynamic_regions_snapshot_validates_normalizes_and_swaps() {
        let mut raw = RegionsSnapshot::from_static().regions().to_vec();
        // Simulate live Epic state: BG retired (0 countries) and moved to EURO, BY moved to CIS.
        for r in &mut raw {
            match r.code.as_str() {
                "BG" => r.countries.clear(),
                "EURO" => r.countries.push("bg".into()),
                "RU" => r.countries.retain(|c| c != "BY"),
                "CIS" => r.countries.push(" by ".into()),
                "AE" => {
                    r.description = "   ".into();
                    r.countries.push("AE".into());
                    r.countries.push("".into());
                }
                _ => {}
            }
        }

        let snap = RegionsSnapshot::from_dynamic(raw.clone()).expect("valid dynamic snapshot");
        assert!(snap.get("BG").is_none());
        assert_eq!(snap.region_for_country("BG"), Some("EURO"));
        assert_eq!(snap.region_for_country("BY"), Some("CIS"));
        assert!(snap.contains_country("BG"));
        assert!(!snap.contains_country("ZZ"));
        assert_eq!(snap.get("AE").expect("AE").description, "AE");
        assert_eq!(snap.get("AE").expect("AE").countries, vec!["AE"]);
        assert_eq!(snap.codes().len(), snap.regions().len());
        assert_eq!(snap.as_map().len(), snap.regions().len());

        // Reject invalid snapshots: duplicate country, duplicate code, empty code, too few, missing required.
        let mut dup_country = raw.clone();
        dup_country.push(DynamicRegion {
            code: "DUP".into(),
            currency_code: "USD".into(),
            description: "Dup".into(),
            countries: vec!["US".into()],
        });
        assert!(RegionsSnapshot::from_dynamic(dup_country).is_none());

        let mut dup_code = raw.clone();
        dup_code.push(DynamicRegion {
            code: "US".into(),
            currency_code: "USD".into(),
            description: "US".into(),
            countries: vec!["ZZ".into()],
        });
        assert!(RegionsSnapshot::from_dynamic(dup_code).is_none());

        assert!(
            RegionsSnapshot::from_dynamic(vec![DynamicRegion {
                code: "".into(),
                currency_code: "USD".into(),
                description: "Bad".into(),
                countries: vec!["US".into()],
            }])
            .is_none()
        );

        assert!(
            RegionsSnapshot::from_dynamic(vec![DynamicRegion {
                code: "US".into(),
                currency_code: "USD".into(),
                description: "US".into(),
                countries: vec!["US".into()],
            }])
            .is_none()
        );

        let no_euro: Vec<DynamicRegion> =
            raw.iter().filter(|r| r.code != "EURO").cloned().collect();
        assert!(RegionsSnapshot::from_dynamic(no_euro).is_none());

        // Active helper functions work on static fallback and reject invalid replacement.
        assert!(!replace_active_regions(vec![]));
        assert_eq!(active_country_to_region(Some("US"), "US"), "US");
        assert_eq!(active_country_to_region(None, "EURO"), "EURO");
        assert_eq!(active_region_for_country("DE").as_deref(), Some("EURO"));
        assert_eq!(active_region_by_country("DE").expect("EURO").code, "EURO");
        assert_eq!(active_region("US").expect("US").currency_code, "USD");
        assert_eq!(active_region_currency("EURO"), "EUR");
        assert_eq!(active_region_currency("UNKNOWN"), "USD");

        // Replace with static-compatible copy and reset cleanly (safe for parallel tests).
        let static_copy = RegionsSnapshot::from_static().regions().to_vec();
        assert!(replace_active_regions(static_copy));
        reset_active_regions();
        assert_eq!(active_regions().regions().len(), REGIONS.len());
    }
}

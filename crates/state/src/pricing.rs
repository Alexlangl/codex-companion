use codex_companion_core::{
    atomic_write_private_file, CompanionError, ModelPriceSettings, PricingSettings,
    PricingSettingsSnapshot, Result, TokenCostBreakdown,
};
use rust_decimal::Decimal;
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::str::FromStr;

pub const PRICING_AS_OF: &str = "2026-12-11";

pub fn read_pricing_settings(data_dir: &Path) -> Result<PricingSettingsSnapshot> {
    let path = data_dir.join("model-pricing.json");
    let mut overrides = PricingSettings::default();
    if path.exists() {
        let text = fs::read_to_string(&path).map_err(|source| CompanionError::io(&path, source))?;
        let raw: PricingOverride =
            serde_json::from_str(&text).map_err(|source| CompanionError::json(&path, source))?;
        overrides.models = raw
            .models
            .into_iter()
            .map(|model| ModelPriceSettings {
                model: model.model,
                cache_write_input_per_million: model
                    .cache_write_input_per_million
                    .as_ref()
                    .unwrap_or(&model.input_per_million)
                    .to_string(),
                input_per_million: model.input_per_million.to_string(),
                cached_input_per_million: model.cached_input_per_million.to_string(),
                output_per_million: model.output_per_million.to_string(),
                aliases: model.aliases,
            })
            .collect();
        overrides.provider_multipliers = raw
            .provider_multipliers
            .into_iter()
            .map(|(key, value)| (key, value.to_string()))
            .collect();
    }
    let builtin_models = PricingCatalog::builtin()
        .models
        .into_values()
        .map(|price| ModelPriceSettings {
            model: price.model,
            input_per_million: price.input_per_million.to_string(),
            cached_input_per_million: price.cached_input_per_million.to_string(),
            cache_write_input_per_million: price.cache_write_input_per_million.to_string(),
            output_per_million: price.output_per_million.to_string(),
            aliases: Vec::new(),
        })
        .collect();
    Ok(PricingSettingsSnapshot {
        builtin_models,
        overrides,
        pricing_as_of: PRICING_AS_OF.into(),
    })
}

pub fn save_pricing_settings(
    data_dir: &Path,
    settings: PricingSettings,
) -> Result<PricingSettingsSnapshot> {
    let path = data_dir.join("model-pricing.json");
    let mut names = BTreeSet::new();
    for model in &settings.models {
        for name in std::iter::once(&model.model).chain(model.aliases.iter()) {
            let key = normalize_model_key(name);
            if key.is_empty() || !names.insert(key) {
                return Err(CompanionError::InvalidConfig(format!(
                    "模型名称或别名为空或重复：{name}"
                )));
            }
        }
    }
    let mut providers = BTreeSet::new();
    for key in settings.provider_multipliers.keys() {
        if key.trim().is_empty() || !providers.insert(key.trim().to_ascii_lowercase()) {
            return Err(CompanionError::InvalidConfig(
                "账号倍率的账号为空或重复".into(),
            ));
        }
    }
    let bytes = serde_json::to_vec_pretty(&settings)
        .map_err(|source| CompanionError::json(&path, source))?;
    let raw =
        serde_json::from_slice(&bytes).map_err(|source| CompanionError::json(&path, source))?;
    // Validate the entire catalog before replacing the previous file.
    PricingCatalog::builtin().apply_override(&path, raw)?;
    atomic_write_private_file(&path, &bytes)?;
    read_pricing_settings(data_dir)
}
const TOKENS_PER_MILLION: u64 = 1_000_000;

#[derive(Debug, Clone)]
pub struct ModelPricing {
    pub model: String,
    input_per_million: Decimal,
    cached_input_per_million: Decimal,
    cache_write_input_per_million: Decimal,
    output_per_million: Decimal,
    long_context_pricing: bool,
}

#[derive(Debug, Clone, Default)]
pub struct CostBreakdown {
    pub fresh_input_usd: Decimal,
    pub cached_input_usd: Decimal,
    pub cache_write_input_usd: Decimal,
    pub output_usd: Decimal,
}

impl CostBreakdown {
    pub fn total_usd(&self) -> Decimal {
        self.fresh_input_usd + self.cached_input_usd + self.cache_write_input_usd + self.output_usd
    }

    pub fn add_assign(&mut self, other: &Self) {
        self.fresh_input_usd += other.fresh_input_usd;
        self.cached_input_usd += other.cached_input_usd;
        self.cache_write_input_usd += other.cache_write_input_usd;
        self.output_usd += other.output_usd;
    }

    pub fn to_api(&self) -> TokenCostBreakdown {
        TokenCostBreakdown {
            fresh_input_usd: format_usd(self.fresh_input_usd),
            cached_input_usd: format_usd(self.cached_input_usd),
            cache_write_input_usd: format_usd(self.cache_write_input_usd),
            output_usd: format_usd(self.output_usd),
            total_usd: format_usd(self.total_usd()),
        }
    }
}

#[derive(Debug, Clone)]
pub struct PricingCatalog {
    models: BTreeMap<String, ModelPricing>,
    provider_multipliers: BTreeMap<String, Decimal>,
    pub override_path: Option<PathBuf>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct PricingOverride {
    #[serde(default)]
    models: Vec<ModelPricingOverride>,
    #[serde(default)]
    provider_multipliers: BTreeMap<String, PricingDecimal>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum PricingDecimal {
    String(String),
    Number(serde_json::Number),
}

impl std::fmt::Display for PricingDecimal {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::String(value) => value.fmt(formatter),
            Self::Number(value) => value.fmt(formatter),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ModelPricingOverride {
    model: String,
    input_per_million: PricingDecimal,
    cached_input_per_million: PricingDecimal,
    #[serde(default)]
    cache_write_input_per_million: Option<PricingDecimal>,
    output_per_million: PricingDecimal,
    #[serde(default)]
    aliases: Vec<String>,
}

impl PricingCatalog {
    pub fn builtin() -> Self {
        let mut catalog = Self {
            models: BTreeMap::new(),
            provider_multipliers: BTreeMap::new(),
            override_path: None,
        };
        for (model, input, cached_input, cache_write_input, output) in [
            ("gpt-6.2-sol", "2.00", "0.10", "2.50", "10.00"),
            ("gpt-6.2-astra", "8.00", "0.40", "10.00", "40.00"),
            ("gpt-6.1-sol", "2.00", "0.10", "2.50", "10.00"),
            ("gpt-6.1-terra", "1.00", "0.05", "1.25", "5.00"),
            ("gpt-6-astra", "10.00", "1.00", "12.50", "50.00"),
            ("gpt-6-sol", "2.00", "0.20", "2.50", "10.00"),
            ("gpt-6-luna", "0.10", "0.01", "0.125", "0.50"),
            ("gpt-5.6-sol", "4.00", "0.40", "5.00", "20.00"),
            ("gpt-5.6", "4.00", "0.40", "5.00", "20.00"),
            ("gpt-5.6-terra", "2.00", "0.20", "2.50", "12.00"),
            ("gpt-5.6-luna", "0.20", "0.02", "0.25", "1.20"),
            ("gpt-5.5", "5.00", "0.50", "5.00", "30.00"),
            ("gpt-5.4", "2.50", "0.25", "2.50", "15.00"),
            ("gpt-5.4-mini", "0.75", "0.075", "0.75", "4.50"),
            ("gpt-5.4-nano", "0.20", "0.02", "0.20", "1.25"),
            ("gpt-5.3-codex", "1.75", "0.175", "1.75", "14.00"),
            ("gpt-5.3-codex-spark", "1.75", "0.175", "1.75", "14.00"),
            ("gpt-5.3-chat-latest", "5.00", "0.50", "5.00", "30.00"),
        ] {
            catalog.insert(
                model,
                decimal(input),
                decimal(cached_input),
                decimal(cache_write_input),
                decimal(output),
                matches!(
                    model,
                    "gpt-6.2-sol"
                        | "gpt-6.2-astra"
                        | "gpt-6.1-sol"
                        | "gpt-6.1-terra"
                        | "gpt-6-astra"
                        | "gpt-6-sol"
                        | "gpt-6-luna"
                ),
                &[],
            );
        }
        catalog
    }

    pub fn load_override(self, path: &Path) -> Result<Self> {
        if !path.exists() {
            return Ok(self);
        }
        let text = fs::read_to_string(path).map_err(|source| CompanionError::io(path, source))?;
        let value = serde_json::from_str::<PricingOverride>(&text)
            .map_err(|source| CompanionError::json(path, source))?;
        self.apply_override(path, value)
    }

    fn apply_override(mut self, path: &Path, value: PricingOverride) -> Result<Self> {
        for model in value.models {
            let input = parse_nonnegative_decimal(
                path,
                &model.model,
                "inputPerMillion",
                &model.input_per_million.to_string(),
            )?;
            let cached_input = parse_nonnegative_decimal(
                path,
                &model.model,
                "cachedInputPerMillion",
                &model.cached_input_per_million.to_string(),
            )?;
            let output = parse_nonnegative_decimal(
                path,
                &model.model,
                "outputPerMillion",
                &model.output_per_million.to_string(),
            )?;
            let cache_write_input = model
                .cache_write_input_per_million
                .as_ref()
                .map(|raw| {
                    parse_nonnegative_decimal(
                        path,
                        &model.model,
                        "cacheWriteInputPerMillion",
                        &raw.to_string(),
                    )
                })
                .transpose()?
                .unwrap_or(input);
            self.insert(
                &model.model,
                input,
                cached_input,
                cache_write_input,
                output,
                false,
                &model.aliases,
            );
        }
        for (provider_id, raw_multiplier) in value.provider_multipliers {
            let raw_multiplier = raw_multiplier.to_string();
            let multiplier = parse_decimal(raw_multiplier.trim()).map_err(|source| {
                CompanionError::InvalidConfig(format!(
                    "invalid pricing multiplier for provider {provider_id} in {}: {source}",
                    path.display()
                ))
            })?;
            if multiplier <= Decimal::ZERO {
                return Err(CompanionError::InvalidConfig(format!(
                    "pricing multiplier for provider {provider_id} in {} must be greater than zero",
                    path.display()
                )));
            }
            self.provider_multipliers
                .insert(provider_id.trim().to_ascii_lowercase(), multiplier);
        }
        self.override_path = Some(path.to_path_buf());
        Ok(self)
    }

    pub fn find(&self, raw_model: &str) -> Option<&ModelPricing> {
        model_pricing_candidates(raw_model)
            .into_iter()
            .find_map(|candidate| self.models.get(&candidate))
    }

    /// Group only recognized effort variants with an exact, equally priced base.
    pub fn statistics_model_key(&self, raw_model: &str) -> String {
        let normalized = normalize_model_key(raw_model);
        let levels = [
            "none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra",
        ];
        let base = normalized
            .rsplit_once('@')
            .and_then(|(base, suffix)| {
                levels
                    .contains(&suffix.strip_prefix("effort-").unwrap_or(suffix))
                    .then_some(base)
            })
            .or_else(|| {
                levels
                    .iter()
                    .find_map(|level| normalized.strip_suffix(&format!("-{level}")))
            });
        let Some(base) = base else {
            return raw_model.to_string();
        };
        let Some(base_price) = self.models.get(base) else {
            return raw_model.to_string();
        };
        let Some(variant_price) = self.find(raw_model) else {
            return raw_model.to_string();
        };
        if base_price.input_per_million == variant_price.input_per_million
            && base_price.cached_input_per_million == variant_price.cached_input_per_million
            && base_price.cache_write_input_per_million
                == variant_price.cache_write_input_per_million
            && base_price.output_per_million == variant_price.output_per_million
            && base_price.long_context_pricing == variant_price.long_context_pricing
        {
            base.to_string()
        } else {
            raw_model.to_string()
        }
    }

    #[cfg(test)]
    pub fn estimate(
        &self,
        raw_model: &str,
        provider_id: Option<&str>,
        fresh_input_tokens: u64,
        cached_input_tokens: u64,
        cache_write_input_tokens: u64,
        output_tokens: u64,
    ) -> Option<(&ModelPricing, CostBreakdown)> {
        self.estimate_with_multiplier(
            raw_model,
            provider_id,
            fresh_input_tokens,
            cached_input_tokens,
            cache_write_input_tokens,
            output_tokens,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn estimate_with_multiplier(
        &self,
        raw_model: &str,
        provider_id: Option<&str>,
        fresh_input_tokens: u64,
        cached_input_tokens: u64,
        cache_write_input_tokens: u64,
        output_tokens: u64,
        frozen_multiplier: Option<&str>,
    ) -> Option<(&ModelPricing, CostBreakdown)> {
        let pricing = self.find(raw_model)?;
        let current_multiplier = provider_id
            .map(str::trim)
            .map(str::to_ascii_lowercase)
            .and_then(|provider_id| self.provider_multipliers.get(&provider_id).copied())
            .unwrap_or(Decimal::ONE);
        let multiplier = frozen_multiplier
            .and_then(|value| parse_decimal(value).ok())
            .filter(|value| *value > Decimal::ZERO)
            .unwrap_or(current_multiplier);
        let per_million = Decimal::from(TOKENS_PER_MILLION);
        let mut cost = CostBreakdown {
            fresh_input_usd: Decimal::from(fresh_input_tokens) * pricing.input_per_million
                / per_million
                * multiplier,
            cached_input_usd: Decimal::from(cached_input_tokens) * pricing.cached_input_per_million
                / per_million
                * multiplier,
            cache_write_input_usd: Decimal::from(cache_write_input_tokens)
                * pricing.cache_write_input_per_million
                / per_million
                * multiplier,
            output_usd: Decimal::from(output_tokens) * pricing.output_per_million / per_million
                * multiplier,
        };
        if pricing.long_context_pricing
            && fresh_input_tokens
                .saturating_add(cached_input_tokens)
                .saturating_add(cache_write_input_tokens)
                > 272_000
        {
            cost.fresh_input_usd *= Decimal::from(2);
            cost.cached_input_usd *= Decimal::from(2);
            cost.cache_write_input_usd *= Decimal::from(2);
            cost.output_usd *= Decimal::new(15, 1);
        }
        Some((pricing, cost))
    }

    fn insert(
        &mut self,
        model: &str,
        input: Decimal,
        cached_input: Decimal,
        cache_write_input: Decimal,
        output: Decimal,
        long_context_pricing: bool,
        aliases: &[String],
    ) {
        let canonical = normalize_model_key(model);
        let pricing = ModelPricing {
            model: canonical.clone(),
            input_per_million: input,
            cached_input_per_million: cached_input,
            cache_write_input_per_million: cache_write_input,
            output_per_million: output,
            long_context_pricing,
        };
        self.models.insert(canonical, pricing.clone());
        for alias in aliases {
            self.models
                .insert(normalize_model_key(alias), pricing.clone());
        }
    }
}

pub fn default_pricing_override_path(cache_dir: &Path) -> PathBuf {
    cache_dir
        .parent()
        .unwrap_or(cache_dir)
        .join("model-pricing.json")
}

pub fn model_pricing_candidates(raw: &str) -> Vec<String> {
    let normalized = normalize_model_key(raw);
    let mut candidates = Vec::new();
    let mut seen = BTreeSet::new();
    let mut variants = vec![normalized.clone()];
    if let Some((head, _)) = normalized.rsplit_once('@') {
        variants.push(head.to_string());
    }

    for value in variants {
        push_candidate(&mut candidates, &mut seen, value.clone());
        push_candidate(&mut candidates, &mut seen, strip_model_date_suffix(&value));
        for suffix in ["-xhigh", "-high", "-medium", "-low", "-minimal"] {
            if let Some(head) = value.strip_suffix(suffix) {
                push_candidate(&mut candidates, &mut seen, head.to_string());
                push_candidate(&mut candidates, &mut seen, strip_model_date_suffix(head));
            }
        }
    }

    candidates
}

fn push_candidate(candidates: &mut Vec<String>, seen: &mut BTreeSet<String>, candidate: String) {
    if seen.insert(candidate.clone()) {
        candidates.push(candidate);
    }
}

fn normalize_model_key(raw: &str) -> String {
    let mut model = raw.trim().to_ascii_lowercase();
    if let Some((_, suffix)) = model.rsplit_once('/') {
        model = suffix.to_string();
    }
    match model.as_str() {
        "gpt-5.3-codexspark" | "gpt-5.3codexspark" => "gpt-5.3-codex-spark".to_string(),
        _ => model,
    }
}

fn strip_model_date_suffix(model: &str) -> String {
    if model.len() > 11 && model.is_char_boundary(model.len() - 11) {
        let suffix = &model[model.len() - 11..];
        if suffix.as_bytes().first() == Some(&b'-')
            && suffix[1..5].chars().all(|value| value.is_ascii_digit())
            && suffix.as_bytes().get(5) == Some(&b'-')
            && suffix[6..8].chars().all(|value| value.is_ascii_digit())
            && suffix.as_bytes().get(8) == Some(&b'-')
            && suffix[9..11].chars().all(|value| value.is_ascii_digit())
        {
            return model[..model.len() - 11].to_string();
        }
    }
    if let Some((head, suffix)) = model.rsplit_once('-') {
        if suffix.len() == 8 && suffix.chars().all(|value| value.is_ascii_digit()) {
            return head.to_string();
        }
    }
    model.to_string()
}

fn parse_nonnegative_decimal(path: &Path, model: &str, field: &str, raw: &str) -> Result<Decimal> {
    let value = parse_decimal(raw.trim()).map_err(|source| {
        CompanionError::InvalidConfig(format!(
            "invalid {field} for model {model} in {}: {source}",
            path.display()
        ))
    })?;
    if value < Decimal::ZERO {
        return Err(CompanionError::InvalidConfig(format!(
            "{field} for model {model} in {} must not be negative",
            path.display()
        )));
    }
    Ok(value)
}

fn parse_decimal(raw: &str) -> std::result::Result<Decimal, rust_decimal::Error> {
    Decimal::from_str(raw).or_else(|_| Decimal::from_scientific(raw))
}

fn decimal(raw: &str) -> Decimal {
    Decimal::from_str(raw).expect("built-in pricing decimal")
}

fn format_usd(value: Decimal) -> String {
    value.round_dp(8).normalize().to_string()
}

#[cfg(test)]
mod tests {
    #[test]
    fn editable_pricing_preserves_legacy_aliases_precision_and_multiplier() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("model-pricing.json");
        std::fs::write(&path, r#"{"models":[{"model":"test-model","inputPerMillion":"0.1234567890123456789","cachedInputPerMillion":0,"outputPerMillion":2,"aliases":["test-alias"]}],"providerMultipliers":{"account":0.8}}"#).unwrap();
        let snapshot = super::read_pricing_settings(temp.path()).unwrap();
        assert_eq!(
            snapshot.overrides.models[0].input_per_million,
            "0.1234567890123456789"
        );
        assert_eq!(
            snapshot.overrides.models[0].cache_write_input_per_million,
            "0.1234567890123456789"
        );
        super::save_pricing_settings(temp.path(), snapshot.overrides).unwrap();
        let catalog = super::PricingCatalog::builtin()
            .load_override(&path)
            .unwrap();
        let (_, cost) = catalog
            .estimate("test-alias", Some("account"), 0, 0, 0, 1_000_000)
            .unwrap();
        assert_eq!(cost.total_usd(), super::decimal("1.6"));
    }

    #[test]
    fn invalid_edits_leave_previous_pricing_untouched_and_reset_restores_builtin() {
        let temp = tempfile::tempdir().unwrap();
        let mut settings = super::read_pricing_settings(temp.path()).unwrap();
        let mut price = settings.builtin_models.remove(0);
        let name = price.model.clone();
        let builtin_price = price.input_per_million.clone();
        price.input_per_million = "123".into();
        settings.overrides.models.push(price);
        super::save_pricing_settings(temp.path(), settings.overrides.clone()).unwrap();
        let path = temp.path().join("model-pricing.json");
        let previous = std::fs::read(&path).unwrap();
        let mut negative = settings.overrides.clone();
        negative.models[0].output_per_million = "-1".into();
        assert!(super::save_pricing_settings(temp.path(), negative).is_err());
        let mut duplicate = settings.overrides.clone();
        duplicate.models[0].aliases.push(name.to_uppercase());
        assert!(super::save_pricing_settings(temp.path(), duplicate).is_err());
        let mut empty = settings.overrides.clone();
        empty.models[0].model = " ".into();
        assert!(super::save_pricing_settings(temp.path(), empty).is_err());
        settings
            .overrides
            .provider_multipliers
            .insert("account".into(), "0".into());
        assert!(super::save_pricing_settings(temp.path(), settings.overrides).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), previous);
        super::save_pricing_settings(temp.path(), Default::default()).unwrap();
        let catalog = super::PricingCatalog::builtin()
            .load_override(&path)
            .unwrap();
        assert_eq!(
            catalog.find(&name).unwrap().input_per_million,
            super::decimal(&builtin_price)
        );
    }
    use super::*;
    #[test]
    fn reasoning_tiers_group_only_when_every_price_matches_exact_base() {
        let mut catalog = PricingCatalog::builtin();
        let base = catalog.find("gpt-6.1-terra").unwrap().clone();
        assert_eq!(
            catalog.statistics_model_key("gpt-6.1-terra@effort-high"),
            "gpt-6.1-terra"
        );
        for field in 0..4 {
            let mut variant = base.clone();
            match field {
                0 => variant.input_per_million += Decimal::ONE,
                1 => variant.cached_input_per_million += Decimal::ONE,
                2 => variant.cache_write_input_per_million += Decimal::ONE,
                _ => variant.output_per_million += Decimal::ONE,
            };
            catalog.models.insert("gpt-6.1-terra-high".into(), variant);
            assert_eq!(
                catalog.statistics_model_key("gpt-6.1-terra-high"),
                "gpt-6.1-terra-high"
            );
        }
        catalog.models.insert("gpt-6.1-terra-high".into(), base);
        assert_eq!(
            catalog.statistics_model_key("gpt-6.1-terra-high"),
            "gpt-6.1-terra"
        );
        assert_eq!(
            catalog.statistics_model_key("gpt-unknown-high"),
            "gpt-unknown-high"
        );
        assert_eq!(
            catalog.statistics_model_key("gpt-6.1-terra@20261211"),
            "gpt-6.1-terra@20261211"
        );
    }
    #[test]
    fn frozen_request_multiplier_survives_today_price_multiplier_changes() {
        let mut pricing = PricingCatalog::builtin();
        pricing
            .provider_multipliers
            .insert("p".into(), Decimal::from(9));
        let (_, base) = pricing
            .estimate("gpt-6.1-terra", None, 1000, 0, 0, 100)
            .unwrap();
        let (_, frozen) = pricing
            .estimate_with_multiplier("gpt-6.1-terra", Some("p"), 1000, 0, 0, 100, Some("0.25"))
            .unwrap();
        assert_eq!(frozen.output_usd, base.output_usd / Decimal::from(4));
        pricing
            .provider_multipliers
            .insert("p".into(), Decimal::from(15));
        let (_, again) = pricing
            .estimate_with_multiplier("gpt-6.1-terra", Some("p"), 1000, 0, 0, 100, Some("0.25"))
            .unwrap();
        assert_eq!(again.output_usd, frozen.output_usd);
        let (_, legacy) = pricing
            .estimate("gpt-6.1-terra", Some("p"), 1000, 0, 0, 100)
            .unwrap();
        assert_eq!(legacy.output_usd, base.output_usd * Decimal::from(15));
    }

    #[test]
    fn matches_provider_prefix_dates_and_reasoning_suffixes() {
        let catalog = PricingCatalog::builtin();
        assert_eq!(
            catalog
                .find("openai/gpt-5.4")
                .map(|pricing| pricing.model.as_str()),
            Some("gpt-5.4")
        );
        assert_eq!(
            catalog
                .find("GPT-5.4-2026-03-05")
                .map(|pricing| pricing.model.as_str()),
            Some("gpt-5.4")
        );
        assert_eq!(
            catalog
                .find("gpt-5.3-codex@high")
                .map(|pricing| pricing.model.as_str()),
            Some("gpt-5.3-codex")
        );
        assert_eq!(
            catalog
                .find("openai/gpt-5.4-2026-03-05@high")
                .map(|pricing| pricing.model.as_str()),
            Some("gpt-5.4")
        );
        assert!(catalog.find("gpt-5.2-codex@high").is_none());
        assert!(catalog.find("unknown-model").is_none());
    }

    #[test]
    fn splits_fresh_cached_write_and_output_cost() {
        let catalog = PricingCatalog::builtin();
        let (_, cost) = catalog
            .estimate("gpt-5.4", None, 1_000_000, 1_000_000, 1_000_000, 1_000_000)
            .expect("pricing");
        assert_eq!(cost.fresh_input_usd, decimal("2.50"));
        assert_eq!(cost.cached_input_usd, decimal("0.25"));
        assert_eq!(cost.cache_write_input_usd, decimal("2.50"));
        assert_eq!(cost.output_usd, decimal("15.00"));
        assert_eq!(cost.total_usd(), decimal("20.25"));
    }

    #[test]
    fn current_openai_snapshot_prices_new_sol_and_existing_models() {
        let catalog = PricingCatalog::builtin();
        for (model, input, cached_input, cache_write_input, output) in [
            ("gpt-6.2-sol", "2.00", "0.10", "2.50", "10.00"),
            ("gpt-6.2-astra", "8.00", "0.40", "10.00", "40.00"),
            ("gpt-6.1-sol", "2.00", "0.10", "2.50", "10.00"),
            ("gpt-6.1-terra", "1.00", "0.05", "1.25", "5.00"),
            ("gpt-6-astra", "10.00", "1.00", "12.50", "50.00"),
            ("gpt-6-sol", "2.00", "0.20", "2.50", "10.00"),
            ("gpt-6-luna", "0.10", "0.01", "0.125", "0.50"),
            ("gpt-5.6-sol", "4.00", "0.40", "5.00", "20.00"),
            ("gpt-5.6-terra", "2.00", "0.20", "2.50", "12.00"),
            ("gpt-5.6-luna", "0.20", "0.02", "0.25", "1.20"),
        ] {
            let pricing = catalog.find(model).expect("pricing");
            assert_eq!(pricing.input_per_million, decimal(input));
            assert_eq!(pricing.cached_input_per_million, decimal(cached_input));
            assert_eq!(
                pricing.cache_write_input_per_million,
                decimal(cache_write_input)
            );
            assert_eq!(pricing.output_per_million, decimal(output));
        }
    }

    #[test]
    fn gpt_6_2_pricing_includes_cached_tokens_in_long_context_threshold() {
        let catalog = PricingCatalog::builtin();
        for (model, input, output, cached) in [
            ("gpt-6.2-sol", "0.4", "1.5", "0.0344002"),
            ("gpt-6.2-astra", "1.6", "6", "0.1376008"),
        ] {
            let (_, cost) = catalog
                .estimate(model, None, 100_000, 72_001 + 100_000, 0, 100_000)
                .unwrap();
            assert_eq!(cost.fresh_input_usd, decimal(input));
            assert_eq!(cost.output_usd, decimal(output));
            assert_eq!(cost.cached_input_usd, decimal(cached));
        }
    }

    #[test]
    fn gpt_6_long_context_surcharge_applies_to_entire_request() {
        let catalog = PricingCatalog::builtin();
        let (_, cost) = catalog
            .estimate("openai/gpt-6.1-sol@high", None, 272_000, 0, 0, 100_000)
            .expect("pricing");
        assert_eq!(cost.fresh_input_usd, decimal("0.544"));
        assert_eq!(cost.output_usd, decimal("1"));

        let (_, cost) = catalog
            .estimate("gpt-6.1-sol", None, 200_000, 72_001, 1, 100_000)
            .expect("pricing");
        assert_eq!(cost.fresh_input_usd, decimal("0.8"));
        assert_eq!(cost.output_usd, decimal("1.5"));
    }

    #[test]
    fn terra_pricing_handles_cached_input_and_the_long_context_boundary() {
        let catalog = PricingCatalog::builtin();
        let (_, standard) = catalog
            .estimate(
                "openai/gpt-6.1-terra@max",
                None,
                200_000,
                72_000,
                0,
                100_000,
            )
            .expect("terra pricing");
        assert_eq!(standard.fresh_input_usd, decimal("0.2"));
        assert_eq!(standard.cached_input_usd, decimal("0.0036"));
        assert_eq!(standard.output_usd, decimal("0.5"));

        let (_, long) = catalog
            .estimate("gpt-6.1-terra", None, 200_000, 72_000, 1, 100_000)
            .expect("terra long-context pricing");
        assert_eq!(long.fresh_input_usd, decimal("0.4"));
        assert_eq!(long.cached_input_usd, decimal("0.0072"));
        assert_eq!(long.cache_write_input_usd, decimal("0.0000025"));
        assert_eq!(long.output_usd, decimal("0.75"));
    }

    #[test]
    fn override_adds_alias_and_provider_multiplier() {
        let temp = tempfile::tempdir().expect("temp");
        let path = temp.path().join("model-pricing.json");
        fs::write(
            &path,
            r#"{
              "models": [{
                "model": "custom-model",
                "aliases": ["vendor/custom-latest"],
                "inputPerMillion": "1",
                "cachedInputPerMillion": "0.1",
                "outputPerMillion": "2"
              }],
              "providerMultipliers": {
                "paid-relay": "1.5"
              }
            }"#,
        )
        .expect("pricing file");

        let catalog = PricingCatalog::builtin()
            .load_override(&path)
            .expect("override");
        let (pricing, cost) = catalog
            .estimate(
                "vendor/custom-latest",
                Some("paid-relay"),
                1_000_000,
                0,
                0,
                1_000_000,
            )
            .expect("custom pricing");
        assert_eq!(pricing.model, "custom-model");
        assert_eq!(cost.total_usd(), decimal("4.5"));
        assert_eq!(catalog.override_path.as_deref(), Some(path.as_path()));
    }

    #[test]
    fn override_accepts_json_numeric_prices_and_multipliers() {
        let temp = tempfile::tempdir().expect("temp");
        let path = temp.path().join("model-pricing.json");
        fs::write(
            &path,
            r#"{
              "models": [{
                "model": "numeric-model",
                "inputPerMillion": 2,
                "cachedInputPerMillion": 0,
                "outputPerMillion": 3
              }],
              "providerMultipliers": {
                "numeric-provider": 1.5
              }
            }"#,
        )
        .expect("pricing file");

        let catalog = PricingCatalog::builtin()
            .load_override(&path)
            .expect("numeric override");
        let (_, cost) = catalog
            .estimate(
                "numeric-model",
                Some("numeric-provider"),
                1_000_000,
                0,
                0,
                1_000_000,
            )
            .expect("numeric pricing");

        assert_eq!(cost.total_usd(), decimal("7.5"));
    }

    #[test]
    fn override_accepts_scientific_json_numbers() {
        let temp = tempfile::tempdir().expect("temp");
        let path = temp.path().join("model-pricing.json");
        fs::write(
            &path,
            r#"{
              "models": [{
                "model": "scientific-model",
                "inputPerMillion": 1e-6,
                "cachedInputPerMillion": 0,
                "outputPerMillion": 2e-6
              }]
            }"#,
        )
        .expect("pricing file");

        let catalog = PricingCatalog::builtin()
            .load_override(&path)
            .expect("scientific override");
        let (_, cost) = catalog
            .estimate("scientific-model", None, 1_000_000, 0, 0, 1_000_000)
            .expect("scientific pricing");

        assert_eq!(cost.total_usd(), decimal("0.000003"));
    }

    #[test]
    fn override_replaces_builtin_model_price() {
        let temp = tempfile::tempdir().expect("temp");
        let path = temp.path().join("model-pricing.json");
        fs::write(
            &path,
            r#"{
              "models": [{
                "model": "gpt-5.6-terra",
                "inputPerMillion": "9",
                "cachedInputPerMillion": "0.9",
                "cacheWriteInputPerMillion": "1.1",
                "outputPerMillion": "18"
              }]
            }"#,
        )
        .expect("pricing file");

        let catalog = PricingCatalog::builtin()
            .load_override(&path)
            .expect("override");
        let (pricing, cost) = catalog
            .estimate(
                "openai/gpt-5.6-terra-2026-08-09@high",
                None,
                1_000_000,
                1_000_000,
                1_000_000,
                1_000_000,
            )
            .expect("overridden pricing");

        assert_eq!(pricing.model, "gpt-5.6-terra");
        assert_eq!(cost.fresh_input_usd, decimal("9"));
        assert_eq!(cost.cached_input_usd, decimal("0.9"));
        assert_eq!(cost.cache_write_input_usd, decimal("1.1"));
        assert_eq!(cost.output_usd, decimal("18"));
    }

    #[test]
    fn exact_snapshot_override_wins_before_base_model_fallback() {
        let temp = tempfile::tempdir().expect("temp");
        let path = temp.path().join("model-pricing.json");
        fs::write(
            &path,
            r#"{
              "models": [{
                "model": "gpt-5.4-2026-03-05",
                "inputPerMillion": "9",
                "cachedInputPerMillion": "0.9",
                "outputPerMillion": "18"
              }]
            }"#,
        )
        .expect("pricing file");

        let catalog = PricingCatalog::builtin()
            .load_override(&path)
            .expect("override");
        let (pricing, cost) = catalog
            .estimate("gpt-5.4-2026-03-05", None, 1_000_000, 0, 0, 0)
            .expect("snapshot pricing");
        assert_eq!(pricing.model, "gpt-5.4-2026-03-05");
        assert_eq!(cost.fresh_input_usd, decimal("9"));
    }
}

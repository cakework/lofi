//! Builds a [`ModelRegistry`] from the parsed [`crate::Config`]: each
//! provider's static `models` list is mapped to [`lofi_types::Model`] entries,
//! and any provider with an enabled `auto_models` block fetches its model list
//! from an OpenAI-style models endpoint at startup, injecting the discovered
//! entries into the provider's `models` map (static wins on id collision) and
//! persisting them to the agent-owned state tree so they survive restarts and
//! cover offline launches.
//! [`lofi_types::Model`] carries a `provider` field, and the provider
//! transports put `model.id` verbatim into the wire `"model"` field. To keep
//! that wire contract intact, **`Model.id` stays the raw provider-local id**
//! (e.g. `gpt-4o`), and the qualified `provider/id` form used for unambiguous
//! resolution and `lofi models` is composed from `Model.provider` +
//! `Model.id` at lookup/display time.
//! A provider's `auto_models` block names a models endpoint plus optional
//! field mappings. Each entry is parsed into a `ModelConfig` whose `api` and
//! endpoint `base_url` are resolved from the provider's `api_type` routing
//! table (so one provider can span several upstream APIs, e.g. an
//! OpenAI-compatible proxy), and whose `thinking_levels` are inherited from
//! the block. Discovered entries are injected into the provider's `models`
//! map so the agent layer resolves them identically to static models. The
//! fetched list is cached under `<state>/discovery.json` with a per-block TTL;
//! a fetch failure falls back to the cached entries.

use std::collections::HashMap;
use std::time::Duration;

use indexmap::IndexMap;
use lofi_types::{Config, Model, ModelConfig, ProviderConfig, ServiceTier, ThinkingLevel};

use lofi_error::Result;

use crate::state;

mod auto;
use auto::{
    exclude_patterns, inject_discovered, read_auto_cache, write_auto_cache, CachedDiscovery,
    DEFAULT_AUTO_TTL_SECS,
};

#[derive(Debug, Default, Clone)]
pub struct ModelRegistry {
    providers: IndexMap<String, ProviderConfig>,
    models: Vec<Model>,
    backends: IndexMap<String, lofi_types::BackendConfig>,
}

impl ModelRegistry {
    /// # Errors
    /// Returns [`Error::Config`] only if a static model references an unknown
    /// provider (impossible in practice since models are nested under their
    /// provider, but the mapping is fallible for symmetry).
    pub fn load(config: &Config) -> Result<Self> {
        let models = static_models(&config.providers);
        Ok(Self {
            providers: config.providers.clone(),
            models,
            backends: config.backends.clone(),
        })
    }

    /// Like [`ModelRegistry::load`], plus every entry of the discovery
    /// cache. Startup uses this so a picker or a subagent override can name a
    /// discovered model before any provider is opened. The cache is read, never
    /// refreshed: a stale entry costs a failed open, not a network delay.
    ///
    /// # Errors
    /// Propagates static model registry errors, and returns [`Error::Config`]
    /// when an enabled `auto_models.exclude` entry is not a valid regular expression.
    pub fn load_with_cache(config: &Config) -> Result<Self> {
        let mut augmented = config.clone();
        if let Ok(cache_path) = state::discovery_cache_path() {
            let cached = read_auto_cache(&cache_path).unwrap_or_default();
            for (name, pcfg) in &mut augmented.providers {
                let Some(am) = pcfg.auto_models.as_ref().filter(|am| am.enabled) else {
                    continue;
                };
                let excluded = exclude_patterns(name, &am.exclude)?;
                let Some(entry) = cached.get(name) else {
                    continue;
                };
                inject_discovered(&mut pcfg.models, &excluded, &entry.entries);
            }
        }
        Self::load(&augmented)
    }

    /// Static models win on `provider/id` collision: a discovered entry that
    /// duplicates a static one only fills fields the static entry left unset.
    /// A successful refresh (even one yielding zero models) replaces that
    /// provider's cached entries, so a model the provider removed is not
    /// resurrected by a later failure. If a fetch fails, the previously cached
    /// discovery for that provider is reused; with no cache the provider
    /// contributes only its static models.
    /// # Errors
    /// Returns [`Error::ProviderTransport`] on a transport failure that is
    /// not covered by the cache fallback, [`Error::Io`] / [`Error::State`] on
    /// cache write failure, or [`Error::Config`] when an `auto_models.exclude`
    /// entry is not a valid regular expression.
    pub async fn load_async(config: &Config) -> Result<Self> {
        let mut augmented = config.clone();
        let cache_path = state::discovery_cache_path()?;

        let mut cached: HashMap<String, CachedDiscovery> =
            read_auto_cache(&cache_path).unwrap_or_default();
        let now = auto::now_ms();
        let mut any_refreshed = false;

        for (name, pcfg) in &mut augmented.providers {
            let Some(am) = pcfg.auto_models.as_mut() else {
                continue;
            };
            if !am.enabled {
                continue;
            }
            let am = am.clone();
            let excluded = exclude_patterns(name, &am.exclude)?;
            let ttl = Duration::from_secs(am.ttl_seconds.unwrap_or(DEFAULT_AUTO_TTL_SECS));

            if let Some(cd) = cached.get(name) {
                let age = Duration::from_millis(now.saturating_sub(cd.fetched_at));
                if age < ttl {
                    inject_discovered(&mut pcfg.models, &excluded, &cd.entries);
                    continue;
                }
            }

            match auto::fetch_auto_models(pcfg, &am).await {
                Ok(entries) => {
                    any_refreshed = true;
                    cached.insert(
                        name.clone(),
                        CachedDiscovery {
                            fetched_at: now,
                            entries: entries.clone(),
                        },
                    );
                    inject_discovered(&mut pcfg.models, &excluded, &entries);
                }
                Err(remote_err) => {
                    if let Some(cd) = cached.get(name) {
                        inject_discovered(&mut pcfg.models, &excluded, &cd.entries);
                    } else {
                        tracing::debug!(
                            provider = %name,
                            error = %remote_err,
                            "auto-models fetch failed and cache is empty; using static models only"
                        );
                    }
                }
            }
        }

        if any_refreshed {
            write_auto_cache(&cache_path, &cached)?;
        }

        let models = static_models(&augmented.providers);
        Ok(Self {
            providers: augmented.providers,
            models,
            backends: augmented.backends,
        })
    }

    #[must_use]
    pub(crate) fn providers(&self) -> &IndexMap<String, ProviderConfig> {
        &self.providers
    }

    /// Merge refreshed provider configurations and models from another registry
    /// without disturbing other providers or CLI backends.
    pub(crate) fn merge_from(&mut self, other: &Self) {
        for (name, pcfg) in &other.providers {
            self.providers.insert(name.clone(), pcfg.clone());
        }
        self.models = static_models(&self.providers);
    }

    #[must_use]
    pub fn auto_continue_policy(
        &self,
        agent: &lofi_types::AgentConfig,
        model: &Model,
    ) -> lofi_types::AutoContinuePolicy {
        let provider = self.providers.get(&model.provider);
        let model_config = provider.and_then(|config| config.models.get(&model.id));
        let mut configs = vec![agent.auto_continue];
        if let Some(provider) = provider {
            configs.push(provider.auto_continue);
        }
        if let Some(model) = model_config {
            configs.push(model.auto_continue);
        }
        lofi_types::AutoContinuePolicy::resolve(&configs)
    }

    #[must_use]
    pub fn available(&self) -> Vec<Model> {
        self.models
            .iter()
            .filter(|m| {
                // A decision API answers typed questions, not chat, so it
                // cannot serve a turn. Naming it as a chat model fails in
                // the provider open with that reason.
                !m.api.is_decision()
            })
            .filter(|m| match self.providers.get(&m.provider) {
                Some(p) => {
                    p.no_auth
                        || p.api_key.as_deref().is_some_and(|k| !k.is_empty())
                        || p.headers
                            .as_ref()
                            .is_some_and(|h| h.values().any(|v| !v.is_empty()))
                }
                None => false,
            })
            .cloned()
            .collect()
    }

    #[must_use]
    pub fn choices(&self) -> Vec<lofi_types::ModelChoice> {
        let mut out: Vec<lofi_types::ModelChoice> = self
            .available()
            .into_iter()
            .map(|m| {
                let p = self.providers.get(&m.provider);
                let mc = p.and_then(|p| p.models.get(&m.id));
                // A model without its own list inherits the provider-level
                // list; a model-level list overrides the provider's.
                let service_tiers = mc
                    .map(|mc| mc.service_tiers.clone())
                    .filter(|tiers| !tiers.is_empty())
                    .or_else(|| p.map(|p| p.service_tiers.clone()))
                    .unwrap_or_default();
                lofi_types::ModelChoice {
                    thinking_levels: mc.map_or_default(|mc| mc.thinking_levels.clone()),
                    service_tiers,
                    supports_image: m.supports_image,
                    provider: m.provider,
                    id: m.id,
                    name: m.name,
                    context_window: m.context_window,
                }
            })
            .collect();
        out.sort_by(|a, b| a.provider.cmp(&b.provider).then(a.id.cmp(&b.id)));
        for (name, backend) in &self.backends {
            out.extend(crate::backend::configured_models(
                name,
                backend,
                backend.model(),
            ));
        }
        out
    }

    #[must_use]
    pub fn resolve(&self, qualified: &str) -> Option<&Model> {
        let (provider, id) = split_qualified(qualified)?;
        self.models
            .iter()
            .find(|m| m.provider == provider && m.id == id)
    }

    #[must_use]
    pub fn resolve_by_pattern(&self, query: &str) -> Option<&Model> {
        self.resolve_by_pattern_in(query, None)
    }

    /// Like [`resolve_by_pattern`](Self::resolve_by_pattern) but restricted to
    /// models of `provider`. A qualified query that resolves to a different
    /// provider yields `None` so the caller can raise a clear cross-wire error
    /// instead of silently running a model against the wrong transport.
    #[must_use]
    pub fn resolve_for_provider(&self, query: &str, provider: &str) -> Option<&Model> {
        self.resolve_by_pattern_in(query, Some(provider))
    }

    fn resolve_by_pattern_in(&self, query: &str, provider: Option<&str>) -> Option<&Model> {
        let in_scope = |m: &Model| provider.is_none_or(|p| m.provider == p);
        if let Some(m) = self.resolve(query) {
            return if in_scope(m) { Some(m) } else { None };
        }
        let lower = query.to_ascii_lowercase();
        self.models
            .iter()
            .filter(|m| in_scope(m))
            .find(|m| m.id == query || m.name == query)
            .or_else(|| {
                self.models.iter().filter(|m| in_scope(m)).find(|m| {
                    qualified(m).to_ascii_lowercase().contains(&lower)
                        || m.id.to_ascii_lowercase().contains(&lower)
                        || m.name.to_ascii_lowercase().contains(&lower)
                })
            })
    }

    #[must_use]
    pub fn list_models_print(&self) -> String {
        let mut lines: Vec<String> = self
            .models
            .iter()
            .map(|m| {
                let mut s = format!("{} — {}", qualified(m), m.name);
                if m.supports_image {
                    s.push_str("  ·img");
                }
                s
            })
            .collect();
        for (name, backend) in &self.backends {
            lines.extend(
                crate::backend::configured_models(name, backend, backend.model())
                    .into_iter()
                    .map(|model| {
                        let mut s = format!("{}/{} — {}", model.provider, model.id, model.name);
                        if model.supports_image {
                            s.push_str("  ·img");
                        }
                        s
                    }),
            );
        }
        lines.sort();
        lines.join("\n")
    }
}

fn qualified(m: &Model) -> String {
    format!("{}/{}", m.provider, m.id)
}

fn split_qualified(s: &str) -> Option<(&str, &str)> {
    let (provider, id) = s.split_once('/')?;
    if provider.is_empty() || id.is_empty() {
        return None;
    }
    Some((provider, id))
}

fn static_models(providers: &IndexMap<String, ProviderConfig>) -> Vec<Model> {
    let mut out = Vec::new();
    for (name, pcfg) in providers {
        for (id, mc) in &pcfg.models {
            out.push(model_from_config(name, id, pcfg, mc));
        }
    }
    out
}

fn model_from_config(name: &str, id: &str, pcfg: &ProviderConfig, mc: &ModelConfig) -> Model {
    let api = pcfg.resolve_api(mc.api_type.as_deref());
    let base_url = mc
        .base_url
        .clone()
        .unwrap_or_else(|| resolve_model_base_url(pcfg, mc.api_type.as_deref()));
    Model {
        id: id.to_string(),
        name: mc.name.clone().unwrap_or_else(|| id.to_string()),
        provider: name.to_string(),
        api,
        reasoning: mc.reasoning.unwrap_or(false),
        thinking: ThinkingLevel::default(),
        service_tier: ServiceTier::default(),
        supports_image: mc.supports_image.unwrap_or(false),
        context_window: mc.context_window,
        max_tokens: pcfg.resolve_max_tokens(mc.api_type.as_deref(), mc.max_tokens),
        base_url: Some(base_url),
        input_price: mc.input_price,
        output_price: mc.output_price,
        cache_read_price: mc.cache_read_price,
        cache_write_price: mc.cache_write_price,
        per_request_price: mc.per_request_price,
    }
}

fn resolve_model_base_url(pcfg: &ProviderConfig, api_type: Option<&str>) -> String {
    let base = pcfg
        .base_url
        .as_deref()
        .unwrap_or_else(|| pcfg.resolve_api(api_type).default_base_url());
    let path = pcfg.resolve_path(api_type);
    join_base_url(Some(base), &path)
}

fn join_base_url(base: Option<&str>, path: &str) -> String {
    let base = base.unwrap_or("").trim_end_matches('/');
    let path = path.trim_start_matches('/');
    format!("{base}/{path}")
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::auto::{
        exclude_patterns, inject_discovered, parse_auto_models, read_auto_cache, write_auto_cache,
    };

    use super::*;
    use lofi_types::{
        Api, ApiTypeMapping, AutoModelsConfig, FieldMappings, PricingConvention,
        PricingFieldMappings,
    };

    fn mapping() -> ApiTypeMapping {
        ApiTypeMapping {
            path: None,
            pricing_field_mappings: None,
            max_tokens: None,
        }
    }

    fn pcfg(api: Api, models: IndexMap<String, ModelConfig>) -> ProviderConfig {
        let mut mappings = IndexMap::new();
        mappings.insert(api.id().to_string(), mapping());
        ProviderConfig {
            api_type: Some(api),
            api_types: mappings,
            base_url: Some("https://api.example.com".to_string()),
            pricing_convention: PricingConvention::PerToken,
            pricing_field_mappings: PricingFieldMappings::default(),
            env_name: None,
            api_key: Some("sk-test".to_string()),
            headers: None,
            models,
            auto_models: None,
            max_tokens: None,
            no_auth: false,
            response_start_timeout_ms: 90_000,
            body_idle_timeout_ms: 300_000,
            thinking_level: None,
            thinking_levels: Vec::new(),
            service_tier: None,
            service_tiers: Vec::new(),
            auto_continue: lofi_types::AutoContinueConfig::default(),
        }
    }

    fn mc(id: &str) -> (String, ModelConfig) {
        (
            id.to_string(),
            ModelConfig {
                name: None,
                api_type: None,
                reasoning: None,
                supports_image: None,
                context_window: None,
                max_tokens: None,
                thinking_levels: Vec::new(),
                thinking_level: None,
                service_tiers: Vec::new(),
                service_tier: None,
                auto_continue: lofi_types::AutoContinueConfig::default(),
                base_url: None,
                input_price: None,
                output_price: None,
                cache_read_price: None,
                cache_write_price: None,
                per_request_price: None,
            },
        )
    }

    fn mc_named(id: &str, name: &str) -> (String, ModelConfig) {
        let (k, mut m) = mc(id);
        m.name = Some(name.to_string());
        (k, m)
    }

    fn models(ids: &[&str]) -> IndexMap<String, ModelConfig> {
        let mut map = IndexMap::new();
        for id in ids {
            let (k, v) = mc(id);
            map.insert(k, v);
        }
        map
    }

    fn config_with(providers: IndexMap<String, ProviderConfig>) -> Config {
        Config {
            providers,
            ..Config::default()
        }
    }

    fn auto_models(exclude: &[&str]) -> AutoModelsConfig {
        AutoModelsConfig {
            enabled: true,
            auth: true,
            models_url: Some("http://127.0.0.1:1/v1/models".to_string()),
            path: "data".to_string(),
            exclude: exclude.iter().map(|p| (*p).to_string()).collect(),
            api_type_field: None,
            api_type_mappings: HashMap::new(),
            field_mappings: FieldMappings::default(),
            thinking_levels: Vec::new(),
            thinking_level: None,
            service_tiers: Vec::new(),
            service_tier: None,
            ttl_seconds: None,
        }
    }

    /// Write `cache` as the discovery file of a fresh state directory, run
    /// `f` against that directory, then restore `LOFI_STATE_HOME`.
    fn with_discovery_cache<T>(
        cache: &HashMap<String, CachedDiscovery>,
        f: impl FnOnce() -> T,
    ) -> T {
        let _env = crate::state::lock_state_env();
        let dir = tempfile::tempdir().unwrap();
        let prev = std::env::var_os("LOFI_STATE_HOME");
        std::env::set_var("LOFI_STATE_HOME", dir.path());
        let cache_path = crate::state::discovery_cache_path().unwrap();
        write_auto_cache(&cache_path, cache).unwrap();
        let out = f();
        match prev {
            Some(v) => std::env::set_var("LOFI_STATE_HOME", v),
            None => std::env::remove_var("LOFI_STATE_HOME"),
        }
        out
    }

    #[test]
    fn static_models_built_from_each_provider() {
        let mut providers = IndexMap::new();
        providers.insert(
            "openai".to_string(),
            pcfg(Api::OpenAiCompletions, models(&["gpt-4o", "gpt-4o-mini"])),
        );
        providers.insert(
            "anthropic".to_string(),
            pcfg(Api::AnthropicMessages, models(&["claude-opus-4"])),
        );
        let reg = ModelRegistry::load(&config_with(providers)).unwrap();
        assert_eq!(reg.models.len(), 3);
        let gpt = reg.resolve("openai/gpt-4o").unwrap();
        assert_eq!(gpt.api, Api::OpenAiCompletions);
        assert_eq!(gpt.name, "gpt-4o");
        reg.resolve("anthropic/claude-opus-4").unwrap();
    }

    #[test]
    fn static_model_resolves_default_base_url() {
        let providers = IndexMap::from([(
            "openai".to_string(),
            pcfg(Api::OpenAiCompletions, models(&["gpt-4o"])),
        )]);
        let reg = ModelRegistry::load(&config_with(providers)).unwrap();
        let m = reg.resolve("openai/gpt-4o").unwrap();
        assert_eq!(
            m.base_url.as_deref(),
            Some("https://api.example.com/v1/chat/completions")
        );
    }

    #[test]
    fn inject_discovered_merges_unset_fields_from_discovered() {
        let mut models = models(&["gpt-4o"]);
        models.get_mut("gpt-4o").unwrap().thinking_levels = vec![ThinkingLevel::Medium];
        let mut discovered = mc_named("gpt-4o", "GPT-4o").1;
        discovered.context_window = Some(128_000);
        discovered.input_price = Some(0.005);
        let entries = vec![("gpt-4o".to_string(), discovered)];
        let excluded = exclude_patterns("openai", &[]).unwrap();
        inject_discovered(&mut models, &excluded, &entries);
        let m = models.get("gpt-4o").unwrap();
        assert_eq!(m.thinking_levels, vec![ThinkingLevel::Medium]);
        assert_eq!(m.name.as_deref(), Some("GPT-4o"));
        assert_eq!(m.context_window, Some(128_000));
        assert_eq!(m.input_price, Some(0.005));
    }

    #[test]
    fn inject_discovered_preserves_explicit_static_values() {
        let mut models = models(&["gpt-4o"]);
        models.get_mut("gpt-4o").unwrap().name = Some("Custom".to_string());
        models.get_mut("gpt-4o").unwrap().context_window = Some(64_000);
        let mut discovered = mc_named("gpt-4o", "GPT-4o").1;
        discovered.context_window = Some(128_000);
        let entries = vec![("gpt-4o".to_string(), discovered)];
        let excluded = exclude_patterns("openai", &[]).unwrap();
        inject_discovered(&mut models, &excluded, &entries);
        let m = models.get("gpt-4o").unwrap();
        assert_eq!(m.name.as_deref(), Some("Custom"));
        assert_eq!(m.context_window, Some(64_000));
    }

    #[test]
    fn inject_discovered_appends_new_ids() {
        let mut models = models(&["gpt-4o"]);
        let entries = vec![("claude".to_string(), mc_named("claude", "Claude").1)];
        let excluded = exclude_patterns("openai", &[]).unwrap();
        inject_discovered(&mut models, &excluded, &entries);
        assert!(models.contains_key("claude"));
        assert_eq!(
            models.get("claude").unwrap().name.as_deref(),
            Some("Claude")
        );
    }

    #[test]
    fn inject_discovered_skips_excluded_ids() {
        let mut map = models(&["chat"]);
        let entries = vec![
            mc_named("chat", "Chat"),
            mc_named("tts-1", "TTS"),
            mc_named("tts-1-hd", "TTS HD"),
            mc_named("text-embedding-3-small", "Embedding"),
            mc_named("whisper-1", "Whisper"),
        ];
        let excluded =
            exclude_patterns("openai", &["^tts-1$".to_string(), "embedding".to_string()]).unwrap();
        inject_discovered(&mut map, &excluded, &entries);
        let ids: Vec<&str> = map.keys().map(String::as_str).collect();
        // `^tts-1$` anchors to the whole id, so `tts-1-hd` stays.
        assert_eq!(ids, ["chat", "tts-1-hd", "whisper-1"]);
        assert_eq!(map["chat"].name.as_deref(), Some("Chat"));
    }

    #[test]
    fn inject_discovered_with_an_unmatched_exclude_pattern_keeps_every_id() {
        let mut map = models(&[]);
        let entries = vec![mc_named("chat", "Chat")];
        let excluded = exclude_patterns("openai", &["^whisper-".to_string()]).unwrap();
        inject_discovered(&mut map, &excluded, &entries);
        assert_eq!(map.len(), 1);
        assert!(map.contains_key("chat"));
    }

    #[test]
    fn exclude_patterns_reject_an_invalid_pattern() {
        let error = exclude_patterns("local", &["foo[".to_string()]).unwrap_err();
        let message = error.to_string();
        assert!(message.contains("local"), "{message}");
        assert!(message.contains("foo["), "{message}");
    }

    #[test]
    fn auto_continue_policy_resolves_global_provider_and_model_fields() {
        let mut provider = pcfg(Api::OpenAiCompletions, models(&["m"]));
        provider.auto_continue.intent = Some(true);
        provider.auto_continue.byte_cap = Some(false);
        provider
            .models
            .get_mut("m")
            .unwrap()
            .auto_continue
            .lost_tool_call = Some(false);
        let config = Config {
            agent: lofi_types::AgentConfig {
                auto_continue: lofi_types::AutoContinueConfig {
                    lost_tool_call: Some(true),
                    intent: Some(false),
                    byte_cap: None,
                },
                ..lofi_types::AgentConfig::default()
            },
            providers: IndexMap::from([("p".to_string(), provider)]),
            ..Config::default()
        };
        let registry = ModelRegistry::load(&config).unwrap();
        let model = registry.resolve("p/m").unwrap();
        assert_eq!(
            registry.auto_continue_policy(&config.agent, model),
            lofi_types::AutoContinuePolicy {
                lost_tool_call: false,
                intent: true,
                byte_cap: false,
            }
        );
    }

    #[test]
    fn resolve_and_split_qualified() {
        let mut providers = IndexMap::new();
        providers.insert(
            "openai".to_string(),
            pcfg(Api::OpenAiCompletions, models(&["gpt-4o"])),
        );
        let reg = ModelRegistry::load(&config_with(providers)).unwrap();
        let m = reg.resolve("openai/gpt-4o").unwrap();
        assert_eq!(m.id, "gpt-4o");
        assert_eq!(m.provider, "openai");
        assert!(reg.resolve("openai/nope").is_none());
    }

    #[test]
    fn resolve_by_pattern_ladder() {
        let mut providers = IndexMap::new();
        let mut m = IndexMap::new();
        m.insert("gpt-4o".to_string(), mc_named("gpt-4o", "GPT 4o").1);
        m.insert("gpt-4o-mini".to_string(), mc("gpt-4o-mini").1);
        providers.insert("openai".to_string(), pcfg(Api::OpenAiCompletions, m));
        let reg = ModelRegistry::load(&config_with(providers)).unwrap();
        assert_eq!(
            reg.resolve_by_pattern("openai/gpt-4o")
                .map(|m| m.id.clone()),
            Some("gpt-4o".to_string())
        );
        assert_eq!(
            reg.resolve_by_pattern("gpt-4o-mini").map(|m| m.id.clone()),
            Some("gpt-4o-mini".to_string())
        );
        assert_eq!(
            reg.resolve_by_pattern("GPT 4o").map(|m| m.id.clone()),
            Some("gpt-4o".to_string())
        );
        assert_eq!(
            reg.resolve_by_pattern("mini").map(|m| m.id.clone()),
            Some("gpt-4o-mini".to_string())
        );
        assert!(reg.resolve_by_pattern("nope").is_none());
    }

    #[test]
    fn available_filters_by_resolved_key() {
        let mut providers = IndexMap::new();
        providers.insert(
            "openai".to_string(),
            pcfg(Api::OpenAiCompletions, models(&["gpt-4o"])),
        );
        let keyed = pcfg(Api::OpenAiCompletions, models(&["m2"]));
        let mut empty = pcfg(Api::OpenAiCompletions, models(&["m3"]));
        empty.api_key = None;
        let mut no_key = pcfg(Api::OpenAiCompletions, models(&["m4"]));
        no_key.api_key = Some(String::new());
        providers.insert("keyed".to_string(), keyed);
        providers.insert("empty".to_string(), empty);
        providers.insert("none".to_string(), no_key);
        let reg = ModelRegistry::load(&config_with(providers)).unwrap();
        let available = reg.available();
        let ids: Vec<&str> = available.iter().map(|m| m.id.as_str()).collect();
        assert!(ids.contains(&"gpt-4o"));
        assert!(ids.contains(&"m2"));
        assert!(!ids.contains(&"m3"));
        assert!(!ids.contains(&"m4"));
    }

    #[test]
    fn available_hides_decision_models() {
        let mut providers = IndexMap::new();
        providers.insert(
            "openai".to_string(),
            pcfg(Api::OpenAiCompletions, models(&["gpt-4o"])),
        );
        providers.insert(
            "typesafe".to_string(),
            pcfg(Api::SystemOne, models(&["jev-latest"])),
        );
        let reg = ModelRegistry::load(&config_with(providers)).unwrap();
        // A decision model has credentials, so it would be listed without
        // the api filter. It cannot serve a chat turn, so it must not
        // appear for selection.
        let available = reg.available();
        let ids: Vec<&str> = available.iter().map(|m| m.id.as_str()).collect();
        assert!(ids.contains(&"gpt-4o"));
        assert!(!ids.contains(&"jev-latest"));
        assert!(!reg.choices().iter().any(|c| c.id == "jev-latest"));
        // Resolution keeps working: the decision gate names its model
        // directly, outside the chat picker.
        assert_eq!(
            reg.resolve("typesafe/jev-latest").map(|m| m.id.clone()),
            Some("jev-latest".to_string())
        );
    }

    #[test]
    fn choices_carry_thinking_levels_and_sort() {
        let mut m = models(&["gpt-4o-mini", "gpt-4o"]);
        let gpt4o = m.get_mut("gpt-4o").unwrap();
        gpt4o.thinking_levels = vec![ThinkingLevel::Medium, ThinkingLevel::High];
        gpt4o.supports_image = Some(true);
        let mut providers = IndexMap::new();
        providers.insert(
            "anthropic".to_string(),
            pcfg(Api::AnthropicMessages, models(&["claude"])),
        );
        providers.insert("openai".to_string(), pcfg(Api::OpenAiCompletions, m));
        let reg = ModelRegistry::load(&config_with(providers)).unwrap();
        let choices = reg.choices();
        let qualified: Vec<String> = choices
            .iter()
            .map(|c| format!("{}/{}", c.provider, c.id))
            .collect();
        assert_eq!(
            qualified,
            vec!["anthropic/claude", "openai/gpt-4o", "openai/gpt-4o-mini"]
        );
        let by_id: std::collections::HashMap<&str, &lofi_types::ModelChoice> =
            choices.iter().map(|c| (c.id.as_str(), c)).collect();
        assert_eq!(
            by_id["gpt-4o"].thinking_levels,
            vec![ThinkingLevel::Medium, ThinkingLevel::High]
        );
        assert_eq!(by_id["gpt-4o-mini"].thinking_levels.len(), 0);
        assert!(by_id["gpt-4o"].supports_image);
        assert!(!by_id["gpt-4o-mini"].supports_image);
        assert_eq!(by_id["gpt-4o"].provider, "openai");
    }

    #[test]
    fn choices_inherit_provider_service_tiers() {
        let mut m = models(&["gpt-4o", "gpt-4o-mini"]);
        m.get_mut("gpt-4o").unwrap().service_tiers = vec![ServiceTier::Flex];
        let mut p = pcfg(Api::OpenAiCompletions, m);
        p.service_tiers = vec![ServiceTier::Flex, ServiceTier::Priority];
        let mut providers = IndexMap::new();
        providers.insert("openai".to_string(), p);
        let reg = ModelRegistry::load(&config_with(providers)).unwrap();
        let choices = reg.choices();
        let by_id: std::collections::HashMap<&str, &lofi_types::ModelChoice> =
            choices.iter().map(|c| (c.id.as_str(), c)).collect();
        // Model without its own list inherits the provider-level list.
        assert_eq!(
            by_id["gpt-4o-mini"].service_tiers,
            vec![ServiceTier::Flex, ServiceTier::Priority]
        );
        // Model-level list overrides the provider-level list.
        assert_eq!(by_id["gpt-4o"].service_tiers, vec![ServiceTier::Flex]);
    }

    #[test]
    fn list_models_print_formats_qualified_lines() {
        let mut providers = IndexMap::new();
        let mut m = IndexMap::new();
        m.insert("gpt-4o".to_string(), mc_named("gpt-4o", "GPT 4o").1);
        providers.insert("openai".to_string(), pcfg(Api::OpenAiCompletions, m));
        let reg = ModelRegistry::load(&config_with(providers)).unwrap();
        let out = reg.list_models_print();
        assert_eq!(out, "openai/gpt-4o — GPT 4o");
    }

    #[test]
    fn list_models_print_marks_image_support() {
        let mut providers = IndexMap::new();
        let mut m = IndexMap::new();
        let mut gpt4o = mc_named("gpt-4o", "GPT 4o").1;
        gpt4o.supports_image = Some(true);
        m.insert("gpt-4o".to_string(), gpt4o);
        m.insert("gpt-4o-mini".to_string(), mc("gpt-4o-mini").1);
        providers.insert("openai".to_string(), pcfg(Api::OpenAiCompletions, m));
        let reg = ModelRegistry::load(&config_with(providers)).unwrap();
        let out = reg.list_models_print();
        let lines: Vec<&str> = out.split('\n').collect();
        assert_eq!(lines[0], "openai/gpt-4o — GPT 4o  ·img");
        assert_eq!(lines[1], "openai/gpt-4o-mini — gpt-4o-mini");
    }

    #[test]
    fn list_models_print_marks_backend_image_support() {
        let mut cfg = Config::default();
        cfg.backends.insert(
            "claude".to_string(),
            lofi_types::BackendConfig::ClaudeCode {
                command: "claude".into(),
                model: Some("sonnet".into()),
                models: vec!["sonnet".into()],
                context_window: Some(200_000),
                frame_idle_timeout_ms: None,
                thinking_level: None,
                auto_continue: lofi_types::AutoContinueConfig::default(),
            },
        );
        let reg = ModelRegistry::load(&cfg).unwrap();
        assert_eq!(reg.list_models_print(), "claude/sonnet — sonnet  ·img");
    }

    #[test]
    fn auto_cache_round_trip() {
        let mut cache: HashMap<String, CachedDiscovery> = HashMap::new();
        cache.insert(
            "anthropic".to_string(),
            CachedDiscovery {
                fetched_at: auto::now_ms(),
                entries: vec![(
                    "claude-opus-4".to_string(),
                    mc_named("claude-opus-4", "Claude Opus 4").1,
                )],
            },
        );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("auto.json");
        write_auto_cache(&path, &cache).unwrap();
        let loaded = read_auto_cache(&path).unwrap();
        assert_eq!(loaded.len(), 1);
        let cd = loaded.get("anthropic").unwrap();
        assert_eq!(cd.entries[0].0, "claude-opus-4");
        assert_eq!(cd.entries[0].1.name.as_deref(), Some("Claude Opus 4"));
    }

    #[test]
    fn parse_auto_models_maps_id_name_and_api_override() {
        let payload = serde_json::json!({
            "data": [
                {"id": "remote-1", "name": "Remote One", "preferred_api": "messages"},
            ]
        });
        let mut p = pcfg(Api::OpenAiCompletions, IndexMap::new());
        p.api_types.insert(
            "anthropic-messages".to_string(),
            ApiTypeMapping {
                path: None,
                pricing_field_mappings: None,
                max_tokens: None,
            },
        );
        let am = AutoModelsConfig {
            enabled: true,
            auth: true,
            models_url: None,
            path: "data".to_string(),
            exclude: Vec::new(),
            api_type_field: Some("preferred_api".to_string()),
            api_type_mappings: HashMap::from([("messages".to_string(), Api::AnthropicMessages)]),
            field_mappings: FieldMappings::default(),
            thinking_levels: vec![ThinkingLevel::Medium],
            thinking_level: None,
            service_tiers: Vec::new(),
            service_tier: None,
            ttl_seconds: None,
        };
        let models = parse_auto_models(&p, &am, &payload);
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].0, "remote-1");
        assert_eq!(models[0].1.name.as_deref(), Some("Remote One"));
        assert_eq!(models[0].1.api_type.as_deref(), Some("anthropic-messages"));
        assert_eq!(models[0].1.thinking_levels, vec![ThinkingLevel::Medium]);
        assert!(models[0].1.reasoning.unwrap_or(false));
        // The endpoint is left unset: the registry builds it from the provider
        // config, so a cached entry cannot pin an old base_url.
        assert_eq!(models[0].1.base_url, None);
    }

    #[test]
    fn load_with_cache_resolves_a_cached_model_from_the_current_provider_base_url() {
        let mut p = pcfg(Api::AnthropicMessages, IndexMap::new());
        p.auto_models = Some(auto_models(&[]));
        let mut providers = IndexMap::new();
        providers.insert("anthropic".to_string(), p);
        let cfg = config_with(providers);

        let mut stale = mc_named("claude-opus-4", "Claude Opus 4").1;
        stale.base_url = Some("https://old.example.com/v1/messages".to_string());
        let cache: HashMap<String, CachedDiscovery> = HashMap::from([(
            "anthropic".to_string(),
            CachedDiscovery {
                fetched_at: auto::now_ms(),
                entries: vec![("claude-opus-4".to_string(), stale)],
            },
        )]);

        let reg = with_discovery_cache(&cache, || ModelRegistry::load_with_cache(&cfg)).unwrap();
        let model = reg.resolve("anthropic/claude-opus-4").unwrap();
        assert_eq!(
            model.base_url.as_deref(),
            Some("https://api.example.com/v1/messages"),
            "a cached endpoint must not outlive the provider base_url it came from"
        );
    }

    #[test]
    fn parse_auto_models_reads_pricing_from_default_paths() {
        let payload = serde_json::json!({
            "data": [
                {
                    "id": "m",
                    "name": "M",
                    "pricing": {
                        "prompt": "1.4e-7",
                        "completion": "2.8e-7",
                        "input_cache_read": "2.8e-9",
                        "input_cache_write": "0"
                    }
                }
            ]
        });
        let p = pcfg(Api::OpenAiCompletions, IndexMap::new());
        let am = AutoModelsConfig {
            enabled: true,
            auth: true,
            models_url: None,
            path: "data".to_string(),
            exclude: Vec::new(),
            api_type_field: None,
            api_type_mappings: HashMap::new(),
            field_mappings: FieldMappings::default(),
            thinking_levels: vec![],
            thinking_level: None,
            service_tiers: Vec::new(),
            service_tier: None,
            ttl_seconds: None,
        };
        let models = parse_auto_models(&p, &am, &payload);
        let mc = &models[0].1;
        assert_eq!(mc.input_price, Some(0.14));
        assert_eq!(mc.output_price, Some(0.28));
        assert_eq!(mc.cache_read_price, Some(0.0028));
        assert_eq!(mc.cache_write_price, Some(0.0));
    }

    #[test]
    fn parse_auto_models_per_million_convention_uses_values_as_is() {
        let payload = serde_json::json!({
            "data": [
                {"id": "m", "pricing": {"prompt": 1.5, "completion": 3.0}}
            ]
        });
        let mut p = pcfg(Api::OpenAiCompletions, IndexMap::new());
        p.pricing_convention = PricingConvention::PerMillion;
        let am = AutoModelsConfig {
            enabled: true,
            auth: true,
            models_url: None,
            path: "data".to_string(),
            exclude: Vec::new(),
            api_type_field: None,
            api_type_mappings: HashMap::new(),
            field_mappings: FieldMappings::default(),
            thinking_levels: vec![],
            thinking_level: None,
            service_tiers: Vec::new(),
            service_tier: None,
            ttl_seconds: None,
        };
        let models = parse_auto_models(&p, &am, &payload);
        let mc = &models[0].1;
        assert_eq!(mc.input_price, Some(1.5));
        assert_eq!(mc.output_price, Some(3.0));
    }

    #[test]
    fn parse_auto_models_custom_pricing_paths_on_mapping() {
        let payload = serde_json::json!({
            "data": [
                {"id": "m", "cost": {"in": "0.000002", "out": "0.000006"}}
            ]
        });
        let mut p = pcfg(Api::OpenAiCompletions, IndexMap::new());
        p.api_types
            .get_mut("openai-completions")
            .unwrap()
            .pricing_field_mappings = Some(PricingFieldMappings {
            input: Some("cost.in".to_string()),
            output: Some("cost.out".to_string()),
            cache_read: None,
            cache_write: None,
            per_request: None,
        });
        let am = AutoModelsConfig {
            enabled: true,
            auth: true,
            models_url: None,
            path: "data".to_string(),
            exclude: Vec::new(),
            api_type_field: None,
            api_type_mappings: HashMap::new(),
            field_mappings: FieldMappings::default(),
            thinking_levels: vec![],
            thinking_level: None,
            service_tiers: Vec::new(),
            service_tier: None,
            ttl_seconds: None,
        };
        let models = parse_auto_models(&p, &am, &payload);
        let mc = &models[0].1;
        assert_eq!(mc.input_price, Some(2.0));
        assert_eq!(mc.output_price, Some(6.0));
        assert_eq!(mc.cache_read_price, None);
        assert_eq!(mc.cache_write_price, None);
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn load_async_uses_cache_when_remote_unreachable() {
        let _env = crate::state::lock_state_env();
        let dir = tempfile::tempdir().unwrap();
        let prev = std::env::var_os("LOFI_STATE_HOME");
        std::env::set_var("LOFI_STATE_HOME", dir.path());
        let cache_path = crate::state::discovery_cache_path().unwrap();
        let mut cache: HashMap<String, CachedDiscovery> = HashMap::new();
        cache.insert(
            "anthropic".to_string(),
            CachedDiscovery {
                fetched_at: auto::now_ms(),
                entries: vec![(
                    "claude-opus-4".to_string(),
                    mc_named("claude-opus-4", "Claude Opus 4").1,
                )],
            },
        );
        write_auto_cache(&cache_path, &cache).unwrap();

        let mut providers = IndexMap::new();
        let mut p = pcfg(Api::AnthropicMessages, IndexMap::new());
        p.auto_models = Some(AutoModelsConfig {
            enabled: true,
            auth: true,
            models_url: Some("http://127.0.0.1:1/v1/models".to_string()),
            path: "data".to_string(),
            exclude: Vec::new(),
            api_type_field: None,
            api_type_mappings: HashMap::new(),
            field_mappings: FieldMappings::default(),
            thinking_levels: vec![],
            thinking_level: None,
            service_tiers: Vec::new(),
            service_tier: None,
            ttl_seconds: Some(0),
        });
        providers.insert("anthropic".to_string(), p);
        let cfg = config_with(providers);

        let reg = ModelRegistry::load_async(&cfg).await.unwrap();
        let m = reg.resolve("anthropic/claude-opus-4").unwrap();
        assert_eq!(m.api, Api::AnthropicMessages);

        match prev {
            Some(v) => std::env::set_var("LOFI_STATE_HOME", v),
            None => std::env::remove_var("LOFI_STATE_HOME"),
        }
    }

    #[test]
    fn load_with_cache_lists_a_discovered_model_without_a_fetch() {
        let _env = crate::state::lock_state_env();
        let dir = tempfile::tempdir().unwrap();
        let prev = std::env::var_os("LOFI_STATE_HOME");
        std::env::set_var("LOFI_STATE_HOME", dir.path());
        let cache_path = crate::state::discovery_cache_path().unwrap();
        let mut cache: HashMap<String, CachedDiscovery> = HashMap::new();
        cache.insert(
            "anthropic".to_string(),
            CachedDiscovery {
                fetched_at: auto::now_ms(),
                entries: vec![(
                    "claude-opus-4".to_string(),
                    mc_named("claude-opus-4", "Claude Opus 4").1,
                )],
            },
        );
        write_auto_cache(&cache_path, &cache).unwrap();

        let mut providers = IndexMap::new();
        let mut p = pcfg(Api::AnthropicMessages, IndexMap::new());
        p.auto_models = Some(AutoModelsConfig {
            enabled: true,
            auth: true,
            models_url: None,
            path: "data".to_string(),
            exclude: Vec::new(),
            api_type_field: None,
            api_type_mappings: HashMap::new(),
            field_mappings: FieldMappings::default(),
            thinking_levels: vec![],
            thinking_level: None,
            service_tiers: Vec::new(),
            service_tier: None,
            ttl_seconds: None,
        });
        providers.insert("anthropic".to_string(), p);
        let cfg = config_with(providers);

        // A subagent override resolves against this catalog before any
        // provider is opened, so it must see the cached discovery.
        let reg = ModelRegistry::load_with_cache(&cfg).unwrap();
        assert!(
            reg.available().iter().any(|m| m.id == "claude-opus-4"),
            "the cached model must reach the startup catalog"
        );

        match prev {
            Some(v) => std::env::set_var("LOFI_STATE_HOME", v),
            None => std::env::remove_var("LOFI_STATE_HOME"),
        }
    }

    #[test]
    fn load_with_cache_hides_excluded_discovered_ids() {
        let mut cache = HashMap::new();
        cache.insert(
            "local".to_string(),
            CachedDiscovery {
                fetched_at: auto::now_ms(),
                entries: vec![
                    mc_named("chat", "Chat"),
                    mc_named("tts-1", "TTS"),
                    mc_named("text-embedding-3-small", "Embedding"),
                ],
            },
        );
        let mut p = pcfg(Api::OpenAiCompletions, models(&["text-embedding-3-small"]));
        p.auto_models = Some(auto_models(&["^tts-1$", "^text-embedding-"]));
        let mut providers = IndexMap::new();
        providers.insert("local".to_string(), p);
        let cfg = config_with(providers);

        with_discovery_cache(&cache, || {
            let reg = ModelRegistry::load_with_cache(&cfg).unwrap();
            assert!(reg.resolve("local/tts-1").is_none());
            assert!(!reg.choices().iter().any(|c| c.id == "tts-1"));
            assert!(!reg.list_models_print().contains("tts-1"));
            // Exclusion drops only discovered entries, so the static entry
            // with a matching id still resolves and lists.
            assert!(reg.resolve("local/text-embedding-3-small").is_some());
            assert!(reg
                .choices()
                .iter()
                .any(|c| c.id == "text-embedding-3-small"));
        });
    }

    #[test]
    fn load_with_cache_excludes_a_stale_entry_and_keeps_it_cached() {
        let mut cache = HashMap::new();
        cache.insert(
            "local".to_string(),
            CachedDiscovery {
                // Stale timestamp: exclusion applies without waiting for a
                // refresh, and without any fetch.
                fetched_at: 0,
                entries: vec![mc_named("tts-1", "TTS")],
            },
        );
        let mut p = pcfg(Api::OpenAiCompletions, IndexMap::new());
        p.auto_models = Some(auto_models(&["^tts-"]));
        let mut providers = IndexMap::new();
        providers.insert("local".to_string(), p);
        let cfg = config_with(providers);

        with_discovery_cache(&cache, || {
            let reg = ModelRegistry::load_with_cache(&cfg).unwrap();
            assert!(reg.resolve("local/tts-1").is_none());

            let cache_path = crate::state::discovery_cache_path().unwrap();
            let on_disk = read_auto_cache(&cache_path).unwrap();
            assert_eq!(on_disk["local"].entries[0].0, "tts-1");

            let mut restored = cfg.clone();
            let am = restored
                .providers
                .get_mut("local")
                .unwrap()
                .auto_models
                .as_mut()
                .unwrap();
            am.exclude.clear();
            let reg = ModelRegistry::load_with_cache(&restored).unwrap();
            assert!(reg.resolve("local/tts-1").is_some());
        });
    }

    #[test]
    fn load_with_cache_rejects_an_invalid_exclude_pattern() {
        let cache = HashMap::new();
        let mut p = pcfg(Api::OpenAiCompletions, IndexMap::new());
        p.auto_models = Some(auto_models(&["foo["]));
        let mut providers = IndexMap::new();
        providers.insert("local".to_string(), p);
        let cfg = config_with(providers);

        with_discovery_cache(&cache, || {
            let error = ModelRegistry::load_with_cache(&cfg).unwrap_err();
            let message = error.to_string();
            assert!(message.contains("local"), "{message}");
            assert!(message.contains("foo["), "{message}");
        });
    }

    #[test]
    fn static_and_discovered_models_inherit_max_tokens() {
        let mut model_map = models(&["explicit", "inherit-api", "inherit-provider"]);
        model_map.get_mut("explicit").unwrap().api_type = Some("anthropic-messages".to_string());
        model_map.get_mut("explicit").unwrap().max_tokens = Some(8192);
        model_map.get_mut("inherit-api").unwrap().api_type = Some("anthropic-messages".to_string());
        model_map.get_mut("inherit-provider").unwrap().api_type =
            Some("openai-responses".to_string());

        let mut p = pcfg(Api::OpenAiCompletions, model_map);
        p.max_tokens = Some(16_384);
        p.api_types.insert(
            "anthropic-messages".to_string(),
            ApiTypeMapping {
                path: None,
                pricing_field_mappings: None,
                max_tokens: Some(64_000),
            },
        );
        p.auto_models = Some(auto_models(&[]));

        let mut discovered_anth = mc_named("remote-claude", "Remote Claude").1;
        discovered_anth.api_type = Some("anthropic-messages".to_string());
        let mut discovered_default = mc_named("remote-chat", "Remote Chat").1;
        discovered_default.api_type = Some("openai-completions".to_string());
        let cache = HashMap::from([(
            "proxy".to_string(),
            CachedDiscovery {
                fetched_at: 0,
                entries: vec![
                    ("remote-claude".to_string(), discovered_anth),
                    ("remote-chat".to_string(), discovered_default),
                ],
            },
        )]);

        let cfg = config_with(IndexMap::from([("proxy".to_string(), p)]));
        with_discovery_cache(&cache, || {
            let reg = ModelRegistry::load_with_cache(&cfg).unwrap();
            assert_eq!(
                reg.resolve("proxy/explicit").unwrap().max_tokens,
                Some(8192)
            );
            assert_eq!(
                reg.resolve("proxy/inherit-api").unwrap().max_tokens,
                Some(64_000)
            );
            assert_eq!(
                reg.resolve("proxy/inherit-provider").unwrap().max_tokens,
                Some(16_384)
            );
            assert_eq!(
                reg.resolve("proxy/remote-claude").unwrap().max_tokens,
                Some(64_000)
            );
            assert_eq!(
                reg.resolve("proxy/remote-chat").unwrap().max_tokens,
                Some(16_384)
            );
        });
    }
}

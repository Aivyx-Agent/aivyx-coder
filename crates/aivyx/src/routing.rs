//! Builds the `RoutedBackend` from `[routing]` at startup. With routing
//! off, `wrap_with_routing` hands back the configured backend untouched.

use std::sync::{Arc, Weak};
use std::time::Duration;

use aivyx_config::{BackendKind, Settings};
use aivyx_llm::{BackendFactory, LlmBackend, OpenAiCompatBackend, ProfileRefresher, RoutedBackend};
use aivyx_route::discovery::residency::{BrokerSource, collect, endpoints_of};
use aivyx_route::{
    Capability, ConfigIssue, DefaultEndpoint, EndpointConfig, EndpointKind, EndpointRef, Locality,
    ModelKey, ModelProfile, ResidencySnapshot, Resolve, RosterEntry, RoutingConfig, SystemResolver,
    find,
};

/// The `[backend]` section, as a routing endpoint name.
pub(crate) const DEFAULT_ENDPOINT: &str = "backend";

/// `[backend]` as aivyx-route's default endpoint, with the address chat
/// actually connects to, so its locality follows the same rule as any
/// routing endpoint's (`DefaultEndpoint::effective_locality`). Not yet
/// verified: a `locality = "local"` override on a DNS name counts only
/// after [`verify_routing_with`]. The embedded `mistral_rs` backend is
/// in-process (`DefaultEndpoint::in_process`): local, with no address to
/// check or contact.
pub(crate) fn default_endpoint(settings: &Settings) -> DefaultEndpoint {
    let backend = &settings.backend;
    let mut default = match backend.kind {
        BackendKind::Generic | BackendKind::LlamaServer => {
            DefaultEndpoint::new(DEFAULT_ENDPOINT, EndpointKind::OpenaiCompat)
                .with_base_url(backend.base_url.clone())
        }
        BackendKind::LlamaServerBroker => {
            let default = DefaultEndpoint::new(DEFAULT_ENDPOINT, EndpointKind::OpenaiCompat);
            match &settings.broker.base_url {
                Some(url) => default.with_base_url(url.clone()),
                None => default,
            }
        }
        BackendKind::MistralRs => DefaultEndpoint::in_process(DEFAULT_ENDPOINT),
    };
    if let Some(locality) = backend.locality {
        default = default.with_locality(locality);
    }
    default
}

/// The load-time routing pass (blocking DNS: call it from
/// `spawn_blocking`): `RoutingConfig::verify_local_with`, so a verified
/// `locality = "local"` override counts, then aivyx-route's
/// `validate_with`. A `NotLocal` issue from either is fatal; the other
/// issues come back as warnings ([`routing_config_warnings`]).
pub(crate) fn verify_routing_with(
    config: &mut RoutingConfig,
    default: &mut DefaultEndpoint,
    r: &dyn Resolve,
) -> anyhow::Result<Vec<String>> {
    let mut issues = config.verify_local_with(default, r);
    issues.extend(config.validate_with(default, r));
    if let Some(ConfigIssue::NotLocal { endpoint, reason }) =
        issues.iter().find(|i| matches!(i, ConfigIssue::NotLocal { .. }))
    {
        if endpoint == DEFAULT_ENDPOINT {
            anyhow::bail!("[backend]: {reason}");
        }
        anyhow::bail!("[routing.endpoints.{endpoint}]: {reason}");
    }
    Ok(routing_config_warnings(issues))
}

/// Why routing counts `[backend]` as shared, and the fix, or `None` when it
/// is local.
fn shared_backend_remedy(default: &DefaultEndpoint) -> Option<String> {
    if default.effective_locality() == Locality::Local {
        return None;
    }
    Some(match (default.locality, default.base_url()) {
        (Some(Locality::Shared), _) => "[backend] is marked `locality = \"shared\"`, so routing \
             never picks its model — remove that, or add a capable local model to \
             [[routing.models]] (see /models)"
            .to_string(),
        (_, None) => "[backend] has no address routing can check (llama_server_broker needs \
             [broker] base_url), so routing counts its model as shared and never picks it — set \
             [broker] base_url, or add a capable local model to [[routing.models]] (see /models)"
            .to_string(),
        (_, Some(url)) => format!(
            "the [backend] server `{}` is not a local address, so routing counts its model as \
             shared and never picks it — if it is on your own network, set `locality = \
             \"local\"` in [backend]; otherwise add a capable local model to \
             [[routing.models]] (see /models)",
            host_of(url)
        ),
    })
}

/// A startup notice for the transcript when routing is on and counts
/// `[backend]` as shared: routed calls, the main loop's included, then
/// never use it. `default` is the verified [`default_endpoint`].
pub(crate) fn shared_backend_notice(
    settings: &Settings,
    default: &DefaultEndpoint,
) -> Option<String> {
    if !settings.routing.enabled {
        return None;
    }
    shared_backend_remedy(default).map(|remedy| {
        format!(
            "Model routing will not use your [backend] model: routed calls, the main loop \
             included, fail unless another local model is a candidate. {remedy}."
        )
    })
}

/// A URL's host for messages, never its userinfo (which may hold a
/// credential) or path.
fn host_of(url: &str) -> String {
    // aivyx-route reads a scheme-less base_url as http://; do the same.
    let parsed = if url.contains("://") {
        url::Url::parse(url)
    } else {
        url::Url::parse(&format!("http://{url}"))
    };
    parsed
        .ok()
        .and_then(|u| u.host_str().map(str::to_string))
        .unwrap_or_else(|| "an unparseable base_url".to_string())
}

/// aivyx-coder never routes to a shared endpoint — by address, or marked
/// `locality = "shared"` (`EndpointConfig::effective_locality`; the hosted-
/// API kinds are gone, and a config naming one fails to load) — and
/// `backend` names `[backend]`. Run after [`verify_routing_with`], so a
/// verified `locality = "local"` override counts.
pub(crate) fn check_routing_config(config: &RoutingConfig) -> anyhow::Result<()> {
    for (name, endpoint) in &config.endpoints {
        if name == DEFAULT_ENDPOINT {
            anyhow::bail!(
                "[routing.endpoints.{DEFAULT_ENDPOINT}] is reserved — it means the [backend] \
                 section; give this endpoint another name"
            );
        }
        if endpoint.effective_locality() == Locality::Shared {
            if endpoint.locality == Some(Locality::Shared) {
                anyhow::bail!(
                    "[routing.endpoints.{name}] is marked `locality = \"shared\"`, but aivyx-coder \
                     only uses your own models — remove it"
                );
            }
            let address = endpoint.base_url().map_or("no base_url".to_string(), host_of);
            anyhow::bail!(
                "[routing.endpoints.{name}] ({address}) is not a local address, so it counts as \
                 shared, and aivyx-coder only uses your own models — if it is on your own \
                 network, set `locality = \"local\"` on it; otherwise remove it"
            );
        }
    }
    Ok(())
}

/// aivyx-route's config warnings (`issues`, from `verify_local` and
/// `validate`), with the ones about the default endpoint pointed at
/// `[backend]` (there is no `[routing.endpoints.backend]` to set
/// `locality` on).
/// The in-process embedded backend raises none: aivyx-route skips it.
fn routing_config_warnings(issues: Vec<ConfigIssue>) -> Vec<String> {
    issues
        .into_iter()
        .map(|issue| match &issue {
            ConfigIssue::NonLocalAddress { endpoint, host } if endpoint == DEFAULT_ENDPOINT => {
                format!(
                    "the [backend] server `{host}` is not a local address, so routing counts its \
                     model as shared and never picks it — if it is on your own network, set \
                     `locality = \"local\"` in [backend]"
                )
            }
            ConfigIssue::MissingBaseUrl { endpoint } if endpoint == DEFAULT_ENDPOINT => {
                "[backend] has no address routing can check (llama_server_broker needs \
                 [broker] base_url), so routing counts its model as shared and never picks it"
                    .to_string()
            }
            ConfigIssue::LocalOverrideIgnored {
                endpoint,
                model: Some(model),
            } if endpoint == DEFAULT_ENDPOINT => format!(
                "model `{model}` is on [backend], which routing counts as shared, so its \
                 [[routing.models]] `locality = \"local\"` is ignored — if the [backend] server \
                 is on your own network, set `locality = \"local\"` in [backend] instead"
            ),
            _ => issue.to_string(),
        })
        .collect()
}

/// `settings.routing` plus an implicit roster entry for `[backend] model`
/// on the default endpoint when no entry names it already.
pub(crate) fn effective_routing_config(settings: &Settings) -> RoutingConfig {
    let mut config = settings.routing.clone();
    let named = config.models.iter().any(|m| {
        m.id == settings.backend.model
            && m.endpoint.as_deref().is_none_or(|e| e == DEFAULT_ENDPOINT)
    });
    if !named {
        config.models.push(RosterEntry {
            id: settings.backend.model.clone(),
            endpoint: None,
            locality: None,
            tier: None,
            strengths: None,
            priority: None,
            capabilities: Default::default(),
            capabilities_deny: Default::default(),
            context_window: None,
        });
    }
    config
}

/// Routing endpoints are configured like discovery sees them
/// (`http://host:11434`); chat goes to their OpenAI-compatible `/v1`.
pub(crate) fn chat_base_url(base: &str) -> String {
    let base = base.trim_end_matches('/');
    if base.ends_with("/v1") {
        base.to_string()
    } else {
        format!("{base}/v1")
    }
}

/// The inverse of [`chat_base_url`]: a residency probe hits the server's
/// own root, not its OpenAI-compatible `/v1` path.
fn strip_v1(url: &str) -> String {
    let url = url.trim_end_matches('/');
    url.strip_suffix("/v1").unwrap_or(url).to_string()
}

pub(crate) fn backend_factory(settings: &Settings, config: &RoutingConfig) -> BackendFactory {
    let backend = settings.backend.clone();
    let broker_base_url = settings.broker.base_url.clone();
    let endpoints = config.endpoints.clone();
    Box::new(move |key: &ModelKey| {
        let base =
            if key.endpoint.as_str() == DEFAULT_ENDPOINT {
                match backend.kind {
                    BackendKind::Generic | BackendKind::LlamaServer => backend.base_url.clone(),
                    // aivyx-broker serves `/v1/chat/completions`.
                    BackendKind::LlamaServerBroker => chat_base_url(
                        broker_base_url
                            .as_deref()
                            .ok_or_else(|| "broker.base_url is not set".to_string())?,
                    ),
                    BackendKind::MistralRs => {
                        return Err(format!(
                            "the embedded mistral.rs backend serves only `{}`",
                            backend.model
                        ));
                    }
                }
            } else {
                let endpoint = endpoints.get(key.endpoint.as_str()).ok_or_else(|| {
                    format!("no [routing.endpoints.{}] is configured", key.endpoint)
                })?;
                chat_base_url(endpoint.base_url().ok_or_else(|| {
                    format!("[routing.endpoints.{}] has no base_url", key.endpoint)
                })?)
            };
        let api_key = (key.endpoint.as_str() == DEFAULT_ENDPOINT)
            .then(|| backend.effective_api_key())
            .flatten();
        // Checks the address is local (`RoutedBackend` calls this on the
        // blocking pool).
        let backend =
            OpenAiCompatBackend::new(base, key.id.clone(), api_key).map_err(|e| e.to_string())?;
        Ok(Arc::new(backend) as Arc<dyn LlmBackend>)
    })
}

/// A warning when the `[backend]` model's tool support is undeclared while
/// another candidate's is known: aivyx-route ranks unknown capabilities and
/// windows below known ones, so it would lose every main-loop call.
pub(crate) fn backend_caps_undeclared_warning(
    profiles: &[ModelProfile],
    default: &ModelKey,
) -> Option<String> {
    let backend = find(profiles, default)?;
    if !backend.unknown_capabilities.contains(&Capability::Tools) {
        return None;
    }
    let others_known = profiles
        .iter()
        .any(|p| p.key() != *default && p.capabilities.contains(&Capability::Tools));
    others_known.then(|| {
        format!(
            "the [backend] model `{}` has no declared capabilities, so routing ranks it below \
             every model known to call tools — add a [[routing.models]] entry for it with \
             capabilities = [\"tools\", ...] and context_window = <your served window>",
            default.id
        )
    })
}

/// Discovery (when `[routing] discover`) + merge, for startup and
/// `/models refresh`.
struct DiscoveryRefresher {
    config: RoutingConfig,
    default: DefaultEndpoint,
    client: reqwest::Client,
    /// Model registry for capability and effort defaults (already reported
    /// at config load, so a load error here falls back to the built-ins).
    registry: aivyx_models::Registry,
}

#[async_trait::async_trait]
impl ProfileRefresher for DiscoveryRefresher {
    async fn refresh(&self) -> Vec<ModelProfile> {
        let reports = if self.config.discover {
            aivyx_route::discovery::discover_all(&self.config, &self.client).await
        } else {
            Vec::new()
        };
        aivyx_route::merge_with_registry(
            &self.config,
            &self.default,
            &reports,
            Some(&self.registry),
        )
    }
}

/// Model routing Part 4 — how often the router's residency snapshot is
/// refreshed. Cheap endpoints; never polled per call.
pub(crate) const RESIDENCY_REFRESH: Duration = Duration::from_secs(5);

/// What the `backend` endpoint can tell residency, by `[backend] kind`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DefaultResidency {
    /// No signal: `Generic` may be Ollama's OpenAI API (many models,
    /// loaded on demand) or any other multi-model OpenAI-compatible
    /// server.
    None,
    /// `llama-server`: router-mode `/models` (loaded/loading/unloaded/
    /// sleeping), and resident — a single-model server has its model
    /// loaded whatever it calls it.
    LlamaServer(String),
    /// The embedded mistral.rs backend: a single-model server with
    /// nothing to ask.
    Resident,
    /// `aivyx-broker` at this base URL, fronting a single llama-server.
    Broker(String),
}

/// [`DefaultResidency`] for `[backend]`, per the exact `BackendKind`
/// mapping (see the Model Routing Part 4b spec). A `[backend]` that
/// routing counts as shared is never polled, as aivyx-route never polls a shared
/// endpoint. `default` is the verified [`default_endpoint`].
pub(crate) fn default_residency(
    settings: &Settings,
    default: &DefaultEndpoint,
) -> DefaultResidency {
    if default.effective_locality() == Locality::Shared {
        return DefaultResidency::None;
    }
    let backend = &settings.backend;
    match backend.kind {
        BackendKind::LlamaServer => DefaultResidency::LlamaServer(strip_v1(&backend.base_url)),
        BackendKind::LlamaServerBroker => settings
            .broker
            .base_url
            .as_deref()
            .map_or(DefaultResidency::None, |url| {
                DefaultResidency::Broker(strip_v1(url))
            }),
        BackendKind::MistralRs => DefaultResidency::Resident,
        BackendKind::Generic => DefaultResidency::None,
    }
}

/// Everything one residency poll reads.
pub(crate) struct ResidencySources {
    endpoints: Vec<(EndpointRef, EndpointConfig)>,
    default: DefaultResidency,
    vram_bytes: Option<u64>,
}

impl ResidencySources {
    /// Precondition: `default` names only a non-shared `[backend]`, as [`default_residency`] guarantees.
    /// May resolve a DNS name (blocking): see [`verified_local_endpoint`].
    pub(crate) fn new(config: &RoutingConfig, default: DefaultResidency, r: &dyn Resolve) -> Self {
        let mut endpoints = endpoints_of(config);
        if let DefaultResidency::LlamaServer(url) = &default {
            // `default_residency` only names a local `[backend]`, possibly
            // local by `[backend] locality` alone.
            let endpoint = EndpointConfig::new(EndpointKind::LlamaRouter, Some(url.clone()))
                .with_locality(Locality::Local);
            endpoints.push((
                EndpointRef::new(DEFAULT_ENDPOINT),
                verified_local_endpoint(endpoint, r),
            ));
        }
        ResidencySources {
            endpoints,
            default,
            vram_bytes: config.vram_bytes,
        }
    }

    /// Anything to read at all? Without a source no refresh task runs.
    pub(crate) fn is_active(&self) -> bool {
        self.default != DefaultResidency::None
            || self.vram_bytes.is_some()
            || self.endpoints.iter().any(|(_, c)| {
                matches!(
                    c.kind,
                    EndpointKind::Ollama | EndpointKind::LlamaRouter | EndpointKind::Lemonade
                )
            })
    }

    pub(crate) async fn poll(&self, client: &reqwest::Client) -> ResidencySnapshot {
        let default = EndpointRef::new(DEFAULT_ENDPOINT);
        let broker = match &self.default {
            DefaultResidency::Broker(url) => Some(BrokerSource {
                endpoint: default.clone(),
                base_url: url.clone(),
            }),
            _ => None,
        };
        let mut snap = collect(&self.endpoints, broker.as_ref(), self.vram_bytes, client).await;
        if matches!(
            self.default,
            DefaultResidency::LlamaServer(_)
                | DefaultResidency::Resident
                | DefaultResidency::Broker(_)
        ) {
            snap.resident_endpoints.insert(default);
        }
        snap
    }
}

/// `endpoint` (with `locality = "local"`) as `RoutingConfig::verify_local_with`
/// leaves it, so the override counts for a DNS name that resolves only to
/// local addresses. Blocking DNS for such a name; one that fails stays
/// unverified, so it counts as shared and is never polled.
fn verified_local_endpoint(endpoint: EndpointConfig, r: &dyn Resolve) -> EndpointConfig {
    const NAME: &str = "residency";
    let mut config = RoutingConfig::default();
    config.endpoints.insert(NAME.to_string(), endpoint);
    // A default with no address of its own: nothing to verify there.
    let mut default = DefaultEndpoint::new(DEFAULT_ENDPOINT, EndpointKind::OpenaiCompat);
    let _ = config.verify_local_with(&mut default, r);
    config.endpoints.remove(NAME).expect("inserted above")
}

/// Polls `sources` every [`RESIDENCY_REFRESH`] (first poll immediately)
/// and hands each snapshot to `routed`'s router; exits once `routed` is
/// gone.
pub(crate) fn spawn_residency_refresh(routed: Weak<RoutedBackend>, sources: ResidencySources) {
    // aivyx-route's client: no redirects, and no proxy (residency only
    // asks local servers).
    let client = match aivyx_route::discovery::client() {
        Ok(client) => client,
        Err(e) => {
            tracing::warn!(error = %e, "residency refresh disabled: could not build its HTTP client");
            return;
        }
    };
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(RESIDENCY_REFRESH);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            let snapshot = sources.poll(&client).await;
            let Some(routed) = routed.upgrade() else {
                break;
            };
            routed.set_residency(snapshot);
        }
    });
}

/// What [`wrap_with_routing`] hands back.
pub(crate) struct Wrapped {
    pub(crate) llm: Arc<dyn LlmBackend>,
    pub(crate) router: Option<Arc<RoutedBackend>>,
    /// [`shared_backend_notice`], for the transcript.
    pub(crate) shared_backend_notice: Option<String>,
}

/// Routing off ⇒ `llm` untouched and no router. Routing on ⇒ a
/// `RoutedBackend` whose default is `llm`, after the load-time routing
/// pass ([`verify_routing_with`]; a `NotLocal` endpoint is fatal).
pub(crate) async fn wrap_with_routing(
    settings: &Settings,
    llm: Arc<dyn LlmBackend>,
) -> anyhow::Result<Wrapped> {
    wrap_with_routing_with(settings, llm, Arc::new(SystemResolver)).await
}

/// [`wrap_with_routing`], resolving names through `resolver` at load (a
/// seam for tests).
async fn wrap_with_routing_with(
    settings: &Settings,
    llm: Arc<dyn LlmBackend>,
    resolver: Arc<dyn Resolve>,
) -> anyhow::Result<Wrapped> {
    if !settings.routing.enabled {
        return Ok(Wrapped { llm, router: None, shared_backend_notice: None });
    }
    let config = effective_routing_config(settings);
    let default = default_endpoint(settings);
    let backend_residency = settings.clone();
    // verify_local, validate and the residency endpoint may all resolve
    // DNS names: off the async worker threads.
    let (config, default, warnings, residency) = tokio::task::spawn_blocking(move || {
        let (mut config, mut default) = (config, default);
        let warnings = verify_routing_with(&mut config, &mut default, &*resolver)?;
        let residency = ResidencySources::new(
            &config,
            default_residency(&backend_residency, &default),
            &*resolver,
        );
        anyhow::Ok((config, default, warnings, residency))
    })
    .await??;
    check_routing_config(&config)?;
    for issue in warnings {
        tracing::warn!(%issue, "routing config");
    }
    let refresher = Arc::new(DiscoveryRefresher {
        config: config.clone(),
        default: default.clone(),
        // aivyx-route's client: no redirects, and no proxy (discovery only
        // asks local servers).
        client: aivyx_route::discovery::client()?,
        registry: aivyx_models::Registry::load(aivyx_config::models_registry_file().as_deref())
            .unwrap_or_else(|_| aivyx_models::Registry::builtin()),
    });
    let profiles = refresher.refresh().await;
    let default_key = ModelKey {
        endpoint: EndpointRef::new(DEFAULT_ENDPOINT),
        id: settings.backend.model.clone(),
    };
    if let Some(warning) = backend_caps_undeclared_warning(&profiles, &default_key) {
        tracing::warn!("{warning}");
    }
    let mut router = RoutedBackend::new(
        default_key,
        llm,
        profiles,
        config.tasks.clone(),
        backend_factory(settings, &config),
    )
    .with_refresher(refresher);
    if let Some(remedy) = shared_backend_remedy(&default) {
        router = router.with_no_route_hint(remedy);
    }
    let router = Arc::new(router);
    tracing::info!(
        candidates = router.profiles().len(),
        "model routing enabled"
    );
    if residency.is_active() {
        spawn_residency_refresh(Arc::downgrade(&router), residency);
    }
    Ok(Wrapped {
        llm: Arc::clone(&router) as Arc<dyn LlmBackend>,
        router: Some(router),
        shared_backend_notice: shared_backend_notice(settings, &default),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use aivyx_config::{BackendKind, BackendSettings, Settings};
    use aivyx_route::{EndpointConfig, Locality, merge};

    /// Answers every lookup with one address; no network.
    struct Resolves(&'static str);

    impl Resolve for Resolves {
        fn resolve(&self, _: &str, _: u16) -> std::io::Result<Vec<std::net::IpAddr>> {
            Ok(vec![self.0.parse().unwrap()])
        }
    }

    const LAN: Resolves = Resolves("192.168.1.9");
    const PUBLIC: Resolves = Resolves("93.184.216.34");

    /// The routing config and `[backend]` endpoint as start-up verifies
    /// them, with the warnings.
    fn verified(
        s: &Settings,
        r: &dyn Resolve,
    ) -> anyhow::Result<(RoutingConfig, DefaultEndpoint, Vec<String>)> {
        let mut config = effective_routing_config(s);
        let mut default = default_endpoint(s);
        let warnings = verify_routing_with(&mut config, &mut default, r)?;
        Ok((config, default, warnings))
    }

    fn settings_with(routing_toml: &str) -> Settings {
        let mut s: Settings = toml::from_str(routing_toml).unwrap();
        s.backend.model = "qwen3.5:9b".into();
        s.backend.base_url = "http://localhost:11434/v1".into();
        s
    }

    #[test]
    fn chat_base_url_appends_v1_once() {
        assert_eq!(
            chat_base_url("http://localhost:11434"),
            "http://localhost:11434/v1"
        );
        assert_eq!(
            chat_base_url("http://localhost:11434/"),
            "http://localhost:11434/v1"
        );
        assert_eq!(chat_base_url("http://h:1337/v1"), "http://h:1337/v1");
        assert_eq!(chat_base_url("http://h:1337/v1/"), "http://h:1337/v1");
    }

    /// The hosted-API kinds are gone: a config naming one doesn't load,
    /// and says which kinds to use.
    #[test]
    fn a_removed_cloud_kind_fails_to_load_with_the_fix() {
        let raw = "[routing.endpoints.claude]\nkind = \"anthropic\"\n";
        let err = Settings::parse_with_warnings(raw).unwrap_err();
        assert_eq!(
            err.message(),
            "[routing.endpoints.claude]: provider \"anthropic\" was removed in 2.0 — aivyx is \
             local-only; use ollama, llama_router, openai_compat or lemonade with a local base_url"
        );
    }

    #[test]
    fn the_reserved_name_is_rejected() {
        let s = settings_with("[routing.endpoints.backend]\nkind = \"ollama\"\n");
        let err = check_routing_config(&s.routing).unwrap_err().to_string();
        assert!(err.contains("reserved"), "{err}");

        let s = settings_with("[routing.endpoints.gpu]\nkind = \"ollama\"\n");
        assert!(check_routing_config(&s.routing).is_ok());
    }

    #[test]
    fn a_lemonade_endpoint_is_accepted() {
        let s = settings_with("[routing.endpoints.lemon]\nkind = \"lemonade\"\n");
        assert!(check_routing_config(&s.routing).is_ok());
    }

    /// The kind is not the whole story: a hosted OpenAI-compatible API
    /// (or a remote Ollama) is shared by its address.
    #[test]
    fn an_endpoint_whose_address_is_not_local_is_rejected() {
        for (kind, url) in [
            ("openai_compat", "https://api.groq.com/openai/v1"),
            ("ollama", "http://ollama.example.com:11434"),
            ("openai_compat", "http://api%2Egroq%2Ecom/v1"),
        ] {
            let s = settings_with(&format!(
                "[routing.endpoints.hosted]\nkind = \"{kind}\"\nbase_url = \"{url}\"\n"
            ));
            let err = check_routing_config(&s.routing).unwrap_err().to_string();
            assert!(
                err.contains("hosted") && err.contains("locality = \"local\""),
                "{kind} {url}: {err}"
            );
        }
        // No address at all is shared too (nothing says where it is).
        let s = settings_with("[routing.endpoints.c]\nkind = \"openai_compat\"\n");
        assert!(check_routing_config(&s.routing).is_err());
        // locality = "shared" forces shared.
        let s = settings_with(
            "[routing.endpoints.c]\nkind = \"ollama\"\nbase_url = \"http://localhost:11434\"\n\
             locality = \"shared\"\n",
        );
        let err = check_routing_config(&s.routing).unwrap_err().to_string();
        assert!(err.contains("marked `locality = \"shared\"`"), "{err}");
    }

    /// The rejection names the host only: a base_url's userinfo may hold
    /// a credential.
    #[test]
    fn the_rejection_never_echoes_base_url_credentials() {
        let s = settings_with(
            "[routing.endpoints.hosted]\nkind = \"openai_compat\"\n\
             base_url = \"https://user:s3cret@api.example.com/v1?key=abc\"\n",
        );
        let err = check_routing_config(&s.routing).unwrap_err().to_string();
        assert!(err.contains("api.example.com"), "{err}");
        assert!(
            !err.contains("s3cret") && !err.contains("user") && !err.contains("key=abc"),
            "{err}"
        );
    }

    /// aivyx-route reads a scheme-less base_url as http://, so the
    /// rejection names its host rather than calling it unparseable.
    #[test]
    fn the_rejection_names_the_host_of_a_scheme_less_base_url() {
        let s = settings_with(
            "[routing.endpoints.gpu]\nkind = \"openai_compat\"\n\
             base_url = \"gpu.example.com:11434\"\n",
        );
        let err = check_routing_config(&s.routing).unwrap_err().to_string();
        assert!(err.contains("gpu.example.com"), "{err}");
        assert!(!err.contains("unparseable"), "{err}");
    }

    #[test]
    fn a_lan_endpoint_is_accepted_by_address_or_override() {
        for extra in [
            "base_url = \"http://192.168.1.5:11434\"\n",
            "base_url = \"http://gpu.lan:11434\"\n",
            "base_url = \"http://gpu.example.com:11434\"\nlocality = \"local\"\n",
        ] {
            let s = settings_with(&format!(
                "[routing.endpoints.gpu]\nkind = \"ollama\"\n{extra}"
            ));
            let (config, _, _) = verified(&s, &LAN).unwrap();
            assert!(check_routing_config(&config).is_ok(), "{extra}");
        }
    }

    /// `locality = "local"` on a DNS name counts only once start-up has
    /// checked it resolves only to local addresses.
    #[test]
    fn an_unverified_local_override_counts_as_shared() {
        let s = settings_with(
            "[routing.endpoints.gpu]\nkind = \"ollama\"\n\
             base_url = \"http://gpu.example.com:11434\"\nlocality = \"local\"\n",
        );
        assert!(check_routing_config(&s.routing).is_err());
    }

    /// An endpoint that fails the local-only guard stops start-up, with
    /// the guard's text.
    #[test]
    fn a_routing_endpoint_that_is_not_local_is_fatal() {
        let s = settings_with(
            "[routing.endpoints.gpu]\nkind = \"ollama\"\n\
             base_url = \"http://gpu.example.com:11434\"\nlocality = \"local\"\n",
        );
        let err = verified(&s, &PUBLIC).unwrap_err().to_string();
        assert_eq!(
            err,
            "[routing.endpoints.gpu]: http://gpu.example.com:11434/ is not local (resolves to a \
             public address 93.184.216.34) — aivyx is local-only; point it at a model server on \
             this machine or your own network"
        );

        let mut s = settings_with("");
        s.backend.base_url = "https://api.groq.com/openai/v1".into();
        let err = verified(&s, &LAN).unwrap_err().to_string();
        assert!(
            err.starts_with("[backend]: https://api.groq.com/openai/v1 is not local (cloud host)"),
            "{err}"
        );
    }

    fn backend(kind: BackendKind, base_url: &str, broker: Option<&str>) -> Settings {
        Settings {
            backend: BackendSettings {
                kind,
                base_url: base_url.to_string(),
                ..BackendSettings::default()
            },
            broker: aivyx_config::BrokerSettings { base_url: broker.map(String::from) },
            ..Settings::default()
        }
    }

    #[test]
    fn the_default_endpoint_carries_the_address_the_backend_connects_to() {
        let d = default_endpoint(&backend(
            BackendKind::Generic,
            "http://localhost:11434/v1",
            None,
        ));
        assert_eq!(d.name.as_str(), DEFAULT_ENDPOINT);
        assert_eq!(d.base_url.as_deref(), Some("http://localhost:11434/v1"));
        assert_eq!(d.locality, None);

        let d = default_endpoint(&backend(
            BackendKind::LlamaServer,
            "http://127.0.0.1:8080/v1",
            None,
        ));
        assert_eq!(d.base_url.as_deref(), Some("http://127.0.0.1:8080/v1"));

        // The broker, not base_url, is what chat connects to.
        let d = default_endpoint(&backend(
            BackendKind::LlamaServerBroker,
            "http://127.0.0.1:8080/v1",
            Some("http://broker.example.com:8899"),
        ));
        assert_eq!(
            d.base_url.as_deref(),
            Some("http://broker.example.com:8899")
        );
        assert_eq!(d.effective_locality(), Locality::Shared);
    }

    #[test]
    fn the_default_endpoints_locality_follows_its_address() {
        use Locality::{Local, Shared};
        let loc = |b: &Settings| default_endpoint(b).effective_locality();
        assert_eq!(
            loc(&backend(
                BackendKind::Generic,
                "http://localhost:11434/v1",
                None
            )),
            Local
        );
        assert_eq!(
            loc(&backend(
                BackendKind::Generic,
                "http://10.0.0.7:8080/v1",
                None
            )),
            Local
        );
        assert_eq!(
            loc(&backend(
                BackendKind::Generic,
                "https://api.groq.com/openai/v1",
                None
            )),
            Shared
        );
        // A broker kind with no broker address: nothing says where it is.
        assert_eq!(
            loc(&backend(
                BackendKind::LlamaServerBroker,
                "http://localhost:8080/v1",
                None
            )),
            Shared
        );
        // The embedded backend runs in-process, whatever base_url says.
        assert_eq!(
            loc(&backend(
                BackendKind::MistralRs,
                "https://api.groq.com/v1",
                None
            )),
            Local
        );
        // `[backend] locality` overrides the address, either way.
        // ... once verified: unverified, a DNS name stays shared.
        let mut lan = backend(BackendKind::Generic, "http://gpu.example.com:8080/v1", None);
        lan.backend.locality = Some(Local);
        assert_eq!(loc(&lan), Shared);
        assert_eq!(verified(&lan, &LAN).unwrap().1.effective_locality(), Local);
        let mut forced = backend(BackendKind::Generic, "http://localhost:11434/v1", None);
        forced.backend.locality = Some(Shared);
        assert_eq!(loc(&forced), Shared);
    }

    /// A `[backend]` on a DNS name, even one that resolves to the LAN,
    /// makes its model shared until marked local, so local-only routing
    /// never picks it; the startup warning says how to mark it local.
    #[test]
    fn a_dns_named_backend_model_is_shared_and_the_warning_names_backend_locality() {
        let mut s = settings_with("[routing]\nenabled = true\n");
        s.backend.base_url = "http://gpu.example.com:8080/v1".into();
        let (config, default, warnings) = verified(&s, &LAN).unwrap();
        let profiles = merge(&config, &default, &[]);
        let backend_model = find(&profiles, &key(DEFAULT_ENDPOINT, "qwen3.5:9b")).unwrap();
        assert_eq!(backend_model.locality, Locality::Shared);

        assert!(
            warnings
                .iter()
                .any(|w| w.contains("[backend]") && w.contains("locality = \"local\"")),
            "{warnings:?}"
        );

        s.backend.locality = Some(Locality::Local);
        let (config, default, warnings) = verified(&s, &LAN).unwrap();
        let profiles = merge(&config, &default, &[]);
        let backend_model = find(&profiles, &key(DEFAULT_ENDPOINT, "qwen3.5:9b")).unwrap();
        assert_eq!(backend_model.locality, Locality::Local);
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    /// `locality = "local"` on a roster entry for a model on a shared
    /// `[backend]` is ignored upstream; the fix is `[backend] locality`.
    #[test]
    fn a_local_roster_override_on_a_shared_backend_names_backend_locality() {
        let mut s = settings_with(
            "[routing]\nenabled = true\n[[routing.models]]\nid = \"qwen3.5:9b\"\n\
             endpoint = \"backend\"\nlocality = \"local\"\n",
        );
        s.backend.base_url = "http://gpu.example.com/v1".into();
        let (_, _, warnings) = verified(&s, &LAN).unwrap();
        let ignored: Vec<&String> = warnings
            .iter()
            .filter(|w| w.contains("qwen3.5:9b"))
            .collect();
        assert_eq!(ignored.len(), 1, "{warnings:?}");
        assert!(
            ignored[0].contains("`locality = \"local\"` in [backend]"),
            "{warnings:?}"
        );
    }

    /// The embedded backend has no address and needs none; a broker with
    /// no `[broker] base_url` has nothing to check, so it is shared.
    #[test]
    fn a_default_without_an_address_is_warned_about_only_when_it_counts_as_shared() {
        let embedded = backend(BackendKind::MistralRs, "http://localhost:11434/v1", None);
        let (_, _, warnings) = verified(&embedded, &PUBLIC).unwrap();
        // The implicit roster entry for its model is no warning either.
        assert!(warnings.is_empty(), "{warnings:?}");

        let broker = backend(
            BackendKind::LlamaServerBroker,
            "http://localhost:8080/v1",
            None,
        );
        let (_, _, warnings) = verified(&broker, &PUBLIC).unwrap();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("[broker] base_url"), "{warnings:?}");
    }

    /// Panics on any lookup: proves a path makes none.
    struct NoLookups;

    impl Resolve for NoLookups {
        fn resolve(&self, host: &str, _: u16) -> std::io::Result<Vec<std::net::IpAddr>> {
            panic!("unexpected lookup of {host}");
        }
    }

    /// The embedded mistral_rs backend is in-process: local, with no
    /// address, and never looked up, whatever `[backend] base_url` says.
    #[test]
    fn the_embedded_default_is_local_in_process_and_never_looked_up() {
        let mut embedded = backend(BackendKind::MistralRs, "http://gpu.example.com/v1", None);
        embedded.routing.enabled = true;
        let (_, default, warnings) = verified(&embedded, &NoLookups).unwrap();
        assert!(default.is_in_process());
        assert_eq!(default.base_url(), None);
        assert_eq!(default.effective_locality(), Locality::Local);
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(shared_backend_notice(&embedded, &default), None);
        assert_eq!(default_residency(&embedded, &default), DefaultResidency::Resident);
        assert_eq!(embedded.require_local_models_with(&NoLookups), Ok(()));

        // `[backend] locality = "shared"` still applies, with its own remedy.
        embedded.backend.locality = Some(Locality::Shared);
        let (_, default, _) = verified(&embedded, &NoLookups).unwrap();
        assert_eq!(default.effective_locality(), Locality::Shared);
        let notice = shared_backend_notice(&embedded, &default).unwrap();
        assert!(notice.contains("marked `locality = \"shared\"`"), "{notice}");
    }

    /// aivyx-route never probes an endpoint it calls shared; neither does
    /// aivyx-coder's own poll of the `[backend]` server.
    #[test]
    fn a_shared_default_is_never_polled_for_residency() {
        let residency = |s: &Settings| default_residency(s, &default_endpoint(s));
        assert_eq!(
            residency(&backend(
                BackendKind::LlamaServer,
                "http://llama.example.com:8080/v1",
                None
            )),
            DefaultResidency::None
        );
        assert_eq!(
            residency(&backend(
                BackendKind::LlamaServerBroker,
                "http://127.0.0.1:8080/v1",
                Some("http://broker.example.com:8899")
            )),
            DefaultResidency::None
        );
        // Marked local, it is polled as before.
        let mut lan = backend(
            BackendKind::LlamaServer,
            "http://llama.example.com:8080/v1",
            None,
        );
        lan.backend.locality = Some(Locality::Local);
        let (config, default, _) = verified(&lan, &LAN).unwrap();
        let polled = default_residency(&lan, &default);
        assert_eq!(polled, DefaultResidency::LlamaServer("http://llama.example.com:8080".into()));
        // ... and its residency endpoint is verified too, so it is polled.
        let sources = ResidencySources::new(&config, polled, &LAN);
        let (_, endpoint) = sources.endpoints.last().unwrap();
        assert_eq!(endpoint.effective_locality(), Locality::Local);
    }

    #[test]
    fn the_backend_model_becomes_an_implicit_roster_entry() {
        let s = settings_with("[[routing.models]]\nid = \"other\"\n");
        let c = effective_routing_config(&s);
        let ids: Vec<(&str, Option<&str>)> = c
            .models
            .iter()
            .map(|m| (m.id.as_str(), m.endpoint.as_deref()))
            .collect();
        assert_eq!(ids, vec![("other", None), ("qwen3.5:9b", None)]);
    }

    #[test]
    fn an_existing_entry_for_the_backend_model_is_not_duplicated() {
        for endpoint in ["", "endpoint = \"backend\"\n"] {
            let s = settings_with(&format!(
                "[[routing.models]]\nid = \"qwen3.5:9b\"\n{endpoint}tier = \"small\"\n"
            ));
            assert_eq!(effective_routing_config(&s).models.len(), 1, "{endpoint:?}");
        }
    }

    fn key(endpoint: &str, id: &str) -> aivyx_route::ModelKey {
        aivyx_route::ModelKey {
            endpoint: aivyx_route::EndpointRef::new(endpoint),
            id: id.into(),
        }
    }

    #[test]
    fn the_factory_builds_openai_compatible_backends_per_endpoint() {
        let mut s = settings_with("");
        s.routing.endpoints.insert(
            "gpu".into(),
            EndpointConfig::new(
                aivyx_route::EndpointKind::Ollama,
                Some("http://gpu:11434".into()),
            ),
        );
        let factory = backend_factory(&s, &s.routing);
        assert_eq!(
            factory(&key("gpu", "llava:13b")).unwrap().model_id(),
            "llava:13b"
        );
        assert_eq!(
            factory(&key("backend", "qwen3:32b")).unwrap().model_id(),
            "qwen3:32b"
        );
        assert!(
            factory(&key("nowhere", "x"))
                .err()
                .unwrap()
                .contains("nowhere")
        );
    }

    #[test]
    fn the_embedded_backend_serves_only_its_own_model() {
        let mut s = settings_with("");
        s.backend.kind = BackendKind::MistralRs;
        let factory = backend_factory(&s, &s.routing);
        assert!(
            factory(&key("backend", "other"))
                .err()
                .unwrap()
                .contains("mistral")
        );
    }

    fn merged(
        profiles: &[(
            &str,
            &str,
            &[aivyx_route::Capability],
            &[aivyx_route::Capability],
        )],
    ) -> Vec<ModelProfile> {
        profiles
            .iter()
            .map(|(ep, id, known, unknown)| {
                let mut p = ModelProfile::new(*id, EndpointRef::new(*ep));
                p.capabilities.extend(known.iter().copied());
                p.unknown_capabilities.extend(unknown.iter().copied());
                p
            })
            .collect()
    }

    #[test]
    fn an_undeclared_backend_model_is_warned_about() {
        use aivyx_route::Capability::{Completion, Tools};
        let default = key("backend", "qwen3.5:9b");
        // The implicit entry (all unknown) vs a discovered tool-caller.
        let ps = merged(&[
            ("backend", "qwen3.5:9b", &[], &[Completion, Tools]),
            ("gpu", "coder", &[Completion, Tools], &[]),
        ]);
        let warning = backend_caps_undeclared_warning(&ps, &default).expect("should warn");
        assert!(warning.contains("qwen3.5:9b"), "{warning}");
        assert!(warning.contains("[[routing.models]]"), "{warning}");
        assert!(warning.contains("capabilities"), "{warning}");

        // Declared tools on the backend model: no warning.
        let ps = merged(&[
            ("backend", "qwen3.5:9b", &[Completion, Tools], &[]),
            ("gpu", "coder", &[Completion, Tools], &[]),
        ]);
        assert_eq!(backend_caps_undeclared_warning(&ps, &default), None);

        // Nobody's tool support is known: nothing to lose to.
        let ps = merged(&[
            ("backend", "qwen3.5:9b", &[], &[Completion, Tools]),
            ("gpu", "coder", &[], &[Tools]),
        ]);
        assert_eq!(backend_caps_undeclared_warning(&ps, &default), None);
    }

    #[tokio::test]
    async fn the_backend_api_key_goes_only_to_the_backend_endpoint() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let backend_server = MockServer::start().await;
        let gpu_server = MockServer::start().await;
        for server in [&backend_server, &gpu_server] {
            Mock::given(method("POST"))
                .respond_with(ResponseTemplate::new(500))
                .mount(server)
                .await;
        }
        let mut s = settings_with("");
        s.backend.base_url = format!("{}/v1", backend_server.uri());
        s.backend.api_key = Some("backend-secret".into());
        s.routing.endpoints.insert(
            "gpu".into(),
            EndpointConfig::new(
                aivyx_route::EndpointKind::Ollama,
                Some(gpu_server.uri()),
            ),
        );
        let factory = backend_factory(&s, &s.routing);
        let request = || {
            aivyx_llm::ChatRequest::new(vec![aivyx_types::Message::text(
                aivyx_types::Role::User,
                "hi",
            )])
        };
        let _ = factory(&key("backend", "other"))
            .unwrap()
            .stream_chat(request())
            .await;
        let _ = factory(&key("gpu", "coder"))
            .unwrap()
            .stream_chat(request())
            .await;

        let auth = |reqs: Vec<wiremock::Request>| -> Vec<Option<String>> {
            reqs.iter()
                .map(|r| {
                    r.headers
                        .get("authorization")
                        .map(|v| v.to_str().unwrap().to_string())
                })
                .collect()
        };
        assert_eq!(
            auth(backend_server.received_requests().await.unwrap()),
            [Some("Bearer backend-secret".to_string())]
        );
        assert_eq!(auth(gpu_server.received_requests().await.unwrap()), [None]);
    }

    /// aivyx-broker serves `/v1/chat/completions`; the documented
    /// `[broker] base_url` has no `/v1`.
    #[tokio::test]
    async fn the_broker_default_endpoint_posts_to_v1_chat_completions() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let broker = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&broker)
            .await;
        let mut s = settings_with("");
        s.backend.kind = BackendKind::LlamaServerBroker;
        s.broker.base_url = Some(broker.uri());
        let request = aivyx_llm::ChatRequest::new(vec![aivyx_types::Message::text(
            aivyx_types::Role::User,
            "hi",
        )]);
        let _ = backend_factory(&s, &s.routing)(&key("backend", "other"))
            .unwrap()
            .stream_chat(request)
            .await;
        let paths: Vec<String> = broker
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| r.url.path().to_string())
            .collect();
        assert_eq!(paths, ["/v1/chat/completions"]);
    }

    /// Lemonade's base is the `.../api` form; the OpenAI-compatible backend
    /// needs `.../api/v1`.
    #[tokio::test]
    async fn the_factory_builds_a_lemonade_backend_on_its_api_v1_base() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let lemonade = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&lemonade)
            .await;
        let mut s = settings_with("");
        s.routing.endpoints.insert(
            "lemon".into(),
            EndpointConfig::new(
                aivyx_route::EndpointKind::Lemonade,
                Some(format!("{}/api", lemonade.uri())),
            ),
        );
        let factory = backend_factory(&s, &s.routing);
        let request = aivyx_llm::ChatRequest::new(vec![aivyx_types::Message::text(
            aivyx_types::Role::User,
            "hi",
        )]);
        let _ = factory(&key("lemon", "some-model"))
            .unwrap()
            .stream_chat(request)
            .await;
        let paths: Vec<String> = lemonade
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| r.url.path().to_string())
            .collect();
        assert_eq!(paths, ["/api/v1/chat/completions"]);
    }

    #[tokio::test]
    async fn routing_off_returns_the_same_backend() {
        let s = settings_with("");
        let llm: Arc<dyn LlmBackend> = Arc::new(aivyx_llm::OpenAiCompatBackend::new(
            s.backend.base_url.clone(),
            s.backend.model.clone(),
            None,
        ).unwrap());
        let Wrapped { llm: wrapped, router, .. } =
            wrap_with_routing(&s, Arc::clone(&llm)).await.unwrap();
        assert!(Arc::ptr_eq(&wrapped, &llm));
        assert!(router.is_none());
    }

    #[tokio::test]
    async fn routing_on_without_discovery_offers_the_roster() {
        let s = settings_with(
            "[routing]\nenabled = true\ndiscover = false\n[[routing.models]]\nid = \"qwen3-coder:30b\"\ntier = \"large\"\n",
        );
        let llm: Arc<dyn LlmBackend> = Arc::new(aivyx_llm::OpenAiCompatBackend::new(
            s.backend.base_url.clone(),
            s.backend.model.clone(),
            None,
        ).unwrap());
        let Wrapped { llm: wrapped, router, .. } =
            wrap_with_routing(&s, Arc::clone(&llm)).await.unwrap();
        let router = router.expect("routing is on");
        assert!(!Arc::ptr_eq(&wrapped, &llm));
        assert_eq!(router.default_key(), &key("backend", "qwen3.5:9b"));
        let keys: Vec<String> = router
            .profiles()
            .iter()
            .map(|p| p.key().to_string())
            .collect();
        assert_eq!(keys, vec!["qwen3-coder:30b@backend", "qwen3.5:9b@backend"]);
        assert_eq!(wrapped.model_id(), "qwen3.5:9b");
    }

    #[tokio::test]
    async fn a_non_local_endpoint_fails_startup() {
        let s = settings_with(
            "[routing]\nenabled = true\n[routing.endpoints.gpu]\nkind = \"ollama\"\n\
             base_url = \"http://gpu.example.com:11434\"\nlocality = \"local\"\n",
        );
        let llm: Arc<dyn LlmBackend> =
            Arc::new(aivyx_llm::OpenAiCompatBackend::new("http://x/v1", "m", None).unwrap());
        let err = match wrap_with_routing_with(&s, llm, Arc::new(PUBLIC)).await {
            Err(e) => e.to_string(),
            Ok(_) => panic!("a public endpoint must stop start-up"),
        };
        assert!(err.contains("aivyx is local-only"), "{err}");
    }

    /// A `[backend]` routing counts as shared, with no other local
    /// candidate, leaves every routed call (the main loop's included) with
    /// nothing to pick; the error must name the real fix, not just
    /// `[[routing.models]]`.
    #[tokio::test]
    async fn a_shared_backend_with_no_other_candidate_names_backend_locality_in_the_error() {
        let mut s = settings_with("[routing]\nenabled = true\ndiscover = false\n");
        s.backend.base_url = "http://gpu.example.com/v1".into();
        let llm: Arc<dyn LlmBackend> = Arc::new(
            aivyx_llm::OpenAiCompatBackend::with_resolver(
                s.backend.base_url.clone(),
                s.backend.model.clone(),
                None,
                Duration::from_secs(60),
                Arc::new(LAN),
            )
            .unwrap(),
        );
        let wrapped = wrap_with_routing_with(&s, llm, Arc::new(LAN)).await.unwrap().llm;
        let mut request = aivyx_llm::ChatRequest::new(vec![aivyx_types::Message::text(
            aivyx_types::Role::User,
            "hi",
        )]);
        request.route = Some(aivyx_llm::RouteHint {
            task: aivyx_route::TaskKind::CodeEdit,
            session: Some("s".into()),
            estimated_prompt_tokens: 0,
        });
        let err = match wrapped.stream_chat(request).await {
            Ok(_) => panic!("nothing local to route to"),
            Err(e) => e.to_string(),
        };
        assert!(
            err.contains("locality = \"local\"` in [backend]"),
            "{err}"
        );
    }

    /// The transcript notice fires only with routing on and a shared
    /// `[backend]`, and names both the consequence and the fix.
    #[test]
    fn the_startup_notice_names_backend_locality_for_a_shared_backend() {
        let notice_of = |s: &Settings| shared_backend_notice(s, &verified(s, &LAN).unwrap().1);
        let mut s = settings_with("[routing]\nenabled = true\n");
        assert_eq!(notice_of(&s), None, "local backend");

        s.backend.base_url = "http://box.tail1234.ts.net:11434/v1".into();
        let notice = notice_of(&s).expect("shared backend");
        assert!(notice.contains("main loop"), "{notice}");
        assert!(notice.contains("box.tail1234.ts.net"), "{notice}");
        assert!(
            notice.contains("`locality = \"local\"` in [backend]"),
            "{notice}"
        );

        s.backend.locality = Some(Locality::Local);
        assert_eq!(notice_of(&s), None, "marked local");

        s.backend.locality = None;
        s.routing.enabled = false;
        assert_eq!(notice_of(&s), None, "routing off");
    }

    #[test]
    fn strip_v1_drops_v1_and_trailing_slashes() {
        assert_eq!(strip_v1("http://127.0.0.1:8080"), "http://127.0.0.1:8080");
        assert_eq!(strip_v1("http://127.0.0.1:8080/"), "http://127.0.0.1:8080");
        assert_eq!(
            strip_v1("http://127.0.0.1:8080/v1"),
            "http://127.0.0.1:8080"
        );
        assert_eq!(
            strip_v1("http://127.0.0.1:8080/v1/"),
            "http://127.0.0.1:8080"
        );
    }

    #[test]
    fn default_residency_follows_the_backend_kind() {
        use DefaultResidency as D;
        let backend = |kind, base_url: &str, broker: Option<&str>| {
            Settings {
                backend: BackendSettings {
                    kind,
                    base_url: base_url.to_string(),
                    ..BackendSettings::default()
                },
                broker: aivyx_config::BrokerSettings { base_url: broker.map(String::from) },
                ..Settings::default()
            }
        };
        let residency = |s: &Settings| default_residency(s, &default_endpoint(s));
        assert_eq!(
            residency(&backend(
                BackendKind::LlamaServer,
                "http://127.0.0.1:8080/v1",
                None
            )),
            D::LlamaServer("http://127.0.0.1:8080".into())
        );
        assert_eq!(
            residency(&backend(
                BackendKind::LlamaServerBroker,
                "http://x/v1",
                Some("http://127.0.0.1:8899")
            )),
            D::Broker("http://127.0.0.1:8899".into())
        );
        assert_eq!(
            residency(&backend(
                BackendKind::LlamaServerBroker,
                "http://x/v1",
                None
            )),
            D::None
        );
        assert_eq!(
            residency(&backend(BackendKind::MistralRs, "http://x/v1", None)),
            D::Resident
        );
        assert_eq!(
            residency(&backend(BackendKind::Generic, "http://x/v1", None)),
            D::None
        );
    }

    #[test]
    fn residency_sources_add_the_default_endpoints_own_signal() {
        let mut config = RoutingConfig::default();
        config.endpoints.insert(
            "gpu".into(),
            EndpointConfig::new(
                aivyx_route::EndpointKind::Ollama,
                Some("http://gpu:11434".into()),
            ),
        );
        let s = ResidencySources::new(
            &config,
            DefaultResidency::LlamaServer("http://x:8080".into()),
            &PUBLIC,
        );
        let names: Vec<(String, EndpointKind)> = s
            .endpoints
            .iter()
            .map(|(e, c)| (e.to_string(), c.kind))
            .collect();
        assert_eq!(
            names,
            [
                ("gpu".to_string(), EndpointKind::Ollama),
                (DEFAULT_ENDPOINT.to_string(), EndpointKind::LlamaRouter),
            ]
        );
        assert!(s.is_active());

        // Nothing to read ⇒ inactive: no task is spawned.
        let idle =
            ResidencySources::new(&RoutingConfig::default(), DefaultResidency::None, &PUBLIC);
        assert!(!idle.is_active());

        // An OpenAI-compatible routing endpoint is not a residency source.
        let mut compat = RoutingConfig::default();
        compat.endpoints.insert(
            "c".into(),
            EndpointConfig::new(
                aivyx_route::EndpointKind::OpenaiCompat,
                Some("http://c".into()),
            ),
        );
        assert!(!ResidencySources::new(&compat, DefaultResidency::None, &PUBLIC).is_active());

        // vram_bytes alone is a source.
        let vram = RoutingConfig {
            vram_bytes: Some(24 << 30),
            ..RoutingConfig::default()
        };
        assert!(ResidencySources::new(&vram, DefaultResidency::None, &PUBLIC).is_active());
    }

    /// Lemonade holds one LLM at a time and reports its own residency
    /// (`/v1/health` + `/v1/models`), same as Ollama and llama-router.
    #[test]
    fn a_lemonade_endpoint_counts_as_a_residency_source() {
        let mut config = RoutingConfig::default();
        config.endpoints.insert(
            "lemon".into(),
            EndpointConfig::new(
                aivyx_route::EndpointKind::Lemonade,
                Some("http://127.0.0.1:13305/api".into()),
            ),
        );
        assert!(ResidencySources::new(&config, DefaultResidency::None, &PUBLIC).is_active());
    }

    #[tokio::test]
    async fn a_single_model_default_is_marked_resident_without_any_network() {
        let s =
            ResidencySources::new(&RoutingConfig::default(), DefaultResidency::Resident, &PUBLIC);
        let snap = s.poll(&reqwest::Client::new()).await;
        assert!(
            snap.resident_endpoints
                .contains(&EndpointRef::new(DEFAULT_ENDPOINT))
        );
        assert!(snap.models.is_empty());
    }

    #[tokio::test]
    async fn residency_refresh_reports_a_loaded_ollama_model() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let ollama = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/ps"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                r#"{"models":[{"name":"qwen3:8b","model":"qwen3:8b","size":5000000000,"size_vram":5000000000}]}"#,
                "application/json",
            ))
            .mount(&ollama)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/tags"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                r#"{"models":[{"name":"qwen3:8b","size":5000000000},{"name":"phi4:14b","size":9000000000}]}"#,
                "application/json",
            ))
            .mount(&ollama)
            .await;

        let mut s = settings_with("[routing]\nenabled = true\ndiscover = false\n");
        s.routing.endpoints.insert(
            "ollama".into(),
            EndpointConfig::new(
                aivyx_route::EndpointKind::Ollama,
                Some(ollama.uri()),
            ),
        );
        let llm: Arc<dyn LlmBackend> = Arc::new(aivyx_llm::OpenAiCompatBackend::new(
            s.backend.base_url.clone(),
            s.backend.model.clone(),
            None,
        ).unwrap());
        let router = wrap_with_routing(&s, llm).await.unwrap().router;
        let router = router.expect("routing is on");

        let target = key("ollama", "qwen3:8b");
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        let mut loaded = None;
        while std::time::Instant::now() < deadline {
            loaded = router.residency().models.get(&target).copied();
            if loaded.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            matches!(loaded, Some(aivyx_route::ModelResidency::Loaded { .. })),
            "{loaded:?}"
        );
    }
}

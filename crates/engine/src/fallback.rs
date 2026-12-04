//! Profile-owned fallback routes for the active chat turn.

use crate::{
    Config, ProviderKind,
    cliproxyapi::{ImportedSelection, Wire, root, valid_group, validate_url},
    inference::InferenceTarget,
    models::GenerationOptions,
    provider::{Provider, retry_until},
};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    path::Path,
    sync::{Arc, LazyLock, Mutex},
    time::Instant,
};

static COOLDOWNS: LazyLock<Mutex<HashMap<[u8; 32], Instant>>> = LazyLock::new(Default::default);

pub(crate) fn cooling(route: &[u8; 32]) -> bool {
    COOLDOWNS
        .lock()
        .expect("provider cooldowns")
        .get(route)
        .is_some_and(|deadline| *deadline > Instant::now())
}

pub(crate) fn note_failure(provider: &Provider, error: &anyhow::Error) {
    let Some(until) = retry_until(error) else {
        return;
    };
    let now = Instant::now();
    if until <= now {
        return;
    }
    let mut entries = COOLDOWNS.lock().expect("provider cooldowns");
    entries.retain(|_, deadline| *deadline > now);
    let entry = entries.entry(provider.route_identity()).or_insert(until);
    *entry = (*entry).max(until);
    if entries.len() > 64
        && let Some(oldest) = entries
            .iter()
            .min_by_key(|(_, until)| *until)
            .map(|(key, _)| *key)
    {
        entries.remove(&oldest);
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FallbackProvider {
    /// "chat", "endpoint:<saved id>", or "account:<managed account id>".
    pub provider: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_group: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_mode: Option<Wire>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
}

#[derive(Default)]
pub struct ImportedFallbacks {
    pub primary: Option<Vec<FallbackProvider>>,
    pub delegation: Option<Vec<FallbackProvider>>,
}

pub(crate) fn routes(
    profile: &Path, native: &crate::settings::ProfileSettings, delegated: bool,
) -> Vec<FallbackProvider> {
    if delegated && let Some(routes) = &native.delegation_fallback_providers {
        return routes.clone();
    }
    if !delegated && let Some(routes) = &native.fallback_providers {
        return routes.clone();
    }
    let imported = crate::models::cliproxyapi_fallbacks(profile);
    if delegated && let Some(routes) = imported.delegation {
        return routes;
    }
    native.fallback_providers.clone().or(imported.primary).unwrap_or_default()
}

pub(crate) fn validate(routes: &[FallbackProvider]) -> Result<()> {
    ensure!(routes.len() <= 8, "Set up to eight provider fallbacks");
    let mut seen = HashSet::new();
    for route in routes {
        InferenceTarget::parse(&route.provider)?;
        ensure!(
            !route.model.trim().is_empty()
                && route.model.len() <= 256
                && !route.model.chars().any(char::is_control),
            "Enter a model ID for each fallback"
        );
        ensure!(
            route.provider_group.as_deref().is_none_or(valid_group),
            "Invalid fallback provider group"
        );
        if let Some(url) = &route.base_url {
            validate_url(url)?;
        }
        ensure!(seen.insert(route), "Remove duplicate provider fallbacks");
    }
    Ok(())
}

fn configure_selection(config: &mut Config, group: Option<String>, base_url: Option<String>) -> Result<()> {
    let mut settings = config.cliproxyapi.as_deref().cloned().unwrap_or_default();
    if let Some(profile) = &settings.imported
        && let Some(base) = &profile.source_base
    {
        config.base_url.clone_from(base);
    }
    if settings.billing.is_none() && let Some(base) = &base_url {
        config.base_url = root(base)?.to_string();
    }
    if let Some(base_url) = base_url {
        settings.imported.get_or_insert_with(Default::default).selected = Some(ImportedSelection {
            model: Some(config.model.clone()),
            group,
            wire: None,
            base_url: Some(base_url),
        });
    } else if let Some(profile) = &mut settings.imported {
        profile.selected = None;
    }
    config.cliproxyapi = Some(Arc::new(settings));
    Ok(())
}

pub(crate) struct Chain {
    primary: Config,
    options: GenerationOptions,
    remaining: std::vec::IntoIter<FallbackProvider>,
}

impl Chain {
    pub(crate) fn new(
        primary: Config,
        options: GenerationOptions,
        routes: Vec<FallbackProvider>,
    ) -> Self {
        Self {
            primary,
            options,
            remaining: routes.into_iter(),
        }
    }

    pub(crate) fn has_next(&self) -> bool {
        self.remaining.len() != 0
    }

    pub(crate) async fn next(
        &mut self,
        profile: &Path,
        seen: &mut HashSet<[u8; 32]>,
    ) -> Option<Provider> {
        for route in self.remaining.by_ref() {
            let Ok(target) = InferenceTarget::parse(&route.provider) else {
                continue;
            };
            let mut native = matches!(target, InferenceTarget::Chat)
                .then(|| self.options.native_route());
            let saved_native = match &target {
                InferenceTarget::Endpoint(id) => crate::credentials::EndpointStore::open(&profile.join("providers"))
                    .ok().and_then(|store| store.native_route(id).ok().flatten()),
                _ => None,
            };
            native = saved_native.or(native);
            let resolved = if matches!(target, InferenceTarget::Endpoint(_)) && route.provider.starts_with("endpoint:") {
                (|| -> Result<(Config, Option<String>)> {
                    let store = crate::credentials::EndpointStore::open(&profile.join("providers"))?;
                    let (_, mut config, group) = store.model_route(&route.provider)?;
                    config.model.clone_from(&route.model);
                    Ok((config, group))
                })().ok()
            } else {
                target.model_route(profile, Some(&self.primary), Some(&route.model)).ok()
            };
            let Some((mut config, named_group)) = resolved else {
                continue;
            };
            let proxy = config.kind == ProviderKind::CliProxyApi;
            if !proxy && (route.api_mode.is_some() || route.provider_group.is_some() || route.base_url.is_some()) {
                continue;
            }
            let group = route.provider_group.or(named_group);
            if proxy && configure_selection(&mut config, group.clone(), route.base_url).is_err() {
                continue;
            }
            let mut options = GenerationOptions {
                provider_group: group,
                max_output_tokens: self.options.max_output_tokens,
                reasoning_effort: proxy
                    .then(|| self.options.reasoning_effort.clone())
                    .flatten(),
                session_id: self.options.session_id.clone(),
                ..Default::default()
            };
            if !proxy && let Some(native) = &native {
                options.fill_native_route(native);
            }
            let Ok(resolved) = Provider::resolve_config(config.clone()).await else {
                continue;
            };
            let Ok(provider) = Provider::new_with_options(resolved, options) else {
                continue;
            };
            let Ok(provider) = provider.with_model_route().await else {
                continue;
            };
            let Ok(provider) = provider.override_wire(route.api_mode) else {
                continue;
            };
            let provider = provider.renewing(&config);
            let identity = provider.route_identity();
            if !cooling(&identity) && seen.insert(identity) {
                return Some(provider);
            }
        }
        None
    }
}

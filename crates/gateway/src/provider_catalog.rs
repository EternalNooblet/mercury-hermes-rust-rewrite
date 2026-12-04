//! Scoped endpoint choices used by the native model picker and session authority.
use super::{Config, RpcError, Shared, provider_label};
use anyhow::{Context, Result, ensure};
use hermes_engine::{ProviderKind, cliproxyapi::{CliproxyApiOptions, ImportedProfile}, credentials::EndpointStore, models};
use serde::{Deserialize, Serialize};
use std::{fs, io::Read, path::Path, sync::Arc};

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct ModelEndpoint {
    /// An absent ID binds the selection to the gateway's configured provider.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    scope: [u8; 32],
}

pub(super) const PROVIDER_CHANGED: &str = "The selected provider changed. Select it again.";

fn scope(config: &Config) -> Option<[u8; 32]> {
    let root = models::cliproxyapi_endpoint_key(config)?;
    let credentials = models::cliproxyapi_scope(config)?;
    let mut digest = ring::digest::Context::new(&ring::digest::SHA256);
    digest.update(root.as_bytes());
    digest.update(&credentials);
    digest.finish().as_ref().try_into().ok()
}

impl ModelEndpoint {
    pub(super) fn new(id: Option<String>, config: &Config) -> Result<Self> {
        let scope = scope(config).context("Invalid CLIProxyAPI endpoint")?;
        Ok(Self { id, scope })
    }

    pub(super) fn load(&self, home: &Path, current: &Config) -> Result<Config> {
        let config = match &self.id {
            Some(id) => EndpointStore::open(&home.join("providers"))?.config(id)?,
            None => current.clone(),
        };
        ensure!(scope(&config) == Some(self.scope), "{PROVIDER_CHANGED}");
        Ok(config)
    }
}

pub(super) fn changed_provider(model: String) -> Config {
    let mut settings = CliproxyApiOptions::default();
    settings.imported = Some(ImportedProfile {
        error: Some(PROVIDER_CHANGED.into()),
        ..Default::default()
    });
    Config {
        kind: ProviderKind::CliProxyApi,
        model,
        cliproxyapi: Some(Arc::new(settings)),
        ..Default::default()
    }
}

pub(super) struct Entry {
    pub id: String,
    pub name: String,
    pub config: Config,
}

pub(super) fn entries(home: &Path) -> Result<Vec<Entry>> {
    let vault = EndpointStore::open(&home.join("providers"))?;
    Ok(vault
        .list()?
        .into_iter()
        .filter(|profile| profile.kind == ProviderKind::CliProxyApi)
        .filter(|profile| !matches!(profile.id.as_str(), "current" | "cpa-current"))
        .filter_map(|profile| {
            let config = vault.config(&profile.id).ok()?;
            Some(Entry {
                id: profile.id,
                name: profile.name,
                config,
            })
        })
        .collect())
}

pub(super) struct Selection {
    pub endpoint: Option<ModelEndpoint>,
    pub group: Option<String>,
    pub config: Config,
}

#[derive(Serialize, Deserialize)]
struct DefaultModel {
    endpoint: Option<ModelEndpoint>,
    scope: [u8; 32],
    model: String,
    group: Option<String>,
}

impl Shared {
    pub(super) fn profile_model(&self) -> Selection {
        let provider = self.provider();
        let file = self.library.root().join("default-cpa-model.json");
        let saved: Option<DefaultModel> = fs::File::open(file)
            .ok()
            .and_then(|file| serde_json::from_reader(file.take(4096)).ok());
        if let Some(saved) = saved {
            let config = match &saved.endpoint {
                Some(endpoint) => endpoint.load(self.library.root(), &provider).ok(),
                None => Some(provider.clone()),
            };
            if let Some(mut config) = config
                && scope(&config) == Some(saved.scope)
            {
                config.model = saved.model;
                return Selection {
                    endpoint: saved.endpoint,
                    group: saved.group,
                    config,
                };
            }
            return Selection {
                endpoint: saved.endpoint,
                group: saved.group,
                config: changed_provider(saved.model),
            };
        }
        let mut route = Selection {
            endpoint: None,
            group: None,
            config: provider,
        };
        if route.config.kind == ProviderKind::CliProxyApi
            && let Some(entry) = models::configured_cliproxyapi(self.library.root())
                .into_iter()
                .find(|entry| entry.preferred && scope(&entry.config) == scope(&route.config))
        {
            route.group = entry.default_group;
            route.endpoint = ModelEndpoint::new(Some(entry.id), &route.config).ok();
        }
        route
    }

    pub(super) fn save_profile_model(&self, route: Selection) -> Result<()> {
        use std::io::Write;
        let saved = DefaultModel {
            scope: scope(&route.config)
                .context("Select a CLIProxyAPI model as the profile default")?,
            endpoint: route.endpoint,
            model: route.config.model,
            group: route.group,
        };
        let root = self.library.root();
        let mut file = tempfile::NamedTempFile::new_in(root)?;
        serde_json::to_writer_pretty(&mut file, &saved)?;
        file.write_all(b"\n")?;
        file.as_file().sync_all()?;
        file.persist(root.join("default-cpa-model.json"))?;
        Ok(())
    }

    pub(super) fn select_model_provider(
        &self,
        name: &str,
        allow_saved: bool,
    ) -> Result<Selection, RpcError> {
        let mut current = self.profile_model();
        if name.is_empty()
            || matches!(name, "current" | "cpa-current")
            || name == provider_label(&current.config)
        {
            return Ok(current);
        }
        if let Some(group) = name.strip_prefix("cpa-current-")
            && current.config.kind == ProviderKind::CliProxyApi
            && hermes_engine::cliproxyapi::valid_group(group)
        {
            current.group = Some(group.into());
            return Ok(current);
        }
        if !allow_saved {
            return Err(RpcError::new(
                4403,
                "permission_denied",
                "Saved providers require the private profile client",
            ));
        }
        let store = EndpointStore::open(&self.library.root().join("providers"))
            .map_err(RpcError::internal)?;
        let (id, config, group) = store.model_route(name).map_err(|error| {
            RpcError::unsupported(&error.to_string())
        })?;
        if config.kind != ProviderKind::CliProxyApi {
            return Err(RpcError::unsupported(
                "This saved endpoint has no native provider selection",
            ));
        }
        Ok(Selection {
            endpoint: Some(ModelEndpoint::new(Some(id), &config).map_err(RpcError::internal)?),
            group,
            config,
        })
    }
}

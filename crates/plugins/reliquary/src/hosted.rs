//! Execute Reliquary Switchboard routes through Hermes' authenticated inference.

use super::switchboard::general_decision_route;
use anyhow::{Context, Result};
use hermes_engine::{
    inference::{CompletionInference, EmbeddingInference, InferenceTarget, ProviderRoute, StructuredTool},
};
use reliquary_memory::{
    ConfiguredRuntime, ConfiguredRuntimeError, EmbeddingEndpoint, EmbeddingEndpointError,
    EmbeddingNormalization, GeneralEndpoint, GeneralEndpointError, GeneralTool, HostedModelRoute,
    HostedSwitchboardConfig, ModelSlot, SwitchboardEmbeddingMode,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{BTreeMap, btree_map::Entry},
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::runtime::Handle;

/// Persist the non-secret identity of the selected embedding space.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct EmbeddingIdentity {
    pub(super) provider: String,
    model: String,
    dimensions: u32,
    input_type_handling: String,
    normalization: String,
}

// Reliquary invokes these endpoints from its workers or Hermes' blocking pool.
struct Completion {
    inference: CompletionInference,
    executor: Handle,
}

impl GeneralEndpoint for Completion {
    fn model(&self) -> &str {
        &self.inference.route().model
    }

    fn complete_json(
        &self,
        system: &str,
        user: &str,
        name: &str,
        schema: &Value,
    ) -> Result<Value, GeneralEndpointError> {
        self.executor
            .block_on(self.inference.complete_json(system, user, name, schema))
            .map_err(|_| {
                GeneralEndpointError::Failure("Hermes structured completion failed".into())
            })
    }
    fn complete_json_with_tool(
        &self,
        system: &str,
        user: &str,
        name: &str,
        schema: &Value,
        tool: GeneralTool<'_>,
        run: &mut dyn FnMut(Value) -> Result<Value, GeneralEndpointError>,
    ) -> Result<Value, GeneralEndpointError> {
        let tool = StructuredTool {
            name: tool.name,
            schema: tool.schema,
            max_results: tool.max_results,
            max_input_bytes: tool.max_input_bytes,
        };
        self.executor
            .block_on(self.inference.complete_json_with_tool(
                system,
                user,
                name,
                schema,
                tool,
                &mut |arguments| Ok(run(arguments)?),
            ))
            .map_err(|_| {
                GeneralEndpointError::Failure("Hermes structured tool completion failed".into())
            })
    }
}

pub(super) struct GeneralDecisionCompletion {
    home: PathBuf,
    route: HostedModelRoute,
    endpoint: Arc<Completion>,
}

impl GeneralDecisionCompletion {
    pub(super) fn is_current(&self) -> bool {
        general_decision_route(&self.home).is_ok_and(|saved| saved.as_ref() == Some(&self.route))
            && self
                .route
                .endpoint
                .strip_prefix("endpoint:")
                .is_none_or(|id| {
                    self.endpoint
                        .inference
                        .matches_saved_endpoint(&self.home, id, self.route.model.as_deref())
                        .unwrap_or(false)
                })
    }

    fn check_route(&self) -> Result<(), GeneralEndpointError> {
        if self.is_current() {
            return Ok(());
        }
        Err(GeneralEndpointError::Failure(
            "The saved General Decision route changed".into(),
        ))
    }
}

impl GeneralEndpoint for GeneralDecisionCompletion {
    fn model(&self) -> &str {
        self.endpoint.model()
    }

    fn complete_json(
        &self,
        system: &str,
        user: &str,
        name: &str,
        schema: &Value,
    ) -> Result<Value, GeneralEndpointError> {
        self.check_route()?;
        let result = self.endpoint.complete_json(system, user, name, schema)?;
        self.check_route()?;
        Ok(result)
    }
}

struct Embedding {
    inference: EmbeddingInference,
    executor: Handle,
    normalization: EmbeddingNormalization,
}

impl EmbeddingEndpoint for Embedding {
    fn model(&self) -> Option<&str> {
        Some(&self.inference.route().model)
    }

    fn dimensions(&self) -> u32 {
        self.inference.dimensions()
    }

    fn normalization(&self) -> EmbeddingNormalization {
        self.normalization
    }

    fn supports_bounded_embedding(&self) -> bool {
        true
    }

    fn embed(
        &self,
        mode: SwitchboardEmbeddingMode,
        inputs: &[String],
    ) -> Result<Vec<Vec<f32>>, EmbeddingEndpointError> {
        self.embed_bounded(mode, inputs, usize::MAX)
    }

    fn embed_bounded(
        &self,
        _: SwitchboardEmbeddingMode,
        inputs: &[String],
        max: usize,
    ) -> Result<Vec<Vec<f32>>, EmbeddingEndpointError> {
        let mut vectors = self
            .executor
            .block_on(self.inference.embed(inputs, max))
            .map_err(|_| {
                EmbeddingEndpointError::Failure("Hermes embedding request failed".into())
            })?;
        if self.normalization == EmbeddingNormalization::L2 {
            for vector in &mut vectors {
                let norm = vector
                    .iter()
                    .map(|value| f64::from(*value).powi(2))
                    .sum::<f64>()
                    .sqrt();
                if !norm.is_finite() || norm == 0.0 {
                    return Err(EmbeddingEndpointError::InvalidResponse(
                        "zero or non-finite embedding",
                    ));
                }
                for value in vector {
                    *value = (f64::from(*value) / norm) as f32;
                }
            }
        }
        Ok(vectors)
    }
}

pub(super) struct HostedRuntime {
    pub(super) runtime: ConfiguredRuntime,
    pub(super) embedding: EmbeddingIdentity,
    pub(super) decision: Option<Arc<GeneralDecisionCompletion>>,
}

pub(super) fn from_switchboard(
    home: &Path,
    chat: &ProviderRoute,
    config: &HostedSwitchboardConfig,
) -> Result<Option<HostedRuntime>> {
    let Some(route) = config.model(ModelSlot::Embedding) else {
        return Ok(None);
    };
    let settings = route
        .embedding
        .as_ref()
        .context("Missing Switchboard embedding settings")?;
    let executor = Handle::try_current().context("Hermes inference runtime is unavailable")?;
    let target = InferenceTarget::parse(&route.endpoint)?;
    let inference = executor.block_on(EmbeddingInference::open(
        home,
        &target,
        route.model.as_deref(),
        settings.dimensions,
    ))?;
    let resolved = inference.route();
    let metadata = EmbeddingIdentity {
        provider: resolved.provider.clone(),
        model: resolved.model.clone(),
        dimensions: inference.dimensions(),
        normalization: match settings.normalization {
            EmbeddingNormalization::None => "none",
            EmbeddingNormalization::L2 => "l2",
        }
        .into(),
        input_type_handling: "shared".into(),
    };
    let embedding = Arc::new(Embedding {
        inference,
        executor: executor.clone(),
        normalization: settings.normalization,
    });
    let mut completions = BTreeMap::new();
    for slot in ModelSlot::ALL {
        if slot == ModelSlot::Embedding {
            continue;
        }
        let Some(route) = config.model(slot) else {
            continue;
        };
        let key = (&route.endpoint, &route.model, &route.reasoning_effort);
        if let Entry::Vacant(binding) = completions.entry(key) {
            let target = InferenceTarget::parse(&route.endpoint)
                .with_context(|| format!("Invalid Hermes selection for {}", slot.object_key()))?;
            let inference = executor
                .block_on(CompletionInference::open_route(
                    home,
                    chat,
                    &target,
                    route.model.as_deref(),
                    route.reasoning_effort.as_deref(),
                ))
                .with_context(|| {
                    format!(
                        "Could not resolve Hermes inference for {}",
                        slot.object_key()
                    )
                })?;
            binding.insert(Arc::new(Completion {
                inference,
                executor: executor.clone(),
            }));
        }
    }
    let mut decision = None;
    let runtime = ConfiguredRuntime::hosted_switchboard(
        config,
        |slot, route| {
            let endpoint = completions
                .get(&(&route.endpoint, &route.model, &route.reasoning_effort))
                .cloned()
                .ok_or(ConfiguredRuntimeError::Setup {
                    route: slot.object_key(),
                })?;
            let provider = endpoint.inference.route().provider.clone();
            let endpoint: Arc<dyn GeneralEndpoint> = if slot == ModelSlot::GeneralDecision {
                let bound = Arc::new(GeneralDecisionCompletion {
                    home: home.to_owned(),
                    route: route.clone(),
                    endpoint,
                });
                decision = Some(bound.clone());
                bound
            } else {
                endpoint
            };
            Ok((provider, endpoint))
        },
        |_, _| Ok((metadata.provider.clone(), embedding.clone())),
    )?;
    Ok(Some(HostedRuntime {
        runtime,
        embedding: metadata,
        decision,
    }))
}

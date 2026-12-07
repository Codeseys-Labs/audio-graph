//! Explicit named routes; no availability or fallback walker.
use audio_graph_provider_contract::embeddings::{DistanceMetric, diagnostic};
use audio_graph_provider_contract::*;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmbeddingRouteKind {
    OllamaLoopback,
    VllmLoopback,
    OpenAiCompatible,
}

impl EmbeddingRouteKind {
    pub const fn egress(self) -> EgressBoundary {
        match self {
            Self::OllamaLoopback | Self::VllmLoopback => EgressBoundary::LoopbackEndpoint,
            Self::OpenAiCompatible => EgressBoundary::Cloud,
        }
    }
}

#[derive(Debug)]
pub struct EmbeddingRoute {
    pub id: RouteId,
    pub provider_id: ProviderId,
    pub kind: EmbeddingRouteKind,
}

pub const EMBEDDING_ROUTES: &[EmbeddingRoute] = &[
    EmbeddingRoute {
        id: RouteId("route.embedding.ollama_loopback"),
        provider_id: ProviderId("embedding.ollama_loopback"),
        kind: EmbeddingRouteKind::OllamaLoopback,
    },
    EmbeddingRoute {
        id: RouteId("route.embedding.vllm_loopback"),
        provider_id: ProviderId("embedding.vllm_loopback"),
        kind: EmbeddingRouteKind::VllmLoopback,
    },
    EmbeddingRoute {
        id: RouteId("route.embedding.openai_compatible"),
        provider_id: ProviderId("embedding.openai_compatible"),
        kind: EmbeddingRouteKind::OpenAiCompatible,
    },
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmbeddingScope {
    Session,
    UserWorld,
}

/// Internal opt-in route admission. No product caller or IPC surface exists;
/// product enablement must additionally pass ADR-0033 before wiring one.
#[derive(Debug)]
pub struct ResolvedEmbeddingRoute {
    route: &'static EmbeddingRoute,
    privacy: PrivacyMode,
}

pub fn resolve_route(
    id: &str,
    scope: EmbeddingScope,
    privacy: PrivacyMode,
    endpoint_opt_in: bool,
) -> Result<ResolvedEmbeddingRoute, RuntimeDiagnostic> {
    let route = EMBEDDING_ROUTES
        .iter()
        .find(|route| route.id.0 == id)
        .ok_or_else(|| diagnostic(RuntimeErrorCode::Unsupported, RuntimeTransport::Http))?;
    let egress = route.kind.egress();
    if !endpoint_opt_in
        || (scope == EmbeddingScope::UserWorld && egress != EgressBoundary::LocalInProcess)
        || !matches!(privacy, PrivacyMode::ByokCloud | PrivacyMode::LocalOnly)
        || (egress == EgressBoundary::Cloud && privacy != PrivacyMode::ByokCloud)
    {
        return Err(diagnostic(
            RuntimeErrorCode::PolicyBlocked,
            RuntimeTransport::Http,
        ));
    }
    Ok(ResolvedEmbeddingRoute { route, privacy })
}

impl ResolvedEmbeddingRoute {
    pub fn route(&self) -> &'static EmbeddingRoute {
        self.route
    }

    pub fn authorize(
        &self,
        policy: ProviderContentEgressPolicy,
        data_classes: Vec<DataClass>,
    ) -> Result<AuthorizedDispatch, RuntimeDiagnostic> {
        authorize_dispatch(DispatchAdmission {
            route_id: self.route.id,
            provider_id: self.route.provider_id,
            egress: self.route.kind.egress(),
            route_enabled: true,
            privacy_mode: self.privacy,
            egress_policy: policy,
            operation: RuntimeOperation::EmbeddingGeneration,
            transport: RuntimeTransport::Http,
            data_classes,
        })
    }
}

/// Identity of a rebuildable vector space (ADR-0029). A caller without a
/// verified model pin cannot construct a meaningful persistent index key.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct EmbeddingIndexKey {
    pub route_id: String,
    pub model_pin_digest: String,
    pub dimensions: usize,
    pub metric: DistanceMetric,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider_registry::{ProviderDataBoundary, ProviderStage, descriptor_by_id};
    use std::collections::HashSet;

    #[test]
    fn named_routes_are_deferred_and_user_world_rejects_every_network_route() {
        let mut names = HashSet::new();
        for route in EMBEDDING_ROUTES {
            assert!(names.insert(route.id));
            let descriptor = descriptor_by_id(route.provider_id.0);
            assert_eq!(descriptor.stage, ProviderStage::Embeddings);
            assert_eq!(
                descriptor.privacy.data_boundary,
                ProviderDataBoundary::UserConfiguredEndpoint
            );
            assert!(!descriptor.ui_selectable);
            assert!(
                resolve_route(
                    route.id.0,
                    EmbeddingScope::UserWorld,
                    PrivacyMode::ByokCloud,
                    true
                )
                .is_err()
            );
            assert!(
                resolve_route(
                    route.id.0,
                    EmbeddingScope::Session,
                    PrivacyMode::ByokCloud,
                    false
                )
                .is_err()
            );
            assert!(
                resolve_route(
                    route.id.0,
                    EmbeddingScope::Session,
                    PrivacyMode::CloudDisabledReadinessOnly,
                    true
                )
                .is_err()
            );
            assert!(
                resolve_route(
                    route.id.0,
                    EmbeddingScope::Session,
                    PrivacyMode::ByokCloud,
                    true
                )
                .is_ok()
            );
            assert_eq!(
                resolve_route(
                    route.id.0,
                    EmbeddingScope::Session,
                    PrivacyMode::LocalOnly,
                    true
                )
                .is_ok(),
                route.kind.egress() == EgressBoundary::LoopbackEndpoint
            );
        }
        assert!(
            resolve_route(
                "unknown",
                EmbeddingScope::Session,
                PrivacyMode::ByokCloud,
                true
            )
            .is_err()
        );
    }

    #[test]
    fn every_vector_space_axis_changes_the_index_key() {
        let base = EmbeddingIndexKey {
            route_id: "route.embedding.ollama_loopback".into(),
            model_pin_digest: "pin-a".into(),
            dimensions: 768,
            metric: DistanceMetric::Cosine,
        };
        let variations = [
            EmbeddingIndexKey {
                route_id: "route.embedding.vllm_loopback".into(),
                ..base.clone()
            },
            EmbeddingIndexKey {
                model_pin_digest: "pin-b".into(),
                ..base.clone()
            },
            EmbeddingIndexKey {
                dimensions: 384,
                ..base.clone()
            },
            EmbeddingIndexKey {
                metric: DistanceMetric::DotProduct,
                ..base.clone()
            },
        ];
        let keys: HashSet<_> = std::iter::once(base).chain(variations).collect();
        assert_eq!(keys.len(), 5);
    }
}

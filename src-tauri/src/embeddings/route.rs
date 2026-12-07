//! Explicit named routes; no availability or fallback walker.
use audio_graph_provider_contract::embeddings::{DistanceMetric, diagnostic};
use audio_graph_provider_contract::*;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmbeddingRouteKind {
    LocalOnnx,
    OllamaLoopback,
    VllmLoopback,
    OpenAiCompatible,
}

impl EmbeddingRouteKind {
    pub const fn transport(self) -> RuntimeTransport {
        match self {
            Self::LocalOnnx => RuntimeTransport::Native,
            _ => RuntimeTransport::Http,
        }
    }
    pub const fn egress(self) -> EgressBoundary {
        match self {
            Self::LocalOnnx => EgressBoundary::LocalInProcess,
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
        id: RouteId("route.embedding.local_onnx"),
        provider_id: ProviderId("embedding.local_onnx"),
        kind: EmbeddingRouteKind::LocalOnnx,
    },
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
///
/// A resolved route is a name that passed admission once. It holds no privacy
/// mode and no scope: both are checked again on every dispatch, in
/// [`ResolvedEmbeddingRoute::authorize`].
#[derive(Debug)]
pub struct ResolvedEmbeddingRoute {
    route: &'static EmbeddingRoute,
}

/// Whether `route` may carry content of `scope` while the session is in
/// `privacy` mode. User World content never leaves the process, a network
/// route needs a mode that sends content at all, and a cloud route needs
/// BYOK cloud.
fn admits(route: &EmbeddingRoute, scope: EmbeddingScope, privacy: PrivacyMode) -> bool {
    let egress = route.kind.egress();
    if egress == EgressBoundary::LocalInProcess {
        // Disabling cloud transfers does not disable in-process inference.
        // OrgSync is a separate promotion stage, not an embedding route.
        return privacy != PrivacyMode::OrgSync;
    }
    scope != EmbeddingScope::UserWorld
        && matches!(privacy, PrivacyMode::ByokCloud | PrivacyMode::LocalOnly)
        && (egress != EgressBoundary::Cloud || privacy == PrivacyMode::ByokCloud)
}

/// Admit the named route for `scope` content in `privacy` mode.
///
/// `endpoint_opt_in` is the caller's explicit choice of this route. Every
/// route needs it, the in-process one included: that route has no endpoint,
/// but it is not a default either, and nothing embeds content until a caller
/// has asked for it by name.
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
    if !endpoint_opt_in || !admits(route, scope, privacy) {
        return Err(diagnostic(
            RuntimeErrorCode::PolicyBlocked,
            route.kind.transport(),
        ));
    }
    Ok(ResolvedEmbeddingRoute { route })
}

impl ResolvedEmbeddingRoute {
    pub fn route(&self) -> &'static EmbeddingRoute {
        self.route
    }

    /// Mint the proof for one dispatch of `scope` content under `policy`.
    ///
    /// A provider outlives the moment its route was resolved: the session can
    /// switch to Local-Only afterwards, and the same provider can be handed
    /// User World content. So nothing is remembered from resolution. The mode
    /// is the one behind the policy of this dispatch, read the way the LLM
    /// mint reads it, and the scope rule is applied again.
    pub fn authorize(
        &self,
        scope: EmbeddingScope,
        policy: ProviderContentEgressPolicy,
        data_classes: Vec<DataClass>,
    ) -> Result<AuthorizedDispatch, RuntimeDiagnostic> {
        let privacy = crate::llm::provider::contract_privacy_mode(policy);
        if !admits(self.route, scope, privacy) {
            return Err(diagnostic(
                RuntimeErrorCode::PolicyBlocked,
                self.route.kind.transport(),
            ));
        }
        authorize_dispatch(DispatchAdmission {
            route_id: self.route.id,
            provider_id: self.route.provider_id,
            egress: self.route.kind.egress(),
            route_enabled: true,
            privacy_mode: privacy,
            egress_policy: policy,
            operation: RuntimeOperation::EmbeddingGeneration,
            transport: self.route.kind.transport(),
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
        let user_world: Vec<_> = EMBEDDING_ROUTES
            .iter()
            .filter(|route| admits(route, EmbeddingScope::UserWorld, PrivacyMode::LocalOnly))
            .map(|route| route.id.0)
            .collect();
        assert_eq!(user_world, ["route.embedding.local_onnx"]);
        for route in EMBEDDING_ROUTES {
            let local = route.kind.egress() == EgressBoundary::LocalInProcess;
            assert!(names.insert(route.id));
            let descriptor = descriptor_by_id(route.provider_id.0);
            assert_eq!(descriptor.stage, ProviderStage::Embeddings);
            assert_eq!(
                descriptor.privacy.data_boundary,
                if local {
                    ProviderDataBoundary::LocalOnly
                } else {
                    ProviderDataBoundary::UserConfiguredEndpoint
                }
            );
            assert!(!descriptor.ui_selectable);
            assert_eq!(
                resolve_route(
                    route.id.0,
                    EmbeddingScope::UserWorld,
                    PrivacyMode::ByokCloud,
                    true
                )
                .is_ok(),
                local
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
            assert_eq!(
                resolve_route(
                    route.id.0,
                    EmbeddingScope::Session,
                    PrivacyMode::CloudDisabledReadinessOnly,
                    true
                )
                .is_ok(),
                local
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
                route.kind.egress() != EgressBoundary::Cloud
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
    fn the_in_process_route_also_needs_the_explicit_opt_in() {
        let resolve = |opt_in| {
            resolve_route(
                "route.embedding.local_onnx",
                EmbeddingScope::UserWorld,
                PrivacyMode::LocalOnly,
                opt_in,
            )
        };
        let RuntimeDiagnostic::Runtime(refused) = resolve(false).unwrap_err() else {
            panic!("expected a runtime diagnostic")
        };
        assert_eq!(refused.code, RuntimeErrorCode::PolicyBlocked);
        assert!(resolve(true).is_ok());
    }

    #[test]
    fn a_dispatch_is_admitted_on_the_mode_and_scope_it_has_now() {
        let classes = || vec![DataClass::TranscriptText];
        for route in EMBEDDING_ROUTES {
            // Resolved while the session was BYOK cloud, for session content.
            let resolved = resolve_route(
                route.id.0,
                EmbeddingScope::Session,
                PrivacyMode::ByokCloud,
                true,
            )
            .unwrap();
            let cloud = route.kind.egress() == EgressBoundary::Cloud;
            assert!(
                resolved
                    .authorize(
                        EmbeddingScope::Session,
                        ProviderContentEgressPolicy::allow("byok_cloud"),
                        classes(),
                    )
                    .is_ok()
            );
            // The session has since switched to Local-Only: a loopback route
            // still carries content, a cloud route no longer does.
            assert_eq!(
                resolved
                    .authorize(
                        EmbeddingScope::Session,
                        ProviderContentEgressPolicy::allow("local_only"),
                        classes(),
                    )
                    .is_ok(),
                !cloud,
                "{}",
                route.id.0
            );
            // Readiness-only prevents network content, not native computation.
            // OrgSync is a different stage and remains denied.
            for mode in ["cloud_disabled_readiness_only", "org_sync"] {
                assert_eq!(
                    resolved
                        .authorize(
                            EmbeddingScope::Session,
                            ProviderContentEgressPolicy::allow(mode),
                            classes(),
                        )
                        .is_ok(),
                    mode == "cloud_disabled_readiness_only"
                        && route.kind.egress() == EgressBoundary::LocalInProcess,
                    "{} under {mode}",
                    route.id.0
                );
            }
            // User World content is refused on every network route, whatever
            // scope the route was resolved for.
            assert_eq!(
                resolved
                    .authorize(
                        EmbeddingScope::UserWorld,
                        ProviderContentEgressPolicy::allow("byok_cloud"),
                        classes(),
                    )
                    .is_ok(),
                route.kind.egress() == EgressBoundary::LocalInProcess
            );
            if route.kind.egress() == EgressBoundary::LocalInProcess {
                let auth = resolved
                    .authorize(
                        EmbeddingScope::UserWorld,
                        ProviderContentEgressPolicy::allow("local_only"),
                        classes(),
                    )
                    .unwrap();
                assert_eq!(auth.transport(), RuntimeTransport::Native);
                assert_eq!(auth.egress(), EgressBoundary::LocalInProcess);
            }
            assert!(
                resolved
                    .authorize(
                        EmbeddingScope::Session,
                        ProviderContentEgressPolicy::block("byok_cloud"),
                        classes(),
                    )
                    .is_err()
            );
        }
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

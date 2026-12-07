#[cfg(feature = "decision-clef")]
pub mod clef;
#[cfg(feature = "decision-d3")]
pub mod d3;
#[cfg(feature = "decision-laya")]
pub mod laya;
#[cfg(any(feature = "decision-d3", feature = "decision-clef"))]
pub mod pyjson;
#[cfg(any(feature = "decision-d3", feature = "decision-clef"))]
pub mod qwen35;

pub use audio_graph_decision_contract::*;
use std::{collections::BTreeMap, path::PathBuf, sync::Arc};

pub const LAYA_ENGLISH: &str = "laya-english";
pub const LAYA_MULTILINGUAL: &str = "laya-multilingual";
pub const LAYA_BUNDLE_FILES: &[&str] = &[
    "laya.onnx",
    "laya.onnx.data",
    "laya_config.json",
    "tokenizer/tokenizer.json",
    "tokenizer/tokenizer_config.json",
];

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ExecutionProvider {
    #[default]
    Cpu,
    Cuda,
    DirectMl,
    CoreMl,
    Metal,
}

impl ExecutionProvider {
    pub fn feature(self) -> Option<&'static str> {
        match self {
            Self::Cpu => None,
            Self::Metal => Some("gpu-metal"),
            Self::Cuda => Some("gpu-cuda"),
            Self::DirectMl => Some("gpu-directml"),
            Self::CoreMl => Some("gpu-coreml"),
        }
    }

    pub fn is_compiled(self) -> bool {
        match self {
            Self::Cpu => true,
            Self::Metal => cfg!(all(feature = "gpu-metal", target_os = "macos")),
            Self::Cuda => cfg!(all(
                feature = "gpu-cuda",
                any(target_os = "windows", target_os = "linux")
            )),
            Self::DirectMl => cfg!(all(feature = "gpu-directml", target_os = "windows")),
            Self::CoreMl => cfg!(all(feature = "gpu-coreml", target_os = "macos")),
        }
    }
}

#[derive(Debug, Clone)]
pub struct EngineConfig {
    /// The existing model manager's get_models_dir(app), never a second cache.
    pub models_dir: PathBuf,
    /// The desktop host resolves each checkpoint separately on mixed-store installs.
    pub resolve_model: fn(&std::path::Path, &str) -> PathBuf,
    pub execution_provider: ExecutionProvider,
    pub cpu_threads: Option<usize>,
    pub allow_large_choice_sets: bool,
}

impl EngineConfig {
    pub fn new(models_dir: PathBuf) -> Self {
        Self {
            models_dir,
            resolve_model: |root, name| root.join(name),
            execution_provider: ExecutionProvider::Cpu,
            cpu_threads: None,
            allow_large_choice_sets: false,
        }
    }
}

pub type EngineConstructor = fn(&EngineConfig) -> Result<Arc<dyn DecisionEngine>, DecisionError>;

pub struct EngineRegistry {
    constructors: BTreeMap<String, EngineConstructor>,
}

impl Default for EngineRegistry {
    fn default() -> Self {
        let mut constructors: BTreeMap<String, EngineConstructor> = BTreeMap::new();
        constructors.insert("laya".into(), construct_laya);
        Self { constructors }
    }
}

impl EngineRegistry {
    /// Returns the previous constructor when replacing a registered engine.
    pub fn register(
        &mut self,
        id: String,
        constructor: EngineConstructor,
    ) -> Option<EngineConstructor> {
        self.constructors.insert(id, constructor)
    }

    pub fn create(
        &self,
        id: &str,
        config: &EngineConfig,
    ) -> Result<Arc<dyn DecisionEngine>, DecisionError> {
        if let Some(constructor) = self.constructors.get(id) {
            return constructor(config);
        }
        let feature = match id {
            "d3-edge" | "d3-lite" | "d3-nano" | "d3-mini" => "decision-d3",
            "clef-flash" => "decision-clef",
            _ => return Err(DecisionError::UnsupportedQuestion),
        };
        Err(DecisionError::EngineUnavailable { feature })
    }
}

fn construct_laya(config: &EngineConfig) -> Result<Arc<dyn DecisionEngine>, DecisionError> {
    #[cfg(feature = "decision-laya")]
    {
        Ok(Arc::new(laya::LayaEngine::load(config)?))
    }
    #[cfg(not(feature = "decision-laya"))]
    {
        let _ = config;
        Err(DecisionError::EngineUnavailable {
            feature: "decision-laya",
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unavailable_engines_name_the_required_feature_without_loading_models() {
        let registry = EngineRegistry::default();
        let config = EngineConfig::new(PathBuf::from("nonexistent-models"));
        for (id, required) in [("d3-nano", "decision-d3"), ("clef-flash", "decision-clef")] {
            assert!(
                matches!(registry.create(id, &config), Err(DecisionError::EngineUnavailable { feature }) if feature == required)
            );
        }
        #[cfg(not(feature = "decision-laya"))]
        assert!(matches!(
            registry.create("laya", &config),
            Err(DecisionError::EngineUnavailable {
                feature: "decision-laya"
            })
        ));
    }
}

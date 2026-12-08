use std::path::Path;

pub const LAYA_ENGLISH: &str = "laya-english";
pub const LAYA_MULTILINGUAL: &str = "laya-multilingual";

pub const LAYA_BUNDLE_FILES: &[&str] = &[
    LayaLayout::Export.graph(),
    "laya.onnx.data",
    LayaLayout::Export.config(),
    "tokenizer/tokenizer.json",
    "tokenizer/tokenizer_config.json",
];
pub const LAYA_MULTILINGUAL_FILES: &[&str] = &[
    LayaLayout::HostedMultilingual.graph(),
    LayaLayout::HostedMultilingual.config(),
    "tokenizer/tokenizer.json",
    "tokenizer/tokenizer_config.json",
];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LayaLayout {
    Export,
    HostedMultilingual,
}

impl LayaLayout {
    /// English uses the export layout. Multilingual prefers the hosted layout when both are complete.
    pub fn detect(checkpoint: &str, directory: &Path) -> Option<Self> {
        let layouts: &[Self] = match checkpoint {
            LAYA_ENGLISH => &[Self::Export],
            LAYA_MULTILINGUAL => &[Self::HostedMultilingual, Self::Export],
            _ => return None,
        };
        layouts.iter().copied().find(|layout| {
            layout.required_files().iter().all(|file| {
                directory
                    .join(file)
                    .metadata()
                    .is_ok_and(|m| m.is_file() && m.len() > 0)
            })
        })
    }

    pub const fn required_files(self) -> &'static [&'static str] {
        match self {
            Self::Export => LAYA_BUNDLE_FILES,
            Self::HostedMultilingual => LAYA_MULTILINGUAL_FILES,
        }
    }

    pub(crate) const fn graph(self) -> &'static str {
        match self {
            Self::Export => "laya.onnx",
            Self::HostedMultilingual => "model-fp32.onnx",
        }
    }

    pub(crate) const fn config(self) -> &'static str {
        match self {
            Self::Export => "laya_config.json",
            Self::HostedMultilingual => "rl_agent_config.json",
        }
    }
}

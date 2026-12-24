//! Coloured provider marks. These are rasterised from the same bundled LobeHub icons used by
//! `provider_data`; the brush-rendered PNGs keep the original multi-colour logos and gradients.
//! See NOTICE for the upstream attribution and licence.

/// `(mark name, PNG bytes)` at 256 × 256 with a transparent background.
pub const PROVIDER_IMAGES: &[(&str, &[u8])] = &[
    ("claude", include_bytes!("../assets/providers/claude.png")),
    ("openrouter", include_bytes!("../assets/providers/openrouter.png")),
    ("gemini", include_bytes!("../assets/providers/gemini.png")),
    ("deepseek", include_bytes!("../assets/providers/deepseek.png")),
    ("qwen", include_bytes!("../assets/providers/qwen.png")),
    ("zhipu", include_bytes!("../assets/providers/zhipu.png")),
    ("minimax", include_bytes!("../assets/providers/minimax.png")),
    ("mistral", include_bytes!("../assets/providers/mistral.png")),
    ("bedrock", include_bytes!("../assets/providers/bedrock.png")),
    ("azure", include_bytes!("../assets/providers/azure.png")),
    ("vertexai", include_bytes!("../assets/providers/vertexai.png")),
];

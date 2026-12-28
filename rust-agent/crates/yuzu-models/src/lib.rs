pub mod agy;
pub mod http_adapters;
pub mod manager;
pub mod tts;
pub mod types;

pub use agy::{find_agy_executable, AgyHeadlessAdapter, AgyLoginSessionManager};
pub use http_adapters::{
    AnthropicAdapter, DeepSeekAdapter, GeminiApiAdapter, OpenAiCompatAdapter, RuleFallbackAdapter,
};
pub use manager::{ActivateResult, ActiveRuntimeSnapshot, ModelRuntimeManager};
pub use tts::{
    sanitize_text_for_speech, select_edge_voice_for_dialect, EdgeFreeTtsProvider, TtsOutput,
    TtsProvider, TtsRequest,
};
pub use types::{ModelAdapter, ModelCapabilities, ModelHealth, ModelRequest, ModelResponse};

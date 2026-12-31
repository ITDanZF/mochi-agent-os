pub mod channel;
pub mod config;
pub mod context;
pub mod humanize;
pub mod ingest;
pub mod persona;
pub mod routing;
pub mod trust;

pub use channel::{
    ActionIntent, ActionReceipt, CanonicalEvent, ChannelCapabilities, ChannelDriver, ChannelId,
    ContentBlock, DriverHealth, DriverStatus, EntityId, ThreadKind, VisibleThreadSummary,
};
pub use config::{
    default_profile_for, default_profiles, mask_secret, AgentConfig, ConfigStore, LlmConfig,
    McpConfig, ModelProfile, MonitorTarget, UiGeometryConfig, PROVIDER_ORDER,
};
pub use context::{
    CompiledPrompt, ContextCompiler, MemorySnapshot, OffloadResult, VoiceCapabilityContext,
};
pub use humanize::{
    compute_bubble_gap_ms, compute_reading_delay_ms, compute_typing_supplement_ms, HumanizeConfig,
    PeerAiAssessment, PeerAiDisposition, PeerAiTracker,
};
pub use persona::{PersonaEngine, QualityGateReport};
pub use routing::{
    append_ai_tag, classify_tier, detect_sensitive_intent, parse_llm_reply_json,
    CrossSessionAction, IncomingTurn, OwnerConfigAction, ReplyPlan, RouteTier,
};
pub use trust::{
    ActionRisk, OwnerZone, PrivilegedTool, SafeTool, ToolExecutionOutput, TrustContext,
    TrustZoneKind, UntrustedData, UntrustedZone,
};

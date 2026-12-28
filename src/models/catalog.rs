//! Single authoritative Catalog, offline RoutePlan resolution, and SessionMeter.

use std::sync::{Arc, Mutex};

use url::Url;

use crate::{
    config::{AppConfig, ProviderConfig, PublicHttpHeaders, QwenRegion, RoleRoute},
    models::{
        AudioFormat, BudgetGuard, CapabilityDeclaration, ModelError, StructuredTools,
        TurnDiscipline, UsageOrigin, VisionInput, brain::Usage,
    },
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum EnginePresetId {
    OpenAi,
    OpenAiCompat,
    Anthropic,
    DeepSeek,
    Cerebras,
    Gemini,
    Qwen,
    Ollama,
    Vllm,
    VllmOmni,
    Sglang,
    SglangOmni,
    Seppia,
    Strata,
    LlamaCpp,
    OpenCodeSystemOne,
    LegacyVlx,
    Dexter,
    Aggregate,
    Custom,
}

impl EnginePresetId {
    pub fn from_kind(kind: &str) -> Self {
        match kind {
            "openai"
            | "openai-responses"
            | "openai-decisions"
            | "openai-transcribe"
            | "openai-transcription"
            | "openai-stt"
            | "openai-grounding" => Self::OpenAi,
            "openai-compat" | "openai-compatible" => Self::OpenAiCompat,
            "anthropic" => Self::Anthropic,
            "deepseek" | "deepseek-chat" => Self::DeepSeek,
            "cerebras" => Self::Cerebras,
            "gemini" | "gemini-live" | "gemini-http" | "gemini-decisions" => Self::Gemini,
            "qwen" | "qwen-omni-realtime" => Self::Qwen,
            "ollama" => Self::Ollama,
            "vllm" => Self::Vllm,
            "vllm-omni" | "vllm-omni-realtime" => Self::VllmOmni,
            "sglang" => Self::Sglang,
            "sglang-omni" | "sglang-omni-realtime" => Self::SglangOmni,
            "seppia" => Self::Seppia,
            "strata" => Self::Strata,
            "llama.cpp" | "llama-cpp" | "llamacpp" => Self::LlamaCpp,
            "opencode" | "opencode-systemone" => Self::OpenCodeSystemOne,
            "vlx" | "os_then_vlx" | "systemone" => Self::LegacyVlx,
            "dexter" | "vla-msgpack" => Self::Dexter,
            "aggregate" => Self::Aggregate,
            _ => Self::Custom,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::OpenAi => "openai",
            Self::OpenAiCompat => "openai-compat",
            Self::Anthropic => "anthropic",
            Self::DeepSeek => "deepseek",
            Self::Cerebras => "cerebras",
            Self::Gemini => "gemini",
            Self::Qwen => "qwen",
            Self::Ollama => "ollama",
            Self::Vllm => "vllm",
            Self::VllmOmni => "vllm-omni",
            Self::Sglang => "sglang",
            Self::SglangOmni => "sglang-omni",
            Self::Seppia => "seppia",
            Self::Strata => "strata",
            Self::LlamaCpp => "llama.cpp",
            Self::OpenCodeSystemOne => "opencode-systemone",
            Self::LegacyVlx => "vlx",
            Self::Dexter => "dexter",
            Self::Aggregate => "aggregate",
            Self::Custom => "custom",
        }
    }

    pub fn is_known_local_engine(self) -> bool {
        matches!(
            self,
            Self::Ollama
                | Self::Vllm
                | Self::VllmOmni
                | Self::Sglang
                | Self::SglangOmni
                | Self::Seppia
                | Self::Strata
                | Self::LlamaCpp
                | Self::LegacyVlx
                | Self::Dexter
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum WireProtocol {
    OpenAiChat,
    OpenAiResponses,
    OpenAiRealtime,
    OpenAiDecisions,
    OpenAiTranscribe,
    AnthropicMessages,
    GeminiHttp,
    GeminiLive,
    GeminiDecisions,
    DashScopeRealtime,
    VllmOmniRealtime,
    SglangOmniRealtime,
    OllamaChat,
    SystemOne,
    LegacyVlx,
    VlaMsgpack,
    Aggregate,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ExchangeKind {
    Bounded,
    Interactive,
}

impl WireProtocol {
    pub fn from_name(name: &str) -> Option<Self> {
        match name.trim() {
            "openai-chat" | "openai-compat" | "openai-compatible" | "openai-grounding"
            | "cloud-verify" => Some(Self::OpenAiChat),
            "openai-responses" | "responses" => Some(Self::OpenAiResponses),
            "openai-realtime" | "realtime" => Some(Self::OpenAiRealtime),
            "openai-decisions" | "decisions" => Some(Self::OpenAiDecisions),
            "openai-transcribe" | "openai-transcription" | "openai-stt" | "whisper" => {
                Some(Self::OpenAiTranscribe)
            }
            "anthropic" | "anthropic-messages" => Some(Self::AnthropicMessages),
            "gemini-http" => Some(Self::GeminiHttp),
            "gemini-live" => Some(Self::GeminiLive),
            "gemini-decisions" => Some(Self::GeminiDecisions),
            "dashscope-realtime" | "qwen-omni-realtime" => Some(Self::DashScopeRealtime),
            "vllm-omni-realtime" => Some(Self::VllmOmniRealtime),
            "sglang-omni-realtime" => Some(Self::SglangOmniRealtime),
            "ollama" | "ollama-chat" => Some(Self::OllamaChat),
            "systemone" => Some(Self::SystemOne),
            "legacy-vlx" | "vlx" | "os_then_vlx" => Some(Self::LegacyVlx),
            "vla-msgpack" | "dexter" => Some(Self::VlaMsgpack),
            "aggregate" => Some(Self::Aggregate),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::OpenAiChat => "openai-chat",
            Self::OpenAiResponses => "openai-responses",
            Self::OpenAiRealtime => "openai-realtime",
            Self::OpenAiDecisions => "openai-decisions",
            Self::OpenAiTranscribe => "openai-transcribe",
            Self::AnthropicMessages => "anthropic-messages",
            Self::GeminiHttp => "gemini-http",
            Self::GeminiLive => "gemini-live",
            Self::GeminiDecisions => "gemini-decisions",
            Self::DashScopeRealtime => "dashscope-realtime",
            Self::VllmOmniRealtime => "vllm-omni-realtime",
            Self::SglangOmniRealtime => "sglang-omni-realtime",
            Self::OllamaChat => "ollama-chat",
            Self::SystemOne => "systemone",
            Self::LegacyVlx => "legacy-vlx",
            Self::VlaMsgpack => "vla-msgpack",
            Self::Aggregate => "aggregate",
        }
    }

    pub fn profile_adapter(self) -> &'static str {
        match self {
            Self::OpenAiChat => "openai-compat",
            Self::OpenAiResponses => "openai-responses",
            Self::OpenAiRealtime => "openai-realtime",
            Self::OpenAiDecisions => "openai-decisions",
            Self::OpenAiTranscribe => "openai-transcribe",
            Self::AnthropicMessages => "anthropic",
            Self::GeminiHttp => "gemini-http",
            Self::GeminiLive => "gemini-live",
            Self::GeminiDecisions => "gemini-decisions",
            Self::DashScopeRealtime => "qwen-omni-realtime",
            Self::VllmOmniRealtime => "vllm-omni-realtime",
            Self::SglangOmniRealtime => "sglang-omni-realtime",
            Self::OllamaChat => "ollama",
            Self::SystemOne => "systemone",
            Self::LegacyVlx => "vlx",
            Self::VlaMsgpack => "vla-msgpack",
            Self::Aggregate => "aggregate",
        }
    }

    pub fn exchange_kind(self) -> ExchangeKind {
        match self {
            Self::OpenAiRealtime
            | Self::GeminiLive
            | Self::DashScopeRealtime
            | Self::VllmOmniRealtime
            | Self::SglangOmniRealtime
            | Self::VlaMsgpack => ExchangeKind::Interactive,
            _ => ExchangeKind::Bounded,
        }
    }

    /// A bounded exchange alone does not imply a supported shell dialect.
    pub fn supports_turn_http_relay(self) -> bool {
        match self {
            Self::OpenAiChat
            | Self::OpenAiResponses
            | Self::AnthropicMessages
            | Self::GeminiHttp => true,
            Self::OpenAiRealtime
            | Self::GeminiLive
            | Self::DashScopeRealtime
            | Self::VllmOmniRealtime
            | Self::SglangOmniRealtime
            | Self::Aggregate
            | Self::OllamaChat
            | Self::OpenAiDecisions
            | Self::OpenAiTranscribe
            | Self::GeminiDecisions
            | Self::SystemOne
            | Self::LegacyVlx
            | Self::VlaMsgpack => false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DisclosureTier {
    Local,
    Cloud,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CapabilityRole {
    Speech,
    Brain,
    Decide,
    Motor,
    Verify,
}

impl CapabilityRole {
    pub fn from_name(role: &str) -> Option<Self> {
        match role {
            "speech" => Some(Self::Speech),
            "brain" => Some(Self::Brain),
            "decide" => Some(Self::Decide),
            "motor" => Some(Self::Motor),
            "verify" => Some(Self::Verify),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Speech => "speech",
            Self::Brain => "brain",
            Self::Decide => "decide",
            Self::Motor => "motor",
            Self::Verify => "verify",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Endpoint(pub String);

impl Endpoint {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn parse_url(&self) -> Result<Url, ModelError> {
        Url::parse(&self.0).map_err(|_| ModelError::Config("Invalid model endpoint".into()))
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Capabilities {
    pub declared: CapabilityDeclaration,
    pub speech_input: bool,
    pub duplex_audio: bool,
    pub vision_input: bool,
    pub structured_tools: bool,
    pub grounding: bool,
    pub continuous_motor: bool,
    pub decision_text: bool,
    pub decision_vision: bool,
    pub prompt_caching: bool,
    pub thinking_toggle: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CredentialRef {
    Keyless,
    EnvVar(String),
    Stored {
        credential_name: String,
        env_override: Option<String>,
    },
}

impl CredentialRef {
    pub fn env_override(&self) -> Option<&str> {
        match self {
            Self::Keyless => None,
            Self::EnvVar(var) => Some(var),
            Self::Stored { env_override, .. } => env_override.as_deref(),
        }
    }

    fn project(&self, provider: &mut ProviderConfig, endpoint: &Endpoint) {
        provider.endpoint = Some(endpoint.0.clone());
        provider.api_key_env = self.env_override().map(str::to_owned);
        provider.credential_name = match self {
            Self::Stored {
                credential_name, ..
            } => Some(credential_name.clone()),
            _ => None,
        };
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tariff {
    FreeLocal,
    Flat {
        fresh_in_nano: u64,
        cached_in_nano: u64,
        out_nano: u64,
    },
    Modality {
        text_in_nano: u64,
        image_in_nano: u64,
        audio_in_nano: u64,
        text_out_nano: u64,
        audio_out_nano: u64,
    },
}

impl Tariff {
    pub fn quote_micro_usd(self, usage: &Usage) -> u64 {
        let audio_in = u128::from(usage.audio_input_tokens);
        let image = u128::from(usage.image_input_tokens);
        let audio_out = u128::from(usage.audio_output_tokens);
        let input = u128::from(usage.input_tokens)
            .max(u128::from(usage.text_input_tokens) + image + audio_in);
        let output =
            u128::from(usage.output_tokens).max(u128::from(usage.text_output_tokens) + audio_out);
        let cached = u128::from(usage.cached_input_tokens)
            .max(
                u128::from(usage.cached_text_input_tokens)
                    + u128::from(usage.cached_image_input_tokens)
                    + u128::from(usage.cached_audio_input_tokens),
            )
            .min(input);
        let nanos = match self {
            Self::FreeLocal => return 0,
            Self::Flat {
                fresh_in_nano,
                cached_in_nano,
                out_nano,
            } => {
                (input - cached) * u128::from(fresh_in_nano)
                    + cached * u128::from(cached_in_nano)
                    + output * u128::from(out_nano)
            }
            Self::Modality {
                text_in_nano,
                image_in_nano,
                audio_in_nano,
                text_out_nano,
                audio_out_nano,
            } => {
                let text_in = input.saturating_sub(image + audio_in);
                let text_out = output.saturating_sub(audio_out);
                text_in * u128::from(text_in_nano)
                    + image * u128::from(image_in_nano)
                    + audio_in * u128::from(audio_in_nano)
                    + text_out * u128::from(text_out_nano)
                    + audio_out * u128::from(audio_out_nano)
            }
        };
        nanos.div_ceil(1000).min(u128::from(u64::MAX)) as u64
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedRoute {
    pub provider_name: String,
    pub http_headers: PublicHttpHeaders,
    pub transcription_language: Option<String>,
    pub engine: EnginePresetId,
    pub protocol: WireProtocol,
    pub model: Option<String>,
    pub endpoint: Endpoint,
    pub disclosure: DisclosureTier,
    pub capabilities: Capabilities,
    pub credential: CredentialRef,
    pub tariff: Option<Tariff>,
    pub role: CapabilityRole,
    pub timeout_secs: u64,
    pub vision_max_edge: Option<u32>,
}

impl ResolvedRoute {
    /// Keep the preset's credential selection when adapting it to a wire protocol.
    pub fn project_provider(&self, provider: &mut ProviderConfig) {
        provider.model.clone_from(&self.model);
        self.credential.project(provider, &self.endpoint);
    }

    /// Billing also treats private networks as local. Passive frames require a
    /// loopback destination and the same proxy bypass as the HTTP client.
    pub(crate) fn is_free_loopback(&self) -> bool {
        if !self.engine.is_known_local_engine() || self.tariff != Some(Tariff::FreeLocal) {
            return false;
        }
        let Ok(url) = super::brain::transport::parse_endpoint(self.endpoint.as_str()) else {
            return false;
        };
        is_direct_http_loopback(&url)
    }
}

pub(in crate::models) fn is_direct_http_loopback(url: &Url) -> bool {
    let loopback = match url.host() {
        Some(url::Host::Domain(host)) => host == "localhost",
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    };
    loopback && matches!(super::brain::transport::http_proxied(url), Ok(false))
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(clippy::large_enum_variant)]
pub enum SpeechPlan {
    Disabled,
    Passthrough,
    Remote(ResolvedRoute),
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(clippy::large_enum_variant)]
pub enum BrainPlan {
    Disabled,
    Remote(ResolvedRoute),
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(clippy::large_enum_variant)]
pub enum DecisionPlan {
    Disabled,
    Local,
    Composite {
        local_first: bool,
        remote: ResolvedRoute,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(clippy::large_enum_variant)]
pub enum MotorPlan {
    Direct,
    Remote(ResolvedRoute),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VerificationPlan {
    Disabled,
    OsOnly,
    OsThenRemote(ResolvedRoute),
    Remote(ResolvedRoute),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RoutePlan {
    pub speech: SpeechPlan,
    pub brain: BrainPlan,
    pub decide: DecisionPlan,
    pub motor: MotorPlan,
    pub verify: VerificationPlan,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Catalog;

impl Catalog {
    pub fn builtin() -> Self {
        Self
    }

    pub fn is_operational(&self, protocol: WireProtocol) -> bool {
        match protocol {
            WireProtocol::GeminiHttp => crate::models::brain::gemini_http_operational(),
            _ => true,
        }
    }

    pub fn resolve_protocol(&self, provider: &ProviderConfig) -> Result<WireProtocol, ModelError> {
        if let Some(explicit) = provider.protocol.as_deref() {
            return WireProtocol::from_name(explicit).ok_or_else(|| {
                ModelError::Config(format!("Unsupported wire protocol '{explicit}'"))
            });
        }
        let kind = provider.kind.trim();
        let protocol = match kind {
            "openai" | "openai-compat" | "openai-compatible" | "llama.cpp" | "llama-cpp"
            | "llamacpp" | "vllm" | "sglang" | "seppia" | "strata" | "sglang-omni"
            | "vllm-omni" | "cerebras" | "openai-grounding" | "cloud-verify" | "custom" => {
                WireProtocol::OpenAiChat
            }
            "openai-responses" => WireProtocol::OpenAiResponses,
            "openai-realtime" => WireProtocol::OpenAiRealtime,
            "openai-decisions" => WireProtocol::OpenAiDecisions,
            "openai-transcribe" | "openai-transcription" | "openai-stt" | "whisper" => {
                WireProtocol::OpenAiTranscribe
            }
            "anthropic" => WireProtocol::AnthropicMessages,
            "deepseek" | "deepseek-chat" => WireProtocol::OpenAiChat,
            "gemini" => {
                if provider
                    .endpoint
                    .as_deref()
                    .and_then(|url| Url::parse(url).ok())
                    .is_some_and(|url| matches!(url.scheme(), "http" | "https"))
                {
                    WireProtocol::GeminiHttp
                } else {
                    WireProtocol::GeminiLive
                }
            }
            "gemini-http" => WireProtocol::GeminiHttp,
            "gemini-live" => WireProtocol::GeminiLive,
            "gemini-decisions" => WireProtocol::GeminiDecisions,
            "vllm-omni-realtime" => WireProtocol::VllmOmniRealtime,
            "sglang-omni-realtime" => WireProtocol::SglangOmniRealtime,
            "qwen" | "qwen-omni-realtime" => WireProtocol::DashScopeRealtime,
            "ollama" => WireProtocol::OllamaChat,
            "opencode" | "opencode-systemone" => WireProtocol::SystemOne,
            // Legacy compatibility lock: kind="vlx"|"os_then_vlx"|"systemone" without
            // an explicit protocol resolves to LegacyVlx.
            "vlx" | "os_then_vlx" | "systemone" => WireProtocol::LegacyVlx,
            "dexter" | "vla-msgpack" => WireProtocol::VlaMsgpack,
            "aggregate" => WireProtocol::Aggregate,
            _ => {
                return Err(ModelError::Config(format!(
                    "Unsupported provider kind '{kind}'"
                )));
            }
        };
        Ok(protocol)
    }

    pub fn effective_model<'a>(&self, provider: &'a ProviderConfig) -> Option<&'a str> {
        if let Some(model) = provider
            .model
            .as_deref()
            .map(str::trim)
            .filter(|m| !m.is_empty())
        {
            return Some(model);
        }
        let Ok(protocol) = self.resolve_protocol(provider) else {
            return None;
        };
        let kind = provider.kind.trim();
        match (kind, protocol) {
            ("deepseek" | "deepseek-chat", _) => Some("deepseek-chat"),
            (_, WireProtocol::GeminiLive) => Some("gemini-4-live"),
            (_, WireProtocol::DashScopeRealtime) => Some("qwen3.8-omni-flash-realtime"),
            _ => None,
        }
    }

    pub fn supports_role(&self, provider: &ProviderConfig, role: CapabilityRole) -> bool {
        let kind = provider.kind.trim();
        if matches!(
            (role, kind),
            (_, "disabled")
                | (CapabilityRole::Speech, "passthrough")
                | (CapabilityRole::Decide, "local")
                | (CapabilityRole::Motor, "direct")
                | (CapabilityRole::Verify, "os")
        ) {
            return provider.protocol.is_none();
        }
        let Ok(protocol) = self.resolve_protocol(provider) else {
            return false;
        };
        // A wire override selects framing. Dedicated endpoints retain their role.
        match kind {
            "openai-grounding" => {
                return role == CapabilityRole::Motor && protocol == WireProtocol::OpenAiChat;
            }
            "dexter" | "vla-msgpack" if role != CapabilityRole::Motor => return false,
            "openai-transcribe" | "openai-transcription" | "openai-stt" | "whisper"
                if role != CapabilityRole::Speech =>
            {
                return false;
            }
            "gemini-decisions" | "openai-decisions"
                if !matches!(role, CapabilityRole::Decide | CapabilityRole::Verify) =>
            {
                return false;
            }
            _ => {}
        }
        if provider.protocol.is_some() {
            return match protocol {
                WireProtocol::OpenAiChat => {
                    matches!(
                        role,
                        CapabilityRole::Brain | CapabilityRole::Decide | CapabilityRole::Verify
                    ) || (matches!(
                        kind,
                        "openai-compat"
                            | "openai-compatible"
                            | "sglang-omni"
                            | "vllm-omni"
                            | "strata"
                            | "seppia"
                    ) && matches!(role, CapabilityRole::Speech | CapabilityRole::Motor))
                }
                WireProtocol::OpenAiResponses
                | WireProtocol::AnthropicMessages
                | WireProtocol::GeminiHttp => {
                    matches!(
                        role,
                        CapabilityRole::Brain | CapabilityRole::Decide | CapabilityRole::Verify
                    )
                }
                WireProtocol::OpenAiRealtime => {
                    matches!(role, CapabilityRole::Speech | CapabilityRole::Brain)
                }
                WireProtocol::OpenAiDecisions
                | WireProtocol::GeminiDecisions
                | WireProtocol::SystemOne
                | WireProtocol::LegacyVlx => {
                    matches!(role, CapabilityRole::Decide | CapabilityRole::Verify)
                }
                WireProtocol::OpenAiTranscribe => role == CapabilityRole::Speech,
                WireProtocol::GeminiLive => {
                    matches!(role, CapabilityRole::Speech | CapabilityRole::Brain)
                }
                WireProtocol::DashScopeRealtime
                | WireProtocol::VllmOmniRealtime
                | WireProtocol::SglangOmniRealtime => role == CapabilityRole::Brain,
                WireProtocol::OllamaChat => {
                    matches!(
                        role,
                        CapabilityRole::Brain | CapabilityRole::Decide | CapabilityRole::Verify
                    )
                }
                WireProtocol::VlaMsgpack => role == CapabilityRole::Motor,
                WireProtocol::Aggregate => matches!(
                    role,
                    CapabilityRole::Speech
                        | CapabilityRole::Brain
                        | CapabilityRole::Motor
                        | CapabilityRole::Verify
                ),
            };
        }
        match role {
            CapabilityRole::Speech => {
                matches!(
                    kind,
                    "gemini"
                        | "gemini-live"
                        | "openai-realtime"
                        | "openai-transcription"
                        | "openai-transcribe"
                        | "openai-stt"
                        | "whisper"
                        | "openai-compat"
                        | "openai-compatible"
                        | "sglang-omni"
                        | "vllm-omni"
                        | "strata"
                        | "seppia"
                        | "aggregate"
                ) && protocol != WireProtocol::GeminiHttp
            }
            CapabilityRole::Brain => matches!(
                kind,
                "openai"
                    | "openai-compat"
                    | "openai-compatible"
                    | "openai-responses"
                    | "openai-realtime"
                    | "vllm-omni-realtime"
                    | "sglang-omni-realtime"
                    | "anthropic"
                    | "deepseek"
                    | "deepseek-chat"
                    | "cerebras"
                    | "gemini"
                    | "gemini-live"
                    | "gemini-http"
                    | "qwen"
                    | "qwen-omni-realtime"
                    | "ollama"
                    | "vllm"
                    | "vllm-omni"
                    | "sglang"
                    | "sglang-omni"
                    | "seppia"
                    | "strata"
                    | "llama.cpp"
                    | "llama-cpp"
                    | "llamacpp"
                    | "aggregate"
            ),
            CapabilityRole::Decide => {
                matches!(
                    kind,
                    "systemone"
                        | "vlx"
                        | "os_then_vlx"
                        | "opencode"
                        | "opencode-systemone"
                        | "openai-decisions"
                        | "gemini-decisions"
                        | "ollama"
                        | "openai"
                        | "openai-compat"
                        | "openai-compatible"
                        | "openai-responses"
                        | "anthropic"
                        | "deepseek"
                        | "deepseek-chat"
                        | "gemini"
                        | "gemini-http"
                        | "vllm"
                        | "vllm-omni"
                        | "sglang"
                        | "sglang-omni"
                        | "seppia"
                        | "strata"
                        | "llama.cpp"
                        | "llama-cpp"
                        | "llamacpp"
                        | "cloud-verify"
                ) && protocol != WireProtocol::GeminiLive
            }
            CapabilityRole::Motor => matches!(
                kind,
                "vla-msgpack"
                    | "dexter"
                    | "openai-compat"
                    | "openai-compatible"
                    | "sglang-omni"
                    | "vllm-omni"
                    | "strata"
                    | "seppia"
                    | "aggregate"
            ),
            CapabilityRole::Verify => {
                matches!(
                    kind,
                    "systemone"
                        | "vlx"
                        | "os_then_vlx"
                        | "opencode"
                        | "opencode-systemone"
                        | "openai-decisions"
                        | "gemini-decisions"
                        | "cloud-verify"
                        | "openai"
                        | "openai-compat"
                        | "openai-compatible"
                        | "openai-responses"
                        | "ollama"
                        | "anthropic"
                        | "deepseek"
                        | "deepseek-chat"
                        | "gemini"
                        | "gemini-http"
                        | "vllm"
                        | "vllm-omni"
                        | "sglang"
                        | "sglang-omni"
                        | "seppia"
                        | "strata"
                        | "llama.cpp"
                        | "llama-cpp"
                        | "llamacpp"
                        | "aggregate"
                ) && protocol != WireProtocol::GeminiLive
            }
        }
    }

    pub fn resolve_provider(
        &self,
        name: &str,
        provider: &ProviderConfig,
        role: CapabilityRole,
    ) -> Result<ResolvedRoute, ModelError> {
        if !self.supports_role(provider, role) {
            return Err(ModelError::Config(
                "Provider does not support this role".into(),
            ));
        }
        let protocol = self.resolve_protocol(provider)?;
        if matches!(
            protocol,
            WireProtocol::GeminiHttp | WireProtocol::GeminiLive
        ) {
            let live = (protocol == WireProtocol::GeminiLive).then(|| provider.into());
            super::brain::gemini_http::generation_config(&provider.profile(), live)?;
        } else if protocol == WireProtocol::GeminiDecisions && provider.voice.is_some() {
            return Err(ModelError::Config("Gemini voice requires Live".into()));
        }
        let engine = EnginePresetId::from_kind(provider.kind.trim());
        let model = self.effective_model(provider).map(ToOwned::to_owned);
        let kind = provider.kind.trim();
        let requires_model = (!engine.is_known_local_engine() || engine == EnginePresetId::Ollama)
            && (matches!(
                protocol,
                WireProtocol::OpenAiResponses
                    | WireProtocol::AnthropicMessages
                    | WireProtocol::GeminiHttp
                    | WireProtocol::OllamaChat
                    | WireProtocol::OpenAiTranscribe
                    | WireProtocol::OpenAiRealtime
                    | WireProtocol::OpenAiDecisions
                    | WireProtocol::GeminiDecisions
            ) || (protocol == WireProtocol::OpenAiChat
                && matches!(
                    kind,
                    "openai" | "openai-compat" | "openai-compatible" | "cerebras"
                )));
        if requires_model && model.is_none() {
            return Err(ModelError::Config(format!(
                "Provider '{name}' ({kind}) is missing a required 'model' field"
            )));
        }
        let (endpoint, credential) = resolve_access(provider, engine, protocol)?;
        let disclosure = classify_disclosure(engine, &endpoint)?;
        let capabilities =
            capabilities_for(engine, protocol, role, provider.tools, provider.duplex);
        let tariff = resolve_tariff(engine, model.as_deref(), disclosure);
        let timeout_secs = provider.timeout_secs.unwrap_or(60);
        let vision_max_edge = provider.vision_max_edge;
        Ok(ResolvedRoute {
            provider_name: name.to_owned(),
            http_headers: provider.http_headers.clone(),
            transcription_language: provider.transcription_language.clone(),
            engine,
            protocol,
            model,
            endpoint,
            disclosure,
            capabilities,
            credential,
            tariff,
            role,
            timeout_secs,
            vision_max_edge,
        })
    }
}

pub(crate) fn resolve_endpoint(
    provider: &ProviderConfig,
    engine: EnginePresetId,
    protocol: WireProtocol,
) -> Result<Endpoint, ModelError> {
    if protocol == WireProtocol::DashScopeRealtime && !engine.is_known_local_engine() {
        if let Some(ep) = &provider.endpoint {
            return Ok(Endpoint(ep.clone()));
        }
        let (region, legacy) = match provider.region.unwrap_or_default() {
            QwenRegion::Beijing => ("cn-beijing", "dashscope.aliyuncs.com"),
            QwenRegion::Singapore => ("ap-southeast-1", "dashscope-intl.aliyuncs.com"),
        };
        if let Some(id) = &provider.workspace_id {
            if id.is_empty() || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
                return Err(ModelError::Config(
                    "Qwen Realtime requires a valid workspace_id or custom endpoint for Qwen 3.8"
                        .into(),
                ));
            }
            return Ok(Endpoint(format!("wss://{id}.{region}.maas.aliyuncs.com")));
        }
        if provider
            .model
            .as_deref()
            .is_some_and(|m| m.starts_with("qwen3.8"))
        {
            return Err(ModelError::Config(
                "Qwen Realtime requires a valid workspace_id or custom endpoint for Qwen 3.8"
                    .into(),
            ));
        }
        return Ok(Endpoint(format!("wss://{legacy}")));
    }
    if let Some(ep) = &provider.endpoint {
        return Ok(Endpoint(ep.clone()));
    }
    let default = match (engine, protocol) {
        (EnginePresetId::DeepSeek, _) => Some("https://api.deepseek.com"),
        (EnginePresetId::Cerebras, _) => Some("https://api.cerebras.ai/v1"),
        (_, WireProtocol::SglangOmniRealtime) => Some("ws://127.0.0.1:30000/v1/realtime"),
        (_, WireProtocol::VllmOmniRealtime) => Some("ws://127.0.0.1:8000/v1/realtime"),
        (EnginePresetId::Sglang | EnginePresetId::SglangOmni, WireProtocol::OpenAiRealtime) => {
            Some("ws://127.0.0.1:30000/v1/realtime")
        }
        (EnginePresetId::Vllm | EnginePresetId::VllmOmni, WireProtocol::OpenAiRealtime) => {
            Some("ws://127.0.0.1:8000/v1/realtime")
        }
        (EnginePresetId::LlamaCpp, WireProtocol::OpenAiRealtime) => {
            Some("ws://127.0.0.1:8080/v1/realtime")
        }
        (EnginePresetId::Sglang | EnginePresetId::SglangOmni, _) => {
            Some("http://127.0.0.1:30000/v1")
        }
        (EnginePresetId::Vllm | EnginePresetId::VllmOmni, _) => Some("http://127.0.0.1:8000/v1"),
        (EnginePresetId::Seppia | EnginePresetId::Strata | EnginePresetId::LlamaCpp, _) => {
            Some("http://127.0.0.1:8080/v1")
        }
        (EnginePresetId::Ollama, _) | (_, WireProtocol::OllamaChat) => {
            Some("http://127.0.0.1:11434")
        }
        (EnginePresetId::Anthropic, _) | (_, WireProtocol::AnthropicMessages) => {
            Some("https://api.anthropic.com/v1")
        }
        (_, WireProtocol::GeminiLive) => Some("wss://generativelanguage.googleapis.com"),
        (_, WireProtocol::GeminiHttp | WireProtocol::GeminiDecisions) => {
            Some("https://generativelanguage.googleapis.com")
        }
        (EnginePresetId::OpenCodeSystemOne, WireProtocol::SystemOne) => {
            Some("https://opencode.ai/inference/systemone/v1/systemone")
        }
        (_, WireProtocol::LegacyVlx | WireProtocol::SystemOne) => {
            Some("http://127.0.0.1:8000/v1/systemone")
        }
        (_, WireProtocol::VlaMsgpack) => Some("ws://127.0.0.1:8765/ws"),
        (_, WireProtocol::OpenAiRealtime) => Some("wss://api.openai.com/v1/realtime"),
        (
            EnginePresetId::OpenAi | EnginePresetId::OpenAiCompat,
            WireProtocol::OpenAiChat
            | WireProtocol::OpenAiResponses
            | WireProtocol::OpenAiDecisions
            | WireProtocol::OpenAiTranscribe,
        )
        | (
            _,
            WireProtocol::OpenAiResponses
            | WireProtocol::OpenAiDecisions
            | WireProtocol::OpenAiTranscribe,
        ) => Some("https://api.openai.com/v1"),
        _ => None,
    };
    default
        .map(|s| Endpoint(s.to_owned()))
        .ok_or_else(|| ModelError::Config("A model endpoint is required".into()))
}

pub(crate) fn is_local_host(url: &Url) -> bool {
    match url.host() {
        Some(url::Host::Domain(host)) => {
            host.eq_ignore_ascii_case("localhost") || host.to_ascii_lowercase().ends_with(".local")
        }
        Some(url::Host::Ipv4(ip)) => {
            ip.is_loopback()
                || ip.is_private()
                || ip.is_link_local()
                || (ip.octets()[0] == 100 && (64..=127).contains(&ip.octets()[1]))
        }
        Some(url::Host::Ipv6(ip)) => {
            ip.is_loopback()
                || ((ip.segments()[0] & 0xfe00) == 0xfc00)
                || ip.is_unicast_link_local()
        }
        None => false,
    }
}

pub(crate) fn ollama_cloud_key(endpoint: &str) -> Option<&'static str> {
    let url = Url::parse(endpoint).ok()?;
    (url.scheme() == "https" && url.host_str() == Some("ollama.com")).then_some("OLLAMA_API_KEY")
}

fn classify_disclosure(
    engine: EnginePresetId,
    endpoint: &Endpoint,
) -> Result<DisclosureTier, ModelError> {
    let url = endpoint.parse_url()?;
    if is_local_host(&url)
        || (engine.is_known_local_engine()
            && url
                .host_str()
                .is_some_and(|h| h == "127.0.0.1" || h == "localhost"))
    {
        Ok(DisclosureTier::Local)
    } else {
        Ok(DisclosureTier::Cloud)
    }
}

impl ProviderConfig {
    /// Diagnostics and credential lookups may run before a role is bound.
    pub fn resolved_access(&self) -> Result<Self, ModelError> {
        let mut provider = self.clone();
        if self.protocol.is_none()
            && matches!(
                self.kind.as_str(),
                "disabled" | "passthrough" | "direct" | "os" | "local"
            )
        {
            return Ok(provider);
        }
        let engine = EnginePresetId::from_kind(self.kind.trim());
        let protocol = Catalog::builtin().resolve_protocol(self)?;
        let (endpoint, credential) = resolve_access(self, engine, protocol)?;
        credential.project(&mut provider, &endpoint);
        Ok(provider)
    }
}

fn resolve_access(
    provider: &ProviderConfig,
    engine: EnginePresetId,
    protocol: WireProtocol,
) -> Result<(Endpoint, CredentialRef), ModelError> {
    let endpoint = resolve_endpoint(provider, engine, protocol)?;
    let default_env = if protocol == WireProtocol::OllamaChat {
        provider.ollama_credential_env().map(str::to_owned)
    } else if let Some(var) = &provider.api_key_env {
        Some(var.clone())
    } else {
        default_env_var(engine, protocol, Some(&endpoint.parse_url()?)).map(str::to_owned)
    };
    let credential = match (&provider.credential_name, default_env) {
        (Some(name), env_override) => CredentialRef::Stored {
            credential_name: name.clone(),
            env_override,
        },
        (None, Some(var)) => CredentialRef::EnvVar(var),
        (None, None) => CredentialRef::Keyless,
    };
    Ok((endpoint, credential))
}

pub(super) fn default_env_var(
    engine: EnginePresetId,
    protocol: WireProtocol,
    url: Option<&Url>,
) -> Option<&'static str> {
    if engine.is_known_local_engine()
        || url.is_some_and(is_local_host) && protocol != WireProtocol::Aggregate
    {
        return None;
    }
    let host = url.and_then(Url::host_str).unwrap_or_default();
    match (engine, protocol) {
        (EnginePresetId::DeepSeek, _) => Some("DEEPSEEK_API_KEY"),
        (EnginePresetId::Gemini, _)
        | (
            _,
            WireProtocol::GeminiLive | WireProtocol::GeminiHttp | WireProtocol::GeminiDecisions,
        ) => Some("GEMINI_API_KEY"),
        (EnginePresetId::Qwen, _) | (_, WireProtocol::DashScopeRealtime) => {
            Some("DASHSCOPE_API_KEY")
        }
        (EnginePresetId::Anthropic, _) | (_, WireProtocol::AnthropicMessages) => {
            Some("ANTHROPIC_API_KEY")
        }
        (EnginePresetId::Cerebras, _) => Some("CEREBRAS_API_KEY"),
        (EnginePresetId::Aggregate, _) | (_, WireProtocol::Aggregate) => {
            Some("DESKDIVE_ROUTER_KEY")
        }
        (EnginePresetId::OpenCodeSystemOne, _) => Some("OPENCODE_API_KEY"),
        (
            _,
            WireProtocol::OpenAiChat
            | WireProtocol::OpenAiResponses
            | WireProtocol::OpenAiRealtime
            | WireProtocol::OpenAiDecisions
            | WireProtocol::OpenAiTranscribe,
        ) if host.eq_ignore_ascii_case("api.openai.com") => Some("OPENAI_API_KEY"),
        _ => None,
    }
}

fn capabilities_for(
    engine: EnginePresetId,
    protocol: WireProtocol,
    role: CapabilityRole,
    tools: Option<bool>,
    duplex: Option<bool>,
) -> Capabilities {
    use WireProtocol::*;
    let mut caps = match protocol {
        OpenAiRealtime => Capabilities {
            speech_input: true,
            ..Default::default()
        },
        GeminiLive | DashScopeRealtime | VllmOmniRealtime | SglangOmniRealtime => Capabilities {
            speech_input: protocol == GeminiLive,
            prompt_caching: true,
            ..Default::default()
        },
        OpenAiTranscribe => Capabilities {
            speech_input: true,
            ..Default::default()
        },
        VlaMsgpack => Capabilities {
            grounding: true,
            continuous_motor: true,
            ..Default::default()
        },
        LegacyVlx | SystemOne | OpenAiDecisions | GeminiDecisions => Capabilities {
            decision_text: true,
            decision_vision: protocol != SystemOne || engine != EnginePresetId::OpenCodeSystemOne,
            ..Default::default()
        },
        OpenAiChat | OpenAiResponses | AnthropicMessages | GeminiHttp | OllamaChat => {
            Capabilities {
                grounding: protocol == OpenAiChat
                    && matches!(
                        engine,
                        EnginePresetId::OpenAi
                            | EnginePresetId::OpenAiCompat
                            | EnginePresetId::SglangOmni
                            | EnginePresetId::VllmOmni
                            | EnginePresetId::Strata
                            | EnginePresetId::Seppia
                    ),
                decision_text: true,
                decision_vision: true,
                prompt_caching: protocol != OllamaChat,
                thinking_toggle: true,
                ..Default::default()
            }
        }
        Aggregate => Capabilities {
            speech_input: true,
            grounding: true,
            continuous_motor: true,
            decision_vision: true,
            prompt_caching: true,
            ..Default::default()
        },
    };
    let declared = match role {
        CapabilityRole::Brain => protocol.brain_declaration(tools, duplex),
        CapabilityRole::Speech => CapabilityDeclaration {
            audio_input: Some(if protocol == OpenAiRealtime {
                AudioFormat::PCM16_24K_MONO
            } else {
                AudioFormat::PCM16_16K_MONO
            }),
            turn_discipline: if matches!(protocol, OpenAiRealtime | GeminiLive) {
                TurnDiscipline::ServerTurn
            } else {
                TurnDiscipline::Bounded
            },
            ..Default::default()
        },
        CapabilityRole::Motor | CapabilityRole::Decide | CapabilityRole::Verify => {
            CapabilityDeclaration {
                vision_input: if protocol == VlaMsgpack {
                    VisionInput::Streaming
                } else if role == CapabilityRole::Motor || caps.decision_vision {
                    VisionInput::Still
                } else {
                    VisionInput::None
                },
                ..Default::default()
            }
        }
    };
    caps.speech_input |= role == CapabilityRole::Speech;
    caps.duplex_audio = declared.audio_input.is_some() && declared.audio_output.is_some();
    caps.vision_input = declared.vision_input != VisionInput::None;
    caps.structured_tools = declared.structured_tools != StructuredTools::None;
    caps.declared = declared;
    caps
}

impl WireProtocol {
    pub(super) fn brain_declaration(
        self,
        tools: Option<bool>,
        duplex: Option<bool>,
    ) -> CapabilityDeclaration {
        let mut declaration = match self {
            Self::OpenAiChat
            | Self::OpenAiResponses
            | Self::AnthropicMessages
            | Self::GeminiHttp
            | Self::OllamaChat => CapabilityDeclaration {
                vision_input: VisionInput::Still,
                structured_tools: StructuredTools::Declared,
                ..Default::default()
            },
            Self::OpenAiRealtime
            | Self::DashScopeRealtime
            | Self::GeminiLive
            | Self::VllmOmniRealtime
            | Self::SglangOmniRealtime
            | Self::Aggregate => CapabilityDeclaration {
                vision_input: VisionInput::Streaming,
                audio_input: Some(if self == Self::OpenAiRealtime {
                    AudioFormat::PCM16_24K_MONO
                } else {
                    AudioFormat::PCM16_16K_MONO
                }),
                audio_output: Some(AudioFormat::PCM16_24K_MONO),
                turn_discipline: match self {
                    Self::VllmOmniRealtime if duplex == Some(true) => TurnDiscipline::FullDuplex,
                    Self::GeminiLive | Self::SglangOmniRealtime | Self::Aggregate => {
                        TurnDiscipline::ServerTurn
                    }
                    _ => TurnDiscipline::ClientTriggered,
                },
                structured_tools: match self {
                    Self::SglangOmniRealtime => StructuredTools::NamedSubset,
                    Self::VllmOmniRealtime if tools.is_none() => StructuredTools::None,
                    _ => StructuredTools::Declared,
                },
            },
            _ => CapabilityDeclaration::default(),
        };
        if tools == Some(false) {
            declaration.structured_tools = StructuredTools::None;
        }
        declaration
    }
}

fn resolve_tariff(
    engine: EnginePresetId,
    model: Option<&str>,
    disclosure: DisclosureTier,
) -> Option<Tariff> {
    if disclosure == DisclosureTier::Local && engine.is_known_local_engine() {
        return Some(Tariff::FreeLocal);
    }
    let model = model.unwrap_or_default();
    match (engine, model) {
        (EnginePresetId::OpenAi | EnginePresetId::OpenAiCompat, "gpt-4o") => Some(Tariff::Flat {
            fresh_in_nano: 2500,
            cached_in_nano: 1250,
            out_nano: 10000,
        }),
        (EnginePresetId::OpenAi | EnginePresetId::OpenAiCompat, "gpt-5") => Some(Tariff::Flat {
            fresh_in_nano: 1250,
            cached_in_nano: 125,
            out_nano: 10000,
        }),
        (EnginePresetId::DeepSeek, "deepseek-chat" | "deepseek-reasoner") => Some(Tariff::Flat {
            fresh_in_nano: 300,
            cached_in_nano: 6,
            out_nano: 1200,
        }),
        (EnginePresetId::Gemini, "gemini-4-live" | "gemini-live") => Some(Tariff::Modality {
            text_in_nano: 750,
            image_in_nano: 1000,
            audio_in_nano: 3000,
            text_out_nano: 4500,
            audio_out_nano: 12000,
        }),
        (EnginePresetId::Qwen, "qwen3.8-omni-flash-realtime") => Some(Tariff::Modality {
            text_in_nano: 230,
            image_in_nano: 230,
            audio_in_nano: 930,
            text_out_nano: 700,
            audio_out_nano: 1870,
        }),
        _ => None,
    }
}

impl RoutePlan {
    /// Deterministic offline resolution from AppConfig and Catalog without
    /// invoking `AppConfig::validate()` (avoids any validation cycle).
    pub fn resolve(app: &AppConfig, catalog: &Catalog) -> Result<Self, ModelError> {
        if app.version.is_some_and(|v| !matches!(v, 1 | 2)) {
            return Err(ModelError::Config(
                "Unsupported configuration version".into(),
            ));
        }
        for (name, provider) in &app.providers {
            if name.trim().is_empty() {
                return Err(ModelError::Config("Invalid provider name".into()));
            }
            if let Some(proto) = provider.protocol.as_deref()
                && WireProtocol::from_name(proto).is_none()
            {
                return Err(ModelError::Config(format!(
                    "Unsupported wire protocol '{proto}'"
                )));
            }
        }
        let resolve_named = |role: CapabilityRole,
                             route: &RoleRoute|
         -> Result<ResolvedRoute, ModelError> {
            let name = route.provider();
            let mut provider = app
                .providers
                .get(name)
                .ok_or_else(|| ModelError::Config("Route refers to an unknown provider".into()))?
                .clone();
            if let RoleRoute::WithModel { model, .. } = route {
                if model.trim().is_empty() {
                    return Err(ModelError::Config("Model override cannot be empty".into()));
                }
                provider.model = Some(model.clone());
            }
            if provider.timeout_secs.is_none() {
                provider.timeout_secs = app.control.model_timeout_secs;
            }
            catalog.resolve_provider(name, &provider, role)
        };
        let is_builtin_kind = |name: &str, expected: &str| {
            app.providers
                .get(name)
                .is_some_and(|p| p.kind == expected && p.protocol.is_none())
        };
        let reject_override = |route: &RoleRoute| -> Result<(), ModelError> {
            if matches!(route, RoleRoute::WithModel { .. }) {
                return Err(ModelError::Config(
                    "Built-in routes do not accept model overrides".into(),
                ));
            }
            Ok(())
        };

        let speech = match app.routing.speech.provider() {
            "disabled" => {
                reject_override(&app.routing.speech)?;
                SpeechPlan::Disabled
            }
            "passthrough" => {
                reject_override(&app.routing.speech)?;
                SpeechPlan::Passthrough
            }
            name if is_builtin_kind(name, "disabled") => SpeechPlan::Disabled,
            name if is_builtin_kind(name, "passthrough") => SpeechPlan::Passthrough,
            _ => SpeechPlan::Remote(resolve_named(CapabilityRole::Speech, &app.routing.speech)?),
        };
        let brain = match app.routing.brain.provider() {
            "disabled" => {
                reject_override(&app.routing.brain)?;
                BrainPlan::Disabled
            }
            name if is_builtin_kind(name, "disabled") => BrainPlan::Disabled,
            _ => BrainPlan::Remote(resolve_named(CapabilityRole::Brain, &app.routing.brain)?),
        };
        let decide = match app.routing.decide.provider() {
            "disabled" => {
                reject_override(&app.routing.decide)?;
                DecisionPlan::Disabled
            }
            "local" => {
                reject_override(&app.routing.decide)?;
                DecisionPlan::Local
            }
            name if is_builtin_kind(name, "disabled") => DecisionPlan::Disabled,
            name if is_builtin_kind(name, "local") => DecisionPlan::Local,
            _ => DecisionPlan::Composite {
                local_first: true,
                remote: resolve_named(CapabilityRole::Decide, &app.routing.decide)?,
            },
        };
        let motor = match app.routing.motor.provider() {
            "direct" => {
                reject_override(&app.routing.motor)?;
                MotorPlan::Direct
            }
            name if is_builtin_kind(name, "direct") => MotorPlan::Direct,
            _ => MotorPlan::Remote(resolve_named(CapabilityRole::Motor, &app.routing.motor)?),
        };
        let verify = match app.routing.verify.provider() {
            "disabled" => {
                reject_override(&app.routing.verify)?;
                VerificationPlan::Disabled
            }
            "os" => {
                reject_override(&app.routing.verify)?;
                VerificationPlan::OsOnly
            }
            name if is_builtin_kind(name, "disabled") => VerificationPlan::Disabled,
            name if is_builtin_kind(name, "os") => VerificationPlan::OsOnly,
            _ => {
                let raw = app
                    .providers
                    .get(app.routing.verify.provider())
                    .ok_or_else(|| {
                        ModelError::Config("Route refers to an unknown provider".into())
                    })?;
                let os_first = raw.kind == "os_then_vlx"
                    || (app.routing.verify == app.routing.decide
                        && !matches!(
                            raw.kind.as_str(),
                            "aggregate" | "systemone" | "vlx" | "cloud-verify"
                        ));
                let resolved = resolve_named(CapabilityRole::Verify, &app.routing.verify)?;
                if os_first {
                    VerificationPlan::OsThenRemote(resolved)
                } else {
                    VerificationPlan::Remote(resolved)
                }
            }
        };
        if app.control.verify_roi.is_some() && matches!(verify, VerificationPlan::Disabled) {
            return Err(ModelError::Config(
                "A verification region requires a local verification policy".into(),
            ));
        }
        Ok(Self {
            speech,
            brain,
            decide,
            motor,
            verify,
        })
    }
}

/// Settled per-operation usage event emitted from `SessionMeter::settle`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UsageEvent {
    pub origin: UsageOrigin,
    pub role: CapabilityRole,
    pub provider: String,
    pub model: Option<String>,
    pub usage: Usage,
    /// `Some(0)` for verified free local engines, `None` for unpriced remote routes.
    pub cost_micro_usd: Option<u64>,
}

pub type UsageSink = Arc<dyn Fn(UsageEvent) + Send + Sync>;

#[derive(Default)]
struct MeterState {
    known_micro_usd: u64,
    has_unknown: bool,
    sink: Option<UsageSink>,
}

impl std::fmt::Debug for MeterState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MeterState")
            .field("known_micro_usd", &self.known_micro_usd)
            .field("has_unknown", &self.has_unknown)
            .field("has_sink", &self.sink.is_some())
            .finish()
    }
}

#[derive(Clone, Debug)]
pub struct SessionMeter {
    limit_micro_usd: Option<u64>,
    state: Arc<Mutex<MeterState>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SpendReservation {
    pub known_before: u64,
}

impl SessionMeter {
    pub fn new(limit_micro_usd: Option<u64>) -> Self {
        Self {
            limit_micro_usd,
            state: Arc::new(Mutex::new(MeterState::default())),
        }
    }

    pub fn with_usage_sink(self, sink: UsageSink) -> Self {
        self.set_usage_sink(sink);
        self
    }

    pub fn set_usage_sink(&self, sink: UsageSink) {
        self.state.lock().unwrap().sink = Some(sink);
    }

    pub fn limit(&self) -> Option<u64> {
        self.limit_micro_usd
    }

    pub fn reserve(&self, route: &ResolvedRoute) -> Result<SpendReservation, ModelError> {
        let mut state = self.state.lock().unwrap();
        if let Some(limit) = self.limit_micro_usd {
            if route.tariff != Some(Tariff::FreeLocal) && state.known_micro_usd >= limit {
                return Err(ModelError::Unavailable(
                    "Session spending limit reached".into(),
                ));
            }
            if route.tariff.is_none() && route.disclosure == DisclosureTier::Cloud {
                return Err(ModelError::Unavailable(
                    "Unpriced remote route blocked by session spending limit".into(),
                ));
            }
        } else if route.tariff.is_none() {
            state.has_unknown = true;
        }
        Ok(SpendReservation {
            known_before: state.known_micro_usd,
        })
    }

    pub fn settle(&self, route: &ResolvedRoute, usage: &Usage) -> Option<u64> {
        let origin = if route.role == CapabilityRole::Brain {
            UsageOrigin::NativeBrain
        } else {
            UsageOrigin::Auxiliary
        };
        self.settle_with_origin(route, Some(usage), origin)
    }

    /// Relay attempts share the native Brain role and the same spending limit.
    /// An absent report leaves the total unknown and emits no fabricated counts.
    pub fn settle_with_origin(
        &self,
        route: &ResolvedRoute,
        usage: Option<&Usage>,
        origin: UsageOrigin,
    ) -> Option<u64> {
        let Some(usage) = usage else {
            self.mark_unpriced();
            return None;
        };
        let (cost, sink) = {
            let mut state = self.state.lock().unwrap();
            let cost = match route.tariff {
                Some(tariff) => {
                    let cost = tariff.quote_micro_usd(usage);
                    state.known_micro_usd = state.known_micro_usd.saturating_add(cost);
                    Some(cost)
                }
                None => {
                    state.has_unknown = true;
                    None
                }
            };
            (cost, state.sink.clone())
        };
        if let Some(sink) = sink {
            sink(UsageEvent {
                origin,
                role: route.role,
                provider: route.provider_name.clone(),
                model: route.model.clone(),
                usage: *usage,
                cost_micro_usd: cost,
            });
        }
        cost
    }

    pub fn record_micro_usd(&self, micro_usd: u64) {
        let mut state = self.state.lock().unwrap();
        state.known_micro_usd = state.known_micro_usd.saturating_add(micro_usd);
    }

    pub fn mark_unpriced(&self) {
        self.state.lock().unwrap().has_unknown = true;
    }

    pub fn known_micro_usd(&self) -> u64 {
        self.state.lock().unwrap().known_micro_usd
    }

    pub fn has_unknown(&self) -> bool {
        self.state.lock().unwrap().has_unknown
    }

    pub fn exceeded(&self) -> bool {
        let state = self.state.lock().unwrap();
        self.limit_micro_usd
            .is_some_and(|limit| state.known_micro_usd >= limit)
    }

    pub fn budget_guard(&self) -> BudgetGuard {
        let meter = self.clone();
        BudgetGuard::new(move || meter.exceeded())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_wire_selection_cannot_promote_dedicated_endpoints_to_brains() {
        for kind in [
            "openai-grounding",
            "dexter",
            "openai-transcribe",
            "whisper",
            "gemini-decisions",
        ] {
            let provider = ProviderConfig {
                kind: kind.into(),
                protocol: Some("openai-chat".into()),
                tools: Some(true),
                ..Default::default()
            };
            assert!(
                !Catalog::builtin().supports_role(&provider, CapabilityRole::Brain),
                "{kind}"
            );
        }
    }

    #[test]
    fn local_omni_turn_control_and_tools_are_independent() {
        let catalog = Catalog::builtin();
        for duplex in [false, true] {
            for tools in [false, true] {
                let provider = ProviderConfig {
                    kind: "vllm-omni".into(),
                    protocol: Some("vllm-omni-realtime".into()),
                    tools: Some(tools),
                    duplex: Some(duplex),
                    ..Default::default()
                };
                let route = catalog
                    .resolve_provider("local", &provider, CapabilityRole::Brain)
                    .unwrap();
                let declared = route.capabilities.declared;
                assert_eq!(
                    declared.turn_discipline == TurnDiscipline::FullDuplex,
                    duplex
                );
                assert_eq!(
                    declared.structured_tools == StructuredTools::Declared,
                    tools
                );
                assert_eq!(route.capabilities.structured_tools, tools);
            }
        }
    }
}

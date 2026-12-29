//! Resolve only active profiles. The parsed configuration never owns an API key.
use std::{collections::BTreeMap, env, fs, path::Path, sync::Arc, time::Duration};

use futures::{FutureExt, future::BoxFuture};
use url::Url;

pub(crate) use super::brain::transport::Transport;
use super::{
    Brain, BrainEvent, BrainInput, BrainPlan, Check, Ctx, Decider, DecisionPlan, EnginePresetId,
    Input, LocalDecider, ModelBundle, ModelCapabilities, ModelError, MotorPlan, NoopDecider,
    Output, SpeechPlan, Verdict, VerificationPlan, Verify, WireProtocol, aggregate, brain,
    brain::chat::Protocol,
    decider,
    exchange::{
        bounded,
        usage::{Billing, SessionMeter},
    },
    motor, speech, verify, wire,
};
pub use super::{ProfileConfig, Routes, RoutingConfig};
use crate::config::{ControlSettings, SecretValue};

/// Local observations, direct coordinates and OS checks work without credentials.
impl Default for RoutingConfig {
    fn default() -> Self {
        Self {
            routing: Routes {
                speech: "disabled".into(),
                brain: "disabled".into(),
                motor: "direct".into(),
                verify: "os".into(),
            },
            profiles: BTreeMap::new(),
            verify_roi: None,
        }
    }
}

impl RoutingConfig {
    /// Prefer duplex speech for voice sessions and fast chat for typed commands.
    pub fn interactive(text_only: bool) -> Self {
        let mut config = Self::default();
        for (name, adapter) in [("fast", "deepseek-chat"), ("live", "gemini-live")] {
            let profile = ProfileConfig::new(adapter);
            if profile.credential_env().is_some_and(credential_present) {
                config.profiles.insert(name.into(), profile);
            }
        }
        if config.profiles.contains_key("live") && !text_only {
            config.routing.brain = "live".into();
            config.routing.speech = "passthrough".into();
        } else if config.profiles.contains_key("fast") {
            config.routing.brain = "fast".into();
        } else if config.profiles.contains_key("live") {
            config.routing.brain = "live".into();
        }
        config
    }

    pub fn from_toml_str(source: &str) -> Result<Self, ModelError> {
        if let Ok(doc) = source.parse::<toml_edit::DocumentMut>()
            && crate::config::is_v1(&doc)
        {
            let app = crate::config::AppConfig::from_toml_str(source)?;
            return crate::config::legacy::to_routing_config(&app, None);
        }
        // toml::de::Error includes the offending line, which may contain a literal key.
        let config: Self = toml::from_str(source).map_err(|error: toml::de::Error| {
            let line = error
                .span()
                .map_or(1, |s| source[..s.start].matches('\n').count() + 1);
            ModelError::Config(format!("Routing TOML error near line {line}"))
        })?;
        for profile in config.profiles.values() {
            validate(profile)?;
        }
        if config
            .verify_roi
            .is_some_and(|r| r.width == 0 || r.height == 0)
        {
            return Err(ModelError::Config(
                "Verification region must have positive dimensions".into(),
            ));
        }
        Ok(config)
    }

    pub fn from_file(path: impl AsRef<Path>) -> Result<Self, ModelError> {
        let source = fs::read_to_string(path)
            .map_err(|e| ModelError::Config(format!("Cannot read routing file ({})", e.kind())))?;
        Self::from_toml_str(&source)
    }

    fn profile(&self, name: &str) -> Result<ProfileConfig, ModelError> {
        match name {
            "disabled" | "passthrough" | "direct" | "os" => Ok(ProfileConfig::new(name)),
            _ => self
                .profiles
                .get(name)
                .cloned()
                .ok_or_else(|| ModelError::Config(format!("Unknown model profile '{name}'"))),
        }
    }
}

fn validate(profile: &ProfileConfig) -> Result<(), ModelError> {
    if matches!(profile.adapter.as_str(), "gemini-http" | "gemini-live") {
        let live = (profile.adapter == "gemini-live").then(brain::Vision::default);
        brain::gemini_http::generation_config(profile, live)?;
    }
    if let Some(name) = &profile.api_key_env
        && (name.is_empty()
            || name.starts_with(|c: char| c.is_ascii_digit())
            || !name.bytes().all(|b| b == b'_' || b.is_ascii_alphanumeric()))
    {
        return Err(ModelError::Config(
            "Expected an environment variable name".into(),
        ));
    }
    if let Some(endpoint) = &profile.endpoint {
        brain::transport::parse_endpoint(endpoint)?;
    }
    Ok(())
}

impl ProfileConfig {
    pub(crate) fn apply_grounding(&mut self, control: &ControlSettings) {
        self.grounding_space = control.grounding_space;
        self.grounding_max_tokens = control.grounding_max_tokens;
        self.vision_format = control.vision_format;
        self.grounding_format = control.grounding_format;
        self.grounding_refine = control.grounding_refine;
    }

    fn new(adapter: &str) -> Self {
        Self {
            adapter: adapter.into(),
            model: None,
            endpoint: None,
            api_key_env: None,
            thinking: None,
            reasoning_effort: None,
            cache: None,
            timeout_secs: None,
            vision_max_edge: None,
            ..Default::default()
        }
    }

    /// Direct (unversioned) builders don't have a RoutePlan. Use the same
    /// defaults as an equivalent named preset.
    pub(super) fn model_id(&self) -> Option<String> {
        self.model.clone().or_else(|| {
            crate::config::effective_model_id(&crate::config::ProviderConfig {
                kind: self.adapter.clone(),
                ..Default::default()
            })
            .map(str::to_owned)
        })
    }

    /// The same source name is used by the client and by diagnostics.
    pub fn credential_env(&self) -> Option<&str> {
        if let Some(variable) = self.api_key_env.as_deref() {
            return Some(variable);
        }
        if self.adapter == "ollama" {
            return super::catalog::ollama_cloud_key(self.endpoint.as_deref()?);
        }
        let protocol = match self.adapter.as_str() {
            "deepseek-chat" | "cerebras" => WireProtocol::OpenAiChat,
            adapter => WireProtocol::from_name(adapter)?,
        };
        let url = self.endpoint_url().ok().and_then(|s| Url::parse(s).ok());
        super::catalog::default_env_var(
            EnginePresetId::from_kind(&self.adapter),
            protocol,
            url.as_ref(),
        )
    }

    pub fn endpoint_url(&self) -> Result<&str, ModelError> {
        self.endpoint
            .as_deref()
            .or(match self.adapter.as_str() {
                "deepseek-chat" => Some("https://api.deepseek.com"),
                "qwen-omni-realtime"
                    if !self
                        .model
                        .as_deref()
                        .is_some_and(|m| m.starts_with("qwen3.8")) =>
                {
                    Some("wss://dashscope.aliyuncs.com")
                }
                "gemini-live" => Some("wss://generativelanguage.googleapis.com"),
                "openai-realtime" => Some("wss://api.openai.com/v1/realtime"),
                "gemini-http" | "gemini-decisions" => {
                    Some("https://generativelanguage.googleapis.com")
                }
                "openai-compat"
                | "openai-responses"
                | "openai-decisions"
                | "openai-transcription"
                | "openai-transcribe"
                | "openai-stt" => Some("https://api.openai.com/v1"),
                "anthropic" => Some("https://api.anthropic.com/v1"),
                "cerebras" => Some("https://api.cerebras.ai/v1"),
                "sglang-omni" => Some("http://127.0.0.1:30000/v1"),
                "ollama" => Some("http://127.0.0.1:11434"),
                "vla-msgpack" => Some("ws://127.0.0.1:8765/ws"),
                "vlx" | "systemone" | "os_then_vlx" => Some("http://127.0.0.1:8000/v1/systemone"),
                _ => None,
            })
            .ok_or_else(|| ModelError::Config("A model endpoint is required".into()))
    }

    pub fn probe_url(&self) -> Result<Url, ModelError> {
        let raw = self.endpoint_url()?;
        if self.adapter == "gemini-live" {
            brain::gemini_live::endpoint(raw)
        } else if self.adapter == "openai-realtime" {
            wire::realtime::route(self)
        } else if self.adapter == "qwen-omni-realtime" {
            brain::qwen_omni_realtime::route(self)
        } else {
            brain::transport::parse_endpoint(raw)
        }
    }
}

/// A diagnostic uses one upgrade with no reconnect, media, user prefix or tools.
/// Keep credential resolution and the provider's response inside this boundary.
pub async fn authenticate_realtime(
    provider: &crate::config::ProviderConfig,
    store: &dyn crate::config::CredentialsStore,
) -> bool {
    if !matches!(
        provider.profile().adapter.as_str(),
        "gemini-live" | "openai-realtime" | "qwen-omni-realtime"
    ) {
        return false;
    }
    crate::diagnostics::probe_routed(provider, store)
        .await
        .is_ok_and(|report| report.authenticated == Some(true))
}

/// An upgrade establishes reachability. Only the protocol acknowledgement
/// confirms a usable session. Non-realtime sockets have no such check.
pub(crate) async fn probe_socket(
    profile: &ProfileConfig,
    vision: brain::Vision,
    url: Url,
    key: Option<&str>,
    timeout: Duration,
) -> Result<Option<bool>, ModelError> {
    use brain::transport::{receive_live, send};
    use tokio::time::{Instant, timeout_at};
    let transport = if profile.adapter == "gemini-live" {
        Transport::new(url.as_str(), key, "x-goog-api-key")?
    } else {
        Transport::realtime(url, key)?
    };
    let deadline = Instant::now() + timeout;
    let mut socket = timeout_at(deadline, transport.connect(""))
        .await
        .map_err(|_| ModelError::DeadlineExceeded)??;
    let configure = async {
        match profile.adapter.as_str() {
            "gemini-live" => {
                let (_, model) = brain::gemini_live::route(profile)?;
                let setup = serde_json::json!({"setup":{
                    "model":format!("models/{model}"),
                    "generationConfig":brain::gemini_http::generation_config(profile, Some(vision))?
                }});
                send(&mut socket, setup).await?;
                let ack = receive_live(&mut socket).await?;
                Ok(Some(
                    ack.is_some_and(|msg| msg["setupComplete"].is_object()),
                ))
            }
            "openai-realtime" => wire::realtime::configure(&mut socket, serde_json::json!({}))
                .await
                .map(|_| Some(true)),
            "qwen-omni-realtime" => {
                brain::qwen_omni_realtime::configure(&mut socket, serde_json::json!({}))
                    .await
                    .map(|_| Some(true))
            }
            _ => Ok(None),
        }
    };
    let result = timeout_at(deadline, configure).await;
    let _ = timeout_at(deadline, socket.close(None)).await;
    Ok(match result {
        Ok(Ok(accepted)) => accepted,
        _ => Some(false),
    })
}

fn secret(variable: &str) -> Option<SecretValue> {
    env::var(variable)
        .ok()
        .map(SecretValue::new)
        .filter(|s| !s.expose().trim().is_empty())
        .or_else(|| {
            let home = env::home_dir()?;
            crate::config::EnvFileStore::new(home.join(".config/deskdive/env"))
                .lookup(variable)
                .ok()
                .flatten()
        })
}

pub fn credential_present(variable: &str) -> bool {
    secret(variable).is_some()
}

/// Test the same network path as the WebSocket transport without sending a request.
pub async fn endpoint_reachable(url: &Url) -> bool {
    matches!(
        tokio::time::timeout(
            std::time::Duration::from_secs(3),
            brain::transport::connect_tcp(url)
        )
        .await,
        Ok(Ok(_))
    )
}

fn resolve_key(name: &str, profile: &ProfileConfig) -> Result<Option<SecretValue>, ModelError> {
    let Some(variable) = profile.credential_env() else {
        return Ok(None);
    };
    secret(variable)
        .map(Some)
        .ok_or_else(|| ModelError::MissingEnv {
            variable: variable.into(),
            profile: name.into(),
        })
}

struct DisabledVerify;

impl Verify for DisabledVerify {
    fn assess(&self, _ctx: Ctx, _check: Check) -> BoxFuture<'static, Result<Verdict, ModelError>> {
        async {
            Ok(Verdict::Uncertain {
                reason: "Verification disabled".into(),
            })
        }
        .boxed()
    }
}

// Keep the resolved timeout with the bound Brain, independent of the
// lifetime of its stream and any other role sharing the same provider.
struct RoutedBrain {
    client: Arc<dyn Brain>,
    timeout: Duration,
}

impl Brain for RoutedBrain {
    fn check_memory_reload(&self) -> Result<(), crate::models::ModelError> {
        self.client.check_memory_reload()
    }
    fn supports_pointing(&self) -> bool {
        self.client.supports_pointing()
    }

    fn turn_timeout(&self) -> Option<Duration> {
        Some(self.timeout)
    }

    fn retire_session<'a>(&'a self, session_id: &'a str) -> BoxFuture<'a, ()> {
        self.client.retire_session(session_id)
    }

    fn usage(&self) -> brain::Usage {
        self.client.usage()
    }

    fn open(&self, ctx: Ctx, input: Input<BrainInput>) -> Output<BrainEvent> {
        self.client.open(ctx, input)
    }
}

struct Selected {
    stream_sentences: bool,
    profile: ProfileConfig,
    key: Option<SecretValue>,
    gateway: Option<Arc<aggregate::Gateway>>,
    billing: Billing,
    vision: brain::Vision,
}

impl Transport {
    pub(super) fn with_http_headers(mut self, billing: &Billing) -> Self {
        if !self.websocket()
            && let Some(route) = billing.route()
        {
            self.public_http_headers.clone_from(&route.http_headers);
        }
        self
    }
}

impl Selected {
    fn builtin(name: &str) -> Self {
        Self {
            stream_sentences: false,
            profile: ProfileConfig::new(name),
            key: None,
            gateway: None,
            billing: Billing::default(),
            vision: brain::Vision::default(),
        }
    }

    // Resolve credentials and endpoint using the original preset before adapting
    // a shared compatible provider to each role's wire protocol.
    fn for_role(&self, adapter: &str) -> Result<std::borrow::Cow<'_, ProfileConfig>, ModelError> {
        if !matches!(
            self.profile.adapter.as_str(),
            "openai-compat" | "sglang-omni"
        ) {
            return Ok(std::borrow::Cow::Borrowed(&self.profile));
        }
        let mut profile = self.profile.clone();
        profile.endpoint = Some(profile.endpoint_url()?.to_owned());
        profile.api_key_env = profile.credential_env().map(str::to_owned);
        profile.adapter = adapter.into();
        Ok(std::borrow::Cow::Owned(profile))
    }

    fn key(&self) -> Option<&str> {
        self.key.as_ref().map(SecretValue::expose)
    }

    fn chat_wire(&self) -> Result<(Protocol, Transport), ModelError> {
        let profile = &self.profile;
        if matches!(profile.adapter.as_str(), "anthropic" | "ollama")
            && profile.model_id().is_none()
        {
            return Err(ModelError::Config(format!(
                "{} requires a model",
                profile.adapter
            )));
        }
        let codec = match profile.adapter.as_str() {
            "anthropic" => Protocol::Anthropic {
                thinking: brain::anthropic::thinking(profile)?,
            },
            "ollama" => Protocol::Ollama {
                think: brain::ollama::think(profile)?,
            },
            "deepseek-chat" => Protocol::DeepSeek(brain::deepseek::Mode::new(profile)),
            "openai-compat" => Protocol::OpenAI {
                effort: profile
                    .reasoning_effort
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned),
                disable_thinking: brain::transport::disable_thinking(profile),
            },
            _ => return Err(ModelError::Config("Unknown brain adapter".into())),
        };
        let header = if matches!(codec, Protocol::Anthropic { .. }) {
            "x-api-key"
        } else {
            "authorization"
        };
        Ok((
            codec,
            Transport::new(profile.endpoint_url()?, self.key(), header)?,
        ))
    }

    fn http_brain<C: bounded::Codec>(
        &self,
        (codec, transport): (C, Transport),
        motor: brain::MotorMode,
        blocks: bool,
    ) -> Result<Arc<dyn Brain>, ModelError> {
        let client = bounded::Client::create(
            codec,
            transport.with_http_headers(&self.billing),
            &self.profile,
            motor,
            self.vision.clone(),
        )?;
        Ok(Arc::new(client.routed(
            self.billing.clone(),
            blocks,
            self.stream_sentences,
        )))
    }
}

/// Resolve credentials and construct each selected gateway once. A caller
/// can build a replacement bundle before dropping the currently active one.
pub fn build_models(config: &RoutingConfig) -> Result<ModelBundle, ModelError> {
    let routes = &config.routing;
    let mut active = BTreeMap::new();
    for name in [&routes.speech, &routes.brain, &routes.motor, &routes.verify] {
        if active.contains_key(name) {
            continue;
        }
        let profile = config.profile(name)?;
        validate(&profile)?;
        let key = resolve_key(name, &profile)?;
        let gateway = if profile.adapter == "aggregate" {
            Some(aggregate::Gateway::build_with_lifecycle(
                &profile,
                key.as_ref().map(SecretValue::expose),
                Billing::default(),
                profile.lifecycle.unwrap_or_default(),
            )?)
        } else {
            None
        };
        active.insert(
            name,
            Selected {
                stream_sentences: false,
                profile,
                key,
                gateway,
                billing: Billing::default(),
                vision: brain::Vision::default(),
            },
        );
    }
    let selected = &active[&routes.verify];
    let profile = selected.for_role("cloud-verify")?;
    let verifier: Arc<dyn Verify> = match &selected.gateway {
        Some(g) => g.with_verify_roi(config.verify_roi),
        None if profile.adapter == "disabled" => {
            if config.verify_roi.is_some() {
                return Err(ModelError::Config(
                    "A verification region requires a local verification policy".into(),
                ));
            }
            Arc::new(DisabledVerify)
        }
        None => verify::policy(&profile, selected.key(), config.verify_roi)?,
    };
    assemble_bundle(
        &active[&routes.speech],
        &active[&routes.brain],
        &active[&routes.motor],
        Arc::new(NoopDecider),
        verifier,
        !matches!(profile.adapter.as_str(), "disabled" | "os"),
        None,
    )
}

pub fn build_models_for_app(
    app: &crate::config::AppConfig,
    store: &dyn crate::config::CredentialsStore,
) -> Result<ModelBundle, ModelError> {
    super::RoutePlan::resolve(app, &super::Catalog::builtin())?.bind(app, store, None)
}

impl super::ResolvedRoute {
    fn same_wire(&self, other: &Self) -> bool {
        self.provider_name == other.provider_name
            && self.endpoint == other.endpoint
            && self.protocol == other.protocol
            && self.model == other.model
            && self.credential == other.credential
            && self.timeout_secs == other.timeout_secs
            && self.vision_max_edge == other.vision_max_edge
            && self.http_headers == other.http_headers
            && self.transcription_language == other.transcription_language
    }
}

impl super::RoutePlan {
    pub fn bind(
        &self,
        app: &crate::config::AppConfig,
        store: &dyn crate::config::CredentialsStore,
        meter: Option<SessionMeter>,
    ) -> Result<ModelBundle, ModelError> {
        let meter = meter.unwrap_or_else(|| SessionMeter::new(app.control.max_session_micro_usd));
        self.bind_with_pending(app, store, &meter, &Arc::default())
    }

    /// Pass the same meter and pending lock to the foreground relay.
    pub fn bind_with_pending<'a>(
        &'a self,
        app: &crate::config::AppConfig,
        store: &dyn crate::config::CredentialsStore,
        meter: &SessionMeter,
        pending: &Arc<tokio::sync::Mutex<()>>,
    ) -> Result<ModelBundle, ModelError> {
        app.validate()?;
        let billing_for = |route: &super::ResolvedRoute| {
            // Compatible providers select the transcription adapter in for_role.
            let transcription = route.role == super::CapabilityRole::Speech
                && matches!(
                    route.protocol,
                    WireProtocol::OpenAiTranscribe | WireProtocol::OpenAiChat
                );
            let mut route = std::borrow::Cow::Borrowed(route);
            if !transcription && route.transcription_language.is_some() {
                route.to_mut().transcription_language = None;
            }
            Billing::new(&route, meter, pending)
        };
        let mut gateways: Vec<(&super::ResolvedRoute, Arc<aggregate::Gateway>)> = Vec::new();
        let mut select = |route: &'a super::ResolvedRoute| -> Result<Selected, ModelError> {
            let mut provider = app
                .providers
                .get(&route.provider_name)
                .ok_or_else(|| ModelError::Config("Unknown route provider".into()))?
                .clone();
            route.project_provider(&mut provider);
            let vision = brain::Vision::from(&provider);
            let mut profile = provider.profile();
            if route.role == super::CapabilityRole::Motor {
                profile.apply_grounding(&app.control);
            }
            profile.adapter = match (route.protocol, route.engine) {
                (WireProtocol::OpenAiChat, EnginePresetId::DeepSeek) => "deepseek-chat",
                (protocol, _) => protocol.profile_adapter(),
            }
            .into();
            validate(&profile)?;
            let (key, _) = store.resolve(&provider)?;
            let billing = billing_for(route);
            let gateway = if route.protocol == WireProtocol::Aggregate {
                if let Some((_, gateway)) = gateways.iter().find(|(r, _)| r.same_wire(route)) {
                    Some(gateway.clone())
                } else {
                    let gateway = aggregate::Gateway::build_with_lifecycle(
                        &profile,
                        key.as_ref().map(SecretValue::expose),
                        billing.clone(),
                        profile.lifecycle.unwrap_or_default(),
                    )?;
                    gateways.push((route, gateway.clone()));
                    Some(gateway)
                }
            } else {
                None
            };
            Ok(Selected {
                stream_sentences: app.voice_output.enabled && app.voice_output.stream_sentences,
                profile,
                key,
                gateway,
                billing,
                vision,
            })
        };

        let speech = match &self.speech {
            SpeechPlan::Disabled => Selected::builtin("disabled"),
            SpeechPlan::Passthrough => Selected::builtin("passthrough"),
            SpeechPlan::Remote(r) => select(r)?,
        };
        let brain = match &self.brain {
            BrainPlan::Disabled => Selected::builtin("disabled"),
            BrainPlan::Remote(r) => select(r)?,
        };
        let motor = match &self.motor {
            MotorPlan::Direct => Selected::builtin("direct"),
            MotorPlan::Remote(r) => select(r)?,
        };
        let local = LocalDecider {
            wake_words: if app.control.wake_enabled {
                app.control.wake_words.clone()
            } else {
                Vec::new()
            },
        };
        let mut remote = None;
        let decider: Arc<dyn Decider> = match &self.decide {
            DecisionPlan::Disabled => Arc::new(NoopDecider),
            DecisionPlan::Local => Arc::new(local),
            DecisionPlan::Composite {
                remote: route,
                local_first,
            } => {
                let adapter = select(route)?;
                let client =
                    decider::bind(&adapter.profile, adapter.key(), adapter.billing.clone())?;
                remote = Some((route, client.clone()));
                if *local_first {
                    Arc::new(decider::CompositeDecider::new(local, Some(client)))
                } else {
                    client
                }
            }
        };

        let roi = app.control.verify_roi;
        let verifier: Arc<dyn Verify> = match &self.verify {
            VerificationPlan::Disabled => Arc::new(DisabledVerify),
            VerificationPlan::OsOnly => Arc::new(verify::Os(roi)),
            VerificationPlan::Remote(route) | VerificationPlan::OsThenRemote(route) => {
                if !route.capabilities.decision_vision {
                    return Err(ModelError::Config(
                        "Verification requires a visual decision route".into(),
                    ));
                }
                if route.protocol == WireProtocol::Aggregate {
                    select(route)?.gateway.unwrap().with_verify_roi(roi)
                } else {
                    // Reuse the connection pool while settling each role separately.
                    let client =
                        if let Some((_, shared)) = remote.filter(|(r, _)| r.same_wire(route)) {
                            shared.with_billing(billing_for(route))
                        } else {
                            let adapter = select(route)?;
                            decider::bind(&adapter.profile, adapter.key(), adapter.billing.clone())?
                        };
                    Arc::new(verify::Visual {
                        decider: client,
                        os_first: matches!(self.verify, VerificationPlan::OsThenRemote(_)),
                        roi,
                    })
                }
            }
        };
        assemble_bundle(
            &speech,
            &brain,
            &motor,
            decider,
            verifier,
            !matches!(
                self.verify,
                VerificationPlan::Disabled | VerificationPlan::OsOnly
            ),
            Some(&app.control),
        )
    }
}

fn assemble_bundle(
    speech_route: &Selected,
    brain_route: &Selected,
    motor_route: &Selected,
    decider: Arc<dyn Decider>,
    verify: Arc<dyn Verify>,
    visual_verification: bool,
    control: Option<&ControlSettings>,
) -> Result<ModelBundle, ModelError> {
    let blocks = control.is_some();
    let speech_profile = speech_route.for_role("openai-transcribe")?;
    let brain_profile = brain_route.for_role("openai-compat")?;
    let motor_profile = motor_route.for_role("openai-grounding")?;
    let motor_mode = match motor_profile.adapter.as_str() {
        "direct" => brain::MotorMode::Direct,
        "openai-grounding" | "vla-msgpack" => brain::MotorMode::Grounded,
        _ => brain::MotorMode::Unspecified,
    };
    let speech: Arc<dyn super::Speech> = match &speech_route.gateway {
        Some(g) => speech::with_voice_gate(g.clone()),
        None if speech_profile.adapter == brain_profile.adapter
            && matches!(
                speech_profile.adapter.as_str(),
                "gemini-live" | "openai-realtime"
            ) =>
        {
            let same_route = if speech_profile.adapter == "gemini-live" {
                brain::gemini_live::route(&speech_profile)?
                    == brain::gemini_live::route(&brain_profile)?
            } else {
                wire::realtime::route(&speech_profile)? == wire::realtime::route(&brain_profile)?
            };
            if !same_route {
                return Err(ModelError::Config("Gemini Live or Realtime speech and brain must use the same endpoint and model. Select passthrough for microphone input.".into()));
            }
            speech::with_voice_gate(Arc::new(speech::Passthrough))
        }
        None => speech::bind(
            &speech_profile,
            speech_route.key(),
            speech_route.billing.clone(),
        )?,
    };

    let key = brain_route.key();
    let billing = brain_route.billing.clone();
    let vision = brain_route.vision.clone();
    let protocol =
        brain_route.billing.route().map(|r| r.protocol).or_else(|| {
            match brain_profile.adapter.as_str() {
                "deepseek-chat" | "cerebras" => Some(WireProtocol::OpenAiChat),
                name => WireProtocol::from_name(name),
            }
        });
    let mut declared = billing.route().map_or_else(
        || {
            protocol
                .map(|p| p.brain_declaration(brain_profile.tools, brain_profile.duplex))
                .unwrap_or_default()
        },
        |route| route.capabilities.declared,
    );
    if brain_profile.tools == Some(false)
        || billing
            .route()
            .is_some_and(|r| !r.capabilities.structured_tools)
    {
        declared.structured_tools = super::StructuredTools::None;
    }
    let brain: Arc<dyn Brain> = match protocol {
        // The legacy gateway always advertises actions in its Brain envelope.
        Some(WireProtocol::Aggregate)
            if declared.structured_tools == super::StructuredTools::None =>
        {
            return Err(ModelError::Config(
                "Aggregate Brain requires structured tools".into(),
            ));
        }
        Some(WireProtocol::Aggregate) => brain_route
            .gateway
            .as_ref()
            .unwrap()
            .brain(motor_mode, blocks),
        Some(WireProtocol::OpenAiRealtime) => {
            Arc::new(
                wire::realtime::OpenAiRealtime::client(&brain_profile, key, motor_mode, false)?
                    .routed(billing, blocks, declared.structured_tools),
            )
        }
        Some(WireProtocol::DashScopeRealtime) => Arc::new(
            brain::qwen_omni_realtime::DashScopeRealtime::client(&brain_profile, key, motor_mode)?
                .routed(billing, blocks, declared.structured_tools),
        ),
        Some(WireProtocol::GeminiLive) => {
            Arc::new(
                brain::gemini_live::Live::with_motor(&brain_profile, key, motor_mode, vision)?
                    .routed(billing, blocks, declared.structured_tools),
            )
        }
        Some(WireProtocol::VllmOmniRealtime) => Arc::new(
            wire::vllm_omni::client(&brain_profile, key, motor_mode)?.routed(
                billing,
                blocks,
                declared.structured_tools,
            ),
        ),
        Some(WireProtocol::SglangOmniRealtime) => Arc::new(
            wire::sglang_omni::client(&brain_profile, key, motor_mode)?.routed(
                billing,
                blocks,
                declared.structured_tools,
            ),
        ),
        Some(WireProtocol::GeminiHttp) => brain_route.http_brain(
            brain::gemini_http::GeminiHttp::wire(&brain_profile, key)?,
            motor_mode,
            blocks,
        )?,
        Some(WireProtocol::OpenAiResponses) => brain_route.http_brain(
            brain::responses::Responses::wire(&brain_profile, key)?,
            motor_mode,
            blocks,
        )?,
        _ if brain_profile.adapter == "disabled" => brain::build(&brain_profile, None)?,
        _ if billing
            .route()
            .is_some_and(|route| !route.http_headers.is_empty()) =>
        {
            brain_route.http_brain(brain_route.chat_wire()?, motor_mode, blocks)?
        }
        _ => Arc::new(
            brain::chat::Chat::new_with_motor(&brain_profile, key, motor_mode, vision)?.routed(
                billing,
                blocks,
                brain_route.stream_sentences,
            ),
        ),
    };
    let timeout = brain_route
        .billing
        .route()
        .map(|route| route.timeout_secs)
        .or(brain_profile.timeout_secs)
        .filter(|_| !brain::is_disabled(&brain));
    Ok(ModelBundle {
        speech,
        brain: match timeout {
            Some(secs) => Arc::new(RoutedBrain {
                client: brain,
                timeout: Duration::from_secs(secs),
            }),
            None => brain,
        },
        decider,
        verify,
        motor: match &motor_route.gateway {
            Some(g) => g.clone(),
            None => motor::bind(
                &motor_profile,
                motor_route.key(),
                motor_route.billing.clone(),
            )?,
        },
        capabilities: ModelCapabilities {
            speech_input: speech_profile.adapter != "disabled",
            brain_audio_input: declared.audio_input.is_some(),
            brain_audio_output: declared.audio_output.is_some(),
            brain_video: declared.vision_input == super::VisionInput::Streaming,
            continuous_motor: matches!(motor_profile.adapter.as_str(), "vla-msgpack" | "aggregate"),
            visual_verification,
            declared,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v1_compatibility_projection_keeps_grounding_settings_on_the_motor_only() {
        let config = RoutingConfig::from_toml_str(
            r#"
            version=1
            [routing]
            brain="local"
            motor="local"
            [providers.local]
            kind="openai-compat"
            model="fixture"
            endpoint="http://127.0.0.1:8001/v1"
            [control]
            grounding_space="pixel"
            grounding_max_tokens=64
            vision_format="jpeg"
            grounding_format="answer_tag"
            grounding_refine="auto"
        "#,
        )
        .unwrap();
        let motor = &config.profiles[&config.routing.motor];
        assert_eq!(
            motor.grounding_space,
            Some(crate::config::GroundingSpace::Pixel)
        );
        assert_eq!(motor.grounding_max_tokens, Some(64));
        assert_eq!(
            motor.vision_format,
            Some(crate::config::VisionImageFormat::Jpeg)
        );
        assert_eq!(
            motor.grounding_format,
            Some(crate::config::GroundingReplyFormat::AnswerTag)
        );
        assert_eq!(
            motor.grounding_refine,
            Some(crate::config::GroundingRefineMode::Auto)
        );
        let brain = &config.profiles[&config.routing.brain];
        assert!(brain.grounding_space.is_none());
        assert!(brain.grounding_max_tokens.is_none());
    }

    #[test]
    fn resolved_credentials_are_redacted() {
        let mut selected = Selected::builtin("disabled");
        selected.key = Some(SecretValue::new("hidden"));
        assert_eq!(selected.key(), Some("hidden"));
        assert_eq!(format!("{:?}", selected.key), "Some([REDACTED])");
    }
}

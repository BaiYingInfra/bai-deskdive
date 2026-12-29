//! Shared HTTP and image handling for the two visual model roles.
use base64::{Engine, engine::general_purpose::STANDARD};
use image::{
    ImageEncoder, RgbaImage,
    codecs::{jpeg::JpegEncoder, png::PngEncoder},
    imageops,
};
use serde_json::{Value, json};

use crate::config::VisionImageFormat;
use crate::models::{
    ModelError, ProfileConfig,
    brain::{
        deepseek, openai_compat,
        transport::{self, Transport},
    },
    exchange::{bounded::request_timeout, usage::Billing},
};

#[derive(Clone)]
pub struct Http {
    transport: Transport,
    pub(in crate::models) model: Option<String>,
    billing: Billing,
    timeout_secs: Option<u64>,
    pub vision_max_edge: Option<u32>,
    anthropic: bool,
    chat_path: &'static str,
    pub(in crate::models) chat_options: Value,
}

impl Http {
    pub fn chat(profile: &ProfileConfig, key: Option<&str>) -> Result<Self, ModelError> {
        let mut client = Self::new(profile, key, profile.endpoint_url()?)?;
        if profile.adapter == "openai-grounding"
            && let Some(limit) = profile.grounding_max_tokens
        {
            if limit == 0 {
                return Err(ModelError::Config(
                    "Grounding token limit must be positive".into(),
                ));
            }
            client.chat_options["max_tokens"] = json!(limit);
        }
        if profile.adapter == "deepseek-chat" {
            deepseek::Mode::new(profile).configure(&mut client.chat_options);
        } else {
            if transport::disable_thinking(profile) {
                client.chat_options["chat_template_kwargs"] =
                    json!({"enable_thinking":false, "thinking":false});
            }
            if let Some(cache) = &profile.cache {
                openai_compat::cache(&mut client.chat_options, cache);
            }
        }
        Ok(client)
    }

    pub fn new(profile: &ProfileConfig, key: Option<&str>, base: &str) -> Result<Self, ModelError> {
        let mut endpoint = transport::parse_endpoint(base)?;
        if !matches!(endpoint.scheme(), "http" | "https") {
            return Err(ModelError::Config("Invalid HTTP vision endpoint".into()));
        }
        let adapter = profile.adapter.as_str();
        if endpoint.path() == "/"
            && !matches!(
                adapter,
                "ollama" | "deepseek-chat" | "gemini-http" | "gemini-decisions"
            )
        {
            endpoint.set_path("/v1");
        }
        let header = match adapter {
            "anthropic" => "x-api-key",
            "gemini-http" | "gemini-decisions" => "x-goog-api-key",
            _ => "authorization",
        };
        // A compatible grounder may be configured with a complete custom URL.
        let chat_path = if adapter == "deepseek-chat"
            || endpoint.path().trim_end_matches('/').ends_with("/v1")
        {
            "/chat/completions"
        } else {
            ""
        };
        Ok(Self {
            transport: Transport::new(endpoint.as_str(), key, header)?,
            model: profile.model.clone(),
            billing: Billing::default(),
            timeout_secs: profile.timeout_secs,
            vision_max_edge: profile.vision_max_edge,
            anthropic: adapter == "anthropic",
            chat_path,
            chat_options: json!({"stream":false}),
        })
    }

    pub fn with_billing(mut self, billing: Billing) -> Self {
        if let Some(route) = billing.route() {
            self.vision_max_edge = route.vision_max_edge;
        }
        self.transport = self.transport.with_http_headers(&billing);
        self.billing = billing;
        self
    }

    pub fn accepts_decision_images(&self) -> bool {
        self.billing
            .route()
            .is_none_or(|route| route.capabilities.decision_vision)
    }

    pub async fn post(&self, path: &str, body: Value) -> Result<Value, ModelError> {
        tokio::time::timeout(
            request_timeout(&self.billing, self.timeout_secs),
            self.send(path, body),
        )
        .await
        .map_err(|_| ModelError::DeadlineExceeded)?
    }

    async fn send(&self, path: &str, body: Value) -> Result<Value, ModelError> {
        let mut request = self.transport.post(path);
        if self.anthropic {
            request = request.header("anthropic-version", "2023-06-01");
        }
        let _reservation = self.billing.reserve_http().await?;
        let response = request.json(&body).send().await.map_err(transport_error)?;
        let status = response.status();
        let body = response.json::<Value>().await;
        if let Ok(reply) = &body {
            let usage = &reply["usage"];
            if usage["total_input_tokens"].is_u64() {
                self.billing.settle_usage(&json!({
                    "input_tokens":usage["total_input_tokens"],
                    "output_tokens":usage["total_output_tokens"],
                }));
            } else {
                self.billing.settle_json(reply);
            }
        }
        if !status.is_success() {
            let message = format!("Vision HTTP {status}");
            return Err(match status.as_u16() {
                408 | 429 | 502..=504 => ModelError::Transport(message),
                _ => ModelError::Unavailable(message),
            });
        }
        let response = body.map_err(transport_error)?;
        if let Some(ms) = response
            .pointer("/usage/latency_ms")
            .and_then(Value::as_f64)
            && ms >= 0.
        {
            super::telemetry::record(|trace| trace.server_latency_ms = Some(ms));
        }
        Ok(response)
    }

    pub async fn structured(
        &self,
        prompt: String,
        images: Vec<String>,
    ) -> Result<Value, ModelError> {
        match self.completion(prompt, images, true).await? {
            Value::String(text) => parse_json(&text),
            content @ (Value::Object(_) | Value::Array(_)) => Ok(content),
            _ => Err(ModelError::Protocol("Missing vision answer".into())),
        }
    }

    pub(super) async fn completion(
        &self,
        prompt: String,
        images: Vec<String>,
        json_object: bool,
    ) -> Result<Value, ModelError> {
        let mut content = vec![json!({"type": "text", "text": prompt})];
        content.extend(
            images
                .into_iter()
                .map(|url| json!({"type":"image_url", "image_url":{"url":url}})),
        );
        let mut body = self.chat_options.clone();
        body["messages"] = json!([{"role":"user","content":content}]);
        if json_object {
            body["response_format"] = json!({"type":"json_object"});
        }
        body["temperature"] = json!(0);
        if let Some(model) = &self.model {
            body["model"] = json!(model);
        }
        let mut response = self.post(self.chat_path, body).await?;
        if response.get("choices").is_none() {
            // Some local endpoints return the requested JSON object directly.
            return Ok(response);
        }
        let choice = &response["choices"][0];
        if response["choices"]
            .as_array()
            .is_none_or(|choices| choices.len() != 1)
            || (!choice["finish_reason"].is_null() && choice["finish_reason"] != "stop")
            || !choice["message"]["refusal"].is_null()
            || !choice["message"]["function_call"].is_null()
            || choice["message"]
                .get("tool_calls")
                .is_some_and(|v| !v.is_null() && v.as_array().is_none_or(|calls| !calls.is_empty()))
        {
            return Err(ModelError::Protocol("Incomplete vision answer".into()));
        }
        response
            .pointer_mut("/choices/0/message/content")
            .map(Value::take)
            .ok_or_else(|| ModelError::Protocol("Missing vision answer".into()))
    }
}

pub(super) fn answer_text(text: &str) -> Result<&str, ModelError> {
    const MAX_REASONING_BYTES: usize = 16 * 1024;
    let text = text.trim();
    // A template can supply the opening tag before generation starts.
    let Some((reasoning, answer)) = text.split_once("</think>") else {
        return Ok(text);
    };
    let reasoning = reasoning.strip_prefix("<think>").unwrap_or(reasoning);
    if reasoning.len() > MAX_REASONING_BYTES
        || reasoning.contains("<think>")
        || answer.contains("</think>")
        || answer.contains("<think>")
        || text.starts_with(['{', '[', '`'])
    {
        return Err(ModelError::Protocol("Invalid vision reasoning".into()));
    }
    Ok(answer.trim_start())
}

pub fn parse_json(text: &str) -> Result<Value, ModelError> {
    let text = answer_text(text)?;
    let text = text
        .strip_prefix("```json")
        .or_else(|| text.strip_prefix("```"))
        .and_then(|s| s.strip_suffix("```"))
        .unwrap_or(text);
    serde_json::from_str(text)
        .map_err(|_| ModelError::Protocol("Expected a JSON vision answer".into()))
}

fn transport_error(err: reqwest::Error) -> ModelError {
    if err.is_decode() {
        ModelError::Protocol("Invalid vision JSON".into())
    } else if err.is_connect() && !err.is_timeout() {
        ModelError::Unavailable("Cannot connect to vision endpoint".into())
    } else {
        ModelError::Transport(err.without_url().to_string())
    }
}

pub fn png_url(frame: &RgbaImage, limit: u32) -> Result<(String, (u32, u32)), ModelError> {
    image_url(frame, limit, VisionImageFormat::Png)
}

pub(super) fn image_url(
    frame: &RgbaImage,
    limit: u32,
    format: VisionImageFormat,
) -> Result<(String, (u32, u32)), ModelError> {
    let edge = frame.width().max(frame.height());
    if frame.is_empty() || limit == 0 {
        return Err(ModelError::Config("Invalid vision dimensions".into()));
    }
    let resized;
    let frame = if edge > limit {
        let scale = |n| (f64::from(n) * f64::from(limit) / f64::from(edge)).round() as u32;
        resized = imageops::resize(
            frame,
            scale(frame.width()).max(1),
            scale(frame.height()).max(1),
            imageops::FilterType::Triangle,
        );
        &resized
    } else {
        frame
    };
    let mut encoded = Vec::new();
    let mime = match format {
        VisionImageFormat::Png => {
            PngEncoder::new(&mut encoded)
                .write_image(
                    frame,
                    frame.width(),
                    frame.height(),
                    image::ExtendedColorType::Rgba8,
                )
                .map_err(|_| ModelError::Config("Cannot encode observation as PNG".into()))?;
            "image/png"
        }
        VisionImageFormat::Jpeg => {
            JpegEncoder::new_with_quality(&mut encoded, 95)
                .encode_image(frame)
                .map_err(|_| ModelError::Config("Cannot encode observation as JPEG".into()))?;
            "image/jpeg"
        }
    };
    let mut data = format!("data:{mime};base64,");
    STANDARD.encode_string(encoded, &mut data);
    Ok((data, frame.dimensions()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reasoning_is_bounded_and_only_one_complete_answer_is_accepted() {
        let text = |reason: &str| format!("{reason}</think>\n[1,1]");
        assert_eq!(
            parse_json(&text("looking at the toolbar")).unwrap(),
            json!([1, 1])
        );
        assert!(parse_json(&text(&"x".repeat(16 * 1024 + 1))).is_err());
        assert!(parse_json("text</think>[1,1] [2,2]").is_err());
        assert!(parse_json("text</think>").is_err());
    }
}

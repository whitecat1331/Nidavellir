use anyhow::{Result, anyhow};
use collections::{HashMap, IndexMap};
use credentials_provider::CredentialsProvider;
use deepseek::DEEPSEEK_API_URL;

use futures::Stream;
use futures::{FutureExt, StreamExt, future::BoxFuture, stream::BoxStream};
use gpui::{App, AppContext, AsyncApp, Context, Entity, SharedString, Task};
use http_client::{CustomHeaders, HttpClient};
use language_model::{
    ApiKeyConfiguration, ApiKeyState, AuthenticateError, EnvVar, IconOrSvg, LanguageModel,
    LanguageModelClient, LanguageModelCompletionError, LanguageModelCompletionEvent,
    LanguageModelCompletionStream, LanguageModelEffortLevel, LanguageModelId, LanguageModelName,
    LanguageModelProvider, LanguageModelProviderId, LanguageModelProviderName,
    LanguageModelProviderState, LanguageModelRequest, LanguageModelToolChoice,
    LanguageModelToolChoiceSupport, LanguageModelToolResultContent, LanguageModelToolUse,
    MessageContent, ModelRateLimiters, ProviderSettingsView, RateLimiter, Role, StopReason,
    TokenUsage, env_var, unavailable_error,
};
pub use settings::DeepseekAvailableModel as AvailableModel;
use settings::{Settings, SettingsStore};
use std::pin::Pin;
use std::sync::{Arc, LazyLock};

use ui::IconName;

use language_model::util::{fix_streamed_json, parse_tool_arguments};

const PROVIDER_ID: LanguageModelProviderId = LanguageModelProviderId::new("deepseek");
const PROVIDER_NAME: LanguageModelProviderName = LanguageModelProviderName::new("DeepSeek");

const API_KEY_ENV_VAR_NAME: &str = "DEEPSEEK_API_KEY";
static API_KEY_ENV_VAR: LazyLock<EnvVar> = env_var!(API_KEY_ENV_VAR_NAME);

#[derive(Default)]
struct RawToolCall {
    id: String,
    name: String,
    arguments: String,
}

#[derive(Default, Clone, Debug, PartialEq)]
pub struct DeepSeekSettings {
    pub api_url: String,
    pub available_models: Vec<AvailableModel>,
    pub custom_headers: CustomHeaders,
}
pub struct DeepSeekLanguageModelProvider {
    http_client: Arc<dyn HttpClient>,
    state: Entity<State>,
    request_limiters: ModelRateLimiters,
}

pub struct State {
    api_key_state: ApiKeyState,
    credentials_provider: Arc<dyn CredentialsProvider>,
}

impl State {
    fn is_authenticated(&self) -> bool {
        self.api_key_state.has_key()
    }

    fn set_api_key(&mut self, api_key: Option<String>, cx: &mut Context<Self>) -> Task<Result<()>> {
        let credentials_provider = self.credentials_provider.clone();
        let api_url = DeepSeekLanguageModelProvider::api_url(cx);
        self.api_key_state.store(
            api_url,
            api_key,
            |this| &mut this.api_key_state,
            credentials_provider,
            cx,
        )
    }

    fn authenticate(&mut self, cx: &mut Context<Self>) -> Task<Result<(), AuthenticateError>> {
        let credentials_provider = self.credentials_provider.clone();
        let api_url = DeepSeekLanguageModelProvider::api_url(cx);
        self.api_key_state.load_if_needed(
            api_url,
            |this| &mut this.api_key_state,
            credentials_provider,
            cx,
        )
    }
}

impl DeepSeekLanguageModelProvider {
    pub fn new(
        http_client: Arc<dyn HttpClient>,
        credentials_provider: Arc<dyn CredentialsProvider>,
        cx: &mut App,
    ) -> Self {
        let state = cx.new(|cx| {
            cx.observe_global::<SettingsStore>(|this: &mut State, cx| {
                let credentials_provider = this.credentials_provider.clone();
                let api_url = Self::api_url(cx);
                this.api_key_state.handle_url_change(
                    api_url,
                    |this| &mut this.api_key_state,
                    credentials_provider,
                    cx,
                );
                cx.notify();
            })
            .detach();
            State {
                api_key_state: ApiKeyState::new(Self::api_url(cx), (*API_KEY_ENV_VAR).clone()),
                credentials_provider,
            }
        });

        Self {
            http_client,
            state,
            request_limiters: ModelRateLimiters::default(),
        }
    }

    /// Every model this provider offers, keyed by id: the built-in models,
    /// with settings entries added or overriding built-in ones.
    fn deepseek_models(&self, cx: &App) -> IndexMap<String, deepseek::Model> {
        let mut models = IndexMap::default();

        for model in [
            deepseek::Model::V4Flash,
            deepseek::Model::Flash,
            deepseek::Model::V4Pro,
        ] {
            models.insert(model.id().to_string(), model);
        }

        for available_model in &Self::settings(cx).available_models {
            models.insert(
                available_model.name.clone(),
                deepseek::Model::Custom {
                    name: available_model.name.clone(),
                    display_name: available_model.display_name.clone(),
                    max_tokens: available_model.max_tokens,
                    max_output_tokens: available_model.max_output_tokens,
                    supports_images: available_model.supports_images.unwrap_or(false),
                },
            );
        }

        models
    }

    /// The current configuration of `model`, if this provider still offers it.
    fn config(
        &self,
        model: &LanguageModel,
        cx: &App,
    ) -> Result<deepseek::Model, LanguageModelCompletionError> {
        self.deepseek_models(cx)
            .swap_remove(model.id.0.as_ref())
            .ok_or_else(|| unavailable_error(model))
    }

    fn settings(cx: &App) -> &DeepSeekSettings {
        &crate::AllLanguageModelSettings::get_global(cx).deepseek
    }

    fn api_url(cx: &App) -> SharedString {
        let api_url = &Self::settings(cx).api_url;
        if api_url.is_empty() {
            DEEPSEEK_API_URL.into()
        } else {
            SharedString::new(api_url.as_str())
        }
    }
}

impl LanguageModelProviderState for DeepSeekLanguageModelProvider {
    type ObservableEntity = State;

    fn observable_entity(&self) -> Option<Entity<Self::ObservableEntity>> {
        Some(self.state.clone())
    }
}

impl LanguageModelProvider for DeepSeekLanguageModelProvider {
    fn id(&self) -> LanguageModelProviderId {
        PROVIDER_ID
    }

    fn name(&self) -> LanguageModelProviderName {
        PROVIDER_NAME
    }

    fn icon(&self) -> IconOrSvg {
        IconOrSvg::Icon(IconName::AiDeepSeek)
    }

    fn default_model(&self, cx: &App) -> Option<LanguageModel> {
        self.deepseek_models(cx)
            .get(deepseek::Model::default().id())
            .map(language_model)
    }

    fn default_fast_model(&self, cx: &App) -> Option<LanguageModel> {
        self.deepseek_models(cx)
            .get(deepseek::Model::default_fast().id())
            .map(language_model)
    }

    fn provided_models(&self, cx: &App) -> Vec<LanguageModel> {
        self.deepseek_models(cx)
            .values()
            .map(language_model)
            .collect()
    }

    fn is_authenticated(&self, cx: &App) -> bool {
        self.state.read(cx).is_authenticated()
    }

    fn authenticate(&self, cx: &mut App) -> Task<Result<(), AuthenticateError>> {
        self.state.update(cx, |state, cx| state.authenticate(cx))
    }

    fn settings_view(&self, cx: &mut App) -> Option<ProviderSettingsView> {
        let state = self.state.read(cx);
        Some(ProviderSettingsView::ApiKey(ApiKeyConfiguration::new(
            state.api_key_state.has_key(),
            state.api_key_state.is_from_env_var(),
            state.api_key_state.env_var_name().clone(),
            "https://platform.deepseek.com/api_keys".into(),
        )))
    }

    fn set_api_key(&self, api_key: Option<String>, cx: &mut App) -> Task<Result<()>> {
        self.state
            .update(cx, |state, cx| state.set_api_key(api_key, cx))
    }
}

impl LanguageModelClient for DeepSeekLanguageModelProvider {
    fn stream_completion(
        &self,
        model: &LanguageModel,
        request: LanguageModelRequest,
        cx: &AsyncApp,
    ) -> BoxFuture<'static, Result<LanguageModelCompletionStream, LanguageModelCompletionError>>
    {
        let config = match cx.update(|cx| self.config(model, cx)) {
            Ok(config) => config,
            Err(error) => return async move { Err(error) }.boxed(),
        };
        let request_limiter = self.request_limiters.for_model(&model.id);
        let request = match into_deepseek(request, &config, config.max_output_tokens()) {
            Ok(request) => request,
            Err(error) => return async move { Err(error.into()) }.boxed(),
        };
        let stream = self.stream_deepseek_request(request, &request_limiter, cx);
        let executor = cx.background_executor().clone();

        async move {
            let mapper = DeepSeekEventMapper::new();
            Ok(language_model::stream_in_background(
                mapper.map_stream(stream.await?).boxed(),
                executor,
            ))
        }
        .boxed()
    }
}

impl DeepSeekLanguageModelProvider {
    fn stream_deepseek_request(
        &self,
        request: deepseek::Request,
        request_limiter: &RateLimiter,
        cx: &AsyncApp,
    ) -> BoxFuture<'static, Result<BoxStream<'static, Result<deepseek::StreamResponse>>>> {
        let http_client = self.http_client.clone();

        let (api_key, api_url, extra_headers) = self.state.read_with(cx, |state, cx| {
            let api_url = DeepSeekLanguageModelProvider::api_url(cx);
            let extra_headers = DeepSeekLanguageModelProvider::settings(cx)
                .custom_headers
                .clone();
            (state.api_key_state.key(&api_url), api_url, extra_headers)
        });

        let future = request_limiter.stream(async move {
            let Some(api_key) = api_key else {
                return Err(LanguageModelCompletionError::NoApiKey {
                    provider: PROVIDER_NAME,
                });
            };
            let request = deepseek::stream_completion(
                http_client.as_ref(),
                &api_url,
                &api_key,
                request,
                &extra_headers,
            );
            let response = request.await?;
            Ok(response)
        });

        async move { Ok(future.await?.boxed()) }.boxed()
    }
}

fn language_model(model: &deepseek::Model) -> LanguageModel {
    let supports_thinking = matches!(
        model,
        deepseek::Model::V4Flash | deepseek::Model::Flash | deepseek::Model::V4Pro
    );
    LanguageModel {
        supports_tools: true,
        supports_streaming_tools: true,
        supports_thinking,
        supported_effort_levels: if supports_thinking {
            Arc::new([
                LanguageModelEffortLevel {
                    name: "Low".into(),
                    value: "low".into(),
                    is_default: false,
                },
                LanguageModelEffortLevel {
                    name: "High".into(),
                    value: "high".into(),
                    is_default: true,
                },
                LanguageModelEffortLevel {
                    name: "Max".into(),
                    value: "max".into(),
                    is_default: false,
                },
            ])
        } else {
            Arc::default()
        },
        tool_choice_support: LanguageModelToolChoiceSupport::ALL,
        supports_images: model.supports_images(),
        max_output_tokens: model.max_output_tokens(),
        max_context_budget: Some(model.max_context_budget()),
        ..LanguageModel::new(
            LanguageModelId::from(model.id().to_string()),
            LanguageModelName::from(model.display_name().to_string()),
            PROVIDER_ID,
            PROVIDER_NAME,
            format!("deepseek/{}", model.id()),
            model.max_token_count(),
        )
    }
}

pub fn into_deepseek(
    request: LanguageModelRequest,
    model: &deepseek::Model,
    max_output_tokens: Option<u64>,
) -> Result<deepseek::Request> {
    let max_output_tokens = request.effective_max_output_tokens(max_output_tokens);
    if request.contains_custom_tool_input() {
        anyhow::bail!("DeepSeek does not support custom tools");
    }
    // The summarisation request must be exempt from the honest clamp failure:
    // a fully-oversized thread still has to be able to compact itself (the
    // Phase 2 byte budget bounds its body instead).
    let is_summarization = matches!(
        request.intent,
        Some(language_model::CompletionIntent::ThreadContextSummarization)
    );

    let thinking = deepseek_thinking(model, request.thinking_allowed);
    let thinking_enabled = thinking
        .as_ref()
        .is_some_and(|thinking| thinking.kind == deepseek::ThinkingType::Enabled);

    let mut messages = Vec::new();
    let mut current_reasoning: Option<String> = None;

    for message in request.messages {
        for content in message.content {
            match content {
                MessageContent::Text(text) => {
                    let should_add = if message.role == Role::User {
                        !text.trim().is_empty()
                    } else {
                        !text.is_empty()
                    };

                    if should_add {
                        match message.role {
                            Role::User => match messages.last_mut() {
                                Some(deepseek::RequestMessage::User { content }) => {
                                    content.push_part(deepseek::MessagePart::Text { text });
                                }
                                _ => messages.push(deepseek::RequestMessage::User {
                                    content: deepseek::MessageContent::Plain(text),
                                }),
                            },
                            Role::Assistant => messages.push(deepseek::RequestMessage::Assistant {
                                content: Some(text),
                                tool_calls: Vec::new(),
                                reasoning_content: current_reasoning.take(),
                            }),
                            Role::System => {
                                messages.push(deepseek::RequestMessage::System { content: text })
                            }
                        }
                    }
                }
                MessageContent::Thinking { text, .. } => {
                    // Accumulate reasoning content for next assistant message
                    current_reasoning.get_or_insert_default().push_str(&text);
                }
                MessageContent::RedactedThinking(_) => {}
                MessageContent::Image(image) => {
                    let part = deepseek::MessagePart::Image {
                        image_url: deepseek::ImageUrl {
                            url: image.to_base64_url(),
                        },
                    };
                    match messages.last_mut() {
                        Some(deepseek::RequestMessage::User { content }) => {
                            content.push_part(part);
                        }
                        _ => messages.push(deepseek::RequestMessage::User {
                            content: deepseek::MessageContent::Multipart(vec![part]),
                        }),
                    }
                }
                MessageContent::Compaction(_) => {}
                MessageContent::ToolUse(tool_use) => {
                    let input = tool_use
                        .input
                        .as_json()
                        .ok_or_else(|| anyhow!("DeepSeek does not support custom tool calls"))?;
                    let tool_call = deepseek::ToolCall {
                        id: tool_use.id.to_string(),
                        content: deepseek::ToolCallContent::Function {
                            function: deepseek::FunctionContent {
                                name: tool_use.name.to_string(),
                                arguments: serde_json::to_string(input).unwrap_or_default(),
                            },
                        },
                    };

                    if let Some(deepseek::RequestMessage::Assistant { tool_calls, .. }) =
                        messages.last_mut()
                    {
                        tool_calls.push(tool_call);
                    } else {
                        messages.push(deepseek::RequestMessage::Assistant {
                            content: None,
                            tool_calls: vec![tool_call],
                            reasoning_content: current_reasoning.take(),
                        });
                    }
                }
                MessageContent::ToolResult(tool_result) => {
                    let mut text_parts: Vec<String> = Vec::new();
                    for part in &tool_result.content {
                        match part {
                            LanguageModelToolResultContent::Text(text) => {
                                text_parts.push(text.to_string());
                            }
                            LanguageModelToolResultContent::Image(_) => {
                                text_parts.push("[Tool responded with an image]".to_string());
                            }
                        }
                    }
                    let content = if text_parts.is_empty() {
                        "<Tool returned an empty string>".to_string()
                    } else {
                        text_parts.join("\n")
                    };
                    messages.push(deepseek::RequestMessage::Tool {
                        content,
                        tool_call_id: tool_result.tool_use_id.to_string(),
                    });
                }
            }
        }
    }

    let mut request = deepseek::Request {
        model: model.id().to_string(),
        messages,
        stream: true,
        max_tokens: max_output_tokens,
        temperature: if thinking_enabled {
            None
        } else {
            request.temperature
        },
        thinking,
        reasoning_effort: if thinking_enabled {
            into_deepseek_reasoning_effort(request.thinking_effort.as_deref())
        } else {
            None
        },
        response_format: None,
        tool_choice: request.tool_choice.map(|choice| match choice {
            LanguageModelToolChoice::Auto => deepseek::ToolChoice::Auto,
            LanguageModelToolChoice::Any => deepseek::ToolChoice::Required,
            LanguageModelToolChoice::None => deepseek::ToolChoice::None,
        }),
        tools: request
            .tools
            .into_iter()
            .map(|tool| {
                let input_schema = match tool.input {
                    language_model::LanguageModelRequestToolInput::Function {
                        input_schema,
                        ..
                    } => input_schema,
                    language_model::LanguageModelRequestToolInput::Custom { .. } => {
                        return Err(anyhow::anyhow!("DeepSeek does not support custom tools"));
                    }
                };
                Ok(deepseek::ToolDefinition::Function {
                    function: deepseek::FunctionDefinition {
                        name: tool.name,
                        description: Some(tool.description),
                        parameters: Some(input_schema),
                    },
                })
            })
            .collect::<Result<_>>()?,
    };
    // The DeepSeek API rejects a request whose messages plus reserved
    // completion exceed the model's context window even when the messages
    // alone fit, so shrink the completion budget to the remaining headroom.
    let headroom_exhausted =
        deepseek::clamp_completion_budget(&mut request, model.max_token_count());
    if headroom_exhausted && !is_summarization {
        anyhow::bail!(
            "This thread exceeds DeepSeek's context window. Run /compact or start a new thread to continue."
        );
    }
    Ok(request)
}

fn deepseek_thinking(
    model: &deepseek::Model,
    thinking_allowed: bool,
) -> Option<deepseek::Thinking> {
    let kind = match model {
        deepseek::Model::V4Flash | deepseek::Model::Flash | deepseek::Model::V4Pro => {
            if thinking_allowed {
                deepseek::ThinkingType::Enabled
            } else {
                deepseek::ThinkingType::Disabled
            }
        }
        deepseek::Model::Custom { .. } => return None,
    };

    Some(deepseek::Thinking { kind })
}

fn into_deepseek_reasoning_effort(effort: Option<&str>) -> Option<deepseek::ReasoningEffort> {
    match effort {
        Some("low") => Some(deepseek::ReasoningEffort::Low),
        Some("high") => Some(deepseek::ReasoningEffort::High),
        Some("max") => Some(deepseek::ReasoningEffort::Max),
        _ => None,
    }
}

pub struct DeepSeekEventMapper {
    tool_calls_by_index: HashMap<usize, RawToolCall>,
}

impl DeepSeekEventMapper {
    pub fn new() -> Self {
        Self {
            tool_calls_by_index: HashMap::default(),
        }
    }

    pub fn map_stream(
        mut self,
        events: Pin<Box<dyn Send + Stream<Item = Result<deepseek::StreamResponse>>>>,
    ) -> impl Stream<Item = Result<LanguageModelCompletionEvent, LanguageModelCompletionError>>
    {
        events.flat_map(move |event| {
            futures::stream::iter(match event {
                Ok(event) => self.map_event(event),
                Err(error) => vec![Err(LanguageModelCompletionError::from(error))],
            })
        })
    }

    pub fn map_event(
        &mut self,
        event: deepseek::StreamResponse,
    ) -> Vec<Result<LanguageModelCompletionEvent, LanguageModelCompletionError>> {
        let Some(choice) = event.choices.first() else {
            return vec![Err(LanguageModelCompletionError::from(anyhow!(
                "Response contained no choices"
            )))];
        };

        let mut events = Vec::new();
        if let Some(content) = choice.delta.content.clone()
            && !content.is_empty()
        {
            events.push(Ok(LanguageModelCompletionEvent::Text(content)));
        }

        if let Some(reasoning_content) = choice.delta.reasoning_content.clone() {
            events.push(Ok(LanguageModelCompletionEvent::Thinking {
                text: reasoning_content,
                signature: None,
            }));
        }

        if let Some(tool_calls) = choice.delta.tool_calls.as_ref() {
            for tool_call in tool_calls {
                let entry = self.tool_calls_by_index.entry(tool_call.index).or_default();

                if let Some(tool_id) = tool_call.id.clone() {
                    entry.id = tool_id;
                }

                if let Some(function) = tool_call.function.as_ref() {
                    if let Some(name) = function.name.clone() {
                        entry.name = name;
                    }

                    if let Some(arguments) = function.arguments.clone() {
                        entry.arguments.push_str(&arguments);
                    }
                }

                if !entry.id.is_empty() && !entry.name.is_empty() {
                    if let Ok(input) = serde_json::from_str::<serde_json::Value>(
                        &fix_streamed_json(&entry.arguments),
                    ) {
                        events.push(Ok(LanguageModelCompletionEvent::ToolUse(
                            LanguageModelToolUse {
                                id: entry.id.clone().into(),
                                name: entry.name.as_str().into(),
                                is_input_complete: false,
                                input: language_model::LanguageModelToolUseInput::Json(input),
                                raw_input: entry.arguments.clone(),
                                thought_signature: None,
                            },
                        )));
                    }
                }
            }
        }

        if let Some(usage) = event.usage {
            events.push(Ok(LanguageModelCompletionEvent::UsageUpdate(TokenUsage {
                input_tokens: usage.prompt_tokens,
                output_tokens: usage.completion_tokens,
                cache_creation_input_tokens: 0,
                cache_read_input_tokens: 0,
            })));
        }

        match choice.finish_reason.as_deref() {
            Some("stop") => {
                events.push(Ok(LanguageModelCompletionEvent::Stop(StopReason::EndTurn)));
            }
            Some("length") => {
                // The output-token limit was hit before the model could emit a
                // full response. Reasoning models in particular can consume the
                // whole budget on `reasoning_content`, leaving no text or tool
                // call — surfacing it as MaxTokens makes the turn fail visibly
                // instead of ending as a silent, truncated no-op (live
                // 2026-10-23: a clamped 1,024-token budget produced two
                // thinking-only turns that looked like the thread "stopped").
                log::warn!("DeepSeek completion truncated by output token limit");
                events.push(Ok(LanguageModelCompletionEvent::Stop(
                    StopReason::MaxTokens,
                )));
            }
            Some("tool_calls") => {
                events.extend(self.tool_calls_by_index.drain().map(|(_, tool_call)| {
                    match parse_tool_arguments(&tool_call.arguments) {
                        Ok(input) => Ok(LanguageModelCompletionEvent::ToolUse(
                            LanguageModelToolUse {
                                id: tool_call.id.clone().into(),
                                name: tool_call.name.as_str().into(),
                                is_input_complete: true,
                                input: language_model::LanguageModelToolUseInput::Json(input),
                                raw_input: tool_call.arguments.clone(),
                                thought_signature: None,
                            },
                        )),
                        Err(error) => Ok(LanguageModelCompletionEvent::ToolUseJsonParseError {
                            id: tool_call.id.clone().into(),
                            tool_name: tool_call.name.as_str().into(),
                            raw_input: tool_call.arguments.into(),
                            json_parse_error: error.to_string(),
                        }),
                    }
                }));

                events.push(Ok(LanguageModelCompletionEvent::Stop(StopReason::ToolUse)));
            }
            Some(stop_reason) => {
                log::error!("Unexpected DeepSeek stop_reason: {stop_reason:?}",);
                events.push(Ok(LanguageModelCompletionEvent::Stop(StopReason::EndTurn)));
            }
            None => {}
        }

        events
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use language_model::LanguageModelRequestMessage;

    #[test]
    fn request_output_limits_reach_deepseek_payloads() -> Result<()> {
        for (limit, expected) in [(None, 4096), (Some(1024), 1024), (Some(8192), 4096)] {
            let request = into_deepseek(
                LanguageModelRequest {
                    max_output_tokens: limit,
                    ..Default::default()
                },
                &deepseek::Model::V4Pro,
                Some(4096),
            )?;
            assert_eq!(serde_json::to_value(request)?["max_tokens"], expected);
        }
        Ok(())
    }

    /// DeepSeek reports `prompt_tokens` as the *total* input (it equals
    /// `prompt_cache_hit_tokens + prompt_cache_miss_tokens`), so the mapper must
    /// assign it to `input_tokens` and leave the cache fields at zero. Splitting
    /// it into the cache fields on top of `input_tokens` would double-count the
    /// prompt and make the agent's auto-compaction trigger fire on the wrong
    /// threshold (2a.6's cache-accounting hypothesis).
    #[test]
    fn deepseek_usage_maps_prompt_tokens_as_total_input() {
        let mut mapper = DeepSeekEventMapper::new();
        let events = mapper.map_event(deepseek::StreamResponse {
            id: "id".into(),
            object: "chat.completion.chunk".into(),
            created: 0,
            model: "deepseek-flash".into(),
            choices: vec![deepseek::StreamChoice {
                index: 0,
                delta: deepseek::StreamDelta {
                    role: None,
                    content: None,
                    tool_calls: None,
                    reasoning_content: None,
                },
                finish_reason: Some("stop".into()),
            }],
            usage: Some(deepseek::Usage {
                prompt_tokens: 16,
                completion_tokens: 9,
                total_tokens: 25,
                prompt_cache_hit_tokens: 0,
                prompt_cache_miss_tokens: 16,
            }),
        });

        let usage = events.into_iter().find_map(|event| match event {
            Ok(LanguageModelCompletionEvent::UsageUpdate(usage)) => Some(usage),
            _ => None,
        });
        let usage = usage.expect("mapper should emit a usage update");
        assert_eq!(usage.input_tokens, 16);
        assert_eq!(usage.output_tokens, 9);
        assert_eq!(usage.cache_creation_input_tokens, 0);
        assert_eq!(usage.cache_read_input_tokens, 0);
    }

    /// The API's real maximum context length for deepseek-v4-pro (live 400
    /// response, 2026-10-18). The declared window must match it so the UI ring
    /// and the compaction thresholds count against the right denominator.
    #[test]
    fn deepseek_v4_pro_window_matches_api_limit() {
        assert_eq!(deepseek::Model::V4Pro.max_token_count(), 1_048_576);
    }

    #[test]
    fn completion_budget_unchanged_when_headroom_abundant() -> Result<()> {
        let request = into_deepseek(
            LanguageModelRequest {
                messages: vec![LanguageModelRequestMessage {
                    role: Role::User,
                    content: vec![MessageContent::Text("small prompt".to_string())],
                    cache: false,
                    reasoning_details: None,
                }],
                ..Default::default()
            },
            &deepseek::Model::V4Pro,
            Some(384_000),
        )?;
        assert_eq!(request.max_tokens, Some(384_000));
        Ok(())
    }

    #[test]
    fn completion_budget_clamped_to_remaining_headroom() -> Result<()> {
        // ~3.2 MB of message text ≈ 800K tokens by the 4-bytes heuristic,
        // leaving ~230K of headroom in V4Pro's window — less than the 384K
        // model budget, so the clamp must shrink it.
        let filler = "a".repeat(3_200_000);
        let request = into_deepseek(
            LanguageModelRequest {
                messages: vec![LanguageModelRequestMessage {
                    role: Role::User,
                    content: vec![MessageContent::Text(filler)],
                    cache: false,
                    reasoning_details: None,
                }],
                ..Default::default()
            },
            &deepseek::Model::V4Pro,
            Some(384_000),
        )?;
        let max_tokens = request
            .max_tokens
            .expect("the clamp keeps a positive budget");
        assert!(max_tokens < 384_000, "budget should shrink: {max_tokens}");
        assert!(
            request.estimated_input_tokens()
                + max_tokens
                + deepseek::COMPLETION_BUDGET_SAFETY_MARGIN
                <= deepseek::Model::V4Pro.max_token_count(),
            "estimate + budget + margin must fit inside the window"
        );
        Ok(())
    }

    /// An oversized non-summarisation request must fail before send with an
    /// actionable error, not be sent with a floored budget that a reasoning
    /// model burns entirely on `reasoning_content`.
    #[test]
    fn oversized_input_errors_before_send() {
        // ~4.4 MB of message text ≈ 1.1M estimated tokens — past V4Pro's
        // 1,048,576 window.
        let filler = "a".repeat(4_400_000);
        let error = into_deepseek(
            LanguageModelRequest {
                messages: vec![LanguageModelRequestMessage {
                    role: Role::User,
                    content: vec![MessageContent::Text(filler)],
                    cache: false,
                    reasoning_details: None,
                }],
                ..Default::default()
            },
            &deepseek::Model::V4Pro,
            Some(384_000),
        )
        .expect_err("an oversized request must be rejected before send");
        assert!(
            error.to_string().contains("context window"),
            "unexpected error: {error}"
        );
    }

    /// The summarisation request is exempt from the hard failure so a
    /// fully-oversized thread can still summarise itself (the chicken-and-egg
    /// the Phase 2 byte budget already bounds on the body side).
    #[test]
    fn oversized_compaction_is_exempt() -> Result<()> {
        let filler = "a".repeat(4_400_000);
        let request = into_deepseek(
            LanguageModelRequest {
                intent: Some(language_model::CompletionIntent::ThreadContextSummarization),
                messages: vec![LanguageModelRequestMessage {
                    role: Role::User,
                    content: vec![MessageContent::Text(filler)],
                    cache: false,
                    reasoning_details: None,
                }],
                ..Default::default()
            },
            &deepseek::Model::V4Pro,
            Some(384_000),
        )?;
        assert_eq!(request.max_tokens, Some(deepseek::MIN_COMPLETION_BUDGET));
        Ok(())
    }

    /// `finish_reason: "length"` means the output-token limit was hit before a
    /// full response was produced. It must surface as `StopReason::MaxTokens`
    /// (which the agent renders as a failure) rather than a normal `EndTurn` —
    /// otherwise a reasoning model that burns its budget on thinking ends the
    /// turn silently with no text or tool call.
    #[test]
    fn deepseek_length_finish_reason_surfaces_max_tokens() {
        let mut mapper = DeepSeekEventMapper::new();
        let events = mapper.map_event(deepseek::StreamResponse {
            id: "id".into(),
            object: "chat.completion.chunk".into(),
            created: 0,
            model: "deepseek-flash".into(),
            choices: vec![deepseek::StreamChoice {
                index: 0,
                delta: deepseek::StreamDelta {
                    role: None,
                    content: None,
                    tool_calls: None,
                    reasoning_content: None,
                },
                finish_reason: Some("length".into()),
            }],
            usage: None,
        });

        assert!(events.iter().any(|event| matches!(
            event,
            Ok(LanguageModelCompletionEvent::Stop(StopReason::MaxTokens))
        )));
    }

    /// Base64 image payloads must not be counted as text tokens. An image's
    /// serialized form is large (the base64 body), but DeepSeek bills it per
    /// image — charging it by the ÷4 byte heuristic inflates the estimate and
    /// wrongly clamps the completion budget (live 2026-10-23: eight screenshots
    /// added ~1.4M phantom tokens and floored `max_tokens` to 1,024).
    #[test]
    fn estimated_input_tokens_counts_images_at_a_fixed_allowance() -> Result<()> {
        let request = into_deepseek(
            LanguageModelRequest {
                messages: vec![LanguageModelRequestMessage {
                    role: Role::User,
                    content: vec![
                        MessageContent::Text("small prompt".to_string()),
                        MessageContent::Image(language_model::LanguageModelImage {
                            source: "A".repeat(800_000).into(),
                        }),
                    ],
                    cache: false,
                    reasoning_details: None,
                }],
                ..Default::default()
            },
            &deepseek::Model::Flash,
            Some(384_000),
        )?;

        let estimate = request.estimated_input_tokens();
        assert!(
            estimate < 10_000,
            "image payload must not inflate the estimate: {estimate}"
        );
        assert_eq!(request.max_tokens, Some(384_000));
        Ok(())
    }
}

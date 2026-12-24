//! Minimal OpenAI-compatible Responses API client with SSE streaming.

use std::borrow::Borrow;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Context;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

pub(crate) mod error;
pub(crate) mod http;
pub(crate) mod message;
#[cfg(test)]
pub(crate) mod mock;
pub(crate) mod protocol;
pub(crate) mod retryable;
pub(crate) mod sse_handler;

use crate::providers::Account;
use crate::retry::StdSchedule;
use message::{Message, Reply};
use protocol::ToolSpec;

pub use crate::constants::llm_api::DEFAULT_MODEL;
pub use error::LlmError;
pub use http::Client as HttpClient;

// TODO: significant overlap with `BoxFuture` in tools/tooldefs.rs, consider merging.
pub type LlmStreamOutput<'a, T> =
    std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>;

#[derive(Clone, Debug)]
#[allow(
    clippy::large_enum_variant,
    reason = "this type has only few instances, large footprint is acceptable."
)]
pub enum LlmClient {
    Null,
    Http(HttpClient),
    Retryable(retryable::Retryable),
    #[cfg(test)]
    Mock(mock::FlakyMockClient),
}

impl LlmClient {
    #[cfg(test)]
    /// Construct a LlmClient that always returns an error.
    pub fn new_mock_error<S>(message: S) -> Self
    where
        S: Into<String>,
    {
        Self::Mock(mock::FlakyMockClient::new(
            0,
            LlmError::Other("unreachable".to_owned()),
            Err(LlmError::Other(message.into())),
        ))
    }

    #[cfg(test)]
    /// Construct an LlmClient that always returns an error.
    pub fn new_flaky_mock<S>(failures: u32, initial_error: LlmError, final_message: S) -> Self
    where
        S: Into<String>,
    {
        Self::Mock(mock::FlakyMockClient::new(
            failures,
            initial_error,
            Ok(Reply::from_parts(Message::assistant(final_message), None)),
        ))
    }

    /// Construct an LlmClient for the specified http endpoint.
    pub fn new_http<B: Into<String>, A: Into<String>, M: Into<String>>(
        base_url: B,
        api_key: A,
        model: M,
    ) -> Self {
        Self::Http(http::Client::new(base_url, api_key, model))
    }

    pub fn new_null() -> Self {
        Self::Null
    }

    pub fn stream<'a, H>(
        &'a self,
        messages: &[Message],
        tools: &[ToolSpec],
        handler: H,
        cancel: &CancellationToken,
    ) -> LlmStreamOutput<'a, Result<Reply, LlmError>>
    where
        H: LlmStreamHandler + 'a,
    {
        match self {
            Self::Null => Box::pin(async { Ok(Reply::cancelled_empty()) }),
            Self::Http(imp) => imp.stream(messages, tools, handler, cancel),
            Self::Retryable(imp) => imp.stream(messages, tools, handler, cancel),
            #[cfg(test)]
            Self::Mock(imp) => imp.get_result(),
        }
    }

    /// Oneshot call for LLM.
    pub fn oneshot<'a>(
        &'a self,
        system_prompt: &str,
        user_message: &str,
    ) -> LlmStreamOutput<'a, Result<Reply, LlmError>> {
        let messages = vec![Message::system(system_prompt), Message::user(user_message)];
        self.stream(&messages, &[], NullHandler, &CancellationToken::new())
    }

    /// Set the reasoning effort for this client's requests; a blank value
    /// leaves the provider default.
    ///
    /// Reasoning effort is an inference parameter, not a transport one, so it
    /// lives here rather than on any one client. The default ignores it —
    /// clients with no notion of effort (test doubles) need no override —
    /// while wrappers forward it to the client they hold.
    #[must_use]
    pub fn with_reasoning_effort(self, effort: &str) -> Self
    where
        Self: Sized,
    {
        match self {
            Self::Http(imp) => Self::Http(imp.with_reasoning_effort(effort)),
            Self::Retryable(imp) => Self::Retryable(imp.with_reasoning_effort(effort)),
            Self::Null => self,
            #[cfg(test)]
            Self::Mock(_) => self,
        }
    }

    /// Target `model` instead. Clients with no notion of a model (test
    /// doubles) ignore it; wrappers forward it.
    #[must_use]
    pub fn with_model(self, model: &str) -> Self {
        match self {
            Self::Http(imp) => Self::Http(imp.with_model(model)),
            Self::Retryable(imp) => Self::Retryable(imp.with_model(model)),
            Self::Null => self,
            #[cfg(test)]
            Self::Mock(_) => self,
        }
    }

    /// Bind prompt-cache routing to a conversation, including through retries.
    /// Cloning a client and rebinding it keeps the underlying connection pool.
    #[must_use]
    pub fn with_session_id(self, session_id: &str) -> Self {
        match self {
            Self::Http(imp) => Self::Http(imp.with_session_id(session_id)),
            Self::Retryable(imp) => Self::Retryable(imp.with_session_id(session_id)),
            Self::Null => self,
            #[cfg(test)]
            Self::Mock(_) => self,
        }
    }

    /// Name the calling frontend in the `User-Agent` request header.
    #[must_use]
    pub fn with_client_name(self, name: &str) -> Self {
        match self {
            Self::Http(imp) => Self::Http(imp.with_client_name(name)),
            Self::Retryable(imp) => Self::Retryable(imp.with_client_name(name)),
            Self::Null => self,
            #[cfg(test)]
            Self::Mock(_) => self,
        }
    }

    /// The model id this client targets, used for catalog lookups. `None`
    /// means the client has no notion of a model (test doubles); wrappers
    /// forward to the client they hold.
    pub fn model_id(&self) -> Option<&str> {
        match self {
            Self::Http(imp) => imp.model_id(),
            Self::Retryable(imp) => imp.model_id(),
            Self::Null => None,
            #[cfg(test)]
            Self::Mock(_) => None,
        }
    }

    /// The model's reasoning effort.
    pub fn reasoning_effort(&self) -> Option<&str> {
        match self {
            Self::Http(imp) => imp.reasoning_effort(),
            Self::Retryable(imp) => imp.reasoning_effort(),
            Self::Null => None,
            #[cfg(test)]
            Self::Mock(_) => None,
        }
    }

    /// Attach or drop the provider's `web_search` tool. Like reasoning
    /// effort it is an inference setting, so it lives here and wrappers
    /// forward it; clients with no wire (test doubles) ignore it.
    #[must_use]
    pub fn with_web_search(self, enabled: bool) -> Self {
        match self {
            Self::Http(imp) => Self::Http(imp.with_web_search(enabled)),
            Self::Retryable(imp) => Self::Retryable(imp.with_web_search(enabled)),
            Self::Null => self,
            #[cfg(test)]
            Self::Mock(_) => self,
        }
    }

    /// Whether the `web_search` tool rides each request. `None` for clients
    /// with no notion of it.
    pub fn web_search(&self) -> Option<bool> {
        match self {
            Self::Http(imp) => Some(imp.web_search()),
            Self::Retryable(imp) => imp.web_search(),
            Self::Null => None,
            #[cfg(test)]
            Self::Mock(_) => None,
        }
    }

    /// Build from the active provider's environment and model settings.
    /// Falls back to the key saved by `sakana login` for that provider.
    pub fn from_env() -> Result<Self, anyhow::Error> {
        crate::providers::check()?;
        Self::for_account(Account::active())
    }

    /// Build a client for a bare or provider-qualified model name.
    ///
    /// # Errors
    /// Fails for an invalid model specification or missing provider credentials.
    pub fn for_model(spec: &str) -> anyhow::Result<Self> {
        crate::providers::check()?;
        let (account, model) = crate::model_catalog::resolve_model_spec(Account::active(), spec)?;
        Ok(Self::for_account(account)?.with_model(&model))
    }

    /// Return the provider-qualified model ID, preserving any slashes in the wire ID.
    pub fn catalog_model_id(&self) -> Option<String> {
        self.model_id()
            .map(|id| format!("{}/{id}", self.account().id()))
    }

    /// Build a client with the selected account's endpoint and credentials.
    ///
    /// # Errors
    /// Returns an error if this account has no API key.
    pub fn for_account(account: Account) -> Result<Self, anyhow::Error> {
        let provider = account.provider();
        let base_url = provider.resolved_base_url();
        let api_key = account.api_key().with_context(|| {
            let flag = format!(" --provider {}", account.id());
            let env = provider
                .api_key_env()
                .map_or_else(String::new, |key| format!(" or set {key}"));
            format!(
                "no API key for {}: run `sakana{flag} login`{env}",
                provider.display_name()
            )
        })?;
        let model = std::env::var("SAKANA_MODEL").unwrap_or_else(|_| DEFAULT_MODEL.to_owned());
        let effort = std::env::var("SAKANA_REASONING_EFFORT").unwrap_or_default();
        let mut client = HttpClient::new(base_url, api_key, model);
        client.account = Some(account);
        Ok(Self::Http(
            client
                .with_reasoning_effort(&effort)
                .with_web_search(provider.web_search()),
        ))
    }

    /// The account whose model catalog this client uses.
    pub(crate) fn account(&self) -> Account {
        match self {
            Self::Http(client) => client.account.unwrap_or_else(Account::active),
            Self::Retryable(client) => client.inner.account(),
            Self::Null => Account::active(),
            #[cfg(test)]
            Self::Mock(_) => Account::active(),
        }
    }

    pub fn with_retry_schedule(self, retry_schedule: StdSchedule) -> Self {
        Self::Retryable(retryable::Retryable::from_parts(
            Box::new(self),
            retry_schedule,
        ))
    }

    pub fn with_retry(self) -> Self {
        Self::Retryable(retryable::Retryable::new(self))
    }

    /// Set request metadata from owned or borrowed key-value pairs.
    pub fn with_metadata<I, P, K, V>(self, metadata: I) -> Self
    where
        I: IntoIterator<Item = P>,
        P: Borrow<(K, V)>,
        K: AsRef<str>,
        V: AsRef<str>,
    {
        match self {
            Self::Http(imp) => Self::Http(imp.with_metadata(metadata)),
            Self::Retryable(imp) => Self::Retryable(imp.with_metadata(metadata)),
            Self::Null => Self::Null,
            #[cfg(test)]
            Self::Mock(_) => self,
        }
    }
}

/// Trait for types that can make LLM calls.
pub trait LlmStreamHandler: Send {
    fn on_message_delta(&mut self, _content: &str) -> Result<(), anyhow::Error> {
        Ok(())
    }
    fn on_reasoning_delta(
        &mut self,
        _item_id: &str,
        _summary_index: u32,
        _delta: &str,
    ) -> Result<(), anyhow::Error> {
        Ok(())
    }

    /// Report a provider-managed web search item as it changes state.
    fn on_web_search_call(
        &mut self,
        _item_id: &str,
        _output_index: u32,
        _status: &str,
        _action: Option<&Value>,
    ) -> Result<(), anyhow::Error> {
        Ok(())
    }

    fn on_retry(&mut self, _err: &LlmError, _retry_delay: Duration, _max_attempts: Option<usize>) {}
}

pub struct NullHandler;

impl LlmStreamHandler for NullHandler {}

/// Closure-based handler that only respond to `on_message_delta`.
pub struct OnContentFn<F>(F);

impl<F> From<F> for OnContentFn<F>
where
    F: FnMut(&str) + Send,
{
    fn from(f: F) -> Self {
        Self(f)
    }
}

impl<F> LlmStreamHandler for OnContentFn<F>
where
    F: FnMut(&str) + Send,
{
    fn on_message_delta(&mut self, content: &str) -> Result<(), anyhow::Error> {
        self.0(content);
        Ok(())
    }
}

/// Closure-based handler that only respond to `on_retry`.
pub struct OnRetryFn<F>(F);

impl<F> OnRetryFn<F> {
    pub const fn new(f: F) -> Self {
        Self(f)
    }
}

impl<F> LlmStreamHandler for OnRetryFn<F>
where
    F: FnMut(&LlmError, Duration, Option<usize>) + Send,
{
    fn on_retry(&mut self, err: &LlmError, retry_delay: Duration, max_attempts: Option<usize>) {
        self.0(err, retry_delay, max_attempts);
    }
}

impl<'a> LlmStreamHandler for Arc<Mutex<dyn LlmStreamHandler + 'a>> {
    fn on_message_delta(&mut self, content: &str) -> Result<(), anyhow::Error> {
        self.lock()
            .expect("shared pointer for LLM event handler is poisoned")
            .on_message_delta(content)
    }
    fn on_reasoning_delta(
        &mut self,
        item_id: &str,
        summary_index: u32,
        delta: &str,
    ) -> Result<(), anyhow::Error> {
        self.lock()
            .expect("shared pointer for LLM event handler is poisoned")
            .on_reasoning_delta(item_id, summary_index, delta)
    }

    fn on_web_search_call(
        &mut self,
        item_id: &str,
        output_index: u32,
        status: &str,
        action: Option<&Value>,
    ) -> Result<(), anyhow::Error> {
        self.lock()
            .expect("shared pointer for LLM event handler is poisoned")
            .on_web_search_call(item_id, output_index, status, action)
    }

    fn on_retry(&mut self, err: &LlmError, retry_delay: Duration, max_attempts: Option<usize>) {
        self.lock()
            .expect("shared pointer for LLM event handler is poisoned")
            .on_retry(err, retry_delay, max_attempts);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn web_search_setting_forwards_through_the_retry_wrapper() {
        let client = LlmClient::new_http("http://x", "k", "m");
        assert_eq!(client.web_search(), Some(true));
        let off = client.with_retry().with_web_search(false);
        assert_eq!(off.web_search(), Some(false));
        assert_eq!(LlmClient::new_null().web_search(), None);
    }

    #[test]
    fn the_model_forwards_through_the_retry_wrapper() {
        let client = LlmClient::new_http("http://x", "k", "fugu")
            .with_retry()
            .with_model("fugu-max");
        assert_eq!(client.model_id(), Some("fugu-max"));
    }
}

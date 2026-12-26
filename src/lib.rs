//! i10 mail transport and service provider for Laravel for Rust.
//!
//! Register [`I10ServiceProvider`] in `src/app.rs` to add the `i10` mailer:
//!
//! ```
//! use i10_laravel::I10ServiceProvider;
//! use laravel::Application;
//!
//! let _builder = Application::configure().with_providers(|providers| {
//!     providers.add(I10ServiceProvider);
//! });
//! ```
//!
//! Pass [`Template`] or [`Topic`] with [`laravel::mail::Message::with`] for hosted templates and
//! subscription topics:
//!
//! ```
//! use i10_laravel::{Template, Topic};
//! use laravel::mail::Message;
//!
//! let welcome = Message::new()
//!     .subject("Welcome to Acme")
//!     .with(Template::new("welcome").variable("CTA_LINK", "https://acme.test/start"));
//!
//! let changelog = Message::new()
//!     .subject("What's new")
//!     .html("<p>...</p>")
//!     .with(Topic::new("product-updates"));
//! # let _ = (welcome, changelog);
//! ```
//!
//! Other transports ignore these options.

use std::fmt;
use std::sync::LazyLock;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use laravel::config::mail::MailerConfig;
use laravel::config::{Config, Env};
use laravel::container::Registrar;
use laravel::foundation::ServiceProvider;
use laravel::http::client::{self, Client};
use laravel::mail::{Address, Email, SentMessage, Transport, TransportOption};
use laravel::time::ExactDuration;
use laravel::{Error, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

const DEFAULT_ENDPOINT: &str = "https://api.i10.tech";
const USER_AGENT: &str = concat!("i10-laravel-rust/", env!("CARGO_PKG_VERSION"));
const ATTACHMENT_LIMIT: u64 = 25 * 1024 * 1024;

static CLIENT: LazyLock<Client> = LazyLock::new(|| {
    Client::new()
        .user_agent(USER_AGENT)
        .configure_transport(|transport| {
            transport
                .redirect(client::reqwest::redirect::Policy::none())
                .retry(client::reqwest::retry::never())
        })
});

/// Registers the `i10` mailer and [`I10Config`] section in a Laravel application.
#[derive(Debug, Default, Clone, Copy)]
pub struct I10ServiceProvider;

impl ServiceProvider for I10ServiceProvider {
    fn config(&self, config: &mut Config, env: &Env) {
        config.set(I10Config::from_env(env));
        config.mail.add_mailer("i10", MailerConfig::custom("i10"));
    }

    fn register(&self, app: &mut Registrar) {
        app.mail().extend("i10", async |app, definition| {
            let settings = match definition.config() {
                MailerConfig::Custom(custom) if custom.settings.is_some() => {
                    definition.settings::<I10Config>()?.clone()
                }
                _ => app.config().section::<I10Config>().clone(),
            };

            Ok(I10Transport::new(settings))
        });
    }
}

/// Configuration for the `i10` mailer.
///
/// Each request sends the email's ID as its `Idempotency-Key`, so a retry after a timeout does not
/// send the email twice.
///
/// ```
/// use i10_laravel::I10Config;
///
/// let config = I10Config::new("i10_live_123");
/// assert_eq!(config.endpoint, "https://api.i10.tech");
/// ```
#[derive(Clone)]
pub struct I10Config {
    /// The API key (`I10_API_KEY`). The `Debug` output never includes it.
    pub key: String,
    /// The API base URL (`I10_BASE_URL`). Defaults to `https://api.i10.tech`.
    pub endpoint: String,
    /// How long one request may take. Defaults to ten seconds.
    pub timeout: ExactDuration,
}

impl I10Config {
    /// Returns a mailer configuration with the given API key, the endpoint
    /// `https://api.i10.tech`, and a ten-second timeout.
    pub fn new(key: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            endpoint: DEFAULT_ENDPOINT.into(),
            timeout: Duration::from_secs(10).into(),
        }
    }

    /// Reads `I10_API_KEY` and `I10_BASE_URL` from `env`.
    ///
    /// An empty API key does not fail startup; sending an email through the mailer fails with a
    /// message naming `I10_API_KEY`.
    pub fn from_env(env: &Env) -> Self {
        let mut config = Self::new(env.get::<String>("I10_API_KEY").unwrap_or_default());
        if let Some(endpoint) = env
            .get::<String>("I10_BASE_URL")
            .filter(|url| !url.is_empty())
        {
            config.endpoint = endpoint;
        }

        config
    }

    /// Sends requests to another base URL, such as a proxy or test server.
    #[must_use]
    pub fn endpoint(mut self, endpoint: impl Into<String>) -> Self {
        self.endpoint = endpoint.into();
        self
    }

    /// Sets how long one request may take.
    #[must_use]
    pub const fn timeout(mut self, timeout: ExactDuration) -> Self {
        self.timeout = timeout;
        self
    }
}

impl fmt::Debug for I10Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("I10Config")
            .field("key", &"[redacted]")
            .field("endpoint", &self.endpoint)
            .field("timeout", &self.timeout)
            .finish()
    }
}

impl From<I10Config> for MailerConfig {
    fn from(settings: I10Config) -> Self {
        MailerConfig::custom("i10").settings(settings).into()
    }
}

/// A published i10 template that supplies the email's body, with its variables.
///
/// If the message also sets an HTML or text body, the send fails.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Template {
    id: String,
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    variables: Map<String, Value>,
}

impl Template {
    /// Use the template with this ID or alias.
    pub fn new(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            variables: Map::new(),
        }
    }

    /// Set a template variable to a string or a number.
    #[must_use]
    pub fn variable(mut self, key: impl Into<String>, value: impl Into<Value>) -> Self {
        self.variables.insert(key.into(), value.into());
        self
    }
}

impl TransportOption for Template {
    const NAME: &'static str = "i10.template";
}

/// The i10 topic the email belongs to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Topic {
    id: String,
}

impl Topic {
    /// Use the topic with this ID.
    pub fn new(id: impl Into<String>) -> Self {
        Self { id: id.into() }
    }
}

impl TransportOption for Topic {
    const NAME: &'static str = "i10.topic";
}

/// Sends email with i10's `POST /emails` endpoint.
#[derive(Debug, Clone)]
pub struct I10Transport {
    settings: I10Config,
}

impl I10Transport {
    /// Creates a transport with the given [`I10Config`].
    #[must_use]
    pub const fn new(settings: I10Config) -> Self {
        Self { settings }
    }
}

impl Transport for I10Transport {
    async fn send(&self, email: &Email) -> Result<SentMessage> {
        if self.settings.key.is_empty() {
            return Err(Error::msg(
                "the i10 mailer has no API key; set `I10_API_KEY`",
            ));
        }
        let body = payload(email).await?;

        let response = CLIENT
            .post(format!(
                "{}/emails",
                self.settings.endpoint.trim_end_matches('/')
            ))
            .token(&self.settings.key)
            .header("Idempotency-Key", email.id())
            .json(body)
            .timeout(self.settings.timeout)
            .send()
            .await
            .map_err(|error| Error::new(500, error).context("couldn't send the email to i10"))?;
        if !response.successful() {
            return Err(rejection(response));
        }

        #[derive(Deserialize)]
        struct Created {
            id: String,
        }
        let created: Created = response.json()?;

        Ok(SentMessage::new(created.id))
    }
}

async fn payload(email: &Email) -> Result<Value> {
    let addresses = |addresses: &[Address]| {
        addresses
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
    };
    let mut body = json!({
        "from": email.from().to_string(),
        "to": addresses(email.to()),
    });
    let fields = body.as_object_mut().expect("the payload is an object");

    for (field, list) in [
        ("cc", email.cc()),
        ("bcc", email.bcc()),
        ("reply_to", email.reply_to()),
    ] {
        if !list.is_empty() {
            fields.insert(field.into(), addresses(list).into());
        }
    }
    if !email.subject().is_empty() {
        fields.insert("subject".into(), email.subject().into());
    }
    if let Some(html) = email.html() {
        fields.insert("html".into(), html.into());
    }
    if let Some(text) = email.text() {
        fields.insert("text".into(), text.into());
    }
    if !email.headers().is_empty() {
        let headers: Map<String, Value> = email
            .headers()
            .iter()
            .map(|(name, value)| (name.clone(), value.clone().into()))
            .collect();
        fields.insert("headers".into(), headers.into());
    }
    if !email.tags().is_empty() {
        let tags: Vec<Value> = email
            .tags()
            .iter()
            .map(|(name, value)| json!({ "name": name, "value": value }))
            .collect();
        fields.insert("tags".into(), tags.into());
    }
    if !email.attachments().is_empty() {
        let mut attachments = Vec::with_capacity(email.attachments().len());
        let mut remaining = ATTACHMENT_LIMIT;
        for attachment in email.attachments() {
            let mut entry = json!({
                "filename": attachment.file_name(),
                "content_type": attachment.mime_type(),
            });
            let entry_fields = entry.as_object_mut().expect("the attachment is an object");
            match attachment.url() {
                Some(url) => entry_fields.insert("path".into(), url.into()),
                None => {
                    let bytes = attachment.bytes().await?;
                    let size = bytes.len() as u64;
                    if size > remaining {
                        return Err(Error::msg(format!(
                            "attachment `{}` takes the email's attachments over 25 MiB",
                            attachment.file_name()
                        )));
                    }
                    remaining -= size;
                    entry_fields.insert("content".into(), STANDARD.encode(bytes).into())
                }
            };
            if let Some(content_id) = attachment.content_id() {
                entry_fields.insert("content_id".into(), content_id.into());
            }
            attachments.push(entry);
        }
        fields.insert("attachments".into(), attachments.into());
    }

    if let Some(template) = email.option::<Template>()? {
        if email.html().is_some() || email.text().is_some() {
            return Err(Error::msg(
                "an i10 template supplies the email's body, so the message can't set `html` or `text`",
            ));
        }
        fields.insert("template".into(), serde_json::to_value(template)?);
    }
    if let Some(topic) = email.option::<Topic>()? {
        fields.insert("topic_id".into(), topic.id.into());
    }

    Ok(body)
}

#[derive(Debug)]
struct Rejection {
    message: String,
    response: client::Error,
}

impl Rejection {
    fn new(response: client::Response, message: String) -> Self {
        Self {
            message,
            response: client::Error::Status(Box::new(response)),
        }
    }

    fn status(&self) -> u16 {
        self.response
            .response()
            .map_or(0, |response| response.status().as_u16())
    }
}

impl fmt::Display for Rejection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "i10 rejected the email with HTTP {}: {}",
            self.status(),
            self.message
        )
    }
}

impl std::error::Error for Rejection {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.response)
    }
}

fn rejection(response: client::Response) -> Error {
    let message = response
        .json::<Value>()
        .ok()
        .and_then(|body| {
            body.get("message")
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())
                .map(str::to_owned)
        })
        .unwrap_or_else(|| response.text().trim().to_owned());

    Error::new(500, Rejection::new(response, message))
}

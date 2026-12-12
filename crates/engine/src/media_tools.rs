//! Model-facing web research and media tools: `web_search`, `web_extract`,
//! `vision_analyze`, `image_generate` and `text_to_speech`. Each tool owns one
//! provider route. The route's capability and entitlement are published before
//! the tool is advertised, and a disabled, unconfigured or unentitled route
//! answers with that state instead of borrowing another paid provider. Media
//! results use the same tool-media blocks as an MCP result, so the turn stores
//! the bytes as an attachment and the next request carries them to the model.
use crate::{Config, provider::Protocol, settings::ProfileSettings};
use anyhow::{Context as _, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use std::{future::Future, net::SocketAddr, pin::Pin, time::Duration};

/// The tools this module owns, in publication order.
pub const TOOLS: [&str; 5] = [
    "web_search",
    "web_extract",
    "vision_analyze",
    "image_generate",
    "text_to_speech",
];

const MAX_REPLY_BYTES: usize = 4 * 1024 * 1024;
const MAX_EXTRACT_CHARS: usize = 60_000;
const MAX_SOURCES: usize = 10;
const DEFAULT_SOURCES: usize = 5;
const MAX_PROMPT_CHARS: usize = 4_000;
const MAX_SPEECH_CHARS: usize = 6_000;

/// Published route states. A route is one of these, never a silent fallback.
pub const AVAILABLE: &str = "available";
pub const DISABLED: &str = "disabled";
pub const UNCONFIGURED: &str = "unconfigured";
pub const UNENTITLED: &str = "unentitled";

/// Whether a request may leave for a model-supplied address or a configured one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    /// A configured endpoint: a search instance or the profile's provider.
    Configured,
    /// An address the model chose: every hop must resolve to a public address.
    Public,
}

/// One HTTP reply reduced to what a tool reads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reply {
    pub status: u16,
    pub content_type: String,
    pub body: Vec<u8>,
}

impl Reply {
    /// A JSON reply with no transport in front of it.
    pub fn json(status: u16, body: Value) -> Self {
        Self { status, content_type: "application/json".into(), body: body.to_string().into_bytes() }
    }

    /// The reply body as text; a provider's own bytes stay lossy only here.
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    fn succeeded(&self) -> bool {
        (200..300).contains(&self.status)
    }
}

type Pending<'a> = Pin<Box<dyn Future<Output = Result<Reply>> + Send + 'a>>;

/// The one seam a test replaces. A fixture answers the exact request shape and
/// never reaches the network.
pub trait Transport: Send + Sync {
    fn get(&self, url: String, scope: Scope, headers: Vec<(String, String)>) -> Pending<'_>;
    fn post(&self, url: String, scope: Scope, headers: Vec<(String, String)>, body: Vec<u8>) -> Pending<'_>;
}

/// The production transport: one bounded request, no retries, no proxy.
pub struct Http;

impl Http {
    fn client(addresses: Option<(&str, &[SocketAddr])>) -> Result<reqwest::Client> {
        let mut builder = reqwest::Client::builder()
            .timeout(Duration::from_secs(60))
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .user_agent(concat!("HermesRust/", env!("CARGO_PKG_VERSION")));
        if let Some((host, addresses)) = addresses {
            builder = builder.resolve_to_addrs(host, addresses);
        }
        Ok(builder.build()?)
    }

    async fn answer(response: reqwest::Result<reqwest::Response>) -> Result<Reply> {
        let response = response.context("request failed")?;
        let status = response.status().as_u16();
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_owned();
        let body = response.bytes().await?;
        ensure!(body.len() <= MAX_REPLY_BYTES, "the reply exceeds {MAX_REPLY_BYTES} bytes");
        Ok(Reply { status, content_type, body: body.to_vec() })
    }

    fn apply(request: reqwest::RequestBuilder, headers: &[(String, String)]) -> reqwest::RequestBuilder {
        headers.iter().fold(request, |request, (name, value)| request.header(name, value))
    }

    /// One request to an address the model chose: resolved, checked and pinned
    /// first, so a redirect or a rebinding host cannot reach the local network.
    async fn public_get(url: String, headers: Vec<(String, String)>) -> Result<Reply> {
        let url = reqwest::Url::parse(&url).context("invalid URL")?;
        let (host, addresses) = crate::references::public_addresses(&url)
            .await
            .map_err(anyhow::Error::msg)?;
        let client = Self::client(Some((&host, &addresses)))?;
        Self::answer(Self::apply(client.get(url), &headers).send().await).await
    }
}

impl Transport for Http {
    fn get(&self, url: String, scope: Scope, headers: Vec<(String, String)>) -> Pending<'_> {
        Box::pin(async move {
            if scope == Scope::Public {
                return Self::public_get(url, headers).await;
            }
            let client = Self::client(None)?;
            Self::answer(Self::apply(client.get(url), &headers).send().await).await
        })
    }

    fn post(&self, url: String, scope: Scope, headers: Vec<(String, String)>, body: Vec<u8>) -> Pending<'_> {
        Box::pin(async move {
            ensure!(scope == Scope::Configured, "a POST to a model-supplied address is refused");
            let client = Self::client(None)?;
            Self::answer(Self::apply(client.post(url), &headers).body(body).send().await).await
        })
    }
}

/// One advertised capability.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Capability {
    Search,
    Extract,
    Vision,
    Image,
    Speech,
}

impl Capability {
    pub fn of(name: &str) -> Option<Self> {
        Some(match name {
            "web_search" => Self::Search,
            "web_extract" => Self::Extract,
            "vision_analyze" => Self::Vision,
            "image_generate" => Self::Image,
            "text_to_speech" => Self::Speech,
            _ => return None,
        })
    }

    pub fn tool(self) -> &'static str {
        match self {
            Self::Search => "web_search",
            Self::Extract => "web_extract",
            Self::Vision => "vision_analyze",
            Self::Image => "image_generate",
            Self::Speech => "text_to_speech",
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Search => "web_search",
            Self::Extract => "web_extract",
            Self::Vision => "vision",
            Self::Image => "image_generation",
            Self::Speech => "speech",
        }
    }
}

/// The route one tool resolves to, what it can do there and whether this profile
/// may use it. Publication reads this; the tool call repeats the same answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Report {
    pub tool: &'static str,
    pub capability: &'static str,
    pub provider: String,
    pub model: String,
    pub state: &'static str,
    pub entitlement: &'static str,
    pub detail: String,
}

impl Report {
    pub fn available(&self) -> bool {
        self.state == AVAILABLE
    }

    pub fn to_json(&self) -> Value {
        json!({
            "tool": self.tool, "capability": self.capability, "provider": self.provider,
            "model": self.model, "state": self.state, "entitlement": self.entitlement,
            "detail": self.detail,
        })
    }
}

fn host(base: &str) -> String {
    reqwest::Url::parse(base)
        .ok()
        .and_then(|url| url.host_str().map(str::to_owned))
        .unwrap_or_else(|| "the configured provider".into())
}

fn protocol(config: &Config) -> Protocol {
    crate::provider::Provider::new_with_options(config.clone(), Default::default())
        .map(|provider| provider.protocol_kind())
        .unwrap_or(Protocol::OpenAi)
}

fn credentialed(config: &Config) -> bool {
    !config.api_key.trim().is_empty()
        || crate::portal::is_portal(&config.base_url)
        || config.kind == crate::ProviderKind::CliProxyApi
}

type State = (&'static str, &'static str, String);

fn search_state(settings: &ProfileSettings) -> State {
    if !settings.web_tools {
        return (DISABLED, "not_required", "Web tools are turned off for this profile.".into());
    }
    if settings.web_search_url.trim().is_empty() {
        return (UNCONFIGURED, "not_required", "Set web_search_url to a SearXNG instance to search the web.".into());
    }
    (AVAILABLE, "not_required", "Search runs against the configured SearXNG instance.".into())
}

fn extract_state(settings: &ProfileSettings) -> State {
    if !settings.web_tools {
        return (DISABLED, "not_required", "Web tools are turned off for this profile.".into());
    }
    (AVAILABLE, "not_required", "Pages are read directly; only public addresses leave.".into())
}

fn vision_state(settings: &ProfileSettings, config: &Config) -> State {
    if !settings.media_tools {
        return (DISABLED, "not_required", "Media tools are turned off for this profile.".into());
    }
    if config.base_url.trim().is_empty() {
        return (UNCONFIGURED, "not_required", "Connect a model provider before asking about an image.".into());
    }
    if !credentialed(config) {
        return (UNENTITLED, "unentitled", "The selected provider has no credential for image questions.".into());
    }
    (AVAILABLE, "entitled", "Image and PDF questions use the selected model.".into())
}

fn image_state(settings: &ProfileSettings) -> State {
    if !settings.media_tools {
        return (DISABLED, "not_required", "Media tools are turned off for this profile.".into());
    }
    if settings.image_model.trim().is_empty() {
        return (UNCONFIGURED, "not_required", "Set image_model to a Nous image model.".into());
    }
    if !crate::portal::is_available() {
        return (UNENTITLED, "unentitled", "Sign in to Nous Portal to generate images.".into());
    }
    (AVAILABLE, "entitled", "Images are generated with the signed-in Nous Portal account.".into())
}

fn speech_state(settings: &ProfileSettings, config: &Config) -> State {
    if !settings.media_tools {
        return (DISABLED, "not_required", "Media tools are turned off for this profile.".into());
    }
    if settings.speech_model.trim().is_empty() {
        return (UNCONFIGURED, "not_required", "Set speech_model to an OpenAI-compatible speech model.".into());
    }
    if protocol(config) != Protocol::OpenAi {
        return (UNCONFIGURED, "not_required", "The selected provider does not serve an OpenAI-compatible /audio/speech endpoint.".into());
    }
    if !credentialed(config) {
        return (UNENTITLED, "unentitled", "The selected provider has no credential for speech.".into());
    }
    (AVAILABLE, "entitled", "Speech uses the selected provider's speech model.".into())
}

fn report_of(capability: Capability, settings: &ProfileSettings, config: &Config) -> Report {
    let (provider, model) = match capability {
        Capability::Search => ("searxng".to_owned(), String::new()),
        Capability::Extract => ("direct-http".to_owned(), String::new()),
        Capability::Vision => (host(&config.base_url), config.model.trim().to_owned()),
        Capability::Image => ("nous-portal".to_owned(), settings.image_model.trim().to_owned()),
        Capability::Speech => (host(&config.base_url), settings.speech_model.trim().to_owned()),
    };
    let (state, entitlement, detail) = match capability {
        Capability::Search => search_state(settings),
        Capability::Extract => extract_state(settings),
        Capability::Vision => vision_state(settings, config),
        Capability::Image => image_state(settings),
        Capability::Speech => speech_state(settings, config),
    };
    Report {
        tool: capability.tool(),
        capability: capability.as_str(),
        provider,
        model,
        state,
        entitlement,
        detail,
    }
}

/// Every advertised media route with its capability and entitlement.
pub fn reports(settings: &ProfileSettings, config: &Config) -> Vec<Report> {
    TOOLS
        .iter()
        .filter_map(|tool| Capability::of(tool))
        .map(|capability| report_of(capability, settings, config))
        .collect()
}

/// The schemas offered to the model: one per route that can run now.
pub fn advertised(settings: &ProfileSettings, config: &Config) -> Vec<Value> {
    reports(settings, config)
        .into_iter()
        .filter(Report::available)
        .filter_map(|report| spec(report.tool))
        .collect()
}

/// One tool's schema, for listings that advertise every built-in tool.
pub fn spec(name: &str) -> Option<Value> {
    let capability = Capability::of(name)?;
    let (description, properties, required): (&str, Value, &[&str]) = match capability {
        Capability::Search => (
            "Search the web through the profile's configured search provider and return cited results. Each result carries its title, link and excerpt; quote the links you use.",
            json!({
                "query":{"type":"string","minLength":1,"maxLength":500,"description":"What to search for"},
                "max_results":{"type":"integer","minimum":1,"maximum":10,"default":5,"description":"Results to return"}
            }),
            &["query"],
        ),
        Capability::Extract => (
            "Read one public web page and return its readable text with the source link. Private and loopback addresses are refused.",
            json!({"url":{"type":"string","description":"Public http(s) link"}}),
            &["url"],
        ),
        Capability::Vision => (
            "Answer a question about one image or PDF, from a public link or a workspace path. The file reaches the selected model as an image or document, not as text.",
            json!({
                "source":{"type":"string","description":"Public http(s) link or a workspace path"},
                "question":{"type":"string","minLength":1,"maxLength":4000}
            }),
            &["source", "question"],
        ),
        Capability::Image => (
            "Generate one image from a text prompt with the entitled image route and save it as a tool attachment for the user.",
            json!({"prompt":{"type":"string","minLength":1,"maxLength":4000}}),
            &["prompt"],
        ),
        Capability::Speech => (
            "Turn text into a spoken audio attachment with the configured speech model and voice.",
            json!({"text":{"type":"string","minLength":1,"maxLength":6000}}),
            &["text"],
        ),
    };
    Some(json!({"type":"function","function":{
        "name":name,"description":description,
        "parameters":{"type":"object","properties":properties,"required":required,"additionalProperties":false}
    }}))
}

/// Everything one tool call needs beyond its arguments.
pub struct Request<'a> {
    pub settings: &'a ProfileSettings,
    pub config: &'a Config,
    pub context: &'a crate::tools::Context,
}

/// Run one advertised tool. A route that cannot run answers with its state and
/// no fallback; a provider that refuses answers with the provider's own reason.
pub async fn invoke(name: &str, args: &Value, request: &Request<'_>, transport: &dyn Transport) -> Result<Value> {
    let Some(capability) = Capability::of(name) else {
        bail!("{name} is not a web or media tool");
    };
    let report = report_of(capability, request.settings, request.config);
    if !report.available() {
        let mut value = report.to_json();
        value["error"] = json!(format!("{name} is {}: {}", report.state, report.detail));
        value["fallback"] = json!("none");
        return Ok(value);
    }
    match capability {
        Capability::Search => search(args, request, transport).await,
        Capability::Extract => extract(args, transport).await,
        Capability::Vision => vision(args, request, transport).await,
        Capability::Image => {
            let portal = crate::petgen::portal_config().await.context("Nous Portal is not signed in")?;
            image(args, request.settings, &portal, transport).await
        }
        Capability::Speech => speech(args, request, transport).await,
    }
}

async fn search(args: &Value, request: &Request<'_>, transport: &dyn Transport) -> Result<Value> {
    let query = argument(args, "query", 500)?;
    let limit = args["max_results"]
        .as_u64()
        .unwrap_or(DEFAULT_SOURCES as u64)
        .clamp(1, MAX_SOURCES as u64) as usize;
    let base = reqwest::Url::parse(request.settings.web_search_url.trim())
        .context("web_search_url is not a URL")?;
    let mut url = base.join("search").context("web_search_url cannot hold a search path")?;
    url.query_pairs_mut().append_pair("q", &query).append_pair("format", "json");
    let reply = transport.get(url.to_string(), Scope::Configured, Vec::new()).await?;
    ensure!(reply.succeeded(), "The search provider answered HTTP {}", reply.status);
    let body: Value = serde_json::from_slice(&reply.body).context("The search provider did not answer JSON")?;
    let results: Vec<Value> = body["results"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|result| {
            let link = result["url"].as_str()?.trim();
            (!link.is_empty()).then(|| json!({
                "title": result["title"].as_str().filter(|title| !title.trim().is_empty()).unwrap_or(link).trim(),
                "url": link,
                "excerpt": result["content"].as_str().unwrap_or_default().trim(),
            }))
        })
        .take(limit)
        .collect();
    ensure!(!results.is_empty(), "The search provider returned no results for {query}");
    let citations: Vec<String> = results
        .iter()
        .filter_map(|result| result["url"].as_str().map(str::to_owned))
        .collect();
    let summary = results
        .iter()
        .enumerate()
        .map(|(index, result)| {
            format!(
                "{}. {} — {}",
                index + 1,
                result["title"].as_str().unwrap_or_default(),
                result["url"].as_str().unwrap_or_default()
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    Ok(json!({
        "query": query, "provider": "searxng", "count": results.len(),
        "results": results, "citations": citations, "summary": summary,
    }))
}

async fn extract(args: &Value, transport: &dyn Transport) -> Result<Value> {
    let link = argument(args, "url", 2_048)?;
    ensure!(
        link.starts_with("http://") || link.starts_with("https://"),
        "web_extract reads http(s) links only"
    );
    let headers = vec![("accept".to_owned(), "text/html,application/xhtml+xml,text/plain".to_owned())];
    let reply = transport.get(link.clone(), Scope::Public, headers).await?;
    ensure!(reply.succeeded(), "The page answered HTTP {}", reply.status);
    let mime = reply.content_type.split(';').next().unwrap_or_default().trim().to_owned();
    ensure!(
        mime.is_empty() || mime.contains("html") || mime.starts_with("text/"),
        "web_extract reads HTML and text pages, not {mime}"
    );
    let raw = reply.text();
    let html = mime.contains("html") || raw.trim_start().starts_with('<');
    let (title, content) = page(&link, &raw, html);
    ensure!(!content.trim().is_empty(), "The page had no readable text");
    Ok(json!({
        "url": link, "title": title, "content_type": mime,
        "citations": [link], "content": content,
    }))
}

/// A page's title and readable text, bounded for one tool result.
fn page(link: &str, raw: &str, html: bool) -> (String, String) {
    let title = if html { html_title(raw) } else { String::new() };
    let mut content = if html { crate::references::html_text(raw) } else { raw.to_owned() };
    if content.len() > MAX_EXTRACT_CHARS {
        let mut cut = MAX_EXTRACT_CHARS;
        while !content.is_char_boundary(cut) {
            cut -= 1;
        }
        content.truncate(cut);
        content.push_str("\n… (truncated)");
    }
    (if title.is_empty() { link.to_owned() } else { title }, content)
}

fn html_title(html: &str) -> String {
    static TITLE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?is)<title[^>]*>(.*?)</title>").expect("title pattern")
    });
    TITLE
        .captures(html)
        .map(|capture| crate::references::html_text(&capture[1]).trim().to_owned())
        .unwrap_or_default()
}

fn argument(args: &Value, key: &str, max: usize) -> Result<String> {
    let value = args[key].as_str().map(str::trim).unwrap_or_default();
    ensure!(!value.is_empty(), "{key} is required");
    ensure!(value.chars().count() <= max, "{key} is longer than {max} characters");
    Ok(value.to_owned())
}

async fn vision(args: &Value, request: &Request<'_>, transport: &dyn Transport) -> Result<Value> {
    let source = argument(args, "source", 2_048)?;
    let question = argument(args, "question", MAX_PROMPT_CHARS)?;
    let (mime, bytes) = if source.starts_with("http://") || source.starts_with("https://") {
        let reply = transport.get(source.clone(), Scope::Public, Vec::new()).await?;
        ensure!(reply.succeeded(), "The file answered HTTP {}", reply.status);
        let mime = reply.content_type.split(';').next().unwrap_or_default().trim().to_owned();
        (mime, reply.body)
    } else {
        let bytes = crate::tools::read_attachment(request.context, &source)?;
        (crate::attachment::tool_type(&bytes)?.to_owned(), bytes)
    };
    ensure!(
        mime.starts_with("image/") || mime == "application/pdf",
        "vision_analyze reads images and PDFs, not {mime}"
    );
    let config = provider_config(request.config).await?;
    let protocol = protocol(&config);
    let content = json!({"parts":[
        {"type":"media","mime":mime,"name":"source","data":STANDARD.encode(&bytes)}
    ]});
    let mut parts = vec![text_part(protocol, &question)];
    parts.extend(crate::tool_media::provider_parts(&content, protocol));
    let model = config.model.trim();
    let body = match protocol {
        Protocol::OpenAi => json!({
            "model": model,
            "messages": [{"role": "user", "content": parts}],
            "stream": false,
        }),
        Protocol::Anthropic => json!({
            "model": model, "max_tokens": 1024,
            "messages": [{"role": "user", "content": parts}],
        }),
        Protocol::Responses => json!({
            "model": model,
            "input": [{"role": "user", "content": parts}],
            "stream": false,
        }),
    };
    let reply = transport
        .post(endpoint(&config, protocol)?, Scope::Configured, auth(&config, protocol), body.to_string().into_bytes())
        .await?;
    ensure!(
        reply.succeeded(),
        "The model answered HTTP {}: {}",
        reply.status,
        reply_excerpt(&reply)
    );
    let value: Value = serde_json::from_slice(&reply.body).context("The model did not answer JSON")?;
    let answer = answer_text(&value, protocol);
    ensure!(!answer.trim().is_empty(), "The model returned no answer");
    Ok(json!({
        "source": source, "mime": mime, "model": model, "protocol": protocol_name(protocol), "answer": answer,
    }))
}

async fn speech(args: &Value, request: &Request<'_>, transport: &dyn Transport) -> Result<Value> {
    let spoken = argument(args, "text", MAX_SPEECH_CHARS)?;
    let config = provider_config(request.config).await?;
    let protocol = protocol(&config);
    let url = format!("{}/audio/speech", base(&config)?);
    let body = json!({
        "model": request.settings.speech_model.trim(),
        "input": spoken,
        "voice": request.settings.speech_voice.trim(),
        "response_format": "mp3",
    });
    let reply = transport
        .post(url, Scope::Configured, auth(&config, protocol), body.to_string().into_bytes())
        .await?;
    ensure!(
        reply.succeeded(),
        "The speech provider answered HTTP {}: {}",
        reply.status,
        reply_excerpt(&reply)
    );
    let mime = match reply.content_type.split(';').next().unwrap_or_default().trim() {
        "" => "audio/mpeg",
        mime => mime,
    };
    ensure!(mime.starts_with("audio/"), "The speech provider answered {mime}, not audio");
    Ok(media("Speech saved as a tool attachment.", mime, &reply.body))
}

async fn image(
    args: &Value,
    settings: &ProfileSettings,
    portal: &Config,
    transport: &dyn Transport,
) -> Result<Value> {
    let prompt = argument(args, "prompt", MAX_PROMPT_CHARS)?;
    let body = image_body(settings.image_model.trim(), &prompt);
    let reply = transport
        .post(endpoint(portal, Protocol::OpenAi)?, Scope::Configured, auth(portal, Protocol::OpenAi), body.into_bytes())
        .await?;
    ensure!(
        reply.succeeded(),
        "The image model refused the request (HTTP {}): {}",
        reply.status,
        reply_excerpt(&reply)
    );
    let value: Value = serde_json::from_slice(&reply.body).context("The image model did not answer JSON")?;
    let (mime, bytes) = image_bytes(&value, transport).await?;
    Ok(media("Image generated.", mime, &bytes))
}

/// A chat-completions image request: text in, image out, no streaming.
fn image_body(model: &str, prompt: &str) -> String {
    json!({
        "model": model,
        "messages": [{"role": "user", "content": prompt}],
        "modalities": ["image", "text"],
        "stream": false,
    })
    .to_string()
}

/// The bytes a chat image reply carries, inline or behind a short-lived link.
async fn image_bytes(reply: &Value, transport: &dyn Transport) -> Result<(&'static str, Vec<u8>)> {
    let link = crate::petgen::reply_image_url(reply)
        .context("The image model returned no image (it may have declined the prompt)")?;
    let bytes = match link.split_once("base64,") {
        Some((_, data)) => STANDARD.decode(data.trim())?,
        None => {
            let fetched = transport.get(link.to_owned(), Scope::Public, Vec::new()).await?;
            ensure!(fetched.succeeded(), "The image link answered HTTP {}", fetched.status);
            fetched.body
        }
    };
    let mime = crate::attachment::tool_type(&bytes)?;
    ensure!(mime.starts_with("image/"), "The image model returned {mime}");
    Ok((mime, bytes))
}

/// A tool result the turn stores as an attachment: a note plus the encoded bytes.
fn media(note: &str, mime: &str, bytes: &[u8]) -> Value {
    json!({
        "content": [
            {"type": "text", "text": format!("{note} ({mime}, {} bytes)", bytes.len())},
            {"type": if mime.starts_with("audio/") { "audio" } else { "image" }, "mimeType": mime, "data": STANDARD.encode(bytes)},
        ],
        "isError": false,
    })
}

fn text_part(protocol: Protocol, text: &str) -> Value {
    match protocol {
        Protocol::Responses => json!({"type": "input_text", "text": text}),
        _ => json!({"type": "text", "text": text}),
    }
}

fn answer_text(value: &Value, protocol: Protocol) -> String {
    match protocol {
        Protocol::OpenAi => value["choices"][0]["message"]["content"]
            .as_str()
            .unwrap_or_default()
            .to_owned(),
        Protocol::Anthropic => value["content"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|block| block["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        Protocol::Responses => value["output"]
            .as_array()
            .into_iter()
            .flatten()
            .flat_map(|item| item["content"].as_array().into_iter().flatten())
            .filter_map(|part| part["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
    }
}

fn protocol_name(protocol: Protocol) -> &'static str {
    match protocol {
        Protocol::OpenAi => "chat-completions",
        Protocol::Anthropic => "anthropic-messages",
        Protocol::Responses => "responses",
    }
}

fn base(config: &Config) -> Result<&str> {
    let base = config.base_url.trim().trim_end_matches('/');
    ensure!(!base.is_empty(), "No model provider is configured");
    Ok(base)
}

fn endpoint(config: &Config, protocol: Protocol) -> Result<String> {
    Ok(format!("{}{}", base(config)?, protocol.path()))
}

fn auth(config: &Config, protocol: Protocol) -> Vec<(String, String)> {
    let key = config.api_key.trim();
    if key.is_empty() {
        return Vec::new();
    }
    match protocol {
        Protocol::Anthropic => vec![
            ("x-api-key".to_owned(), key.to_owned()),
            ("anthropic-version".to_owned(), "2023-06-01".to_owned()),
        ],
        _ => vec![("authorization".to_owned(), format!("Bearer {key}"))],
    }
}

/// A Portal route swaps its stored sign-in for a usable credential first.
async fn provider_config(config: &Config) -> Result<Config> {
    if crate::portal::is_portal(&config.base_url) && config.api_key.trim().is_empty() {
        return crate::portal::resolve(config.clone()).await;
    }
    Ok(config.clone())
}

fn reply_excerpt(reply: &Reply) -> String {
    let text = reply.text();
    let detail = serde_json::from_str::<Value>(&text)
        .ok()
        .and_then(|value| value.pointer("/error/message").and_then(Value::as_str).map(str::to_owned))
        .unwrap_or_else(|| text.trim().chars().take(300).collect());
    if detail.is_empty() { "no detail".to_owned() } else { detail }
}

#[cfg(test)]
mod tests;

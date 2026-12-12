use super::*;
use crate::settings::ProfileSettings;
use serde_json::{Value, json};
use std::sync::Mutex;

#[derive(Clone, Debug)]
struct Call {
    method: &'static str,
    url: String,
    scope: Scope,
    headers: Vec<(String, String)>,
    body: String,
}

/// Answers the requests a tool builds and records them; it never reaches the network.
struct Fixture {
    replies: Mutex<Vec<Result<Reply>>>,
    calls: Mutex<Vec<Call>>,
}

impl Fixture {
    fn new(replies: Vec<Result<Reply>>) -> Self {
        Self { replies: Mutex::new(replies), calls: Mutex::new(Vec::new()) }
    }

    fn calls(&self) -> Vec<Call> {
        self.calls.lock().unwrap().clone()
    }

    fn record(&self, method: &'static str, url: String, scope: Scope, headers: Vec<(String, String)>, body: Vec<u8>) -> Result<Reply> {
        self.calls.lock().unwrap().push(Call { method, url, scope, headers, body: String::from_utf8_lossy(&body).into_owned() });
        let mut replies = self.replies.lock().unwrap();
        if replies.is_empty() {
            anyhow::bail!("no fixture reply left");
        }
        replies.remove(0)
    }
}

impl Transport for Fixture {
    fn get(&self, url: String, scope: Scope, headers: Vec<(String, String)>) -> Pending<'_> {
        Box::pin(async move { self.record("GET", url, scope, headers, Vec::new()) })
    }

    fn post(&self, url: String, scope: Scope, headers: Vec<(String, String)>, body: Vec<u8>) -> Pending<'_> {
        Box::pin(async move { self.record("POST", url, scope, headers, body) })
    }
}

const PNG: &[u8] = &[
    0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 0x0d, b'I', b'H', b'D', b'R',
];

fn profile() -> ProfileSettings {
    ProfileSettings::default()
}

fn route() -> Route {
    Route {
        endpoint: "http://127.0.0.1:9/v1/chat/completions".into(),
        protocol: Protocol::OpenAi,
        model: "model-a".into(),
        api_key: "sk-test".into(),
        images: None,
        portal: false,
        proxy: false,
    }
}

fn anthropic_route() -> Route {
    Route { endpoint: "https://api.anthropic.com/v1/messages".into(), protocol: Protocol::Anthropic, model: "claude".into(), api_key: "sk-ant".into(), ..route() }
}

fn workspace() -> (tempfile::TempDir, crate::tools::Context) {
    let dir = tempfile::tempdir().unwrap();
    let context = crate::tools::Context::new(dir.path()).unwrap();
    (dir, context)
}

fn request<'a>(settings: &'a ProfileSettings, route: &'a Route, context: &'a crate::tools::Context) -> Request<'a> {
    Request { settings, route, context }
}

fn search_reply(body: Value) -> Result<Reply> {
    Ok(Reply::json(200, body))
}

#[test]
fn every_tool_has_one_schema_and_one_capability() {
    for name in TOOLS {
        let spec = spec(name).unwrap_or_else(|| panic!("{name} needs a schema"));
        assert_eq!(spec["function"]["name"], name);
        assert_eq!(spec["function"]["parameters"]["additionalProperties"], false);
        assert!(spec["function"]["description"].as_str().is_some_and(|text| text.len() > 20));
        assert_eq!(Capability::of(name).unwrap().tool(), name);
    }
    assert!(spec("read_file").is_none());
    assert!(Capability::of("terminal").is_none());
    assert_eq!(spec("web_search").unwrap()["function"]["parameters"]["required"], json!(["query"]));
    assert_eq!(spec("vision_analyze").unwrap()["function"]["parameters"]["required"], json!(["source", "question"]));
    for capability in [Capability::Search, Capability::Extract, Capability::Vision, Capability::Image, Capability::Speech] {
        assert!(!capability.as_str().is_empty());
    }
}

#[test]
fn reports_publish_capability_and_entitlement_for_each_route() {
    let mut settings = profile();
    settings.web_search_url = "http://search.local".into();
    let published = reports(&settings, &route());
    assert_eq!(published.len(), TOOLS.len());
    let search = &published[0];
    assert_eq!((search.tool, search.capability), ("web_search", "web_search"));
    assert_eq!(search.provider, "searxng");
    assert!(search.available());
    assert_eq!(search.entitlement, "not_required");
    let extract = &published[1];
    assert_eq!(extract.provider, "direct-http");
    assert!(extract.available());
    let vision = &published[2];
    assert_eq!(vision.capability, "vision");
    assert_eq!(vision.provider, "127.0.0.1");
    assert_eq!(vision.model, "model-a");
    assert!(vision.available());
    assert_eq!(vision.entitlement, "entitled");
    let image = &published[3];
    assert_eq!((image.provider.as_str(), image.model.as_str()), ("nous-portal", crate::petgen::DEFAULT_MODEL));
    // The image route is entitled exactly when this profile is signed in to Nous Portal.
    assert_eq!(image.available(), crate::portal::is_available());
    assert_eq!(image.entitlement, if image.available() { "entitled" } else { "unentitled" });
    let speech = &published[4];
    assert_eq!(speech.provider, "127.0.0.1");
    assert!(!speech.available(), "an unset speech model is unconfigured");
    assert_eq!(speech.state, UNCONFIGURED);
    assert!(speech.detail.contains("speech_model"));
}

#[test]
fn a_disabled_or_unconfigured_route_publishes_why_and_is_not_advertised() {
    let mut settings = profile();
    settings.web_tools = false;
    settings.media_tools = false;
    let published = reports(&settings, &route());
    for report in &published {
        assert_eq!(report.state, DISABLED, "{} must be disabled", report.tool);
        assert!(report.detail.contains("turned off"));
        assert!(!report.available());
    }
    assert!(advertised(&settings, &route()).is_empty());

    let mut settings = profile();
    settings.speech_model = "tts-1".into();
    let speech = reports(&settings, &route()).into_iter().find(|report| report.tool == "text_to_speech").unwrap();
    assert!(speech.available());
    assert_eq!(speech.model, "tts-1");
    let names: Vec<String> = advertised(&settings, &route()).into_iter().filter_map(|spec| spec["function"]["name"].as_str().map(str::to_owned)).collect();
    assert_eq!(names, vec!["web_extract", "vision_analyze", "text_to_speech"]);
}

#[test]
fn an_uncredentialed_provider_is_unentitled_rather_than_silently_reused() {
    let anonymous = Route { api_key: String::new(), ..route() };
    let published = reports(&profile(), &anonymous);
    let vision = &published[2];
    assert_eq!(vision.state, UNENTITLED);
    assert_eq!(vision.entitlement, "unentitled");
    assert!(vision.detail.contains("no credential"));
    let mut settings = profile();
    settings.speech_model = "tts-1".into();
    let speech = reports(&settings, &anonymous).into_iter().find(|report| report.tool == "text_to_speech").unwrap();
    assert_eq!(speech.state, UNENTITLED, "a speech route without a key is unentitled");
    assert!(speech.detail.contains("no credential"));
}



#[tokio::test]
async fn a_route_that_cannot_run_answers_with_its_state_and_no_fallback() {
    let mut settings = profile();
    settings.web_tools = false;
    let (dir, context) = workspace();
    let _ = &dir;
    let fixture = Fixture::new(Vec::new());
    let value = invoke("web_search", &json!({"query":"anything"}), &request(&settings, &route(), &context), &fixture).await.unwrap();
    assert_eq!(value["state"], DISABLED);
    assert_eq!(value["tool"], "web_search");
    assert_eq!(value["capability"], "web_search");
    assert_eq!(value["fallback"], "none");
    assert!(value["error"].as_str().unwrap().contains("web_search is disabled"));
    assert!(fixture.calls().is_empty(), "an unavailable route must not reach a provider");
    assert!(invoke("read_file", &json!({}), &request(&settings, &route(), &context), &fixture).await.is_err());
}

#[tokio::test]
async fn web_search_reads_the_configured_instance_and_cites_each_result() {
    let mut settings = profile();
    settings.web_search_url = "http://search.local".into();
    let (dir, context) = workspace();
    let _ = &dir;
    let results: Vec<Value> = (1..=12)
        .map(|index| json!({"title": format!("Result {index}"), "url": format!("https://example.com/{index}"), "content": format!("excerpt {index}")}))
        .collect();
    let fixture = Fixture::new(vec![search_reply(json!({"results": results}))]);
    let value = invoke("web_search", &json!({"query":"hermes agent","max_results":99}), &request(&settings, &route(), &context), &fixture).await.unwrap();
    assert_eq!(value["provider"], "searxng");
    assert_eq!(value["query"], "hermes agent");
    assert_eq!(value["count"], MAX_SOURCES, "results stop at the published maximum");
    assert_eq!(value["citations"].as_array().unwrap().len(), MAX_SOURCES);
    assert_eq!(value["citations"][0], "https://example.com/1");
    assert!(value["summary"].as_str().unwrap().starts_with("1. Result 1 — https://example.com/1"));
    assert_eq!(value["results"][0]["excerpt"], "excerpt 1");
    let calls = fixture.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].method, "GET");
    assert_eq!(calls[0].scope, Scope::Configured);
    assert!(calls[0].url.starts_with("http://search.local/search?"), "{}", calls[0].url);
    assert!(calls[0].url.contains("q=hermes+agent") || calls[0].url.contains("q=hermes%20agent"), "{}", calls[0].url);
    assert!(calls[0].url.contains("format=json"));
}

#[tokio::test]
async fn web_search_clamps_the_floor_and_reports_empty_answers() {
    let mut settings = profile();
    settings.web_search_url = "http://search.local".into();
    let (dir, context) = workspace();
    let _ = &dir;
    let fixture = Fixture::new(vec![search_reply(json!({"results": [
        {"title": "A", "url": "https://a.example", "content": "a"},
        {"title": "B", "url": "https://b.example", "content": "b"},
    ]}))]);
    let value = invoke("web_search", &json!({"query":"q","max_results":0}), &request(&settings, &route(), &context), &fixture).await.unwrap();
    assert_eq!(value["count"], 1);

    let fixture = Fixture::new(vec![search_reply(json!({"results": []}))]);
    let error = invoke("web_search", &json!({"query":"q"}), &request(&settings, &route(), &context), &fixture).await.unwrap_err();
    assert!(format!("{error:#}").contains("no results"), "{error:#}");
}

#[tokio::test]
async fn web_search_keeps_a_refusal_and_a_malformed_answer_visible() {
    let mut settings = profile();
    settings.web_search_url = "http://search.local".into();
    let (dir, context) = workspace();
    let _ = &dir;
    let fixture = Fixture::new(vec![Ok(Reply { status: 503, content_type: "text/plain".into(), body: b"busy".to_vec() })]);
    let error = invoke("web_search", &json!({"query":"q"}), &request(&settings, &route(), &context), &fixture).await.unwrap_err();
    assert!(format!("{error:#}").contains("HTTP 503"), "{error:#}");

    let fixture = Fixture::new(vec![Ok(Reply { status: 200, content_type: "text/html".into(), body: b"<html>".to_vec() })]);
    let error = invoke("web_search", &json!({"query":"q"}), &request(&settings, &route(), &context), &fixture).await.unwrap_err();
    assert!(format!("{error:#}").contains("did not answer JSON"), "{error:#}");

    let fixture = Fixture::new(vec![Err(anyhow::anyhow!("no route to host"))]);
    let error = invoke("web_search", &json!({"query":"q"}), &request(&settings, &route(), &context), &fixture).await.unwrap_err();
    assert!(format!("{error:#}").contains("no route to host"), "{error:#}");
}

#[tokio::test]
async fn web_search_survives_a_result_without_a_link() {
    let mut settings = profile();
    settings.web_search_url = "http://search.local".into();
    let (dir, context) = workspace();
    let _ = &dir;
    let fixture = Fixture::new(vec![search_reply(json!({"results": [
        {"title": "no link", "content": "ignored"},
        {"title": "", "url": "https://kept.example", "content": ""},
    ]}))]);
    let value = invoke("web_search", &json!({"query":"q"}), &request(&settings, &route(), &context), &fixture).await.unwrap();
    assert_eq!(value["count"], 1);
    assert_eq!(value["results"][0]["title"], "https://kept.example");
    assert_eq!(value["results"][0]["excerpt"], "");
}

#[tokio::test]
async fn web_extract_reads_a_public_page_with_its_title_and_link() {
    let (dir, context) = workspace();
    let _ = &dir;
    let html = "<html><head><title>Fixture &amp; page</title><script>steal()</script></head>\
                <body><p>First paragraph.</p><p>Second paragraph.</p></body></html>";
    let fixture = Fixture::new(vec![Ok(Reply { status: 200, content_type: "text/html; charset=utf-8".into(), body: html.as_bytes().to_vec() })]);
    let value = invoke("web_extract", &json!({"url":"https://example.com/page"}), &request(&profile(), &route(), &context), &fixture).await.unwrap();
    assert_eq!(value["title"], "Fixture & page");
    assert_eq!(value["url"], "https://example.com/page");
    assert_eq!(value["content_type"], "text/html");
    assert_eq!(value["citations"], json!(["https://example.com/page"]));
    let content = value["content"].as_str().unwrap();
    assert!(content.contains("First paragraph.") && content.contains("Second paragraph."), "{content}");
    assert!(!content.contains("steal()"), "scripts are dropped: {content}");
    let calls = fixture.calls();
    assert_eq!(calls[0].scope, Scope::Public, "a page the model chose is fetched as a public address");
    assert_eq!(calls[0].headers[0].0, "accept");
}

#[tokio::test]
async fn web_extract_refuses_a_link_it_cannot_read_or_a_page_with_no_text() {
    let (dir, context) = workspace();
    let _ = &dir;
    let fixture = Fixture::new(Vec::new());
    let error = invoke("web_extract", &json!({"url":"file:///etc/passwd"}), &request(&profile(), &route(), &context), &fixture).await.unwrap_err();
    assert!(format!("{error:#}").contains("http(s) links only"), "{error:#}");

    let fixture = Fixture::new(vec![Ok(Reply { status: 200, content_type: "application/pdf".into(), body: b"%PDF-1.7".to_vec() })]);
    let error = invoke("web_extract", &json!({"url":"https://example.com/doc.pdf"}), &request(&profile(), &route(), &context), &fixture).await.unwrap_err();
    assert!(format!("{error:#}").contains("not application/pdf"), "{error:#}");

    let fixture = Fixture::new(vec![Ok(Reply { status: 200, content_type: "text/plain".into(), body: b"   \n  ".to_vec() })]);
    let error = invoke("web_extract", &json!({"url":"https://example.com/empty"}), &request(&profile(), &route(), &context), &fixture).await.unwrap_err();
    assert!(format!("{error:#}").contains("no readable text"), "{error:#}");

    let fixture = Fixture::new(vec![Ok(Reply { status: 404, content_type: "text/html".into(), body: Vec::new() })]);
    let error = invoke("web_extract", &json!({"url":"https://example.com/gone"}), &request(&profile(), &route(), &context), &fixture).await.unwrap_err();
    assert!(format!("{error:#}").contains("HTTP 404"), "{error:#}");
}

#[test]
fn a_long_page_is_cut_at_the_published_limit_and_a_plain_body_keeps_its_link() {
    let long = "a".repeat(MAX_EXTRACT_CHARS + 10);
    let (title, content) = page("https://example.com/long", &long, false);
    assert_eq!(title, "https://example.com/long");
    assert!(content.ends_with("… (truncated)"));
    assert!(content.len() <= MAX_EXTRACT_CHARS + "… (truncated)".len() + 2);

    let (title, content) = page("https://example.com/short", "plain text", false);
    assert_eq!(title, "https://example.com/short");
    assert_eq!(content, "plain text");

    let (title, content) = page("https://example.com/multi", "<html><body><h1>Heading</h1>body</body></html>", true);
    assert_eq!(title, "https://example.com/multi", "an untitled page keeps its link");
    assert!(content.contains("Heading"));
}

#[test]
fn a_multibyte_page_is_cut_on_a_character_boundary() {
    let long = "é".repeat(MAX_EXTRACT_CHARS);
    let (_, content) = page("https://example.com/utf8", &long, false);
    assert!(content.is_char_boundary(content.len()));
    assert!(content.ends_with("… (truncated)"));
    assert!(content.chars().count() <= MAX_EXTRACT_CHARS + 16);
}

#[test]
fn a_title_is_read_from_html_and_decoded() {
    assert_eq!(html_title("<html><head><TITLE>One &lt;two&gt;</TITLE></head></html>"), "One <two>");
    assert_eq!(html_title("<html><body>no title</body></html>"), "");
}

#[tokio::test]
async fn vision_sends_the_image_as_a_provider_part_and_returns_the_answer() {
    let (dir, context) = workspace();
    let image = Reply { status: 200, content_type: "image/png".into(), body: PNG.to_vec() };
    let fixture = Fixture::new(vec![Ok(image), search_reply(json!({"choices": [{"message": {"content": "A four-pixel fixture."}}]}))]);
    let value = invoke(
        "vision_analyze",
        &json!({"source":"https://example.com/chart.png","question":"What is in this chart?"}),
        &request(&profile(), &route(), &context),
        &fixture,
    )
    .await
    .unwrap();
    assert_eq!(value["answer"], "A four-pixel fixture.");
    assert_eq!(value["mime"], "image/png");
    assert_eq!(value["model"], "model-a");
    assert_eq!(value["protocol"], "chat-completions");
    let calls = fixture.calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].scope, Scope::Public, "the file link is fetched as a public address");
    assert_eq!(calls[1].method, "POST");
    assert_eq!(calls[1].url, "http://127.0.0.1:9/v1/chat/completions");
    assert_eq!(calls[1].headers, vec![("authorization".to_owned(), "Bearer sk-test".to_owned())]);
    let body: Value = serde_json::from_str(&calls[1].body).unwrap();
    assert_eq!(body["model"], "model-a");
    assert_eq!(body["stream"], false);
    let content = body["messages"][0]["content"].as_array().unwrap();
    assert_eq!(content[0]["type"], "text");
    assert_eq!(content[0]["text"], "What is in this chart?");
    let image = content[1]["image_url"]["url"].as_str().unwrap();
    assert!(image.starts_with("data:image/png;base64,"), "{image}");
    assert_eq!(image, format!("data:image/png;base64,{}", STANDARD.encode(PNG)));
    let _ = dir;
}

#[tokio::test]
async fn vision_reads_a_workspace_file_and_speaks_anthropic_on_that_route() {
    let (dir, context) = workspace();
    std::fs::write(dir.path().join("chart.png"), PNG).unwrap();
    let config = anthropic_route();
    let fixture = Fixture::new(vec![search_reply(json!({"content": [{"type": "text", "text": "Two bars."}]}))]);
    let value = invoke(
        "vision_analyze",
        &json!({"source":"chart.png","question":"How many bars?"}),
        &request(&profile(), &config, &context),
        &fixture,
    )
    .await
    .unwrap();
    assert_eq!(value["answer"], "Two bars.");
    assert_eq!(value["protocol"], "anthropic-messages");
    let calls = fixture.calls();
    assert_eq!(calls.len(), 1, "a workspace file is read locally, not fetched");
    assert_eq!(calls[0].url, "https://api.anthropic.com/v1/messages");
    assert_eq!(calls[0].headers[0], ("x-api-key".to_owned(), "sk-ant".to_owned()));
    assert_eq!(calls[0].headers[1].0, "anthropic-version");
    let body: Value = serde_json::from_str(&calls[0].body).unwrap();
    assert_eq!(body["max_tokens"], 1024);
    assert_eq!(body["messages"][0]["content"][1]["type"], "image");
    assert_eq!(body["messages"][0]["content"][1]["source"]["media_type"], "image/png");
}

#[tokio::test]
async fn vision_answers_a_pdf_question_with_a_file_part() {
    let (dir, context) = workspace();
    std::fs::write(dir.path().join("report.pdf"), b"%PDF-1.7\nfixture").unwrap();
    let config = Route { model: "resp-model".into(), ..route() };
    let fixture = Fixture::new(vec![search_reply(json!({"choices": [{"message": {"content": "One page."}}]}))]);
    let value = invoke(
        "vision_analyze",
        &json!({"source": dir.path().join("report.pdf").to_string_lossy(), "question": "How many pages?"}),
        &request(&profile(), &config, &context),
        &fixture,
    )
    .await
    .unwrap();
    assert_eq!(value["mime"], "application/pdf");
    assert_eq!(value["answer"], "One page.");
    let body: Value = serde_json::from_str(&fixture.calls()[0].body).unwrap();
    let file = &body["messages"][0]["content"][1]["file"];
    assert_eq!(file["filename"], "source");
    assert!(file["file_data"].as_str().unwrap().starts_with("data:application/pdf;base64,"));
}

#[tokio::test]
async fn vision_refuses_a_source_that_is_not_an_image_or_a_pdf() {
    let (dir, context) = workspace();
    std::fs::write(dir.path().join("notes.txt"), b"text").unwrap();
    let fixture = Fixture::new(Vec::new());
    let error = invoke(
        "vision_analyze",
        &json!({"source":"notes.txt","question":"what?"}),
        &request(&profile(), &route(), &context),
        &fixture,
    )
    .await
    .unwrap_err();
    assert!(format!("{error:#}").contains("not text/plain"), "{error:#}");

    let fixture = Fixture::new(vec![Ok(Reply { status: 200, content_type: "video/mp4".into(), body: b"mp4".to_vec() })]);
    let error = invoke(
        "vision_analyze",
        &json!({"source":"https://example.com/clip.mp4","question":"what?"}),
        &request(&profile(), &route(), &context),
        &fixture,
    )
    .await
    .unwrap_err();
    assert!(format!("{error:#}").contains("not video/mp4"), "{error:#}");
    assert_eq!(fixture.calls().len(), 1, "the model is not called for an unsupported file");
}

#[tokio::test]
async fn vision_reports_a_model_refusal_with_the_provider_reason() {
    let (dir, context) = workspace();
    let refusal = json!({"error": {"message": "model does not support image input"}});
    let image = Reply { status: 200, content_type: "image/png".into(), body: PNG.to_vec() };
    let fixture = Fixture::new(vec![Ok(image), Ok(Reply::json(400, refusal))]);
    let error = invoke(
        "vision_analyze",
        &json!({"source":"https://example.com/a.png","question":"what?"}),
        &request(&profile(), &route(), &context),
        &fixture,
    )
    .await
    .unwrap_err();
    let text = format!("{error:#}");
    assert!(text.contains("HTTP 400") && text.contains("model does not support image input"), "{text}");
    let _ = dir;
}

#[tokio::test]
async fn text_to_speech_saves_audio_as_a_tool_attachment() {
    let (dir, context) = workspace();
    let mut settings = profile();
    settings.speech_model = "tts-1".into();
    settings.speech_voice = "alloy".into();
    let mp3 = b"ID3\x04\x00\x00\x00\x00\x00\x00fixture".to_vec();
    let fixture = Fixture::new(vec![Ok(Reply { status: 200, content_type: "audio/mpeg".into(), body: mp3.clone() })]);
    let value = invoke("text_to_speech", &json!({"text":"Hello from Mercury."}), &request(&settings, &route(), &context), &fixture).await.unwrap();
    assert_eq!(value["isError"], false);
    assert_eq!(value["content"][1]["type"], "audio");
    assert_eq!(value["content"][1]["mimeType"], "audio/mpeg");
    assert_eq!(value["content"][1]["data"], STANDARD.encode(&mp3));
    assert!(value["content"][0]["text"].as_str().unwrap().contains("audio/mpeg"));
    let calls = fixture.calls();
    assert_eq!(calls[0].url, "http://127.0.0.1:9/v1/audio/speech");
    let body: Value = serde_json::from_str(&calls[0].body).unwrap();
    assert_eq!(body["model"], "tts-1");
    assert_eq!(body["voice"], "alloy");
    assert_eq!(body["input"], "Hello from Mercury.");
    assert_eq!(body["response_format"], "mp3");

    // The same block the MCP path uses stores the bytes and hands them back to the model.
    let (summary, content) = crate::tool_media::ToolContent::capture(&value, dir.path(), &settings).unwrap();
    assert!(summary.contains("audio/mpeg"), "{summary}");
    let parts = content.parts(dir.path()).unwrap();
    assert_eq!(parts["parts"][1]["mime"], "audio/mpeg");
    assert_eq!(STANDARD.decode(parts["parts"][1]["data"].as_str().unwrap()).unwrap(), mp3);
}

#[tokio::test]
async fn text_to_speech_defaults_a_missing_content_type_and_rejects_non_audio() {
    let (dir, context) = workspace();
    let mut settings = profile();
    settings.speech_model = "tts-1".into();
    let mp3 = b"ID3\x04\x00\x00\x00\x00\x00\x00fixture".to_vec();
    let fixture = Fixture::new(vec![Ok(Reply { status: 200, content_type: String::new(), body: mp3.clone() })]);
    let value = invoke("text_to_speech", &json!({"text":"Hello."}), &request(&settings, &route(), &context), &fixture).await.unwrap();
    assert_eq!(value["content"][1]["mimeType"], "audio/mpeg");

    let fixture = Fixture::new(vec![Ok(Reply { status: 200, content_type: "text/html".into(), body: b"<html>".to_vec() })]);
    let error = invoke("text_to_speech", &json!({"text":"Hello."}), &request(&settings, &route(), &context), &fixture).await.unwrap_err();
    assert!(format!("{error:#}").contains("not audio"), "{error:#}");

    let fixture = Fixture::new(vec![Ok(Reply::json(429, json!({"error": {"message": "slow down"}})))]);
    let error = invoke("text_to_speech", &json!({"text":"Hello."}), &request(&settings, &route(), &context), &fixture).await.unwrap_err();
    assert!(format!("{error:#}").contains("HTTP 429"), "{error:#}");
    let _ = dir;
}

#[tokio::test]
async fn image_generation_posts_the_body_and_keeps_inline_bytes() {
    let (dir, context) = workspace();
    let _ = &context;
    let portal = Config { base_url: "https://inference.example/v1".into(), model: "image".into(), api_key: "portal".into(), ..Config::default() };
    let data = format!("data:image/png;base64,{}", STANDARD.encode(PNG));
    let fixture = Fixture::new(vec![search_reply(json!({"choices": [{"message": {"images": [{"image_url": {"url": data}}]}}]}))]);
    let value = image(&json!({"prompt":"a calm fox"}), &profile(), &portal, &fixture).await.unwrap();
    assert_eq!(value["content"][1]["mimeType"], "image/png");
    assert_eq!(value["content"][1]["data"], STANDARD.encode(PNG));
    let calls = fixture.calls();
    assert_eq!(calls[0].url, "https://inference.example/v1/chat/completions");
    assert_eq!(calls[0].headers, vec![("authorization".to_owned(), "Bearer portal".to_owned())]);
    let body: Value = serde_json::from_str(&calls[0].body).unwrap();
    assert_eq!(body["model"], crate::petgen::DEFAULT_MODEL);
    assert_eq!(body["modalities"], json!(["image", "text"]));
    assert_eq!(body["messages"][0]["content"], "a calm fox");
    let _ = dir;
}

#[tokio::test]
async fn image_generation_fetches_a_linked_result_and_refuses_a_non_image() {
    let portal = Config { base_url: "https://inference.example/v1".into(), model: "image".into(), api_key: "portal".into(), ..Config::default() };
    let link = json!({"choices": [{"message": {"content": [{"image_url": {"url": "https://cdn.example/out.png"}}]}}]});
    let fixture = Fixture::new(vec![search_reply(link), Ok(Reply { status: 200, content_type: "image/png".into(), body: PNG.to_vec() })]);
    let value = image(&json!({"prompt":"a fox"}), &profile(), &portal, &fixture).await.unwrap();
    assert_eq!(value["content"][1]["mimeType"], "image/png");
    let calls = fixture.calls();
    assert_eq!(calls[1].scope, Scope::Public);
    assert_eq!(calls[1].url, "https://cdn.example/out.png");

    let choice = json!({"choices": [{"message": {"content": [{"image_url": {"url": "data:application/pdf;base64,JVBERi0="}}]}}]});
    let fixture = Fixture::new(vec![search_reply(choice)]);
    let error = image(&json!({"prompt":"a fox"}), &profile(), &portal, &fixture).await.unwrap_err();
    assert!(format!("{error:#}").contains("returned application/pdf"), "{error:#}");

    let fixture = Fixture::new(vec![search_reply(json!({"choices": [{"message": {}}]}))]);
    let error = image(&json!({"prompt":"a fox"}), &profile(), &portal, &fixture).await.unwrap_err();
    assert!(format!("{error:#}").contains("returned no image"), "{error:#}");

    let fixture = Fixture::new(vec![Ok(Reply::json(403, json!({"error": {"message": "subscription required"}})))]);
    let error = image(&json!({"prompt":"a fox"}), &profile(), &portal, &fixture).await.unwrap_err();
    let text = format!("{error:#}");
    assert!(text.contains("HTTP 403") && text.contains("subscription required"), "{text}");
}

#[test]
fn arguments_are_bounded_and_named_in_every_refusal() {
    assert_eq!(argument(&json!({"query":"  spaced  "}), "query", 20).unwrap(), "spaced");
    assert!(argument(&json!({}), "query", 20).unwrap_err().to_string().contains("query is required"));
    assert!(argument(&json!({"query":"   "}), "query", 20).unwrap_err().to_string().contains("query is required"));
    assert!(argument(&json!({"query":"12345"}), "query", 4).unwrap_err().to_string().contains("longer than 4 characters"));
    assert!(argument(&json!({"query":7}), "query", 20).unwrap_err().to_string().contains("query is required"));
}

#[test]
fn the_route_keeps_its_endpoint_and_authentication() {
    assert_eq!(route().host(), "127.0.0.1");
    assert_eq!(route().api_root(), "http://127.0.0.1:9/v1", "a complete chat endpoint keeps its API root");
    assert_eq!(auth(&route()), vec![("authorization".to_owned(), "Bearer sk-test".to_owned())]);
    assert_eq!(auth(&anthropic_route())[0], ("x-api-key".to_owned(), "sk-ant".to_owned()));
    let anonymous = Route { api_key: "  ".into(), ..route() };
    assert!(auth(&anonymous).is_empty());
    assert_eq!(protocol_name(Protocol::OpenAi), "chat-completions");
    assert_eq!(protocol_name(Protocol::Responses), "responses");
    assert_eq!(protocol_name(Protocol::Anthropic), "anthropic-messages");
}

#[test]
fn a_refusal_excerpt_prefers_the_provider_message() {
    let json_error = Reply::json(400, json!({"error": {"message": "bad image"}}));
    assert_eq!(reply_excerpt(&json_error), "bad image");
    let plain = Reply { status: 500, content_type: "text/plain".into(), body: b"  upstream down  ".to_vec() };
    assert_eq!(reply_excerpt(&plain), "upstream down");
    let empty = Reply { status: 500, content_type: "text/plain".into(), body: Vec::new() };
    assert_eq!(reply_excerpt(&empty), "no detail");
}

#[test]
fn answers_are_read_from_each_wire_shape() {
    let chat = json!({"choices": [{"message": {"content": "chat answer"}}]});
    assert_eq!(answer_text(&chat, Protocol::OpenAi), "chat answer");
    let messages = json!({"content": [{"type": "text", "text": "first"}, {"type": "tool_use"}, {"type": "text", "text": "second"}]});
    assert_eq!(answer_text(&messages, Protocol::Anthropic), "first\nsecond");
    let responses = json!({"output": [{"content": [{"type": "output_text", "text": "resp answer"}]}]});
    assert_eq!(answer_text(&responses, Protocol::Responses), "resp answer");
    assert_eq!(text_part(Protocol::Responses, "hi")["type"], "input_text");
    assert_eq!(text_part(Protocol::Anthropic, "hi")["type"], "text");
}

#[tokio::test]
async fn a_refused_route_never_falls_back_to_another_provider() {
    let mut settings = profile();
    settings.speech_model = "tts-1".into();
    let (dir, context) = workspace();
    let _ = dir;
    let refusal = json!({"error": {"type": "EntitlementError", "message": "OpenCode Go subscription required."}});
    let fixture = Fixture::new(vec![Ok(Reply::json(403, refusal))]);
    let error = invoke("text_to_speech", &json!({"text":"Hello."}), &request(&settings, &route(), &context), &fixture).await.unwrap_err();
    assert!(format!("{error:#}").contains("HTTP 403"), "{error:#}");
    assert_eq!(fixture.calls().len(), 1, "one route, one request, no fallback");
}

/// A loopback HTTP server the transport tests drive for real; the fixture
/// transport above never leaves the process.
async fn loopback() -> (String, tokio::task::JoinHandle<()>) {
    use axum::{Router, http::header, routing::{get, post}};
    let router = Router::new()
        .route("/json", get(|| async { ([(header::CONTENT_TYPE, "application/json")], "{\"ok\":true}") }))
        .route("/echo", post(|body: String| async move { body }))
        .route("/large", get(|| async { "a".repeat(MAX_REPLY_BYTES + 1) }))
        .route("/moved", get(|| async { (axum::http::StatusCode::FOUND, [(header::LOCATION, "/json")]) }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (base, server)
}

#[tokio::test]
async fn the_http_transport_reads_a_configured_reply() {
    let (base, server) = loopback().await;
    let reply = Http.get(format!("{base}/json"), Scope::Configured, Vec::new()).await.unwrap();
    assert_eq!(reply.status, 200);
    assert_eq!(reply.content_type, "application/json");
    assert_eq!(reply.text(), "{\"ok\":true}");
    drop(server);
}

#[tokio::test]
async fn the_http_transport_posts_a_body_and_headers() {
    let (base, server) = loopback().await;
    let headers = vec![("x-test".to_owned(), "one".to_owned()), ("authorization".to_owned(), "Bearer t".to_owned())];
    let reply = Http
        .post(format!("{base}/echo"), Scope::Configured, headers, b"{\"spoken\":true}".to_vec())
        .await
        .unwrap();
    assert_eq!(reply.status, 200);
    assert_eq!(reply.text(), "{\"spoken\":true}");
    drop(server);
}

#[tokio::test]
async fn the_http_transport_reports_a_status_it_did_not_follow() {
    let (base, server) = loopback().await;
    let reply = Http.get(format!("{base}/moved"), Scope::Configured, Vec::new()).await.unwrap();
    assert_eq!(reply.status, 302, "a redirect is reported, never followed");
    assert_eq!(reply.content_type, "");
    assert!(!reply.succeeded());
    drop(server);
}

#[tokio::test]
async fn the_http_transport_bounds_a_reply_and_reports_a_dead_endpoint() {
    let (base, server) = loopback().await;
    let error = Http.get(format!("{base}/large"), Scope::Configured, Vec::new()).await.unwrap_err();
    assert!(format!("{error:#}").contains("exceeds"), "{error:#}");
    drop(server);
    let error = Http.get("http://127.0.0.1:1/v1/models".into(), Scope::Configured, Vec::new()).await.unwrap_err();
    assert!(format!("{error:#}").contains("request failed"), "{error:#}");
}

#[tokio::test]
async fn the_http_transport_refuses_a_private_address_the_model_chose() {
    let (base, server) = loopback().await;
    let error = Http.get(format!("{base}/json"), Scope::Public, Vec::new()).await.unwrap_err();
    assert!(format!("{error:#}").contains("private network address"), "{error:#}");
    let error = Http.post(format!("{base}/echo"), Scope::Public, Vec::new(), b"x".to_vec()).await.unwrap_err();
    assert!(format!("{error:#}").contains("POST to a model-supplied address is refused"), "{error:#}");
    let error = Http.get("not a url".into(), Scope::Public, Vec::new()).await.unwrap_err();
    assert!(format!("{error:#}").contains("invalid URL"), "{error:#}");
    drop(server);
}

#[tokio::test]
async fn a_complete_endpoint_is_used_verbatim_and_the_route_decides_capability() {
    // The provider already resolved `/v1/messages`; the tool must not append the wire again.
    let (dir, context) = workspace();
    std::fs::write(dir.path().join("report.pdf"), b"%PDF-1.7\nfixture").unwrap();
    let fixture = Fixture::new(vec![search_reply(json!({"content": [{"type": "text", "text": "one page"}]}))]);
    let settings = profile();
    let value = invoke(
        "vision_analyze",
        &json!({"source": dir.path().join("report.pdf").to_string_lossy(), "question": "pages?"}),
        &request(&settings, &anthropic_route(), &context),
        &fixture,
    )
    .await
    .unwrap();
    assert_eq!(value["answer"], "one page");
    assert_eq!(fixture.calls()[0].url, "https://api.anthropic.com/v1/messages");

    // A model that advertises no image input is unsupported even with a key, and no request leaves.
    let text_only = Route { images: Some(false), ..route() };
    let report = super::report("vision_analyze", &settings, &text_only).unwrap();
    assert_eq!(report.state, UNSUPPORTED);
    assert!(report.detail.contains("does not advertise image input"));
    assert!(!available("vision_analyze", &settings, &text_only));
    let quiet = Fixture::new(Vec::new());
    let value = invoke("vision_analyze", &json!({"source":"https://example.com/a.png","question":"?"}), &request(&settings, &text_only, &context), &quiet).await.unwrap();
    assert_eq!(value["state"], UNSUPPORTED);
    assert_eq!(value["fallback"], "none");
    assert!(quiet.calls().is_empty());
}

#[test]
fn the_route_is_captured_from_the_selected_provider_before_any_fallback() {
    let selected = crate::provider::Provider::new_with_options(
        Config { base_url: "http://127.0.0.1:9/v1".into(), model: "selected-model".into(), api_key: "selected-key".into(), ..Config::default() },
        Default::default(),
    )
    .unwrap();
    let route = Route::of(&selected);
    assert_eq!(route.endpoint, "http://127.0.0.1:9/v1/chat/completions");
    assert_eq!(route.model, "selected-model");
    assert_eq!(route.api_key, "selected-key");
    assert_eq!(route.protocol, Protocol::OpenAi);
    assert!(!route.portal);
}

#[test]
fn speech_hangs_off_the_api_root_of_whatever_endpoint_the_route_resolved() {
    assert_eq!(route().api_root(), "http://127.0.0.1:9/v1");
    let complete = Route { endpoint: "https://api.openai.com/v1/responses".into(), protocol: Protocol::Responses, ..route() };
    assert_eq!(complete.api_root(), "https://api.openai.com/v1", "a complete endpoint still yields the speech root");
    let bare = Route { endpoint: "https://api.openai.com/v1/".into(), ..route() };
    assert_eq!(bare.api_root(), "https://api.openai.com/v1");
}

#[tokio::test]
async fn the_http_transport_marks_a_json_post_and_bounds_a_chunked_reply() {
    use axum::{Router, body::Body, http::HeaderMap, routing::{get, post}};
    use futures_util::stream;

    async fn seen_type(headers: HeaderMap) -> String {
        headers.get(axum::http::header::CONTENT_TYPE).and_then(|value| value.to_str().ok()).unwrap_or_default().to_owned()
    }
    fn chunks() -> Body {
        Body::from_stream(stream::iter((0..80).map(|_| Ok::<_, std::io::Error>(vec![b'a'; 64 * 1024]))))
    }
    let router = Router::new()
        .route("/type", post(seen_type))
        .route("/chunked", get(|| async { chunks() }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    let reply = Http.post(format!("{base}/type"), Scope::Configured, Vec::new(), b"{}".to_vec()).await.unwrap();
    assert_eq!(reply.text(), "application/json", "a tool POST says it is JSON");
    let error = Http.get(format!("{base}/chunked"), Scope::Configured, Vec::new()).await.unwrap_err();
    assert!(format!("{error:#}").contains("exceeds"), "{error:#}");
    drop(server);
}

#[test]
fn the_reply_bound_and_the_page_bound_are_exact() {
    assert_eq!(MAX_REPLY_BYTES, 4 * 1024 * 1024);
    assert_eq!(MAX_EXTRACT_CHARS, 60_000);
    // Exactly at the limit is kept; one byte more is cut.
    let exact = "a".repeat(MAX_EXTRACT_CHARS);
    let (_, content) = page("https://example.com/exact", &exact, false);
    assert_eq!(content.len(), MAX_EXTRACT_CHARS, "the bound itself is not truncated");
    let over = "a".repeat(MAX_EXTRACT_CHARS + 1);
    let (_, content) = page("https://example.com/over", &over, false);
    assert!(content.ends_with("… (truncated)"));
    assert_eq!(content.trim_end_matches("… (truncated)").trim_end().len(), MAX_EXTRACT_CHARS, "a one-byte cut keeps the full bound");
    // A cut inside a two-byte character walks back to the previous boundary.
    let mixed = format!("a{}", "é".repeat(MAX_EXTRACT_CHARS));
    let (_, content) = page("https://example.com/mixed", &mixed, false);
    assert!(content.ends_with("… (truncated)"));
    assert_eq!(content.trim_end_matches("… (truncated)").trim_end().len(), MAX_EXTRACT_CHARS - 1);
}

#[test]
fn each_credential_family_and_marker_counts_as_entitled() {
    let mut settings = profile();
    settings.speech_model = "tts-1".into();
    let speech = |route: &Route| reports(&settings, route).into_iter().find(|report| report.tool == "text_to_speech").unwrap().state;
    assert_eq!(speech(&Route { api_key: "k".into(), ..route() }), AVAILABLE);
    assert_eq!(speech(&Route { api_key: String::new(), portal: true, ..route() }), AVAILABLE, "a portal sign-in is a credential");
    assert_eq!(speech(&Route { api_key: String::new(), proxy: true, ..route() }), AVAILABLE, "a local proxy carries its own credential");
    assert_eq!(speech(&Route { api_key: "  ".into(), portal: false, proxy: false, ..route() }), UNENTITLED);
}

#[tokio::test]
async fn a_plain_text_page_that_starts_with_markup_still_gets_its_title() {
    let (dir, context) = workspace();
    let _ = &dir;
    let html = "<html><head><title>Sniffed</title></head><body>Body text</body></html>";
    let fixture = Fixture::new(vec![Ok(Reply { status: 200, content_type: "text/plain".into(), body: html.as_bytes().to_vec() })]);
    let value = invoke("web_extract", &json!({"url":"https://example.com/sniffed"}), &request(&profile(), &route(), &context), &fixture).await.unwrap();
    assert_eq!(value["title"], "Sniffed", "markup is detected even when the provider says text/plain");
    assert!(value["content"].as_str().unwrap().contains("Body text"));
}

#[test]
fn the_route_records_its_proxy_and_falls_back_without_a_provider() {
    let proxy = || Config {
        base_url: "http://127.0.0.1:8317/v1".into(),
        model: "m".into(),
        api_key: "k".into(),
        kind: crate::ProviderKind::CliProxyApi,
        ..Config::default()
    };
    assert!(Route::from_config(&proxy()).proxy, "a subscription proxy route is marked");
    assert!(!Route::from_config(&Config { kind: crate::ProviderKind::Auto, ..proxy() }).proxy);
    // A configuration a provider cannot build still publishes its account family.
    let broken = Config { base_url: "not a url".into(), ..proxy() };
    let route = Route::from_config(&broken);
    assert!(route.proxy);
    assert!(route.endpoint.contains("not a url"));
}

#[test]
fn the_profile_tool_switches_gate_each_new_tool() {
    let mut settings = profile();
    settings.mcp_tools = true;
    settings.web_tools = false;
    settings.media_tools = false;
    for name in ["web_search", "web_extract", "vision_analyze", "image_generate", "text_to_speech"] {
        assert!(!settings.tool_enabled(name), "{name} must follow its own switch");
    }
    settings.web_tools = true;
    assert!(settings.tool_enabled("web_search") && settings.tool_enabled("web_extract"));
    assert!(!settings.tool_enabled("vision_analyze"));
    settings.media_tools = true;
    assert!(settings.tool_enabled("image_generate") && settings.tool_enabled("text_to_speech"));
}

#[test]
fn a_workspace_attachment_is_bounded_and_must_exist() {
    let (dir, context) = workspace();
    std::fs::write(dir.path().join("big.bin"), vec![b'a'; 1_048_576 + 1]).unwrap();
    let error = crate::tools::read_attachment(&context, "big.bin").unwrap_err();
    assert!(format!("{error:#}").contains("1 MiB"), "{error:#}");
    std::fs::write(dir.path().join("exact.bin"), vec![b'a'; 1_048_576]).unwrap();
    assert_eq!(crate::tools::read_attachment(&context, "exact.bin").unwrap().len(), 1_048_576);
    std::fs::write(dir.path().join("empty.bin"), b"").unwrap();
    assert!(crate::tools::read_attachment(&context, "empty.bin").is_err());
    assert!(crate::tools::read_attachment(&context, "missing.bin").is_err());
}

#[tokio::test]
async fn a_public_target_refuses_credentials_and_other_schemes() {
    for url in ["http://user@example.com/x", "http://user:secret@example.com/x", "ftp://example.com/x"] {
        let parsed = reqwest::Url::parse(url).unwrap();
        let error = crate::references::public_addresses(&parsed).await.unwrap_err();
        assert_eq!(error, "only plain http(s) links are fetched", "{url}");
    }
}

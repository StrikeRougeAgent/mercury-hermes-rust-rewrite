//! Tools Mercury adds for a server's resources and prompts, only when the server's `initialize`
//! answer advertises them, so a tools-only server never offers calls that cannot work. A tool the
//! server itself lists under the same name wins.
use serde_json::{Value, json};

/// Field of a stored definition naming the MCP method a generated tool calls. Never sent to the
/// model: the model sees only a tool's name, description and input schema.
pub(super) const METHOD: &str = "x-mercury-method";

const CURSOR: (&str, &str) = (
    "cursor",
    "The nextCursor from an earlier page, to list the next one",
);

/// Name, capability, MCP method, description, required argument and its description.
const UTILITIES: [(&str, &str, &str, &str, Option<(&str, &str)>); 4] = [
    (
        "list_resources",
        "resources",
        "resources/list",
        "List the resources this MCP server offers",
        None,
    ),
    (
        "read_resource",
        "resources",
        "resources/read",
        "Read a resource from this MCP server by URI",
        Some(("uri", "URI of the resource to read")),
    ),
    (
        "list_prompts",
        "prompts",
        "prompts/list",
        "List the prompts this MCP server offers",
        None,
    ),
    (
        "get_prompt",
        "prompts",
        "prompts/get",
        "Get a prompt from this MCP server by name",
        Some(("name", "Name of the prompt to get")),
    ),
];

pub(crate) fn is_tool_method(method: &str) -> bool {
    method == "tools/call" || UTILITIES.iter().any(|(_, _, rpc, ..)| *rpc == method)
}

/// Definitions for the generated tools `capabilities` allows, in the shape of a listed tool.
pub(super) fn definitions(capabilities: &Value) -> Vec<Value> {
    UTILITIES
        .iter()
        .filter(|(_, capability, ..)| capabilities.get(*capability).is_some_and(Value::is_object))
        .map(|(name, _, method, description, required)| {
            let schema = match required {
                Some((argument, about)) => {
                    let mut properties = json!({ *argument: {"type":"string","description":about} });
                    if *name == "get_prompt" {
                        properties["arguments"] = json!({"type":"object","description":"Arguments for the prompt","additionalProperties":{"type":"string"}});
                    }
                    json!({"type":"object","properties":properties,"required":[argument]})
                }
                None => json!({"type":"object","properties":{CURSOR.0:{"type":"string","description":CURSOR.1}}}),
            };
            json!({"name":name,"description":description,"inputSchema":schema,METHOD:method})
        })
        .collect()
}

/// The MCP method and parameters that call `tool` with the model's `args`.
pub(super) fn request(tool: &Value, args: &Value) -> (String, Value) {
    match tool[METHOD].as_str() {
        Some(method) => (method.to_owned(), args.clone()),
        None => (
            "tools/call".to_owned(),
            json!({"name":tool["name"],"arguments":args}),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::super::Mcp;
    use axum::{Json, Router, extract::Path, response::IntoResponse, routing::post};
    use serde_json::{Value, json};

    /// `/full` advertises resources and prompts and lists its own `get_prompt` tool; `/tools`
    /// advertises tools only.
    async fn server() -> String {
        let route = post(
            |Path(kind): Path<String>, Json(msg): Json<Value>| async move {
                let reply = |result: Value| {
                    Json(json!({"jsonrpc":"2.0","id":msg["id"],"result":result})).into_response()
                };
                let params = &msg["params"];
                match msg["method"].as_str().unwrap_or_default() {
                    "initialize" => {
                        let capabilities = match kind.as_str() {
                            "full" | "limit" => json!({"tools":{},"resources":{},"prompts":{}}),
                            "resources" => json!({"resources":{}}),
                            "prompts" => json!({"prompts":{}}),
                            "empty" => json!({}),
                            _ => json!({"tools":{}}),
                        };
                        let mut response = reply(
                            json!({"protocolVersion":"2025-06-18","capabilities":capabilities}),
                        );
                        response
                            .headers_mut()
                            .insert("mcp-session-id", "test-session".parse().unwrap());
                        response
                    }
                    "tools/list" if matches!(kind.as_str(), "resources" | "prompts") => {
                        axum::http::StatusCode::NOT_FOUND.into_response()
                    }
                    "tools/list" if kind == "limit" => {
                        let tools = (0..128).map(|i| json!({"name":format!("tool_{i}"),"inputSchema":{"type":"object"}})).collect::<Vec<_>>();
                        reply(json!({"tools":tools}))
                    }
                    "tools/list" => reply(
                        json!({"tools":[{"name":"get_prompt","description":"The server's own","inputSchema":{"type":"object"}, "x-mercury-method":"prompts/get"}]}),
                    ),
                    "tools/call" => reply(
                        json!({"content":[{"type":"text","text":format!("tool {}", params["name"])}]}),
                    ),
                    "resources/list" => reply(
                        json!({"resources":[{"uri":"file:///notes.md","name":"notes"}],"seen":params}),
                    ),
                    "resources/read" => {
                        reply(json!({"contents":[{"uri":params["uri"],"text":"# Notes"}]}))
                    }
                    "prompts/get" => reply(json!({"messages":[], "seen":params})),
                    "prompts/list" => reply(json!({"prompts":[{"name":"review"}]})),
                    _ => axum::http::StatusCode::ACCEPTED.into_response(),
                }
            },
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            axum::serve(listener, Router::new().route("/{kind}", route))
                .await
                .unwrap()
        });
        url
    }

    #[tokio::test]
    async fn discovery_does_not_require_an_unadvertised_tools_service() {
        let url = server().await;
        let connect = |kind: &str| format!("{url}/{kind}");
        let mut resources = Mcp::connect_http(&connect("resources"), None, vec![], "mcp")
            .await
            .unwrap();
        assert_eq!(resources.specs().len(), 2);
        assert!(resources.contains("mcp__read_resource"));
        assert!(!resources.contains("mcp__get_prompt"));
        resources.refresh_tools().await.unwrap();
        assert!(resources.contains("mcp__list_resources"));

        let mut prompts = Mcp::connect_http(&connect("prompts"), None, vec![], "mcp")
            .await
            .unwrap();
        assert_eq!(prompts.specs().len(), 2);
        assert!(!prompts.contains("mcp__list_resources"));
        let args = json!({"name":"review", "arguments":{"file":"notes.md"}});
        assert_eq!(
            prompts.call("mcp__get_prompt", &args).await.unwrap()["seen"],
            args
        );
        assert!(
            Mcp::connect_http(&connect("empty"), None, vec![], "mcp")
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn generated_tools_observe_the_name_limit_and_parallel_calls_keep_their_method() {
        let url = format!("{}/resources", server().await);
        let prefix = "p".repeat(64 - "__read_resource".len());
        let client = Mcp::connect_http(&url, None, vec![], &prefix)
            .await
            .unwrap();
        assert!(client.contains(&format!("{prefix}__read_resource")));
        assert!(!client.contains(&format!("{prefix}__list_resources")));

        let profile = tempfile::tempdir().unwrap();
        let patch = json!({"mcp_server_settings":{(url.clone()):{
            "supports_parallel_tool_calls":true,
            "sampling":{"enabled":false},
            "elicitation":{"enabled":false}
        }}});
        crate::settings::ProfileSettings::update(profile.path(), patch.as_object().unwrap())
            .unwrap();
        let mut client = Mcp::connect(&url, None).await.unwrap().bound(
            profile.path(),
            "fixture".into(),
            |_, _| true,
        );
        let read = client
            .prepare_parallel("mcp__read_resource", json!({"uri":"file:///notes.md"}))
            .unwrap();
        let reply = read.run().await.unwrap().unwrap();
        assert_eq!(reply["contents"][0]["uri"], "file:///notes.md");
    }

    #[tokio::test]
    async fn discovery_preserves_real_tools_at_the_model_limit() {
        let url = server().await;
        let mut server = Mcp::connect_http(&format!("{url}/limit"), None, vec![], "mcp")
            .await
            .unwrap();
        assert_eq!(server.specs().len(), 128);
        assert!(server.contains("mcp__tool_127"));
        assert!(!server.contains("mcp__list_resources"));
        server.filter_tools(crate::settings::McpToolFilter {
            include: Some(vec!["list_resources".into()]),
            exclude: vec![],
        });
        assert_eq!(server.specs().len(), 1);
        assert!(server.contains("mcp__list_resources"));
    }

    #[test]
    fn generated_methods_use_the_same_timeout_and_acknowledgement_as_listed_tools() {
        for method in [
            "tools/call",
            "resources/list",
            "resources/read",
            "prompts/list",
            "prompts/get",
        ] {
            assert!(super::is_tool_method(method), "{method}");
        }
        for method in ["initialize", "tools/list", "hermes/hook"] {
            assert!(!super::is_tool_method(method), "{method}");
        }
    }

    #[test]
    fn only_get_prompt_takes_prompt_arguments() {
        let definitions = super::definitions(&json!({"resources":{},"prompts":{}}));
        let schema = |name: &str| {
            definitions.iter().find(|tool| tool["name"] == name).unwrap()["inputSchema"].clone()
        };
        assert_eq!(schema("get_prompt")["properties"]["arguments"]["type"], "object");
        assert_eq!(schema("get_prompt")["required"], json!(["name"]));
        assert!(schema("read_resource")["properties"].get("arguments").is_none());
        assert_eq!(schema("read_resource")["required"], json!(["uri"]));
    }

    #[tokio::test]
    async fn advertised_resources_and_prompts_become_tools_and_the_servers_own_tool_wins() {
        let url = server().await;
        let mut full = Mcp::connect_http(&format!("{url}/full"), None, vec![], "mcp")
            .await
            .unwrap();
        let mut names: Vec<String> = full
            .specs()
            .iter()
            .map(|spec| spec["function"]["name"].as_str().unwrap().to_owned())
            .collect();
        names.sort();
        assert_eq!(
            names,
            [
                "mcp__get_prompt",
                "mcp__list_prompts",
                "mcp__list_resources",
                "mcp__read_resource"
            ]
        );
        assert!(
            full.specs()
                .iter()
                .all(|spec| !spec.to_string().contains(super::METHOD))
        );

        let read = full
            .call("mcp__read_resource", &json!({"uri":"file:///notes.md"}))
            .await
            .unwrap();
        assert_eq!(
            read["contents"][0],
            json!({"uri":"file:///notes.md","text":"# Notes"})
        );
        let listed = full
            .call("mcp__list_resources", &json!({"cursor":"page-2"}))
            .await
            .unwrap();
        assert_eq!(listed["resources"][0]["name"], "notes");
        assert_eq!(listed["seen"], json!({"cursor":"page-2"}));
        assert_eq!(
            full.call("mcp__list_prompts", &json!({})).await.unwrap()["prompts"][0]["name"],
            "review"
        );
        assert_eq!(
            full.call("mcp__get_prompt", &json!({"name":"review"}))
                .await
                .unwrap()["content"][0]["text"],
            "tool \"get_prompt\""
        );

        // Still there after the list is refreshed, and a filter can drop them like any tool.
        full.refresh_tools().await.unwrap();
        assert!(full.contains("mcp__read_resource"));
        full.filter_tools(crate::settings::McpToolFilter {
            include: None,
            exclude: vec!["list_*".into()],
        });
        full.refresh_tools().await.unwrap();
        assert!(!full.contains("mcp__list_resources") && full.contains("mcp__read_resource"));

        let tools_only = Mcp::connect_http(&format!("{url}/tools"), None, vec![], "mcp")
            .await
            .unwrap();
        assert_eq!(tools_only.specs().len(), 1);
        assert!(!tools_only.contains("mcp__read_resource"));
    }
}

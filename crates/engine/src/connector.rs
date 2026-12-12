//! Profile override of the existing HTTP MCP transport, scoped to the exact
//! configured URL. Environment-based setups keep working without migration.
use crate::mcp::Mcp;
use anyhow::{Context,Result,ensure};
use reqwest::Url;
use serde::{Deserialize,Serialize};
use std::{fs, io::Write, path::Path};

#[derive(Default,Deserialize,Serialize,PartialEq)]
struct Endpoint {url:String,token:Option<String>}
#[derive(Clone,Default)]
pub struct Summary{pub url:String,pub has_token:bool,pub environment:bool}
fn read(root:&Path)->Result<Option<Endpoint>>{
    let path=root.join("mcp-endpoint.json");
    match fs::symlink_metadata(&path){
        Err(e) if e.kind()==std::io::ErrorKind::NotFound=>Ok(None),
        Err(e)=>Err(e.into()),
        Ok(metadata)=>{ensure!(metadata.is_file()&&metadata.len()<=32768,"Invalid MCP configuration file");Ok(Some(serde_json::from_reader(fs::File::open(path)?)?))}
    }
}
fn effective(root:&Path)->Result<(Endpoint,bool)>{
    match read(root)?{
        Some(ep)=>Ok((ep,false)),
        None=>Ok((Endpoint{url:std::env::var("HERMES_RUST_MCP_URL").unwrap_or_default(),token:std::env::var("HERMES_RUST_MCP_TOKEN").ok()},true))
    }
}
pub fn summary(root:&Path)->Result<Summary>{
    let (ep,environment)=effective(root)?;
    let url=if ep.url.is_empty(){String::new()}else{validated(&ep.url)?.to_string()};
    Ok(Summary{url,has_token:ep.token.as_deref().is_some_and(|s|!s.is_empty()),environment})
}
pub(crate) fn validated(url:&str)->Result<Url>{
    let url=Url::parse(url.trim()).context("Invalid MCP server URL")?;
    ensure!(url.scheme()=="https" || (url.scheme()=="http" && matches!(url.host_str(),Some("localhost"|"127.0.0.1"|"[::1]"))),"MCP requires HTTPS or a loopback HTTP endpoint");
    ensure!(url.host().is_some()&&url.username().is_empty()&&url.password().is_none()&&url.query().is_none()&&url.fragment().is_none(),"Enter an MCP URL without embedded credentials, query or fragment");
    Ok(url)
}
pub fn save(root:&Path,url:&str,new_key:&str,clear_key:bool)->Result<Summary>{
    let lock=fs::OpenOptions::new().create(true).truncate(false).read(true).write(true).open(root.join("mcp-endpoint.lock"))?;
    fs2::FileExt::lock_exclusive(&lock)?;
    let (old,_)=effective(root)?;
    let url=if url.trim().is_empty(){String::new()}else{validated(url)?.to_string()};
    ensure!(url.len()<8192&&new_key.len()<8192&&!new_key.chars().any(char::is_control),"Endpoint URL or credential is invalid");
    let same=validated(&old.url).is_ok_and(|old|old.as_str()==url);
    let token=if clear_key||url.is_empty(){None}else if !new_key.is_empty(){Some(new_key.to_owned())}else if same{old.token}else{None};
    let token=token.map(|token|if crate::secret::is_sealed(&token){Ok(token)}else{crate::secret::seal(root,&token)}).transpose()?;
    let endpoint=Endpoint{url,token};
    let mut temp=tempfile::NamedTempFile::new_in(root)?;
    serde_json::to_writer_pretty(&mut temp,&endpoint)?;temp.flush()?;temp.as_file().sync_all()?;
    temp.persist(root.join("mcp-endpoint.json"))?;
    summary(root)
}
pub(crate) async fn connect(root:&Path)->Result<Option<Mcp>>{
    let (endpoint,_)=effective(root)?;
    if endpoint.url.trim().is_empty(){return Ok(None)}
    let token=endpoint.token.as_deref().map(crate::secret::unseal).transpose()?;
    let url = validated(&endpoint.url)?;
    // A new credential can select a different principal at the same URL.
    let owner = crate::prompt_snapshot::identity(&[
        "profile MCP", url.as_str(), endpoint.token.as_deref().unwrap_or_default(),
    ]);
    let mut server = Mcp::connect(url.as_str(), token).await?;
    let filter = crate::settings::ProfileSettings::load(root)?
        .mcp_server_settings
        .remove(url.as_str())
        .unwrap_or_default()
        .tools;
    server.filter_tools(filter.clone());
    Ok(Some(server.bound(root, owner, move |profile, settings| {
        settings.connect_profile_mcp()
            && settings.mcp_server_settings.get(url.as_str()).map(|s| &s.tools).unwrap_or(&Default::default()) == &filter
            && effective(profile).is_ok_and(|(current, _)| current == endpoint)
    })))
}
pub async fn discover(root:&Path)->Result<Vec<String>>{
    let mut server=connect(root).await?.context("Configure an MCP server first")?;
    let names=server.specs().iter().filter_map(|s|s["function"]["name"].as_str().map(str::to_owned)).collect();
    server.close().await;Ok(names)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A server with three tools that answers without credentials.
    async fn three_tools() -> String {
        use axum::{Json, Router, response::IntoResponse, routing::post};
        let route = post(|Json(msg): Json<serde_json::Value>| async move {
            let reply = |result: serde_json::Value| {
                Json(serde_json::json!({"jsonrpc":"2.0","id":msg["id"],"result":result})).into_response()
            };
            match msg["method"].as_str().unwrap_or_default() {
                "initialize" => reply(serde_json::json!({"protocolVersion":"2025-06-18","capabilities":{"tools":{}}})),
                "tools/list" => {
                    let tools = ["read_file", "write_file", "delete_file"]
                        .map(|name| serde_json::json!({"name":name,"inputSchema":{"type":"object"}}));
                    reply(serde_json::json!({ "tools": tools }))
                }
                _ => axum::http::StatusCode::ACCEPTED.into_response(),
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, Router::new().route("/mcp", route)).await.unwrap() });
        url
    }

    #[tokio::test]
    async fn a_filtered_tool_is_neither_offered_nor_callable() {
        let dir = tempfile::tempdir().unwrap();
        let url = three_tools().await;
        save(dir.path(), &url, "", false).unwrap();
        let canonical = validated(&url).unwrap().to_string();
        let filter = |tools: serde_json::Value| {
            let settings = serde_json::json!({"mcp_server_settings":{(canonical.clone()):{"tools":tools}}});
            crate::settings::ProfileSettings::update(dir.path(), settings.as_object().unwrap()).unwrap();
        };
        let names = |dir: &Path| {
            let dir = dir.to_owned();
            async move {
                let mut names = discover(&dir).await.unwrap();
                names.sort();
                names
            }
        };
        assert_eq!(names(dir.path()).await, ["mcp__delete_file", "mcp__read_file", "mcp__write_file"]);

        filter(serde_json::json!({"exclude":["delete_*"]}));
        assert_eq!(names(dir.path()).await, ["mcp__read_file", "mcp__write_file"]);
        let mut server = connect(dir.path()).await.unwrap().unwrap();
        assert!(!server.contains("mcp__delete_file"));
        assert!(server.call("mcp__delete_file", &serde_json::json!({})).await.is_err());
        // A turn lists the tools again before each call; the filter still applies.
        server.refresh_tools().await.unwrap();
        assert!(!server.contains("mcp__delete_file"));
        assert!(server.contains("mcp__write_file"));
        let current = || server.current(dir.path(), &crate::settings::ProfileSettings::load(dir.path()).unwrap());
        assert!(current());
        filter(serde_json::json!({"include":["read_file"]}));
        assert!(!current(), "the previous connection must not authorize a newly excluded tool");
        server.close().await;

        // include wins over exclude, and an empty include keeps nothing.
        filter(serde_json::json!({"include":["read_file"],"exclude":["read_file"]}));
        assert_eq!(names(dir.path()).await, ["mcp__read_file"]);
        filter(serde_json::json!({"include":[]}));
        assert!(names(dir.path()).await.is_empty());
    }

    #[test]
    fn the_saved_token_is_encrypted_and_kept_until_the_server_changes() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(".sealed-in-tests"), "").unwrap();
        // Saved as text by an earlier version.
        fs::write(dir.path().join("mcp-endpoint.json"), r#"{"url":"https://mcp.example/mcp","token":"fixture-token"}"#).unwrap();
        assert!(summary(dir.path()).unwrap().has_token);
        assert!(save(dir.path(), "https://mcp.example/mcp", "", false).unwrap().has_token);
        for _ in 0..2 {
            let text = fs::read_to_string(dir.path().join("mcp-endpoint.json")).unwrap();
            assert!(!text.contains("fixture-token"), "{text}");
            let token = effective(dir.path()).unwrap().0.token.unwrap();
            assert_eq!(crate::secret::unseal(&token).unwrap(), "fixture-token");
            save(dir.path(), "https://mcp.example/mcp", "", false).unwrap();
        }
        assert!(!save(dir.path(), "https://other.example/mcp", "", false).unwrap().has_token);
    }
}

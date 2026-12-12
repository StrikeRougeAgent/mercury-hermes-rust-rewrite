//! One tool call from a model round: the contract it was advertised under, and
//! the approved path that runs it. Native tools, Warlock, MCP servers, plugins
//! and the web and media routes are dispatched here so the turn module keeps its
//! size.
use crate::{Config, Event, ToolCall, hosted_effects, managed_skill_tool, managed_skills, mcp, media_tools, memory, processes, settings, tools};
use anyhow::Result;
use serde_json::{Value, json};
use std::path::Path;
use async_channel::Sender;

#[cfg(feature = "warlock")]
use crate::native_warlock;

pub(crate) struct ToolContract<'a> {
    #[cfg(feature = "warlock")]
    pub(crate) warlock: Option<&'a crate::native_warlock::Turn>,
    pub(crate) spec: &'a Value,
    pub(crate) external_owner: Option<String>,
    pub(crate) notes_config: &'a memory::MemoryConfig,
    pub(crate) native_enrolled: bool,
    pub(crate) session_id: Option<String>,
    pub(crate) skill_read: &'a mut Option<managed_skills::SkillUse>,
}

pub(crate) async fn handle_tool(call: &ToolCall, index: usize, events: &Sender<Event>, context: &tools::Context, processes: Option<&mut processes::Registry>, memory: Option<&mut memory::MemoryStore>, mcp: &mut [mcp::Mcp], settings: &settings::ProfileSettings, profile: &Path, provider: &Config, contract: ToolContract<'_>) -> Result<(bool, Value)> {
    if !crate::tool_enabled_now(profile, &call.name) { return Ok((false, crate::unavailable_tool())); }
    let args: Value = match serde_json::from_str(&call.arguments) {
        Ok(Value::Object(map)) => Value::Object(map),
        _ => return Ok((false, json!({"error":"Tool arguments must be a JSON object"}))),
    };
    // This is a native profile tool, never an MCP/plugin name. Its mutations
    // only create immutable pending reviews; activation remains an operator
    // action in the gateway.
    if call.name == "skill_manage" {
        // Proposing is read-like: Manual mode still confirms it, while Smart
        // and Off only stage the durable review. Publication is always a
        // distinct private-operator decision.
        if settings.needs_approval(&call.name, false, false)
            && !crate::request_approval(call.clone(), events, settings.approval_timeout).await?
        {
            return Ok((false, crate::denial_result()));
        }
        if !crate::tool_enabled_now(profile, &call.name) {
            return Ok((false, crate::unavailable_tool()));
        }
        let value = managed_skill_tool::invoke(profile, &args, contract.session_id)
            .unwrap_or_else(|error| json!({"error": format!("{error:#}")}));
        return Ok((true, value));
    }
    if matches!(call.name.as_str(),"terminal"|"process_manage") && let Some(registry) = processes {
        let mut request = match processes::Request::parse(&call.name,args.clone()) {
            Ok(request) => request,
            Err(error) => return Ok((false,json!({"error":error.to_string()}))),
        };
        let checkpoint = match registry.prepare_checkpoint(&mut request, context) {
            Ok(checkpoint) => checkpoint,
            Err(error) => return Ok((false, json!({"error":format!("{error:#}")}))),
        };
        if settings.needs_approval(&call.name,request.mutates(),false) {
            let review = match &checkpoint {
                Some(checkpoint) => ToolCall {
                    arguments: checkpoint.approval_arguments(args).to_string(),
                    ..call.clone()
                },
                None => call.clone(),
            };
            if !crate::request_approval(review,events,settings.approval_timeout).await? {
                return Ok((false, crate::denial_result()));
            }
        }
        let Ok(current) = settings::ProfileSettings::load(profile) else { return Ok((false, crate::unavailable_tool())); };
        let _effect = hosted_effects::enter()?;
        registry.configure_output(&current);
        let result = registry.invoke(request, index, &call.id, checkpoint.map(|plan| (plan, context)))
            .await.unwrap_or_else(|e|json!({"error":format!("{e:#}")}));
        return Ok((true,result));
    }
    if call.name == "memory" && let Some(memory) = memory {
        let prepared = match memory.prepare(&args) {
            Ok(prepared) => prepared,
            Err(error) => return Ok((false, memory::error_result(&error))),
        };
        let review = ToolCall { arguments: serde_json::to_string(prepared.review_payload())?, ..call.clone() };
        if !crate::request_approval(review, events, settings.approval_timeout).await? { return Ok((false, crate::denial_result())); }
        if !settings::ProfileSettings::load(profile).is_ok_and(|current| {
            current.memory_tool && current.memory_config(false, contract.native_enrolled) == *contract.notes_config
        }) {
            return Ok((false, crate::unavailable_tool()));
        }
        let _effect = hosted_effects::enter()?;
        let value = memory.apply_approved(prepared).unwrap_or_else(|error| memory::error_result(&error));
        return Ok((true, value));
    }
    if media_tools::Capability::of(&call.name).is_some() {
        if settings.needs_approval(&call.name, false, false)
            && !crate::request_approval(call.clone(), events, settings.approval_timeout).await?
        {
            return Ok((false, crate::denial_result()));
        }
        if !crate::tool_enabled_now(profile, &call.name) {
            return Ok((false, crate::unavailable_tool()));
        }
        let _effect = hosted_effects::enter()?;
        let transport = media_tools::Http;
        let request = media_tools::Request { settings, config: provider, context };
        let value = media_tools::invoke(&call.name, &args, &request, &transport)
            .await
            .unwrap_or_else(|error| json!({"error":format!("{error:#}")}));
        return Ok((true, value));
    }
    let external = if let Some(owner) = contract.external_owner.as_deref() {
        let Some(server) = mcp.iter_mut().find(|server| server.owner() == Some(owner) && server.contains(&call.name)) else {
            return Ok((false, crate::unavailable_tool()));
        };
        Some(server)
    } else {
        None
    };
    let mutates = if external.is_none() {
        match tools::validate(&call.name, &args, context) {
            Ok(approval) => approval.mutates_workspace,
            Err(error) => return Ok((false, json!({"error":format!("{error:#}")}))),
        }
    } else { false };
    if settings.needs_approval(&call.name, mutates, external.is_some()) && !crate::request_approval(call.clone(), events, settings.approval_timeout).await? { return Ok((false, crate::denial_result())); }
    // Local operations are bounded and have one atomic commit. Execute synchronously once
    // approved so cancelling the model future cannot detach an in-flight filesystem write.
    let Ok(current) = settings::ProfileSettings::load(profile) else { return Ok((false, crate::unavailable_tool())); };
    if !current.tool_enabled(&call.name) { return Ok((false, crate::unavailable_tool())); }
    let mut value = match external {
        Some(mcp) => {
            if !mcp.current(profile, &current) || !mcp.matches_spec(&call.name, contract.spec)
                || mcp.refresh_tools().await.is_err()
                || !settings::ProfileSettings::load(profile).is_ok_and(|settings| mcp.current(profile, &settings))
                || !mcp.matches_spec(&call.name, contract.spec)
            {
                return Ok((false, crate::unavailable_tool()));
            }
            let _effect = hosted_effects::enter()?;
            mcp.call(&call.name, &args).await
        }
        None => {
            hosted_effects::check()?;
            let mut context = context.with_write_approval(mutates);
            context.configure(&current);
            #[cfg(feature = "warlock")]
            if call.name == "skill_view" && contract.warlock.is_some_and(|turn| turn.allowed(&current))
                && let Some(skill) = native_warlock::skill_view(&args)
            {
                return Ok((true, skill.unwrap_or_else(|error| json!({"error":error.to_string()}))));
            }
            let local = tools::invoke(&call.name, &args, &context);
            if matches!(call.name.as_str(),"skills_list"|"skill_view"){
                crate::merge_skills(profile, &call.name, &args, local).map(|mut value| {
                    #[cfg(feature = "warlock")]
                    if call.name == "skills_list" && contract.warlock.is_some_and(|turn| turn.allowed(&current)) {
                        native_warlock::add_skills(profile, &args, &mut value);
                    }
                    // Capture native provenance before plugin hooks see or transform the public page.
                    if call.name == "skill_view" {
                        *contract.skill_read = crate::skill_use(&mut value);
                    }
                    value
                })
            }else{local}
        },
    }.unwrap_or_else(|error| json!({"error":format!("{error:#}")}));
    if call.name=="get_current_time" && let Some(utc)=value["utc"].as_str().and_then(|s|chrono::DateTime::parse_from_rfc3339(s).ok()) {
        let (time,zone)=if let Ok(zone)=settings.timezone.parse::<chrono_tz::Tz>() {
            (utc.with_timezone(&zone).to_rfc3339(),zone.to_string())
        } else {
            let local=utc.with_timezone(&chrono::Local);
            (local.to_rfc3339(),local.format("%:z").to_string())
        };
        value["local"]=json!(time); value["timezone"]=json!(zone);
    }
    Ok((true, value))
}

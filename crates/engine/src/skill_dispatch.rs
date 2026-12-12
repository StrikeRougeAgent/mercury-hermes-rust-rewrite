//! Skill discovery at the one service boundary every engine caller uses: the
//! workspace catalog, profile-owned managed skills, and the usage a delivered page
//! records. Moved out of the turn module to keep it inside the file-size limit.
use crate::{hosted_effects, managed_skill_tool, managed_skills, skill_catalog, tools};
use anyhow::Result;
use serde_json::{Value, json};
use std::path::Path;

/// Combine bounded workspace discovery, the existing catalog, and profile-owned
/// managed skills at the one service boundary used by every engine caller.
pub(crate) fn merge_skills(profile: &Path, name: &str, args: &Value, local: Result<Value>) -> Result<Value> {
    if name == "skill_view" && args["name"].as_str().is_some_and(|id| id.starts_with("managed:")) {
        return managed_skill_tool::read(profile, args);
    }
    let value = match skill_catalog::merge(profile, name, args, local) {
        // Models often name an approved skill without its `managed:` prefix.
        Err(error) if name == "skill_view" && error.is::<tools::WorkspaceSkillNotFound>() => {
            return managed_skill_tool::read_by_name(profile, args).unwrap_or(Err(error));
        }
        value => value?,
    };
    let mut value = managed_skill_tool::merge(profile, name, args, value)?;
    if name == "skills_list" && let Some(rows) = value["skills"].as_array_mut() {
        let limit = managed_skills::description_limit(profile);
        for row in rows {
            if let Some(description) = row["description"].as_str() {
                row["description"] = managed_skills::clip_description(description, limit).into();
            }
        }
    }
    Ok(value)
}

/// Record the original native read once the fitted, transformed page carries content.
pub(crate) fn record_delivered_skill_page(
    profile: &Path,
    read: managed_skills::SkillUse,
    page: String,
) -> Result<String> {
    let delivered = serde_json::from_str::<Value>(&page).is_ok_and(|value| {
        value.get("error").is_none()
            && value["lines_returned"].as_u64().map_or_else(
                || value["content"].as_str().is_some_and(|content| !content.is_empty()),
                |lines| lines > 0,
            )
    });
    if delivered {
        let _effect = hosted_effects::enter()?;
        if let Err(error) = managed_skills::Store::new(profile).record_use(read) {
            return Ok(json!({"error":format!("{error:#}")}).to_string());
        }
    }
    Ok(page)
}

// Usage reflects successful content reads, never task outcomes. Do not expose
// content if its usage record cannot be committed.
pub(crate) fn record_skill_read(profile: &Path, value: &mut Value) -> Result<()> {
    if let Some(read) = skill_use(value) { managed_skills::Store::new(profile).record_use(read)?; }
    Ok(())
}

/// Take the revision metadata a skill read carries, and the use it would record if the content
/// reaches the model. Strip the private fields before returning the public page.
pub(crate) fn skill_use(value: &mut Value) -> Option<managed_skills::SkillUse> {
    use managed_skills::{SkillSource, SkillUse};
    let qualified_id = value.as_object_mut().and_then(|v| v.remove("_skill_id"))
        .and_then(|v| v.as_str().map(str::to_owned));
    let scope = value.as_object_mut().and_then(|v| v.remove("_skill_scope"))
        .and_then(|v| v.as_str().map(str::to_owned));
    let fingerprint = value.as_object_mut().and_then(|v| v.remove("_skill_revision"))
        .and_then(|v| v.as_str().map(str::to_owned));
    if value["lines_returned"].as_u64() == Some(0) && value["total_lines"].as_u64().unwrap_or(0) > 0 { return None; }
    let id = qualified_id.as_deref().or_else(|| value["id"].as_str())?;
    let name = value["name"].as_str().unwrap_or(id);
    let (source, revision) = if id.starts_with("managed:") {
        (SkillSource::Managed, value["revision"].as_u64()?.to_string())
    } else if id.starts_with("catalog:") {
        (SkillSource::Installed, fingerprint?)
    } else {
        (SkillSource::External, fingerprint?)
    };
    let id = if matches!(source, SkillSource::External) { format!("workspace:{}:{id}", scope.unwrap_or_default()) } else if matches!(source, SkillSource::Managed) { id.strip_prefix("managed:").unwrap_or(id).to_owned() } else { id.to_owned() };
    Some(SkillUse { source, id, name: name.to_owned(), revision })
}

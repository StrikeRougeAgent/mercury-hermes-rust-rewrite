//! Private managed-skill reviews, learning data, and curation controls.
use super::*;
use hermes_engine::{
    managed_skills::{CuratorPolicy, SkillConflict, SkillRequestConflict, Store},
    skill_catalog,
};

impl Shared {
    pub(super) async fn skill_review(&self, method: &str, params: &Value) -> RpcResult {
        let bot = optional_string(params, "bot")?.map(str::to_owned);
        if bot.is_some()
            && matches!(
                method,
                "skill.curator.status"
                    | "skill.curator.configure"
                    | "skill.curator.pause"
                    | "skill.curator.resume"
            )
        {
            return Err(RpcError::unsupported(
                "Curation scheduling is controlled by the gateway that owns the profile",
            ));
        }
        let wake = method.starts_with("skill.curator.") && method != "skill.curator.status";
        let bot_guard =
            if let Some(name) = bot.as_deref() {
                self.library
                    .bot_profile(name)
                    .map_err(|_| RpcError::invalid("Invalid bot name"))?;
                Some(self.try_bot_read_guard(name).await.ok_or_else(|| {
                    RpcError::new(4001, "bot_deleting", "This bot is being deleted")
                })?)
            } else {
                None
            };
        let library = self.library.clone();
        let method = method.to_owned();
        let params = params.clone();
        let result = tokio::task::spawn_blocking(move || {
            let _bot_guard = bot_guard;
            let root = if let Some(name) = bot.as_deref() {
                if !library
                    .bots()
                    .map_err(RpcError::internal)?
                    .iter()
                    .any(|bot| bot.name == name)
                {
                    return Err(RpcError::new(
                        4004,
                        "bot_not_found",
                        "This bot is unavailable",
                    ));
                }
                library
                    .canonical_bot_profile(name)
                    .map_err(RpcError::internal)?
                    .ok_or_else(|| {
                        RpcError::new(4004, "bot_not_found", "This bot's profile is unavailable")
                    })?
            } else {
                library.root().to_owned()
            };
            let store = Store::new(&root);
            match method.as_str() {
                "skill.review.list" => {
                    render(store.reviews().map(|reviews| json!({"reviews":reviews})))
                }
                "skill.review.get" => {
                    render(store.review(required_string(&params, "proposal_id")?))
                }
                "skill.review.approve" | "skill.review.reject" => render(store.resolve(
                    required_string(&params, "proposal_id")?,
                    required_string(&params, "expected_revision")?,
                    method == "skill.review.approve",
                )),
                "skill.protect" => {
                    let name = required_string(&params, "name")?;
                    let protected = params["protected"]
                        .as_bool()
                        .ok_or_else(|| RpcError::invalid("protected must be a boolean"))?;
                    render(store.set_protected(name, expected_revision(&params)?, protected))
                }
                "skill.rollback" => {
                    let revision = params["revision"]
                        .as_u64()
                        .ok_or_else(|| RpcError::invalid("revision must be a skill revision"))?;
                    render(store.propose_rollback(required_string(&params, "name")?, revision))
                }
                "skill.learning.graph" => {
                    let installed = skill_catalog::installed_skills(&root).map_err(review_error)?;
                    let name = optional_string(&params, "name")?;
                    let offset = page_argument(&params, "offset", 0)?;
                    let limit = page_argument(&params, "limit", 64)?;
                    let history_offset = page_argument(&params, "history_offset", 0)?;
                    let history_limit = page_argument(&params, "history_limit", 8)?;
                    let graph = store
                        .learning_graph(
                            &installed,
                            name,
                            offset,
                            limit,
                            history_offset,
                            history_limit,
                        )
                        .map_err(review_error)?;
                    if serde_json::to_vec(&graph)
                        .map_err(RpcError::internal)?
                        .len()
                        > 512 * 1024
                    {
                        return Err(RpcError::invalid("Request a smaller learning graph page"));
                    }
                    Ok(graph)
                }
                "skill.curator.status" => render(store.curator_status(skill_curator::now_ms())),
                "skill.curator.configure" => {
                    let policy: CuratorPolicy = serde_json::from_value(params["policy"].clone())
                        .map_err(|error| RpcError::invalid(error.to_string()))?;
                    render(store.configure_curator(policy, skill_curator::now_ms()))
                }
                "skill.curator.pause" | "skill.curator.resume" => render(
                    store.pause_curator(method == "skill.curator.pause", skill_curator::now_ms()),
                ),
                "skill.curator.pin" => {
                    let pinned = params["pinned"]
                        .as_bool()
                        .ok_or_else(|| RpcError::invalid("pinned must be a boolean"))?;
                    render(store.set_pinned(
                        required_string(&params, "name")?,
                        expected_revision(&params)?,
                        pinned,
                    ))
                }
                "skill.curator.restore" => render(store.restore_archived(
                    required_string(&params, "name")?,
                    expected_revision(&params)?,
                    skill_curator::now_ms(),
                )),
                _ => Err(RpcError::new(
                    -32601,
                    "method_not_found",
                    "Unknown skill review method",
                )),
            }
        })
        .await
        .map_err(RpcError::internal)?;
        if result.is_ok() && wake {
            self.skill_curator.wake();
        }
        result
    }
}

fn expected_revision(params: &Value) -> Result<u64, RpcError> {
    params["expected_revision"]
        .as_u64()
        .ok_or_else(|| RpcError::invalid("expected_revision must be a skill revision"))
}

fn page_argument(params: &Value, name: &str, default: usize) -> Result<usize, RpcError> {
    let Some(value) = params.get(name) else {
        return Ok(default);
    };
    value
        .as_u64()
        .and_then(|value| usize::try_from(value).ok())
        .ok_or_else(|| RpcError::invalid(format!("{name} must be a nonnegative integer")))
}

fn render<T: Serialize>(result: Result<T>) -> RpcResult {
    let value = result.map_err(review_error)?;
    serde_json::to_value(value).map_err(RpcError::internal)
}

pub(super) fn review_error(error: anyhow::Error) -> RpcError {
    if error.is::<SkillRequestConflict>() {
        return RpcError::new(4001, "admission_conflict", error.to_string());
    }
    match error.downcast_ref::<SkillConflict>() {
        Some(SkillConflict::StaleRevision) => {
            RpcError::new(4001, "stale_skill_revision", error.to_string())
        }
        Some(SkillConflict::Protected) => RpcError::new(4001, "protected_skill", error.to_string()),
        None => RpcError::internal(error),
    }
}

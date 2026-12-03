//! Private profile review and protection controls for managed skills.
use super::*;
use hermes_engine::managed_skills::{SkillConflict, SkillRequestConflict, Store};

impl Shared {
    pub(super) async fn skill_review(&self, method: &str, params: &Value) -> RpcResult {
        let bot = optional_string(params, "bot")?.map(str::to_owned);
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
        tokio::task::spawn_blocking(move || {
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
                    let revision = params["expected_revision"].as_u64().ok_or_else(|| {
                        RpcError::invalid("expected_revision must be a skill revision")
                    })?;
                    let protected = params["protected"]
                        .as_bool()
                        .ok_or_else(|| RpcError::invalid("protected must be a boolean"))?;
                    render(store.set_protected(name, revision, protected))
                }
                _ => Err(RpcError::new(
                    -32601,
                    "method_not_found",
                    "Unknown skill review method",
                )),
            }
        })
        .await
        .map_err(RpcError::internal)?
    }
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

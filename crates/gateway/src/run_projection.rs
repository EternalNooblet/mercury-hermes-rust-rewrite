use super::{
    RpcError, RpcResult, Shared, View, live_tool_approvals, lock, project_event, turn_transcript,
};
use serde_json::{Value, json};

impl Shared {
    pub(super) async fn http_run_snapshot(
        &self,
        session_id: &str,
        admission_id: &str,
        last_sequence: u64,
        replay_epoch: Option<&str>,
    ) -> RpcResult {
        let session = self.session(session_id).await?;
        let view = lock(&session.view);
        let receipt = view
            .authority
            .receipts
            .iter()
            .find(|receipt| receipt.id == admission_id)
            .ok_or_else(|| {
                RpcError::new(4004, "not_found", "Run is unavailable in this session")
            })?;
        let mut snapshot =
            self.replay_from_view(&view, last_sequence, replay_epoch, true, Some(admission_id));
        snapshot["receipt"] =
            receipt.value(&self.profile_id, session_id, self.authority_epoch, true);
        snapshot["messages"] = json!([]);
        if view.running && view.current_admission.as_deref() == Some(admission_id) {
            let now = chrono::Utc::now().timestamp_millis();
            let approvals =
                live_tool_approvals(&view.approvals).map(|(_, approval)| &approval.payload);
            let clarifications = view
                .clarifications
                .values()
                .filter(|prompt| prompt.expires_ms > now && !prompt.answer.is_closed())
                .map(|prompt| &prompt.payload);
            snapshot["open_requests"] = json!(approvals.chain(clarifications).collect::<Vec<_>>());
            if snapshot["snapshot_required"] == true
                && let Some(index) = receipt.turn_index
                && index < view.history.turns.len()
            {
                let preceding_rows = view.history.turns[..index]
                    .iter()
                    .map(|turn| 1 + turn.entries.len())
                    .sum();
                snapshot["messages"] = json!(turn_transcript(
                    &view.history,
                    index,
                    admission_id,
                    Some(receipt),
                    None,
                    preceding_rows
                ));
            }
        }
        Ok(snapshot)
    }

    pub(super) fn replay_from_view(
        &self,
        view: &View,
        cursor: u64,
        replay_epoch: Option<&str>,
        scoped: bool,
        admission_id: Option<&str>,
    ) -> Value {
        let mismatch = replay_epoch.is_some_and(|epoch| epoch != self.epoch);
        let first = view
            .replay
            .front()
            .and_then(|event| event["seq"].as_u64())
            .unwrap_or(view.sequence + 1);
        let truncated = mismatch
            || cursor > view.sequence
            || cursor < view.evicted_through
            || (cursor < view.sequence && cursor + 1 < first);
        let events: Vec<_> = if mismatch {
            Vec::new()
        } else {
            view.replay
                .iter()
                .filter(|event| event["seq"].as_u64().unwrap_or(0) > cursor)
                .filter(|event| admission_id.is_none_or(|id| run_event(event, id)))
                .map(|event| project_event(event, scoped))
                .collect()
        };
        // Keep the native session cursor even when some events belong to another run.
        json!({"count":events.len(),"events":events,"latest_seq":view.sequence,"last_sequence":view.sequence,
            "truncated":truncated,"snapshot_required":truncated,"epoch":self.epoch,"replay_epoch":self.epoch,"open_requests":[]})
    }
}

fn run_event(event: &Value, admission_id: &str) -> bool {
    event["admission_id"] == admission_id
        && matches!(
            event["type"].as_str(),
            Some(
                "message.start"
                    | "message.delta"
                    | "message.interim"
                    | "message.correction"
                    | "message.complete"
                    | "message.warning"
                    | "tool.start"
                    | "tool.complete"
                    | "subagent.progress"
                    | "memory.recall"
                    | "approval.request"
                    | "approval.settled"
                    | "approval.cancelled"
                    | "clarify.request"
                    | "clarify.settled"
            )
        )
}

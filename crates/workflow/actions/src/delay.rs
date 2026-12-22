use std::time::Duration;

use chrono::Utc;
use cowboy_workflow_core::{
    ActionResult, DelayAction, ExecutionContext, Result, StepDetail, StepInput, StepOutput,
    StepRecord,
};
use serde_json::{Value, json};

pub(super) async fn run(action: DelayAction, context: ExecutionContext) -> Result<ActionResult> {
    let (started_at, due_at) = action.timing()?;
    // A wall-clock correction must not extend the wait beyond its configured duration.
    let remaining = (due_at - Utc::now())
        .to_std()
        .unwrap_or_default()
        .min(Duration::from_millis(action.duration_ms));
    if !remaining.is_zero() {
        tokio::time::sleep(remaining).await;
    }

    let completed_at = Utc::now();
    Ok(ActionResult::completed(StepRecord {
        id: context.step_record_id,
        prev: context.prev,
        step: context.step_id,
        action: "delay".to_string(),
        input: StepInput {
            prompt: None,
            context: json!({ "due_at": due_at }),
        },
        output: Some(StepOutput {
            status: action.status,
            fields: Value::Object(action.fields.into_iter().collect()),
            body: String::new(),
            raw: Value::Null,
        }),
        detail: StepDetail {
            backend: None,
            session_id: None,
            duration_ms: (completed_at - started_at)
                .num_milliseconds()
                .try_into()
                .unwrap_or_default(),
            turn_count: 0,
            usage: None,
        },
        started_at,
        completed_at: Some(completed_at),
    }))
}

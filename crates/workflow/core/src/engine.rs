use chrono::Utc;
use serde::{Deserialize, Serialize};

use crate::{
    ActionDispatcher, ActionResult, Result, Run, RunStatus, StepAction, StepActionProvider, StepId,
    StepRecord, UserPromptStore, WorkflowDefinition, WorkflowError, WorkflowObjectStore,
    WorkflowStateStore,
};

/// Safety budgets enforced by the workflow runner.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RunnerLimits {
    /// Maximum number of handled step actions in one run.
    pub max_steps_per_run: u32,
    /// Maximum number of visits to the same step in one run.
    pub max_visits_per_step: u32,
    /// Maximum number of recoverable retries across one durable run.
    pub max_retries_per_run: u32,
    /// Maximum number of recoverable retries for one step id across all visits.
    pub max_retries_per_step: u32,
}

impl Default for RunnerLimits {
    fn default() -> Self {
        Self {
            max_steps_per_run: 100,
            max_visits_per_step: 20,
            max_retries_per_run: 200,
            max_retries_per_step: 2,
        }
    }
}

/// Execute one workflow step action and persist the resulting run state.
///
/// This consumes the step's visit/step budget once. Recoverable retries of the
/// same logical step must use [`retry_current_step`], which reruns the current
/// step without spending additional budget.
pub async fn execute_step<S, D, P>(
    store: &S,
    dispatcher: &D,
    provider: &P,
    definition: &WorkflowDefinition,
    run: &mut Run,
    limits: &RunnerLimits,
) -> Result<RunStatus>
where
    S: WorkflowStateStore + WorkflowObjectStore + UserPromptStore + ?Sized,
    D: ActionDispatcher,
    P: StepActionProvider,
{
    if run.step.pending_workflow.is_none() && run.step.pending_delay.is_none() {
        enforce_budget(run, limits)?;
        increment_budget(run);
    }
    dispatch_current_step(store, dispatcher, provider, definition, run, 1, None).await
}

/// Re-run the current step after a recoverable failure without consuming the
/// step/visit budget again.
///
/// `attempt` is the 1-based attempt number (>= 2 for retries) and `retry_reason`
/// carries the previous failure so agent actions can emit a corrective nudge.
pub async fn retry_current_step<S, D, P>(
    store: &S,
    dispatcher: &D,
    provider: &P,
    definition: &WorkflowDefinition,
    run: &mut Run,
    attempt: u64,
    retry_reason: Option<String>,
) -> Result<RunStatus>
where
    S: WorkflowStateStore + WorkflowObjectStore + UserPromptStore + ?Sized,
    D: ActionDispatcher,
    P: StepActionProvider,
{
    dispatch_current_step(
        store,
        dispatcher,
        provider,
        definition,
        run,
        attempt,
        retry_reason,
    )
    .await
}

async fn dispatch_current_step<S, D, P>(
    store: &S,
    dispatcher: &D,
    provider: &P,
    definition: &WorkflowDefinition,
    run: &mut Run,
    attempt: u64,
    retry_reason: Option<String>,
) -> Result<RunStatus>
where
    S: WorkflowStateStore + WorkflowObjectStore + UserPromptStore + ?Sized,
    D: ActionDispatcher,
    P: StepActionProvider,
{
    let step = definition
        .steps
        .get(&run.step.next)
        .ok_or_else(|| WorkflowError::UnknownStep {
            step: run.step.next.clone(),
        })?;

    let previous_head = run.step.head.clone();
    let prev_record = match previous_head {
        Some(head) => Some(store.load_step_record(&head).await?),
        None => None,
    };
    let user_prompts = store.load_user_prompts(&run.id).await?;
    let mut action = match (&run.step.pending_workflow, &run.step.pending_delay) {
        (Some(action), None) => StepAction::Workflow(action.clone()),
        (None, Some(action)) => StepAction::Delay(action.clone()),
        (None, None) => {
            provider.step_action(definition, run, step, prev_record.as_ref(), &user_prompts)?
        }
        (Some(_), Some(_)) => {
            return Err(WorkflowError::InvalidAction(
                "run has conflicting pending actions".to_string(),
            ));
        }
    };
    let now = Utc::now();
    let prepared = match &mut action {
        StepAction::Workflow(action) => {
            action.validate()?;
            if run.step.pending_workflow.is_none() {
                run.step.pending_workflow = Some(action.clone());
                true
            } else {
                false
            }
        }
        StepAction::Delay(action) => {
            let first_dispatch = run.step.pending_delay.is_none();
            if first_dispatch {
                action.start_at(now);
            }
            action.timing()?;
            if first_dispatch {
                run.step.pending_delay = Some(action.clone());
            }
            first_dispatch
        }
        _ => false,
    };
    if prepared {
        let previous_updated_at = run.updated_at;
        run.updated_at = now;
        if let Err(err) = store.save_run(run).await {
            run.step.pending_workflow = None;
            run.step.pending_delay = None;
            run.updated_at = previous_updated_at;
            return Err(err);
        }
    }
    let role = match &action {
        StepAction::Agent(action) => Some(
            definition
                .roles
                .get(&action.role)
                .ok_or_else(|| WorkflowError::UnknownRole {
                    step: step.id.clone(),
                    role: action.role.clone(),
                })?
                .clone(),
        ),
        _ => None,
    };
    let context = crate::ExecutionContext {
        run_id: run.id.clone(),
        step_id: step.id.clone(),
        step_record_id: next_record_id(run),
        prev: run.step.head.clone(),
        role,
        attempt,
        retry_reason,
        initial_input_kind: run.initial_input_kind(),
        step_visit: run.step.visits.get(&step.id).copied().unwrap_or(0),
        original_request: run.original_request.clone(),
        run_created_at: run.created_at,
        user_prompts,
    };

    match dispatcher.dispatch(action, context).await? {
        ActionResult::Completed(record) => apply_step_record(store, definition, run, *record).await,
        ActionResult::Blocked(status) => apply_run_status(store, run, status).await,
    }
}

fn enforce_budget(run: &Run, limits: &RunnerLimits) -> Result<()> {
    if run.step.executed >= limits.max_steps_per_run {
        return Err(WorkflowError::InvalidAction(format!(
            "run exceeded max step count ({})",
            limits.max_steps_per_run
        )));
    }
    let visits = run.step.visits.get(&run.step.next).copied().unwrap_or(0);
    if visits >= limits.max_visits_per_step {
        return Err(WorkflowError::InvalidAction(format!(
            "step {:?} exceeded max visits ({})",
            run.step.next, limits.max_visits_per_step
        )));
    }
    Ok(())
}

fn increment_budget(run: &mut Run) {
    run.step.executed += 1;
    *run.step.visits.entry(run.step.next.clone()).or_default() += 1;
}

/// Persist a completed step record, advance the run head, and route by output status.
pub async fn apply_step_record<S: WorkflowStateStore + ?Sized>(
    store: &S,
    definition: &WorkflowDefinition,
    run: &mut Run,
    record: StepRecord,
) -> Result<RunStatus> {
    let output = record
        .output
        .as_ref()
        .ok_or_else(|| WorkflowError::InvalidAction("step record missing output".to_string()))?;
    let next = next_step(definition, &record.step, &output.status)?.cloned();
    let previous_step = run.step.next.clone();
    let previous_status = run.status.clone();
    let previous_updated_at = run.updated_at;
    run.updated_at = Utc::now();

    let status = if let Some(next) = next {
        run.step.next = next;
        RunStatus::Running
    } else {
        RunStatus::Completed
    };
    run.status = status.clone();
    let pending_workflow = run.step.pending_workflow.take();
    let pending_delay = run.step.pending_delay.take();
    let hash = match store.commit_completed_step(run, &record).await {
        Ok(hash) => hash,
        Err(err) => {
            run.step.next = previous_step;
            run.status = previous_status;
            run.updated_at = previous_updated_at;
            run.step.pending_workflow = pending_workflow;
            run.step.pending_delay = pending_delay;
            return Err(err);
        }
    };
    run.step.head = Some(hash);
    Ok(status)
}

/// Persist a run status produced by a blocked or terminal action.
pub async fn apply_run_status<S: WorkflowStateStore + ?Sized>(
    store: &S,
    run: &mut Run,
    status: RunStatus,
) -> Result<RunStatus> {
    run.status = status.clone();
    run.updated_at = Utc::now();
    store.save_run(run).await?;
    Ok(status)
}

fn next_record_id(run: &Run) -> String {
    format!("{}-{}", run.id, run.step.executed + 1)
}

/// Resolve the next step id for a step's reported output status, if any.
///
/// Returns `Ok(None)` when the step is terminal for that status: either it
/// reports `success` with no matching transition, or it declares no outgoing
/// transitions at all (a leaf step is terminal for any status it returns, so
/// a workflow can complete with a domain status such as the custom status a
/// child workflow reports back to its caller). A non-`success` status with no
/// matching transition on a step that does declare transitions is a routing
/// error rather than a silent completion, catching a typo in a routed status.
pub fn next_step<'a>(
    definition: &'a WorkflowDefinition,
    step_id: &StepId,
    status: &str,
) -> Result<Option<&'a StepId>> {
    let Some(step) = definition.steps.get(step_id) else {
        return Err(WorkflowError::UnknownStep {
            step: step_id.clone(),
        });
    };
    if let Some(next) = step.transitions.next_for(status) {
        return Ok(Some(next));
    }
    if status == "success" || step.transitions.by_status.is_empty() {
        return Ok(None);
    }
    Err(WorkflowError::UnknownRuntimeTransition {
        step: step_id.clone(),
        status: status.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, HashMap};

    use async_trait::async_trait;
    use chrono::Utc;
    use parking_lot::Mutex;
    use serde_json::Value;

    use super::*;
    use crate::{
        ActionDispatcher, ActionResult, AgentAction, Choice, CommandAction, FailAction, Fields,
        ResumeCallback, StatusAction, StepDefinition, StepDetail, StepInput, StepOutput, StepState,
        StepTransitions, WaitForInputAction, WorkflowDefinition, WorkflowSnapshot,
        default_command_status_map,
    };

    struct StaticProvider {
        actions: Mutex<Vec<StepAction>>,
        seen_prompts: Mutex<Vec<Vec<crate::FollowUpPrompt>>>,
    }

    impl StaticProvider {
        fn new(actions: Vec<StepAction>) -> Self {
            Self {
                actions: Mutex::new(actions),
                seen_prompts: Mutex::new(Vec::new()),
            }
        }
    }

    impl StepActionProvider for StaticProvider {
        fn step_action(
            &self,
            _definition: &WorkflowDefinition,
            _run: &Run,
            _step: &StepDefinition,
            _prev: Option<&StepRecord>,
            user_prompts: &[crate::FollowUpPrompt],
        ) -> Result<StepAction> {
            self.seen_prompts.lock().push(user_prompts.to_vec());
            Ok(self.actions.lock().remove(0))
        }
    }

    #[derive(Default)]
    struct NoopDispatcher {
        dispatched: Mutex<Vec<String>>,
        contexts: Mutex<Vec<crate::ExecutionContext>>,
    }

    #[async_trait]
    impl ActionDispatcher for NoopDispatcher {
        async fn dispatch(
            &self,
            action: StepAction,
            context: crate::ExecutionContext,
        ) -> Result<ActionResult> {
            self.dispatched
                .lock()
                .push(action.action_name().to_string());
            let now = Utc::now();
            self.contexts.lock().push(context.clone());
            match action {
                StepAction::Agent(action) => Ok(ActionResult::completed(StepRecord {
                    id: context.step_record_id,
                    prev: context.prev,
                    step: context.step_id,
                    action: "agent".to_string(),
                    input: StepInput {
                        prompt: Some(action.prompt),
                        context: Value::Null,
                    },
                    output: Some(StepOutput {
                        status: "success".to_string(),
                        fields: Value::Null,
                        body: String::new(),
                        raw: Value::Null,
                    }),
                    detail: StepDetail {
                        backend: Some("test".to_string()),
                        session_id: None,
                        duration_ms: 0,
                        turn_count: 0,
                        usage: None,
                    },
                    started_at: now,
                    completed_at: Some(now),
                })),
                StepAction::Command(action) => Ok(ActionResult::completed(StepRecord {
                    id: context.step_record_id,
                    prev: context.prev,
                    step: context.step_id,
                    action: "command".to_string(),
                    input: StepInput {
                        prompt: None,
                        context: Value::Null,
                    },
                    output: Some(StepOutput {
                        status: action.status_for(Some(0), false, false),
                        fields: Value::Null,
                        body: String::new(),
                        raw: Value::Null,
                    }),
                    detail: StepDetail {
                        backend: None,
                        session_id: None,
                        duration_ms: 0,
                        turn_count: 0,
                        usage: None,
                    },
                    started_at: now,
                    completed_at: Some(now),
                })),
                StepAction::Delay(action) => {
                    let (started_at, _) = action.timing()?;
                    Ok(ActionResult::completed(StepRecord {
                        id: context.step_record_id,
                        prev: context.prev,
                        step: context.step_id,
                        action: "delay".to_string(),
                        input: StepInput {
                            prompt: None,
                            context: Value::Null,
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
                            duration_ms: 0,
                            turn_count: 0,
                            usage: None,
                        },
                        started_at,
                        completed_at: Some(now),
                    }))
                }
                StepAction::Status(action) => Ok(ActionResult::completed(StepRecord {
                    id: context.step_record_id,
                    prev: context.prev,
                    step: context.step_id,
                    action: "status".to_string(),
                    input: StepInput {
                        prompt: None,
                        context: Value::Null,
                    },
                    output: Some(StepOutput {
                        status: action.status,
                        fields: Value::Object(action.fields.into_iter().collect()),
                        body: action.body,
                        raw: Value::Null,
                    }),
                    detail: StepDetail {
                        backend: None,
                        session_id: None,
                        duration_ms: 0,
                        turn_count: 0,
                        usage: None,
                    },
                    started_at: now,
                    completed_at: Some(now),
                })),
                StepAction::WaitForInput(action) => {
                    let resume_callback = ResumeCallback::new(
                        "wait_for_input",
                        serde_json::json!({
                            "record_id": context.step_record_id,
                            "prev": context.prev,
                            "started_at": now,
                            "output_status": action.status,
                            "output_fields": action.fields,
                        }),
                    )?;
                    Ok(ActionResult::blocked(RunStatus::WaitingForInput {
                        step: context.step_id,
                        input_id: action.id,
                        message: action.message,
                        choices: action.choices,
                        resume_callback,
                    }))
                }
                StepAction::Workflow(action) => Ok(ActionResult::completed(StepRecord {
                    id: context.step_record_id,
                    prev: context.prev,
                    step: context.step_id,
                    action: "workflow".to_string(),
                    input: StepInput {
                        prompt: None,
                        context: serde_json::json!({
                            "workflows": action.workflows,
                        }),
                    },
                    output: Some(StepOutput {
                        status: "success".to_string(),
                        fields: Value::Null,
                        body: String::new(),
                        raw: Value::Null,
                    }),
                    detail: StepDetail {
                        backend: Some("workflow".to_string()),
                        session_id: None,
                        duration_ms: 0,
                        turn_count: 0,
                        usage: None,
                    },
                    started_at: now,
                    completed_at: Some(now),
                })),
                StepAction::Fail(action) => Ok(ActionResult::blocked(RunStatus::Failed {
                    reason: action.reason,
                })),
            }
        }
    }

    #[derive(Default)]
    struct MemoryStore {
        runs: Mutex<HashMap<String, Run>>,
        heads: Mutex<HashMap<String, crate::RunHead>>,
        sessions: Mutex<HashMap<(String, String), crate::RoleSession>>,
        objects: Mutex<HashMap<String, Vec<u8>>>,
        prompts: Mutex<HashMap<String, Vec<crate::FollowUpPrompt>>>,
        fail_commit: Mutex<bool>,
        fail_save: Mutex<bool>,
    }

    #[async_trait]
    impl WorkflowStateStore for MemoryStore {
        async fn save_run(&self, run: &Run) -> Result<()> {
            if *self.fail_save.lock() {
                return Err(WorkflowError::InvalidAction("save failed".to_string()));
            }
            self.runs.lock().insert(run.id.clone(), run.clone());
            self.heads
                .lock()
                .insert(run.id.clone(), crate::RunHead::from_run(run));
            Ok(())
        }

        async fn load_run(&self, run_id: &crate::RunId) -> Result<Run> {
            self.runs
                .lock()
                .get(run_id)
                .cloned()
                .ok_or_else(|| WorkflowError::InvalidAction("missing run".to_string()))
        }

        async fn list_runs(&self) -> Result<Vec<crate::RunHead>> {
            Ok(self.heads.lock().values().cloned().collect())
        }

        async fn load_run_head(&self, run_id: &str) -> Result<crate::RunHead> {
            self.heads
                .lock()
                .get(run_id)
                .cloned()
                .ok_or_else(|| WorkflowError::InvalidAction("missing head".to_string()))
        }

        async fn commit_completed_step(
            &self,
            run: &Run,
            record: &StepRecord,
        ) -> Result<crate::ObjectHash> {
            if *self.fail_commit.lock() {
                return Err(WorkflowError::InvalidAction("commit failed".to_string()));
            }
            let bytes = serde_json::to_vec(record).unwrap();
            let hash = format!("hash-{}", self.objects.lock().len() + 1);
            self.objects.lock().insert(hash.clone(), bytes);
            let mut stored_run = run.clone();
            stored_run.step.head = Some(hash.clone());
            self.save_run(&stored_run).await?;
            Ok(hash)
        }

        async fn delete_run(&self, run_id: &str) -> Result<()> {
            self.runs.lock().remove(run_id);
            self.heads.lock().remove(run_id);
            Ok(())
        }
    }

    #[async_trait]
    impl WorkflowObjectStore for MemoryStore {
        async fn store_workflow_source_snapshot(
            &self,
            value: &crate::WorkflowSourceSnapshot,
        ) -> Result<crate::ObjectHash> {
            let bytes = serde_json::to_vec(value).unwrap();
            let hash = format!("hash-{}", self.objects.lock().len() + 1);
            self.objects.lock().insert(hash.clone(), bytes);
            Ok(hash)
        }

        async fn load_workflow_source_snapshot(
            &self,
            hash: &crate::ObjectHash,
        ) -> Result<crate::WorkflowSourceSnapshot> {
            let bytes = self
                .objects
                .lock()
                .get(hash)
                .cloned()
                .ok_or_else(|| WorkflowError::InvalidAction("missing object".to_string()))?;
            Ok(serde_json::from_slice(&bytes).unwrap())
        }

        async fn store_step_record(&self, value: &StepRecord) -> Result<crate::ObjectHash> {
            let bytes = serde_json::to_vec(value).unwrap();
            let hash = format!("hash-{}", self.objects.lock().len() + 1);
            self.objects.lock().insert(hash.clone(), bytes);
            Ok(hash)
        }

        async fn load_step_record(&self, hash: &crate::ObjectHash) -> Result<StepRecord> {
            let bytes = self
                .objects
                .lock()
                .get(hash)
                .cloned()
                .ok_or_else(|| WorkflowError::InvalidAction("missing object".to_string()))?;
            Ok(serde_json::from_slice(&bytes).unwrap())
        }

        async fn delete_object(&self, hash: &crate::ObjectHash) -> Result<()> {
            self.objects.lock().remove(hash);
            Ok(())
        }
    }

    #[async_trait]
    impl crate::AgentSessionStore for MemoryStore {
        async fn save_role_session(&self, session: crate::RoleSession) -> Result<()> {
            self.sessions
                .lock()
                .insert((session.run_id.clone(), session.role_id.clone()), session);
            Ok(())
        }

        async fn load_role_session(
            &self,
            run_id: &str,
            role_id: &str,
        ) -> Result<Option<crate::RoleSession>> {
            Ok(self
                .sessions
                .lock()
                .get(&(run_id.to_string(), role_id.to_string()))
                .cloned())
        }

        async fn delete_role_sessions(&self, run_id: &str) -> Result<()> {
            self.sessions
                .lock()
                .retain(|(stored_run, _), _| stored_run != run_id);
            Ok(())
        }
    }

    #[async_trait]
    impl crate::TurnStore for MemoryStore {
        async fn append_turn(
            &self,
            _run_id: &str,
            _turn: crate::TurnRecord,
        ) -> Result<crate::ObjectHash> {
            Ok("turn".to_string())
        }

        async fn load_turn(&self, _hash: &crate::ObjectHash) -> Result<crate::TurnRecord> {
            Err(WorkflowError::InvalidAction("missing turn".to_string()))
        }

        async fn load_turns(
            &self,
            _run_id: &str,
            _step_record_id: &str,
        ) -> Result<Vec<crate::TurnRecord>> {
            Ok(Vec::new())
        }
    }

    #[async_trait]
    impl UserPromptStore for MemoryStore {
        async fn load_user_prompts(&self, run_id: &str) -> Result<Vec<crate::FollowUpPrompt>> {
            Ok(self.prompts.lock().get(run_id).cloned().unwrap_or_default())
        }
    }

    #[async_trait]
    impl crate::PromptWindowStore for MemoryStore {
        async fn open_agent_prompt_window(
            &self,
            _window: crate::AgentPromptWindow,
        ) -> Result<crate::OpenAgentPromptWindowOutcome> {
            Err(WorkflowError::InvalidAction(
                "core test store does not execute agent prompt windows".to_string(),
            ))
        }

        async fn append_user_prompt(
            &self,
            _run_id: &str,
            _window_id: &str,
            _content: String,
        ) -> Result<crate::AppendUserPromptOutcome> {
            Err(WorkflowError::InvalidAction(
                "core test store does not accept agent prompts".to_string(),
            ))
        }

        async fn compare_and_seal_agent_prompt_window(
            &self,
            _run_id: &str,
            _window_id: &str,
            _applied_sequence: u64,
            _sealed_at: chrono::DateTime<Utc>,
        ) -> Result<crate::CompareAndSealPromptWindowOutcome> {
            Err(WorkflowError::InvalidAction(
                "core test store does not execute agent prompt windows".to_string(),
            ))
        }

        async fn abort_agent_prompt_window(
            &self,
            _run_id: &str,
            _window_id: &str,
            _aborted_at: chrono::DateTime<Utc>,
        ) -> Result<crate::AbortAgentPromptWindowOutcome> {
            Err(WorkflowError::InvalidAction(
                "core test store does not execute agent prompt windows".to_string(),
            ))
        }

        async fn clear_agent_prompt_window(
            &self,
            _run_id: &str,
        ) -> Result<Option<crate::AgentPromptWindow>> {
            Err(WorkflowError::InvalidAction(
                "core test store does not execute agent prompt windows".to_string(),
            ))
        }
    }

    fn step(id: &str) -> StepDefinition {
        StepDefinition {
            id: id.to_string(),
            role: None,
            transitions: StepTransitions::new(),
            properties: Value::Null,
        }
    }

    fn definition() -> WorkflowDefinition {
        let mut start = step("start");
        start.transitions.insert("next", "next");
        WorkflowDefinition {
            name: "wf".to_string(),
            description: None,
            config_set: None,
            source_hash: "source".to_string(),
            head: "start".to_string(),
            roles: BTreeMap::from([(
                "developer".to_string(),
                crate::RoleDefinition {
                    id: "developer".to_string(),
                    instructions: "implement".to_string(),
                    agent: None,
                    properties: Value::Null,
                },
            )]),
            steps: BTreeMap::from([
                ("start".to_string(), start),
                ("next".to_string(), step("next")),
                ("agent".to_string(), step("agent")),
            ]),
        }
    }

    fn run() -> Run {
        let now = Utc::now();
        Run {
            id: "run".to_string(),
            workflow: WorkflowSnapshot {
                name: "wf".to_string(),
                api_version: 1,
                hash: "source".to_string(),
                sources: BTreeMap::new(),
            },
            original_request: "do it".to_string(),
            fields: BTreeMap::new(),
            request_topic: None,
            status: RunStatus::Running,
            step: StepState {
                pending_workflow: None,
                pending_delay: None,
                next: "start".to_string(),
                head: None,
                executed: 0,
                visits: BTreeMap::new(),
                retries_used: BTreeMap::new(),
            },
            config_set: crate::ConfigSetRef::default(),
            parent: None,
            restart_source_run_id: None,
            retries_used: 0,
            active_duration_ms: 0,
            created_at: now,
            updated_at: now,
        }
    }

    struct InterruptedWorkflowDispatcher<'a> {
        store: &'a MemoryStore,
    }

    #[async_trait]
    impl ActionDispatcher for InterruptedWorkflowDispatcher<'_> {
        async fn dispatch(
            &self,
            action: StepAction,
            context: crate::ExecutionContext,
        ) -> Result<ActionResult> {
            let StepAction::Workflow(action) = action else {
                panic!("expected workflow action");
            };
            let saved = self.store.load_run(&context.run_id).await?;
            assert_eq!(saved.step.pending_workflow.as_ref(), Some(&action));
            assert_eq!(saved.step.executed, 1);
            Err(WorkflowError::InvalidAction("interrupted".to_string()))
        }
    }

    fn workflow_action() -> crate::WorkflowAction {
        crate::WorkflowAction {
            workflows: vec![crate::WorkflowCall {
                id: "review".to_string(),
                workflow: "review/security".to_string(),
                request: "original child request".to_string(),
            }],
        }
    }

    #[tokio::test]
    async fn workflow_manifest_is_durable_before_dispatch_and_reused_on_recovery() {
        let store = MemoryStore::default();
        let action = workflow_action();
        let provider = StaticProvider::new(vec![StepAction::Workflow(action.clone())]);
        let mut interrupted = run();
        let error = execute_step(
            &store,
            &InterruptedWorkflowDispatcher { store: &store },
            &provider,
            &definition(),
            &mut interrupted,
            &RunnerLimits::default(),
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("interrupted"));
        let mut recovered = store.load_run(&interrupted.id).await.unwrap();
        assert_eq!(recovered.step.pending_workflow.as_ref(), Some(&action));
        let executor = NoopDispatcher::default();
        let empty_provider = StaticProvider::new(Vec::new());
        let limits = RunnerLimits {
            max_steps_per_run: 1,
            max_visits_per_step: 1,
            ..RunnerLimits::default()
        };
        execute_step(
            &store,
            &executor,
            &empty_provider,
            &definition(),
            &mut recovered,
            &limits,
        )
        .await
        .unwrap();
        assert_eq!(recovered.step.executed, 1);
        assert_eq!(recovered.step.visits["start"], 1);
        assert!(recovered.step.pending_workflow.is_none());
        assert!(
            store
                .load_run(&recovered.id)
                .await
                .unwrap()
                .step
                .pending_workflow
                .is_none()
        );
        let record = store
            .load_step_record(recovered.step.head.as_ref().unwrap())
            .await
            .unwrap();
        assert_eq!(
            record.input.context,
            serde_json::json!({ "workflows": action.workflows })
        );
        assert!(empty_provider.seen_prompts.lock().is_empty());
    }

    #[tokio::test]
    async fn workflow_manifest_save_failure_prevents_child_dispatch() {
        let store = MemoryStore::default();
        *store.fail_save.lock() = true;
        let executor = NoopDispatcher::default();
        let provider = StaticProvider::new(vec![StepAction::Workflow(workflow_action())]);
        let mut run = run();
        let error = execute_step(
            &store,
            &executor,
            &provider,
            &definition(),
            &mut run,
            &RunnerLimits::default(),
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("save failed"));
        assert!(executor.dispatched.lock().is_empty());
        assert!(run.step.pending_workflow.is_none());
        assert!(store.runs.lock().is_empty());
    }

    #[tokio::test]
    async fn failed_delay_commit_keeps_the_saved_schedule_and_visit() {
        let store = MemoryStore::default();
        *store.fail_commit.lock() = true;
        let provider = StaticProvider::new(Vec::new());
        let executor = NoopDispatcher::default();
        let mut run = run();
        let mut delay =
            crate::DelayAction::new(1, "success".to_string(), Default::default()).unwrap();
        delay.start_at(Utc::now());
        run.step.pending_delay = Some(delay);
        run.step.executed = 1;
        run.step.visits.insert("start".to_string(), 1);
        store.save_run(&run).await.unwrap();
        let before = run.clone();

        let error = execute_step(
            &store,
            &executor,
            &provider,
            &definition(),
            &mut run,
            &RunnerLimits::default(),
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("commit failed"));
        assert_eq!(run, before);
        assert_eq!(store.load_run(&run.id).await.unwrap(), before);
    }

    #[tokio::test]
    async fn failed_workflow_commit_keeps_manifest_and_cursor_for_recovery() {
        let store = MemoryStore::default();
        *store.fail_commit.lock() = true;
        let executor = NoopDispatcher::default();
        let provider = StaticProvider::new(Vec::new());
        let mut run = run();
        run.step.pending_workflow = Some(workflow_action());
        run.step.executed = 1;
        run.step.visits.insert("start".to_string(), 1);
        let before = run.clone();
        let mut definition = definition();
        definition
            .steps
            .get_mut("start")
            .unwrap()
            .transitions
            .insert("success", "next");
        let error = execute_step(
            &store,
            &executor,
            &provider,
            &definition,
            &mut run,
            &RunnerLimits::default(),
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("commit failed"));
        assert_eq!(run, before);
        *store.fail_commit.lock() = false;
        execute_step(
            &store,
            &executor,
            &provider,
            &definition,
            &mut run,
            &RunnerLimits::default(),
        )
        .await
        .unwrap();
        assert_eq!(run.step.next, "next");
        assert_eq!(run.step.executed, 1);
        assert!(run.step.pending_workflow.is_none());
    }

    #[tokio::test]
    async fn invalid_workflow_manifest_is_not_dispatched_or_persisted() {
        let store = MemoryStore::default();
        let executor = NoopDispatcher::default();
        let mut action = workflow_action();
        action.workflows.clear();
        let provider = StaticProvider::new(vec![StepAction::Workflow(action)]);
        let mut run = run();
        assert!(
            execute_step(
                &store,
                &executor,
                &provider,
                &definition(),
                &mut run,
                &RunnerLimits::default(),
            )
            .await
            .is_err()
        );
        assert!(executor.dispatched.lock().is_empty());
        assert!(store.runs.lock().is_empty());
        assert!(run.step.pending_workflow.is_none());
    }

    #[tokio::test]
    async fn initial_and_retry_dispatch_share_the_loaded_prompt_baseline() {
        let store = MemoryStore::default();
        let prompt = crate::FollowUpPrompt {
            sequence: 1,
            content: "correction".to_string(),
            submitted_at: Utc::now(),
        };
        store
            .prompts
            .lock()
            .insert("run".to_string(), vec![prompt.clone()]);
        let executor = NoopDispatcher::default();
        let provider = StaticProvider::new(vec![
            StepAction::Status(StatusAction {
                status: "success".to_string(),
                fields: Fields::new(),
                body: String::new(),
            }),
            StepAction::Status(StatusAction {
                status: "success".to_string(),
                fields: Fields::new(),
                body: String::new(),
            }),
        ]);
        let mut initial_run = run();
        execute_step(
            &store,
            &executor,
            &provider,
            &definition(),
            &mut initial_run,
            &RunnerLimits::default(),
        )
        .await
        .unwrap();
        let mut retry_run = run();
        retry_current_step(
            &store,
            &executor,
            &provider,
            &definition(),
            &mut retry_run,
            2,
            Some("retry".to_string()),
        )
        .await
        .unwrap();

        assert_eq!(
            provider.seen_prompts.lock().as_slice(),
            [vec![prompt.clone()], vec![prompt.clone()]]
        );
        let contexts = executor.contexts.lock();
        assert_eq!(contexts.len(), 2);
        assert!(
            contexts
                .iter()
                .all(|context| context.user_prompts == vec![prompt.clone()])
        );
        assert_eq!(contexts[0].original_request, "do it");
        assert_eq!(contexts[1].attempt, 2);
    }

    #[tokio::test]
    async fn restart_execution_context_preserves_input_kind_and_visit() {
        let store = MemoryStore::default();
        let executor = NoopDispatcher::default();
        let provider = StaticProvider::new(vec![
            StepAction::Status(StatusAction {
                status: "success".to_string(),
                fields: Fields::new(),
                body: String::new(),
            }),
            StepAction::Status(StatusAction {
                status: "success".to_string(),
                fields: Fields::new(),
                body: String::new(),
            }),
        ]);
        let mut restarted = run();
        restarted.restart_source_run_id = Some("source-run".to_string());

        execute_step(
            &store,
            &executor,
            &provider,
            &definition(),
            &mut restarted,
            &RunnerLimits::default(),
        )
        .await
        .unwrap();
        restarted.step.next = "start".to_string();
        retry_current_step(
            &store,
            &executor,
            &provider,
            &definition(),
            &mut restarted,
            2,
            Some("retry".to_string()),
        )
        .await
        .unwrap();

        let contexts = executor.contexts.lock();
        assert_eq!(contexts.len(), 2);
        assert_eq!(
            contexts[0].initial_input_kind,
            crate::UserInputKind::Restart
        );
        assert_eq!(
            contexts[1].initial_input_kind,
            crate::UserInputKind::Restart
        );
        assert_eq!(contexts[0].step_visit, 1);
        assert_eq!(contexts[1].step_visit, 1);
        println!("EVIDENCE restart-context kind=restart visit=stable retry=stable");
    }

    #[tokio::test]
    async fn status_action_advances_to_next_step() {
        let store = MemoryStore::default();
        let executor = NoopDispatcher::default();
        let provider = StaticProvider::new(vec![StepAction::Status(StatusAction {
            status: "next".to_string(),
            fields: Fields::new(),
            body: String::new(),
        })]);
        let mut run = run();

        let status = execute_step(
            &store,
            &executor,
            &provider,
            &definition(),
            &mut run,
            &RunnerLimits::default(),
        )
        .await
        .unwrap();

        assert_eq!(status, RunStatus::Running);
        assert_eq!(run.step.next, "next");
        assert_eq!(run.step.executed, 1);
        assert!(run.step.head.is_some());
    }

    #[tokio::test]
    async fn success_without_transition_completes() {
        let store = MemoryStore::default();
        let executor = NoopDispatcher::default();
        let provider = StaticProvider::new(vec![StepAction::Status(StatusAction {
            status: "success".to_string(),
            fields: Fields::new(),
            body: String::new(),
        })]);
        let mut run = run();
        run.step.next = "next".to_string();

        let status = execute_step(
            &store,
            &executor,
            &provider,
            &definition(),
            &mut run,
            &RunnerLimits::default(),
        )
        .await
        .unwrap();

        assert_eq!(status, RunStatus::Completed);
    }

    #[tokio::test]
    async fn wait_for_input_sets_waiting_status() {
        let store = MemoryStore::default();
        let executor = NoopDispatcher::default();
        let provider = StaticProvider::new(vec![StepAction::WaitForInput(WaitForInputAction {
            id: "approval".to_string(),
            message: "Approve?".to_string(),
            choices: vec![
                Choice {
                    key: "yes".to_string(),
                    description: "Approve".to_string(),
                },
                Choice {
                    key: "no".to_string(),
                    description: "Reject".to_string(),
                },
            ],
            status: "provided".to_string(),
            fields: Fields::new(),
        })]);
        let mut run = run();

        let status = execute_step(
            &store,
            &executor,
            &provider,
            &definition(),
            &mut run,
            &RunnerLimits::default(),
        )
        .await
        .unwrap();

        let RunStatus::WaitingForInput {
            step,
            input_id,
            message,
            choices,
            resume_callback,
        } = status
        else {
            panic!("expected waiting status")
        };
        assert_eq!(step, "start");
        assert_eq!(input_id, "approval");
        assert_eq!(message, "Approve?");
        assert_eq!(
            choices,
            vec![
                Choice {
                    key: "yes".to_string(),
                    description: "Approve".to_string(),
                },
                Choice {
                    key: "no".to_string(),
                    description: "Reject".to_string(),
                },
            ]
        );
        assert_eq!(resume_callback.kind(), "wait_for_input");
        assert_eq!(resume_callback.payload()["record_id"], "run-2");
        assert_eq!(resume_callback.payload()["prev"], Value::Null);
        assert_eq!(resume_callback.payload()["output_status"], "provided");
        assert_eq!(
            resume_callback.payload()["output_fields"],
            serde_json::json!({})
        );
    }

    #[tokio::test]
    async fn fail_action_sets_failed_status() {
        let store = MemoryStore::default();
        let executor = NoopDispatcher::default();
        let provider = StaticProvider::new(vec![StepAction::Fail(FailAction {
            reason: "bad".to_string(),
        })]);
        let mut run = run();

        let status = execute_step(
            &store,
            &executor,
            &provider,
            &definition(),
            &mut run,
            &RunnerLimits::default(),
        )
        .await
        .unwrap();

        assert_eq!(
            status,
            RunStatus::Failed {
                reason: "bad".to_string()
            }
        );
    }

    #[tokio::test]
    async fn agent_action_uses_executor_result() {
        let store = MemoryStore::default();
        let executor = NoopDispatcher::default();
        let provider = StaticProvider::new(vec![StepAction::Agent(AgentAction {
            role: "developer".to_string(),
            prompt: "do it".to_string(),
            task: None,
            output: None,
        })]);
        let mut run = run();
        run.step.next = "agent".to_string();

        let status = execute_step(
            &store,
            &executor,
            &provider,
            &definition(),
            &mut run,
            &RunnerLimits::default(),
        )
        .await
        .unwrap();

        assert_eq!(status, RunStatus::Completed);
        assert!(run.step.head.is_some());
    }

    #[tokio::test]
    async fn action_dispatcher_receives_each_step_action_variant() {
        let cases = vec![
            StepAction::Status(StatusAction {
                status: "success".to_string(),
                fields: Fields::new(),
                body: String::new(),
            }),
            StepAction::Command(CommandAction {
                program: "echo".to_string(),
                args: vec!["ok".to_string()],
                stdin: None,
                fields: Fields::new(),
                status_map: default_command_status_map(),
                timeout_ms: None,
            }),
            StepAction::WaitForInput(WaitForInputAction {
                id: "approval".to_string(),
                message: "Approve?".to_string(),
                choices: Vec::new(),
                status: "provided".to_string(),
                fields: Fields::new(),
            }),
            StepAction::Fail(FailAction {
                reason: "bad".to_string(),
            }),
            StepAction::Workflow(workflow_action()),
            StepAction::Agent(AgentAction {
                role: "developer".to_string(),
                prompt: "do it".to_string(),
                task: None,
                output: None,
            }),
        ];

        for action in cases {
            let expected = action.action_name().to_string();
            let store = MemoryStore::default();
            let dispatcher = NoopDispatcher::default();
            let provider = StaticProvider::new(vec![action]);
            let mut run = run();
            if expected == "agent" {
                run.step.next = "agent".to_string();
            }

            execute_step(
                &store,
                &dispatcher,
                &provider,
                &definition(),
                &mut run,
                &RunnerLimits::default(),
            )
            .await
            .unwrap();

            assert_eq!(dispatcher.dispatched.lock().as_slice(), &[expected]);
        }
    }

    #[tokio::test]
    async fn apply_step_record_stores_head_and_routes() {
        let store = MemoryStore::default();
        let mut run = run();
        let now = Utc::now();
        let record = StepRecord {
            id: "record".to_string(),
            prev: None,
            step: "start".to_string(),
            action: "status".to_string(),
            input: StepInput {
                prompt: None,
                context: Value::Null,
            },
            output: Some(StepOutput {
                status: "next".to_string(),
                fields: Value::Null,
                body: String::new(),
                raw: Value::Null,
            }),
            detail: StepDetail {
                backend: None,
                session_id: None,
                duration_ms: 0,
                turn_count: 0,
                usage: None,
            },
            started_at: now,
            completed_at: Some(now),
        };

        let status = apply_step_record(&store, &definition(), &mut run, record)
            .await
            .unwrap();

        assert_eq!(status, RunStatus::Running);
        assert_eq!(run.step.next, "next");
        assert!(run.step.head.is_some());
        assert_eq!(
            store.load_run(&run.id).await.unwrap().status,
            RunStatus::Running
        );
        assert_eq!(
            store.load_run_head(&run.id).await.unwrap().head_step,
            run.step.head
        );
    }

    #[tokio::test]
    async fn retry_does_not_consume_step_or_visit_budgets() {
        let store = MemoryStore::default();
        let executor = NoopDispatcher::default();
        let provider = StaticProvider::new(vec![StepAction::Status(StatusAction {
            status: "success".to_string(),
            fields: Fields::new(),
            body: String::new(),
        })]);
        let mut run = run();
        run.step.executed = 1;
        run.step.visits.insert("start".to_string(), 1);

        let status = retry_current_step(
            &store,
            &executor,
            &provider,
            &definition(),
            &mut run,
            2,
            Some("retry".to_string()),
        )
        .await
        .unwrap();

        assert_eq!(status, RunStatus::Completed);
        assert_eq!(run.step.executed, 1);
        assert_eq!(run.step.visits["start"], 1);
    }

    #[tokio::test]
    async fn max_step_budget_is_enforced() {
        let store = MemoryStore::default();
        let executor = NoopDispatcher::default();
        let provider = StaticProvider::new(vec![StepAction::Status(StatusAction {
            status: "success".to_string(),
            fields: Fields::new(),
            body: String::new(),
        })]);
        let mut run = run();
        run.step.executed = 1;

        let err = execute_step(
            &store,
            &executor,
            &provider,
            &definition(),
            &mut run,
            &RunnerLimits {
                max_steps_per_run: 1,
                max_visits_per_step: 10,
                max_retries_per_run: 200,
                max_retries_per_step: 0,
            },
        )
        .await
        .unwrap_err();

        assert!(matches!(err, WorkflowError::InvalidAction(_)));
    }

    #[test]
    fn success_without_transition_is_terminal() {
        let definition = definition();
        let next = next_step(&definition, &"next".to_string(), "success").unwrap();
        assert!(next.is_none());
    }

    #[test]
    fn leaf_step_without_transition_is_terminal_for_any_status() {
        let definition = definition();
        // `next` declares no outgoing transitions, so it is terminal for any
        // status it returns, not only `success`.
        let next = next_step(&definition, &"next".to_string(), "needs_fix").unwrap();
        assert!(next.is_none());
    }

    #[test]
    fn non_success_without_matching_transition_fails() {
        let definition = definition();
        // `start` declares a `next` transition, so an unmatched non-success
        // status is a routing error rather than a silent completion.
        let err = next_step(&definition, &"start".to_string(), "needs_fix").unwrap_err();
        assert_eq!(
            err,
            WorkflowError::UnknownRuntimeTransition {
                step: "start".to_string(),
                status: "needs_fix".to_string()
            }
        );
    }

    #[test]
    fn unknown_current_step_fails() {
        let definition = definition();
        let err = next_step(&definition, &"missing".to_string(), "success").unwrap_err();
        assert_eq!(
            err,
            WorkflowError::UnknownStep {
                step: "missing".to_string()
            }
        );
    }
}

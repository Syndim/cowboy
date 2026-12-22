mod agent;
mod command;
mod delay;
mod fail;
mod status;
mod wait_for_input;
mod workflow;

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use async_trait::async_trait;
use cowboy_workflow_core::{
    ActionDispatcher, ActionResult, ExecutionContext, Result, ResumeCallback,
    ResumeCallbackHandler, ResumeInput, StepAction, WorkflowError,
};

pub use agent::{AgentActionHandler, AgentActionRunner};
pub use command::CommandActionRunner;
pub use fail::FailActionRunner;
pub use status::StatusActionRunner;
pub use wait_for_input::{
    PendingWaitForInput, WAIT_FOR_INPUT_CALLBACK_KIND, WaitForInputActionRunner,
};
pub use workflow::{UnsupportedWorkflowActionHandler, WorkflowActionHandler, WorkflowActionRunner};

#[derive(Debug, Clone)]
pub struct EngineActionDispatcher<A, W = UnsupportedWorkflowActionHandler> {
    agent: AgentActionRunner<A>,
    workflow: WorkflowActionRunner<W>,
    command: CommandActionRunner,
    status: StatusActionRunner,
    fail: FailActionRunner,
    wait_for_input: WaitForInputActionRunner,
}

impl<A> EngineActionDispatcher<A, UnsupportedWorkflowActionHandler> {
    pub fn new(agent: A, cwd: impl Into<std::path::PathBuf>, allowed_env: Vec<String>) -> Self {
        Self {
            agent: AgentActionRunner::new(agent),
            workflow: WorkflowActionRunner::new(UnsupportedWorkflowActionHandler),
            command: CommandActionRunner::new(cwd, allowed_env),
            status: StatusActionRunner,
            fail: FailActionRunner,
            wait_for_input: WaitForInputActionRunner,
        }
    }
}

impl<A, W> EngineActionDispatcher<A, W> {
    pub fn with_allowed_cmds(mut self, allowed_cmds: Option<Vec<String>>) -> Self {
        self.command = self.command.with_allowed_cmds(allowed_cmds);
        self
    }

    pub fn with_workflow_handler(
        agent: A,
        workflow: W,
        cwd: impl Into<std::path::PathBuf>,
        allowed_env: Vec<String>,
    ) -> Self {
        Self {
            agent: AgentActionRunner::new(agent),
            workflow: WorkflowActionRunner::new(workflow),
            command: CommandActionRunner::new(cwd, allowed_env),
            status: StatusActionRunner,
            fail: FailActionRunner,
            wait_for_input: WaitForInputActionRunner,
        }
    }
}

#[async_trait]
impl<A, W> ActionDispatcher for EngineActionDispatcher<A, W>
where
    A: AgentActionHandler,
    W: WorkflowActionHandler,
{
    async fn dispatch(
        &self,
        action: StepAction,
        context: ExecutionContext,
    ) -> Result<ActionResult> {
        match action {
            StepAction::Command(action) => self.command.run(action, context).await,
            StepAction::Delay(action) => delay::run(action, context).await,
            StepAction::Status(action) => Ok(self.status.run(action, context)),
            StepAction::Fail(action) => Ok(self.fail.run(action)),
            StepAction::WaitForInput(action) => Ok(self.wait_for_input.run(action, context)),
            StepAction::Agent(action) => self.agent.run(action, context).await,
            StepAction::Workflow(action) => self.workflow.run(action, context).await,
        }
    }
}

#[derive(Clone)]
pub struct ResumeCallbackRegistry {
    handlers: BTreeMap<String, Arc<dyn ResumeCallbackHandler>>,
}

impl ResumeCallbackRegistry {
    pub fn new() -> Self {
        Self {
            handlers: BTreeMap::new(),
        }
    }

    pub fn with_default_handlers() -> Self {
        let mut registry = Self::new();
        registry
            .register(WAIT_FOR_INPUT_CALLBACK_KIND, WaitForInputActionRunner)
            .expect("default wait-for-input callback kind is valid");
        registry
    }

    pub fn register<H>(&mut self, kind: impl Into<String>, handler: H) -> Result<()>
    where
        H: ResumeCallbackHandler + 'static,
    {
        let kind = kind.into();
        if kind.trim().is_empty() {
            return Err(WorkflowError::InvalidAction(
                "resume callback kind cannot be empty".to_string(),
            ));
        }
        self.handlers.insert(kind, Arc::new(handler));
        Ok(())
    }

    pub async fn dispatch(
        &self,
        callback: &ResumeCallback,
        input: ResumeInput,
    ) -> Result<ActionResult> {
        let handler = self.handlers.get(callback.kind()).ok_or_else(|| {
            WorkflowError::InvalidAction(format!(
                "unknown resume callback kind {:?}",
                callback.kind()
            ))
        })?;
        handler.resume(callback, input).await
    }
}

impl Default for ResumeCallbackRegistry {
    fn default() -> Self {
        Self::with_default_handlers()
    }
}

impl fmt::Debug for ResumeCallbackRegistry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResumeCallbackRegistry")
            .field("handlers", &self.handlers.keys().collect::<Vec<_>>())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use async_trait::async_trait;
    use chrono::Utc;
    use cowboy_workflow_core::{
        ActionDispatcher, AgentAction, Choice, CommandAction, ExecutionContext, FailAction, Fields,
        ResumeCallback, ResumeCallbackHandler, ResumeInput, RunStatus, StatusAction, StepDetail,
        StepInput, StepOutput, StepRecord, WaitForInputAction, WorkflowAction, WorkflowCall,
    };
    use serde_json::{Value, json};

    use super::*;

    fn context() -> ExecutionContext {
        ExecutionContext {
            run_id: "run".to_string(),
            step_id: "step".to_string(),
            step_record_id: "record".to_string(),
            prev: Some("prev-hash".to_string()),
            role: None,
            attempt: 1,
            retry_reason: None,
            initial_input_kind: cowboy_workflow_core::UserInputKind::Initial,
            step_visit: 1,
            original_request: "request".to_string(),
            run_created_at: Utc::now(),
            user_prompts: Vec::new(),
        }
    }

    fn resume_input(input: &str) -> ResumeInput {
        ResumeInput {
            step: "confirm".to_string(),
            input_id: "approval".to_string(),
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
            input: input.to_string(),
            completed_at: Utc::now(),
        }
    }

    #[test]
    fn status_runner_completes_record() {
        let result = StatusActionRunner.run(
            StatusAction {
                status: "done".to_string(),
                fields: Fields::from([("x".to_string(), json!(1))]),
                body: "body".to_string(),
            },
            context(),
        );

        let ActionResult::Completed(record) = result else {
            panic!("expected completed record")
        };
        assert_eq!(record.action, "status");
        assert_eq!(record.output.as_ref().unwrap().status, "done");
    }

    #[test]
    fn fail_runner_blocks() {
        let ActionResult::Blocked(RunStatus::Failed { reason }) =
            FailActionRunner.run(FailAction {
                reason: "bad".to_string(),
            })
        else {
            panic!("expected failed status")
        };
        assert_eq!(reason, "bad");
    }

    #[test]
    fn wait_for_input_initial_dispatch_registers_resume_callback() {
        let result = WaitForInputActionRunner.run(
            WaitForInputAction {
                id: "approval".to_string(),
                message: "Approve?".to_string(),
                choices: vec![Choice {
                    key: "yes".to_string(),
                    description: "Approve".to_string(),
                }],
                status: "accepted".to_string(),
                fields: Fields::from([("plan".to_string(), json!("p"))]),
            },
            context(),
        );

        let ActionResult::Blocked(RunStatus::WaitingForInput {
            step,
            input_id,
            message,
            choices,
            resume_callback,
        }) = result
        else {
            panic!("expected waiting status")
        };
        assert_eq!(step, "step");
        assert_eq!(input_id, "approval");
        assert_eq!(message, "Approve?");
        assert_eq!(
            choices,
            vec![Choice {
                key: "yes".to_string(),
                description: "Approve".to_string(),
            }]
        );
        assert_eq!(resume_callback.kind(), WAIT_FOR_INPUT_CALLBACK_KIND);
        let pending = PendingWaitForInput::from_callback(&resume_callback).unwrap();
        assert_eq!(pending.record_id, "record");
        assert_eq!(pending.prev, Some("prev-hash".to_string()));
        assert_eq!(pending.output_status, "accepted");
        assert_eq!(pending.output_fields, json!({ "plan": "p" }));
    }

    #[tokio::test]
    async fn wait_for_input_callback_completion_merges_input() {
        let started_at = Utc::now();
        let pending = PendingWaitForInput {
            record_id: "record".to_string(),
            prev: Some("prev".to_string()),
            started_at,
            output_status: "provided".to_string(),
            output_fields: json!({ "plan": "p" }),
        };
        let callback = ResumeCallback::new(
            WAIT_FOR_INPUT_CALLBACK_KIND,
            serde_json::to_value(pending).unwrap(),
        )
        .unwrap();

        let ActionResult::Completed(record) = WaitForInputActionRunner
            .resume(&callback, resume_input("yes"))
            .await
            .unwrap()
        else {
            panic!("expected completed wait-for-input record")
        };

        assert_eq!(record.id, "record");
        assert_eq!(record.prev, Some("prev".to_string()));
        assert_eq!(record.step, "confirm");
        assert_eq!(record.action, "wait_for_input");
        let output = record.output.unwrap();
        assert_eq!(output.status, "provided");
        assert_eq!(output.fields["plan"], "p");
        assert_eq!(output.fields["input"], "yes");
        assert_eq!(output.body, "yes");
        assert_eq!(output.raw["input_id"], "approval");
        assert_eq!(output.raw["message"], "Approve?");
    }

    #[tokio::test]
    async fn registry_dispatches_known_callback_and_rejects_unknown() {
        let started_at = Utc::now();
        let callback = ResumeCallback::new(
            WAIT_FOR_INPUT_CALLBACK_KIND,
            serde_json::to_value(PendingWaitForInput {
                record_id: "record".to_string(),
                prev: None,
                started_at,
                output_status: "provided".to_string(),
                output_fields: Value::Null,
            })
            .unwrap(),
        )
        .unwrap();
        assert!(matches!(
            ResumeCallbackRegistry::default()
                .dispatch(&callback, resume_input("yes"))
                .await
                .unwrap(),
            ActionResult::Completed(_)
        ));

        let err = ResumeCallbackRegistry::new()
            .dispatch(&callback, resume_input("yes"))
            .await
            .unwrap_err();
        assert!(matches!(err, WorkflowError::InvalidAction(_)));
    }

    #[tokio::test]
    async fn async_wait_for_input_resume_callback_preserves_behavior() {
        let started_at = Utc::now();
        let callback = ResumeCallback::new(
            WAIT_FOR_INPUT_CALLBACK_KIND,
            serde_json::to_value(PendingWaitForInput {
                record_id: "record".to_string(),
                prev: Some("previous".to_string()),
                started_at,
                output_status: "accepted".to_string(),
                output_fields: json!({"plan": "ship"}),
            })
            .unwrap(),
        )
        .unwrap();

        let ActionResult::Completed(record) = ResumeCallbackRegistry::default()
            .dispatch(&callback, resume_input("yes"))
            .await
            .unwrap()
        else {
            panic!("expected completed wait-for-input record")
        };
        assert_eq!(record.id, "record");
        assert_eq!(record.prev.as_deref(), Some("previous"));
        assert_eq!(record.step, "confirm");
        assert_eq!(record.input.prompt.as_deref(), Some("Approve?"));
        assert_eq!(record.input.context["input_id"], "approval");
        assert_eq!(
            record.input.context["choices"],
            json!([
                { "key": "yes", "description": "Approve" },
                { "key": "no", "description": "Reject" },
            ])
        );
        assert_eq!(record.output.as_ref().unwrap().status, "accepted");
        assert_eq!(record.output.as_ref().unwrap().fields["input"], "yes");
    }

    #[derive(Debug, Clone, Default)]
    struct FakeWorkflow {
        calls: Arc<std::sync::Mutex<Vec<(WorkflowAction, ExecutionContext)>>>,
        result: Arc<std::sync::Mutex<Option<ActionResult>>>,
    }

    #[async_trait]
    impl WorkflowActionHandler for FakeWorkflow {
        async fn run_workflow(
            &self,
            action: WorkflowAction,
            context: ExecutionContext,
        ) -> Result<ActionResult> {
            self.calls.lock().unwrap().push((action, context));
            Ok(self.result.lock().unwrap().take().unwrap())
        }
    }

    #[tokio::test]
    async fn action_dispatcher_routes_workflow_variant() {
        let now = Utc::now();
        let completed = ActionResult::completed(StepRecord {
            id: "child-record".to_string(),
            prev: None,
            step: "delegate".to_string(),
            action: "workflow".to_string(),
            input: StepInput {
                prompt: None,
                context: Value::Null,
            },
            output: Some(StepOutput {
                status: "child_ok".to_string(),
                fields: Value::Null,
                body: String::new(),
                raw: Value::Null,
            }),
            detail: StepDetail {
                backend: Some("workflow".to_string()),
                session_id: Some("child".to_string()),
                duration_ms: 0,
                turn_count: 0,
                usage: None,
            },
            started_at: now,
            completed_at: Some(now),
        });
        for expected in [
            completed,
            ActionResult::blocked(RunStatus::WaitingForInput {
                step: "delegate".to_string(),
                input_id: "child-prompt".to_string(),
                message: "Continue?".to_string(),
                choices: vec![Choice {
                    key: "yes".to_string(),
                    description: "Approve".to_string(),
                }],
                resume_callback: ResumeCallback::new("test", Value::Null).unwrap(),
            }),
        ] {
            let workflow = FakeWorkflow {
                result: Arc::new(std::sync::Mutex::new(Some(expected.clone()))),
                ..Default::default()
            };
            let calls = workflow.calls.clone();
            let dispatcher = EngineActionDispatcher::with_workflow_handler(
                FakeAgent,
                workflow,
                std::env::current_dir().unwrap(),
                Vec::new(),
            );
            let action = WorkflowAction {
                workflows: vec![
                    WorkflowCall {
                        id: "first".to_string(),
                        workflow: "child".to_string(),
                        request: "  exact\nrequest  ".to_string(),
                    },
                    WorkflowCall {
                        id: "second".to_string(),
                        workflow: "other-child".to_string(),
                        request: String::new(),
                    },
                ],
            };
            let execution = context();
            let actual = dispatcher
                .dispatch(StepAction::Workflow(action.clone()), execution.clone())
                .await
                .unwrap();
            assert_eq!(actual, expected);
            assert_eq!(calls.lock().unwrap().as_slice(), &[(action, execution)]);
        }
    }

    #[tokio::test]
    async fn workflow_runner_accepts_more_than_128_branches() {
        let expected = ActionResult::blocked(RunStatus::Failed {
            reason: "child failure".to_string(),
        });
        let workflow = FakeWorkflow {
            result: Arc::new(std::sync::Mutex::new(Some(expected.clone()))),
            ..Default::default()
        };
        let runner = WorkflowActionRunner::new(workflow.clone());
        let action = WorkflowAction {
            workflows: (0..256)
                .map(|index| WorkflowCall {
                    id: format!("branch-{index}"),
                    workflow: "child".to_string(),
                    request: "  exact\nrequest  ".to_string(),
                })
                .collect(),
        };
        let execution = context();
        assert_eq!(
            runner.run(action.clone(), execution.clone()).await.unwrap(),
            expected
        );
        assert_eq!(
            workflow.calls.lock().unwrap().as_slice(),
            &[(action, execution)]
        );
    }

    #[tokio::test]
    async fn workflow_runner_rejects_invalid_programmatic_actions_before_delegation() {
        let workflow = FakeWorkflow::default();
        let calls = workflow.calls.clone();
        let runner = WorkflowActionRunner::new(workflow.clone());
        let dispatcher = EngineActionDispatcher::with_workflow_handler(
            FakeAgent,
            workflow,
            std::env::current_dir().unwrap(),
            Vec::new(),
        );
        let valid = WorkflowAction {
            workflows: vec![WorkflowCall {
                id: "first".to_string(),
                workflow: "child".to_string(),
                request: String::new(),
            }],
        };
        let mut cases = Vec::new();
        let mut action = valid.clone();
        action.workflows.clear();
        cases.push(action);
        for blank in ["", " \n\t"] {
            let mut action = valid.clone();
            action.workflows[0].id = blank.to_string();
            cases.push(action);
            let mut action = valid.clone();
            action.workflows[0].workflow = blank.to_string();
            cases.push(action);
        }
        let mut action = valid.clone();
        action.workflows.push(valid.workflows[0].clone());
        cases.push(action);
        for action in cases {
            let expected = action.validate().unwrap_err();
            assert_eq!(
                runner.run(action.clone(), context()).await.unwrap_err(),
                expected
            );
            assert_eq!(
                dispatcher
                    .dispatch(StepAction::Workflow(action), context())
                    .await
                    .unwrap_err(),
                expected
            );
            assert!(calls.lock().unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn dispatcher_without_workflow_handler_rejects_valid_workflow_action() {
        let dispatcher =
            EngineActionDispatcher::new(FakeAgent, std::env::current_dir().unwrap(), Vec::new());
        let err = dispatcher
            .dispatch(
                StepAction::Workflow(WorkflowAction {
                    workflows: vec![WorkflowCall {
                        id: "first".to_string(),
                        workflow: "child".to_string(),
                        request: "exact request".to_string(),
                    }],
                }),
                context(),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(err, WorkflowError::InvalidAction(message) if message.contains("not configured"))
        );
    }

    #[derive(Debug, Clone)]
    struct FakeAgent;

    #[async_trait]
    impl AgentActionHandler for FakeAgent {
        async fn run_agent(
            &self,
            _action: AgentAction,
            context: ExecutionContext,
        ) -> Result<StepRecord> {
            let now = Utc::now();
            Ok(StepRecord {
                id: context.step_record_id,
                prev: context.prev,
                step: context.step_id,
                action: "agent".to_string(),
                input: StepInput {
                    prompt: Some("prompt".to_string()),
                    context: Value::Null,
                },
                output: Some(StepOutput {
                    status: "success".to_string(),
                    fields: Value::Null,
                    body: String::new(),
                    raw: Value::Null,
                }),
                detail: StepDetail {
                    backend: Some("fake".to_string()),
                    session_id: None,
                    duration_ms: 0,
                    turn_count: 0,
                    usage: None,
                },
                started_at: now,
                completed_at: Some(now),
            })
        }
    }

    #[tokio::test]
    async fn action_dispatcher_routes_each_remaining_variant() {
        let dispatcher =
            EngineActionDispatcher::new(FakeAgent, std::env::current_dir().unwrap(), Vec::new());
        let missing_command_dir = tempfile::tempdir().unwrap();
        let missing_command = missing_command_dir.path().join("missing-command");

        let ActionResult::Completed(record) = dispatcher
            .dispatch(
                StepAction::Status(StatusAction {
                    status: "done".to_string(),
                    fields: Fields::new(),
                    body: String::new(),
                }),
                context(),
            )
            .await
            .unwrap()
        else {
            panic!("expected status record")
        };
        assert_eq!(record.action, "status");

        let ActionResult::Completed(record) = dispatcher
            .dispatch(
                StepAction::Command(CommandAction {
                    program: missing_command.to_string_lossy().to_string(),
                    args: Vec::new(),
                    stdin: None,
                    fields: Default::default(),
                    status_map: BTreeMap::from([
                        ("0".to_string(), "ok".to_string()),
                        ("_".to_string(), "bad".to_string()),
                    ]),
                    timeout_ms: None,
                }),
                context(),
            )
            .await
            .unwrap()
        else {
            panic!("expected command record")
        };
        assert_eq!(record.action, "command");

        let ActionResult::Blocked(RunStatus::WaitingForInput { input_id, .. }) = dispatcher
            .dispatch(
                StepAction::WaitForInput(WaitForInputAction {
                    id: "approval".to_string(),
                    message: "Approve?".to_string(),
                    choices: Vec::new(),
                    status: "provided".to_string(),
                    fields: Fields::new(),
                }),
                context(),
            )
            .await
            .unwrap()
        else {
            panic!("expected waiting status")
        };
        assert_eq!(input_id, "approval");

        assert!(matches!(
            dispatcher
                .dispatch(
                    StepAction::Fail(FailAction {
                        reason: "bad".to_string(),
                    }),
                    context(),
                )
                .await
                .unwrap(),
            ActionResult::Blocked(RunStatus::Failed { .. })
        ));

        let ActionResult::Completed(record) = dispatcher
            .dispatch(
                StepAction::Agent(AgentAction {
                    role: "developer".to_string(),
                    prompt: "do it".to_string(),
                    task: None,
                    output: None,
                }),
                context(),
            )
            .await
            .unwrap()
        else {
            panic!("expected agent record")
        };
        assert_eq!(record.action, "agent");
    }
}

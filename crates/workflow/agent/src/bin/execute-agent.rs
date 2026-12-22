use std::env;
use std::path::PathBuf;

use async_trait::async_trait;
use chrono::Utc;
#[cfg(feature = "cli-backends")]
use cowboy_agent_acp::Client as AcpClient;
#[cfg(feature = "cli-backends")]
use cowboy_agent_acp::transport::{StdioConfig, TransportConfig};
use cowboy_workflow_agent::{
    AgentExecutionConfig, AgentExecutor, ClientFactory, ResolvedAgentClient,
};
use cowboy_workflow_core::{
    AgentAction, FollowUpPrompt, RoleDefinition, Run, RunId, RunStatus, StepState, WorkflowSnapshot,
};
use cowboy_workflow_store::{Error as StoreError, SqliteWorkflowStore};

#[tokio::main(flavor = "current_thread")]
async fn main() {
    if let Err(err) = run().await {
        eprintln!("error: {err}");
        std::process::exit(1);
    }
}

async fn run() -> Result<(), Box<dyn std::error::Error>> {
    let config = parse_args()?;
    let store = SqliteWorkflowStore::connect(&config.db).await?;
    let run_state = ensure_standalone_run(&store, &config).await?;
    let user_prompts = store.load_user_prompts(&run_state.id).await?;
    let action = AgentAction {
        role: config.role.clone(),
        prompt: config.prompt.clone(),
        task: None,
        output: None,
    };
    let context = execution_context(&config, &run_state, user_prompts);
    #[cfg(feature = "cli-backends")]
    let factory = AcpFactory {
        transport: TransportConfig::Stdio(StdioConfig {
            command: config.command,
            args: config.args,
            clear_env: false,
            allowed_env: Vec::new(),
            env: Vec::new(),
            startup_readiness: None,
        }),
    };
    #[cfg(not(feature = "cli-backends"))]
    let factory = UnavailableFactory {
        command: config.command,
        args: config.args,
    };
    let executor = AgentExecutor::new(
        factory,
        store,
        AgentExecutionConfig {
            cwd: config.cwd,
            ..AgentExecutionConfig::default()
        },
    );
    let execution = executor.execute_agent(action, context).await?;

    println!(
        "record:\n{}",
        serde_json::to_string_pretty(&execution.record)?
    );
    println!(
        "turns:\n{}",
        serde_json::to_string_pretty(&execution.turns)?
    );
    Ok(())
}

fn execution_context(
    config: &Args,
    run: &Run,
    user_prompts: Vec<FollowUpPrompt>,
) -> cowboy_workflow_core::ExecutionContext {
    cowboy_workflow_core::ExecutionContext {
        run_id: run.id.clone(),
        step_id: config.step_id.clone(),
        step_record_id: config.record_id.clone(),
        prev: run.step.head.clone(),
        role: Some(RoleDefinition {
            id: config.role.clone(),
            instructions: String::new(),
            agent: None,
            properties: serde_json::Value::Null,
        }),
        attempt: 1,
        retry_reason: None,
        initial_input_kind: run.initial_input_kind(),
        step_visit: run.step.visits.get(&config.step_id).copied().unwrap_or(1),
        original_request: run.original_request.clone(),
        run_created_at: run.created_at,
        user_prompts,
    }
}

async fn ensure_standalone_run(
    store: &SqliteWorkflowStore,
    config: &Args,
) -> Result<Run, StoreError> {
    match store.load_run(&config.run_id).await {
        Ok(run) => Ok(run),
        Err(StoreError::RunNotFound(_)) => {
            let now = Utc::now();
            let run = Run {
                id: config.run_id.clone(),
                workflow: WorkflowSnapshot {
                    name: "execute-agent".to_string(),
                    api_version: 1,
                    hash: "execute-agent".to_string(),
                    sources: Default::default(),
                },
                original_request: config.prompt.clone(),
                fields: Default::default(),
                request_topic: None,
                config_set: Default::default(),
                parent: None,
                restart_source_run_id: None,
                status: RunStatus::Running,
                step: StepState {
                    pending_workflow: None,
                    pending_delay: None,
                    next: config.step_id.clone(),
                    head: None,
                    executed: 0,
                    visits: Default::default(),
                    retries_used: Default::default(),
                },
                retries_used: 0,
                active_duration_ms: 0,
                created_at: now,
                updated_at: now,
            };
            store.save_run(&run).await?;
            Ok(run)
        }
        Err(err) => Err(err),
    }
}

#[derive(Debug)]
struct Args {
    db: PathBuf,
    command: String,
    args: Vec<String>,
    run_id: RunId,
    step_id: String,
    record_id: String,
    role: String,
    prompt: String,
    cwd: String,
}

fn parse_args() -> Result<Args, Box<dyn std::error::Error>> {
    let mut db = None;
    let mut command = None;
    let mut command_args = Vec::new();
    let mut run_id = "run-1".to_string();
    let mut step_id = "step-1".to_string();
    let mut record_id = "record-1".to_string();
    let mut role = "agent".to_string();
    let mut prompt = None;
    let mut cwd = ".".to_string();

    let mut args = env::args().skip(1).peekable();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--db" => db = args.next().map(PathBuf::from),
            "--cmd" => command = args.next(),
            "--arg" => {
                let Some(value) = args.next() else { usage() };
                command_args.push(value);
            }
            "--run" => run_id = args.next().unwrap_or_else(|| usage()),
            "--step" => step_id = args.next().unwrap_or_else(|| usage()),
            "--record" => record_id = args.next().unwrap_or_else(|| usage()),
            "--role" => role = args.next().unwrap_or_else(|| usage()),
            "--prompt" => prompt = args.next(),
            "--cwd" => cwd = args.next().unwrap_or_else(|| usage()),
            _ => usage(),
        }
    }

    Ok(Args {
        db: db.unwrap_or_else(|| usage()),
        command: command.unwrap_or_else(|| usage()),
        args: command_args,
        run_id,
        step_id,
        record_id,
        role,
        prompt: prompt.unwrap_or_else(|| usage()),
        cwd,
    })
}

fn usage() -> ! {
    eprintln!(
        "usage: execute-agent --db <data.db> --cmd <agent-cmd> [--arg <arg> ...] --prompt <text> [--run <id>] [--step <id>] [--record <id>] [--role <id>] [--cwd <path>]"
    );
    std::process::exit(2)
}

#[cfg(feature = "cli-backends")]
#[derive(Clone)]
struct AcpFactory {
    transport: TransportConfig,
}

#[cfg(feature = "cli-backends")]
#[async_trait]
impl ClientFactory for AcpFactory {
    async fn create_client(
        &self,
        _role: &RoleDefinition,
    ) -> cowboy_workflow_agent::Result<ResolvedAgentClient> {
        Ok(ResolvedAgentClient {
            client: Box::new(AcpClient::connect(self.transport.clone()).await?),
            model: None,
            backend: "acp".to_string(),
        })
    }
}

/// Placeholder used when the binary is built without backend support; it fails
/// fast with an actionable message instead of linking a concrete protocol.
#[cfg(not(feature = "cli-backends"))]
#[derive(Clone)]
struct UnavailableFactory {
    command: String,
    args: Vec<String>,
}

#[cfg(not(feature = "cli-backends"))]
#[async_trait]
impl ClientFactory for UnavailableFactory {
    async fn create_client(
        &self,
        _role: &RoleDefinition,
    ) -> cowboy_workflow_agent::Result<ResolvedAgentClient> {
        Err(cowboy_workflow_agent::Error::Client(anyhow::anyhow!(
            "execute-agent was built without backend support (feature \"cli-backends\"); cannot launch {:?} {:?}",
            self.command,
            self.args
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cowboy_workflow_core::{
        AgentPromptWindow, AppendUserPromptOutcome, OpenAgentPromptWindowOutcome,
    };

    #[tokio::test]
    async fn fresh_database_supports_prompt_windows_without_overwriting_existing_run() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("data.db");
        let store = SqliteWorkflowStore::connect(&db).await.unwrap();
        let config = Args {
            db,
            command: "unused".to_string(),
            args: Vec::new(),
            run_id: "diagnostic-run".to_string(),
            step_id: "diagnostic-step".to_string(),
            record_id: "diagnostic-record".to_string(),
            role: "agent".to_string(),
            prompt: "diagnose this".to_string(),
            cwd: ".".to_string(),
        };

        let seeded = ensure_standalone_run(&store, &config).await.unwrap();
        assert_eq!(seeded.status, RunStatus::Running);
        assert!(
            store
                .list_runs()
                .await
                .unwrap()
                .iter()
                .any(|head| { head.run_id == config.run_id && head.status == RunStatus::Running })
        );
        assert!(matches!(
            store
                .open_agent_prompt_window(AgentPromptWindow {
                    window_id: "window".to_string(),
                    run_id: config.run_id.clone(),
                    step_record_id: config.record_id.clone(),
                    step_id: config.step_id.clone(),
                    role_id: config.role.clone(),
                    baseline_sequence: 0,
                    applied_sequence: 0,
                    opened_at: Utc::now(),
                    sealed_at: None,
                })
                .await
                .unwrap(),
            OpenAgentPromptWindowOutcome::Opened(_)
        ));

        let mut existing = store.load_run(&config.run_id).await.unwrap();
        existing.status = RunStatus::Completed;
        store.save_run(&existing).await.unwrap();
        assert_eq!(
            ensure_standalone_run(&store, &config).await.unwrap(),
            existing
        );
    }

    #[tokio::test]
    async fn existing_run_context_uses_durable_request_timestamp_and_follow_ups() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("data.db");
        let store = SqliteWorkflowStore::connect(&db).await.unwrap();
        let config = Args {
            db,
            command: "unused".to_string(),
            args: Vec::new(),
            run_id: "existing-run".to_string(),
            step_id: "diagnostic-step".to_string(),
            record_id: "diagnostic-record".to_string(),
            role: "agent".to_string(),
            prompt: "new CLI prompt".to_string(),
            cwd: ".".to_string(),
        };
        let mut existing = ensure_standalone_run(&store, &config).await.unwrap();
        existing.original_request = "durable original request".to_string();
        existing.created_at = Utc::now() - chrono::Duration::hours(1);
        store.save_run(&existing).await.unwrap();
        store
            .open_agent_prompt_window(AgentPromptWindow {
                window_id: "accept-follow-up".to_string(),
                run_id: existing.id.clone(),
                step_record_id: config.record_id.clone(),
                step_id: config.step_id.clone(),
                role_id: config.role.clone(),
                baseline_sequence: 0,
                applied_sequence: 0,
                opened_at: Utc::now(),
                sealed_at: None,
            })
            .await
            .unwrap();
        let accepted = store
            .append_user_prompt(
                &existing.id,
                "accept-follow-up",
                "durable follow-up".to_string(),
            )
            .await
            .unwrap();
        assert!(matches!(accepted, AppendUserPromptOutcome::Accepted(_)));
        store.clear_agent_prompt_window(&existing.id).await.unwrap();

        let loaded = ensure_standalone_run(&store, &config).await.unwrap();
        let prompts = store.load_user_prompts(&loaded.id).await.unwrap();
        let context = execution_context(&config, &loaded, prompts.clone());
        assert_eq!(context.original_request, existing.original_request);
        assert_eq!(context.run_created_at, existing.created_at);
        assert_eq!(context.user_prompts, prompts);
        assert_eq!(context.user_prompts[0].content, "durable follow-up");

        let opened = store
            .open_agent_prompt_window(AgentPromptWindow {
                window_id: "execute-existing".to_string(),
                run_id: context.run_id.clone(),
                step_record_id: context.step_record_id.clone(),
                step_id: context.step_id.clone(),
                role_id: config.role.clone(),
                baseline_sequence: 0,
                applied_sequence: 0,
                opened_at: Utc::now(),
                sealed_at: None,
            })
            .await
            .unwrap();
        assert!(matches!(
            opened,
            OpenAgentPromptWindowOutcome::Opened(window)
                if window.baseline_sequence == context.user_prompts[0].sequence
        ));
    }
}

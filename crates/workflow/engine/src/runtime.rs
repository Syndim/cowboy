use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::future::{Future, poll_fn};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use cowboy_agent_client::ModelInfo;
#[cfg(test)]
use cowboy_agent_client::PromptTurnCancellation;
pub use cowboy_agent_client::StartupReadiness as AgentStartupReadiness;
use cowboy_agent_client::{AgentAccess, AgentLaunchSpec, BackendRegistry};
#[cfg(feature = "test-support")]
use cowboy_workflow_agent::PromptWindowHandoffObserver;
use cowboy_workflow_agent::{
    AgentExecutionConfig, AgentExecutor, AgentProgress, AgentProgressKind,
    PromptTurnControlRegistry,
};
use cowboy_workflow_catalog::{
    AppliedWorkflowImprovement, WorkflowCatalogLoader, apply_improvement, load_source_ref,
};
use cowboy_workflow_core::{
    ActionResult, AppendUserPromptOutcome, Choice, ConfigSetRef, DEFAULT_CONFIG_SET_NAME,
    ExecutionContext, Fields, FollowUpPrompt, PROVIDED_SESSION_BACKEND, ParentRun, Result,
    ResumeCallback, ResumeCallbackHandler, ResumeInput, RoleSession, Run, RunHead, RunStatus,
    RunnerLimits, StatusAction, StepAction, StepActionProvider, StepDetail, StepInput, StepOutput,
    StepRecord, StepState, WorkflowAction, WorkflowCall, WorkflowCatalog, WorkflowDefinition,
    WorkflowError, WorkflowSelector, WorkflowSnapshot, WorkflowSource, WorkflowSourceSnapshot,
    WorkflowSummarizer, apply_run_status, apply_step_record, workflow_branch_invocation_id,
};
use cowboy_workflow_store::{
    RestartCreationOutcome, RestartSeed, SqliteWorkflowStore, StoreWaitCancellation,
    StoreWaitObserver,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::watch;
use uuid::Uuid;

use crate::active_clock::ActiveRunClock;
use crate::agent_resolver::AgentResolver;
use crate::events::WORKFLOW_STORE_WAITING_MESSAGE;
use crate::run_lock::{RunExecutionGuard, RunExecutionLocks};
use crate::runtime_dependencies::{
    DEFAULT_BACKEND_KIND, ProductionRuntimeDependencies, RuntimeDependencies,
};
use crate::workflow::DeterministicSelector;
use crate::{
    EngineActionDispatcher, EventBus, LuaStepActionProvider, ResolvedRuntimePolicy,
    ResumeCallbackRegistry, ResumeRouter, WorkflowActionHandler, WorkflowEvent, WorkflowEventKind,
    WorkflowRunner,
};

const WORKFLOW_CHILD_CALLBACK_KIND: &str = "workflow_child";
const WORKFLOW_INVOCATION_NAMESPACE: Uuid = Uuid::from_u128(0xd31e45ed_1aac_578f_9314_765ee417df28);

/// Default bound for [`WorkflowRuntime::shutdown`].
pub const DEFAULT_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

/// Test-only instrumentation counting how many times the single shared workflow
/// execution helper (`run_existing_with_events`) is entered per run id. It lets
/// tests prove top-level runs and nested child runs use the same executor path,
/// keyed by globally unique run ids so parallel tests never collide.
#[cfg(test)]
pub(crate) mod executor_probe {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};

    static ENTRIES: OnceLock<Mutex<HashMap<String, usize>>> = OnceLock::new();

    fn entries() -> &'static Mutex<HashMap<String, usize>> {
        ENTRIES.get_or_init(|| Mutex::new(HashMap::new()))
    }

    pub(crate) fn record(run_id: &str) {
        *entries()
            .lock()
            .expect("executor probe mutex poisoned")
            .entry(run_id.to_string())
            .or_default() += 1;
    }

    pub(crate) fn count(run_id: &str) -> usize {
        entries()
            .lock()
            .expect("executor probe mutex poisoned")
            .get(run_id)
            .copied()
            .unwrap_or(0)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuntimeConfig {
    pub cwd: PathBuf,
    pub state_dir: PathBuf,
    pub workflow_store: PathBuf,
    #[serde(default)]
    pub workflow_dirs: Vec<PathBuf>,
    #[serde(default)]
    pub allowed_env: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_cmds: Option<Vec<String>>,
    pub agents: Vec<AgentRuntimeConfig>,
    pub config_sets: BTreeMap<String, RunnerLimitsConfig>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentRuntimeConfig {
    pub name: String,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    /// Opaque backend-kind token (e.g. "acp"); interpreted only by the
    /// backend registry, never by the engine.
    #[serde(default = "default_agent_backend")]
    pub backend: String,
    pub model: Option<ModelInfo>,
    #[serde(default)]
    pub access: AgentAccess,
    #[serde(default)]
    pub allowed_env: Vec<String>,
    #[serde(default)]
    pub watchdog: AgentWatchdogRuntimeConfig,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub startup_readiness: Option<AgentStartupReadiness>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AgentWatchdogRuntimeConfig {
    pub response_timeout_seconds: u64,
    pub cancel_timeout_seconds: u64,
    pub recovery_operation_timeout_seconds: u64,
}

impl Default for AgentWatchdogRuntimeConfig {
    fn default() -> Self {
        Self {
            response_timeout_seconds: 100,
            cancel_timeout_seconds: 10,
            recovery_operation_timeout_seconds: 30,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunnerLimitsConfig {
    pub max_steps_per_run: u32,
    pub max_visits_per_step: u32,
    pub max_retries_per_run: u32,
    pub max_retries_per_step: u32,
}

impl Default for RunnerLimitsConfig {
    fn default() -> Self {
        let limits = RunnerLimits::default();
        Self {
            max_steps_per_run: limits.max_steps_per_run,
            max_visits_per_step: limits.max_visits_per_step,
            max_retries_per_run: limits.max_retries_per_run,
            max_retries_per_step: limits.max_retries_per_step,
        }
    }
}

fn default_agent_backend() -> String {
    DEFAULT_BACKEND_KIND.to_string()
}

impl AgentRuntimeConfig {
    pub fn new(
        name: impl Into<String>,
        command: impl Into<String>,
        args: Vec<String>,
        model: Option<ModelInfo>,
    ) -> Self {
        Self {
            name: name.into(),
            command: command.into(),
            args,
            backend: default_agent_backend(),
            model,
            access: AgentAccess::default(),
            allowed_env: Vec::new(),
            watchdog: AgentWatchdogRuntimeConfig::default(),
            startup_readiness: None,
        }
    }

    /// Launch spec for this agent with the global env allow-list merged in.
    pub(crate) fn launch_spec(&self, global_allowed_env: &[String]) -> AgentLaunchSpec {
        let mut allowed_env = Vec::new();
        for name in global_allowed_env.iter().chain(&self.allowed_env) {
            if !allowed_env.contains(name) {
                allowed_env.push(name.clone());
            }
        }
        AgentLaunchSpec {
            agent: self.name.clone(),
            backend: self.backend.clone(),
            command: self.command.clone(),
            args: self.args.clone(),
            allowed_env,
            access: self.access.clone(),
            watchdog: cowboy_agent_client::AgentWatchdogOptions {
                response_timeout_seconds: self.watchdog.response_timeout_seconds,
                cancel_timeout_seconds: self.watchdog.cancel_timeout_seconds,
                recovery_operation_timeout_seconds: self
                    .watchdog
                    .recovery_operation_timeout_seconds,
            },
            startup_readiness: self.startup_readiness.clone(),
            model: self.model.clone(),
        }
    }
}

impl RuntimeConfig {
    pub fn new(
        cwd: PathBuf,
        state_dir: PathBuf,
        workflow_store: PathBuf,
        workflow_dirs: Vec<PathBuf>,
        allowed_env: Vec<String>,
        agents: Vec<AgentRuntimeConfig>,
        config_sets: BTreeMap<String, RunnerLimitsConfig>,
    ) -> Self {
        Self {
            cwd,
            state_dir,
            workflow_store,
            workflow_dirs,
            allowed_env,
            allowed_cmds: None,
            agents,
            config_sets,
        }
    }

    pub fn with_allowed_cmds(mut self, allowed_cmds: Option<Vec<String>>) -> Self {
        self.allowed_cmds = allowed_cmds;
        self
    }
}

impl From<RunnerLimitsConfig> for RunnerLimits {
    fn from(value: RunnerLimitsConfig) -> Self {
        Self {
            max_steps_per_run: value.max_steps_per_run,
            max_visits_per_step: value.max_visits_per_step,
            max_retries_per_run: value.max_retries_per_run,
            max_retries_per_step: value.max_retries_per_step,
        }
    }
}

/// Externally supplied backend sessions that a new run should load by role.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunStartOptions {
    role_session_ids: Vec<(String, String)>,
    fields: BTreeMap<String, String>,
}

impl RunStartOptions {
    pub fn with_role_session_ids(
        role_session_ids: impl IntoIterator<Item = (String, String)>,
    ) -> Self {
        Self {
            role_session_ids: role_session_ids.into_iter().collect(),
            fields: BTreeMap::new(),
        }
    }

    /// Trusted caller-supplied key/value fields exposed to every workflow
    /// step as `ctx.fields` for the lifetime of the run.
    pub fn with_fields(mut self, fields: impl IntoIterator<Item = (String, String)>) -> Self {
        self.fields = fields.into_iter().collect();
        self
    }
}

/// Maximum number of caller-supplied fields accepted for one run.
pub const MAX_RUN_FIELDS: usize = 128;
/// Maximum length of a caller-supplied field key.
pub const MAX_RUN_FIELD_KEY_CHARS: usize = 64;
/// Maximum length of a caller-supplied field value.
pub const MAX_RUN_FIELD_VALUE_CHARS: usize = 64 * 1024;

fn validate_run_fields(fields: &BTreeMap<String, String>) -> Result<()> {
    if fields.len() > MAX_RUN_FIELDS {
        return Err(WorkflowError::InvalidAction(format!(
            "at most {MAX_RUN_FIELDS} run fields are accepted"
        )));
    }

    for (key, value) in fields {
        if key.is_empty()
            || key.chars().count() > MAX_RUN_FIELD_KEY_CHARS
            || !key
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        {
            return Err(WorkflowError::InvalidAction(format!(
                "run field keys must be 1-{MAX_RUN_FIELD_KEY_CHARS} characters of [a-z0-9_]; got {key:?}"
            )));
        }

        if value.chars().count() > MAX_RUN_FIELD_VALUE_CHARS {
            return Err(WorkflowError::InvalidAction(format!(
                "run field {key:?} value exceeds {MAX_RUN_FIELD_VALUE_CHARS} characters"
            )));
        }
    }

    Ok(())
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunReport {
    pub run: Run,
    pub events: Vec<WorkflowEvent>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunSummaryLine {
    pub run_id: String,
    pub started_at: Option<DateTime<Utc>>,
    pub workflow_name: String,
    pub topic: Option<String>,
    pub status: RunStatus,
    pub status_detail: RunStatusDetail,
    pub current_step: String,
    pub head_step: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatusState {
    Running,
    WaitingForInput,
    Completed,
    Failed,
    Cancelled,
}

impl RunStatusState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::WaitingForInput => "waiting_for_input",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunStatusDetail {
    pub state: RunStatusState,
    pub reason: Option<String>,
    pub waiting_step: Option<String>,
    pub input_id: Option<String>,
    pub message: Option<String>,
    pub choices: Vec<Choice>,
}

impl RunStatusDetail {
    pub fn from_status(status: &RunStatus) -> Self {
        match status {
            RunStatus::Running => Self {
                state: RunStatusState::Running,
                reason: None,
                waiting_step: None,
                input_id: None,
                message: None,
                choices: Vec::new(),
            },
            RunStatus::WaitingForInput {
                step,
                input_id,
                message,
                choices,
                ..
            } => Self {
                state: RunStatusState::WaitingForInput,
                reason: None,
                waiting_step: Some(step.clone()),
                input_id: Some(input_id.clone()),
                message: Some(message.clone()),
                choices: choices.clone(),
            },
            RunStatus::Completed => Self {
                state: RunStatusState::Completed,
                reason: None,
                waiting_step: None,
                input_id: None,
                message: None,
                choices: Vec::new(),
            },
            RunStatus::Failed { reason } => Self {
                state: RunStatusState::Failed,
                reason: Some(reason.clone()),
                waiting_step: None,
                input_id: None,
                message: None,
                choices: Vec::new(),
            },
            RunStatus::Cancelled => Self {
                state: RunStatusState::Cancelled,
                reason: None,
                waiting_step: None,
                input_id: None,
                message: None,
                choices: Vec::new(),
            },
        }
    }
}

/// Durable result of attempting to send an on-the-fly prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UserPromptSubmission {
    Accepted(FollowUpPrompt),
    Rejected(UserPromptRejection),
}

/// Stable rejection reason used by the TUI to retain and explain a draft.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UserPromptRejection {
    Empty,
    MissingRun,
    TerminalRun,
    NoAgentWindow,
    StaleWindow,
    SealedWindow,
}

impl UserPromptRejection {
    pub fn message(self) -> &'static str {
        match self {
            Self::Empty => "prompt is empty",
            Self::MissingRun => "workflow run no longer exists",
            Self::TerminalRun => "workflow run is no longer running",
            Self::NoAgentWindow => "no agent is currently accepting prompts",
            Self::StaleWindow => {
                "the agent prompt window was replaced; wait for the current window"
            }
            Self::SealedWindow => "the agent already finalized this step",
        }
    }
}

/// Guided choices for manually resolving a run stopped on a failed step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolutionOptions {
    /// Run being resolved.
    pub run_id: String,
    /// Step the run is currently stopped on.
    pub failed_step: String,
    /// Failure reason recorded on the run, when the run is `Failed`.
    pub failure_reason: Option<String>,
    /// Statuses the failed step can be resolved to, with the info each needs.
    pub statuses: Vec<ResolutionStatus>,
}

/// One resolvable status for a failed step and the information it requires.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolutionStatus {
    /// Status the user can resolve the failed step to.
    pub status: String,
    /// Step the run routes to for this status, or `None` when the run completes.
    pub target_step: Option<String>,
    /// Output fields that must be provided to resolve with this status.
    pub required_fields: Vec<String>,
    /// Output fields that may optionally be provided.
    pub optional_fields: Vec<String>,
    /// Whether a human-readable body is expected/useful for this status.
    pub body_expected: bool,
}

#[derive(Clone)]
pub struct WorkflowRuntime {
    config: RuntimeConfig,
    store: SqliteWorkflowStore,
    store_wait_generation: watch::Sender<u64>,
    events: Arc<EventBus>,
    run_locks: RunExecutionLocks,
    selector: SelectorMode,
    dependencies: Arc<dyn RuntimeDependencies>,
    registry: BackendRegistry,
    prompt_turn_controls: PromptTurnControlRegistry,
    request_topic_generation_enabled: bool,
    #[cfg(feature = "test-support")]
    handoff_observer: Option<Arc<dyn PromptWindowHandoffObserver>>,
}

/// How far [`WorkflowRuntime`] drives a run in a single call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RunMode {
    /// Execute steps until the run blocks, fails, or completes.
    UntilBlocked,
    /// Execute exactly one workflow step, then return.
    SingleStep,
}
struct ActiveRunExecution {
    request_topic: Option<String>,
    events: Vec<WorkflowEvent>,
    active_clock: ActiveRunClock,
    run_guard: RunExecutionGuard,
}

#[derive(Debug, Clone)]
struct CatalogRunSpec {
    run_id: String,
    workflow_id: String,
    request: String,
    parent: Option<ParentRun>,
    start_options: RunStartOptions,
}

#[derive(Debug, Clone)]
struct RestartRunSpec {
    source_run_id: String,
    target_run_id: String,
    request: String,
    parent: Option<ParentRun>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PendingWorkflowBatch {
    parent_run_id: String,
    parent_step_id: String,
    parent_record_id: String,
    parent_previous_head: Option<String>,
    workflows: Vec<PendingWorkflowChild>,
    started_at: DateTime<Utc>,
    input: Option<PendingWorkflowInput>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PendingWorkflowChild {
    id: String,
    workflow: String,
    request: String,
    child_run_id: String,
    invocation_id: String,
    restart_source_run_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PendingWorkflowInput {
    branch_id: String,
    child_input_id: String,
    status: RunStatus,
    previous_head: Option<String>,
    steps_executed: u32,
}

impl PendingWorkflowBatch {
    fn action(&self) -> WorkflowAction {
        WorkflowAction {
            workflows: self
                .workflows
                .iter()
                .map(|child| WorkflowCall {
                    id: child.id.clone(),
                    workflow: child.workflow.clone(),
                    request: child.request.clone(),
                })
                .collect(),
        }
    }

    fn parent(&self, child: &PendingWorkflowChild) -> ParentRun {
        ParentRun {
            run_id: self.parent_run_id.clone(),
            step_id: self.parent_step_id.clone(),
            previous_head: self.parent_previous_head.clone(),
            invocation_id: child.invocation_id.clone(),
        }
    }
}

#[derive(Clone)]
struct WorkflowChildResumeHandler {
    runtime: WorkflowRuntime,
}

struct ActiveRunCancellationGuard {
    store: SqliteWorkflowStore,
    run_id: String,
    active_clock: ActiveRunClock,
    run_guard: Option<RunExecutionGuard>,
    armed: bool,
}

impl ActiveRunCancellationGuard {
    fn new(
        store: SqliteWorkflowStore,
        run_id: String,
        active_clock: ActiveRunClock,
        run_guard: Option<RunExecutionGuard>,
    ) -> Self {
        Self {
            store,
            run_id,
            active_clock,
            run_guard,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for ActiveRunCancellationGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }

        let store = self.store.clone();
        let run_id = self.run_id.clone();
        let active_clock = self.active_clock.clone();
        let run_guard = self.run_guard.take();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let _run_guard = run_guard;
                if let Err(err) = store.clear_agent_prompt_window(&run_id).await {
                    tracing::warn!(run_id = %run_id, error = %err, "failed to clear agent prompt window during cancellation");
                }
                match store.load_run(&run_id).await {
                    Ok(mut run) => {
                        if let Err(err) = active_clock.close(&store, &mut run).await {
                            tracing::warn!(run_id = %run_id, error = %err, "failed to close active run clock during cancellation");
                        }
                    }
                    Err(err) => {
                        tracing::warn!(run_id = %run_id, error = %err, "failed to load run during active clock cancellation cleanup");
                    }
                }
            });
        }
    }
}

/// Workflow selection strategy used by [`WorkflowRuntime`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SelectorMode {
    /// Ask the configured agent to choose a workflow from the catalog.
    Agent,
    /// Pick the first catalog workflow by id; used by tests with no live agent.
    Deterministic,
}

impl WorkflowRuntime {
    pub async fn new(config: RuntimeConfig) -> Result<Self> {
        Self::with_dependencies_and_registry(
            config,
            Arc::new(ProductionRuntimeDependencies),
            BackendRegistry::default(),
        )
        .await
    }

    #[cfg(test)]
    async fn with_dependencies(
        config: RuntimeConfig,
        dependencies: Arc<dyn RuntimeDependencies>,
    ) -> Result<Self> {
        Self::with_dependencies_and_registry(config, dependencies, BackendRegistry::default()).await
    }

    async fn with_dependencies_and_registry(
        config: RuntimeConfig,
        dependencies: Arc<dyn RuntimeDependencies>,
        registry: BackendRegistry,
    ) -> Result<Self> {
        let store = SqliteWorkflowStore::connect(&config.workflow_store)
            .await
            .map_err(WorkflowError::from)?;
        let (store_wait_generation, _) = watch::channel(0_u64);

        Ok(Self {
            run_locks: RunExecutionLocks::new(config.workflow_store.clone()),
            config,
            store,
            store_wait_generation,
            events: Arc::new(EventBus::default()),
            selector: SelectorMode::Agent,
            dependencies,
            registry,
            prompt_turn_controls: PromptTurnControlRegistry::default(),
            request_topic_generation_enabled: false,
            #[cfg(feature = "test-support")]
            handoff_observer: None,
        })
    }

    /// Use the deterministic (first-by-id) selector instead of the agent-backed
    /// one. Intended for tests that have no live agent backend.
    pub fn with_deterministic_selector(mut self) -> Self {
        self.selector = SelectorMode::Deterministic;
        self
    }

    /// Install the agent backend registry used for every agent connection.
    ///
    /// The composition root (TUI, CLI, test apps) decides which concrete
    /// backends exist; the runtime itself only routes launch specs through
    /// this registry.
    pub fn with_backend_registry(mut self, registry: BackendRegistry) -> Self {
        self.registry = registry;
        self
    }

    /// Enable LLM-generated request topics for an interactive title bar.
    ///
    /// Disabled by default so non-interactive callers never spend a separate
    /// agent turn on presentation-only metadata.
    pub fn with_request_topic_generation(mut self) -> Self {
        self.request_topic_generation_enabled = true;
        self
    }

    /// Interrupt database availability waits started by current runtime operations.
    pub fn cancel_store_waits(&self) {
        let generation = *self.store_wait_generation.borrow() + 1;
        self.store_wait_generation.send_replace(generation);
        tracing::debug!(generation, "cancelled pending workflow store waits");
    }

    /// Tear the runtime down deterministically within `timeout`.
    ///
    /// Cancels store waits, terminates every live agent process tree (agent
    /// descendants otherwise hold the transport's stdio pipes open and block
    /// process exit), then closes the SQLite pool last so no in-flight
    /// persistence is dropped. Bounded, idempotent, and never fails.
    pub async fn shutdown(&self, timeout: Duration) {
        self.cancel_store_waits();

        match tokio::time::timeout(timeout, self.registry.terminate_all_agents(timeout)).await {
            Ok(terminated) => {
                tracing::debug!(terminated, "runtime shutdown terminated agent processes");
            }
            Err(_) => {
                tracing::warn!(
                    timeout_ms = timeout.as_millis(),
                    "runtime shutdown timed out terminating agent processes"
                );
            }
        }

        if tokio::time::timeout(timeout, self.store.close())
            .await
            .is_err()
        {
            tracing::warn!(
                timeout_ms = timeout.as_millis(),
                "runtime shutdown timed out closing workflow store"
            );
        }

        tracing::debug!("workflow runtime shutdown complete");
    }

    #[cfg(all(test, feature = "test-support"))]
    fn with_handoff_observer(mut self, observer: Arc<dyn PromptWindowHandoffObserver>) -> Self {
        self.handoff_observer = Some(observer);
        self
    }

    pub fn events(&self) -> Arc<EventBus> {
        self.events.clone()
    }

    pub fn catalog(&self) -> Result<WorkflowCatalog> {
        let mut catalog = self
            .catalog_loader()
            .load_catalog()
            .map_err(|err| WorkflowError::InvalidAction(err.to_string()))?;
        // Descriptions for filesystem workflows are declared in Lua, so they are
        // only available after compiling the source. Compilation is non-fatal
        // here: an invalid workflow stays listed, just without a description.
        for source_ref in catalog.workflows.values_mut() {
            if source_ref.description.is_some() || source_ref.location.root.is_none() {
                continue;
            }
            if let Ok(compiled) = cowboy_workflow_lua::load(source_ref) {
                source_ref.description = compiled.definition.description;
            }
        }
        Ok(catalog)
    }

    pub async fn list_runs(&self, partial_run_id: Option<&str>) -> Result<Vec<RunSummaryLine>> {
        let store = self.store()?;
        let mut runs = Vec::new();
        for head in store.list_runs().await? {
            if partial_run_id.is_some_and(|partial| !head.run_id.contains(partial)) {
                continue;
            }

            let RunHead {
                run_id,
                workflow_hash: _,
                head_step,
                status,
                updated_at: _,
                summary,
            } = head;
            let status_detail = RunStatusDetail::from_status(&status);

            if let Some(summary) = summary {
                let started_at = match summary.created_at {
                    Some(created_at) => Some(created_at),
                    None => store.load_run(&run_id).await.ok().map(|run| run.created_at),
                };
                runs.push(RunSummaryLine {
                    run_id,
                    started_at,
                    workflow_name: summary.workflow_name,
                    topic: summary.request_topic,
                    status,
                    status_detail,
                    current_step: summary.current_step,
                    head_step,
                });
                continue;
            }

            if let Ok(run) = store.load_run(&run_id).await {
                let topic = self.summary_topic(&run);
                runs.push(RunSummaryLine {
                    run_id: run.id,
                    started_at: Some(run.created_at),
                    workflow_name: run.workflow.name,
                    topic,
                    status,
                    status_detail,
                    current_step: run.step.next,
                    head_step,
                });
            }
        }
        Ok(runs)
    }

    fn summary_topic(&self, run: &Run) -> Option<String> {
        run.request_topic.clone().or_else(|| {
            self.load_events(&run.id).ok().and_then(|events| {
                events.into_iter().find_map(|event| match event.kind {
                    WorkflowEventKind::RunStarted { request_topic, .. } => request_topic,
                    _ => None,
                })
            })
        })
    }

    pub async fn load_run(&self, run_id: &str) -> Result<Run> {
        Ok(self.store()?.load_run(run_id).await?)
    }

    /// Restart a completed or failed run from its exact durable workflow snapshot.
    pub async fn restart_run(
        &self,
        source_run_id: &str,
        request: impl Into<String>,
    ) -> Result<RunReport> {
        let target_run_id = format!("run-{}", Uuid::new_v4());
        self.execute_restart_run(
            RestartRunSpec {
                source_run_id: source_run_id.to_string(),
                target_run_id,
                request: request.into(),
                parent: None,
            },
            RunMode::UntilBlocked,
        )
        .await
    }

    pub fn cwd(&self) -> &Path {
        &self.config.cwd
    }

    pub async fn submit_user_prompt(
        &self,
        run_id: &str,
        window_id: &str,
        content: String,
    ) -> Result<UserPromptSubmission> {
        if content.trim().is_empty() {
            return Ok(UserPromptSubmission::Rejected(UserPromptRejection::Empty));
        }
        let outcome = self
            .store()?
            .append_user_prompt(run_id, window_id, content)
            .await?;
        Ok(match outcome {
            AppendUserPromptOutcome::Accepted(prompt) => {
                self.prompt_turn_controls
                    .publish(run_id, window_id, prompt.sequence);
                UserPromptSubmission::Accepted(prompt)
            }
            AppendUserPromptOutcome::MissingRun => {
                UserPromptSubmission::Rejected(UserPromptRejection::MissingRun)
            }
            AppendUserPromptOutcome::TerminalRun => {
                UserPromptSubmission::Rejected(UserPromptRejection::TerminalRun)
            }
            AppendUserPromptOutcome::NoWindow => {
                UserPromptSubmission::Rejected(UserPromptRejection::NoAgentWindow)
            }
            AppendUserPromptOutcome::StaleWindow => {
                UserPromptSubmission::Rejected(UserPromptRejection::StaleWindow)
            }
            AppendUserPromptOutcome::SealedWindow => {
                UserPromptSubmission::Rejected(UserPromptRejection::SealedWindow)
            }
        })
    }

    pub async fn start_run(&self, request: impl Into<String>) -> Result<RunReport> {
        self.start_run_with_options(request, RunStartOptions::default())
            .await
    }

    /// Start a new run with externally supplied sessions for workflow roles.
    pub async fn start_run_with_options(
        &self,
        request: impl Into<String>,
        options: RunStartOptions,
    ) -> Result<RunReport> {
        self.start_with(request, RunMode::UntilBlocked, options)
            .await
    }

    /// Start a new run for the requested catalog workflow id and execute until
    /// the run blocks, fails, suspends, or completes.
    pub async fn start_run_with_workflow(
        &self,
        workflow_id: impl Into<String>,
        request: impl Into<String>,
    ) -> Result<RunReport> {
        self.start_run_with_workflow_and_options(workflow_id, request, RunStartOptions::default())
            .await
    }

    /// Start a requested workflow with externally supplied sessions for roles.
    pub async fn start_run_with_workflow_and_options(
        &self,
        workflow_id: impl Into<String>,
        request: impl Into<String>,
        options: RunStartOptions,
    ) -> Result<RunReport> {
        self.start_with_workflow(workflow_id.into(), request, RunMode::UntilBlocked, options)
            .await
    }

    /// Start a new run and execute exactly one workflow step, leaving the run
    /// ready to be advanced with [`step_run`].
    pub async fn start_run_stepwise(&self, request: impl Into<String>) -> Result<RunReport> {
        self.start_run_stepwise_with_options(request, RunStartOptions::default())
            .await
    }

    /// Start one workflow step with externally supplied sessions for roles.
    pub async fn start_run_stepwise_with_options(
        &self,
        request: impl Into<String>,
        options: RunStartOptions,
    ) -> Result<RunReport> {
        self.start_with(request, RunMode::SingleStep, options).await
    }

    /// Start a new run for the requested catalog workflow id and execute exactly
    /// one workflow step, leaving the run ready to be advanced with [`step_run`].
    pub async fn start_run_with_workflow_stepwise(
        &self,
        workflow_id: impl Into<String>,
        request: impl Into<String>,
    ) -> Result<RunReport> {
        self.start_run_with_workflow_stepwise_and_options(
            workflow_id,
            request,
            RunStartOptions::default(),
        )
        .await
    }

    /// Start one requested workflow step with externally supplied role sessions.
    pub async fn start_run_with_workflow_stepwise_and_options(
        &self,
        workflow_id: impl Into<String>,
        request: impl Into<String>,
        options: RunStartOptions,
    ) -> Result<RunReport> {
        self.start_with_workflow(workflow_id.into(), request, RunMode::SingleStep, options)
            .await
    }

    async fn start_with(
        &self,
        request: impl Into<String>,
        mode: RunMode,
        options: RunStartOptions,
    ) -> Result<RunReport> {
        let request = request.into();
        tracing::info!(request_bytes = request.len(), mode = ?mode, "starting workflow run");
        let catalog = self.catalog()?;
        tracing::debug!(
            workflow_count = catalog.workflows.len(),
            "workflow catalog loaded"
        );
        let selection = self.select_workflow(&request, &catalog).await?;
        self.start_catalog_workflow(request, mode, &catalog, &selection.workflow_id, options)
            .await
    }

    async fn start_with_workflow(
        &self,
        workflow_id: String,
        request: impl Into<String>,
        mode: RunMode,
        options: RunStartOptions,
    ) -> Result<RunReport> {
        let request = request.into();
        tracing::info!(request_bytes = request.len(), workflow_id = %workflow_id, mode = ?mode, "starting requested workflow run");
        let catalog = self.catalog()?;
        tracing::debug!(
            workflow_count = catalog.workflows.len(),
            "workflow catalog loaded"
        );
        self.ensure_workflow_exists(&catalog, &workflow_id)?;
        self.start_catalog_workflow(request, mode, &catalog, &workflow_id, options)
            .await
    }

    fn ensure_workflow_exists(&self, catalog: &WorkflowCatalog, workflow_id: &str) -> Result<()> {
        if catalog.workflows.contains_key(workflow_id) {
            return Ok(());
        }

        let available = catalog
            .workflows
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join(", ");
        Err(WorkflowError::InvalidAction(format!(
            "unknown workflow id {workflow_id:?}; use a catalog id from /workflows or catalog listings; available workflow ids: {available}"
        )))
    }

    async fn start_catalog_workflow(
        &self,
        request: String,
        mode: RunMode,
        catalog: &WorkflowCatalog,
        workflow_id: &str,
        start_options: RunStartOptions,
    ) -> Result<RunReport> {
        self.execute_catalog_run(
            CatalogRunSpec {
                run_id: format!("run-{}", Uuid::new_v4()),
                workflow_id: workflow_id.to_string(),
                request,
                parent: None,
                start_options,
            },
            mode,
            catalog,
        )
        .await
    }

    fn role_sessions_for_start(
        &self,
        run_id: &str,
        definition: &WorkflowDefinition,
        options: &RunStartOptions,
        updated_at: DateTime<Utc>,
    ) -> Result<Vec<RoleSession>> {
        let mut roles = BTreeSet::new();
        let available_roles = definition
            .roles
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join(", ");
        let mut sessions = Vec::with_capacity(options.role_session_ids.len());
        for (role_id, session_id) in &options.role_session_ids {
            if role_id.trim().is_empty() || session_id.trim().is_empty() {
                return Err(WorkflowError::InvalidAction(
                    "provided role session ids must have non-empty roles and session ids"
                        .to_string(),
                ));
            }

            if !roles.insert(role_id) {
                return Err(WorkflowError::InvalidAction(format!(
                    "session id was provided more than once for role {role_id:?}"
                )));
            }

            if !definition.roles.contains_key(role_id) {
                return Err(WorkflowError::InvalidAction(format!(
                    "session id was provided for unknown role {role_id:?}; available roles: {available_roles}"
                )));
            }

            sessions.push(RoleSession {
                run_id: run_id.to_string(),
                role_id: role_id.clone(),
                // The executor treats this as a required external load and never
                // falls back to creating a replacement session.
                backend: PROVIDED_SESSION_BACKEND.to_string(),
                session_id: session_id.clone(),
                updated_at,
                role_instructions_sent: true,
                last_sent_input_sequence: None,
                delivered_task_contracts: BTreeMap::new(),
            });
        }

        Ok(sessions)
    }

    async fn execute_restart_run(&self, spec: RestartRunSpec, mode: RunMode) -> Result<RunReport> {
        let source_guard = self.run_locks.acquire_wait(&spec.source_run_id).await?;
        let store = self.store()?;
        let source = store.load_run(&spec.source_run_id).await?;
        let parent_branch_id = if let Some(lineage) = &spec.parent {
            let parent = store.load_run(&lineage.run_id).await?;
            let branch = parent.step.pending_workflow.as_ref().and_then(|action| {
                action.workflows.iter().find(|call| {
                    workflow_branch_invocation_id(
                        &parent.id,
                        &lineage.step_id,
                        lineage.previous_head.as_deref(),
                        &call.id,
                    )
                    .to_string()
                        == lineage.invocation_id
                        && call.workflow == source.workflow.name
                        && call.request == spec.request
                })
            });
            if parent.restart_source_run_id.as_deref()
                != source.parent.as_ref().map(|source| source.run_id.as_str())
                || parent.restart_source_run_id.is_none()
                || source.parent.as_ref().map(|source| &source.step_id) != Some(&lineage.step_id)
                || parent.step.next != lineage.step_id
                || parent.step.head != lineage.previous_head
                || spec.target_run_id != format!("run-{}", lineage.invocation_id)
                || branch.is_none()
            {
                return Err(WorkflowError::InvalidAction(
                    "nested restart has inconsistent parent lineage".to_string(),
                ));
            }
            let branch = branch.expect("validated restart branch");
            let source_lineage = source.parent.as_ref().expect("validated source parent");
            let invocation_id = workflow_branch_invocation_id(
                &source_lineage.run_id,
                &source_lineage.step_id,
                source_lineage.previous_head.as_deref(),
                &branch.id,
            )
            .to_string();
            if source_lineage.invocation_id != invocation_id
                || source.id != format!("run-{invocation_id}")
            {
                return Err(WorkflowError::InvalidAction(
                    "nested restart has inconsistent source branch identity".to_string(),
                ));
            }
            Some(branch.id.clone())
        } else {
            ensure_restartable(&source)?;
            None
        };

        let snapshot = store
            .load_workflow_source_snapshot(&source.workflow.hash)
            .await?;
        if snapshot.files != source.workflow.sources {
            return Err(WorkflowError::InvalidAction(format!(
                "run {:?} workflow snapshot does not match stored hash {:?}",
                source.id, source.workflow.hash
            )));
        }
        let mut definition = cowboy_workflow_lua::compile_snapshot(&snapshot)
            .map_err(|err| WorkflowError::InvalidAction(err.to_string()))?;
        definition.name = source.workflow.name.clone();
        definition.source_hash = source.workflow.hash.clone();

        let now = Utc::now();
        let inherited_sessions = self
            .inherited_role_sessions(&store, &source, &definition, &spec.target_run_id, now)
            .await?;
        let target = Run {
            id: spec.target_run_id.clone(),
            workflow: source.workflow.clone(),
            original_request: spec.request,
            fields: source.fields.clone(),
            request_topic: None,
            config_set: source.config_set.clone(),
            parent: spec.parent,
            restart_source_run_id: Some(source.id.clone()),
            status: RunStatus::Running,
            step: StepState {
                pending_workflow: None,
                pending_delay: None,
                next: definition.head.clone(),
                head: None,
                executed: 0,
                visits: BTreeMap::new(),
                retries_used: BTreeMap::new(),
            },
            retries_used: 0,
            active_duration_ms: 0,
            created_at: now,
            updated_at: now,
        };
        let outcome = store
            .create_restart(&RestartSeed {
                source_run_id: source.id.clone(),
                expected_source_workflow_hash: source.workflow.hash.clone(),
                parent_branch_id,
                target_run: target.clone(),
                inherited_sessions,
            })
            .await?;
        match outcome {
            RestartCreationOutcome::Created => {}
            RestartCreationOutcome::SourceNotTerminal(status) => {
                return Err(WorkflowError::InvalidAction(format!(
                    "run {:?} is {status:?}; only completed or failed runs can be restarted",
                    source.id
                )));
            }
            RestartCreationOutcome::SourceWorkflowHashChanged { actual } => {
                return Err(WorkflowError::InvalidAction(format!(
                    "run {:?} workflow hash changed while restart was being created (expected {:?}, found {:?})",
                    source.id, source.workflow.hash, actual
                )));
            }
            RestartCreationOutcome::TargetAlreadyExists => {
                return Err(WorkflowError::InvalidAction(format!(
                    "restart target run {:?} already exists",
                    target.id
                )));
            }
        }
        drop(source_guard);

        let target_guard = self.run_locks.acquire(&target.id)?;
        let active_clock = ActiveRunClock::open(&target);
        self.run_existing_with_events(
            target,
            definition,
            snapshot,
            mode,
            ActiveRunExecution {
                request_topic: None,
                events: Vec::new(),
                active_clock,
                run_guard: target_guard,
            },
        )
        .await
    }

    async fn inherited_role_sessions(
        &self,
        store: &SqliteWorkflowStore,
        source: &Run,
        definition: &WorkflowDefinition,
        target_run_id: &str,
        updated_at: DateTime<Utc>,
    ) -> Result<Vec<RoleSession>> {
        let mut sessions = Vec::new();
        for role_id in definition.roles.keys() {
            let Some(session) = store.load_role_session(&source.id, role_id).await? else {
                continue;
            };
            sessions.push(RoleSession {
                run_id: target_run_id.to_string(),
                role_id: role_id.clone(),
                backend: PROVIDED_SESSION_BACKEND.to_string(),
                session_id: session.session_id,
                updated_at,
                role_instructions_sent: session.role_instructions_sent,
                last_sent_input_sequence: None,
                delivered_task_contracts: session.delivered_task_contracts,
            });
        }
        Ok(sessions)
    }

    async fn execute_catalog_run(
        &self,
        spec: CatalogRunSpec,
        mode: RunMode,
        catalog: &WorkflowCatalog,
    ) -> Result<RunReport> {
        if let Ok(existing) = self.store.load_run(&spec.run_id).await {
            self.validate_catalog_run_match(&existing, &spec)?;
        }

        let run_guard = self.run_locks.acquire(&spec.run_id)?;
        match self.store.load_run(&spec.run_id).await {
            Ok(run) => {
                self.validate_catalog_run_match(&run, &spec)?;
                if !matches!(run.status, RunStatus::Running) {
                    return Ok(RunReport {
                        run,
                        events: Vec::new(),
                    });
                }
                self.execute_loaded_run(run, mode, run_guard, Vec::new())
                    .await
            }
            Err(cowboy_workflow_store::Error::RunNotFound(_)) => {
                let source_ref = catalog.workflows.get(&spec.workflow_id).ok_or_else(|| {
                    WorkflowError::InvalidAction("selected workflow missing".to_string())
                })?;
                let (definition, snapshot, workflow_hash) = self.compile_source(source_ref).await?;
                let config_set = self.resolve_config_set(&definition)?;
                tracing::debug!(
                    workflow_id = %spec.workflow_id,
                    workflow_hash = %workflow_hash,
                    "workflow source compiled"
                );
                let now = Utc::now();
                validate_run_fields(&spec.start_options.fields)?;
                let provided_sessions = self.role_sessions_for_start(
                    &spec.run_id,
                    &definition,
                    &spec.start_options,
                    now,
                )?;
                let mut run = Run {
                    id: spec.run_id,
                    workflow: WorkflowSnapshot {
                        name: definition.name.clone(),
                        api_version: 1,
                        hash: workflow_hash,
                        sources: snapshot.files.clone(),
                    },
                    original_request: spec.request,
                    fields: spec.start_options.fields.clone(),
                    request_topic: None,
                    config_set,
                    parent: spec.parent,
                    restart_source_run_id: None,
                    status: RunStatus::Running,
                    step: StepState {
                        pending_workflow: None,
                        pending_delay: None,
                        next: definition.head.clone(),
                        head: None,
                        executed: 0,
                        visits: BTreeMap::new(),
                        retries_used: BTreeMap::new(),
                    },
                    retries_used: 0,
                    active_duration_ms: 0,
                    created_at: now,
                    updated_at: now,
                };
                let store = self.store_for_run(&run.id)?;
                store.save_run(&run).await?;
                for session in provided_sessions {
                    store.save_role_session(session).await?;
                }
                let active_clock = ActiveRunClock::open(&run);
                tracing::info!(run_id = %run.id, workflow = %run.workflow.name, "created workflow run");
                let request_topic = self.generate_request_topic(&run.original_request).await;
                if let Some(topic) = &request_topic {
                    run.request_topic = Some(topic.clone());
                    run.updated_at = Utc::now();
                    store.save_run(&run).await?;
                }

                self.run_existing_with_events(
                    run,
                    definition,
                    snapshot,
                    mode,
                    ActiveRunExecution {
                        request_topic,
                        events: Vec::new(),
                        active_clock,
                        run_guard,
                    },
                )
                .await
            }
            Err(err) => Err(WorkflowError::from(err)),
        }
    }

    fn validate_catalog_run_match(&self, run: &Run, spec: &CatalogRunSpec) -> Result<()> {
        if run.workflow.name != spec.workflow_id
            || run.original_request != spec.request
            || run.parent != spec.parent
        {
            return Err(WorkflowError::InvalidAction(format!(
                "existing child run {:?} does not match workflow invocation (workflow/request/lineage mismatch)",
                spec.run_id
            )));
        }
        Ok(())
    }

    async fn execute_loaded_run(
        &self,
        run: Run,
        mode: RunMode,
        run_guard: RunExecutionGuard,
        events: Vec<WorkflowEvent>,
    ) -> Result<RunReport> {
        let active_clock = ActiveRunClock::open(&run);
        let snapshot = snapshot_from_run(&run);
        let mut definition = cowboy_workflow_lua::compile_snapshot(&snapshot)
            .map_err(|err| WorkflowError::InvalidAction(err.to_string()))?;
        definition.name = run.workflow.name.clone();
        definition.source_hash = run.workflow.hash.clone();
        let request_topic = run.request_topic.clone();
        self.run_existing_with_events(
            run,
            definition,
            snapshot,
            mode,
            ActiveRunExecution {
                request_topic,
                events,
                active_clock,
                run_guard,
            },
        )
        .await
    }

    async fn run_workflow_action(
        &self,
        action: WorkflowAction,
        context: ExecutionContext,
    ) -> Result<ActionResult> {
        action.validate()?;
        let mut workflows = Vec::with_capacity(action.workflows.len());
        for call in &action.workflows {
            let invocation_id = workflow_branch_invocation_id(
                &context.run_id,
                &context.step_id,
                context.prev.as_deref(),
                &call.id,
            )
            .to_string();
            let child_run_id = format!("run-{invocation_id}");
            let restart_source_run_id = match self.store.load_run(&child_run_id).await {
                Ok(child) => child.restart_source_run_id,
                Err(cowboy_workflow_store::Error::RunNotFound(_)) => self
                    .matching_restart_source_child(&context, call)
                    .await?
                    .map(|child| child.id),
                Err(err) => return Err(err.into()),
            };
            workflows.push(PendingWorkflowChild {
                id: call.id.clone(),
                workflow: call.workflow.clone(),
                request: call.request.clone(),
                child_run_id,
                invocation_id,
                restart_source_run_id,
            });
        }
        let pending = PendingWorkflowBatch {
            parent_run_id: context.run_id,
            parent_step_id: context.step_id,
            parent_record_id: context.step_record_id,
            parent_previous_head: context.prev,
            workflows,
            started_at: Utc::now(),
            input: None,
        };
        self.validate_workflow_batch(&pending).await?;
        let children = self.drive_workflow_batch(&pending, None).await?;
        self.workflow_action_result(&pending, &children).await
    }

    async fn validate_workflow_batch(&self, pending: &PendingWorkflowBatch) -> Result<()> {
        let action = pending.action();
        action.validate()?;
        let parent = self.store.load_run(&pending.parent_run_id).await?;
        if parent.step.next != pending.parent_step_id
            || parent.step.head != pending.parent_previous_head
            || parent
                .step
                .pending_workflow
                .as_ref()
                .is_some_and(|cached| cached != &action)
        {
            return Err(WorkflowError::InvalidAction(
                "workflow batch does not match the retained parent step".to_string(),
            ));
        }
        let mut catalog = None;
        for child in &pending.workflows {
            let expected = workflow_branch_invocation_id(
                &pending.parent_run_id,
                &pending.parent_step_id,
                pending.parent_previous_head.as_deref(),
                &child.id,
            )
            .to_string();
            if child.invocation_id != expected || child.child_run_id != format!("run-{expected}") {
                return Err(WorkflowError::InvalidAction(format!(
                    "workflow branch {:?} has inconsistent invocation identity",
                    child.id
                )));
            }
            self.validate_workflow_call_cycle(&pending.parent_run_id, &child.workflow)
                .await?;
            let spec = CatalogRunSpec {
                run_id: child.child_run_id.clone(),
                workflow_id: child.workflow.clone(),
                request: child.request.clone(),
                parent: Some(pending.parent(child)),
                start_options: RunStartOptions::default(),
            };
            match self.store.load_run(&child.child_run_id).await {
                Ok(run) => {
                    self.validate_catalog_run_match(&run, &spec)?;
                    if run.restart_source_run_id != child.restart_source_run_id {
                        return Err(WorkflowError::InvalidAction(format!(
                            "workflow branch {:?} has inconsistent restart lineage",
                            child.id
                        )));
                    }
                }
                Err(cowboy_workflow_store::Error::RunNotFound(_)) => {
                    if let Some(source_id) = &child.restart_source_run_id {
                        let source = self
                            .matching_restart_source_child_at(
                                &parent,
                                &pending.parent_step_id,
                                parent
                                    .step
                                    .visits
                                    .get(&pending.parent_step_id)
                                    .copied()
                                    .unwrap_or(0),
                                &WorkflowCall {
                                    id: child.id.clone(),
                                    workflow: child.workflow.clone(),
                                    request: child.request.clone(),
                                },
                            )
                            .await?;
                        if source.as_ref().map(|source| &source.id) != Some(source_id) {
                            return Err(WorkflowError::InvalidAction(format!(
                                "workflow branch {:?} has inconsistent restart source",
                                child.id
                            )));
                        }
                    } else {
                        if catalog.is_none() {
                            catalog = Some(self.catalog()?);
                        }
                        self.ensure_workflow_exists(
                            catalog.as_ref().expect("catalog loaded"),
                            &child.workflow,
                        )?;
                    }
                }
                Err(err) => return Err(err.into()),
            }
        }
        Ok(())
    }

    async fn drive_workflow_batch(
        &self,
        pending: &PendingWorkflowBatch,
        input: Option<&str>,
    ) -> Result<Vec<Run>> {
        type ChildFuture<'a> = Pin<Box<dyn Future<Output = (usize, Result<Run>)> + Send + 'a>>;
        let mut active: Vec<ChildFuture<'_>> = pending
            .workflows
            .iter()
            .enumerate()
            .map(|(index, child)| {
                let answer = pending
                    .input
                    .as_ref()
                    .filter(|waiting| waiting.branch_id == child.id)
                    .zip(input);
                Box::pin(async move {
                    (
                        index,
                        self.execute_workflow_child(pending, child, answer).await,
                    )
                }) as ChildFuture<'_>
            })
            .collect();
        let mut children = vec![None; pending.workflows.len()];
        let mut error = None;
        while !active.is_empty() {
            let (index, result) = poll_fn(|cx| {
                for index in 0..active.len() {
                    if let Poll::Ready(result) = active[index].as_mut().poll(cx) {
                        drop(active.swap_remove(index));
                        return Poll::Ready(result);
                    }
                }
                Poll::Pending
            })
            .await;
            match result {
                Ok(child) => children[index] = Some(child),
                Err(err) => {
                    if error.is_none() {
                        error = Some(err);
                    }
                }
            }
        }
        if let Some(err) = error {
            return Err(err);
        }
        children
            .into_iter()
            .map(|child| {
                child.ok_or_else(|| {
                    WorkflowError::InvalidAction("workflow branch did not settle".to_string())
                })
            })
            .collect()
    }

    async fn execute_workflow_child(
        &self,
        pending: &PendingWorkflowBatch,
        child: &PendingWorkflowChild,
        input: Option<(&PendingWorkflowInput, &str)>,
    ) -> Result<Run> {
        self.emit_child_progress(pending, child, "started/reconciled");
        let result = if let Some((waiting, answer)) = input {
            self.provide_input_run_with_expected(
                &child.child_run_id,
                &waiting.child_input_id,
                answer,
                Some(waiting),
            )
            .await
        } else {
            match self.store.load_run(&child.child_run_id).await {
                Ok(_) => {
                    let guard = self.run_locks.acquire_wait(&child.child_run_id).await?;
                    let existing = self.store.load_run(&child.child_run_id).await?;
                    let spec = CatalogRunSpec {
                        run_id: child.child_run_id.clone(),
                        workflow_id: child.workflow.clone(),
                        request: child.request.clone(),
                        parent: Some(pending.parent(child)),
                        start_options: RunStartOptions::default(),
                    };
                    self.validate_catalog_run_match(&existing, &spec)?;
                    if matches!(existing.status, RunStatus::Running) {
                        self.execute_loaded_run(existing, RunMode::UntilBlocked, guard, Vec::new())
                            .await
                    } else {
                        Ok(RunReport {
                            run: existing,
                            events: Vec::new(),
                        })
                    }
                }
                Err(cowboy_workflow_store::Error::RunNotFound(_)) => {
                    if let Some(source_id) = &child.restart_source_run_id {
                        self.execute_restart_run(
                            RestartRunSpec {
                                source_run_id: source_id.clone(),
                                target_run_id: child.child_run_id.clone(),
                                request: child.request.clone(),
                                parent: Some(pending.parent(child)),
                            },
                            RunMode::UntilBlocked,
                        )
                        .await
                    } else {
                        let catalog = self.catalog()?;
                        self.execute_catalog_run(
                            CatalogRunSpec {
                                run_id: child.child_run_id.clone(),
                                workflow_id: child.workflow.clone(),
                                request: child.request.clone(),
                                parent: Some(pending.parent(child)),
                                start_options: RunStartOptions::default(),
                            },
                            RunMode::UntilBlocked,
                            &catalog,
                        )
                        .await
                    }
                }
                Err(err) => return Err(err.into()),
            }
        };
        let run = match result {
            Ok(report) => report.run,
            Err(err @ WorkflowError::RetryExhausted(_)) => {
                let guard = self.run_locks.acquire_wait(&child.child_run_id).await?;
                let run = self.store.load_run(&child.child_run_id).await?;
                self.validate_catalog_run_match(
                    &run,
                    &CatalogRunSpec {
                        run_id: child.child_run_id.clone(),
                        workflow_id: child.workflow.clone(),
                        request: child.request.clone(),
                        parent: Some(pending.parent(child)),
                        start_options: RunStartOptions::default(),
                    },
                )?;
                if !matches!(&run.status, RunStatus::Failed { reason } if reason == &err.to_string())
                {
                    return Err(err);
                }
                drop(guard);
                run
            }
            Err(err) => return Err(err),
        };
        self.emit_child_progress(pending, child, run_status_kind(&run.status));
        Ok(run)
    }

    async fn matching_restart_source_child(
        &self,
        context: &ExecutionContext,
        call: &WorkflowCall,
    ) -> Result<Option<Run>> {
        let parent = self.store.load_run(&context.run_id).await?;
        self.matching_restart_source_child_at(&parent, &context.step_id, context.step_visit, call)
            .await
    }

    async fn matching_restart_source_child_at(
        &self,
        parent: &Run,
        step_id: &str,
        step_visit: u32,
        call: &WorkflowCall,
    ) -> Result<Option<Run>> {
        let store = self.store()?;
        let Some(source_parent_id) = parent.restart_source_run_id.as_deref() else {
            return Ok(None);
        };
        let source_parent = store.load_run(source_parent_id).await?;
        let records = self
            .chronological_step_records(&store, &source_parent)
            .await?;
        let completed = records
            .iter()
            .filter(|record| record.step == step_id)
            .collect::<Vec<_>>();
        let (manifest, previous_head, pending_source) = if let Some(record) = step_visit
            .checked_sub(1)
            .and_then(|visit| completed.get(visit as usize))
        {
            if record.action != "workflow" {
                return Ok(None);
            }
            (
                record.input.context["workflows"].clone(),
                record.prev.clone(),
                false,
            )
        } else {
            let Some(action) = source_parent.step.pending_workflow.as_ref() else {
                return Ok(None);
            };
            if source_parent.step.next != step_id
                || step_visit == 0
                || source_parent.step.visits.get(step_id) != Some(&step_visit)
                || completed.len() + 1 != step_visit as usize
            {
                return Ok(None);
            }
            action.validate()?;
            let manifest = action
                .workflows
                .iter()
                .map(|branch| {
                    let invocation_id = workflow_branch_invocation_id(
                        &source_parent.id,
                        step_id,
                        source_parent.step.head.as_deref(),
                        &branch.id,
                    )
                    .to_string();
                    serde_json::json!({
                        "id": branch.id,
                        "workflow": branch.workflow,
                        "request": branch.request,
                        "child_run_id": format!("run-{invocation_id}"),
                        "invocation_id": invocation_id,
                    })
                })
                .collect::<Vec<_>>();
            (
                Value::Array(manifest),
                source_parent.step.head.clone(),
                true,
            )
        };
        let workflows = manifest.as_array().ok_or_else(|| {
            WorkflowError::InvalidAction(format!(
                "source run {:?} is missing its branch manifest",
                source_parent.id
            ))
        })?;
        let mut matches = workflows
            .iter()
            .filter(|entry| entry["id"].as_str() == Some(&call.id));
        let Some(entry) = matches.next() else {
            return Ok(None);
        };
        if matches.next().is_some() {
            return Err(WorkflowError::InvalidAction(format!(
                "source run {:?} has duplicate branch {:?}",
                source_parent.id, call.id
            )));
        }
        if entry["workflow"].as_str() != Some(&call.workflow) {
            return Ok(None);
        }
        let expected_invocation = workflow_branch_invocation_id(
            &source_parent.id,
            step_id,
            previous_head.as_deref(),
            &call.id,
        )
        .to_string();
        let expected_child_id = format!("run-{expected_invocation}");
        if entry["invocation_id"].as_str() != Some(&expected_invocation)
            || entry["child_run_id"].as_str() != Some(&expected_child_id)
        {
            return Err(WorkflowError::InvalidAction(format!(
                "source run {:?} branch {:?} has inconsistent invocation lineage",
                source_parent.id, call.id
            )));
        }
        let child = match store.load_run(&expected_child_id).await {
            Ok(child) => child,
            Err(cowboy_workflow_store::Error::RunNotFound(_)) if pending_source => return Ok(None),
            Err(err) => return Err(err.into()),
        };
        let expected_parent = ParentRun {
            run_id: source_parent.id,
            step_id: step_id.to_string(),
            previous_head,
            invocation_id: expected_invocation,
        };
        if child.parent.as_ref() != Some(&expected_parent)
            || child.workflow.name != call.workflow
            || entry["request"].as_str() != Some(&child.original_request)
        {
            return Err(WorkflowError::InvalidAction(format!(
                "source child run {:?} has inconsistent branch lineage",
                child.id
            )));
        }
        Ok(Some(child))
    }

    async fn chronological_step_records(
        &self,
        store: &SqliteWorkflowStore,
        run: &Run,
    ) -> Result<Vec<StepRecord>> {
        let mut records = Vec::new();
        let mut cursor = run.step.head.clone();
        let mut seen = BTreeSet::new();
        while let Some(hash) = cursor {
            if !seen.insert(hash.clone()) {
                return Err(WorkflowError::InvalidAction(format!(
                    "run {:?} step-record history contains a cycle",
                    run.id
                )));
            }
            let record = store.load_step_record(&hash).await?;
            cursor = record.prev.clone();
            records.push(record);
        }
        records.reverse();
        Ok(records)
    }

    async fn resume_workflow_child(
        &self,
        callback: &ResumeCallback,
        input: ResumeInput,
    ) -> Result<ActionResult> {
        if callback.kind() != WORKFLOW_CHILD_CALLBACK_KIND {
            return Err(WorkflowError::InvalidAction(format!(
                "resume callback kind {:?} is not supported by workflow actions",
                callback.kind()
            )));
        }
        let pending: PendingWorkflowBatch = serde_json::from_value(callback.payload().clone())
            .map_err(|err| {
                WorkflowError::InvalidAction(format!(
                    "invalid workflow-batch resume callback payload: {err}"
                ))
            })?;
        let waiting = pending.input.as_ref().ok_or_else(|| {
            WorkflowError::InvalidAction(
                "workflow-batch callback has no selected input".to_string(),
            )
        })?;
        let branch = pending
            .workflows
            .iter()
            .find(|child| child.id == waiting.branch_id)
            .ok_or_else(|| {
                WorkflowError::InvalidAction(
                    "workflow-batch callback selects an unknown branch".to_string(),
                )
            })?;
        if input.step != pending.parent_step_id
            || input.input_id != workflow_branch_input_id(branch, waiting)
            || !matches!(&waiting.status, RunStatus::WaitingForInput { input_id, .. }
                if input_id == &waiting.child_input_id)
        {
            return Err(WorkflowError::InvalidAction(
                "workflow-batch callback does not match the selected parent input".to_string(),
            ));
        }
        self.validate_workflow_batch(&pending).await?;
        let children = self
            .drive_workflow_batch(&pending, Some(&input.input))
            .await?;
        self.workflow_action_result(&pending, &children).await
    }

    async fn workflow_action_result(
        &self,
        pending: &PendingWorkflowBatch,
        children: &[Run],
    ) -> Result<ActionResult> {
        for (branch, child) in pending.workflows.iter().zip(children) {
            if let RunStatus::WaitingForInput {
                input_id,
                message,
                choices,
                ..
            } = &child.status
            {
                let waiting = PendingWorkflowInput {
                    branch_id: branch.id.clone(),
                    child_input_id: input_id.clone(),
                    status: child.status.clone(),
                    previous_head: child.step.head.clone(),
                    steps_executed: child.step.executed,
                };
                let parent_input_id = workflow_branch_input_id(branch, &waiting);
                let mut callback = pending.clone();
                callback.input = Some(waiting);
                let resume_callback = ResumeCallback::new(
                    WORKFLOW_CHILD_CALLBACK_KIND,
                    serde_json::to_value(callback).map_err(|err| {
                        WorkflowError::InvalidAction(format!(
                            "failed to serialize workflow-batch callback: {err}"
                        ))
                    })?,
                )?;
                return Ok(ActionResult::blocked(RunStatus::WaitingForInput {
                    step: pending.parent_step_id.clone(),
                    input_id: parent_input_id,
                    message: message.clone(),
                    choices: choices.clone(),
                    resume_callback,
                }));
            }
        }
        let mut results = serde_json::Map::new();
        let mut failed = false;
        let mut cancelled = false;
        for (branch, child) in pending.workflows.iter().zip(children) {
            let output = match &child.status {
                RunStatus::Completed => {
                    let head = child.step.head.as_ref().ok_or_else(|| {
                        WorkflowError::InvalidAction(format!(
                            "completed child run {:?} has no terminal step record",
                            child.id
                        ))
                    })?;
                    self.store_for_run(&child.id)?
                        .load_step_record(head)
                        .await?
                        .output
                        .ok_or_else(|| {
                            WorkflowError::InvalidAction(format!(
                                "completed child run {:?} terminal record has no output",
                                child.id
                            ))
                        })?
                }
                RunStatus::Failed { reason } => {
                    failed = true;
                    let fields = serde_json::json!({ "child_run_id": child.id, "reason": reason });
                    StepOutput {
                        status: "failed".to_string(),
                        fields: fields.clone(),
                        body: reason.clone(),
                        raw: fields,
                    }
                }
                RunStatus::Cancelled => {
                    cancelled = true;
                    let fields = serde_json::json!({ "child_run_id": child.id });
                    StepOutput {
                        status: "cancelled".to_string(),
                        fields: fields.clone(),
                        body: String::new(),
                        raw: fields,
                    }
                }
                RunStatus::Running | RunStatus::WaitingForInput { .. } => {
                    return Err(WorkflowError::InvalidAction(format!(
                        "child workflow {:?} did not settle",
                        child.id
                    )));
                }
            };
            results.insert(
                branch.id.clone(),
                serde_json::json!({
                    "child_run_id": child.id,
                    "state": run_status_kind(&child.status),
                    "output": output,
                }),
            );
        }
        let status = if failed {
            "failed"
        } else if cancelled {
            "cancelled"
        } else {
            "completed"
        };
        let fields = serde_json::json!({ "results": results });
        self.finish_workflow_action(
            pending,
            StepOutput {
                status: status.to_string(),
                fields: fields.clone(),
                body: String::new(),
                raw: fields,
            },
        )
    }

    fn finish_workflow_action(
        &self,
        pending: &PendingWorkflowBatch,
        output: StepOutput,
    ) -> Result<ActionResult> {
        let completed_at = Utc::now();
        Ok(ActionResult::completed(StepRecord {
            id: pending.parent_record_id.clone(),
            prev: pending.parent_previous_head.clone(),
            step: pending.parent_step_id.clone(),
            action: "workflow".to_string(),
            input: StepInput {
                prompt: None,
                context: serde_json::json!({
                    "workflows": pending.workflows,
                }),
            },
            output: Some(output),
            detail: StepDetail {
                backend: Some("workflow".to_string()),
                session_id: None,
                duration_ms: (completed_at - pending.started_at)
                    .num_milliseconds()
                    .max(0) as u64,
                turn_count: 0,
                usage: None,
            },
            started_at: pending.started_at,
            completed_at: Some(completed_at),
        }))
    }

    fn emit_child_progress(
        &self,
        pending: &PendingWorkflowBatch,
        child: &PendingWorkflowChild,
        state: &str,
    ) {
        self.events.emit(WorkflowEvent::new(
            pending.parent_run_id.clone(),
            WorkflowEventKind::StepProgress {
                step_id: pending.parent_step_id.clone(),
                message: format!(
                    "workflow branch {}: child {} ({}) {}",
                    child.id, child.child_run_id, child.workflow, state
                ),
            },
        ));
    }

    async fn validate_workflow_call_cycle(
        &self,
        parent_run_id: &str,
        target_workflow: &str,
    ) -> Result<()> {
        let store = self.store()?;
        let mut chain = Vec::new();
        let mut cursor = Some(parent_run_id.to_string());
        let mut seen = std::collections::BTreeSet::new();
        while let Some(run_id) = cursor {
            if !seen.insert(run_id.clone()) {
                return Err(WorkflowError::InvalidAction(format!(
                    "invalid workflow lineage cycle while checking run {parent_run_id:?}"
                )));
            }
            let run = store.load_run(&run_id).await?;
            chain.push(run.workflow.name.clone());
            cursor = run.parent.map(|parent| parent.run_id);
        }
        chain.reverse();
        if chain.iter().any(|workflow| workflow == target_workflow) {
            chain.push(target_workflow.to_string());
            return Err(WorkflowError::InvalidAction(format!(
                "workflow call cycle rejected: {}",
                chain.join(" -> ")
            )));
        }
        Ok(())
    }

    fn resume_router(&self) -> ResumeRouter {
        let mut registry = ResumeCallbackRegistry::default();
        registry
            .register(
                WORKFLOW_CHILD_CALLBACK_KIND,
                WorkflowChildResumeHandler {
                    runtime: self.clone(),
                },
            )
            .expect("workflow-child callback kind is static and valid");
        ResumeRouter::new(registry)
    }

    /// Resolve the config-set **name** a workflow selects, validating it against
    /// live config before a run is persisted. An unknown/misspelled name is a
    /// hard error at start (only the durable pointer is stored; limits are
    /// resolved live afterward).
    fn resolve_config_set(&self, definition: &WorkflowDefinition) -> Result<ConfigSetRef> {
        let name = definition
            .config_set
            .as_deref()
            .unwrap_or(DEFAULT_CONFIG_SET_NAME);
        if !self.config.config_sets.contains_key(name) {
            let available = self
                .config
                .config_sets
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>()
                .join(", ");
            return Err(WorkflowError::InvalidAction(format!(
                "workflow {:?} requested unknown config set {name:?}; available config sets: {available}",
                definition.name
            )));
        }

        Ok(ConfigSetRef {
            name: name.to_string(),
        })
    }

    /// Resolve effective runner limits for an existing run from current process
    /// configuration. Infallible by construction so it can run at any point in a
    /// lifecycle path without stranding a durable mutation: three exhaustive
    /// branches cover every case and none index `config_sets`.
    fn resolve_limits(&self, name: &str) -> ResolvedRuntimePolicy {
        if let Some(config_set) = self.config.config_sets.get(name).copied() {
            return ResolvedRuntimePolicy {
                name: name.to_string(),
                limits: config_set.into(),
            };
        }

        if let Some(config_set) = self
            .config
            .config_sets
            .get(DEFAULT_CONFIG_SET_NAME)
            .copied()
        {
            tracing::warn!(
                requested = %name,
                "config set missing from current config; falling back to default config set"
            );
            return ResolvedRuntimePolicy {
                name: DEFAULT_CONFIG_SET_NAME.to_string(),
                limits: config_set.into(),
            };
        }

        tracing::warn!(
            requested = %name,
            "config set and default config set both missing from current config; falling back to built-in default limits"
        );
        ResolvedRuntimePolicy {
            name: DEFAULT_CONFIG_SET_NAME.to_string(),
            limits: RunnerLimits::default(),
        }
    }

    async fn select_workflow(
        &self,
        request: &str,
        catalog: &WorkflowCatalog,
    ) -> Result<cowboy_workflow_core::WorkflowSelection> {
        tracing::debug!(selector = ?self.selector, request_bytes = request.len(), "selecting workflow");
        match self.selector {
            SelectorMode::Deterministic => {
                DeterministicSelector::new().select(request, catalog).await
            }
            SelectorMode::Agent => {
                let resolver = AgentResolver::new(self.config.agents.clone())?;
                let agent = resolver.resolve_default()?;
                let resolved = self
                    .registry
                    .connect(&agent.launch_spec(&self.config.allowed_env))
                    .await
                    .map_err(|err| WorkflowError::InvalidAction(err.to_string()))?;
                let selector = crate::AgentWorkflowSelector::new(
                    resolved.client,
                    self.config.cwd.to_string_lossy().to_string(),
                    resolved.model,
                );
                selector.select(request, catalog).await
            }
        }
    }

    async fn generate_request_topic(&self, request: &str) -> Option<String> {
        if !self.request_topic_generation_enabled {
            return None;
        }

        self.dependencies
            .generate_request_topic(&self.config, &self.registry, self.selector, request)
            .await
    }

    pub async fn resume_run(&self, run_id: &str) -> Result<RunReport> {
        self.resume_with(run_id, RunMode::UntilBlocked).await
    }

    /// Execute exactly one workflow step for an existing run, then return. The
    /// run may remain `Running`, advanced to its next step.
    pub async fn step_run(&self, run_id: &str) -> Result<RunReport> {
        self.resume_with(run_id, RunMode::SingleStep).await
    }

    async fn resume_with(&self, run_id: &str, mode: RunMode) -> Result<RunReport> {
        tracing::debug!(run_id, mode = ?mode, "resuming workflow run");
        let run_guard = match mode {
            RunMode::UntilBlocked => self.run_locks.acquire_wait(run_id).await?,
            RunMode::SingleStep => self.run_locks.acquire(run_id)?,
        };
        let store = self.store_for_run(run_id)?;
        let mut run = store.load_run(run_id).await?;
        tracing::debug!(
            run_id = %run.id,
            status = %run_status_kind(&run.status),
            current_step = %run.step.next,
            steps_executed = run.step.executed,
            "loaded workflow run"
        );
        match run.status {
            RunStatus::Running => {}
            RunStatus::Failed { .. } | RunStatus::WaitingForInput { .. } => {
                // Every non-terminal run retains its current step and must be
                // re-executed on resume; only Completed and Cancelled runs are
                // non-resumable no-ops. A Failed run gave up after exhausting its
                // recoverable retry budget, and a WaitingForInput run is blocked
                // on its retained wait_for_input step. Flip the status back to Running
                // and persist it so the retained current step is re-executed
                // through the normal execution path; the runner persists the
                // resulting terminal status. Re-executing an wait_for_input step mints
                // a fresh record id and overwrites the prior WaitingForInput
                // status, so the durable pending resume callback is safely
                // replaced rather than duplicated or orphaned.
                tracing::debug!(
                    run_id = %run.id,
                    status = %run_status_kind(&run.status),
                    current_step = %run.step.next,
                    "resuming non-terminal run; re-executing the retained current step"
                );
                apply_run_status(&store, &mut run, RunStatus::Running).await?;
            }
            RunStatus::Completed | RunStatus::Cancelled => {
                tracing::debug!(run_id = %run.id, status = %run_status_kind(&run.status), "workflow run is not resumable; returning without execution");
                return Ok(RunReport {
                    run,
                    events: Vec::new(),
                });
            }
        }
        self.execute_loaded_run(run, mode, run_guard, Vec::new())
            .await
    }

    pub async fn provide_input_run(
        &self,
        run_id: &str,
        input_id: &str,
        input: &str,
    ) -> Result<RunReport> {
        self.provide_input_run_with_expected(run_id, input_id, input, None)
            .await
    }

    async fn provide_input_run_with_expected(
        &self,
        run_id: &str,
        input_id: &str,
        input: &str,
        expected: Option<&PendingWorkflowInput>,
    ) -> Result<RunReport> {
        tracing::info!(
            run_id,
            input_id,
            input_chars = input.chars().count(),
            "providing workflow input"
        );
        let run_guard = self.run_locks.acquire(run_id)?;
        let store = self.store_for_run(run_id)?;
        let mut run = store.load_run(run_id).await?;
        if expected.is_some_and(|expected| {
            run.status != expected.status
                || run.step.head != expected.previous_head
                || run.step.executed != expected.steps_executed
        }) {
            if matches!(run.status, RunStatus::Running) {
                return self
                    .execute_loaded_run(run, RunMode::UntilBlocked, run_guard, Vec::new())
                    .await;
            }
            return Ok(RunReport {
                run,
                events: Vec::new(),
            });
        }
        let router = self.resume_router();
        let input = router.validate_input(&run, input_id, input)?;
        let active_clock = ActiveRunClock::open(&run);
        let mut rx = self.events.subscribe();
        let result = router.dispatch_validated_input(input).await?;
        let snapshot = snapshot_from_run(&run);
        let mut definition = cowboy_workflow_lua::compile_snapshot(&snapshot)
            .map_err(|err| WorkflowError::InvalidAction(err.to_string()))?;
        definition.name = run.workflow.name.clone();
        definition.source_hash = run.workflow.hash.clone();
        let mut events = Vec::new();
        drain_available_workflow_events(&mut rx, &mut events, run_id);
        let status = match result {
            ActionResult::Completed(record) => {
                let record = *record;
                let status =
                    apply_step_record(&store, &definition, &mut run, record.clone()).await?;
                events.push(active_clock.step_completed_for_run(&run, &record));
                events.push(active_clock.run_status_for_run(&run, &status));
                status
            }
            ActionResult::Blocked(status) => {
                let status = apply_run_status(&store, &mut run, status).await?;
                events.push(active_clock.run_status_for_run(&run, &status));
                status
            }
        };
        for event in &events {
            self.events.emit(event.clone());
        }
        tracing::debug!(run_id = %run.id, input_id, status = %run_status_kind(&run.status), "workflow input provided");

        if matches!(status, RunStatus::Running) {
            let request_topic = run.request_topic.clone();
            self.run_existing_with_events(
                run,
                definition,
                snapshot,
                RunMode::UntilBlocked,
                ActiveRunExecution {
                    request_topic,
                    events,
                    active_clock,
                    run_guard,
                },
            )
            .await
        } else {
            active_clock.close(&store, &mut run).await?;
            self.persist_events(&run.id, &events)?;
            Ok(RunReport { run, events })
        }
    }

    /// Inspect a failed run and return the statuses it can be resolved to along
    /// with the information each status requires. See [`resolve_run`].
    pub async fn resolution_options(&self, run_id: &str) -> Result<ResolutionOptions> {
        let store = self.store_for_run(run_id)?;
        let run = store.load_run(run_id).await?;
        self.build_resolution_options(&run, &store).await
    }

    async fn build_resolution_options(
        &self,
        run: &Run,
        store: &SqliteWorkflowStore,
    ) -> Result<ResolutionOptions> {
        ensure_resolvable(run)?;
        let snapshot = snapshot_from_run(run);
        let mut definition = cowboy_workflow_lua::compile_snapshot(&snapshot)
            .map_err(|err| WorkflowError::InvalidAction(err.to_string()))?;
        definition.name = run.workflow.name.clone();
        definition.source_hash = run.workflow.hash.clone();

        let failed_step = run.step.next.clone();
        let step = definition
            .steps
            .get(&failed_step)
            .ok_or_else(|| WorkflowError::UnknownStep {
                step: failed_step.clone(),
            })?
            .clone();

        // Recompute the failed step's action to recover its output shape; a
        // failed step persists no StepRecord, so the schema must be re-evaluated.
        let prev_record = match &run.step.head {
            Some(head) => Some(store.load_step_record(head).await?),
            None => None,
        };
        let user_prompts = store.load_user_prompts(&run.id).await?;
        let provider = LuaStepActionProvider::new(snapshot);
        let action = provider
            .step_action(&definition, run, &step, prev_record.as_ref(), &user_prompts)
            .ok();
        let (required_fields, optional_fields, body_expected) =
            action_output_shape(action.as_ref());

        let mut statuses = Vec::new();
        for (status, target) in &step.transitions.by_status {
            statuses.push(ResolutionStatus {
                status: status.clone(),
                target_step: Some(target.clone()),
                required_fields: required_fields.clone(),
                optional_fields: optional_fields.clone(),
                body_expected,
            });
        }
        if !step.transitions.by_status.contains_key("success") {
            statuses.push(ResolutionStatus {
                status: "success".to_string(),
                target_step: None,
                required_fields: required_fields.clone(),
                optional_fields: optional_fields.clone(),
                body_expected,
            });
        }

        let failure_reason = match &run.status {
            RunStatus::Failed { reason } => Some(reason.clone()),
            _ => None,
        };

        Ok(ResolutionOptions {
            run_id: run.id.clone(),
            failed_step,
            failure_reason,
            statuses,
        })
    }

    /// Manually resolve a failed run by synthesizing a completed step record for
    /// the failed step with the chosen `status`, then route and continue the run.
    pub async fn resolve_run(
        &self,
        run_id: &str,
        status: &str,
        fields: Option<Value>,
        body: Option<String>,
    ) -> Result<RunReport> {
        tracing::info!(run_id, status, "resolving failed workflow run");
        let run_guard = self.run_locks.acquire_wait(run_id).await?;
        let store = self.store_for_run(run_id)?;
        let mut run = store.load_run(run_id).await?;
        ensure_resolvable(&run)?;

        let options = self.build_resolution_options(&run, &store).await?;
        let Some(chosen) = options.statuses.iter().find(|s| s.status == status) else {
            return Err(WorkflowError::InvalidAction(format!(
                "status {status:?} cannot resolve step {:?}. {}",
                run.step.next,
                describe_resolution_options(&options)
            )));
        };

        let fields_value: Fields = fields
            .and_then(|value| value.as_object().cloned())
            .map(|map| map.into_iter().collect())
            .unwrap_or_default();
        let missing: Vec<String> = chosen
            .required_fields
            .iter()
            .filter(|field| !field_present(&fields_value, field))
            .cloned()
            .collect();
        if !missing.is_empty() {
            let required_fields = missing
                .iter()
                .map(|field| format!("{field:?}"))
                .collect::<Vec<_>>()
                .join(", ");
            return Err(WorkflowError::InvalidAction(format!(
                "status {status:?} requires field(s): {required_fields}. Provide them via {}.",
                resolution_field_arguments(&missing)
            )));
        }

        let active_clock = ActiveRunClock::open(&run);
        let snapshot = snapshot_from_run(&run);
        let mut definition = cowboy_workflow_lua::compile_snapshot(&snapshot)
            .map_err(|err| WorkflowError::InvalidAction(err.to_string()))?;
        definition.name = run.workflow.name.clone();
        definition.source_hash = run.workflow.hash.clone();

        let record_id = format!("{}-{}", run.id, run.step.executed.max(1));
        let context = ExecutionContext {
            run_id: run.id.clone(),
            step_id: run.step.next.clone(),
            step_record_id: record_id,
            prev: run.step.head.clone(),
            role: None,
            attempt: 1,
            retry_reason: None,
            initial_input_kind: run.initial_input_kind(),
            step_visit: run.step.visits.get(&run.step.next).copied().unwrap_or(0),
            original_request: run.original_request.clone(),
            run_created_at: run.created_at,
            user_prompts: store.load_user_prompts(&run.id).await?,
        };
        let ActionResult::Completed(record) = crate::StatusActionRunner.run(
            StatusAction {
                status: status.to_string(),
                fields: fields_value,
                body: body.unwrap_or_default(),
            },
            context,
        ) else {
            return Err(WorkflowError::InvalidAction(
                "manual resolution did not produce a completed record".to_string(),
            ));
        };
        let mut record = *record;
        record.action = "manual_resolution".to_string();

        let mut events = Vec::new();
        let status_result =
            apply_step_record(&store, &definition, &mut run, record.clone()).await?;
        events.push(active_clock.step_completed_for_run(&run, &record));
        events.push(active_clock.event_for_run(
            &run,
            WorkflowEventKind::ManuallyResolved {
                step_id: record.step.clone(),
                status: status.to_string(),
            },
        ));
        events.push(active_clock.run_status_for_run(&run, &status_result));
        for event in &events {
            self.events.emit(event.clone());
        }

        if matches!(status_result, RunStatus::Running) {
            let request_topic = run.request_topic.clone();
            self.run_existing_with_events(
                run,
                definition,
                snapshot,
                RunMode::UntilBlocked,
                ActiveRunExecution {
                    request_topic,
                    events,
                    active_clock,
                    run_guard,
                },
            )
            .await
        } else {
            active_clock.close(&store, &mut run).await?;
            self.persist_events(&run.id, &events)?;
            Ok(RunReport { run, events })
        }
    }

    pub async fn improve_run(&self, run_id: &str) -> Result<AppliedWorkflowImprovement> {
        tracing::info!(run_id, "improving workflow from run");
        let run = self.load_run(run_id).await?;
        let resolver = AgentResolver::new(self.config.agents.clone())?;
        let agent = resolver.resolve_default()?;
        let resolved = self
            .registry
            .connect(&agent.launch_spec(&self.config.allowed_env))
            .await
            .map_err(|err| WorkflowError::InvalidAction(err.to_string()))?;
        let summarizer = crate::AgentWorkflowSummarizer::new(
            resolved.client,
            self.config.cwd.to_string_lossy().to_string(),
            resolved.model,
        );
        let summary = summarizer.summarize(&run).await?;
        let catalog = self.catalog()?;
        apply_improvement(self.workflow_update_root(), &catalog, &summary.improvement)
            .map_err(|err| WorkflowError::InvalidAction(err.to_string()))
    }

    fn catalog_loader(&self) -> WorkflowCatalogLoader {
        let mut loader = WorkflowCatalogLoader::new();
        for dir in &self.config.workflow_dirs {
            loader = loader.with_project_dir(dir);
        }
        loader
    }

    fn workflow_update_root(&self) -> PathBuf {
        self.config
            .workflow_dirs
            .first()
            .cloned()
            .unwrap_or_else(|| self.config.state_dir.join("workflows"))
    }

    async fn compile_source(
        &self,
        source_ref: &WorkflowSource,
    ) -> Result<(
        cowboy_workflow_core::WorkflowDefinition,
        WorkflowSourceSnapshot,
        String,
    )> {
        tracing::debug!(
            workflow_id = %source_ref.id,
            "compiling workflow source"
        );
        let (mut definition, snapshot, workflow_name) = if source_ref.location.root.is_some() {
            let compiled = cowboy_workflow_lua::load(source_ref)
                .map_err(|err| WorkflowError::InvalidAction(err.to_string()))?;
            (
                compiled.definition,
                compiled.source_bundle,
                source_ref.id.clone(),
            )
        } else {
            let loaded = load_source_ref(source_ref)
                .map_err(|err| WorkflowError::InvalidAction(err.to_string()))?;
            let entry = loaded
                .source_ref
                .location
                .entry
                .to_string_lossy()
                .to_string();
            let snapshot = WorkflowSourceSnapshot {
                root: loaded
                    .source_ref
                    .location
                    .root
                    .clone()
                    .map(|root| root.to_string_lossy().to_string()),
                entry: entry.clone(),
                files: BTreeMap::from([(entry, loaded.source)]),
            };
            let definition = cowboy_workflow_lua::compile_snapshot(&snapshot)
                .map_err(|err| WorkflowError::InvalidAction(err.to_string()))?;
            (definition, snapshot, loaded.source_ref.id)
        };
        let store = self.store()?;
        let workflow_hash = store.store_workflow_source_snapshot(&snapshot).await?;
        tracing::debug!(
            workflow_id = %workflow_name,
            files = snapshot.files.len(),
            workflow_hash = %workflow_hash,
            "workflow source snapshot persisted"
        );
        definition.name = workflow_name;
        definition.source_hash = workflow_hash.clone();
        Ok((definition, snapshot, workflow_hash))
    }
    async fn run_existing_with_events(
        &self,
        run: Run,
        definition: cowboy_workflow_core::WorkflowDefinition,
        snapshot: WorkflowSourceSnapshot,
        mode: RunMode,
        execution: ActiveRunExecution,
    ) -> Result<RunReport> {
        let ActiveRunExecution {
            request_topic,
            mut events,
            active_clock,
            run_guard,
        } = execution;
        tracing::debug!(
            run_id = %run.id,
            workflow = %definition.name,
            mode = ?mode,
            current_step = %run.step.next,
            steps_executed = run.step.executed,
            "running workflow"
        );
        let run_id = run.id.clone();
        #[cfg(test)]
        executor_probe::record(&run_id);
        let progress_clock = active_clock.clone();
        let mut rx = self.events.subscribe();
        let store = self.store_for_run(&run_id)?;
        store.clear_agent_prompt_window(&run_id).await?;
        let mut cancellation_guard = ActiveRunCancellationGuard::new(
            store.clone(),
            run_id.clone(),
            active_clock.clone(),
            Some(run_guard),
        );
        let agent_store = store.clone();
        let progress_events = self.events.clone();
        let agent_config = AgentExecutionConfig {
            cwd: self.config.cwd.to_string_lossy().to_string(),
            mcp_servers: Vec::new(),
            progress: Some(Arc::new(move |progress| {
                progress_events.emit(Self::workflow_event_from_agent_progress(
                    progress,
                    &progress_clock,
                ));
            })),
            #[cfg(feature = "test-support")]
            handoff_observer: self.handoff_observer.clone(),
        };
        let factory = self
            .dependencies
            .agent_factory(&self.config, &self.registry)?;
        let executor = AgentExecutor::new(factory, agent_store, agent_config)
            .with_prompt_turn_controls(self.prompt_turn_controls.clone());
        let dispatcher = EngineActionDispatcher::with_workflow_handler(
            executor,
            self.clone(),
            self.config.cwd.clone(),
            self.config.allowed_env.clone(),
        )
        .with_allowed_cmds(self.config.allowed_cmds.clone());
        let provider = LuaStepActionProvider::new(snapshot);
        let policy = self.resolve_limits(&run.config_set.name);
        let runner = WorkflowRunner::new(store, dispatcher, provider, self.events.clone(), policy)
            .with_request_topic(request_topic)
            .with_active_clock(active_clock);
        let run_future = async {
            match mode {
                RunMode::UntilBlocked => runner.run_until_blocked(&definition, run).await,
                RunMode::SingleStep => runner.step_once(&definition, run).await,
            }
        };
        tokio::pin!(run_future);
        let prefix_len = events.len();
        if prefix_len > 0 {
            self.persist_events(&run_id, &events)?;
        }
        let run_result = loop {
            tokio::select! {
                result = &mut run_future => break result,
                received = rx.recv() => match received {
                    Ok(event) if event.run_id == run_id => events.push(event),
                    Ok(_) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                        tracing::warn!(run_id = %run_id, skipped, "workflow event collector lagged");
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                        tracing::debug!(run_id = %run_id, "workflow event collector closed");
                        break (&mut run_future).await;
                    }
                }
            }
        };
        drain_available_workflow_events(&mut rx, &mut events, &run_id);
        match &run_result {
            Ok(run) => {
                tracing::debug!(run_id = %run.id, event_count = events.len(), prefix_events = prefix_len, "workflow events collected");
                self.persist_events(&run.id, &events)?;
            }
            Err(err) => {
                let error = cowboy_agent_client::diagnostic_error_text(&err.to_string());
                tracing::debug!(run_id = %run_id, event_count = events.len(), prefix_events = prefix_len, error = %error, "workflow events collected before run error");
                self.persist_events(&run_id, &events)?;
            }
        }
        cancellation_guard.disarm();
        let run = run_result?;
        Ok(RunReport { run, events })
    }

    fn workflow_event_from_agent_progress(
        progress: AgentProgress,
        active_clock: &ActiveRunClock,
    ) -> WorkflowEvent {
        let run_id = progress.run_id.clone();
        let kind = Self::workflow_event_kind_from_agent_progress(progress);
        active_clock.event(run_id, kind)
    }

    fn workflow_event_kind_from_agent_progress(progress: AgentProgress) -> WorkflowEventKind {
        let step_id = progress.step_id;
        match progress.kind {
            AgentProgressKind::SessionReady {
                role,
                session_id,
                descriptor,
            } => WorkflowEventKind::AgentSessionReady {
                step_id,
                role,
                session_id,
                descriptor,
            },
            AgentProgressKind::PromptWindowOpened { role, window_id } => {
                WorkflowEventKind::AgentPromptWindowOpened {
                    step_id,
                    role,
                    window_id,
                }
            }
            AgentProgressKind::PromptWindowClosed { role, window_id } => {
                WorkflowEventKind::AgentPromptWindowClosed {
                    step_id,
                    role,
                    window_id,
                }
            }
            AgentProgressKind::Prompt {
                role,
                session_id,
                prompt,
            } => WorkflowEventKind::AgentPrompt {
                step_id,
                role,
                session_id,
                prompt,
            },
            AgentProgressKind::Response { content } => {
                WorkflowEventKind::AgentResponse { step_id, content }
            }
            AgentProgressKind::Thought { content } => {
                WorkflowEventKind::AgentThought { step_id, content }
            }
            AgentProgressKind::ToolCall {
                tool_call_id,
                title,
                tool_kind,
                status,
            } => WorkflowEventKind::AgentToolCall {
                step_id,
                tool_call_id,
                title,
                tool_kind,
                status,
            },
            AgentProgressKind::ToolCallUpdate {
                tool_call_id,
                title,
                status,
                content,
            } => WorkflowEventKind::AgentToolCallUpdate {
                step_id,
                tool_call_id,
                title,
                status,
                content,
            },
            AgentProgressKind::Plan { entries } => {
                WorkflowEventKind::AgentPlan { step_id, entries }
            }
        }
    }

    fn store(&self) -> Result<SqliteWorkflowStore> {
        Ok(self.store_with_cancellation(self.store.clone()))
    }

    fn store_for_run(&self, run_id: &str) -> Result<SqliteWorkflowStore> {
        let run_id = run_id.to_string();
        let events = self.events.clone();
        let observer: StoreWaitObserver = Arc::new(move |_| {
            events.emit(WorkflowEvent::new(
                run_id.clone(),
                WorkflowEventKind::WorkflowStoreWaiting {
                    message: WORKFLOW_STORE_WAITING_MESSAGE.to_string(),
                },
            ));
        });
        Ok(self.store_with_cancellation(self.store.with_wait_observer(observer)))
    }

    fn store_with_cancellation(&self, store: SqliteWorkflowStore) -> SqliteWorkflowStore {
        let cancellation = StoreWaitCancellation::new(self.store_wait_generation.subscribe());
        store.with_wait_cancellation(cancellation)
    }

    fn persist_events(&self, run_id: &str, events: &[WorkflowEvent]) -> Result<()> {
        let dir = self.config.state_dir.join("events");
        fs::create_dir_all(&dir).map_err(|err| WorkflowError::InvalidAction(err.to_string()))?;
        let path = dir.join(format!("{run_id}.json"));
        let raw = serde_json::to_string_pretty(events)
            .map_err(|err| WorkflowError::InvalidAction(err.to_string()))?;
        fs::write(&path, raw).map_err(|err| WorkflowError::InvalidAction(err.to_string()))?;
        tracing::debug!(
            run_id,
            event_count = events.len(),
            "workflow events persisted"
        );
        Ok(())
    }

    pub fn load_events(&self, run_id: &str) -> Result<Vec<WorkflowEvent>> {
        let path = self
            .config
            .state_dir
            .join("events")
            .join(format!("{run_id}.json"));
        if !path.exists() {
            return Ok(Vec::new());
        }
        let raw = fs::read_to_string(path)
            .map_err(|err| WorkflowError::InvalidAction(err.to_string()))?;
        serde_json::from_str(&raw).map_err(|err| WorkflowError::InvalidAction(err.to_string()))
    }
}

#[async_trait]
impl WorkflowActionHandler for WorkflowRuntime {
    async fn run_workflow(
        &self,
        action: WorkflowAction,
        context: ExecutionContext,
    ) -> Result<ActionResult> {
        self.run_workflow_action(action, context).await
    }
}

#[async_trait]
impl ResumeCallbackHandler for WorkflowChildResumeHandler {
    async fn resume(&self, callback: &ResumeCallback, input: ResumeInput) -> Result<ActionResult> {
        self.runtime.resume_workflow_child(callback, input).await
    }
}

fn run_status_kind(status: &RunStatus) -> &'static str {
    match status {
        RunStatus::Running => "running",
        RunStatus::WaitingForInput { .. } => "waiting_for_input",
        RunStatus::Completed => "completed",
        RunStatus::Failed { .. } => "failed",
        RunStatus::Cancelled => "cancelled",
    }
}

fn workflow_branch_input_id(
    child: &PendingWorkflowChild,
    waiting: &PendingWorkflowInput,
) -> String {
    let generation = Uuid::new_v5(
        &WORKFLOW_INVOCATION_NAMESPACE,
        &serde_json::to_vec(waiting).expect("workflow input descriptor serializes"),
    );
    format!(
        "workflow:{}:{}:{}:{}:{}",
        child.invocation_id,
        child.id.len(),
        child.id,
        generation,
        waiting.child_input_id,
    )
}

fn drain_available_workflow_events(
    rx: &mut tokio::sync::broadcast::Receiver<WorkflowEvent>,
    events: &mut Vec<WorkflowEvent>,
    run_id: &str,
) {
    loop {
        match rx.try_recv() {
            Ok(event) if event.run_id == run_id => events.push(event),
            Ok(_) => {}
            Err(tokio::sync::broadcast::error::TryRecvError::Lagged(skipped)) => {
                tracing::warn!(skipped, "workflow event final drain lagged");
            }
            Err(tokio::sync::broadcast::error::TryRecvError::Empty)
            | Err(tokio::sync::broadcast::error::TryRecvError::Closed) => break,
        }
    }
}

/// A run can be manually resolved only when it is stopped on a step, i.e. it is
/// `Failed` (after giving up) or still `Running` on the failed step.
fn ensure_resolvable(run: &Run) -> Result<()> {
    if matches!(run.status, RunStatus::Failed { .. } | RunStatus::Running) {
        Ok(())
    } else {
        Err(WorkflowError::InvalidAction(format!(
            "run {} is {:?}; only failed runs can be resolved",
            run.id, run.status
        )))
    }
}

fn ensure_restartable(run: &Run) -> Result<()> {
    if matches!(run.status, RunStatus::Completed | RunStatus::Failed { .. }) {
        Ok(())
    } else {
        Err(WorkflowError::InvalidAction(format!(
            "run {} is {:?}; only completed or failed runs can be restarted",
            run.id, run.status
        )))
    }
}

/// Derive the required/optional output fields and body expectation for a step's
/// recomputed action. Agent actions expose their declared `OutputSpec` fields as
/// required information for manual resolution.
fn action_output_shape(action: Option<&StepAction>) -> (Vec<String>, Vec<String>, bool) {
    match action {
        Some(StepAction::Agent(agent)) => {
            let mut required_fields = Vec::new();
            let mut optional_fields = Vec::new();
            if let Some(output) = agent.output.as_ref() {
                for (name, field) in &output.fields {
                    if field.required {
                        required_fields.push(name.clone());
                    } else {
                        optional_fields.push(name.clone());
                    }
                }
            }
            (required_fields, optional_fields, true)
        }
        _ => (Vec::new(), Vec::new(), true),
    }
}

/// Whether `field` is present and non-null in supplied manual-resolution fields.
fn field_present(fields: &Fields, field: &str) -> bool {
    fields
        .get(field)
        .map(|value| !value.is_null())
        .unwrap_or(false)
}

fn resolution_field_arguments(fields: &[String]) -> String {
    fields
        .iter()
        .map(|field| {
            format!(
                "--field {}",
                quote_command_argument(&format!("{field}=..."))
            )
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn quote_command_argument(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\"'\"'"))
}

/// Human-readable list of valid statuses and their required fields for errors.
fn describe_resolution_options(options: &ResolutionOptions) -> String {
    let mut parts = Vec::new();
    for status in &options.statuses {
        if status.required_fields.is_empty() {
            parts.push(status.status.clone());
        } else {
            parts.push(format!(
                "{} (requires: {})",
                status.status,
                status.required_fields.join(", ")
            ));
        }
    }
    format!("Valid statuses: {}", parts.join("; "))
}

fn snapshot_from_run(run: &Run) -> WorkflowSourceSnapshot {
    let workflow_entry = format!("{}.lua", run.workflow.name).replace('\\', "/");
    let entry = if run.workflow.sources.contains_key(&workflow_entry) {
        workflow_entry
    } else {
        run.workflow
            .sources
            .keys()
            .next()
            .cloned()
            .unwrap_or_else(|| "default.lua".to_string())
    };
    WorkflowSourceSnapshot {
        root: None,
        entry,
        files: run.workflow.sources.clone(),
    }
}

#[cfg(test)]
fn run_head(run: &Run) -> RunHead {
    RunHead::from_run(run)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime_dependencies::{
        DEFAULT_BACKEND_KIND, MockRuntimeDependencies, SharedClientFactory,
    };
    use async_trait::async_trait;
    use cowboy_agent_client::{AgentInfo, Client, Event, PromptContent, StopReason};
    use cowboy_agent_client::{
        AgentLaunchSpec, BackendConnector, BackendRegistry, ResolvedBackend,
    };
    #[cfg(feature = "test-support")]
    use cowboy_workflow_agent::PromptWindowHandoffPoint;
    use cowboy_workflow_agent::{ClientFactory, ResolvedAgentClient};
    use cowboy_workflow_core::{
        AgentPromptWindow, FieldType, ResumeCallback, RoleDefinition, RunStatus, StepAction,
        StepRecord,
    };
    use parking_lot::Mutex as SyncMutex;
    use sqlx::Executor;
    use std::collections::VecDeque;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    use std::time::Duration;

    #[derive(Clone, Debug, PartialEq, Eq)]
    struct RecordedRuntimeConnection {
        command: String,
        clear_env: bool,
        allowed_env: Vec<String>,
        watchdog: cowboy_agent_client::AgentWatchdogOptions,
        access: AgentAccess,
        startup_readiness: Option<AgentStartupReadiness>,
    }

    impl RecordedRuntimeConnection {
        fn from_spec(spec: &AgentLaunchSpec) -> Self {
            Self {
                command: spec.command.clone(),
                clear_env: true,
                allowed_env: spec.allowed_env.clone(),
                watchdog: spec.watchdog,
                access: spec.access.clone(),
                startup_readiness: spec.startup_readiness.clone(),
            }
        }
    }

    #[derive(Clone, Default)]
    struct RecordingRuntimeConnector {
        connections: Arc<SyncMutex<Vec<RecordedRuntimeConnection>>>,
        terminations: Arc<SyncMutex<Vec<Duration>>>,
    }

    impl RecordingRuntimeConnector {
        fn connections(&self) -> Vec<RecordedRuntimeConnection> {
            self.connections.lock().clone()
        }

        fn terminations(&self) -> Vec<Duration> {
            self.terminations.lock().clone()
        }
    }

    #[async_trait]
    impl BackendConnector for RecordingRuntimeConnector {
        fn kind(&self) -> &str {
            DEFAULT_BACKEND_KIND
        }

        async fn connect(&self, spec: &AgentLaunchSpec) -> anyhow::Result<ResolvedBackend> {
            self.connections
                .lock()
                .push(RecordedRuntimeConnection::from_spec(spec));
            Err(anyhow::anyhow!("recording runtime connector"))
        }

        async fn terminate_all_agents(&self, timeout: Duration) -> usize {
            self.terminations.lock().push(timeout);
            1
        }
    }

    /// Connector whose agent termination never finishes within the shutdown
    /// bound, proving `shutdown` stays bounded.
    #[derive(Clone, Default)]
    struct HangingConnector;

    #[async_trait]
    impl BackendConnector for HangingConnector {
        fn kind(&self) -> &str {
            DEFAULT_BACKEND_KIND
        }

        async fn connect(&self, _spec: &AgentLaunchSpec) -> anyhow::Result<ResolvedBackend> {
            Err(anyhow::anyhow!("hanging connector"))
        }

        async fn terminate_all_agents(&self, _timeout: Duration) -> usize {
            tokio::time::sleep(Duration::from_secs(120)).await;
            0
        }
    }

    fn agent(name: &str, command: &str) -> AgentRuntimeConfig {
        AgentRuntimeConfig {
            name: name.to_string(),
            command: command.to_string(),
            args: Vec::new(),
            backend: DEFAULT_BACKEND_KIND.to_string(),
            model: Some(ModelInfo::default()),
            access: AgentAccess::default(),
            allowed_env: Vec::new(),
            watchdog: AgentWatchdogRuntimeConfig::default(),
            startup_readiness: None,
        }
    }

    #[test]
    fn legacy_agent_runtime_config_preserves_serialized_bytes() {
        let legacy = r#"{"name":"default","command":"agent","args":[],"backend":"acp","model":null,"access":"default","allowed_env":[],"watchdog":{"response_timeout_seconds":100,"cancel_timeout_seconds":10,"recovery_operation_timeout_seconds":30}}"#;
        // Serialized configs without a backend kind still parse (defaulting to
        // "acp"), and new serializations carry the resolved kind explicitly.
        let legacy_without_backend = r#"{"name":"default","command":"agent","args":[],"model":null,"access":"default","allowed_env":[],"watchdog":{"response_timeout_seconds":100,"cancel_timeout_seconds":10,"recovery_operation_timeout_seconds":30}}"#;
        let config: AgentRuntimeConfig = serde_json::from_str(legacy_without_backend).unwrap();

        assert!(config.startup_readiness.is_none());
        assert_eq!(serde_json::to_string(&config).unwrap(), legacy);
        let constructed = AgentRuntimeConfig::new("default", "agent", Vec::new(), None);
        assert!(constructed.startup_readiness.is_none());
        assert_eq!(serde_json::to_string(&constructed).unwrap(), legacy);
    }

    #[test]
    fn agent_runtime_startup_readiness_round_trips() {
        let mut config = AgentRuntimeConfig::new("default", "agent", Vec::new(), None);
        let readiness = AgentStartupReadiness {
            log_path: "~/.local/agency/logs/session_*_{pid}/process-*.log".to_string(),
            contains: "ACP server started, waiting for requests".to_string(),
            timeout_seconds: 45,
        };
        config.startup_readiness = Some(readiness.clone());
        let encoded = serde_json::to_string(&config).unwrap();
        let decoded: AgentRuntimeConfig = serde_json::from_str(&encoded).unwrap();

        assert_eq!(decoded.startup_readiness, Some(readiness));
        assert_eq!(serde_json::to_string(&decoded).unwrap(), encoded);
        let mut without_timeout = serde_json::to_value(&config).unwrap();
        without_timeout["startup_readiness"]
            .as_object_mut()
            .unwrap()
            .remove("timeout_seconds");
        let decoded: AgentRuntimeConfig = serde_json::from_value(without_timeout).unwrap();
        assert_eq!(decoded.startup_readiness.unwrap().timeout_seconds, 300);
    }

    #[derive(Debug)]
    struct ScriptedAgentState {
        responses: VecDeque<String>,
        prompts: Vec<String>,
        prompt_sessions: Vec<String>,
        next_session: usize,
        created_roles: Vec<String>,
        created_sessions: Vec<String>,
        load_attempts: Vec<String>,
        load_results: Vec<String>,
        load_session_succeeds: bool,
        prompt_gate: Option<Arc<ScriptedPromptGate>>,
    }

    #[derive(Debug)]
    struct ScriptedPromptGate {
        entered: tokio::sync::mpsc::UnboundedSender<()>,
        release: tokio::sync::Semaphore,
        active: std::sync::atomic::AtomicUsize,
        maximum_active: std::sync::atomic::AtomicUsize,
    }

    impl ScriptedPromptGate {
        fn new() -> (Arc<Self>, tokio::sync::mpsc::UnboundedReceiver<()>) {
            let (entered, receiver) = tokio::sync::mpsc::unbounded_channel();
            (
                Arc::new(Self {
                    entered,
                    release: tokio::sync::Semaphore::new(0),
                    active: std::sync::atomic::AtomicUsize::new(0),
                    maximum_active: std::sync::atomic::AtomicUsize::new(0),
                }),
                receiver,
            )
        }

        async fn wait(&self) {
            use std::sync::atomic::Ordering;
            let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.maximum_active.fetch_max(active, Ordering::SeqCst);
            self.entered.send(()).unwrap();
            self.release.acquire().await.unwrap().forget();
            self.active.fetch_sub(1, Ordering::SeqCst);
        }
    }

    #[derive(Clone, Debug)]
    struct ScriptedAgentFactory {
        state: Arc<SyncMutex<ScriptedAgentState>>,
    }

    impl ScriptedAgentFactory {
        fn new(responses: Vec<String>) -> Self {
            Self {
                state: Arc::new(SyncMutex::new(ScriptedAgentState {
                    responses: responses.into(),
                    prompts: Vec::new(),
                    prompt_sessions: Vec::new(),
                    next_session: 0,
                    created_roles: Vec::new(),
                    created_sessions: Vec::new(),
                    load_attempts: Vec::new(),
                    load_results: Vec::new(),
                    load_session_succeeds: true,
                    prompt_gate: None,
                })),
            }
        }

        fn with_prompt_gate(self, gate: Arc<ScriptedPromptGate>) -> Self {
            self.state.lock().prompt_gate = Some(gate);
            self
        }

        fn prompts(&self) -> Vec<String> {
            self.state.lock().prompts.clone()
        }

        fn created_roles(&self) -> Vec<String> {
            self.state.lock().created_roles.clone()
        }

        fn prompt_sessions(&self) -> Vec<String> {
            self.state.lock().prompt_sessions.clone()
        }

        fn created_sessions(&self) -> Vec<String> {
            self.state.lock().created_sessions.clone()
        }

        fn load_attempts(&self) -> Vec<String> {
            self.state.lock().load_attempts.clone()
        }

        fn load_results(&self) -> Vec<String> {
            self.state.lock().load_results.clone()
        }

        fn set_load_session_succeeds(&self, succeeds: bool) {
            self.state.lock().load_session_succeeds = succeeds;
        }

        fn assert_exhausted(&self) {
            assert!(
                self.state.lock().responses.is_empty(),
                "scripted agent responses should all be consumed"
            );
        }
    }

    #[derive(Debug)]
    struct ScriptedAgentClient {
        state: Arc<SyncMutex<ScriptedAgentState>>,
        session_id: Option<String>,
    }

    #[async_trait]
    impl Client for ScriptedAgentClient {
        fn is_connected(&self) -> bool {
            true
        }

        fn agent_info(&self) -> Option<&AgentInfo> {
            None
        }

        fn session_descriptor(&self) -> Option<&cowboy_agent_client::AgentSessionDescriptor> {
            None
        }

        fn session_id(&self) -> Option<&str> {
            self.session_id.as_deref()
        }

        async fn new_session(
            &mut self,
            _cwd: &str,
            _mcp_servers: &[Value],
            _model: Option<&ModelInfo>,
        ) -> anyhow::Result<String> {
            let mut state = self.state.lock();
            state.next_session += 1;
            let session_id = format!("scripted-session-{}", state.next_session);
            state.created_sessions.push(session_id.clone());
            self.session_id = Some(session_id.clone());
            Ok(session_id)
        }

        fn supports_load_session(&self) -> bool {
            true
        }

        async fn load_session(
            &mut self,
            session_id: &str,
            _cwd: &str,
            _mcp_servers: &[Value],
        ) -> anyhow::Result<Vec<Event>> {
            let mut state = self.state.lock();
            state.load_attempts.push(session_id.to_string());
            if !state.load_session_succeeds {
                state.load_results.push("failure".to_string());
                return Err(anyhow::anyhow!("SESSION_NOT_FOUND"));
            }
            state.load_results.push("success".to_string());
            self.session_id = Some(session_id.to_string());
            Ok(Vec::new())
        }

        async fn prompt(
            &mut self,
            session_id: &str,
            prompt_content: Vec<PromptContent>,
            _cancellation: PromptTurnCancellation,
            event_handler: &mut (dyn FnMut(Event) + Send),
        ) -> anyhow::Result<StopReason> {
            let prompt = prompt_content
                .into_iter()
                .map(|content| content.text)
                .collect::<Vec<_>>()
                .join("\n");
            let (response, gate) = {
                let mut state = self.state.lock();
                state.prompts.push(prompt);
                state.prompt_sessions.push(session_id.to_string());
                let response = state
                    .responses
                    .pop_front()
                    .ok_or_else(|| anyhow::anyhow!("scripted agent response queue exhausted"))?;
                (response, state.prompt_gate.clone())
            };
            if let Some(gate) = gate {
                gate.wait().await;
            }

            event_handler(Event::MessageChunk {
                content: serde_json::json!({ "text": response }),
            });
            Ok(StopReason::EndTurn)
        }

        async fn close(&mut self) -> anyhow::Result<()> {
            Ok(())
        }
    }

    #[async_trait]
    impl ClientFactory for ScriptedAgentFactory {
        async fn create_client(
            &self,
            role: &RoleDefinition,
        ) -> cowboy_workflow_agent::Result<ResolvedAgentClient> {
            self.state.lock().created_roles.push(role.id.clone());
            Ok(ResolvedAgentClient {
                client: Box::new(ScriptedAgentClient {
                    state: self.state.clone(),
                    session_id: None,
                }),
                model: Some(ModelInfo {
                    id: "scripted-model".to_string(),
                    provider: Some("test".to_string()),
                }),
                backend: "scripted-agent".to_string(),
            })
        }
    }

    #[cfg(feature = "test-support")]
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum HandoffPause {
        BeforeCompareAndSeal,
        AfterSealed,
    }

    #[cfg(feature = "test-support")]
    #[derive(Debug)]
    struct BoundaryObserver {
        pause: HandoffPause,
        reached: tokio::sync::Notify,
        release: tokio::sync::Notify,
        point: SyncMutex<Option<PromptWindowHandoffPoint>>,
        paused: std::sync::atomic::AtomicBool,
    }

    #[cfg(feature = "test-support")]
    impl BoundaryObserver {
        fn new(pause: HandoffPause) -> Self {
            Self {
                pause,
                reached: tokio::sync::Notify::new(),
                release: tokio::sync::Notify::new(),
                point: SyncMutex::new(None),
                paused: std::sync::atomic::AtomicBool::new(false),
            }
        }

        async fn wait_until_reached(&self) -> PromptWindowHandoffPoint {
            self.reached.notified().await;
            self.point
                .lock()
                .clone()
                .expect("handoff point recorded before notification")
        }

        fn resume(&self) {
            self.release.notify_one();
        }
    }

    #[cfg(feature = "test-support")]
    #[async_trait]
    impl PromptWindowHandoffObserver for BoundaryObserver {
        async fn observe(&self, point: PromptWindowHandoffPoint) {
            let should_pause = matches!(
                (&self.pause, &point),
                (
                    HandoffPause::BeforeCompareAndSeal,
                    PromptWindowHandoffPoint::BeforeCompareAndSeal { .. },
                ) | (
                    HandoffPause::AfterSealed,
                    PromptWindowHandoffPoint::AfterCompareAndSeal { pending: false, .. },
                )
            );
            if !should_pause || self.paused.swap(true, std::sync::atomic::Ordering::SeqCst) {
                return;
            }

            *self.point.lock() = Some(point);
            self.reached.notify_one();
            self.release.notified().await;
        }
    }

    fn mock_runtime_dependencies(
        topic: Option<&str>,
        factory: Option<ScriptedAgentFactory>,
    ) -> Arc<dyn RuntimeDependencies> {
        let mut dependencies = MockRuntimeDependencies::new();
        let topic = topic.map(str::to_string);
        dependencies
            .expect_generate_request_topic()
            .times(0..=1)
            .withf(|_, _, selector, request| {
                *selector == SelectorMode::Deterministic && !request.is_empty()
            })
            .returning(move |_, _, _, _| topic.clone());

        match factory {
            Some(factory) => {
                let factory = SharedClientFactory::new(factory);
                dependencies
                    .expect_agent_factory()
                    .returning(move |_, _| Ok(factory.clone()));
            }
            None => {
                dependencies
                    .expect_agent_factory()
                    .returning(|config, registry| {
                        ProductionRuntimeDependencies.agent_factory(config, registry)
                    });
            }
        }

        Arc::new(dependencies)
    }

    #[tokio::test]
    async fn shared_client_factory_forwards_role_and_resolved_client() {
        let scripted = ScriptedAgentFactory::new(Vec::new());
        let factory = SharedClientFactory::new(scripted.clone());
        let role = RoleDefinition {
            id: "reviewer".to_string(),
            instructions: "Review changes".to_string(),
            agent: None,
            properties: Value::Null,
        };

        let resolved = factory.create_client(&role).await.unwrap();

        assert_eq!(resolved.backend, "scripted-agent");
        assert_eq!(scripted.created_roles(), ["reviewer"]);
    }

    #[tokio::test]
    async fn production_request_topic_failure_falls_back_to_none() {
        let dir = tempfile::tempdir().unwrap();
        let config = RuntimeConfig {
            cwd: dir.path().to_path_buf(),
            state_dir: dir.path().join("state"),
            workflow_store: dir.path().join("state/data.db"),
            workflow_dirs: Vec::new(),
            allowed_env: Vec::new(),
            allowed_cmds: None,
            agents: vec![agent("default", "definitely-missing-topic-agent")],
            config_sets: BTreeMap::new(),
        };

        let topic = ProductionRuntimeDependencies
            .generate_request_topic(
                &config,
                &BackendRegistry::default(),
                SelectorMode::Agent,
                "summarize this request",
            )
            .await;

        assert_eq!(topic, None);
    }

    #[tokio::test]
    async fn request_topic_generation_is_disabled_by_default() {
        let dir = tempfile::tempdir().unwrap();
        let config = RuntimeConfig {
            cwd: dir.path().to_path_buf(),
            state_dir: dir.path().join("state"),
            workflow_store: dir.path().join("state/data.db"),
            workflow_dirs: Vec::new(),
            allowed_env: Vec::new(),
            allowed_cmds: None,
            agents: Vec::new(),
            config_sets: BTreeMap::new(),
        };
        let mut dependencies = MockRuntimeDependencies::new();
        dependencies.expect_generate_request_topic().times(0);
        let runtime = WorkflowRuntime::with_dependencies(config, Arc::new(dependencies))
            .await
            .unwrap();

        assert_eq!(
            runtime.generate_request_topic("add a health route").await,
            None
        );
    }

    fn production_connector_test_config(dir: &tempfile::TempDir) -> RuntimeConfig {
        RuntimeConfig {
            cwd: dir.path().to_path_buf(),
            state_dir: dir.path().join("state"),
            workflow_store: dir.path().join("state/data.db"),
            workflow_dirs: Vec::new(),
            allowed_env: Vec::new(),
            allowed_cmds: None,
            agents: vec![AgentRuntimeConfig {
                name: "default".to_string(),
                command: "default-runtime-agent".to_string(),
                args: Vec::new(),
                backend: DEFAULT_BACKEND_KIND.to_string(),
                model: None,
                access: AgentAccess::default(),
                allowed_env: Vec::new(),
                watchdog: AgentWatchdogRuntimeConfig {
                    response_timeout_seconds: 31,
                    cancel_timeout_seconds: 32,
                    recovery_operation_timeout_seconds: 33,
                },
                startup_readiness: None,
            }],
            config_sets: BTreeMap::from([("default".to_string(), RunnerLimitsConfig::default())]),
        }
    }

    fn recording_runtime_registry(connector: Arc<RecordingRuntimeConnector>) -> BackendRegistry {
        BackendRegistry::new(vec![connector])
    }

    async fn runtime_with_recording_connector(
        config: RuntimeConfig,
        connector: Arc<RecordingRuntimeConnector>,
    ) -> WorkflowRuntime {
        WorkflowRuntime::with_dependencies_and_registry(
            config,
            Arc::new(MockRuntimeDependencies::new()),
            recording_runtime_registry(connector),
        )
        .await
        .unwrap()
    }

    fn expected_default_runtime_connection() -> RecordedRuntimeConnection {
        RecordedRuntimeConnection {
            command: "default-runtime-agent".to_string(),
            clear_env: true,
            allowed_env: Vec::new(),
            watchdog: cowboy_agent_client::AgentWatchdogOptions {
                response_timeout_seconds: 31,
                cancel_timeout_seconds: 32,
                recovery_operation_timeout_seconds: 33,
            },
            access: AgentAccess::Default,
            startup_readiness: None,
        }
    }

    #[tokio::test]
    async fn workflow_selector_client_construction_uses_default_watchdog() {
        let dir = tempfile::tempdir().unwrap();
        let connector = Arc::new(RecordingRuntimeConnector::default());
        let runtime = runtime_with_recording_connector(
            production_connector_test_config(&dir),
            connector.clone(),
        )
        .await;
        let catalog = runtime.catalog().unwrap();

        let error = runtime
            .select_workflow("select a workflow", &catalog)
            .await
            .unwrap_err();

        assert!(error.to_string().contains("recording runtime connector"));
        assert_eq!(
            connector.connections(),
            [expected_default_runtime_connection()]
        );
    }

    #[tokio::test]
    async fn workflow_improvement_client_construction_uses_default_watchdog() {
        let dir = tempfile::tempdir().unwrap();
        let connector = Arc::new(RecordingRuntimeConnector::default());
        let runtime = runtime_with_recording_connector(
            production_connector_test_config(&dir),
            connector.clone(),
        )
        .await;
        let run = summary_test_run("improve-connector", RunStatus::Completed, None);
        runtime.store().unwrap().save_run(&run).await.unwrap();

        let error = runtime.improve_run(&run.id).await.unwrap_err();

        assert!(error.to_string().contains("recording runtime connector"));
        assert_eq!(
            connector.connections(),
            [expected_default_runtime_connection()]
        );
    }

    #[tokio::test]
    async fn selector_and_improvement_clients_forward_startup_readiness() {
        let dir = tempfile::tempdir().unwrap();
        let connector = Arc::new(RecordingRuntimeConnector::default());
        let mut config = production_connector_test_config(&dir);
        let readiness = AgentStartupReadiness {
            log_path: "~/.local/agency/logs/session_*_{pid}/process-*.log".to_string(),
            contains: "ACP server started, waiting for requests".to_string(),
            timeout_seconds: 300,
        };
        config.agents[0].startup_readiness = Some(readiness.clone());
        let runtime = runtime_with_recording_connector(config, connector.clone()).await;
        let catalog = runtime.catalog().unwrap();
        assert!(
            runtime
                .select_workflow("select a workflow", &catalog)
                .await
                .unwrap_err()
                .to_string()
                .contains("recording runtime connector")
        );
        let run = summary_test_run("improve-readiness-connector", RunStatus::Completed, None);
        runtime.store().unwrap().save_run(&run).await.unwrap();
        assert!(
            runtime
                .improve_run(&run.id)
                .await
                .unwrap_err()
                .to_string()
                .contains("recording runtime connector")
        );

        let mut expected = expected_default_runtime_connection();
        expected.startup_readiness = Some(readiness);
        assert_eq!(connector.connections(), [expected.clone(), expected]);
    }

    #[tokio::test]
    async fn selector_and_improvement_clients_use_resolved_agent_allowed_env() {
        let dir = tempfile::tempdir().unwrap();
        let connector = Arc::new(RecordingRuntimeConnector::default());
        let mut config = production_connector_test_config(&dir);
        config.allowed_env = vec!["GLOBAL".to_string(), "SHARED".to_string()];
        config.agents[0].allowed_env = vec!["DEFAULT_AGENT".to_string(), "SHARED".to_string()];
        config.agents[0].access = AgentAccess::DenyEscalation {
            acp_mode: "read-only".to_string(),
        };
        let runtime = runtime_with_recording_connector(config, connector.clone()).await;
        let catalog = runtime.catalog().unwrap();

        assert!(
            runtime
                .select_workflow("select a workflow", &catalog)
                .await
                .unwrap_err()
                .to_string()
                .contains("recording runtime connector")
        );
        let run = summary_test_run("improve-env-connector", RunStatus::Completed, None);
        runtime.store().unwrap().save_run(&run).await.unwrap();
        assert!(
            runtime
                .improve_run(&run.id)
                .await
                .unwrap_err()
                .to_string()
                .contains("recording runtime connector")
        );

        assert_eq!(connector.connections().len(), 2);
        for connection in connector.connections() {
            assert!(connection.clear_env);
            assert_eq!(
                connection.allowed_env,
                ["GLOBAL", "SHARED", "DEFAULT_AGENT"]
            );
            assert_eq!(
                connection.access,
                AgentAccess::DenyEscalation {
                    acp_mode: "read-only".to_string(),
                }
            );
        }
    }

    #[tokio::test]
    async fn shutdown_terminates_agents_and_closes_store() {
        let dir = tempfile::tempdir().unwrap();
        let connector = Arc::new(RecordingRuntimeConnector::default());
        let runtime = runtime_with_recording_connector(
            production_connector_test_config(&dir),
            connector.clone(),
        )
        .await;
        assert!(!runtime.store().unwrap().pool().is_closed());

        runtime.shutdown(Duration::from_secs(5)).await;

        assert_eq!(connector.terminations(), [Duration::from_secs(5)]);
        assert!(runtime.store().unwrap().pool().is_closed());
    }

    #[tokio::test]
    async fn shutdown_is_bounded_when_termination_hangs() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = WorkflowRuntime::with_dependencies_and_registry(
            production_connector_test_config(&dir),
            Arc::new(MockRuntimeDependencies::new()),
            BackendRegistry::new(vec![Arc::new(HangingConnector)]),
        )
        .await
        .unwrap();

        let started = std::time::Instant::now();
        runtime.shutdown(Duration::from_millis(200)).await;

        assert!(
            started.elapsed() < Duration::from_secs(10),
            "shutdown did not stay bounded: {:?}",
            started.elapsed()
        );
        assert!(runtime.store().unwrap().pool().is_closed());
    }

    #[tokio::test]
    async fn shutdown_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let connector = Arc::new(RecordingRuntimeConnector::default());
        let runtime = runtime_with_recording_connector(
            production_connector_test_config(&dir),
            connector.clone(),
        )
        .await;

        runtime.shutdown(Duration::from_secs(5)).await;
        runtime.shutdown(Duration::from_secs(5)).await;

        assert_eq!(
            connector.terminations(),
            [Duration::from_secs(5), Duration::from_secs(5)]
        );
        assert!(runtime.store().unwrap().pool().is_closed());
    }

    #[tokio::test]
    async fn workflow_runtime_propagates_dependency_factory_errors() {
        let dir = tempfile::tempdir().unwrap();
        let workflow_dir = dir.path().join("workflows");
        fs::create_dir(&workflow_dir).unwrap();
        fs::write(
            workflow_dir.join("aaa.lua"),
            r#"
            local start = step("start")
            start.run = function(ctx)
              return action.status { status = "success" }
            end
            return workflow("aaa", start)
            "#,
        )
        .unwrap();
        let config = RuntimeConfig {
            cwd: dir.path().to_path_buf(),
            state_dir: dir.path().join("state"),
            workflow_store: dir.path().join("state/data.db"),
            workflow_dirs: vec![workflow_dir],
            allowed_env: Vec::new(),
            allowed_cmds: None,
            agents: Vec::new(),
            config_sets: BTreeMap::from([("default".to_string(), RunnerLimitsConfig::default())]),
        };
        let mut dependencies = MockRuntimeDependencies::new();
        dependencies.expect_generate_request_topic().times(0);
        dependencies
            .expect_agent_factory()
            .times(1)
            .returning(|_, _| {
                Err(WorkflowError::InvalidAction(
                    "injected factory failure".to_string(),
                ))
            });
        let runtime = WorkflowRuntime::with_dependencies(config, Arc::new(dependencies))
            .await
            .unwrap()
            .with_deterministic_selector();

        let error = runtime.start_run("request").await.unwrap_err();

        assert!(error.to_string().contains("injected factory failure"));
    }

    async fn runtime_for_example_workflow(
        dir: &tempfile::TempDir,
        factory: ScriptedAgentFactory,
    ) -> WorkflowRuntime {
        let examples_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../..")
            .join("examples/workflows")
            .canonicalize()
            .unwrap();
        let config = RuntimeConfig {
            cwd: dir.path().to_path_buf(),
            state_dir: dir.path().join("state"),
            workflow_store: dir.path().join("state/data.db"),
            workflow_dirs: vec![examples_root],
            allowed_env: Vec::new(),
            allowed_cmds: None,
            agents: Vec::new(),
            config_sets: BTreeMap::from([(
                "default".to_string(),
                RunnerLimitsConfig {
                    max_steps_per_run: 100,
                    max_visits_per_step: 20,
                    max_retries_per_run: 200,
                    max_retries_per_step: 2,
                },
            )]),
        };
        WorkflowRuntime::with_dependencies(config, mock_runtime_dependencies(None, Some(factory)))
            .await
            .unwrap()
            .with_deterministic_selector()
    }

    fn copy_directory(source: &Path, destination: &Path) {
        fs::create_dir_all(destination).unwrap();
        for entry in fs::read_dir(source).unwrap() {
            let entry = entry.unwrap();
            let source_path = entry.path();
            let destination_path = destination.join(entry.file_name());
            if entry.file_type().unwrap().is_dir() {
                copy_directory(&source_path, &destination_path);
            } else {
                fs::copy(source_path, destination_path).unwrap();
            }
        }
    }

    fn prompt_contract_workflow_dir(dir: &tempfile::TempDir) -> PathBuf {
        let workflow_dir = dir.path().join("workflows");
        if workflow_dir.exists() {
            return workflow_dir;
        }
        let examples_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../..")
            .join("examples/workflows")
            .canonicalize()
            .unwrap();
        copy_directory(&examples_root, &workflow_dir);
        fs::write(
            workflow_dir.join("runtime-contract.lua"),
            r#"
local roles = {
  implementer = require("roles/implementer.lua"),
}

local seed = step("seed")
seed.run = function(ctx)
  return action.status {
    status = "ready",
    fields = {
      plan_doc = "docs/plans/runtime-contract.md",
      user_feedback = {},
    },
    body = "Approved deterministic runtime plan",
  }
end

local implement = require("steps/implement.lua")(roles, { kind = "runtime test" })

local feedback = step("feedback")
feedback.run = function(ctx)
  return action.status {
    status = "changes_requested",
    fields = {
      changes_needed = { "Send only the required revision delta." },
      change_context = "The persisted implementation session already received the durable contract.",
      plan_doc = ctx.prev.output.fields.plan_doc,
      implementation_commands = ctx.prev.output.fields.implementation_commands,
      implementation_evidence = ctx.prev.output.fields.implementation_evidence,
    },
    body = "Deterministic revision feedback",
  }
end

local revise = require("steps/revise.lua")(roles)
local done = step("done")
done.run = function(ctx)
  return action.status { status = "success", body = "done" }
end

seed:on("ready", implement)
implement:on("implemented", feedback)
feedback:on("changes_requested", revise)
revise:on("implemented", done)
return workflow("runtime-contract", seed)
"#,
        )
        .unwrap();
        workflow_dir
    }

    async fn runtime_for_prompt_contract(
        dir: &tempfile::TempDir,
        factory: ScriptedAgentFactory,
    ) -> WorkflowRuntime {
        let workflow_dir = prompt_contract_workflow_dir(dir);
        let config = RuntimeConfig {
            cwd: dir.path().to_path_buf(),
            state_dir: dir.path().join("state"),
            workflow_store: dir.path().join("state/data.db"),
            workflow_dirs: vec![workflow_dir],
            allowed_env: Vec::new(),
            allowed_cmds: None,
            agents: Vec::new(),
            config_sets: BTreeMap::from([(
                "default".to_string(),
                RunnerLimitsConfig {
                    max_steps_per_run: 10,
                    max_visits_per_step: 5,
                    max_retries_per_run: 10,
                    max_retries_per_step: 2,
                },
            )]),
        };
        let mut dependencies = MockRuntimeDependencies::new();
        dependencies
            .expect_generate_request_topic()
            .times(0..=1)
            .returning(|_, _, _, _| None);
        let shared = SharedClientFactory::new(factory);
        dependencies
            .expect_agent_factory()
            .returning(move |_, _| Ok(shared.clone()));
        WorkflowRuntime::with_dependencies(config, Arc::new(dependencies))
            .await
            .unwrap()
            .with_deterministic_selector()
    }

    fn successful_implementation_response(summary: &str) -> String {
        format!(
            r#"---
status: implemented
summary: {summary}
plan_doc: docs/plans/runtime-contract.md
implementation_commands: []
implementation_evidence: []
---
{summary}"#
        )
    }

    fn persisted_agent_record(record: &StepRecord) -> Value {
        serde_json::json!({
            "task_key": record.input.context["task_key"],
            "fingerprint": record.input.context["task_contract_fingerprint"],
            "prompt_blocks": record.input.context["prompt_blocks"],
            "session_id": record.detail.session_id,
        })
    }

    fn scripted_client_record(factory: &ScriptedAgentFactory) -> Value {
        serde_json::json!({
            "prompt_sessions": factory.prompt_sessions(),
            "load_attempts": factory.load_attempts(),
            "load_results": factory.load_results(),
            "created_session_ids": factory.created_sessions(),
        })
    }

    fn write_prompt_capture(scenario: &str, files: &[(&str, &str)], records: Value) {
        let Ok(root) = std::env::var("COWBOY_PROMPT_CAPTURE_DIR") else {
            return;
        };
        let requested = PathBuf::from(root);
        let workspace = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../..");
        let scenario_dir = if requested.is_absolute() {
            requested
        } else {
            workspace.join(requested)
        }
        .join(scenario);
        fs::create_dir_all(&scenario_dir).unwrap();
        for (name, contents) in files {
            fs::write(scenario_dir.join(name), contents).unwrap();
        }
        fs::write(
            scenario_dir.join("records.json"),
            serde_json::to_vec_pretty(&records).unwrap(),
        )
        .unwrap();
    }

    async fn start_prompt_contract_run(runtime: &WorkflowRuntime) -> RunReport {
        runtime
            .start_run_with_workflow_stepwise(
                "runtime-contract",
                "exercise persisted implementation prompt delivery",
            )
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn workflow_runtime_implementation_revision_reuses_delivered_contract() {
        let dir = tempfile::tempdir().unwrap();
        let factory = ScriptedAgentFactory::new(vec![
            successful_implementation_response("initial implementation"),
            successful_implementation_response("revised implementation"),
        ]);
        let runtime = runtime_for_prompt_contract(&dir, factory.clone()).await;
        let started = start_prompt_contract_run(&runtime).await;
        let implemented = runtime.step_run(&started.run.id).await.unwrap();
        let implement_record = command_output_record(&runtime, &implemented).await;
        let feedback = runtime.step_run(&started.run.id).await.unwrap();
        assert_eq!(feedback.run.step.next, "revise");
        let revised = runtime.step_run(&started.run.id).await.unwrap();
        let revise_record = command_output_record(&runtime, &revised).await;
        let prompts = factory.prompts();

        assert_eq!(
            implement_record.input.context["task_contract_fingerprint"],
            revise_record.input.context["task_contract_fingerprint"]
        );
        assert_eq!(
            implement_record.detail.session_id,
            revise_record.detail.session_id
        );
        assert_eq!(
            revise_record.input.context["prompt_blocks"],
            serde_json::json!(["turn"])
        );
        write_prompt_capture(
            "same_runtime",
            &[
                ("implement.prompt.txt", &prompts[0]),
                ("revise.prompt.txt", &prompts[1]),
            ],
            serde_json::json!({
                "implement": persisted_agent_record(&implement_record),
                "revise": persisted_agent_record(&revise_record),
                "client": scripted_client_record(&factory),
            }),
        );
        factory.assert_exhausted();
    }
    #[tokio::test]
    async fn supplied_role_session_loads_without_resending_role_instructions() {
        let dir = tempfile::tempdir().unwrap();
        let factory = ScriptedAgentFactory::new(vec![successful_implementation_response(
            "loaded supplied implementation",
        )]);
        let runtime = runtime_for_prompt_contract(&dir, factory.clone()).await;
        let options = RunStartOptions::with_role_session_ids([(
            "implementer".to_string(),
            "supplied-session".to_string(),
        )]);

        let started = runtime
            .start_run_with_workflow_stepwise_and_options(
                "runtime-contract",
                "continue an existing implementation",
                options,
            )
            .await
            .unwrap();
        let implemented = runtime.step_run(&started.run.id).await.unwrap();
        let record = command_output_record(&runtime, &implemented).await;

        assert_eq!(factory.load_attempts(), vec!["supplied-session"]);
        assert!(factory.created_sessions().is_empty());
        assert_eq!(
            record.detail.session_id.as_deref(),
            Some("supplied-session")
        );
        assert!(
            !record.input.context["prompt_blocks"]
                .as_array()
                .unwrap()
                .iter()
                .any(|block| block == "role")
        );
        assert!(factory.prompts()[0].contains("continue an existing implementation"));
        factory.assert_exhausted();
    }

    #[tokio::test]
    async fn supplied_role_session_load_failure_does_not_create_a_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let factory = ScriptedAgentFactory::new(Vec::new());
        factory.set_load_session_succeeds(false);
        let runtime = runtime_for_prompt_contract(&dir, factory.clone()).await;
        let options = RunStartOptions::with_role_session_ids([(
            "implementer".to_string(),
            "supplied-session".to_string(),
        )]);

        let started = runtime
            .start_run_with_workflow_stepwise_and_options("runtime-contract", "request", options)
            .await
            .unwrap();
        let error = runtime.step_run(&started.run.id).await.unwrap_err();

        assert!(
            error
                .to_string()
                .contains("failed to load supplied session")
        );
        assert_eq!(factory.load_attempts(), vec!["supplied-session"]);
        assert!(factory.created_sessions().is_empty());
    }

    #[tokio::test]
    async fn supplied_role_session_rejects_duplicate_roles_before_persisting_run() {
        let dir = tempfile::tempdir().unwrap();
        let factory = ScriptedAgentFactory::new(Vec::new());
        let runtime = runtime_for_prompt_contract(&dir, factory).await;
        let options = RunStartOptions::with_role_session_ids([
            ("implementer".to_string(), "session-1".to_string()),
            ("implementer".to_string(), "session-2".to_string()),
        ]);

        let error = runtime
            .start_run_with_workflow_and_options("runtime-contract", "request", options)
            .await
            .unwrap_err();

        assert!(error.to_string().contains("more than once"));
        assert!(runtime.list_runs(None).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn run_fields_are_persisted_and_exposed_to_steps() {
        let dir = tempfile::tempdir().unwrap();
        let workflow_dir = dir.path().join("workflows");
        fs::create_dir(&workflow_dir).unwrap();
        fs::write(
            workflow_dir.join("fields.lua"),
            r#"
            local start = step("start")
            start.run = function(ctx)
              if ctx.fields.dispatch_mode ~= "fresh" then
                error("missing dispatch_mode field")
              end
              return action.status { status = "success" }
            end
            return workflow("fields", start)
            "#,
        )
        .unwrap();
        let runtime = runtime_for_workflow_dir(&dir, workflow_dir).await;
        let long_value = "v".repeat(1024);
        let options = RunStartOptions::default().with_fields([
            ("dispatch_mode".to_string(), "fresh".to_string()),
            ("long_value".to_string(), long_value.clone()),
        ]);

        let report = runtime
            .start_run_with_workflow_and_options("fields", "request", options)
            .await
            .unwrap();

        assert_eq!(report.run.status, RunStatus::Completed);
        assert_eq!(
            report.run.fields.get("dispatch_mode"),
            Some(&"fresh".to_string())
        );
        assert_eq!(report.run.fields.get("long_value"), Some(&long_value));
        let persisted = runtime
            .store()
            .unwrap()
            .load_run(&report.run.id)
            .await
            .unwrap();
        assert_eq!(persisted.fields, report.run.fields);
    }

    #[tokio::test]
    async fn run_fields_reject_invalid_keys_before_persisting_run() {
        let dir = tempfile::tempdir().unwrap();
        let workflow_dir = dir.path().join("workflows");
        fs::create_dir(&workflow_dir).unwrap();
        fs::write(
            workflow_dir.join("fields.lua"),
            r#"
            local start = step("start")
            start.run = function(ctx)
              return action.status { status = "success" }
            end
            return workflow("fields", start)
            "#,
        )
        .unwrap();
        let runtime = runtime_for_workflow_dir(&dir, workflow_dir).await;

        for key in ["", "Dispatch-Mode", "dispatch mode", "mode.x"] {
            let options =
                RunStartOptions::default().with_fields([(key.to_string(), "fresh".to_string())]);
            let error = runtime
                .start_run_with_workflow_and_options("fields", "request", options)
                .await
                .unwrap_err();
            assert!(
                error.to_string().contains("run field keys"),
                "unexpected error for key {key:?}: {error}"
            );
        }

        let too_long_key = "k".repeat(65);
        let options = RunStartOptions::default().with_fields([(too_long_key, "fresh".to_string())]);
        let error = runtime
            .start_run_with_workflow_and_options("fields", "request", options)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("run field keys"));

        let options = RunStartOptions::default().with_fields([(
            "dispatch_mode".to_string(),
            "v".repeat(MAX_RUN_FIELD_VALUE_CHARS + 1),
        )]);
        let error = runtime
            .start_run_with_workflow_and_options("fields", "request", options)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("exceeds"));

        let options = RunStartOptions::default().with_fields(
            (0..MAX_RUN_FIELDS).map(|index| (format!("field_{index}"), "value".to_string())),
        );
        runtime
            .start_run_with_workflow_and_options("fields", "request", options)
            .await
            .unwrap();
        let options = RunStartOptions::default().with_fields(
            (0..=MAX_RUN_FIELDS).map(|index| (format!("field_{index}"), "value".to_string())),
        );
        let error = runtime
            .start_run_with_workflow_and_options("fields", "request", options)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("at most"));

        assert_eq!(runtime.list_runs(None).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn workflow_runtime_implementation_retry_sends_only_retry_nudge() {
        let dir = tempfile::tempdir().unwrap();
        let factory = ScriptedAgentFactory::new(vec![
            "---\nstatus: implemented\nsummary: valid\n  bad_indent: nope\n".to_string(),
            successful_implementation_response("retry succeeded"),
        ]);
        let runtime = runtime_for_prompt_contract(&dir, factory.clone()).await;
        let started = start_prompt_contract_run(&runtime).await;
        let implemented = runtime.step_run(&started.run.id).await.unwrap();
        let record = command_output_record(&runtime, &implemented).await;
        let prompts = factory.prompts();

        assert_eq!(
            record.input.context["prompt_blocks"],
            serde_json::json!(["retry"])
        );
        assert_eq!(factory.prompt_sessions()[0], factory.prompt_sessions()[1]);
        write_prompt_capture(
            "retry",
            &[
                ("initial.prompt.txt", &prompts[0]),
                ("retry.prompt.txt", &prompts[1]),
            ],
            serde_json::json!({
                "initial": persisted_agent_record(&record),
                "retry": persisted_agent_record(&record),
                "client": scripted_client_record(&factory),
            }),
        );
        factory.assert_exhausted();
    }

    #[tokio::test]
    async fn workflow_runtime_loaded_implementation_session_reuses_delivered_contract() {
        let dir = tempfile::tempdir().unwrap();
        let factory = ScriptedAgentFactory::new(vec![
            successful_implementation_response("initial implementation"),
            successful_implementation_response("loaded revision"),
        ]);
        let runtime = runtime_for_prompt_contract(&dir, factory.clone()).await;
        let started = start_prompt_contract_run(&runtime).await;
        let implemented = runtime.step_run(&started.run.id).await.unwrap();
        let implement_record = command_output_record(&runtime, &implemented).await;
        runtime.store().unwrap().close().await;
        drop(runtime);
        tokio::time::sleep(Duration::from_millis(50)).await;

        let rebuilt = runtime_for_prompt_contract(&dir, factory.clone()).await;
        rebuilt.step_run(&started.run.id).await.unwrap();
        let revised = rebuilt.step_run(&started.run.id).await.unwrap();
        let revise_record = command_output_record(&rebuilt, &revised).await;
        let prompts = factory.prompts();

        assert_eq!(factory.load_results(), vec!["success"]);
        assert_eq!(
            revise_record.input.context["prompt_blocks"],
            serde_json::json!(["turn"])
        );
        write_prompt_capture(
            "loaded_session",
            &[
                ("implement.prompt.txt", &prompts[0]),
                ("revise.prompt.txt", &prompts[1]),
            ],
            serde_json::json!({
                "implement": persisted_agent_record(&implement_record),
                "revise": persisted_agent_record(&revise_record),
                "client": scripted_client_record(&factory),
            }),
        );
        factory.assert_exhausted();
    }

    #[tokio::test]
    async fn workflow_runtime_missing_implementation_session_exhausts_retries_without_replacement()
    {
        for exhaust_run_budget in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let factory = ScriptedAgentFactory::new(vec![
                successful_implementation_response("initial implementation"),
                successful_implementation_response("must not receive a fresh prompt"),
            ]);
            let runtime = runtime_for_prompt_contract(&dir, factory.clone()).await;
            let started = start_prompt_contract_run(&runtime).await;
            let implemented = runtime.step_run(&started.run.id).await.unwrap();
            let implement_record = command_output_record(&runtime, &implemented).await;
            let saved = runtime
                .store()
                .unwrap()
                .load_role_session(&started.run.id, "implementer")
                .await
                .unwrap()
                .unwrap();
            runtime.store().unwrap().close().await;
            drop(runtime);
            tokio::time::sleep(Duration::from_millis(50)).await;
            factory.set_load_session_succeeds(false);

            let mut rebuilt = runtime_for_prompt_contract(&dir, factory.clone()).await;
            if exhaust_run_budget {
                rebuilt
                    .config
                    .config_sets
                    .get_mut("default")
                    .unwrap()
                    .max_retries_per_run = 2;
            }
            let feedback = rebuilt.step_run(&started.run.id).await.unwrap();
            let error = rebuilt.step_run(&started.run.id).await.unwrap_err();
            assert!(matches!(error, WorkflowError::RetryExhausted(_)));
            let reason = error.to_string();
            assert!(reason.contains("SESSION_NOT_FOUND"));
            assert!(reason.contains(if exhaust_run_budget {
                "exhausted run retry budget"
            } else {
                "exhausted retry budget for step"
            }));
            rebuilt.store().unwrap().close().await;
            drop(rebuilt);
            tokio::time::sleep(Duration::from_millis(50)).await;

            let reopened = runtime_for_prompt_contract(&dir, factory.clone()).await;
            let persisted = reopened.load_run(&started.run.id).await.unwrap();
            assert_eq!(persisted.status, RunStatus::Failed { reason });
            assert_eq!(persisted.step.next, "revise");
            assert_eq!(persisted.step.head, feedback.run.step.head);
            assert_eq!(persisted.retries_used, 2);
            assert_eq!(persisted.step.retries_used.get("revise"), Some(&2));
            assert_eq!(
                reopened
                    .store()
                    .unwrap()
                    .load_role_session(&started.run.id, "implementer")
                    .await
                    .unwrap(),
                Some(saved)
            );
            assert_eq!(factory.load_attempts(), vec!["scripted-session-1"; 3]);
            assert_eq!(factory.load_results(), vec!["failure"; 3]);
            assert_eq!(factory.created_sessions(), vec!["scripted-session-1"]);
            assert_eq!(factory.prompt_sessions(), vec!["scripted-session-1"]);
            let prompts = factory.prompts();
            assert_eq!(prompts.len(), 1);
            assert_eq!(factory.state.lock().responses.len(), 1);
            write_prompt_capture(
                "failed_session",
                &[("implement.prompt.txt", &prompts[0])],
                serde_json::json!({
                    "implement": persisted_agent_record(&implement_record),
                    "run": persisted,
                    "client": scripted_client_record(&factory),
                }),
            );
        }
    }

    fn waiting_input_id(report: &RunReport) -> &str {
        match &report.run.status {
            RunStatus::WaitingForInput { input_id, .. } => input_id,
            status => panic!("expected waiting run, got {status:?}"),
        }
    }

    async fn runtime_for_agent_workflow(
        dir: &tempfile::TempDir,
        role_agent: Option<&str>,
        agents: Vec<AgentRuntimeConfig>,
    ) -> WorkflowRuntime {
        runtime_for_agent_workflow_with_registry(dir, role_agent, agents, test_registry()).await
    }

    /// Registry matching production wiring: the ACP connector from the
    /// dev-dependency, used by tests that drive real stub subprocesses.
    fn test_registry() -> BackendRegistry {
        BackendRegistry::new(vec![Arc::new(cowboy_agent_acp::AcpBackendConnector)])
    }

    async fn runtime_for_agent_workflow_with_registry(
        dir: &tempfile::TempDir,
        role_agent: Option<&str>,
        agents: Vec<AgentRuntimeConfig>,
        registry: BackendRegistry,
    ) -> WorkflowRuntime {
        let workflow_dir = dir.path().join("workflows");
        fs::create_dir(&workflow_dir).unwrap();
        let agent_field = role_agent
            .map(|agent| format!(", agent = {:?}", agent))
            .unwrap_or_default();
        fs::write(
            workflow_dir.join("aaa.lua"),
            format!(
                r#"
                local developer = role("developer", {{ instructions = "Implement"{agent_field} }})
                local start = step("start", {{ role = developer }})
                start.run = function(ctx)
                  return action.agent {{
                    role = developer,
                    prompt = "Do work",
                    output = {{ status = {{ "success" }}, fields = {{ summary = "string", validation_doc = "string", rca_doc = "string", repro_test = "string" }}, required_fields = {{ "summary" }} }}
                  }}
                end
                return workflow("aaa", start)
                "#
            ),
        )
        .unwrap();
        WorkflowRuntime::new(RuntimeConfig {
            cwd: dir.path().to_path_buf(),
            state_dir: dir.path().join("state"),
            workflow_store: dir.path().join("state/data.db"),
            workflow_dirs: vec![workflow_dir],
            allowed_env: Vec::new(),
            allowed_cmds: None,
            agents,
            config_sets: BTreeMap::from([(
                "default".to_string(),
                RunnerLimitsConfig {
                    max_steps_per_run: 5,
                    max_visits_per_step: 5,
                    max_retries_per_run: 200,
                    max_retries_per_step: 2,
                },
            )]),
        })
        .await
        .unwrap()
        .with_backend_registry(registry)
        .with_deterministic_selector()
    }

    async fn runtime_for_workflow_dir(
        dir: &tempfile::TempDir,
        workflow_dir: PathBuf,
    ) -> WorkflowRuntime {
        runtime_for_workflow_dir_with_config_sets(
            dir,
            workflow_dir,
            BTreeMap::from([(
                "default".to_string(),
                RunnerLimitsConfig {
                    max_steps_per_run: 5,
                    max_visits_per_step: 5,
                    max_retries_per_run: 200,
                    max_retries_per_step: 2,
                },
            )]),
        )
        .await
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn accepted_prompt_cancels_active_turn_before_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let first_control = dir.path().join("first-control.json");
        let replacement_prompt = dir.path().join("replacement-prompt.json");
        let delivery_order = dir.path().join("delivery-order");
        let handoff_gate = dir.path().join("handoff-gate");
        let agent_script = dir.path().join("cancel-aware-agent.sh");
        fs::write(
            &agent_script,
            r#"#!/bin/sh
first_control="$1"
replacement_prompt="$2"
delivery_order="$3"
handoff_gate="$4"

IFS= read -r initialize
printf '%s\n' '{"jsonrpc":"2.0","id":0,"result":{"protocolVersion":1,"agentCapabilities":{"loadSession":false},"agentInfo":{"name":"cancel-aware-agent","version":"1"}}}'
IFS= read -r new_session
printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"sessionId":"session-1"}}'
IFS= read -r initial_prompt
printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"session-1","update":{"sessionUpdate":"tool_call","toolCallId":"action-1","title":"Current action","kind":"other","status":"pending"}}}'
printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"session-1","update":{"sessionUpdate":"tool_call_update","toolCallId":"action-1","status":"completed"}}}'

(
  sleep 1
  if mkdir "$handoff_gate" 2>/dev/null; then
    printf '%s' 'after_current_turn' > "$delivery_order"
    printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"session-1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"---\nstatus: success\nsummary: initial\n---\ninitial"}}}}'
    printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"stopReason":"end_turn"}}'
  fi
) &

IFS= read -r control
printf '%s' "$control" > "$first_control"
case "$control" in
  *'"method":"session/cancel"'*)
    if mkdir "$handoff_gate" 2>/dev/null; then
      printf '%s' 'before_replacement' > "$delivery_order"
      printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"stopReason":"cancelled"}}'
    fi
    IFS= read -r replacement
    ;;
  *)
    replacement="$control"
    ;;
esac
wait
printf '%s' "$replacement" > "$replacement_prompt"
printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"session-1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"---\nstatus: success\nsummary: corrected\n---\ncorrected"}}}}'
printf '%s\n' '{"jsonrpc":"2.0","id":3,"result":{"stopReason":"end_turn"}}'
"#,
        )
        .unwrap();
        let mut permissions = fs::metadata(&agent_script).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&agent_script, permissions).unwrap();
        let runtime = runtime_for_agent_workflow(
            &dir,
            None,
            vec![AgentRuntimeConfig {
                name: "default".to_string(),
                command: agent_script.to_string_lossy().to_string(),
                args: vec![
                    first_control.to_string_lossy().to_string(),
                    replacement_prompt.to_string_lossy().to_string(),
                    delivery_order.to_string_lossy().to_string(),
                    handoff_gate.to_string_lossy().to_string(),
                ],
                backend: DEFAULT_BACKEND_KIND.to_string(),
                model: Some(ModelInfo::default()),
                access: AgentAccess::default(),
                allowed_env: Vec::new(),
                // Generous watchdog timeouts: this test drives a real
                // subprocess (fork/exec + several JSON-RPC round trips)
                // whose scheduling can be slow under heavy parallel-test CPU
                // contention (many `#[tokio::test]`s each spawning their own
                // subprocess/runtime at once). Production defaults are tuned
                // to detect a genuinely stuck agent, not CI-level scheduling
                // jitter; a spurious trigger here would also desync this
                // script's bespoke one-shot handshake, which cannot tolerate
                // a watchdog-issued reconnect/replacement.
                watchdog: AgentWatchdogRuntimeConfig {
                    response_timeout_seconds: 300,
                    cancel_timeout_seconds: 60,
                    recovery_operation_timeout_seconds: 240,
                },
                startup_readiness: None,
            }],
        )
        .await;
        let submit_runtime = runtime.clone();
        let mut events = runtime.events().subscribe();
        let executing_runtime = runtime.clone();
        let run_task = tokio::spawn(async move { executing_runtime.start_run("original").await });
        let mut window_id = None;
        let mut run_id = None;
        loop {
            let event = tokio::time::timeout(std::time::Duration::from_secs(5), events.recv())
                .await
                .expect("agent action boundary should be observed")
                .expect("workflow event channel should remain open");
            let event_run_id = event.run_id.clone();
            match event.kind {
                WorkflowEventKind::AgentPromptWindowOpened { window_id: id, .. } => {
                    window_id = Some(id);
                    run_id = Some(event_run_id);
                }
                WorkflowEventKind::AgentToolCallUpdate { status, .. } if status == "completed" => {
                    break;
                }
                _ => {}
            }
        }
        let run_id = run_id.expect("prompt window event should identify the active run");
        let window_id = window_id.expect("prompt window should open before the action boundary");
        let accepted_content = "steer by cancelling the active turn";
        let accepted = submit_runtime
            .submit_user_prompt(&run_id, &window_id, accepted_content.to_string())
            .await
            .unwrap();
        assert!(matches!(accepted, UserPromptSubmission::Accepted(_)));

        let report = run_task.await.unwrap().unwrap();
        let store = runtime.store().unwrap();
        let record = store
            .load_step_record(report.run.step.head.as_ref().unwrap())
            .await
            .unwrap();
        assert_eq!(record.output.as_ref().unwrap().body, "corrected");

        let replacement: Value =
            serde_json::from_str(&fs::read_to_string(&replacement_prompt).unwrap()).unwrap();
        assert_eq!(replacement["method"], "session/prompt");
        assert_eq!(replacement["params"]["sessionId"], "session-1");
        assert_eq!(replacement["params"]["prompt"][2]["type"], "text");
        assert_eq!(replacement["params"]["prompt"][2]["text"], accepted_content);

        let control: Value =
            serde_json::from_str(&fs::read_to_string(&first_control).unwrap()).unwrap();
        assert_eq!(
            control["method"], "session/cancel",
            "accepted prompt did not cancel the active ACP turn"
        );
        assert_eq!(control["params"]["sessionId"], "session-1");
        assert_eq!(
            fs::read_to_string(&delivery_order).unwrap(),
            "before_replacement"
        );
    }

    #[cfg(unix)]
    fn write_descriptor_stub(path: &std::path::Path) {
        // Line-oriented ACP stub: one JSON-RPC message per line in, exactly one
        // JSON object per line out. Inputs by method so any session (topic
        // generation plus the workflow step) is served. `session/new` returns
        // agent-owned configOptions for model, context_size, and thought_level.
        fs::write(
            path,
            r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":1,"agentCapabilities":{"loadSession":false},"agentInfo":{"name":"descriptor-stub","version":"1"}}}\n' "$id"
      ;;
    *'"method":"session/new"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"s1","configOptions":[{"id":"model","category":"model","currentValue":"gpt-5.6-sol","options":[{"value":"gpt-5.6-sol"}]},{"id":"context_size","category":"model_config","currentValue":"1m","options":[{"value":"1m"}]},{"id":"thought_level","category":"thought_level","currentValue":"high","options":[{"value":"high"}]}]}}\n' "$id"
      ;;
    *'"method":"session/prompt"'*)
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"---\nstatus: success\nsummary: ok\n---\ndone"}}}}'
      printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn"}}\n' "$id"
      ;;
    *'"method":"session/cancel"'*)
      : ;;
    *'"id":'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$id"
      ;;
  esac
done
"#,
        )
        .unwrap();
        let mut permissions = fs::metadata(path).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(path, permissions).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn agent_session_ready_event_carries_returned_descriptor_case_a() {
        // Case A: no model configured, so ACP model-selection enforcement never
        // runs. The descriptor on the real emitted event must equal the
        // aggregation of only the stub's returned currentValues.
        let dir = tempfile::tempdir().unwrap();
        let agent_script = dir.path().join("descriptor-stub.sh");
        write_descriptor_stub(&agent_script);
        let runtime = runtime_for_agent_workflow(
            &dir,
            None,
            vec![AgentRuntimeConfig {
                name: "default".to_string(),
                command: agent_script.to_string_lossy().to_string(),
                args: Vec::new(),
                backend: DEFAULT_BACKEND_KIND.to_string(),
                model: None,
                access: AgentAccess::default(),
                allowed_env: Vec::new(),
                watchdog: AgentWatchdogRuntimeConfig::default(),
                startup_readiness: None,
            }],
        )
        .await;

        let mut events = runtime.events().subscribe();
        let executing_runtime = runtime.clone();
        let run_task = tokio::spawn(async move { executing_runtime.start_run("smoke").await });

        let descriptor = loop {
            let event = tokio::time::timeout(std::time::Duration::from_secs(10), events.recv())
                .await
                .expect("session-ready event should be observed")
                .expect("workflow event channel should remain open");
            if let WorkflowEventKind::AgentSessionReady {
                descriptor: token, ..
            } = event.kind
            {
                break token;
            }
        };

        run_task.await.unwrap().unwrap();
        assert_eq!(descriptor, Some("gpt-5.6-sol-1m-high".to_string()));
    }

    #[cfg(feature = "test-support")]
    #[tokio::test]
    async fn append_at_pre_seal_boundary_forces_same_session_correction() {
        let dir = tempfile::tempdir().unwrap();
        let workflow_dir = dir.path().join("workflows");
        fs::create_dir(&workflow_dir).unwrap();
        fs::write(
            workflow_dir.join("aaa.lua"),
            r#"
            local developer = role("developer", { instructions = "Implement" })
            local start = step("start", { role = developer })
            start.run = function(ctx)
              return action.agent {
                role = developer,
                prompt = "Do work",
                output = { status = { "success" }, fields = { summary = "string" } }
              }
            end
            local inspect = step("inspect")
            inspect.run = function(ctx)
              return action.status {
                status = "success",
                fields = {
                  count = #ctx.user_inputs,
                  initial = ctx.user_inputs[1].content,
                  follow_up = ctx.user_inputs[2].content,
                }
              }
            end
            local verify = step("verify", { role = developer })
            verify.run = function(ctx)
              return action.agent {
                role = developer,
                prompt = "Verify all cumulative direction",
                output = { status = { "success" }, fields = { summary = "string" } }
              }
            end
            start:on("success", inspect)
            inspect:on("success", verify)
            return workflow("aaa", start)
            "#,
        )
        .unwrap();
        let config = RuntimeConfig {
            cwd: dir.path().to_path_buf(),
            state_dir: dir.path().join("state"),
            workflow_store: dir.path().join("state/data.db"),
            workflow_dirs: vec![workflow_dir],
            allowed_env: Vec::new(),
            allowed_cmds: None,
            agents: Vec::new(),
            config_sets: BTreeMap::from([("default".to_string(), RunnerLimitsConfig::default())]),
        };
        let submit_runtime = WorkflowRuntime::new(config.clone()).await.unwrap();
        let factory = ScriptedAgentFactory::new(vec![
            "---\nstatus: success\nsummary: initial\n---\ninitial".to_string(),
            "---\nstatus: success\nsummary: corrected\n---\ncorrected".to_string(),
            "---\nstatus: success\nsummary: verified\n---\nverified".to_string(),
        ]);
        let observer = Arc::new(BoundaryObserver::new(HandoffPause::BeforeCompareAndSeal));
        let runtime = WorkflowRuntime::with_dependencies(
            config,
            mock_runtime_dependencies(None, Some(factory.clone())),
        )
        .await
        .unwrap()
        .with_deterministic_selector()
        .with_handoff_observer(observer.clone());
        let executing_runtime = runtime.clone();
        let run_task = tokio::spawn(async move { executing_runtime.start_run("original").await });
        let PromptWindowHandoffPoint::BeforeCompareAndSeal {
            run_id, window_id, ..
        } = observer.wait_until_reached().await
        else {
            panic!("expected pre-seal boundary")
        };

        let accepted = submit_runtime
            .submit_user_prompt(&run_id, &window_id, "  correct\nnow  ".to_string())
            .await
            .unwrap();
        assert!(matches!(accepted, UserPromptSubmission::Accepted(_)));
        observer.resume();
        let report = run_task.await.unwrap().unwrap();

        assert_eq!(report.run.status, RunStatus::Completed);
        let store = runtime.store().unwrap();
        let final_record = store
            .load_step_record(report.run.step.head.as_ref().unwrap())
            .await
            .unwrap();
        assert_eq!(final_record.step, "verify");
        assert_eq!(final_record.output.as_ref().unwrap().body, "verified");
        let inspect_record = store
            .load_step_record(final_record.prev.as_ref().unwrap())
            .await
            .unwrap();
        assert_eq!(inspect_record.step, "inspect");
        assert_eq!(inspect_record.output.as_ref().unwrap().fields["count"], 2);
        assert_eq!(
            inspect_record.output.as_ref().unwrap().fields["initial"],
            "original"
        );
        assert_eq!(
            inspect_record.output.as_ref().unwrap().fields["follow_up"],
            "  correct\nnow  "
        );
        let first_record = store
            .load_step_record(inspect_record.prev.as_ref().unwrap())
            .await
            .unwrap();
        assert_eq!(first_record.output.as_ref().unwrap().body, "corrected");
        assert_eq!(factory.created_roles(), ["developer"]);
        let prompts = factory.prompts();
        assert_eq!(prompts.len(), 3);
        assert!(prompts[1].contains("  correct\nnow  "));
        assert_eq!(prompts[2].matches("\"sequence\": 0").count(), 1);
        assert_eq!(prompts[2].matches("\"sequence\": 1").count(), 1);
        assert_eq!(prompts[2].matches(r#"  correct\nnow  "#).count(), 1);
        assert_eq!(
            final_record.input.context["user_inputs"],
            serde_json::json!([
                {
                    "sequence": 0,
                    "kind": "initial",
                    "content": "original",
                    "submitted_at": report.run.created_at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                },
                {
                    "sequence": 1,
                    "kind": "follow_up",
                    "content": "  correct\nnow  ",
                    "submitted_at": submit_runtime.store().unwrap().load_user_prompts(&run_id).await.unwrap()[0]
                        .submitted_at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                }
            ])
        );
    }

    #[cfg(feature = "test-support")]
    #[tokio::test]
    async fn append_at_post_seal_boundary_is_rejected_before_step_application() {
        let dir = tempfile::tempdir().unwrap();
        let workflow_dir = dir.path().join("workflows-seal");
        fs::create_dir(&workflow_dir).unwrap();
        fs::write(
            workflow_dir.join("aaa.lua"),
            r#"
            local developer = role("developer", { instructions = "Implement" })
            local start = step("start", { role = developer })
            start.run = function(ctx)
              return action.agent {
                role = developer,
                prompt = "Do work",
                output = { status = { "success" }, fields = { summary = "string" }, required_fields = { "summary" } }
              }
            end
            return workflow("aaa", start)
            "#,
        )
        .unwrap();
        let config = RuntimeConfig {
            cwd: dir.path().to_path_buf(),
            state_dir: dir.path().join("state-seal"),
            workflow_store: dir.path().join("state-seal/data.db"),
            workflow_dirs: vec![workflow_dir],
            allowed_env: Vec::new(),
            allowed_cmds: None,
            agents: Vec::new(),
            config_sets: BTreeMap::from([("default".to_string(), RunnerLimitsConfig::default())]),
        };
        let submit_runtime = WorkflowRuntime::new(config.clone()).await.unwrap();
        let factory = ScriptedAgentFactory::new(vec![
            "---\nstatus: success\nsummary: done\n---\ndone".to_string(),
        ]);
        let observer = Arc::new(BoundaryObserver::new(HandoffPause::AfterSealed));
        let runtime = WorkflowRuntime::with_dependencies(
            config,
            mock_runtime_dependencies(None, Some(factory)),
        )
        .await
        .unwrap()
        .with_deterministic_selector()
        .with_handoff_observer(observer.clone());
        let executing_runtime = runtime.clone();
        let run_task = tokio::spawn(async move { executing_runtime.start_run("original").await });
        let PromptWindowHandoffPoint::AfterCompareAndSeal {
            run_id,
            window_id,
            pending,
            ..
        } = observer.wait_until_reached().await
        else {
            panic!("expected post-seal boundary")
        };
        assert!(!pending);

        let rejected = submit_runtime
            .submit_user_prompt(&run_id, &window_id, "too late".to_string())
            .await
            .unwrap();
        assert_eq!(
            rejected,
            UserPromptSubmission::Rejected(UserPromptRejection::SealedWindow)
        );
        assert!(matches!(
            submit_runtime.load_run(&run_id).await.unwrap().status,
            RunStatus::Running
        ));
        observer.resume();
        let report = run_task.await.unwrap().unwrap();
        assert_eq!(report.run.status, RunStatus::Completed);
        assert!(
            submit_runtime
                .store()
                .unwrap()
                .load_user_prompts(&run_id)
                .await
                .unwrap()
                .is_empty()
        );
    }
    async fn runtime_for_workflow_dir_with_config_sets(
        dir: &tempfile::TempDir,
        workflow_dir: PathBuf,
        config_sets: BTreeMap<String, RunnerLimitsConfig>,
    ) -> WorkflowRuntime {
        WorkflowRuntime::new(RuntimeConfig {
            cwd: dir.path().to_path_buf(),
            state_dir: dir.path().join("state"),
            workflow_store: dir.path().join("state/data.db"),
            workflow_dirs: vec![workflow_dir],
            allowed_env: Vec::new(),
            allowed_cmds: None,
            agents: vec![agent("default", "unused-agent")],
            config_sets,
        })
        .await
        .unwrap()
        .with_deterministic_selector()
    }

    async fn runtime_for_empty_state(dir: &tempfile::TempDir) -> WorkflowRuntime {
        WorkflowRuntime::new(RuntimeConfig {
            cwd: dir.path().to_path_buf(),
            state_dir: dir.path().join("state"),
            workflow_store: dir.path().join("state/data.db"),
            workflow_dirs: Vec::new(),
            allowed_env: Vec::new(),
            allowed_cmds: None,
            agents: vec![agent("default", "unused-agent")],
            config_sets: BTreeMap::from([(
                "default".to_string(),
                RunnerLimitsConfig {
                    max_steps_per_run: 5,
                    max_visits_per_step: 5,
                    max_retries_per_run: 200,
                    max_retries_per_step: 2,
                },
            )]),
        })
        .await
        .unwrap()
    }

    fn summary_test_run(run_id: &str, status: RunStatus, request_topic: Option<&str>) -> Run {
        let now = Utc::now();
        Run {
            id: run_id.to_string(),
            workflow: WorkflowSnapshot {
                name: "aaa".to_string(),
                api_version: 1,
                hash: "hash".to_string(),
                sources: BTreeMap::new(),
            },
            original_request: "do it".to_string(),
            fields: BTreeMap::new(),
            request_topic: request_topic.map(str::to_string),
            config_set: Default::default(),
            parent: None,
            restart_source_run_id: None,
            status,
            step: StepState {
                pending_workflow: None,
                pending_delay: None,
                next: "start".to_string(),
                head: None,
                executed: 0,
                visits: BTreeMap::new(),
                retries_used: BTreeMap::new(),
            },
            retries_used: 0,
            active_duration_ms: 0,
            created_at: now,
            updated_at: now,
        }
    }

    #[tokio::test]
    async fn submit_user_prompt_validates_empty_and_preserves_run_counters_and_content() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = runtime_for_empty_state(&dir).await;
        let store = runtime.store().unwrap();
        let run = summary_test_run("run-prompt", RunStatus::Running, None);
        store.save_run(&run).await.unwrap();
        store
            .open_agent_prompt_window(AgentPromptWindow {
                window_id: "window-1".to_string(),
                run_id: run.id.clone(),
                step_record_id: "record-1".to_string(),
                step_id: run.step.next.clone(),
                role_id: "developer".to_string(),
                baseline_sequence: 0,
                applied_sequence: 0,
                opened_at: Utc::now(),
                sealed_at: None,
            })
            .await
            .unwrap();

        assert_eq!(
            runtime
                .submit_user_prompt(&run.id, "window-1", " \n\t ".to_string())
                .await
                .unwrap(),
            UserPromptSubmission::Rejected(UserPromptRejection::Empty)
        );
        let exact = "  adjust\nthis  ".to_string();
        let accepted = runtime
            .clone()
            .submit_user_prompt(&run.id, "window-1", exact.clone())
            .await
            .unwrap();
        let UserPromptSubmission::Accepted(prompt) = accepted else {
            panic!("expected durable acceptance")
        };
        assert_eq!(prompt.sequence, 1);
        assert_eq!(prompt.content, exact);
        assert_eq!(
            store.load_user_prompts(&run.id).await.unwrap(),
            vec![prompt]
        );
        assert_eq!(store.load_run(&run.id).await.unwrap(), run);
    }

    #[tokio::test]
    async fn cancellation_guard_clears_active_prompt_window() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = runtime_for_empty_state(&dir).await;
        let store = runtime.store().unwrap();
        let run = summary_test_run("run-cancel", RunStatus::Running, None);
        store.save_run(&run).await.unwrap();
        store
            .open_agent_prompt_window(AgentPromptWindow {
                window_id: "window-cancel".to_string(),
                run_id: run.id.clone(),
                step_record_id: "record-cancel".to_string(),
                step_id: run.step.next.clone(),
                role_id: "developer".to_string(),
                baseline_sequence: 0,
                applied_sequence: 0,
                opened_at: Utc::now(),
                sealed_at: None,
            })
            .await
            .unwrap();

        drop(ActiveRunCancellationGuard::new(
            store.clone(),
            run.id.clone(),
            ActiveRunClock::open(&run),
            None,
        ));

        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                let count: i64 = sqlx::query_scalar(
                    "SELECT count(*) FROM agent_prompt_windows WHERE run_id = ?",
                )
                .bind(&run.id)
                .fetch_one(store.pool())
                .await
                .unwrap();
                if count == 0 {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("cancellation cleanup should clear the active prompt window");
    }

    async fn runtime_for_topic_workflow(dir: &tempfile::TempDir, topic: &str) -> WorkflowRuntime {
        let workflow_dir = dir.path().join("topic-workflows");
        fs::create_dir(&workflow_dir).unwrap();
        fs::write(
            workflow_dir.join("aaa.lua"),
            r#"
            local start = step("start")
            start.run = function(ctx)
              return action.status { status = "next", body = "first" }
            end

            local finish = step("finish")
            finish.run = function(ctx)
              return action.status { status = "success", body = "done" }
            end

            start:on("next", finish)
            return workflow("aaa-declared", start)
            "#,
        )
        .unwrap();
        let config = RuntimeConfig {
            cwd: dir.path().to_path_buf(),
            state_dir: dir.path().join("state"),
            workflow_store: dir.path().join("state/data.db"),
            workflow_dirs: vec![workflow_dir],
            allowed_env: Vec::new(),
            allowed_cmds: None,
            agents: vec![agent("default", "unused-agent")],
            config_sets: BTreeMap::from([(
                "default".to_string(),
                RunnerLimitsConfig {
                    max_steps_per_run: 5,
                    max_visits_per_step: 5,
                    max_retries_per_run: 200,
                    max_retries_per_step: 2,
                },
            )]),
        };
        WorkflowRuntime::with_dependencies(config, mock_runtime_dependencies(Some(topic), None))
            .await
            .unwrap()
            .with_deterministic_selector()
            .with_request_topic_generation()
    }

    #[cfg(unix)]
    fn command_script(dir: &tempfile::TempDir) -> PathBuf {
        let script = dir.path().join("command-helper.sh");
        fs::write(
            &script,
            r#"#!/bin/sh
echo "command stdout: $PWD"
echo "command stderr: $1" >&2
if [ "$1" = "fail" ]; then
  exit 4
fi
exit 0
"#,
        )
        .unwrap();
        let mut permissions = fs::metadata(&script).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&script, permissions).unwrap();
        script
    }

    async fn command_output_record(runtime: &WorkflowRuntime, report: &RunReport) -> StepRecord {
        let head = report.run.step.head.as_ref().expect("completed head");
        runtime
            .store()
            .unwrap()
            .load_step_record(head)
            .await
            .unwrap()
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn command_action_runtime_enforces_allowed_cmds_before_spawn() {
        for allowed_cmds in [
            None,
            Some(Vec::new()),
            Some(vec!["printf".to_string()]),
            Some(vec!["/bin/sh".to_string()]),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let marker = dir.path().join("spawned-marker");
            let workflow_dir = dir.path().join("workflows");
            fs::create_dir(&workflow_dir).unwrap();
            fs::write(
                workflow_dir.join("aaa.lua"),
                r#"
                local command = step("command")
                command.run = function(ctx)
                  return action.command {
                    program = "/bin/sh",
                    args = { "-c", "printf spawned > spawned-marker" },
                  }
                end
                return workflow("aaa", command)
                "#,
            )
            .unwrap();
            let config = RuntimeConfig::new(
                dir.path().to_path_buf(),
                dir.path().join("state"),
                dir.path().join("state/data.db"),
                vec![workflow_dir],
                Vec::new(),
                vec![agent("default", "unused-agent")],
                BTreeMap::from([("default".to_string(), RunnerLimitsConfig::default())]),
            );
            assert!(config.allowed_cmds.is_none());
            let mut serialized = serde_json::to_value(&config).unwrap();
            assert!(serialized.get("allowed_cmds").is_none());
            if let Some(commands) = &allowed_cmds {
                serialized["allowed_cmds"] = serde_json::json!(commands);
            }
            let config: RuntimeConfig = serde_json::from_value(serialized).unwrap();
            assert_eq!(config.allowed_cmds, allowed_cmds);
            let runtime = WorkflowRuntime::new(config.with_allowed_cmds(allowed_cmds.clone()))
                .await
                .unwrap()
                .with_deterministic_selector();
            let result = runtime.start_run_with_workflow("aaa", "check").await;
            if allowed_cmds
                .as_ref()
                .is_none_or(|commands| commands.contains(&"/bin/sh".to_string()))
            {
                let report = result.unwrap();
                assert_eq!(report.run.status, RunStatus::Completed);
                assert_eq!(fs::read_to_string(&marker).unwrap(), "spawned");
                let output = command_output_record(&runtime, &report)
                    .await
                    .output
                    .unwrap();
                assert_eq!(output.fields["exit_code"], 0);
            } else {
                let error = result.unwrap_err();
                assert!(
                    matches!(error, WorkflowError::InvalidAction(ref message)
                        if message == "command \"/bin/sh\" is not permitted by allowed_cmds"),
                    "{error}"
                );
                assert!(!marker.exists(), "denied command was spawned");
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn command_action_runtime_routes_and_exposes_prev_fields() {
        let dir = tempfile::tempdir().unwrap();
        let script = command_script(&dir);
        let workflow_dir = dir.path().join("workflows");
        fs::create_dir(&workflow_dir).unwrap();
        fs::write(
            workflow_dir.join("aaa.lua"),
            format!(
                r#"
                local run_command = step("run_command")
                run_command.run = function(ctx)
                  return action.command {{
                    program = {},
                    args = {{ ctx.request }},
                    status_map = {{ ["0"] = "command_ok", ["_"] = "command_failed" }},
                  }}
                end

                local inspect = step("inspect")
                inspect.run = function(ctx)
                  return action.status {{
                    status = "success",
                    fields = {{
                      prev_action = ctx.prev.action,
                      prev_status = ctx.prev.status,
                      stdout = ctx.prev.fields.stdout,
                      stderr = ctx.prev.fields.stderr,
                      success = ctx.prev.fields.success,
                      exit_code = ctx.prev.fields.exit_code,
                    }}
                  }}
                end

                run_command:on("command_ok", inspect)
                run_command:on("command_failed", inspect)
                return workflow("aaa", run_command)
                "#,
                serde_json::to_string(&script.to_string_lossy()).unwrap()
            ),
        )
        .unwrap();
        let runtime = runtime_for_workflow_dir(&dir, workflow_dir).await;

        let success = runtime
            .start_run_with_workflow("aaa", "success")
            .await
            .unwrap();
        assert_eq!(success.run.status, RunStatus::Completed);
        let output = command_output_record(&runtime, &success)
            .await
            .output
            .unwrap();
        assert_eq!(output.fields["prev_action"], "command");
        assert_eq!(output.fields["prev_status"], "command_ok");
        assert_eq!(output.fields["success"], true);
        assert_eq!(output.fields["exit_code"], 0);
        assert!(
            output.fields["stdout"]
                .as_str()
                .unwrap()
                .contains("command stdout:")
        );
        assert!(
            output.fields["stderr"]
                .as_str()
                .unwrap()
                .contains("command stderr: success")
        );

        let failure = runtime
            .start_run_with_workflow("aaa", "fail")
            .await
            .unwrap();
        assert_eq!(failure.run.status, RunStatus::Completed);
        let output = command_output_record(&runtime, &failure)
            .await
            .output
            .unwrap();
        assert_eq!(output.fields["prev_action"], "command");
        assert_eq!(output.fields["prev_status"], "command_failed");
        assert_eq!(output.fields["success"], false);
        assert_eq!(output.fields["exit_code"], 4);
        assert!(
            output.fields["stdout"]
                .as_str()
                .unwrap()
                .contains("command stdout:")
        );
        assert!(
            output.fields["stderr"]
                .as_str()
                .unwrap()
                .contains("command stderr: fail")
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn decoded_command_json_survives_persisted_next_step() {
        let dir = tempfile::tempdir().unwrap();
        let workflow_dir = dir.path().join("workflows");
        fs::create_dir(&workflow_dir).unwrap();
        fs::write(
            workflow_dir.join("json.lua"),
            r#"
            local command = step("command")
            command.run = function(ctx)
              return action.command {
                program = "cat",
                stdin = '{"items":[true,null,42],"absent":null,"nested":{"object":{},"array":[]}}',
                timeout_ms = 5000,
              }
            end

            local decode = step("decode")
            decode.run = function(ctx)
              local output = cowboy.command.output(ctx.prev, { max_stdout_bytes = 4096 })
              assert(output.ok, output.error)
              assert(output.value.stderr == "")
              local result = cowboy.json.decode(output.value.stdout)
              assert(result.ok, result.error)
              return action.status { status = "success", fields = result.value }
            end

            local inspect = step("inspect")
            inspect.run = function(ctx)
              assert(ctx.prev.fields.items[2] == cowboy.json.null)
              assert(ctx.prev.fields.absent == cowboy.json.null)
              return action.status { status = "success", fields = { saved = ctx.prev.fields } }
            end

            command:on("success", decode)
            decode:on("success", inspect)
            return workflow("json", command)
        "#,
        )
        .unwrap();
        let runtime = runtime_for_workflow_dir(&dir, workflow_dir).await;
        let report = runtime
            .start_run_with_workflow("json", "check")
            .await
            .unwrap();
        assert_eq!(report.run.status, RunStatus::Completed);
        let output = command_output_record(&runtime, &report)
            .await
            .output
            .unwrap();
        assert_eq!(
            output.fields["saved"],
            serde_json::json!({"items":[true,null,42],"absent":null,"nested":{"object":{},"array":[]}})
        );
    }

    #[tokio::test]
    async fn delay_resumes_at_the_saved_deadline_without_a_second_visit() {
        let dir = tempfile::tempdir().unwrap();
        let mut runtime = runtime_for_inline_workflow(
            &dir,
            r#"
            local delay = step("delay")
            delay.run = function(ctx)
              return action.delay {
                duration_ms = 3000,
                status = "ready",
                fields = { requested_at = ctx.now_unix_ms },
              }
            end

            local done = step("done")
            done.run = function(ctx)
              return action.status { status = "success", fields = {
                requested_at = ctx.prev.fields.requested_at,
                started_at = ctx.prev.started_at_unix_ms,
                completed_at = ctx.prev.completed_at_unix_ms,
              } }
            end

            delay:on("ready", done)
            return workflow("aaa", delay)
            "#,
        )
        .await;
        runtime
            .config
            .config_sets
            .get_mut("default")
            .unwrap()
            .max_visits_per_step = 1;
        let config = runtime.config.clone();
        let executing = runtime.clone();
        let task =
            tokio::spawn(async move { executing.start_run_with_workflow("aaa", "wait").await });
        let (run_id, pending) = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                for entry in runtime.list_runs(None).await.unwrap() {
                    let run = runtime.load_run(&entry.run_id).await.unwrap();
                    if let Some(pending) = run.step.pending_delay {
                        assert_eq!(run.step.executed, 1);
                        assert_eq!(run.step.visits["delay"], 1);
                        return (run.id, pending);
                    }
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("delay must be persisted while the step is still running");
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        runtime.store().unwrap().close().await;

        let (started_at, due_at) = pending.timing().unwrap();
        let remaining = (due_at - Utc::now()).to_std().unwrap_or_default();
        tokio::time::sleep(remaining).await;

        let rebuilt = WorkflowRuntime::new(config).await.unwrap();
        let report = tokio::time::timeout(Duration::from_secs(2), rebuilt.resume_run(&run_id))
            .await
            .expect("an expired delay should complete without waiting again")
            .unwrap();
        assert_eq!(report.run.status, RunStatus::Completed);
        assert_eq!(report.run.step.executed, 2);
        assert_eq!(report.run.step.visits["delay"], 1);
        assert!(report.run.step.pending_delay.is_none());
        let store = rebuilt.store().unwrap();
        let done = store
            .load_step_record(report.run.step.head.as_ref().unwrap())
            .await
            .unwrap();
        let delay = store
            .load_step_record(done.prev.as_ref().unwrap())
            .await
            .unwrap();
        assert_eq!(delay.started_at, started_at);
        assert_eq!(delay.input.context["due_at"], serde_json::json!(due_at));
        let fields = done.output.unwrap().fields;
        assert_eq!(fields["requested_at"], pending.fields["requested_at"]);
        assert_eq!(fields["started_at"], started_at.timestamp_millis());
        assert!(fields["completed_at"].as_i64().unwrap() >= due_at.timestamp_millis());
    }

    async fn runtime_for_inline_workflow(dir: &tempfile::TempDir, source: &str) -> WorkflowRuntime {
        let workflow_dir = dir.path().join("workflows");
        fs::create_dir(&workflow_dir).unwrap();
        fs::write(workflow_dir.join("aaa.lua"), source).unwrap();
        runtime_for_workflow_dir(dir, workflow_dir).await
    }

    fn config_sets_with_careful(
        careful: Option<RunnerLimitsConfig>,
    ) -> BTreeMap<String, RunnerLimitsConfig> {
        let mut config_sets =
            BTreeMap::from([("default".to_string(), RunnerLimitsConfig::default())]);
        if let Some(careful) = careful {
            config_sets.insert("careful".to_string(), careful);
        }

        config_sets
    }

    fn successful_workflow(config: &str) -> String {
        format!(
            r#"
            local start = step("start")
            start.run = function(ctx) return action.status {{ status = "success" }} end
            return workflow("declared", start{config})
            "#
        )
    }

    #[tokio::test]
    async fn idle_runtime_does_not_keep_workflow_store_locked() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = runtime_for_empty_state(&dir).await;
        assert!(runtime.list_runs(None).await.unwrap().is_empty());
        let store_path = dir.path().join("state/data.db");

        let second = SqliteWorkflowStore::connect(&store_path).await.unwrap();
        assert!(second.list_runs().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn cancelling_runtime_store_wait_interrupts_contended_operation() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = runtime_for_inline_workflow(
            &dir,
            r#"
            local first = step("first")
            first.run = function(ctx) return action.status { status = "next" } end
            local second = step("second")
            second.run = function(ctx) return action.status { status = "success" } end
            first:on("next", second)
            return workflow("declared", first)
            "#,
        )
        .await;
        let started = runtime
            .start_run_with_workflow_stepwise("aaa", "do it")
            .await
            .unwrap();
        let mut holder = runtime.store.pool().acquire().await.unwrap();
        holder.execute("BEGIN IMMEDIATE").await.unwrap();
        let mut events = runtime.events().subscribe();
        let executing_runtime = runtime.clone();
        let run_id = started.run.id.clone();
        let worker = tokio::spawn(async move { executing_runtime.resume_run(&run_id).await });
        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                if matches!(
                    events.recv().await.unwrap().kind,
                    WorkflowEventKind::WorkflowStoreWaiting { .. }
                ) {
                    break;
                }
            }
        })
        .await
        .expect("runtime did not report the contended store wait");

        runtime.cancel_store_waits();
        let error = tokio::time::timeout(Duration::from_millis(250), worker)
            .await
            .expect("cancelled runtime store wait should finish promptly")
            .unwrap()
            .expect_err("cancelled store wait should fail the runtime operation");
        holder.execute("ROLLBACK").await.unwrap();

        assert!(
            error.to_string().contains("workflow store wait cancelled"),
            "{error}"
        );
        println!("EVIDENCE runtime-wait-cancel cancelled=true bounded=true");
    }

    #[tokio::test]
    async fn workflow_store_wait_event_emits_once_during_contended_resume() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = runtime_for_inline_workflow(
            &dir,
            r#"
            local first = step("first")
            first.run = function(ctx) return action.status { status = "next" } end
            local second = step("second")
            second.run = function(ctx) return action.status { status = "success" } end
            first:on("next", second)
            return workflow("declared", first)
            "#,
        )
        .await;
        let started = runtime
            .start_run_with_workflow_stepwise("aaa", "do it")
            .await
            .unwrap();
        assert_eq!(started.run.status, RunStatus::Running);
        let mut holder = runtime.store.pool().acquire().await.unwrap();
        holder.execute("BEGIN IMMEDIATE").await.unwrap();
        let mut rx = runtime.events().subscribe();
        let executing_runtime = runtime.clone();
        let run_id = started.run.id.clone();
        let task = tokio::spawn(async move { executing_runtime.resume_run(&run_id).await });
        tokio::time::sleep(Duration::from_millis(80)).await;
        holder.execute("ROLLBACK").await.unwrap();
        let report = task.await.unwrap().unwrap();
        assert_eq!(report.run.status, RunStatus::Completed);
        let mut wait_events = Vec::new();
        while let Ok(event) = rx.try_recv() {
            if let WorkflowEventKind::WorkflowStoreWaiting { message } = event.kind {
                wait_events.push((event.run_id, message));
            }
        }
        assert_eq!(wait_events.len(), 1, "{wait_events:?}");
        assert_eq!(wait_events[0].0, report.run.id);
        assert_eq!(wait_events[0].1, WORKFLOW_STORE_WAITING_MESSAGE);
        assert!(
            !wait_events[0]
                .1
                .contains(dir.path().to_string_lossy().as_ref())
        );
        println!("EVIDENCE runtime-wait-event count=1 sanitized=true");
    }

    #[tokio::test]
    async fn start_resolves_explicit_and_default_config_sets_once() {
        let dir = tempfile::tempdir().unwrap();
        let workflow_dir = dir.path().join("workflows");
        fs::create_dir(&workflow_dir).unwrap();
        fs::write(
            workflow_dir.join("explicit.lua"),
            successful_workflow(", { config_set = \"careful\" }"),
        )
        .unwrap();
        fs::write(workflow_dir.join("implicit.lua"), successful_workflow("")).unwrap();
        let careful = RunnerLimitsConfig {
            max_steps_per_run: 9,
            max_visits_per_step: 8,
            max_retries_per_run: 7,
            max_retries_per_step: 6,
        };
        let runtime = runtime_for_workflow_dir_with_config_sets(
            &dir,
            workflow_dir,
            config_sets_with_careful(Some(careful)),
        )
        .await;

        let explicit = runtime
            .start_run_with_workflow("explicit", "do it")
            .await
            .unwrap();
        assert_eq!(explicit.run.config_set.name, "careful");

        let implicit = runtime
            .start_run_with_workflow("implicit", "do it")
            .await
            .unwrap();
        assert_eq!(implicit.run.config_set.name, "default");
    }

    async fn runtime_with_config_sets(
        dir: &tempfile::TempDir,
        config_sets: BTreeMap<String, RunnerLimitsConfig>,
    ) -> WorkflowRuntime {
        WorkflowRuntime::new(RuntimeConfig {
            cwd: dir.path().to_path_buf(),
            state_dir: dir.path().join("state"),
            workflow_store: dir.path().join("state/data.db"),
            workflow_dirs: Vec::new(),
            allowed_env: Vec::new(),
            allowed_cmds: None,
            agents: vec![agent("default", "unused-agent")],
            config_sets,
        })
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn resolve_limits_uses_requested_set_when_present() {
        let dir = tempfile::tempdir().unwrap();
        let careful = RunnerLimitsConfig {
            max_steps_per_run: 9,
            max_visits_per_step: 8,
            max_retries_per_run: 7,
            max_retries_per_step: 6,
        };
        let runtime = runtime_with_config_sets(
            &dir,
            BTreeMap::from([
                ("default".to_string(), RunnerLimitsConfig::default()),
                ("careful".to_string(), careful),
            ]),
        )
        .await;

        let policy = runtime.resolve_limits("careful");
        assert_eq!(policy.name, "careful");
        assert_eq!(policy.limits, careful.into());
    }

    #[tokio::test]
    async fn resolve_limits_falls_back_to_default_when_requested_missing() {
        let dir = tempfile::tempdir().unwrap();
        let default = RunnerLimitsConfig {
            max_steps_per_run: 3,
            ..RunnerLimitsConfig::default()
        };
        let runtime =
            runtime_with_config_sets(&dir, BTreeMap::from([("default".to_string(), default)]))
                .await;

        let policy = runtime.resolve_limits("careful");
        assert_eq!(policy.name, "default");
        assert_eq!(policy.limits, default.into());
    }

    #[tokio::test]
    async fn resolve_limits_falls_back_to_builtin_default_when_all_sets_missing() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = runtime_with_config_sets(&dir, BTreeMap::new()).await;

        let policy = runtime.resolve_limits("careful");
        assert_eq!(policy.name, "default");
        assert_eq!(policy.limits, RunnerLimits::default());
    }

    #[tokio::test]
    async fn unknown_config_set_fails_before_run_persistence() {
        let dir = tempfile::tempdir().unwrap();
        let workflow_dir = dir.path().join("workflows");
        fs::create_dir(&workflow_dir).unwrap();
        fs::write(
            workflow_dir.join("unknown.lua"),
            successful_workflow(", { config_set = \"missing\" }"),
        )
        .unwrap();
        let runtime = runtime_for_workflow_dir_with_config_sets(
            &dir,
            workflow_dir,
            config_sets_with_careful(Some(RunnerLimitsConfig::default())),
        )
        .await;

        let err = runtime
            .start_run_with_workflow("unknown", "do it")
            .await
            .unwrap_err();

        let message = err.to_string();
        assert!(message.contains("workflow \"unknown\""), "{message}");
        assert!(
            message.contains("unknown config set \"missing\""),
            "{message}"
        );
        assert!(message.contains("careful, default"), "{message}");
        assert!(runtime.list_runs(None).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn changed_config_set_limits_apply_live_on_resume_and_step() {
        let dir = tempfile::tempdir().unwrap();
        let workflow_dir = dir.path().join("workflows");
        fs::create_dir(&workflow_dir).unwrap();
        fs::write(
            workflow_dir.join("multi.lua"),
            r#"
            local first = step("first")
            first.run = function(ctx) return action.status { status = "next" } end
            local second = step("second")
            second.run = function(ctx) return action.status { status = "next" } end
            local third = step("third")
            third.run = function(ctx) return action.status { status = "success" } end
            first:on("next", second)
            second:on("next", third)
            return workflow("multi", first, { config_set = "careful" })
            "#,
        )
        .unwrap();
        let original = RunnerLimitsConfig {
            max_steps_per_run: 5,
            max_visits_per_step: 5,
            max_retries_per_run: 5,
            max_retries_per_step: 2,
        };
        let creator = runtime_for_workflow_dir_with_config_sets(
            &dir,
            workflow_dir.clone(),
            config_sets_with_careful(Some(original)),
        )
        .await;
        let run_a = creator
            .start_run_with_workflow_stepwise("multi", "do it")
            .await
            .unwrap();
        assert_eq!(run_a.run.step.executed, 1);
        assert_eq!(run_a.run.step.next, "second");
        let run_b = creator
            .start_run_with_workflow_stepwise("multi", "do it")
            .await
            .unwrap();
        assert_eq!(run_b.run.step.executed, 1);
        assert_eq!(run_b.run.step.next, "second");

        // A second runtime whose `careful` set lowers the step ceiling to 1.
        let changed = RunnerLimitsConfig {
            max_steps_per_run: 1,
            ..original
        };
        let resumed_runtime = runtime_for_workflow_dir_with_config_sets(
            &dir,
            workflow_dir,
            config_sets_with_careful(Some(changed)),
        )
        .await;

        // Run A: `step_run` applies the lowered live limit and is blocked.
        let stepped_err = resumed_runtime.step_run(&run_a.run.id).await.unwrap_err();
        assert!(
            stepped_err
                .to_string()
                .contains("run exceeded max step count (1)"),
            "{stepped_err}"
        );
        let loaded_a = resumed_runtime.load_run(&run_a.run.id).await.unwrap();
        assert!(matches!(loaded_a.status, RunStatus::Failed { .. }));
        assert_eq!(loaded_a.step.next, "second");
        assert_eq!(loaded_a.step.executed, 1);

        // Run B: `resume_run` applies the same lowered live limit and is blocked.
        let resumed_err = resumed_runtime.resume_run(&run_b.run.id).await.unwrap_err();
        assert!(
            resumed_err
                .to_string()
                .contains("run exceeded max step count (1)"),
            "{resumed_err}"
        );
        let loaded_b = resumed_runtime.load_run(&run_b.run.id).await.unwrap();
        assert!(matches!(loaded_b.status, RunStatus::Failed { .. }));
        assert_eq!(loaded_b.step.next, "second");
        assert_eq!(loaded_b.step.executed, 1);
    }

    #[tokio::test]
    async fn deleted_set_input_and_resolve_fall_back_to_default_limits() {
        let dir = tempfile::tempdir().unwrap();
        let workflow_dir = dir.path().join("workflows");
        fs::create_dir(&workflow_dir).unwrap();
        fs::write(
            workflow_dir.join("input.lua"),
            r#"
            local ask = step("ask")
            ask.run = function(ctx)
              return action.wait_for_input { id = "approval", message = "Approve?", choices = { yes = "Approve" } }
            end
            local done = step("done")
            done.run = function(ctx) return action.status { status = "success" } end
            ask:on("provided", done)
            return workflow("input", ask, { config_set = "careful" })
            "#,
        )
        .unwrap();
        fs::write(
            workflow_dir.join("resolve.lua"),
            r#"
            local broken = step("broken")
            broken.run = function(ctx) return action.fail { reason = "broken" } end
            local done = step("done")
            done.run = function(ctx) return action.status { status = "success" } end
            broken:on("fixed", done)
            return workflow("resolve", broken, { config_set = "careful" })
            "#,
        )
        .unwrap();
        let current_default = RunnerLimitsConfig {
            max_steps_per_run: 2,
            ..RunnerLimitsConfig::default()
        };
        let careful = RunnerLimitsConfig {
            max_steps_per_run: 2,
            ..RunnerLimitsConfig::default()
        };
        let creator = runtime_for_workflow_dir_with_config_sets(
            &dir,
            workflow_dir.clone(),
            BTreeMap::from([
                ("default".to_string(), current_default),
                ("careful".to_string(), careful),
            ]),
        )
        .await;
        let waiting = creator
            .start_run_with_workflow("input", "do it")
            .await
            .unwrap();
        assert!(matches!(
            waiting.run.status,
            RunStatus::WaitingForInput { .. }
        ));
        assert_eq!(waiting.run.step.executed, 1);
        let waiting_head = waiting.run.step.head.clone();
        let failed = creator
            .start_run_with_workflow("resolve", "do it")
            .await
            .unwrap();
        assert!(matches!(failed.run.status, RunStatus::Failed { .. }));
        assert_eq!(failed.run.step.executed, 1);
        let failed_head = failed.run.step.head.clone();

        // A second runtime that DELETES `careful` and lowers `default` to a
        // one-step ceiling. Live resolution falls back to `default` limit 1,
        // which blocks executing the next `done` step (careful's 2 would have
        // completed both).
        let lowered_default = RunnerLimitsConfig {
            max_steps_per_run: 1,
            ..RunnerLimitsConfig::default()
        };
        let without_careful = runtime_for_workflow_dir_with_config_sets(
            &dir,
            workflow_dir,
            BTreeMap::from([("default".to_string(), lowered_default)]),
        )
        .await;
        let store = without_careful.store().unwrap();

        let provided_err = without_careful
            .provide_input_run(&waiting.run.id, "approval", "yes")
            .await
            .unwrap_err();
        assert!(
            provided_err
                .to_string()
                .contains("run exceeded max step count (1)"),
            "{provided_err}"
        );
        let loaded_provided = without_careful.load_run(&waiting.run.id).await.unwrap();
        assert!(matches!(loaded_provided.status, RunStatus::Failed { .. }));
        assert_ne!(loaded_provided.status, RunStatus::Completed);
        assert_eq!(loaded_provided.step.next, "done");
        assert_eq!(loaded_provided.step.executed, 1);
        assert_ne!(loaded_provided.step.head, waiting_head);
        let input_record = store
            .load_step_record(loaded_provided.step.head.as_ref().unwrap())
            .await
            .unwrap();
        assert_eq!(input_record.step, "ask");
        assert_eq!(input_record.output.unwrap().fields["input"], "yes");

        let options = without_careful
            .resolution_options(&failed.run.id)
            .await
            .unwrap();
        assert!(
            options
                .statuses
                .iter()
                .any(|status| status.status == "fixed")
        );
        let resolved_err = without_careful
            .resolve_run(&failed.run.id, "fixed", None, None)
            .await
            .unwrap_err();
        assert!(
            resolved_err
                .to_string()
                .contains("run exceeded max step count (1)"),
            "{resolved_err}"
        );
        let loaded_resolve = without_careful.load_run(&failed.run.id).await.unwrap();
        assert!(matches!(loaded_resolve.status, RunStatus::Failed { .. }));
        assert_ne!(loaded_resolve.status, RunStatus::Completed);
        assert_eq!(loaded_resolve.step.next, "done");
        assert_eq!(loaded_resolve.step.executed, 1);
        assert_ne!(loaded_resolve.step.head, failed_head);
        let resolve_record = store
            .load_step_record(loaded_resolve.step.head.as_ref().unwrap())
            .await
            .unwrap();
        assert_eq!(resolve_record.action, "manual_resolution");
    }

    fn prompt_workflow_source() -> &'static str {
        r#"
        local ask = step("ask")
        ask.run = function(ctx)
          return action.wait_for_input { id = "approval", message = "Approve?", choices = { yes = "Approve", no = "Reject" }, fields = { carried = "ok" } }
        end

        local decide = step("decide")
        decide.run = function(ctx)
          local total = 0
          for i = 1, 5000000 do total = total + i end
          local fields = (ctx.prev and ctx.prev.fields) or {}
          return action.status { status = tostring(fields.input), fields = { input = fields.input, carried = fields.carried, total = tostring(total) }, body = "decided" }
        end

        local done = step("done")
        done.run = function(ctx)
          return action.status { status = "success", body = "done" }
        end

        ask:on("provided", decide)
        decide:on("yes", done)
        return workflow("aaa", ask)
        "#
    }

    #[tokio::test]
    async fn cancellation_guard_closes_active_window_when_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = runtime_for_empty_state(&dir).await;
        let store = runtime.store().unwrap();
        let mut run = summary_test_run("run-cancel", RunStatus::Running, None);
        let started_at = Utc::now() - chrono::Duration::hours(1);
        run.created_at = started_at;
        run.updated_at = started_at;
        run.active_duration_ms = 7;
        store.save_run(&run).await.unwrap();
        let window_started_at = Utc::now() - chrono::Duration::milliseconds(25);
        let active_clock = ActiveRunClock::open_at(&run, window_started_at);

        drop(ActiveRunCancellationGuard::new(
            store.clone(),
            run.id.clone(),
            active_clock,
            None,
        ));
        let stored = tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                let stored = store.load_run(&run.id).await.unwrap();
                if stored.active_duration_ms >= 32 {
                    break stored;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("cancellation cleanup should persist active duration");
        assert!(
            stored.active_duration_ms >= 32,
            "cancel cleanup should add the open active window: {stored:#?}"
        );
        assert!(
            stored.active_duration_ms < 60_000,
            "cancel cleanup should not charge the full wall-clock age: {stored:#?}"
        );
    }

    #[tokio::test]
    async fn cancellation_cleanup_retains_run_lock_until_persistence_finishes() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = runtime_for_empty_state(&dir).await;
        let store = runtime.store().unwrap();
        let run_id = "run-00000000-0000-0000-0000-000000000001";
        let mut run = summary_test_run(run_id, RunStatus::Running, None);
        run.active_duration_ms = 0;
        store.save_run(&run).await.unwrap();
        let run_guard = runtime.run_locks.acquire(run_id).unwrap();

        drop(ActiveRunCancellationGuard::new(
            store.clone(),
            run_id.to_string(),
            ActiveRunClock::open_at(&run, Utc::now() - chrono::Duration::milliseconds(25)),
            Some(run_guard),
        ));

        assert!(
            runtime.run_locks.acquire(run_id).is_err(),
            "cleanup must retain the run lock while its async writes are pending"
        );
        let reacquired = tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                if let Ok(guard) = runtime.run_locks.acquire(run_id) {
                    break guard;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("cleanup should release the run lock after persistence");
        drop(reacquired);
        assert!(
            store.load_run(run_id).await.unwrap().active_duration_ms >= 25,
            "cleanup must persist active duration before releasing the run lock"
        );
        println!("EVIDENCE runtime-cancel lock_retained_until_persisted=true");
    }

    async fn persist_run_active_duration(
        runtime: &WorkflowRuntime,
        run_id: &str,
        active_duration_ms: u64,
        created_at: chrono::DateTime<Utc>,
    ) -> Run {
        let store = runtime.store().unwrap();
        let mut run = store.load_run(run_id).await.unwrap();
        run.created_at = created_at;
        run.updated_at = created_at;
        run.active_duration_ms = active_duration_ms;
        store.save_run(&run).await.unwrap();
        run
    }
    fn first_run_started_topic(report: &RunReport) -> Option<&str> {
        report.events.iter().find_map(|event| match &event.kind {
            WorkflowEventKind::RunStarted { request_topic, .. } => request_topic.as_deref(),
            _ => None,
        })
    }

    #[tokio::test]
    async fn run_summary_legacy_workflow_run_json_defaults_missing_request_topic() {
        let mut raw = serde_json::to_value(summary_test_run(
            "legacy-run",
            RunStatus::Running,
            Some("discarded topic"),
        ))
        .unwrap();
        let object = raw.as_object_mut().unwrap();
        assert!(object.remove("request_topic").is_some());

        let run: Run = serde_json::from_value(raw).unwrap();

        assert_eq!(run.id, "legacy-run");
        assert_eq!(run.request_topic, None);
        assert_eq!(run.status, RunStatus::Running);
    }

    #[tokio::test]
    async fn run_summary_list_runs_projects_structured_status_detail_for_every_status() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = runtime_for_empty_state(&dir).await;
        let store = runtime.store().unwrap();
        let waiting = RunStatus::WaitingForInput {
            step: "review".to_string(),
            input_id: "approval".to_string(),
            message: "Approve deployment?".to_string(),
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
            resume_callback: ResumeCallback::new(
                "wait_for_input",
                serde_json::json!({ "input_id": "approval" }),
            )
            .unwrap(),
        };
        let cases = vec![
            (
                "running-run",
                RunStatus::Running,
                serde_json::json!({
                    "state": "running",
                    "reason": null,
                    "waiting_step": null,
                    "input_id": null,
                    "message": null,
                    "choices": [],
                }),
            ),
            (
                "completed-run",
                RunStatus::Completed,
                serde_json::json!({
                    "state": "completed",
                    "reason": null,
                    "waiting_step": null,
                    "input_id": null,
                    "message": null,
                    "choices": [],
                }),
            ),
            (
                "failed-run",
                RunStatus::Failed {
                    reason: "agent exited 2".to_string(),
                },
                serde_json::json!({
                    "state": "failed",
                    "reason": "agent exited 2",
                    "waiting_step": null,
                    "input_id": null,
                    "message": null,
                    "choices": [],
                }),
            ),
            (
                "cancelled-run",
                RunStatus::Cancelled,
                serde_json::json!({
                    "state": "cancelled",
                    "reason": null,
                    "waiting_step": null,
                    "input_id": null,
                    "message": null,
                    "choices": [],
                }),
            ),
            (
                "waiting-run",
                waiting,
                serde_json::json!({
                    "state": "waiting_for_input",
                    "reason": null,
                    "waiting_step": "review",
                    "input_id": "approval",
                    "message": "Approve deployment?",
                    "choices": [
                        { "key": "yes", "description": "Approve" },
                        { "key": "no", "description": "Reject" },
                    ],
                }),
            ),
        ];
        for (run_id, status, _) in &cases {
            let run = summary_test_run(run_id, status.clone(), None);
            store.save_run(&run).await.unwrap();
        }

        let summaries = runtime.list_runs(None).await.unwrap();

        for (run_id, _, expected_detail) in cases {
            let summary = summaries
                .iter()
                .find(|summary| summary.run_id == run_id)
                .unwrap_or_else(|| panic!("missing summary for {run_id}"));
            assert_eq!(
                serde_json::to_value(&summary.status_detail).unwrap(),
                expected_detail,
                "{run_id}"
            );
            let rendered_detail = serde_json::to_string(&summary.status_detail).unwrap();
            for debug_fragment in ["WaitingForInput {", "Failed {", "resume_callback"] {
                assert!(
                    !rendered_detail.contains(debug_fragment),
                    "{run_id} rendered status detail with Rust Debug fragment {debug_fragment:?}: {rendered_detail}"
                );
            }
        }
    }

    #[tokio::test]
    async fn list_runs_filters_by_partial_run_id() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = runtime_for_empty_state(&dir).await;
        let store = runtime.store().unwrap();
        for run in [
            summary_test_run(
                "alpha-wait-run",
                RunStatus::WaitingForInput {
                    step: "review".to_string(),
                    input_id: "approval".to_string(),
                    message: "Approve?".to_string(),
                    choices: Vec::new(),
                    resume_callback: ResumeCallback::new(
                        "wait_for_input",
                        serde_json::json!({ "input_id": "approval" }),
                    )
                    .unwrap(),
                },
                Some("Approve release"),
            ),
            summary_test_run(
                "beta-completed-run",
                RunStatus::Completed,
                Some("Ship release"),
            ),
            summary_test_run(
                "gamma-running-run",
                RunStatus::Running,
                Some("Keep working"),
            ),
        ] {
            store.save_run(&run).await.unwrap();
        }

        let mut all_ids = runtime
            .list_runs(None)
            .await
            .unwrap()
            .into_iter()
            .map(|summary| summary.run_id)
            .collect::<Vec<_>>();
        all_ids.sort();
        assert_eq!(
            all_ids,
            vec!["alpha-wait-run", "beta-completed-run", "gamma-running-run"]
        );

        let filtered = runtime.list_runs(Some("wait")).await.unwrap();
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].run_id, "alpha-wait-run");
        assert_eq!(
            filtered[0].started_at,
            Some(store.load_run("alpha-wait-run").await.unwrap().created_at)
        );
        assert_eq!(filtered[0].topic.as_deref(), Some("Approve release"));
        assert_eq!(filtered[0].workflow_name, "aaa");
        assert_eq!(
            filtered[0].status_detail.state,
            RunStatusState::WaitingForInput
        );
        assert_eq!(filtered[0].current_step, "start");
        assert_eq!(filtered[0].head_step, None);

        let no_matches = runtime.list_runs(Some("WAIT")).await.unwrap();
        assert!(no_matches.is_empty());
    }

    #[tokio::test]
    async fn list_runs_reads_persisted_head_summaries_without_full_runs() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = runtime_for_empty_state(&dir).await;
        let store = runtime.store().unwrap();
        let mut expected_started_at = None;

        for index in 0..100 {
            let mut run = summary_test_run(
                &format!("run-bulk-{index:04}"),
                RunStatus::Completed,
                Some(&format!("Bulk run {index}")),
            );
            run.created_at = chrono::DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
                .unwrap()
                .to_utc()
                + chrono::Duration::seconds(index.into());
            if index == 42 {
                expected_started_at = Some(run.created_at);
            }
            let head = RunHead::from_run(&run);
            sqlx::query("INSERT INTO run_heads(run_id, data) VALUES(?, ?)")
                .bind(&run.id)
                .bind(serde_json::to_vec(&head).unwrap())
                .execute(store.pool())
                .await
                .unwrap();
        }

        let summaries = runtime.list_runs(None).await.unwrap();

        assert_eq!(summaries.len(), 100);
        let summary = summaries
            .iter()
            .find(|summary| summary.run_id == "run-bulk-0042")
            .expect("persisted run-head summary");
        assert_eq!(summary.topic.as_deref(), Some("Bulk run 42"));
        assert_eq!(summary.workflow_name, "aaa");
        assert_eq!(summary.started_at, expected_started_at);
        println!("EVIDENCE runtime-list source=heads full_run_loads=0");
    }

    #[tokio::test]
    async fn list_runs_recovers_legacy_summary_timestamp_from_matching_full_run() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = runtime_for_empty_state(&dir).await;
        let store = runtime.store().unwrap();
        let run = summary_test_run(
            "legacy-summary-run",
            RunStatus::Completed,
            Some("Legacy summary"),
        );
        let expected_started_at = run.created_at;
        store.save_run(&run).await.unwrap();
        let mut head = RunHead::from_run(&run);
        head.summary.as_mut().unwrap().created_at = None;
        sqlx::query("UPDATE run_heads SET data = ? WHERE run_id = ?")
            .bind(serde_json::to_vec(&head).unwrap())
            .bind(&run.id)
            .execute(store.pool())
            .await
            .unwrap();

        let summary = runtime
            .list_runs(Some("legacy-summary"))
            .await
            .unwrap()
            .into_iter()
            .next()
            .expect("legacy summary");

        assert_eq!(summary.started_at, Some(expected_started_at));
        assert_eq!(summary.topic.as_deref(), Some("Legacy summary"));
    }

    #[tokio::test]
    async fn list_runs_retains_legacy_summary_when_full_run_is_missing() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = runtime_for_empty_state(&dir).await;
        let store = runtime.store().unwrap();
        let run = summary_test_run(
            "missing-legacy-run",
            RunStatus::Completed,
            Some("Missing legacy run"),
        );
        let mut head = RunHead::from_run(&run);
        head.summary.as_mut().unwrap().created_at = None;
        sqlx::query("INSERT INTO run_heads(run_id, data) VALUES(?, ?)")
            .bind(&run.id)
            .bind(serde_json::to_vec(&head).unwrap())
            .execute(store.pool())
            .await
            .unwrap();

        let summary = runtime
            .list_runs(Some("missing-legacy"))
            .await
            .unwrap()
            .into_iter()
            .next()
            .expect("legacy summary without full run");

        assert_eq!(summary.started_at, None);
        assert_eq!(summary.topic.as_deref(), Some("Missing legacy run"));
    }

    #[tokio::test]
    async fn run_summary_start_run_persists_generated_topic_on_run_and_list_summary() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = runtime_for_topic_workflow(&dir, "Persisted generated topic").await;

        let report = runtime.start_run("add a health endpoint").await.unwrap();
        let run_id = report.run.id.clone();

        assert_eq!(
            report.run.request_topic.as_deref(),
            Some("Persisted generated topic")
        );
        let persisted = runtime.load_run(&run_id).await.unwrap();
        assert_eq!(
            persisted.request_topic.as_deref(),
            Some("Persisted generated topic")
        );
        runtime.persist_events(&run_id, &[]).unwrap();
        let summary = runtime
            .list_runs(None)
            .await
            .unwrap()
            .into_iter()
            .find(|summary| summary.run_id == run_id)
            .expect("run summary");
        assert_eq!(summary.topic.as_deref(), Some("Persisted generated topic"));
    }

    #[tokio::test]
    async fn run_summary_list_runs_backfills_topic_from_persisted_run_started_event() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = runtime_for_empty_state(&dir).await;
        let run = summary_test_run("legacy-event-run", RunStatus::Completed, None);
        let run_id = run.id.clone();
        let store = runtime.store().unwrap();
        store.save_run(&run).await.unwrap();
        let mut head = run_head(&run);
        head.summary = None;
        sqlx::query("UPDATE run_heads SET data = ? WHERE run_id = ?")
            .bind(serde_json::to_vec(&head).unwrap())
            .bind(&run.id)
            .execute(store.pool())
            .await
            .unwrap();
        runtime
            .persist_events(
                &run.id,
                &[WorkflowEvent::run_started_with_topic(
                    &run,
                    Some("Recovered event topic".to_string()),
                )],
            )
            .unwrap();

        let summary = runtime
            .list_runs(None)
            .await
            .unwrap()
            .into_iter()
            .find(|summary| summary.run_id == run_id)
            .expect("run summary");

        assert_eq!(summary.topic.as_deref(), Some("Recovered event topic"));
        assert_eq!(runtime.load_run(&run_id).await.unwrap().request_topic, None);
    }

    #[tokio::test]
    async fn start_run_attaches_generated_topic_to_runner_event() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = runtime_for_topic_workflow(&dir, "Add health route").await;

        let report = runtime.start_run("add a /healthz route").await.unwrap();

        assert_eq!(first_run_started_topic(&report), Some("Add health route"));
    }

    #[tokio::test]
    async fn start_run_stepwise_attaches_generated_topic_to_runner_event() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = runtime_for_topic_workflow(&dir, "Plan implementation").await;

        let report = runtime
            .start_run_stepwise("plan implementation")
            .await
            .unwrap();

        assert_eq!(report.run.status, RunStatus::Running);
        assert_eq!(
            first_run_started_topic(&report),
            Some("Plan implementation")
        );
    }

    #[tokio::test]
    async fn start_run_with_workflow_attaches_generated_topic_to_runner_event() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = runtime_for_topic_workflow(&dir, "Review branch").await;

        let report = runtime
            .start_run_with_workflow("aaa", "review branch")
            .await
            .unwrap();

        assert_eq!(report.run.workflow.name, "aaa");
        assert_eq!(first_run_started_topic(&report), Some("Review branch"));
    }

    #[tokio::test]
    async fn start_run_with_workflow_stepwise_attaches_generated_topic_to_runner_event() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = runtime_for_topic_workflow(&dir, "Scoped fix").await;

        let report = runtime
            .start_run_with_workflow_stepwise("aaa", "fix scoped issue")
            .await
            .unwrap();

        assert_eq!(report.run.status, RunStatus::Running);
        assert_eq!(first_run_started_topic(&report), Some("Scoped fix"));
    }

    #[tokio::test]
    async fn resume_run_restores_persisted_request_topic_in_run_started_event() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = runtime_for_topic_workflow(&dir, "Initial topic").await;
        let start = runtime.start_run_stepwise("do first step").await.unwrap();

        assert_eq!(start.run.request_topic.as_deref(), Some("Initial topic"));
        assert_eq!(
            runtime
                .load_run(&start.run.id)
                .await
                .unwrap()
                .request_topic
                .as_deref(),
            Some("Initial topic")
        );

        let report = runtime.resume_run(&start.run.id).await.unwrap();

        assert_eq!(report.run.status, RunStatus::Completed);
        assert_eq!(first_run_started_topic(&report), Some("Initial topic"));
    }

    #[tokio::test]
    async fn step_run_restores_persisted_request_topic_in_run_started_event() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = runtime_for_topic_workflow(&dir, "Step topic").await;
        let start = runtime.start_run_stepwise("do first step").await.unwrap();

        assert_eq!(start.run.request_topic.as_deref(), Some("Step topic"));

        let report = runtime.step_run(&start.run.id).await.unwrap();

        assert_eq!(report.run.status, RunStatus::Completed);
        assert_eq!(first_run_started_topic(&report), Some("Step topic"));
    }

    #[tokio::test]
    async fn step_run_closes_active_window_without_counting_idle_before_next_step() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = runtime_for_inline_workflow(
            &dir,
            r#"
            local start = step("start")
            start.run = function(ctx)
              return action.status { status = "next", body = "first" }
            end

            local middle = step("middle")
            middle.run = function(ctx)
              local total = 0
              for i = 1, 5000000 do total = total + i end
              return action.status { status = "more", fields = { total = tostring(total) }, body = "middle" }
            end

            local finish = step("finish")
            finish.run = function(ctx)
              return action.status { status = "success", body = "done" }
            end

            start:on("next", middle)
            middle:on("more", finish)
            return workflow("aaa", start)
            "#,
        ).await;
        let start = runtime.start_run_stepwise("request").await.unwrap();
        assert_eq!(start.run.status, RunStatus::Running);
        assert_eq!(start.run.step.next, "middle");

        let active_before_idle_ms = 2_000;
        persist_run_active_duration(
            &runtime,
            &start.run.id,
            active_before_idle_ms,
            Utc::now() - chrono::Duration::hours(1),
        )
        .await;

        let report = runtime.step_run(&start.run.id).await.unwrap();

        assert_eq!(report.run.status, RunStatus::Running);
        assert_eq!(report.run.step.next, "finish");
        let stored = runtime.load_run(&start.run.id).await.unwrap();
        assert_eq!(stored.active_duration_ms, report.run.active_duration_ms);
        assert!(
            stored.active_duration_ms > active_before_idle_ms,
            "active time must include the current step's execution window: {stored:#?}"
        );
        assert!(
            stored.active_duration_ms < active_before_idle_ms + 60_000,
            "idle wall-clock gap must not be charged as active time: {stored:#?}"
        );
        let max_event_active_ms = report
            .events
            .iter()
            .map(|event| event.run_active_duration_ms.expect("active event duration"))
            .max()
            .expect("step_run should emit lifecycle events");
        assert!(max_event_active_ms >= active_before_idle_ms);
        assert!(
            max_event_active_ms <= stored.active_duration_ms,
            "stored active duration should close after the emitted lifecycle events"
        );
    }

    #[tokio::test]
    async fn provide_input_run_counts_resume_execution_without_counting_wait_time() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = runtime_for_inline_workflow(&dir, prompt_workflow_source()).await;
        let start = runtime.start_run("request").await.unwrap();
        assert!(matches!(
            start.run.status,
            RunStatus::WaitingForInput { .. }
        ));

        let active_before_wait_ms = 3_000;
        persist_run_active_duration(
            &runtime,
            &start.run.id,
            active_before_wait_ms,
            Utc::now() - chrono::Duration::hours(1),
        )
        .await;

        let report = runtime
            .provide_input_run(&start.run.id, "approval", "yes")
            .await
            .unwrap();

        assert_eq!(report.run.status, RunStatus::Completed);
        let stored = runtime.load_run(&start.run.id).await.unwrap();
        assert_eq!(stored.active_duration_ms, report.run.active_duration_ms);
        assert!(
            stored.active_duration_ms > active_before_wait_ms,
            "active time must include input/resume execution: {stored:#?}"
        );
        assert!(
            stored.active_duration_ms < active_before_wait_ms + 60_000,
            "prompt wait gap must not be charged as active time: {stored:#?}"
        );
        for event in &report.events {
            let active_ms = event
                .run_active_duration_ms
                .expect("input/resume event active duration");
            assert!(active_ms >= active_before_wait_ms, "{event:#?}");
            assert!(
                active_ms < active_before_wait_ms + 60_000,
                "prompt wait gap must not be charged to events: {event:#?}"
            );
        }
    }

    #[tokio::test]
    async fn duplicate_input_delivery_is_rejected_without_a_new_record() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = runtime_for_inline_workflow(&dir, prompt_workflow_source()).await;
        let start = runtime.start_run("request").await.unwrap();
        let first = runtime
            .provide_input_run(&start.run.id, "approval", "yes")
            .await
            .unwrap();
        assert_eq!(first.run.status, RunStatus::Completed);
        let completed = runtime.load_run(&start.run.id).await.unwrap();
        let completed_head = completed.step.head.clone();

        let duplicate_err = runtime
            .provide_input_run(&start.run.id, "approval", "yes")
            .await
            .unwrap_err();
        assert!(
            duplicate_err.to_string().contains("not waiting for input"),
            "{duplicate_err}"
        );

        let unchanged = runtime.load_run(&start.run.id).await.unwrap();
        assert_eq!(unchanged.status, RunStatus::Completed);
        assert_eq!(unchanged.step.head, completed_head);
        assert_eq!(unchanged.step.executed, completed.step.executed);
    }

    #[tokio::test]
    async fn invalid_input_deliveries_do_not_advance_active_duration() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = runtime_for_inline_workflow(&dir, prompt_workflow_source()).await;
        let start = runtime.start_run("request").await.unwrap();
        assert!(matches!(
            start.run.status,
            RunStatus::WaitingForInput { .. }
        ));
        let unchanged_active_ms = 4_000;
        persist_run_active_duration(
            &runtime,
            &start.run.id,
            unchanged_active_ms,
            Utc::now() - chrono::Duration::hours(1),
        )
        .await;

        let err = runtime
            .provide_input_run(&start.run.id, "other-prompt", "yes")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("prompt"), "{err}");
        assert_eq!(
            runtime
                .load_run(&start.run.id)
                .await
                .unwrap()
                .active_duration_ms,
            unchanged_active_ms
        );

        let err = runtime
            .provide_input_run(&start.run.id, "approval", "maybe")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("choice"), "{err}");
        assert_eq!(
            runtime
                .load_run(&start.run.id)
                .await
                .unwrap()
                .active_duration_ms,
            unchanged_active_ms
        );
    }

    #[tokio::test]
    async fn invalid_manual_resolution_does_not_advance_active_duration() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = runtime_for_agent_workflow(
            &dir,
            None,
            vec![agent("default", "definitely-missing-agent")],
        )
        .await;
        runtime.start_run("do it").await.unwrap_err();
        let run_id = runtime.list_runs(None).await.unwrap()[0].run_id.clone();
        let unchanged_active_ms = 5_000;
        persist_run_active_duration(
            &runtime,
            &run_id,
            unchanged_active_ms,
            Utc::now() - chrono::Duration::hours(1),
        )
        .await;

        let err = runtime
            .resolve_run(
                &run_id,
                "nope",
                Some(serde_json::json!({ "summary": "done" })),
                None,
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Valid statuses"), "{err}");
        assert_eq!(
            runtime.load_run(&run_id).await.unwrap().active_duration_ms,
            unchanged_active_ms
        );

        let err = runtime
            .resolve_run(&run_id, "success", None, None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("summary"), "{err}");
        assert_eq!(
            runtime.load_run(&run_id).await.unwrap().active_duration_ms,
            unchanged_active_ms
        );
    }

    #[tokio::test]
    async fn failed_runner_events_are_persisted_with_active_duration() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = runtime_for_agent_workflow(
            &dir,
            None,
            vec![agent("default", "definitely-missing-agent")],
        )
        .await;

        let err = runtime.start_run("do it").await.unwrap_err();
        assert!(
            err.to_string().contains("definitely-missing-agent"),
            "{err}"
        );
        let run_id = runtime.list_runs(None).await.unwrap()[0].run_id.clone();
        let events = runtime.load_events(&run_id).unwrap();

        assert!(
            events
                .iter()
                .any(|event| matches!(event.kind, WorkflowEventKind::RunFailed { .. })),
            "{events:#?}"
        );
        assert!(
            events
                .iter()
                .any(|event| matches!(event.kind, WorkflowEventKind::StepStarted { .. })),
            "{events:#?}"
        );
        assert!(
            events
                .iter()
                .all(|event| event.run_active_duration_ms.is_some()),
            "{events:#?}"
        );
        println!("EVIDENCE runtime-events persisted=true active_duration=true");
    }

    #[tokio::test]
    async fn starts_builtin_workflow_until_agent_call_attempts_backend() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = WorkflowRuntime::new(RuntimeConfig {
            cwd: dir.path().to_path_buf(),
            state_dir: dir.path().join("state"),
            workflow_store: dir.path().join("state/data.db"),
            workflow_dirs: Vec::new(),
            allowed_env: Vec::new(),
            allowed_cmds: None,
            agents: vec![AgentRuntimeConfig {
                name: "default".to_string(),
                command: "definitely-missing-agent-command".to_string(),
                args: Vec::new(),
                backend: DEFAULT_BACKEND_KIND.to_string(),
                model: Some(ModelInfo::default()),
                access: AgentAccess::default(),
                allowed_env: Vec::new(),
                watchdog: AgentWatchdogRuntimeConfig::default(),
                startup_readiness: None,
            }],
            config_sets: BTreeMap::from([(
                "default".to_string(),
                RunnerLimitsConfig {
                    max_steps_per_run: 5,
                    max_visits_per_step: 5,
                    max_retries_per_run: 200,
                    max_retries_per_step: 2,
                },
            )]),
        })
        .await
        .unwrap()
        .with_deterministic_selector();

        let err = runtime.start_run("do it").await.unwrap_err();
        // A missing agent command is retried until the snapshotted per-step
        // budget is exhausted, then reported as a distinct policy failure.
        assert!(err.to_string().contains("exhausted retry budget for step"));
        assert_eq!(runtime.list_runs(None).await.unwrap().len(), 1);
        // The give-up path persists a clean Failed status for later resolution.
        let run = runtime
            .load_run(&runtime.list_runs(None).await.unwrap()[0].run_id)
            .await
            .unwrap();
        assert!(matches!(run.status, RunStatus::Failed { .. }));
        assert_eq!(run.retries_used, 2);
        assert_eq!(run.step.retries_used.values().copied().sum::<u32>(), 2);
    }

    #[tokio::test]
    async fn resolution_field_guidance_quotes_boundary_names() {
        let fields = vec![
            "-review".to_string(),
            " review ".to_string(),
            "quote ' $(printf unsafe)".to_string(),
        ];

        assert_eq!(
            resolution_field_arguments(&fields),
            r#"--field '-review=...' --field ' review =...' --field 'quote '"'"' $(printf unsafe)=...'"#
        );
    }

    #[tokio::test]
    async fn resolution_options_discovers_statuses_and_required_fields() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = runtime_for_agent_workflow(
            &dir,
            None,
            vec![agent("default", "definitely-missing-agent")],
        )
        .await;

        // Fails on the agent step and persists a resolvable Failed run.
        runtime.start_run("do it").await.unwrap_err();
        let run_id = runtime.list_runs(None).await.unwrap()[0].run_id.clone();

        let options = runtime.resolution_options(&run_id).await.unwrap();
        assert_eq!(options.failed_step, "start");
        assert!(options.failure_reason.is_some());
        // The step has no transitions, so only the implicit `success` is offered.
        let success = options
            .statuses
            .iter()
            .find(|s| s.status == "success")
            .expect("success option");
        // Required fields are recovered from the agent action's OutputSpec.
        assert_eq!(success.required_fields, vec!["summary".to_string()]);
        assert_eq!(
            success.optional_fields,
            vec![
                "rca_doc".to_string(),
                "repro_test".to_string(),
                "validation_doc".to_string(),
            ]
        );

        // Resolving without the required field is a clear, actionable error.
        let err = runtime
            .resolve_run(&run_id, "success", None, None)
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("requires field(s): \"summary\". Provide them via --field 'summary=...'"),
            "{err}"
        );

        // An unroutable status lists the valid options.
        let err = runtime
            .resolve_run(&run_id, "nope", None, None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Valid statuses"), "{err}");
        assert!(err.to_string().contains("success"), "{err}");

        // Optional fields may be omitted during manual resolution.
        let resolved = runtime
            .resolve_run(
                &run_id,
                "success",
                Some(serde_json::json!({ "summary": "manually resolved" })),
                None,
            )
            .await
            .unwrap();
        assert_eq!(resolved.run.status, RunStatus::Completed);
    }

    #[tokio::test]
    async fn resolve_run_restores_persisted_request_topic_and_exposes_fields_to_next_step() {
        let dir = tempfile::tempdir().unwrap();
        let workflow_dir = dir.path().join("workflows");
        fs::create_dir(&workflow_dir).unwrap();
        fs::write(
            workflow_dir.join("aaa.lua"),
            r#"
            local developer = role("developer", { instructions = "Implement" })
            local start = step("start", { role = developer })
            start.run = function(ctx)
              return action.agent {
                role = developer,
                prompt = "Do work",
                output = { status = { "planned" }, fields = { summary = "string" } }
              }
            end
            local finish = step("finish")
            finish.run = function(ctx)
              local prev = ctx.prev or {}
              local fields = prev.fields or {}
              return action.status {
                status = "success",
                fields = { prev_status = prev.status, summary = fields.summary },
                body = tostring(prev.body)
              }
            end
            start:on("planned", finish)
            return workflow("aaa", start)
            "#,
        )
        .unwrap();
        let config = RuntimeConfig {
            cwd: dir.path().to_path_buf(),
            state_dir: dir.path().join("state"),
            workflow_store: dir.path().join("state/data.db"),
            workflow_dirs: vec![workflow_dir],
            allowed_env: Vec::new(),
            allowed_cmds: None,
            agents: vec![agent("default", "definitely-missing-agent")],
            config_sets: BTreeMap::from([(
                "default".to_string(),
                RunnerLimitsConfig {
                    max_steps_per_run: 5,
                    max_visits_per_step: 5,
                    max_retries_per_run: 200,
                    max_retries_per_step: 2,
                },
            )]),
        };
        let runtime = WorkflowRuntime::with_dependencies(
            config,
            mock_runtime_dependencies(Some("Original topic"), None),
        )
        .await
        .unwrap()
        .with_deterministic_selector()
        .with_request_topic_generation();

        runtime.start_run("do it").await.unwrap_err();
        let run_id = runtime.list_runs(None).await.unwrap()[0].run_id.clone();

        // "planned" routes to `finish`; supply the required field and a body.
        let report = runtime
            .resolve_run(
                &run_id,
                "planned",
                Some(serde_json::json!({ "summary": "did the thing" })),
                Some("manual body".to_string()),
            )
            .await
            .unwrap();

        assert_eq!(report.run.status, RunStatus::Completed);
        let head = report.run.step.head.as_ref().expect("final head");
        let store = runtime.store().unwrap();
        let record = store.load_step_record(head).await.unwrap();
        let output = record.output.expect("finish output");
        // The synthesized fields/body are visible to the next step via ctx.prev.
        assert_eq!(output.fields["prev_status"], "planned");
        assert_eq!(output.fields["summary"], "did the thing");
        assert_eq!(output.body, "manual body");
        assert_eq!(first_run_started_topic(&report), Some("Original topic"));

        // A ManuallyResolved event is persisted in the run's event log.
        let events = runtime.load_events(&run_id).unwrap();
        assert!(
            events
                .iter()
                .any(|event| matches!(event.kind, WorkflowEventKind::ManuallyResolved { .. }))
        );
        println!("EVIDENCE runtime-resolve topic_restored=true fields_exposed=true");
    }

    #[tokio::test]
    async fn explicit_role_agent_uses_named_backend_before_spawn() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = runtime_for_agent_workflow(
            &dir,
            Some("other"),
            vec![
                agent("default", "definitely-missing-default-agent"),
                agent("other", "definitely-missing-other-agent"),
            ],
        )
        .await;

        let err = runtime.start_run("do it").await.unwrap_err();

        assert!(err.to_string().contains("definitely-missing-other-agent"));
        assert!(!err.to_string().contains("definitely-missing-default-agent"));
    }

    #[tokio::test]
    async fn explicit_unknown_role_agent_fails_before_spawn() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = runtime_for_agent_workflow(
            &dir,
            Some("missing"),
            vec![agent("default", "definitely-missing-default-agent")],
        )
        .await;

        let err = runtime.start_run("do it").await.unwrap_err();

        assert!(err.to_string().contains("unknown agent"));
        assert!(err.to_string().contains("missing"));
        assert!(!err.to_string().contains("Failed to spawn"));
    }

    #[tokio::test]
    async fn implicit_ambiguous_role_agent_fails_before_spawn() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = runtime_for_agent_workflow(
            &dir,
            None,
            vec![
                agent("planner", "definitely-missing-planner-agent"),
                agent("reviewer", "definitely-missing-reviewer-agent"),
            ],
        )
        .await;

        let err = runtime.start_run("do it").await.unwrap_err();

        assert!(err.to_string().contains("ambiguous"));
        assert!(!err.to_string().contains("Failed to spawn"));
    }

    #[tokio::test]
    async fn runs_project_status_workflow_end_to_end() {
        let dir = tempfile::tempdir().unwrap();
        let workflow_dir = dir.path().join("workflows");
        fs::create_dir(&workflow_dir).unwrap();
        fs::write(
            workflow_dir.join("aaa.lua"),
            r#"
            local start = step("start")
            start.run = function(ctx)
              return action.status { status = "success", body = "done " .. ctx.request }
            end
            return workflow("aaa", start)
            "#,
        )
        .unwrap();
        let runtime = WorkflowRuntime::new(RuntimeConfig {
            cwd: dir.path().to_path_buf(),
            state_dir: dir.path().join("state"),
            workflow_store: dir.path().join("state/data.db"),
            workflow_dirs: vec![workflow_dir],
            allowed_env: Vec::new(),
            allowed_cmds: None,
            agents: vec![AgentRuntimeConfig {
                name: "default".to_string(),
                command: "unused-agent".to_string(),
                args: Vec::new(),
                backend: DEFAULT_BACKEND_KIND.to_string(),
                model: Some(ModelInfo::default()),
                access: AgentAccess::default(),
                allowed_env: Vec::new(),
                watchdog: AgentWatchdogRuntimeConfig::default(),
                startup_readiness: None,
            }],
            config_sets: BTreeMap::from([(
                "default".to_string(),
                RunnerLimitsConfig {
                    max_steps_per_run: 5,
                    max_visits_per_step: 5,
                    max_retries_per_run: 200,
                    max_retries_per_step: 2,
                },
            )]),
        })
        .await
        .unwrap()
        .with_deterministic_selector();

        let report = runtime.start_run("request").await.unwrap();

        assert_eq!(report.run.workflow.name, "aaa");
        assert_eq!(report.run.status, RunStatus::Completed);
        assert_eq!(runtime.list_runs(None).await.unwrap().len(), 1);
        assert!(!runtime.load_events(&report.run.id).unwrap().is_empty());
    }

    #[tokio::test]
    async fn start_run_with_workflow_uses_requested_catalog_id() {
        let dir = tempfile::tempdir().unwrap();
        let workflow_dir = dir.path().join("workflows");
        fs::create_dir(&workflow_dir).unwrap();
        fs::write(
            workflow_dir.join("alpha.lua"),
            r#"
            local start = step("start")
            start.run = function(ctx)
              return action.status { status = "success", body = "alpha selected" }
            end
            return workflow("alpha-declared", start)
            "#,
        )
        .unwrap();
        fs::write(
            workflow_dir.join("review.lua"),
            r#"
            local start = step("start")
            start.run = function(ctx)
              return action.status { status = "success", body = "review selected: " .. ctx.request }
            end
            return workflow("review-declared", start)
            "#,
        )
        .unwrap();
        let runtime = runtime_for_workflow_dir(&dir, workflow_dir).await;

        let report = runtime
            .start_run_with_workflow("review", "do work")
            .await
            .unwrap();

        assert_eq!(report.run.workflow.name, "review");
        assert_eq!(report.run.original_request, "do work");
        assert_eq!(report.run.status, RunStatus::Completed);
        let head = report.run.step.head.as_ref().expect("completed head");
        let record = runtime
            .store()
            .unwrap()
            .load_step_record(head)
            .await
            .unwrap();
        let output = record.output.expect("status output");
        assert_eq!(output.body, "review selected: do work");
        assert_eq!(runtime.list_runs(None).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn start_run_with_workflow_stepwise_uses_requested_catalog_id() {
        let dir = tempfile::tempdir().unwrap();
        let workflow_dir = dir.path().join("workflows");
        fs::create_dir(&workflow_dir).unwrap();
        fs::write(
            workflow_dir.join("alpha.lua"),
            r#"
            local start = step("alpha-start")
            start.run = function(ctx)
              return action.status { status = "success", body = "alpha done" }
            end
            return workflow("alpha-declared", start)
            "#,
        )
        .unwrap();
        fs::write(
            workflow_dir.join("review.lua"),
            r#"
            local start = step("review-start")
            start.run = function(ctx)
              return action.status { status = "next", body = "review first" }
            end

            local finish = step("review-finish")
            finish.run = function(ctx)
              return action.status { status = "success", body = "review done" }
            end

            start:on("next", finish)
            return workflow("review-declared", start)
            "#,
        )
        .unwrap();
        let runtime = runtime_for_workflow_dir(&dir, workflow_dir).await;

        let report = runtime
            .start_run_with_workflow_stepwise("review", "do work")
            .await
            .unwrap();

        assert_eq!(report.run.workflow.name, "review");
        assert_eq!(report.run.status, RunStatus::Running);
        assert_eq!(report.run.step.next, "review-finish");
        assert_eq!(report.run.step.executed, 1);
        assert_eq!(runtime.list_runs(None).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn start_run_with_unknown_workflow_id_creates_no_run() {
        let dir = tempfile::tempdir().unwrap();
        let workflow_dir = dir.path().join("workflows");
        fs::create_dir(&workflow_dir).unwrap();
        fs::write(
            workflow_dir.join("review.lua"),
            r#"
            local start = step("start")
            start.run = function(ctx)
              return action.status { status = "success", body = "review selected" }
            end
            return workflow("review-declared", start)
            "#,
        )
        .unwrap();
        let runtime = runtime_for_workflow_dir(&dir, workflow_dir).await;

        let err = runtime
            .start_run_with_workflow("review-declared", "do work")
            .await
            .unwrap_err();

        assert!(err.to_string().contains("unknown workflow id"), "{err}");
        assert!(err.to_string().contains("review-declared"), "{err}");
        assert!(err.to_string().contains("review"), "{err}");
        assert!(runtime.list_runs(None).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn resume_run_continues_stepwise_status_workflow_and_persists_resumed_events() {
        let dir = tempfile::tempdir().unwrap();
        let workflow_dir = dir.path().join("workflows");
        fs::create_dir(&workflow_dir).unwrap();
        fs::write(
            workflow_dir.join("aaa.lua"),
            r#"
            local start = step("start")
            start.run = function(ctx)
              return action.status { status = "next", body = "first" }
            end

            local finish = step("finish")
            finish.run = function(ctx)
              local prev = ctx.prev or {}
              return action.status { status = "success", fields = { prev_status = prev.status }, body = "finished" }
            end

            start:on("next", finish)
            return workflow("aaa", start)
            "#,
        )
        .unwrap();
        let runtime = WorkflowRuntime::new(RuntimeConfig {
            cwd: dir.path().to_path_buf(),
            state_dir: dir.path().join("state"),
            workflow_store: dir.path().join("state/data.db"),
            workflow_dirs: vec![workflow_dir],
            allowed_env: Vec::new(),
            allowed_cmds: None,
            agents: vec![agent("default", "unused-agent")],
            config_sets: BTreeMap::from([(
                "default".to_string(),
                RunnerLimitsConfig {
                    max_steps_per_run: 5,
                    max_visits_per_step: 5,
                    max_retries_per_run: 200,
                    max_retries_per_step: 2,
                },
            )]),
        })
        .await
        .unwrap()
        .with_deterministic_selector();

        let start = runtime.start_run_stepwise("request").await.unwrap();
        assert_eq!(start.run.status, RunStatus::Running);
        assert_eq!(start.run.step.next, "finish");
        assert_eq!(start.run.step.executed, 1);

        let report = runtime.resume_run(&start.run.id).await.unwrap();

        assert_eq!(report.run.status, RunStatus::Completed);
        assert_eq!(report.run.step.next, "finish");
        assert_eq!(report.run.step.executed, 2);
        assert!(report.events.iter().any(|event| matches!(
            &event.kind,
            WorkflowEventKind::StepStarted { step_id } if step_id == "finish"
        )));
        assert!(report.events.iter().any(|event| matches!(
            &event.kind,
            WorkflowEventKind::StepCompleted { step_id, action, status, .. }
                if step_id == "finish" && action == "status" && status.as_deref() == Some("success")
        )));
        assert!(
            report
                .events
                .iter()
                .any(|event| matches!(event.kind, WorkflowEventKind::RunCompleted))
        );

        let persisted = runtime.load_events(&start.run.id).unwrap();
        assert_eq!(persisted, report.events);
        assert!(persisted.iter().any(|event| matches!(
            &event.kind,
            WorkflowEventKind::StepStarted { step_id } if step_id == "finish"
        )));
        assert!(persisted.iter().any(|event| matches!(
            &event.kind,
            WorkflowEventKind::StepCompleted { step_id, action, status, .. }
                if step_id == "finish" && action == "status" && status.as_deref() == Some("success")
        )));
    }

    #[tokio::test]
    async fn resume_run_uses_persisted_workflow_source_after_filesystem_change() {
        let dir = tempfile::tempdir().unwrap();
        let workflow_dir = dir.path().join("workflows");
        fs::create_dir(&workflow_dir).unwrap();
        let workflow_path = workflow_dir.join("aaa.lua");
        fs::write(
            &workflow_path,
            r#"
            local start = step("start")
            start.run = function(ctx)
              return action.status { status = "next" }
            end

            local finish = step("finish")
            finish.run = function(ctx)
              return action.status { status = "success", body = "original" }
            end

            start:on("next", finish)
            return workflow("aaa", start)
            "#,
        )
        .unwrap();
        let runtime = runtime_for_workflow_dir(&dir, workflow_dir).await;

        let started = runtime
            .start_run_with_workflow_stepwise("aaa", "request")
            .await
            .unwrap();
        assert_eq!(started.run.status, RunStatus::Running);
        assert_eq!(started.run.step.next, "finish");
        assert!(started.run.workflow.sources["aaa.lua"].contains("body = \"original\""));

        fs::write(
            &workflow_path,
            r#"
            local start = step("start")
            start.run = function(ctx)
              return action.status { status = "next" }
            end

            local finish = step("finish")
            finish.run = function(ctx)
              return action.status { status = "success", body = "replacement" }
            end

            start:on("next", finish)
            return workflow("aaa", start)
            "#,
        )
        .unwrap();

        let resumed = runtime.resume_run(&started.run.id).await.unwrap();

        assert_eq!(resumed.run.status, RunStatus::Completed);
        assert_eq!(resumed.run.step.next, "finish");
        assert!(resumed.events.iter().any(|event| matches!(
            &event.kind,
            WorkflowEventKind::StepCompleted { step_id, status, body, .. }
                if step_id == "finish"
                    && status.as_deref() == Some("success")
                    && body == "original"
        )));
        assert!(!resumed.events.iter().any(|event| matches!(
            &event.kind,
            WorkflowEventKind::StepCompleted { body, .. } if body == "replacement"
        )));
    }

    #[tokio::test]
    async fn resume_retries_current_step_when_run_failed_by_exhausted_retries() {
        let dir = tempfile::tempdir().unwrap();
        let workflow_dir = dir.path().join("workflows");
        fs::create_dir(&workflow_dir).unwrap();
        fs::write(
            workflow_dir.join("aaa.lua"),
            r#"
            local developer = role("developer", { instructions = "Implement" })
            local start = step("start", { role = developer })
            start.run = function(ctx)
              return action.agent {
                role = developer,
                prompt = "Do work",
                output = { status = { "success" }, fields = { summary = "string" } }
              }
            end
            local finish = step("finish")
            finish.run = function(ctx)
              return action.status { status = "success", body = "finished" }
            end
            start:on("success", finish)
            return workflow("aaa", start)
            "#,
        )
        .unwrap();
        let config = RuntimeConfig {
            cwd: dir.path().to_path_buf(),
            state_dir: dir.path().join("state"),
            workflow_store: dir.path().join("state/data.db"),
            workflow_dirs: vec![workflow_dir],
            allowed_env: Vec::new(),
            allowed_cmds: None,
            agents: Vec::new(),
            config_sets: BTreeMap::from([(
                "default".to_string(),
                RunnerLimitsConfig {
                    max_steps_per_run: 5,
                    max_visits_per_step: 5,
                    max_retries_per_run: 200,
                    max_retries_per_step: 2,
                },
            )]),
        };

        // The initial attempt plus both recoverable retries return
        // frontmatter-less bodies, exhausting the per-step retry budget. The
        // valid response is only reached if resume retries the failed step.
        let factory = ScriptedAgentFactory::new(vec![
            "no frontmatter here".to_string(),
            "still no frontmatter".to_string(),
            "again no frontmatter".to_string(),
            "---\nstatus: success\nsummary: done\n---\nrecovered".to_string(),
        ]);
        let runtime = WorkflowRuntime::with_dependencies(
            config,
            mock_runtime_dependencies(None, Some(factory.clone())),
        )
        .await
        .unwrap()
        .with_deterministic_selector();

        // Exhausted recoverable retries persist the run as Failed while keeping
        // the failing step as the current step.
        let start_err = runtime.start_run("do work").await.unwrap_err();
        assert!(
            start_err.to_string().contains("exhausted retry budget"),
            "unexpected start error: {start_err}"
        );

        let runs = runtime.list_runs(None).await.unwrap();
        assert_eq!(runs.len(), 1);
        let run_id = runs[0].run_id.clone();
        let failed = runtime.load_run(&run_id).await.unwrap();
        assert!(
            matches!(failed.status, RunStatus::Failed { .. }),
            "expected Failed run, got {:?}",
            failed.status
        );
        assert_eq!(failed.step.next, "start");

        // Resume must retry the current step and drive the run forward. Before
        // the fix, resume short-circuits on the Failed status and returns the
        // run unchanged with no events.
        let report = runtime.resume_run(&run_id).await.unwrap();

        assert_eq!(
            report.run.status,
            RunStatus::Completed,
            "resume should retry the failed current step and complete the run"
        );
        assert!(
            report.events.iter().any(|event| matches!(
                &event.kind,
                WorkflowEventKind::StepStarted { step_id } if step_id == "start"
            )),
            "resume should re-run the failed current step"
        );
        factory.assert_exhausted();
    }

    /// Build a runtime whose only workflow is a single agent step that exhausts
    /// its per-step recoverable retry budget, then hands control to a `finish`
    /// status step on `success`. The scripted `responses` drive the agent
    /// backend deterministically.
    async fn agent_exhaustion_runtime(
        dir: &tempfile::TempDir,
        responses: Vec<String>,
    ) -> (WorkflowRuntime, ScriptedAgentFactory) {
        let workflow_dir = dir.path().join("workflows");
        fs::create_dir(&workflow_dir).unwrap();
        fs::write(
            workflow_dir.join("aaa.lua"),
            r#"
            local developer = role("developer", { instructions = "Implement" })
            local start = step("start", { role = developer })
            start.run = function(ctx)
              return action.agent {
                role = developer,
                prompt = "Do work",
                output = { status = { "success" }, fields = { summary = "string" } }
              }
            end
            local finish = step("finish")
            finish.run = function(ctx)
              return action.status { status = "success", body = "finished" }
            end
            start:on("success", finish)
            return workflow("aaa", start)
            "#,
        )
        .unwrap();
        let config = RuntimeConfig {
            cwd: dir.path().to_path_buf(),
            state_dir: dir.path().join("state"),
            workflow_store: dir.path().join("state/data.db"),
            workflow_dirs: vec![workflow_dir],
            allowed_env: Vec::new(),
            allowed_cmds: None,
            agents: Vec::new(),
            config_sets: BTreeMap::from([(
                "default".to_string(),
                RunnerLimitsConfig {
                    max_steps_per_run: 5,
                    max_visits_per_step: 5,
                    max_retries_per_run: 200,
                    max_retries_per_step: 2,
                },
            )]),
        };
        let factory = ScriptedAgentFactory::new(responses);
        let runtime = WorkflowRuntime::with_dependencies(
            config,
            mock_runtime_dependencies(None, Some(factory.clone())),
        )
        .await
        .unwrap()
        .with_deterministic_selector();
        (runtime, factory)
    }

    /// Drive `agent_exhaustion_runtime` until the run gives up as Failed with the
    /// failing `start` step retained as the current step, and return its id.
    async fn failed_agent_run(runtime: &WorkflowRuntime) -> String {
        let start_err = runtime.start_run("do work").await.unwrap_err();
        assert!(
            start_err.to_string().contains("exhausted retry budget"),
            "unexpected start error: {start_err}"
        );
        let runs = runtime.list_runs(None).await.unwrap();
        assert_eq!(runs.len(), 1);
        let run_id = runs[0].run_id.clone();
        let failed = runtime.load_run(&run_id).await.unwrap();
        assert!(
            matches!(failed.status, RunStatus::Failed { .. }),
            "expected Failed run, got {:?}",
            failed.status
        );
        assert_eq!(failed.step.next, "start");
        assert_eq!(failed.retries_used, 2);
        assert_eq!(failed.step.retries_used.get("start").copied(), Some(2));
        run_id
    }

    #[tokio::test]
    async fn resume_is_noop_for_completed_run() {
        let dir = tempfile::tempdir().unwrap();
        let workflow_dir = dir.path().join("workflows");
        fs::create_dir(&workflow_dir).unwrap();
        fs::write(
            workflow_dir.join("aaa.lua"),
            r#"
            local start = step("start")
            start.run = function(ctx)
              return action.status { status = "success", body = "done" }
            end
            return workflow("aaa", start)
            "#,
        )
        .unwrap();
        let runtime = runtime_for_workflow_dir(&dir, workflow_dir).await;

        let started = runtime.start_run("do work").await.unwrap();
        assert_eq!(started.run.status, RunStatus::Completed);
        let before = runtime.load_run(&started.run.id).await.unwrap();

        let report = runtime.resume_run(&started.run.id).await.unwrap();

        assert_eq!(report.run.status, RunStatus::Completed);
        assert!(
            report.events.is_empty(),
            "resuming a completed run should emit no events"
        );
        assert_eq!(runtime.load_run(&started.run.id).await.unwrap(), before);
    }

    #[tokio::test]
    async fn resume_is_noop_for_cancelled_run() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = runtime_for_empty_state(&dir).await;
        let store = runtime.store().unwrap();
        let run = summary_test_run(
            "run-00000000-0000-0000-0000-000000000000",
            RunStatus::Cancelled,
            None,
        );
        store.save_run(&run).await.unwrap();

        let report = runtime.resume_run(&run.id).await.unwrap();

        assert_eq!(report.run.status, RunStatus::Cancelled);
        assert!(
            report.events.is_empty(),
            "resuming a cancelled run should emit no events"
        );
        assert_eq!(runtime.load_run(&run.id).await.unwrap(), run);
    }

    /// Extract the durable wait-for-input resume-callback `record_id` from a
    /// `WaitingForInput` status. Each fresh execution of the wait-for-input step mints
    /// a new record id, so this uniquely identifies the pending callback.
    fn waiting_callback_record_id(status: &RunStatus) -> String {
        match status {
            RunStatus::WaitingForInput {
                resume_callback, ..
            } => resume_callback
                .payload()
                .get("record_id")
                .and_then(|value| value.as_str())
                .expect("wait_for_input resume callback payload carries a record_id")
                .to_string(),
            other => panic!("expected WaitingForInput status, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn resume_reexecutes_waiting_wait_for_input_step_and_replaces_pending_callback() {
        let dir = tempfile::tempdir().unwrap();
        let workflow_dir = dir.path().join("workflows");
        fs::create_dir(&workflow_dir).unwrap();
        fs::write(
            workflow_dir.join("aaa.lua"),
            r#"
            local ask = step("ask")
            ask.run = function(ctx)
              return action.wait_for_input { id = "approval", message = "Approve?", choices = { yes = "Approve" } }
            end
            local done = step("done")
            done.run = function(ctx) return action.status { status = "success" } end
            ask:on("provided", done)
            return workflow("aaa", ask)
            "#,
        )
        .unwrap();
        let runtime = runtime_for_workflow_dir(&dir, workflow_dir).await;

        let started = runtime.start_run("do work").await.unwrap();
        // The wait_for_input step blocks the run, retaining "ask" as the current step
        // with a durable pending resume callback.
        assert!(matches!(
            started.run.status,
            RunStatus::WaitingForInput { .. }
        ));
        assert_eq!(started.run.step.next, "ask");
        let first_callback_record = waiting_callback_record_id(&started.run.status);

        // Resume must re-execute (re-prompt) the retained wait_for_input step rather
        // than treating a WaitingForInput run as a no-op. Only Completed and
        // Cancelled runs are non-resumable.
        let report = runtime.resume_run(&started.run.id).await.unwrap();

        // The run is re-prompted: still WaitingForInput on the same step, and
        // the wait_for_input step ran again (a fresh StepStarted event was emitted).
        assert!(matches!(
            &report.run.status,
            RunStatus::WaitingForInput { step, input_id, .. }
                if step == "ask" && input_id == "approval"
        ));
        assert!(
            report.events.iter().any(|event| matches!(
                &event.kind,
                WorkflowEventKind::StepStarted { step_id } if step_id == "ask"
            )),
            "resume must re-execute the waiting wait_for_input step, emitting StepStarted for it"
        );

        // The durable pending callback is safely replaced by the fresh
        // execution's callback, not left dangling or duplicated.
        let reloaded = runtime.load_run(&started.run.id).await.unwrap();
        let second_callback_record = waiting_callback_record_id(&reloaded.status);
        assert_ne!(
            first_callback_record, second_callback_record,
            "re-executing the wait_for_input step must replace the durable pending resume callback"
        );

        // The freshly re-prompted run remains able to receive input, and
        // provision routes through the replaced callback.
        let provided = runtime
            .provide_input_run(&started.run.id, "approval", "yes")
            .await
            .unwrap();
        assert_eq!(provided.run.status, RunStatus::Completed);
    }

    #[tokio::test]
    async fn step_run_takes_one_fresh_attempt_at_failed_current_step() {
        let dir = tempfile::tempdir().unwrap();
        // Three frontmatter-less bodies exhaust the per-step retry budget; the
        // valid fourth body is only reached by the fresh step attempt.
        let (runtime, factory) = agent_exhaustion_runtime(
            &dir,
            vec![
                "no frontmatter here".to_string(),
                "still no frontmatter".to_string(),
                "again no frontmatter".to_string(),
                "---\nstatus: success\nsummary: done\n---\nrecovered".to_string(),
            ],
        )
        .await;
        let run_id = failed_agent_run(&runtime).await;

        let report = runtime.step_run(&run_id).await.unwrap();

        // The single fresh attempt succeeds and advances the run to `finish`,
        // leaving it Running (step mode executes exactly one step).
        assert_eq!(report.run.status, RunStatus::Running);
        assert_eq!(report.run.step.next, "finish");
        assert!(report.events.iter().any(|event| matches!(
            &event.kind,
            WorkflowEventKind::StepStarted { step_id } if step_id == "start"
        )));

        let loaded = runtime.load_run(&run_id).await.unwrap();
        assert_eq!(loaded.status, RunStatus::Running);
        assert_eq!(loaded.step.next, "finish");
        // The fresh initial attempt does not consume retry budget.
        assert_eq!(loaded.retries_used, 2);
        assert_eq!(loaded.step.retries_used.get("start").copied(), Some(2));
        factory.assert_exhausted();
    }

    #[tokio::test]
    async fn resume_refails_when_fresh_attempt_fails_with_exhausted_step_budget() {
        let dir = tempfile::tempdir().unwrap();
        // Every body lacks frontmatter, so the fresh resume attempt fails while
        // the per-step budget is already exhausted.
        let (runtime, factory) = agent_exhaustion_runtime(
            &dir,
            vec![
                "no frontmatter here".to_string(),
                "still no frontmatter".to_string(),
                "again no frontmatter".to_string(),
                "yet again no frontmatter".to_string(),
            ],
        )
        .await;
        let run_id = failed_agent_run(&runtime).await;

        let resume_err = runtime.resume_run(&run_id).await.unwrap_err();
        assert!(
            resume_err.to_string().contains("exhausted retry budget"),
            "unexpected resume error: {resume_err}"
        );

        let loaded = runtime.load_run(&run_id).await.unwrap();
        assert!(
            matches!(loaded.status, RunStatus::Failed { .. }),
            "expected Failed run, got {:?}",
            loaded.status
        );
        assert_eq!(loaded.step.next, "start");
        // No budget was available to consume, so counters are unchanged.
        assert_eq!(loaded.retries_used, 2);
        assert_eq!(loaded.step.retries_used.get("start").copied(), Some(2));
        factory.assert_exhausted();
    }

    #[tokio::test]
    async fn resume_applies_increased_step_retry_budget_to_existing_failed_run() {
        // Regression: a run that failed with the per-step retry budget exhausted
        // (the "2/2 retries used" the user saw) must be able to benefit from a
        // raised `max_retries_per_step` after the user edits their config and
        // resumes. Today resume reuses the durable per-run config snapshot, so
        // the raised limit never reaches an already-started run and it re-fails
        // immediately at the stale 2/2 boundary.
        let dir = tempfile::tempdir().unwrap();
        let workflow_dir = dir.path().join("workflows");
        fs::create_dir(&workflow_dir).unwrap();
        fs::write(
            workflow_dir.join("aaa.lua"),
            r#"
            local developer = role("developer", { instructions = "Implement" })
            local start = step("start", { role = developer })
            start.run = function(ctx)
              return action.agent {
                role = developer,
                prompt = "Do work",
                output = { status = { "success" }, fields = { summary = "string" } }
              }
            end
            local finish = step("finish")
            finish.run = function(ctx)
              return action.status { status = "success", body = "finished" }
            end
            start:on("success", finish)
            return workflow("aaa", start)
            "#,
        )
        .unwrap();

        let config_for = |limit: u32| RuntimeConfig {
            cwd: dir.path().to_path_buf(),
            state_dir: dir.path().join("state"),
            workflow_store: dir.path().join("state/data.db"),
            workflow_dirs: vec![workflow_dir.clone()],
            allowed_env: Vec::new(),
            allowed_cmds: None,
            agents: Vec::new(),
            config_sets: BTreeMap::from([(
                "default".to_string(),
                RunnerLimitsConfig {
                    max_steps_per_run: 5,
                    max_visits_per_step: 5,
                    max_retries_per_run: 200,
                    max_retries_per_step: limit,
                },
            )]),
        };

        // First runtime: default `max_retries_per_step = 2`. The initial attempt
        // plus both recoverable retries return frontmatter-less bodies, so the
        // run gives up as Failed at the 2/2 per-step boundary.
        let low_factory = ScriptedAgentFactory::new(vec![
            "no frontmatter here".to_string(),
            "still no frontmatter".to_string(),
            "again no frontmatter".to_string(),
        ]);
        let low = WorkflowRuntime::with_dependencies(
            config_for(2),
            mock_runtime_dependencies(None, Some(low_factory.clone())),
        )
        .await
        .unwrap()
        .with_deterministic_selector();

        let start_err = low.start_run("do work").await.unwrap_err();
        assert!(
            start_err.to_string().contains("2/2 retries used"),
            "unexpected start error: {start_err}"
        );
        low_factory.assert_exhausted();

        let runs = low.list_runs(None).await.unwrap();
        assert_eq!(runs.len(), 1);
        let run_id = runs[0].run_id.clone();
        let failed = low.load_run(&run_id).await.unwrap();
        assert!(
            matches!(failed.status, RunStatus::Failed { .. }),
            "expected Failed run, got {:?}",
            failed.status
        );
        assert_eq!(failed.step.retries_used.get("start").copied(), Some(2));

        // The user raises `max_retries_per_step` to 20 and resumes the same run.
        // The fresh attempt fails once more, but with the raised budget a single
        // retry reaches the scripted success and completes the run.
        let high_factory = ScriptedAgentFactory::new(vec![
            "no frontmatter yet".to_string(),
            "---\nstatus: success\nsummary: done\n---\nrecovered".to_string(),
        ]);
        let mut high_deps = MockRuntimeDependencies::new();
        let high_shared = SharedClientFactory::new(high_factory.clone());
        high_deps
            .expect_agent_factory()
            .returning(move |_, _| Ok(high_shared.clone()));
        let high = WorkflowRuntime::with_dependencies(config_for(20), Arc::new(high_deps))
            .await
            .unwrap()
            .with_deterministic_selector();

        let report = high.resume_run(&run_id).await.expect(
            "raising max_retries_per_step should let the resumed run retry instead of re-failing at the stale 2/2",
        );

        assert_eq!(
            report.run.status,
            RunStatus::Completed,
            "resumed run should apply the raised max_retries_per_step and complete"
        );
    }

    fn agent_retry_workflow(config_set_suffix: &str) -> String {
        format!(
            r#"
            local developer = role("developer", {{ instructions = "Implement" }})
            local start = step("start", {{ role = developer }})
            start.run = function(ctx)
              return action.agent {{
                role = developer,
                prompt = "Do work",
                output = {{ status = {{ "success" }}, fields = {{ summary = "string" }} }}
              }}
            end
            local finish = step("finish")
            finish.run = function(ctx)
              return action.status {{ status = "success", body = "finished" }}
            end
            start:on("success", finish)
            return workflow("aaa", start{config_set_suffix})
            "#
        )
    }

    fn single_default_set(max_retries_per_step: u32) -> BTreeMap<String, RunnerLimitsConfig> {
        BTreeMap::from([(
            "default".to_string(),
            RunnerLimitsConfig {
                max_steps_per_run: 5,
                max_visits_per_step: 5,
                max_retries_per_run: 200,
                max_retries_per_step,
            },
        )])
    }

    fn agent_retry_config(
        dir: &tempfile::TempDir,
        workflow_dir: PathBuf,
        config_sets: BTreeMap<String, RunnerLimitsConfig>,
    ) -> RuntimeConfig {
        RuntimeConfig {
            cwd: dir.path().to_path_buf(),
            state_dir: dir.path().join("state"),
            workflow_store: dir.path().join("state/data.db"),
            workflow_dirs: vec![workflow_dir],
            allowed_env: Vec::new(),
            allowed_cmds: None,
            agents: Vec::new(),
            config_sets,
        }
    }

    /// Runtime dependencies for a resume/step path that never generates a
    /// request topic (only the agent factory is exercised).
    fn agent_factory_deps(factory: ScriptedAgentFactory) -> Arc<dyn RuntimeDependencies> {
        let mut deps = MockRuntimeDependencies::new();
        let shared = SharedClientFactory::new(factory);
        deps.expect_agent_factory()
            .returning(move |_, _| Ok(shared.clone()));
        Arc::new(deps)
    }

    #[tokio::test]
    async fn resume_of_failed_run_advances_cumulative_retry_counters() {
        let dir = tempfile::tempdir().unwrap();
        let workflow_dir = dir.path().join("workflows");
        fs::create_dir(&workflow_dir).unwrap();
        fs::write(workflow_dir.join("aaa.lua"), agent_retry_workflow("")).unwrap();

        let low = WorkflowRuntime::with_dependencies(
            agent_retry_config(&dir, workflow_dir.clone(), single_default_set(2)),
            mock_runtime_dependencies(
                None,
                Some(ScriptedAgentFactory::new(vec![
                    "no frontmatter here".to_string(),
                    "still no frontmatter".to_string(),
                    "again no frontmatter".to_string(),
                ])),
            ),
        )
        .await
        .unwrap()
        .with_deterministic_selector();

        let start_err = low.start_run("do work").await.unwrap_err();
        assert!(
            start_err.to_string().contains("2/2 retries used"),
            "{start_err}"
        );
        let run_id = low.list_runs(None).await.unwrap()[0].run_id.clone();
        let failed = low.load_run(&run_id).await.unwrap();
        assert_eq!(failed.step.retries_used.get("start").copied(), Some(2));
        assert_eq!(failed.retries_used, 2);

        let high = WorkflowRuntime::with_dependencies(
            agent_retry_config(&dir, workflow_dir, single_default_set(20)),
            agent_factory_deps(ScriptedAgentFactory::new(vec![
                "no frontmatter yet".to_string(),
                "---\nstatus: success\nsummary: done\n---\nrecovered".to_string(),
            ])),
        )
        .await
        .unwrap()
        .with_deterministic_selector();

        let report = high.resume_run(&run_id).await.unwrap();
        assert_eq!(report.run.status, RunStatus::Completed);
        assert_eq!(report.run.retries_used, 3);
        assert_eq!(report.run.step.retries_used.get("start"), Some(&3));
    }

    #[tokio::test]
    async fn step_run_applies_increased_step_retry_budget_to_existing_failed_run() {
        let dir = tempfile::tempdir().unwrap();
        let workflow_dir = dir.path().join("workflows");
        fs::create_dir(&workflow_dir).unwrap();
        fs::write(workflow_dir.join("aaa.lua"), agent_retry_workflow("")).unwrap();

        let low = WorkflowRuntime::with_dependencies(
            agent_retry_config(&dir, workflow_dir.clone(), single_default_set(2)),
            mock_runtime_dependencies(
                None,
                Some(ScriptedAgentFactory::new(vec![
                    "no frontmatter here".to_string(),
                    "still no frontmatter".to_string(),
                    "again no frontmatter".to_string(),
                ])),
            ),
        )
        .await
        .unwrap()
        .with_deterministic_selector();

        low.start_run("do work").await.unwrap_err();
        let run_id = low.list_runs(None).await.unwrap()[0].run_id.clone();
        assert_eq!(
            low.load_run(&run_id)
                .await
                .unwrap()
                .step
                .retries_used
                .get("start")
                .copied(),
            Some(2)
        );

        let high = WorkflowRuntime::with_dependencies(
            agent_retry_config(&dir, workflow_dir, single_default_set(20)),
            agent_factory_deps(ScriptedAgentFactory::new(vec![
                "no frontmatter yet".to_string(),
                "---\nstatus: success\nsummary: done\n---\nrecovered".to_string(),
            ])),
        )
        .await
        .unwrap()
        .with_deterministic_selector();

        let report = high.step_run(&run_id).await.unwrap();
        assert_eq!(report.run.status, RunStatus::Running);
        assert_eq!(report.run.step.next, "finish");
        assert_eq!(report.run.step.retries_used.get("start"), Some(&3));
    }

    #[tokio::test]
    async fn resume_of_failed_run_applies_lowered_whole_set_limits() {
        let dir = tempfile::tempdir().unwrap();
        let workflow_dir = dir.path().join("workflows");
        fs::create_dir(&workflow_dir).unwrap();
        fs::write(workflow_dir.join("aaa.lua"), agent_retry_workflow("")).unwrap();

        // Fail at the per-step ceiling under `max_retries_per_step = 5`: initial
        // attempt plus five recoverable retries all return frontmatter-less bodies.
        let high = WorkflowRuntime::with_dependencies(
            agent_retry_config(&dir, workflow_dir.clone(), single_default_set(5)),
            mock_runtime_dependencies(
                None,
                Some(ScriptedAgentFactory::new(vec![
                    "no frontmatter 1".to_string(),
                    "no frontmatter 2".to_string(),
                    "no frontmatter 3".to_string(),
                    "no frontmatter 4".to_string(),
                    "no frontmatter 5".to_string(),
                    "no frontmatter 6".to_string(),
                ])),
            ),
        )
        .await
        .unwrap()
        .with_deterministic_selector();

        high.start_run("do work").await.unwrap_err();
        let run_id = high.list_runs(None).await.unwrap()[0].run_id.clone();
        assert_eq!(
            high.load_run(&run_id)
                .await
                .unwrap()
                .step
                .retries_used
                .get("start")
                .copied(),
            Some(5)
        );

        // Resume through a runtime whose set lowers `max_retries_per_step` to 3.
        let low = WorkflowRuntime::with_dependencies(
            agent_retry_config(&dir, workflow_dir, single_default_set(3)),
            agent_factory_deps(ScriptedAgentFactory::new(vec![
                "still no frontmatter".to_string(),
            ])),
        )
        .await
        .unwrap()
        .with_deterministic_selector();

        let err = low.resume_run(&run_id).await.unwrap_err();
        assert!(err.to_string().contains("5/3 retries used"), "{err}");
        let reloaded = low.load_run(&run_id).await.unwrap();
        assert_eq!(reloaded.retries_used, 5);
        assert_eq!(reloaded.step.retries_used.get("start").copied(), Some(5));
    }

    #[tokio::test]
    async fn resume_of_failed_run_uses_default_limits_when_selected_set_is_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let workflow_dir = dir.path().join("workflows");
        fs::create_dir(&workflow_dir).unwrap();
        fs::write(
            workflow_dir.join("aaa.lua"),
            agent_retry_workflow(", { config_set = \"careful\" }"),
        )
        .unwrap();

        let with_careful = BTreeMap::from([
            ("default".to_string(), RunnerLimitsConfig::default()),
            (
                "careful".to_string(),
                RunnerLimitsConfig {
                    max_steps_per_run: 5,
                    max_visits_per_step: 5,
                    max_retries_per_run: 200,
                    max_retries_per_step: 2,
                },
            ),
        ]);
        let low = WorkflowRuntime::with_dependencies(
            agent_retry_config(&dir, workflow_dir.clone(), with_careful),
            mock_runtime_dependencies(
                None,
                Some(ScriptedAgentFactory::new(vec![
                    "no frontmatter here".to_string(),
                    "still no frontmatter".to_string(),
                    "again no frontmatter".to_string(),
                ])),
            ),
        )
        .await
        .unwrap()
        .with_deterministic_selector();

        let start_err = low.start_run("do work").await.unwrap_err();
        assert!(
            start_err.to_string().contains("2/2 retries used"),
            "{start_err}"
        );
        let run_id = low.list_runs(None).await.unwrap()[0].run_id.clone();
        assert_eq!(
            low.load_run(&run_id)
                .await
                .unwrap()
                .step
                .retries_used
                .get("start")
                .copied(),
            Some(2)
        );

        // Resume through a runtime that DELETES `careful` but keeps a widened
        // `default`. Live resolution falls back to `default` limit 20.
        let high = WorkflowRuntime::with_dependencies(
            agent_retry_config(&dir, workflow_dir, single_default_set(20)),
            agent_factory_deps(ScriptedAgentFactory::new(vec![
                "no frontmatter yet".to_string(),
                "---\nstatus: success\nsummary: done\n---\nrecovered".to_string(),
            ])),
        )
        .await
        .unwrap()
        .with_deterministic_selector();

        let report = high.resume_run(&run_id).await.unwrap();
        assert_eq!(report.run.status, RunStatus::Completed);
        // The durable pointer is unchanged even though `careful` no longer exists.
        assert_eq!(report.run.config_set.name, "careful");
        assert_eq!(report.run.step.retries_used.get("start"), Some(&3));
    }

    #[tokio::test]
    async fn two_runtime_instances_share_sqlite_store_for_independent_runs() {
        let dir = tempfile::tempdir().unwrap();
        let workflow_dir = dir.path().join("workflows");
        fs::create_dir(&workflow_dir).unwrap();
        fs::write(
            workflow_dir.join("aaa.lua"),
            r#"
            local start = step("start")
            start.run = function(ctx)
              return action.status { status = "success", body = "done " .. ctx.request }
            end
            return workflow("aaa", start)
            "#,
        )
        .unwrap();
        let config = RuntimeConfig {
            cwd: dir.path().to_path_buf(),
            state_dir: dir.path().join("state"),
            workflow_store: dir.path().join("state/data.db"),
            workflow_dirs: vec![workflow_dir],
            allowed_env: Vec::new(),
            allowed_cmds: None,
            agents: vec![agent("default", "unused-agent")],
            config_sets: BTreeMap::from([(
                "default".to_string(),
                RunnerLimitsConfig {
                    max_steps_per_run: 5,
                    max_visits_per_step: 5,
                    max_retries_per_run: 200,
                    max_retries_per_step: 2,
                },
            )]),
        };
        let runtime_a = WorkflowRuntime::new(config.clone())
            .await
            .unwrap()
            .with_deterministic_selector();
        let runtime_b = WorkflowRuntime::new(config)
            .await
            .unwrap()
            .with_deterministic_selector();

        let first = runtime_a.start_run("first").await.unwrap();
        let second = runtime_b.start_run("second").await.unwrap();

        assert_eq!(first.run.status, RunStatus::Completed);
        assert_eq!(second.run.status, RunStatus::Completed);
        assert_ne!(first.run.id, second.run.id);
        let mut run_ids = runtime_a
            .list_runs(None)
            .await
            .unwrap()
            .into_iter()
            .map(|run| run.run_id)
            .collect::<Vec<_>>();
        run_ids.sort();
        let mut expected = vec![first.run.id, second.run.id];
        expected.sort();
        assert_eq!(run_ids, expected);
        println!("EVIDENCE runtime-shared-store runtimes=2 runs=2 pools=independent");
    }

    #[tokio::test]
    async fn invalid_step_run_id_rejects_before_lock_path_creation() {
        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path().join("state");
        let runtime = WorkflowRuntime::new(RuntimeConfig {
            cwd: dir.path().to_path_buf(),
            state_dir: state_dir.clone(),
            workflow_store: state_dir.join("data.db"),
            workflow_dirs: Vec::new(),
            allowed_env: Vec::new(),
            allowed_cmds: None,
            agents: vec![agent("default", "unused-agent")],
            config_sets: BTreeMap::from([(
                "default".to_string(),
                RunnerLimitsConfig {
                    max_steps_per_run: 5,
                    max_visits_per_step: 5,
                    max_retries_per_run: 200,
                    max_retries_per_step: 2,
                },
            )]),
        })
        .await
        .unwrap()
        .with_deterministic_selector();

        let err = runtime
            .step_run("../run-00000000-0000-0000-0000-000000000000")
            .await
            .unwrap_err();

        assert!(err.to_string().contains("invalid run id"));
        assert!(!state_dir.join("data.db.locks").exists());
        assert!(!state_dir.join("locks").exists());
        assert!(
            !dir.path()
                .join("run-00000000-0000-0000-0000-000000000000.lock")
                .exists()
        );
    }

    #[tokio::test]
    async fn contended_step_run_returns_active_error_without_redb_wording() {
        let dir = tempfile::tempdir().unwrap();
        let workflow_dir = dir.path().join("workflows");
        fs::create_dir(&workflow_dir).unwrap();
        fs::write(
            workflow_dir.join("aaa.lua"),
            r#"
            local start = step("start")
            start.run = function(ctx)
              return action.status { status = "next", body = "ready" }
            end

            local done = step("done")
            done.run = function(ctx)
              return action.status { status = "success", body = "done" }
            end

            start:on("next", done)
            return workflow("aaa", start)
            "#,
        )
        .unwrap();
        let config = RuntimeConfig {
            cwd: dir.path().to_path_buf(),
            state_dir: dir.path().join("state-a"),
            workflow_store: dir.path().join("shared/data.db"),
            workflow_dirs: vec![workflow_dir],
            allowed_env: Vec::new(),
            allowed_cmds: None,
            agents: vec![agent("default", "unused-agent")],
            config_sets: BTreeMap::from([(
                "default".to_string(),
                RunnerLimitsConfig {
                    max_steps_per_run: 5,
                    max_visits_per_step: 5,
                    max_retries_per_run: 200,
                    max_retries_per_step: 2,
                },
            )]),
        };
        let runtime = WorkflowRuntime::new(config.clone())
            .await
            .unwrap()
            .with_deterministic_selector();
        let report = runtime.start_run_stepwise("request").await.unwrap();
        assert_eq!(report.run.status, RunStatus::Running);

        let locks = RunExecutionLocks::new(config.workflow_store.clone());
        let _held = locks.acquire(&report.run.id).unwrap();
        let runtime_with_other_state = WorkflowRuntime::new(RuntimeConfig {
            state_dir: dir.path().join("state-b"),
            ..config
        })
        .await
        .unwrap()
        .with_deterministic_selector();
        let err = runtime_with_other_state
            .step_run(&report.run.id)
            .await
            .unwrap_err();

        assert!(err.to_string().contains("already active"));
        assert!(!err.to_string().contains("redb"));
    }

    #[tokio::test]
    async fn provide_input_run_restores_persisted_request_topic_before_resumed_events() {
        let dir = tempfile::tempdir().unwrap();
        let workflow_dir = dir.path().join("workflows");
        fs::create_dir(&workflow_dir).unwrap();
        fs::write(
            workflow_dir.join("aaa.lua"),
            r#"
            local ask = step("ask")
            ask.run = function(ctx)
          return action.wait_for_input { id = "approval", message = "Approve?", choices = { yes = "Approve", no = "Reject" }, fields = { carried = "ok" } }
            end

            local decide = step("decide")
            decide.run = function(ctx)
              local fields = (ctx.prev and ctx.prev.fields) or {}
              return action.status { status = tostring(fields.input), fields = { input = fields.input, carried = fields.carried }, body = "decided" }
            end

            local done = step("done")
            done.run = function(ctx)
              return action.status { status = "success", body = "done" }
            end

            ask:on("provided", decide)
            decide:on("yes", done)
            return workflow("aaa", ask)
            "#,
        )
        .unwrap();
        let config = RuntimeConfig {
            cwd: dir.path().to_path_buf(),
            state_dir: dir.path().join("state"),
            workflow_store: dir.path().join("state/data.db"),
            workflow_dirs: vec![workflow_dir],
            allowed_env: Vec::new(),
            allowed_cmds: None,
            agents: vec![agent("default", "unused-agent")],
            config_sets: BTreeMap::from([(
                "default".to_string(),
                RunnerLimitsConfig {
                    max_steps_per_run: 5,
                    max_visits_per_step: 5,
                    max_retries_per_run: 200,
                    max_retries_per_step: 2,
                },
            )]),
        };
        let runtime = WorkflowRuntime::with_dependencies(
            config,
            mock_runtime_dependencies(Some("Initial prompt topic"), None),
        )
        .await
        .unwrap()
        .with_deterministic_selector()
        .with_request_topic_generation();

        let start = runtime.start_run("request").await.unwrap();
        assert!(matches!(
            start.run.status,
            RunStatus::WaitingForInput { .. }
        ));
        let steps_before_input = start.run.step.executed;
        assert_eq!(
            first_run_started_topic(&start),
            Some("Initial prompt topic")
        );
        let report = runtime
            .provide_input_run(&start.run.id, "approval", "yes")
            .await
            .unwrap();

        assert_eq!(report.run.status, RunStatus::Completed);
        assert_eq!(report.run.step.executed, steps_before_input + 2);
        assert!(matches!(
            &report.events[0].kind,
            WorkflowEventKind::StepCompleted { step_id, action, status, .. }
                if step_id == "ask" && action == "wait_for_input" && status.as_deref() == Some("provided")
        ));
        assert!(matches!(
            &report.events[1].kind,
            WorkflowEventKind::RunStatusChanged { status } if status == "running"
        ));
        assert!(report.events.iter().skip(2).any(|event| matches!(
            &event.kind,
            WorkflowEventKind::StepCompleted { step_id, .. } if step_id == "decide"
        )));
        assert!(
            report
                .events
                .iter()
                .all(|event| event.run_started_at == Some(start.run.created_at)),
            "{:#?}",
            report.events
        );
        assert_eq!(
            first_run_started_topic(&report),
            Some("Initial prompt topic")
        );

        let persisted = runtime.load_events(&report.run.id).unwrap();
        assert_eq!(persisted, report.events);
    }

    #[tokio::test]
    async fn provide_input_run_persists_wait_for_input_completion_when_resumed_step_fails() {
        let dir = tempfile::tempdir().unwrap();
        let workflow_dir = dir.path().join("workflows");
        fs::create_dir(&workflow_dir).unwrap();
        fs::write(
            workflow_dir.join("aaa.lua"),
            r#"
            local ask = step("ask")
            ask.run = function(ctx)
              return action.wait_for_input { id = "approval", message = "Approve?", choices = { yes = "Approve", no = "Reject" } }
            end

            local broken = step("broken")
            broken.run = function(ctx)
              return action.status { body = "missing status" }
            end

            ask:on("provided", broken)
            return workflow("aaa", ask)
            "#,
        )
        .unwrap();
        let runtime = WorkflowRuntime::new(RuntimeConfig {
            cwd: dir.path().to_path_buf(),
            state_dir: dir.path().join("state"),
            workflow_store: dir.path().join("state/data.db"),
            workflow_dirs: vec![workflow_dir],
            allowed_env: Vec::new(),
            allowed_cmds: None,
            agents: vec![agent("default", "unused-agent")],
            config_sets: BTreeMap::from([(
                "default".to_string(),
                RunnerLimitsConfig {
                    max_steps_per_run: 5,
                    max_visits_per_step: 5,
                    max_retries_per_run: 200,
                    max_retries_per_step: 2,
                },
            )]),
        })
        .await
        .unwrap()
        .with_deterministic_selector();

        let start = runtime.start_run("request").await.unwrap();
        let err = runtime
            .provide_input_run(&start.run.id, "approval", "yes")
            .await
            .unwrap_err();

        assert!(matches!(err, WorkflowError::InvalidAction(_)));
        let persisted = runtime.load_events(&start.run.id).unwrap();
        assert!(matches!(
            &persisted[0].kind,
            WorkflowEventKind::StepCompleted { step_id, action, status, .. }
                if step_id == "ask" && action == "wait_for_input" && status.as_deref() == Some("provided")
        ));
        assert!(matches!(
            &persisted[1].kind,
            WorkflowEventKind::RunStatusChanged { status } if status == "running"
        ));
        println!("EVIDENCE runtime-provide-input prompt_completion=persisted resumed_step=failed");
    }

    #[tokio::test]
    async fn agent_feature_unclear_step_requests_and_reuses_clarification() {
        let source = include_str!("../test_files/agent/00-feature.lua");
        let bundle = WorkflowSourceSnapshot {
            root: None,
            entry: "00-feature.lua".to_string(),
            files: BTreeMap::from([("00-feature.lua".to_string(), source.to_string())]),
        };

        let definition = cowboy_workflow_lua::compile_snapshot(&bundle).unwrap();
        assert_eq!(
            definition.steps["unclear"].transitions.by_status["provided"],
            "unclear_input"
        );
        assert_eq!(
            definition.steps["unclear_input"].transitions.by_status["clarified"],
            "plan"
        );

        let result = cowboy_workflow_lua::run_step(
            &bundle,
            "unclear",
            serde_json::json!({ "steps_executed": 2, "resume": {} }),
        )
        .unwrap();
        let StepAction::WaitForInput(action) = result.action else {
            panic!("expected unclear step to ask the user")
        };
        assert_eq!(action.id, "clarification_2");
        assert!(action.message.contains("acceptance criteria"));
        assert!(action.choices.is_empty());

        let result = cowboy_workflow_lua::run_step(
            &bundle,
            "unclear_input",
            serde_json::json!({
                "steps_executed": 3,
                "prev": {
                    "step": "unclear",
                    "action": "wait_for_input",
                    "status": "provided",
                    "fields": { "input": "Add a status command" },
                },
            }),
        )
        .unwrap();
        let StepAction::Status(action) = result.action else {
            panic!("expected clarified status after input")
        };
        assert_eq!(action.status, "clarified");

        for step in ["plan", "implement", "review", "revise"] {
            let result = cowboy_workflow_lua::run_step(
                &bundle,
                step,
                serde_json::json!({
                    "request": "Let's implement a feature",
                    "prev": {
                        "step": "unclear",
                        "status": "clarified",
                        "fields": { "clarification": "Add a status command" },
                    },
                }),
            )
            .unwrap();
            let StepAction::Agent(action) = result.action else {
                panic!("expected {step} step to call its agent")
            };
            assert!(action.prompt.contains("Let's implement a feature"));
            assert!(
                action.prompt.contains("Additional user context:"),
                "{step} prompt should include the clarification heading"
            );
            assert!(
                action.prompt.contains("- Add a status command"),
                "{step} prompt should include the clarification input"
            );
            match step {
                "plan" => {
                    assert!(action.prompt.contains("Markdown plan document"));
                    assert!(action.prompt.contains("Tests to be added/updated"));
                    assert!(action.prompt.contains("- [ ]"));
                    assert!(action.prompt.contains("plan_doc"));
                    assert!(action.prompt.contains("docs/plans/"));
                    assert!(action.prompt.contains("snake_case"));
                    assert!(action.prompt.contains("Create `docs/plans`"));
                    let fields = &action.output.as_ref().unwrap().fields;
                    assert_eq!(fields["plan_doc"].field_type, FieldType::String);
                }
                "implement" => {
                    assert!(action.prompt.contains("mark each completed TODO item"));
                    assert!(action.prompt.contains("- [x]"));
                    let fields = &action.output.as_ref().unwrap().fields;
                    assert_eq!(fields["plan_doc"].field_type, FieldType::String);
                }
                "review" => {
                    assert!(action.prompt.contains("Verify every checked TODO item"));
                    assert!(action.prompt.contains("unfinished work items"));
                    let fields = &action.output.as_ref().unwrap().fields;
                    assert_eq!(fields["plan_doc"].field_type, FieldType::String);
                }
                "revise" => {
                    assert!(
                        action
                            .prompt
                            .contains("update the approved plan document's TODO list")
                    );
                    let fields = &action.output.as_ref().unwrap().fields;
                    assert_eq!(fields["plan_doc"].field_type, FieldType::String);
                }
                _ => unreachable!(),
            }
        }

        let result = cowboy_workflow_lua::run_step(
            &bundle,
            "implement",
            serde_json::json!({
                "request": "Let's implement a feature",
                "prev": {
                    "step": "plan",
                    "status": "ready",
                    "fields": {
                        "summary": "Update AGENTS.md",
                        "files": ["AGENTS.md"],
                        "plan_doc": "docs/plans/update_agents.md",
                    },
                    "body": "Plan body",
                },
            }),
        )
        .unwrap();
        let StepAction::Agent(action) = result.action else {
            panic!("expected implement step to call its agent")
        };
        assert!(action.prompt.contains("Previous plan:"));
        assert!(action.prompt.contains("Step: plan"));
        assert!(action.prompt.contains("Status: ready"));
        assert!(action.prompt.contains("Summary: Update AGENTS.md"));
        assert!(action.prompt.contains("- AGENTS.md"));
        assert!(
            action
                .prompt
                .contains("Plan doc: docs/plans/update_agents.md")
        );
        assert!(action.prompt.contains("Plan body"));

        let result = cowboy_workflow_lua::run_step(
            &bundle,
            "review",
            serde_json::json!({
                "request": "Let's implement a feature",
                "prev": {
                    "step": "implement",
                    "status": "implemented",
                    "fields": {
                        "summary": "Changed AGENTS.md",
                        "files": ["AGENTS.md"],
                        "plan_doc": "docs/plans/update_agents.md",
                    },
                    "body": "Implementation body",
                },
            }),
        )
        .unwrap();
        let StepAction::Agent(action) = result.action else {
            panic!("expected review step to call its agent")
        };
        assert!(action.prompt.contains("Implementation result:"));
        assert!(action.prompt.contains("Summary: Changed AGENTS.md"));
        assert!(
            action
                .prompt
                .contains("Plan doc: docs/plans/update_agents.md")
        );
        assert!(action.prompt.contains("Implementation body"));

        let result = cowboy_workflow_lua::run_step(
            &bundle,
            "revise",
            serde_json::json!({
                "request": "Let's implement a feature",
                "prev": {
                    "step": "review",
                    "status": "changes_requested",
                    "fields": {
                        "feedback": "Remove generated state from the change set",
                        "plan_doc": "docs/plans/update_agents.md",
                    },
                    "body": "Review body",
                },
            }),
        )
        .unwrap();
        let StepAction::Agent(action) = result.action else {
            panic!("expected revise step to call its agent")
        };
        assert!(action.prompt.contains("Reviewer feedback:"));
        assert!(action.prompt.contains("Status: changes_requested"));
        assert!(
            action
                .prompt
                .contains("Feedback: Remove generated state from the change set")
        );
        assert!(
            action
                .prompt
                .contains("Plan doc: docs/plans/update_agents.md")
        );
        assert!(
            action
                .prompt
                .contains("Address only the reviewer feedback above")
        );
    }

    #[tokio::test]
    async fn example_workflows_enforce_plan_document_todo_contract() {
        let examples_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../..")
            .join("examples/workflows")
            .canonicalize()
            .unwrap();
        let catalog = WorkflowCatalogLoader::new()
            .without_builtin()
            .with_project_dir(&examples_root)
            .load_catalog()
            .unwrap();
        let source_ref = catalog.workflows.get("workflows/feature").unwrap();
        let compiled = cowboy_workflow_lua::load(source_ref).unwrap();
        let plan_doc = "docs/plans/example.md";
        let reviewed_plan = "## Plan\nDo it\n\n## Changes\n- Update code\n\n## Tests to be added/updated\n- Add coverage\n\n## How to verify\n- Run tests\n\n## TODO\n- [ ] Update code";

        let result = cowboy_workflow_lua::run_step(
            &compiled.source_bundle,
            "plan",
            serde_json::json!({ "request": "add a status command" }),
        )
        .unwrap();
        let StepAction::Agent(plan_action) = result.action else {
            panic!("expected plan step to call its agent")
        };
        assert!(plan_action.prompt.contains("docs/plans/"));
        assert!(plan_action.prompt.contains("snake_case"));
        assert!(plan_action.prompt.contains("Create `docs/plans`"));
        assert!(plan_action.prompt.contains("Tests to be added/updated"));
        assert!(plan_action.prompt.contains("- [ ]"));
        let fields = &plan_action.output.as_ref().unwrap().fields;
        assert_eq!(fields["plan_doc"].field_type, FieldType::String);
        assert_eq!(fields.get("todo"), None);

        let result = cowboy_workflow_lua::run_step(
            &compiled.source_bundle,
            "review_plan",
            serde_json::json!({
                "request": "add a status command",
                "prev": {
                    "step": "plan",
                    "status": "ready",
                    "fields": {
                        "summary": "Example",
                        "plan_doc": plan_doc,
                        "files": [plan_doc],
                    },
                    "body": reviewed_plan,
                },
            }),
        )
        .unwrap();
        let StepAction::Agent(review_plan_action) = result.action else {
            panic!("expected review_plan step to call its agent")
        };
        assert!(
            review_plan_action
                .prompt
                .contains("Plan doc: docs/plans/example.md")
        );
        assert!(
            review_plan_action
                .prompt
                .contains("docs/plans/<snake_case_summary>.md")
        );
        let fields = &review_plan_action.output.as_ref().unwrap().fields;
        assert_eq!(fields["plan_doc"].field_type, FieldType::String);

        let result = cowboy_workflow_lua::run_step(
            &compiled.source_bundle,
            "confirm_plan_input",
            serde_json::json!({
                "steps_executed": 6,
                "prev": {
                    "step": "confirm_plan",
                    "action": "wait_for_input",
                    "status": "provided",
                    "fields": { "input": "yes", "plan": reviewed_plan, "plan_doc": plan_doc },
                },
            }),
        )
        .unwrap();
        let StepAction::Status(confirm_action) = result.action else {
            panic!("expected confirm_plan to preserve the approved plan")
        };
        assert_eq!(confirm_action.status, "confirmed");
        assert_eq!(confirm_action.fields["plan"], reviewed_plan);
        assert_eq!(confirm_action.fields["plan_doc"], plan_doc);
        assert_eq!(confirm_action.body, reviewed_plan);

        let result = cowboy_workflow_lua::run_step(
            &compiled.source_bundle,
            "implement",
            serde_json::json!({
                "request": "add a status command",
                "prev": {
                    "step": "confirm_plan",
                    "status": "confirmed",
                    "fields": { "plan": reviewed_plan, "plan_doc": plan_doc },
                    "body": reviewed_plan,
                },
            }),
        )
        .unwrap();
        let StepAction::Agent(implement_action) = result.action else {
            panic!("expected implement step to call its agent")
        };
        assert!(implement_action.prompt.contains("Approved plan:"));
        assert!(
            implement_action
                .prompt
                .contains("Plan doc: docs/plans/example.md")
        );
        assert!(implement_action.prompt.contains("## TODO"));
        assert!(implement_action.prompt.contains("- [ ] Update code"));
        assert!(
            implement_action
                .prompt
                .contains("changing each completed `- [ ] TODO-NN` item to `- [x] TODO-NN`")
        );
        let fields = &implement_action.output.as_ref().unwrap().fields;
        assert_eq!(fields["plan_doc"].field_type, FieldType::String);

        let result = cowboy_workflow_lua::run_step(
            &compiled.source_bundle,
            "test",
            serde_json::json!({
                "request": "add a status command",
                "prev": {
                    "step": "implement",
                    "status": "implemented",
                    "fields": {
                        "summary": "Changed code",
                        "plan_doc": plan_doc,
                        "files": ["src/main.rs"],
                        "implementation_commands": [],
                        "implementation_evidence": [],
                    },
                },
            }),
        )
        .unwrap();
        let StepAction::Agent(test_action) = result.action else {
            panic!("expected test step to call its agent")
        };
        assert!(
            test_action
                .prompt
                .contains("Plan doc: docs/plans/example.md")
        );
        let fields = &test_action.output.as_ref().unwrap().fields;
        assert_eq!(fields["plan_doc"].field_type, FieldType::String);

        let result = cowboy_workflow_lua::run_step(
            &compiled.source_bundle,
            "review",
            serde_json::json!({
                "request": "add a status command",
                "prev": {
                    "step": "test",
                    "status": "passed",
                    "fields": {
                        "summary": "Tests passed",
                        "plan_doc": plan_doc,
                        "commands": ["cargo test"],
                        "failures": [],
                        "implementation_commands": [],
                        "implementation_evidence": [],
                        "tester_commands": [],
                        "tester_evidence": [],
                    },
                },
            }),
        )
        .unwrap();
        let StepAction::Agent(review_action) = result.action else {
            panic!("expected review step to call its agent")
        };
        assert!(
            review_action
                .prompt
                .contains("Plan doc: docs/plans/example.md")
        );
        assert!(
            review_action
                .prompt
                .contains("complete Pass 1 for every required `TODO-NN` in plan order")
        );
        assert!(
            review_action
                .prompt
                .contains("An unchecked required TODO must remain visible")
        );
        let fields = &review_action.output.as_ref().unwrap().fields;
        assert_eq!(fields["plan_doc"].field_type, FieldType::String);

        let result = cowboy_workflow_lua::run_step(
            &compiled.source_bundle,
            "revise",
            serde_json::json!({
                "request": "add a status command",
                "prev": {
                    "step": "review",
                    "status": "changes_requested",
                    "fields": {
                        "feedback": "Fix one TODO",
                        "plan_doc": plan_doc,
                        "implementation_commands": [],
                        "implementation_evidence": [],
                    },
                },
            }),
        )
        .unwrap();
        let StepAction::Agent(revise_action) = result.action else {
            panic!("expected revise step to call its agent")
        };
        assert!(
            revise_action
                .prompt
                .contains("Plan doc: docs/plans/example.md")
        );
        let fields = &revise_action.output.as_ref().unwrap().fields;
        assert_eq!(fields["plan_doc"].field_type, FieldType::String);

        let result = cowboy_workflow_lua::run_step(
            &compiled.source_bundle,
            "confirm_result_input",
            serde_json::json!({
                "steps_executed": 9,
                "prev": {
                    "step": "confirm_result",
                    "action": "wait_for_input",
                    "status": "provided",
                    "fields": { "input": "fix one more thing", "plan_doc": plan_doc },
                },
            }),
        )
        .unwrap();
        let StepAction::Status(confirm_result_action) = result.action else {
            panic!("expected confirm_result to preserve plan_doc with feedback")
        };
        assert_eq!(confirm_result_action.status, "changes_requested");
        assert_eq!(
            confirm_result_action.fields["feedback"],
            "fix one more thing"
        );
        assert_eq!(confirm_result_action.fields["plan_doc"], plan_doc);
    }

    #[tokio::test]
    async fn workflow_runtime_plan_reviewer_receives_persisted_user_feedback() {
        let responses = vec![
            r#"---
status: ready
summary: Initial plan
user_feedback: []
goal: Preserve reviewer feedback context
validation: cargo test -p cowboy-workflow-engine
plan_doc: docs/plans/example.md
files: [docs/plans/example.md]
---
Initial plan body"#
                .to_string(),
            r#"---
status: approved
plan: Initial reviewed plan
user_feedback: []
goal: Preserve reviewer feedback context
validation: cargo test -p cowboy-workflow-engine
plan_doc: docs/plans/example.md
---
Initial review body"#
                .to_string(),
            r#"---
status: ready
summary: Revised plan keeps the command syntax
user_feedback:
  - "Plan confirmation: Keep the existing command syntax"
goal: Preserve reviewer feedback context
validation: cargo test -p cowboy-workflow-engine
plan_doc: docs/plans/example.md
files: [docs/plans/example.md]
---
Revised plan body"#
                .to_string(),
            r#"---
status: approved
plan: Revised reviewed plan
user_feedback:
  - "Plan confirmation: Keep the existing command syntax"
goal: Preserve reviewer feedback context
validation: cargo test -p cowboy-workflow-engine
plan_doc: docs/plans/example.md
---
Revised review body"#
                .to_string(),
        ];
        let dir = tempfile::tempdir().unwrap();
        let factory = ScriptedAgentFactory::new(responses);
        let runtime = runtime_for_example_workflow(&dir, factory.clone()).await;

        let start = runtime
            .start_run_with_workflow("workflows/feature", "preserve feedback for plan reviewers")
            .await
            .unwrap();
        let run_id = start.run.id.clone();
        let input_id = waiting_input_id(&start).to_string();
        let revised = runtime
            .provide_input_run(&run_id, &input_id, "Keep the existing command syntax")
            .await
            .unwrap();

        assert!(matches!(
            revised.run.status,
            RunStatus::WaitingForInput { .. }
        ));
        let persisted_review = command_output_record(&runtime, &revised).await;
        assert_eq!(persisted_review.step, "review_plan");
        assert_eq!(
            persisted_review.output.unwrap().fields["user_feedback"],
            serde_json::json!(["Plan confirmation: Keep the existing command syntax"])
        );

        let prompts = factory.prompts();
        assert_eq!(prompts.len(), 4);
        let revised_review_prompt = &prompts[3];
        assert!(
            revised_review_prompt.contains("- Plan confirmation: Keep the existing command syntax")
        );
        assert!(revised_review_prompt.contains("Plan doc: docs/plans/example.md"));
        assert!(
            revised_review_prompt
                .contains("Evaluate the revised work against the complete user feedback history")
        );
        factory.assert_exhausted();
    }

    #[tokio::test]
    async fn workflow_runtime_preserves_result_feedback_through_commit_recovery() {
        let result_feedback = "The TUI help still omits the flag";
        let responses = vec![
            r#"---
status: ready
summary: Initial plan
user_feedback: []
goal: Preserve reviewer feedback context
validation: cargo test -p cowboy-workflow-engine
plan_doc: docs/plans/example.md
files: [docs/plans/example.md]
---
Initial plan body"#
                .to_string(),
            r#"---
status: approved
plan: Initial reviewed plan
user_feedback: []
goal: Preserve reviewer feedback context
validation: cargo test -p cowboy-workflow-engine
plan_doc: docs/plans/example.md
---
Initial review body"#
                .to_string(),
            r#"---
status: implemented
summary: Initial implementation
user_feedback: []
goal: Preserve reviewer feedback context
validation: cargo test -p cowboy-workflow-engine
plan_doc: docs/plans/example.md
files: [src/main.rs]
implementation_commands: []
implementation_evidence: []
---
Initial implementation body"#
                .to_string(),
            r#"---
status: passed
summary: Initial tests passed
user_feedback: []
goal: Preserve reviewer feedback context
validation: cargo test -p cowboy-workflow-engine
plan_doc: docs/plans/example.md
implementation_commands: []
implementation_evidence: []
tester_commands: []
tester_evidence: []
commands: [cargo test -p cowboy-workflow-engine]
failures: []
---
Initial test body"#
                .to_string(),
            r#"---
status: approved
user_feedback: []
goal: Preserve reviewer feedback context
validation: cargo test -p cowboy-workflow-engine
plan_doc: docs/plans/example.md
implementation_commands: []
implementation_evidence: []
tester_commands: []
tester_evidence: []
---
Initial implementation review"#
                .to_string(),
            r#"---
status: changes_requested
feedback: Update the TUI help
user_feedback:
  - "Result confirmation: The TUI help still omits the flag"
goal: Preserve reviewer feedback context
validation: cargo test -p cowboy-workflow-engine
plan_doc: docs/plans/example.md
implementation_commands: []
implementation_evidence: []
tester_commands: []
tester_evidence: []
---
Result feedback review"#
                .to_string(),
            r#"---
status: implemented
summary: Updated the TUI help
user_feedback:
  - "Result confirmation: The TUI help still omits the flag"
goal: Preserve reviewer feedback context
validation: cargo test -p cowboy-workflow-engine
plan_doc: docs/plans/example.md
files: [src/main.rs]
implementation_commands: []
implementation_evidence: []
---
Revised implementation"#
                .to_string(),
            r#"---
status: passed
summary: Focused TUI tests passed
user_feedback:
  - "Result confirmation: The TUI help still omits the flag"
goal: Preserve reviewer feedback context
validation: cargo test -p cowboy-workflow-engine
plan_doc: docs/plans/example.md
implementation_commands: []
implementation_evidence: []
tester_commands: []
tester_evidence: []
commands: [cargo test -p cowboy]
failures: []
---
Revised tests"#
                .to_string(),
            r#"---
status: approved
user_feedback:
  - "Result confirmation: The TUI help still omits the flag"
goal: Preserve reviewer feedback context
validation: cargo test -p cowboy-workflow-engine
plan_doc: docs/plans/example.md
work_dir: docs/plans/example
rca_doc: docs/plans/example/rca.md
repro_test: crates/workflow/engine/src/runtime.rs::workflow_runtime_preserves_result_feedback_through_commit_recovery
implementation_commands: []
implementation_evidence: []
tester_commands: []
tester_evidence: []
---
Revised implementation review"#
                .to_string(),
            r#"---
status: blocked
summary: Commit backend unavailable
user_feedback:
  - "Result confirmation: The TUI help still omits the flag"
goal: Preserve reviewer feedback context
validation: cargo test -p cowboy-workflow-engine
plan_doc: docs/plans/example.md
work_dir: docs/plans/example
rca_doc: docs/plans/example/rca.md
repro_test: crates/workflow/engine/src/runtime.rs::workflow_runtime_preserves_result_feedback_through_commit_recovery
---
Commit blocked"#
                .to_string(),
            r#"---
status: user_required
blocker_reason: The commit backend requires credentials that are unavailable to the agent
blocker_resolution: Restore the commit backend credentials
blocker_statement: Commit blocked
blocked_from_step: commit
blocked_from_status: blocked
user_feedback:
  - "Result confirmation: The TUI help still omits the flag"
goal: Preserve reviewer feedback context
validation: cargo test -p cowboy-workflow-engine
plan_doc: docs/plans/example.md
work_dir: docs/plans/example
rca_doc: docs/plans/example/rca.md
repro_test: crates/workflow/engine/src/runtime.rs::workflow_runtime_preserves_result_feedback_through_commit_recovery
---
Commit requires user action"#
                .to_string(),
            r#"---
status: implemented
summary: Retried implementation after commit recovery
user_feedback:
  - "Result confirmation: The TUI help still omits the flag"
goal: Preserve reviewer feedback context
validation: cargo test -p cowboy-workflow-engine
plan_doc: docs/plans/example.md
work_dir: docs/plans/example
rca_doc: docs/plans/example/rca.md
repro_test: crates/workflow/engine/src/runtime.rs::workflow_runtime_preserves_result_feedback_through_commit_recovery
files: [src/main.rs]
implementation_commands: []
implementation_evidence: []
---
Recovered implementation"#
                .to_string(),
            r#"---
status: passed
summary: Recovery tests passed
user_feedback:
  - "Result confirmation: The TUI help still omits the flag"
goal: Preserve reviewer feedback context
validation: cargo test -p cowboy-workflow-engine
plan_doc: docs/plans/example.md
work_dir: docs/plans/example
rca_doc: docs/plans/example/rca.md
repro_test: crates/workflow/engine/src/runtime.rs::workflow_runtime_preserves_result_feedback_through_commit_recovery
implementation_commands: []
implementation_evidence: []
tester_commands: []
tester_evidence: []
commands: [cargo test -p cowboy]
failures: []
---
Recovery tests"#
                .to_string(),
            r#"---
status: approved
user_feedback:
  - "Result confirmation: The TUI help still omits the flag"
goal: Preserve reviewer feedback context
validation: cargo test -p cowboy-workflow-engine
plan_doc: docs/plans/example.md
work_dir: docs/plans/example
rca_doc: docs/plans/example/rca.md
repro_test: crates/workflow/engine/src/runtime.rs::workflow_runtime_preserves_result_feedback_through_commit_recovery
implementation_commands: []
implementation_evidence: []
tester_commands: []
tester_evidence: []
---
Recovery implementation review"#
                .to_string(),
        ];
        let dir = tempfile::tempdir().unwrap();
        let factory = ScriptedAgentFactory::new(responses);
        let runtime = runtime_for_example_workflow(&dir, factory.clone()).await;

        let mut report = runtime
            .start_run_with_workflow(
                "workflows/feature",
                "preserve feedback for implementation reviewers",
            )
            .await
            .unwrap();
        let run_id = report.run.id.clone();
        let input_id = waiting_input_id(&report).to_string();
        report = runtime
            .provide_input_run(&run_id, &input_id, "yes")
            .await
            .unwrap();

        let input_id = waiting_input_id(&report).to_string();
        report = runtime
            .provide_input_run(&run_id, &input_id, result_feedback)
            .await
            .unwrap();

        let persisted_review = command_output_record(&runtime, &report).await;
        assert_eq!(persisted_review.step, "review");
        let pre_recovery_prompt = persisted_review.input.prompt.as_deref().unwrap();
        assert!(pre_recovery_prompt.contains("Goal: Preserve reviewer feedback context"));
        assert!(pre_recovery_prompt.contains("Validation: cargo test -p cowboy-workflow-engine"));
        let review_output = persisted_review.output.unwrap();
        assert_eq!(
            review_output.fields["user_feedback"],
            serde_json::json!([format!("Result confirmation: {result_feedback}")])
        );
        assert_eq!(
            review_output.fields["goal"],
            "Preserve reviewer feedback context"
        );
        assert_eq!(
            review_output.fields["validation"],
            "cargo test -p cowboy-workflow-engine"
        );

        let input_id = waiting_input_id(&report).to_string();
        report = runtime
            .provide_input_run(&run_id, &input_id, "yes")
            .await
            .unwrap();
        assert!(matches!(
            report.run.status,
            RunStatus::WaitingForInput { ref step, .. } if step == "blocked"
        ));
        let persisted_blocker_review = command_output_record(&runtime, &report).await;
        assert_eq!(persisted_blocker_review.step, "review_blocker");
        let commit_output = persisted_blocker_review.output.unwrap();
        assert_eq!(commit_output.fields["work_dir"], "docs/plans/example");
        assert_eq!(commit_output.fields["plan_doc"], "docs/plans/example.md");
        assert_eq!(commit_output.fields["rca_doc"], "docs/plans/example/rca.md");
        assert_eq!(
            commit_output.fields["repro_test"],
            "crates/workflow/engine/src/runtime.rs::workflow_runtime_preserves_result_feedback_through_commit_recovery"
        );

        let prompts_before_recovery = factory.prompts();
        let commit_prompt = &prompts_before_recovery[9];
        assert!(commit_prompt.contains(&format!("- Result confirmation: {result_feedback}")));
        assert!(
            commit_prompt
                .contains("Preserve `user_feedback` exactly in output fields when present.")
        );
        for label in ["Work dir", "Plan doc", "RCA doc", "Repro test"] {
            assert!(
                commit_prompt.contains(&format!("{label}:")),
                "commit prompt should contain {label}"
            );
        }

        let input_id = waiting_input_id(&report).to_string();
        report = runtime
            .provide_input_run(&run_id, &input_id, "/route implement")
            .await
            .unwrap();

        let persisted_recovery_review = command_output_record(&runtime, &report).await;
        assert_eq!(persisted_recovery_review.step, "review");
        let post_recovery_prompt = persisted_recovery_review.input.prompt.as_deref().unwrap();
        assert!(post_recovery_prompt.contains("Goal: Preserve reviewer feedback context"));
        assert!(post_recovery_prompt.contains("Validation: cargo test -p cowboy-workflow-engine"));
        let recovery_output = persisted_recovery_review.output.unwrap();
        assert_eq!(
            recovery_output.fields["user_feedback"],
            serde_json::json!([format!("Result confirmation: {result_feedback}")])
        );
        assert_eq!(
            recovery_output.fields["goal"],
            "Preserve reviewer feedback context"
        );
        assert_eq!(
            recovery_output.fields["validation"],
            "cargo test -p cowboy-workflow-engine"
        );
        assert_eq!(recovery_output.fields["work_dir"], "docs/plans/example");
        assert_eq!(recovery_output.fields["plan_doc"], "docs/plans/example.md");
        assert_eq!(
            recovery_output.fields["rca_doc"],
            "docs/plans/example/rca.md"
        );
        assert_eq!(
            recovery_output.fields["repro_test"],
            "crates/workflow/engine/src/runtime.rs::workflow_runtime_preserves_result_feedback_through_commit_recovery"
        );

        let prompts = factory.prompts();
        assert_eq!(prompts.len(), 14);
        let result_review_prompt = &prompts[8];
        assert!(
            result_review_prompt.contains(&format!("- Result confirmation: {result_feedback}"))
        );
        assert!(result_review_prompt.contains("Tester command records: array(empty)"));
        assert!(result_review_prompt.contains("Plan doc: docs/plans/example.md"));
        assert!(result_review_prompt.contains("Goal: Preserve reviewer feedback context"));
        assert!(result_review_prompt.contains("Validation: cargo test -p cowboy-workflow-engine"));

        let recovery_review_prompt = &prompts[13];
        assert!(
            recovery_review_prompt.contains(&format!("- Result confirmation: {result_feedback}"))
        );
        assert!(recovery_review_prompt.contains("Tester command records: array(empty)"));
        assert!(recovery_review_prompt.contains("Goal: Preserve reviewer feedback context"));
        assert!(
            recovery_review_prompt.contains("Validation: cargo test -p cowboy-workflow-engine")
        );
        assert!(recovery_review_prompt.contains("Work dir: docs/plans/example"));
        assert!(recovery_review_prompt.contains("Plan doc: docs/plans/example.md"));
        assert!(recovery_review_prompt.contains("RCA doc: docs/plans/example/rca.md"));
        assert!(recovery_review_prompt.contains(
            "Repro test: crates/workflow/engine/src/runtime.rs::workflow_runtime_preserves_result_feedback_through_commit_recovery"
        ));
        factory.assert_exhausted();
    }

    #[tokio::test]
    async fn example_blocked_step_requests_user_direction() {
        let examples_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../..")
            .join("examples/workflows")
            .canonicalize()
            .unwrap();
        let catalog = WorkflowCatalogLoader::new()
            .without_builtin()
            .with_project_dir(&examples_root)
            .load_catalog()
            .unwrap();
        let source_ref = catalog.workflows.get("workflows/feature").unwrap();
        let compiled = cowboy_workflow_lua::load(source_ref).unwrap();
        assert_eq!(
            compiled.definition.steps["blocked"].transitions.by_status["provided"],
            "blocked_input"
        );
        assert_eq!(
            compiled.definition.steps["blocked_input"]
                .transitions
                .by_status["triaged"],
            "triage_blocked"
        );
        assert_eq!(
            compiled.definition.steps["triage_blocked"]
                .transitions
                .by_status["plan"],
            "plan"
        );
        assert_eq!(
            compiled.definition.steps["triage_blocked"]
                .transitions
                .by_status["implement"],
            "implement"
        );
        assert_eq!(
            compiled.definition.steps["triage_blocked"]
                .transitions
                .by_status["revise"],
            "revise"
        );

        let result = cowboy_workflow_lua::run_step(
            &compiled.source_bundle,
            "blocked",
            serde_json::json!({
                "steps_executed": 10,
                "resume": {},
                "prev": {
                    "step": "implement",
                    "status": "blocked",
                    "fields": { "summary": "Need credentials" },
                    "body": "Cannot continue without access",
                },
            }),
        )
        .unwrap();
        let StepAction::WaitForInput(action) = result.action else {
            panic!("expected blocked step to ask the user")
        };
        assert_eq!(action.id, "blocked_10");
        assert!(
            action
                .message
                .contains("The blocker reviewer determined that user action is required.")
        );
        assert!(action.message.contains("feature workflow blocked"));
        assert!(action.message.contains("Required user action:"));
        assert!(action.choices.is_empty());

        let blocked_response = "Credentials are available now; continue implementation.";
        let result = cowboy_workflow_lua::run_step(
            &compiled.source_bundle,
            "blocked_input",
            serde_json::json!({
                "steps_executed": 11,
                "prev": {
                    "step": "blocked",
                    "action": "wait_for_input",
                    "status": "provided",
                    "fields": {
                        "input": blocked_response,
                        "summary": "Need credentials",
                        "plan_doc": "docs/plans/example.md",
                        "blocked_from_step": "implement",
                        "blocked_from_status": "blocked"
                    },
                    "body": blocked_response,
                },
            }),
        )
        .unwrap();
        let StepAction::Status(action) = result.action else {
            panic!("expected blocked input to be recorded")
        };
        assert_eq!(action.status, "triaged");
        assert_eq!(action.fields["summary"], "Need credentials");
        assert_eq!(action.fields["plan_doc"], "docs/plans/example.md");
        assert_eq!(action.fields["blocked_response"], blocked_response);
        assert_eq!(action.fields["blocked_from_step"], "implement");
        assert_eq!(action.fields["blocked_from_status"], "blocked");
        assert!(action.body.contains("User response:"));

        let result = cowboy_workflow_lua::run_step(
            &compiled.source_bundle,
            "triage_blocked",
            serde_json::json!({
                "prev": {
                    "step": "blocked",
                    "status": "triaged",
                    "fields": {
                        "summary": "Need credentials",
                        "plan_doc": "docs/plans/example.md",
                        "blocked_response": blocked_response,
                        "blocked_from_step": "implement",
                        "blocked_from_status": "blocked"
                    },
                    "body": "Workflow was blocked. User response:\nCredentials are available now; continue implementation.",
                },
            }),
        )
        .unwrap();
        let StepAction::Status(action) = result.action else {
            panic!("expected triage to route back to implementation")
        };
        assert_eq!(action.status, "implement");
        assert_eq!(action.fields["feedback"], blocked_response);
        assert_eq!(action.fields["plan_doc"], "docs/plans/example.md");
        assert_eq!(action.fields["blocked_from_step"], "implement");

        let result = cowboy_workflow_lua::run_step(
            &compiled.source_bundle,
            "implement",
            serde_json::json!({
                "request": "add a status command",
                "prev": {
                    "step": "triage_blocked",
                    "status": "implement",
                    "fields": {
                        "summary": "Blocked workflow triaged to implement",
                        "feedback": blocked_response,
                        "plan_doc": "docs/plans/example.md",
                        "files": [],
                        "blocked_from_step": "implement",
                        "blocked_from_status": "blocked"
                    },
                    "body": "Blocked workflow user response:\nCredentials are available now; continue implementation.",
                },
            }),
        )
        .unwrap();
        let StepAction::Agent(action) = result.action else {
            panic!("expected implement step to receive triage context")
        };
        assert!(action.prompt.contains(blocked_response));

        let result = cowboy_workflow_lua::run_step(
            &compiled.source_bundle,
            "triage_blocked",
            serde_json::json!({
                "prev": {
                    "step": "blocked",
                    "status": "provided",
                    "fields": {
                        "blocked_response": "/route plan",
                        "blocked_from_step": "implement"
                    },
                },
            }),
        )
        .unwrap();
        let StepAction::Status(action) = result.action else {
            panic!("expected explicit route to return to planning")
        };
        assert_eq!(action.status, "plan");

        let result = cowboy_workflow_lua::run_step(
            &compiled.source_bundle,
            "triage_blocked",
            serde_json::json!({
                "prev": {
                    "step": "blocked",
                    "status": "provided",
                    "fields": {
                        "blocked_response": "The dependency is fixed; continue.",
                        "blocked_from_step": "revise",
                        "implementation_commands": [
                            {
                                "subject_kind": "todo",
                                "subject_id": "TODO-01",
                                "procedure_index": 1,
                                "command": "cargo test -p sample focused_contract",
                                "exit_status": 0
                            }
                        ],
                        "implementation_evidence": [
                            {
                                "subject_kind": "todo",
                                "subject_id": "TODO-01",
                                "subject": "Implement the focused contract",
                                "source": "implementer",
                                "procedure": {
                                    "kind": "command",
                                    "steps": ["cargo test -p sample focused_contract"]
                                },
                                "expected_result": "The focused contract passes",
                                "observed_result": "The focused contract passed",
                                "applicability": "applicable",
                                "match": "matched",
                                "comparisons": []
                            }
                        ]
                    },
                },
            }),
        )
        .unwrap();
        let StepAction::Status(action) = result.action else {
            panic!("expected triage to route back to revision")
        };
        assert_eq!(action.status, "revise");
    }

    #[tokio::test]
    async fn example_triage_blocked_reconstructs_implementation_when_revise_evidence_is_missing() {
        let examples_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../..")
            .join("examples/workflows")
            .canonicalize()
            .unwrap();
        let catalog = WorkflowCatalogLoader::new()
            .without_builtin()
            .with_project_dir(&examples_root)
            .load_catalog()
            .unwrap();
        let source_ref = catalog.workflows.get("workflows/feature").unwrap();
        let compiled = cowboy_workflow_lua::load(source_ref).unwrap();

        // A route request to "revise" without reconstructed implementation
        // evidence must be rejected and sent back to "implement" instead,
        // preventing a blocker recovery loop that skips re-validation.
        let result = cowboy_workflow_lua::run_step(
            &compiled.source_bundle,
            "triage_blocked",
            serde_json::json!({
                "prev": {
                    "step": "blocked",
                    "status": "provided",
                    "fields": {
                        "blocked_response": "The dependency is fixed; continue.",
                        "blocked_from_step": "revise"
                    },
                },
            }),
        )
        .unwrap();
        let StepAction::Status(action) = result.action else {
            panic!("expected triage to route to implementation reconstruction")
        };
        assert_eq!(action.status, "implement");
        assert!(action.fields["feedback"].as_str().unwrap().contains(
            "Implementation context must be reconstructed before evidence-dependent recovery",
        ));
    }

    #[tokio::test]
    async fn catalog_loads_filesystem_workflow_description() {
        let dir = tempfile::tempdir().unwrap();
        let workflow_dir = dir.path().join("workflows");
        fs::create_dir(&workflow_dir).unwrap();
        fs::write(
            workflow_dir.join("review.lua"),
            r#"
            local start = step("start")
            start.run = function(ctx) return action.status { status = "success" } end
            return workflow("review", start, { description = "reviews code" })
            "#,
        )
        .unwrap();
        let runtime = WorkflowRuntime::new(RuntimeConfig {
            cwd: dir.path().to_path_buf(),
            state_dir: dir.path().join("state"),
            workflow_store: dir.path().join("state/data.db"),
            workflow_dirs: vec![workflow_dir],
            allowed_env: Vec::new(),
            allowed_cmds: None,
            agents: vec![AgentRuntimeConfig {
                name: "default".to_string(),
                command: "unused-agent".to_string(),
                args: Vec::new(),
                backend: DEFAULT_BACKEND_KIND.to_string(),
                model: Some(ModelInfo::default()),
                access: AgentAccess::default(),
                allowed_env: Vec::new(),
                watchdog: AgentWatchdogRuntimeConfig::default(),
                startup_readiness: None,
            }],
            config_sets: BTreeMap::from([(
                "default".to_string(),
                RunnerLimitsConfig {
                    max_steps_per_run: 5,
                    max_visits_per_step: 5,
                    max_retries_per_run: 200,
                    max_retries_per_step: 2,
                },
            )]),
        })
        .await
        .unwrap();

        let catalog = runtime.catalog().unwrap();
        assert_eq!(
            catalog.workflows["review"].description.as_deref(),
            Some("reviews code")
        );
        // The built-in workflow keeps its own hard-coded description.
        assert!(catalog.workflows["default"].description.is_some());
    }

    #[tokio::test]
    async fn snapshot_from_run_uses_workflow_entry_not_first_import() {
        let now = Utc::now();
        let run = Run {
            id: "run-1".to_string(),
            workflow: WorkflowSnapshot {
                name: "workflows/feature".to_string(),
                api_version: 1,
                hash: "hash".to_string(),
                sources: BTreeMap::from([
                    (
                        "roles/developer.lua".to_string(),
                        r#"return role("developer", "Implement work")"#.to_string(),
                    ),
                    (
                        "roles/planner.lua".to_string(),
                        r#"return role("planner", "Plan work")"#.to_string(),
                    ),
                    (
                        "workflows/feature.lua".to_string(),
                        r#"
                    local developer = require("roles/developer.lua")
                    local planner = require("roles/planner.lua")
                    local start = step("start", { role = planner })
                    start.run = function(ctx) return action.status { status = "success" } end
                    local finish = step("finish", { role = developer })
                    finish.run = function(ctx) return action.status { status = "success" } end
                    start:on("success", finish)
                    return workflow("feature", start)
                    "#
                        .to_string(),
                    ),
                ]),
            },
            original_request: "do it".to_string(),
            fields: BTreeMap::new(),
            request_topic: None,
            config_set: Default::default(),
            parent: None,
            restart_source_run_id: None,
            status: RunStatus::Running,
            retries_used: 0,
            step: StepState {
                pending_workflow: None,
                pending_delay: None,
                next: "start".to_string(),
                head: None,
                executed: 0,
                visits: BTreeMap::new(),
                retries_used: Default::default(),
            },
            active_duration_ms: 0,
            created_at: now,
            updated_at: now,
        };

        for (name, entry) in [
            ("workflows/feature", "workflows/feature.lua"),
            (r"workflows\feature", "workflows/feature.lua"),
            ("feature", "feature.lua"),
        ] {
            let mut run = run.clone();
            run.workflow.name = name.to_string();
            let source = run
                .workflow
                .sources
                .remove("workflows/feature.lua")
                .unwrap();
            run.workflow.sources.insert(entry.to_string(), source);
            let original = run.clone();

            let snapshot = snapshot_from_run(&run);
            assert_eq!(snapshot.entry, entry);
            assert_eq!(snapshot.files, run.workflow.sources);
            assert_eq!(run, original);
            let definition = cowboy_workflow_lua::compile_snapshot(&snapshot).unwrap();
            assert_eq!(definition.name, "feature");
            assert_eq!(definition.head, "start");
            assert_eq!(definition.roles.len(), 2);
            assert_eq!(definition.steps.len(), 2);
        }
    }

    #[test]
    fn snapshot_from_run_preserves_missing_entry_fallback() {
        let mut run = summary_test_run("run-snapshot", RunStatus::Running, None);
        assert_eq!(snapshot_from_run(&run).entry, "default.lua");

        run.workflow.sources = BTreeMap::from([
            ("roles/developer.lua".to_string(), "developer".to_string()),
            ("roles/planner.lua".to_string(), "planner".to_string()),
        ]);
        let snapshot = snapshot_from_run(&run);
        assert_eq!(snapshot.entry, "roles/developer.lua");
        assert_eq!(snapshot.files, run.workflow.sources);
    }

    #[tokio::test]
    async fn provide_input_run_restores_windows_named_snapshot_with_imports() {
        let dir = tempfile::tempdir().unwrap();
        let workflow_dir = dir.path().join("workflows");
        fs::create_dir_all(workflow_dir.join("roles")).unwrap();
        fs::create_dir_all(workflow_dir.join("workflows")).unwrap();
        fs::write(
            workflow_dir.join("roles/developer.lua"),
            r#"return role("developer", "Implement work")"#,
        )
        .unwrap();
        fs::write(
            workflow_dir.join("roles/planner.lua"),
            r#"return role("planner", "Plan work")"#,
        )
        .unwrap();
        fs::write(
            workflow_dir.join("workflows/feature.lua"),
            r#"
            local developer = require("roles/developer.lua")
            local planner = require("roles/planner.lua")
            local ask = step("ask", { role = planner })
            ask.run = function(ctx)
              return action.wait_for_input { id = "approval", message = "Approve?", fields = { carried = "ok" } }
            end
            local decide = step("decide", { role = developer })
            decide.run = function(ctx)
              return action.status { status = ctx.prev.fields.input, fields = { input = ctx.prev.fields.input, carried = ctx.prev.fields.carried } }
            end
            ask:on("provided", decide)
            return workflow("feature", ask)
            "#,
        )
        .unwrap();
        let runtime = runtime_for_workflow_dir(&dir, workflow_dir).await;
        let workflow_id = runtime
            .catalog()
            .unwrap()
            .workflows
            .keys()
            .find(|id| id.replace('\\', "/") == "workflows/feature")
            .unwrap()
            .clone();
        let started = runtime
            .start_run_with_workflow(workflow_id, "request")
            .await
            .unwrap();
        assert!(matches!(
            &started.run.status,
            RunStatus::WaitingForInput { input_id, .. } if input_id == "approval"
        ));
        assert_eq!(
            started.run.workflow.sources.keys().next().unwrap(),
            "roles/developer.lua"
        );
        assert_eq!(started.run.workflow.sources.len(), 3);

        let mut waiting = started.run;
        waiting.workflow.name = r"workflows\feature".to_string();
        let store = runtime.store().unwrap();
        store.save_run(&waiting).await.unwrap();
        assert_eq!(runtime.load_run(&waiting.id).await.unwrap(), waiting);

        let report = runtime
            .provide_input_run(&waiting.id, "approval", "yes")
            .await
            .unwrap();
        assert_eq!(report.run.status, RunStatus::Completed);
        assert_eq!(report.run.workflow, waiting.workflow);
        assert_eq!(report.run.step.executed, 2);
        assert_eq!(runtime.load_run(&waiting.id).await.unwrap(), report.run);
        let record = store
            .load_step_record(report.run.step.head.as_ref().unwrap())
            .await
            .unwrap();
        let output = record.output.unwrap();
        assert_eq!(output.status, "yes");
        assert_eq!(output.fields["input"], "yes");
        assert_eq!(output.fields["carried"], "ok");
        let input_record = store
            .load_step_record(record.prev.as_ref().unwrap())
            .await
            .unwrap();
        assert_eq!(input_record.step, "ask");
        assert_eq!(input_record.output.unwrap().status, "provided");
        assert!(input_record.prev.is_none());
    }

    async fn scripted_restart_runtime(
        dir: &tempfile::TempDir,
        workflow_dir: PathBuf,
        factory: ScriptedAgentFactory,
    ) -> WorkflowRuntime {
        WorkflowRuntime::with_dependencies(
            RuntimeConfig {
                cwd: dir.path().to_path_buf(),
                state_dir: dir.path().join("state"),
                workflow_store: dir.path().join("state/data.db"),
                workflow_dirs: vec![workflow_dir],
                allowed_env: Vec::new(),
                allowed_cmds: None,
                agents: Vec::new(),
                config_sets: BTreeMap::from([(
                    "default".to_string(),
                    RunnerLimitsConfig::default(),
                )]),
            },
            mock_runtime_dependencies(None, Some(factory)),
        )
        .await
        .unwrap()
        .with_deterministic_selector()
    }

    #[tokio::test]
    async fn restart_run_reuses_terminal_snapshot_and_resets_failed_state() {
        let dir = tempfile::tempdir().unwrap();
        let workflow_dir = dir.path().join("workflows");
        fs::create_dir(&workflow_dir).unwrap();
        fs::write(
            workflow_dir.join("restartable.lua"),
            r#"
local start = step("start")
start.run = function(ctx)
  if ctx.request == "fail" then
    return action.fail { reason = "requested failure" }
  end
  return action.status { status = "success", body = "snapshot-v1" }
end
return workflow("restartable", start)
"#,
        )
        .unwrap();
        let runtime = runtime_for_workflow_dir_with_config_sets(
            &dir,
            workflow_dir.clone(),
            BTreeMap::from([("default".to_string(), RunnerLimitsConfig::default())]),
        )
        .await;

        let completed = runtime
            .start_run_with_workflow("restartable", "complete")
            .await
            .unwrap();
        let failed = runtime
            .start_run_with_workflow("restartable", "fail")
            .await
            .unwrap();
        let completed_before = runtime.load_run(&completed.run.id).await.unwrap();
        let failed_before = runtime.load_run(&failed.run.id).await.unwrap();
        assert!(matches!(
            failed.run.status,
            RunStatus::Failed { ref reason } if reason == "requested failure"
        ));

        fs::write(
            workflow_dir.join("restartable.lua"),
            r#"
local start = step("changed")
start.run = function(ctx) return action.status { status = "success", body = "snapshot-v2" } end
return workflow("restartable", start)
"#,
        )
        .unwrap();
        let completed_restart = runtime
            .restart_run(&completed_before.id, "completed restart")
            .await
            .unwrap();
        let failed_restart = runtime
            .restart_run(&failed_before.id, "complete after failure")
            .await
            .unwrap();

        for (source, restarted) in [
            (&completed_before, &completed_restart.run),
            (&failed_before, &failed_restart.run),
        ] {
            assert_ne!(source.id, restarted.id);
            assert_eq!(source.workflow, restarted.workflow);
            assert_eq!(source.config_set, restarted.config_set);
            assert_eq!(
                restarted.restart_source_run_id.as_deref(),
                Some(source.id.as_str())
            );
            assert_eq!(restarted.status, RunStatus::Completed);
            assert_eq!(restarted.step.next, "start");
            assert_eq!(restarted.step.executed, 1);
            assert_eq!(restarted.retries_used, 0);
        }
        assert_eq!(
            runtime.load_run(&completed_before.id).await.unwrap(),
            completed_before
        );
        assert_eq!(
            runtime.load_run(&failed_before.id).await.unwrap(),
            failed_before
        );

        for status in [
            RunStatus::Running,
            RunStatus::WaitingForInput {
                step: "start".to_string(),
                input_id: "prompt".to_string(),
                message: "wait".to_string(),
                choices: Vec::new(),
                resume_callback: ResumeCallback::new("test", serde_json::json!({})).unwrap(),
            },
            RunStatus::Cancelled,
        ] {
            let mut invalid = completed_before.clone();
            invalid.id = format!("run-{}", Uuid::new_v4());
            invalid.status = status;
            runtime.store().unwrap().save_run(&invalid).await.unwrap();
            let before_count = runtime.list_runs(None).await.unwrap().len();
            assert!(runtime.restart_run(&invalid.id, "no").await.is_err());
            assert_eq!(runtime.list_runs(None).await.unwrap().len(), before_count);
        }
    }

    #[tokio::test]
    async fn inherited_restart_session_loads_exact_identity_without_static_role_replay() {
        let dir = tempfile::tempdir().unwrap();
        let workflow_dir = dir.path().join("workflows");
        fs::create_dir(&workflow_dir).unwrap();
        fs::write(
            workflow_dir.join("agent.lua"),
            r#"
local developer = role("developer", { instructions = "ROLE_RESTART_SENTINEL" })
local start = step("start", { role = developer })
start.run = function(ctx)
  return action.agent {
    role = developer,
    prompt = "Do current work",
    output = { status = { "success" }, fields = { summary = "string" } }
  }
end
return workflow("agent", start)
"#,
        )
        .unwrap();
        let response = "---\nstatus: success\nsummary: done\n---\ndone".to_string();
        let factory = ScriptedAgentFactory::new(vec![response.clone(), response]);
        let runtime = scripted_restart_runtime(&dir, workflow_dir.clone(), factory.clone()).await;
        let source = runtime
            .start_run_with_workflow("agent", "source request")
            .await
            .unwrap();
        let source_session = runtime
            .store()
            .unwrap()
            .load_role_session(&source.run.id, "developer")
            .await
            .unwrap()
            .unwrap();

        let restarted = runtime
            .restart_run(&source.run.id, "  restart\nrequest  ")
            .await
            .unwrap();
        let inherited = runtime
            .store()
            .unwrap()
            .load_role_session(&restarted.run.id, "developer")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(inherited.session_id, source_session.session_id);
        assert_eq!(
            inherited.role_instructions_sent,
            source_session.role_instructions_sent
        );
        assert_eq!(
            inherited.delivered_task_contracts,
            source_session.delivered_task_contracts
        );
        assert_eq!(
            factory.load_attempts(),
            std::slice::from_ref(&source_session.session_id)
        );
        assert_eq!(factory.created_sessions().len(), 1);
        let prompts = factory.prompts();
        let prompt = prompts.last().unwrap();
        assert!(prompt.contains("The user restarted the workflow with the following prompt:"));
        assert!(prompt.contains("  restart\nrequest  "));
        assert!(!prompt.contains("ROLE_RESTART_SENTINEL"));

        let failure_dir = tempfile::tempdir().unwrap();
        let failure_workflows = failure_dir.path().join("workflows");
        fs::create_dir(&failure_workflows).unwrap();
        fs::copy(
            workflow_dir.join("agent.lua"),
            failure_workflows.join("agent.lua"),
        )
        .unwrap();
        let failure_factory = ScriptedAgentFactory::new(vec![
            "---\nstatus: success\nsummary: source\n---\nsource".to_string(),
        ]);
        let failure_runtime =
            scripted_restart_runtime(&failure_dir, failure_workflows, failure_factory.clone())
                .await;
        let failure_source = failure_runtime
            .start_run_with_workflow("agent", "source")
            .await
            .unwrap();
        failure_factory.set_load_session_succeeds(false);
        let before_created = failure_factory.created_sessions();
        let error = failure_runtime
            .restart_run(&failure_source.run.id, "restart")
            .await
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("failed to load supplied session")
        );
        assert_eq!(failure_factory.created_sessions(), before_created);
    }

    #[tokio::test]
    async fn restart_run_atomic_seed_failure_leaves_no_target_or_event() {
        let dir = tempfile::tempdir().unwrap();
        let workflow_dir = dir.path().join("workflows");
        fs::create_dir(&workflow_dir).unwrap();
        fs::write(
            workflow_dir.join("agent.lua"),
            r#"
local developer = role("developer", { instructions = "role" })
local start = step("start", { role = developer })
start.run = function(ctx)
  return action.agent {
    role = developer,
    prompt = "work",
    output = { status = { "success" }, fields = { summary = "string" } }
  }
end
return workflow("agent", start)
"#,
        )
        .unwrap();
        let factory = ScriptedAgentFactory::new(vec![
            "---\nstatus: success\nsummary: source\n---\nsource".to_string(),
        ]);
        let runtime = scripted_restart_runtime(&dir, workflow_dir, factory).await;
        let source = runtime
            .start_run_with_workflow("agent", "source")
            .await
            .unwrap();
        let store = runtime.store().unwrap();
        let before_runs = store.list_runs().await.unwrap();
        sqlx::query(&format!(
            "CREATE TRIGGER fail_restart_session BEFORE INSERT ON role_sessions \
             WHEN NEW.run_id <> '{}' BEGIN SELECT RAISE(FAIL, 'injected restart failure'); END",
            source.run.id
        ))
        .execute(store.pool())
        .await
        .unwrap();
        let mut events = runtime.events().subscribe();

        let error = runtime
            .restart_run(&source.run.id, "restart")
            .await
            .unwrap_err();

        assert!(error.to_string().contains("injected restart failure"));
        assert_eq!(store.list_runs().await.unwrap(), before_runs);
        assert!(matches!(
            events.try_recv(),
            Err(tokio::sync::broadcast::error::TryRecvError::Empty)
        ));
        let event_files = fs::read_dir(dir.path().join("state/events"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().to_string())
            .collect::<Vec<_>>();
        assert_eq!(event_files, [format!("{}.json", source.run.id)]);
    }

    #[tokio::test]
    async fn nested_restart_recursively_reuses_child_and_grandchild_snapshots() {
        let dir = tempfile::tempdir().unwrap();
        let workflow_dir = dir.path().join("workflows");
        fs::create_dir(&workflow_dir).unwrap();
        fs::write(
            workflow_dir.join("grandchild.lua"),
            r#"
local finish = step("finish")
finish.run = function(ctx) return action.status { status = "success", body = "grandchild-v1" } end
return workflow("grandchild", finish)
"#,
        )
        .unwrap();
        fs::write(
            workflow_dir.join("child.lua"),
            r#"
local call = step("call")
call.run = function(ctx) return action.workflow { workflows = {{ id = "child", workflow = "grandchild", request = ctx.request }} } end
local done = step("done")
done.run = function(ctx) return action.status { status = "success", body = "child-v1" } end
call:on("completed", done)
return workflow("child", call)
"#,
        )
        .unwrap();
        fs::write(
            workflow_dir.join("parent.lua"),
            r#"
local call = step("call")
call.run = function(ctx) return action.workflow { workflows = {{ id = "child", workflow = "child", request = ctx.request }} } end
local done = step("done")
done.run = function(ctx) return action.status { status = "success", body = "parent-v1" } end
call:on("completed", done)
return workflow("parent", call)
"#,
        )
        .unwrap();
        let runtime = runtime_for_workflow_dir_with_config_sets(
            &dir,
            workflow_dir.clone(),
            BTreeMap::from([("default".to_string(), RunnerLimitsConfig::default())]),
        )
        .await;
        let source = runtime
            .start_run_with_workflow("parent", "source tree")
            .await
            .unwrap();
        let store = runtime.store().unwrap();
        let source_root_records = runtime
            .chronological_step_records(&store, &source.run)
            .await
            .unwrap();
        let source_child_id = source_root_records[0].input.context["workflows"][0]["child_run_id"]
            .as_str()
            .unwrap()
            .to_string();
        let source_child = runtime.load_run(&source_child_id).await.unwrap();
        let source_child_records = runtime
            .chronological_step_records(&store, &source_child)
            .await
            .unwrap();
        let source_grandchild_id =
            source_child_records[0].input.context["workflows"][0]["child_run_id"]
                .as_str()
                .unwrap()
                .to_string();
        let source_grandchild = runtime.load_run(&source_grandchild_id).await.unwrap();
        fs::remove_file(workflow_dir.join("child.lua")).unwrap();
        fs::remove_file(workflow_dir.join("grandchild.lua")).unwrap();

        let restarted = runtime
            .restart_run(&source.run.id, "restarted tree")
            .await
            .unwrap();
        let restarted_root_records = runtime
            .chronological_step_records(&store, &restarted.run)
            .await
            .unwrap();
        let restarted_child_id =
            restarted_root_records[0].input.context["workflows"][0]["child_run_id"]
                .as_str()
                .unwrap();
        let restarted_child = runtime.load_run(restarted_child_id).await.unwrap();
        let restarted_child_records = runtime
            .chronological_step_records(&store, &restarted_child)
            .await
            .unwrap();
        let restarted_grandchild_id =
            restarted_child_records[0].input.context["workflows"][0]["child_run_id"]
                .as_str()
                .unwrap();
        let restarted_grandchild = runtime.load_run(restarted_grandchild_id).await.unwrap();

        assert_eq!(
            restarted_child.restart_source_run_id.as_deref(),
            Some(source_child.id.as_str())
        );
        assert_eq!(
            restarted_grandchild.restart_source_run_id.as_deref(),
            Some(source_grandchild.id.as_str())
        );
        assert_eq!(restarted_child.workflow, source_child.workflow);
        assert_eq!(restarted_grandchild.workflow, source_grandchild.workflow);
        assert_ne!(restarted_child.id, source_child.id);
        assert_ne!(restarted_grandchild.id, source_grandchild.id);
    }

    fn fixture_workflow_source(label: &str, child: Option<&str>, fail_on_request: bool) -> String {
        let call = child.map_or_else(String::new, |child| {
            format!(
                r#"
local call = step("call")
call.run = function(ctx)
  return action.workflow {{ workflows = {{{{
    id = "child",
    workflow = "{child}",
    request = string.gsub(ctx.request, "mode=fail", "mode=complete")
  }}}} }}
end
implement:on("success", call)
call:on("completed", finish)
"#
            )
        });
        let direct = if child.is_none() {
            "implement:on(\"success\", finish)"
        } else {
            ""
        };
        let finish_action = if fail_on_request {
            r#"
  if string.find(ctx.request, "mode=fail", 1, true) then
    return action.fail { reason = "fixture requested failure" }
  end
  return action.status { status = "success", body = "fixture completed" }
"#
        } else {
            r#"  return action.status { status = "success", body = "fixture completed" }
"#
        };
        format!(
            r#"
local planner = role("planner", {{ instructions = "ROLE_{label}_planner_SENTINEL" }})
local implementer = role("implementer", {{ instructions = "ROLE_{label}_implementer_SENTINEL" }})

local plan = step("plan", {{ role = planner }})
plan.run = function(ctx)
  return action.agent {{
    role = planner,
    prompt = "planner current turn",
    task = {{
      key = "planner-contract",
      instructions = "TASK_{label}_planner_SENTINEL",
      recovery_context = "planner recovery",
      turn = "planner current turn",
    }},
    output = {{ status = {{ "success" }}, fields = {{ summary = "string" }} }}
  }}
end

local implement = step("implement", {{ role = implementer }})
implement.run = function(ctx)
  return action.agent {{
    role = implementer,
    prompt = "implementer current turn",
    task = {{
      key = "implementer-contract",
      instructions = "TASK_{label}_implementer_SENTINEL",
      recovery_context = "implementer recovery",
      turn = "implementer current turn",
    }},
    output = {{ status = {{ "success" }}, fields = {{ summary = "string" }} }}
  }}
end

local finish = step("finish")
finish.run = function(ctx)
{finish_action}end

plan:on("success", implement)
{direct}
{call}
return workflow("{label}", plan)
"#
        )
    }

    async fn fixture_run_tree(runtime: &WorkflowRuntime, root: Run) -> Vec<(String, Run)> {
        let store = runtime.store().unwrap();
        let root_records = runtime
            .chronological_step_records(&store, &root)
            .await
            .unwrap();
        let child_id = root_records
            .iter()
            .find(|record| record.action == "workflow")
            .unwrap()
            .input
            .context["workflows"][0]["child_run_id"]
            .as_str()
            .unwrap()
            .to_string();
        let child = runtime.load_run(&child_id).await.unwrap();
        let child_records = runtime
            .chronological_step_records(&store, &child)
            .await
            .unwrap();
        let grandchild_id = child_records
            .iter()
            .find(|record| record.action == "workflow")
            .unwrap()
            .input
            .context["workflows"][0]["child_run_id"]
            .as_str()
            .unwrap()
            .to_string();
        let grandchild = runtime.load_run(&grandchild_id).await.unwrap();
        vec![
            ("root".to_string(), root),
            ("child".to_string(), child),
            ("grandchild".to_string(), grandchild),
        ]
    }

    fn fixture_state(run: &Run, seed: bool) -> Value {
        if seed {
            return serde_json::json!({
                "next": "plan",
                "head": null,
                "executed": 0,
                "visits": {},
                "retries_used": 0,
                "step_retries_used": {},
            });
        }
        serde_json::json!({
            "next": run.step.next,
            "head": run.step.head,
            "executed": run.step.executed,
            "visits": run.step.visits,
            "retries_used": run.retries_used,
            "step_retries_used": run.step.retries_used,
        })
    }

    fn fixture_status(run: &Run) -> Value {
        match &run.status {
            RunStatus::Completed => serde_json::json!({"state": "completed", "reason": null}),
            RunStatus::Failed { reason } => {
                serde_json::json!({"state": "failed", "reason": reason})
            }
            other => panic!("fixture run was not terminal: {other:?}"),
        }
    }

    fn fixture_tree_value(tree: &[(String, Run)]) -> Value {
        serde_json::json!({
            "schema_version": 1,
            "root_run_id": tree[0].1.id,
            "runs": tree.iter().map(|(label, run)| serde_json::json!({
                "label": label,
                "run_id": run.id,
                "restart_source_id": run.restart_source_run_id,
                "parent": run.parent,
                "status": fixture_status(run),
                "workflow": {
                    "name": run.workflow.name,
                    "hash": run.workflow.hash,
                    "sources": run.workflow.sources,
                },
                "config_set": run.config_set.name,
                "seed": fixture_state(run, true),
                "final": fixture_state(run, false),
            })).collect::<Vec<_>>(),
        })
    }

    fn fixture_session_value(session: &RoleSession) -> Value {
        serde_json::json!({
            "run_id": session.run_id,
            "backend": session.backend,
            "session_id": session.session_id,
            "role_instructions_sent": session.role_instructions_sent,
            "last_sent_input_sequence": session.last_sent_input_sequence,
            "delivered_task_contracts": session.delivered_task_contracts,
        })
    }

    async fn fixture_agent_records(
        runtime: &WorkflowRuntime,
        run: &Run,
    ) -> BTreeMap<String, StepRecord> {
        runtime
            .chronological_step_records(&runtime.store().unwrap(), run)
            .await
            .unwrap()
            .into_iter()
            .filter(|record| record.action == "agent")
            .map(|record| {
                (
                    record.input.context["role"].as_str().unwrap().to_string(),
                    record,
                )
            })
            .collect()
    }

    fn write_fixture_json(directory: &Path, name: &str, value: &Value) {
        fs::write(
            directory.join(name),
            serde_json::to_vec_pretty(value).unwrap(),
        )
        .unwrap();
    }

    #[tokio::test]
    async fn restart_two_role_fixture_emits_source_labeled_evidence() {
        let temp_evidence;
        let evidence_dir = match std::env::var("COWBOY_RESTART_EVIDENCE_DIR") {
            Ok(path) => {
                let path = PathBuf::from(path);
                if path.is_absolute() {
                    path
                } else {
                    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                        .join("../../..")
                        .join(path)
                }
            }
            Err(_) => {
                temp_evidence = tempfile::tempdir().unwrap();
                temp_evidence.path().to_path_buf()
            }
        };
        fs::create_dir_all(&evidence_dir).unwrap();

        let dir = tempfile::tempdir().unwrap();
        let workflow_dir = dir.path().join("workflows");
        fs::create_dir(&workflow_dir).unwrap();
        fs::write(
            workflow_dir.join("parent.lua"),
            fixture_workflow_source("parent", Some("child"), true),
        )
        .unwrap();
        fs::write(
            workflow_dir.join("child.lua"),
            fixture_workflow_source("child", Some("grandchild"), false),
        )
        .unwrap();
        fs::write(
            workflow_dir.join("grandchild.lua"),
            fixture_workflow_source("grandchild", None, false),
        )
        .unwrap();
        let response = "---\nstatus: success\nsummary: fixture\n---\nfixture".to_string();
        let factory = ScriptedAgentFactory::new(vec![response; 24]);
        let limits = RunnerLimitsConfig {
            max_steps_per_run: 16,
            max_visits_per_step: 4,
            max_retries_per_run: 0,
            max_retries_per_step: 0,
        };
        let runtime = WorkflowRuntime::with_dependencies(
            RuntimeConfig {
                cwd: dir.path().to_path_buf(),
                state_dir: dir.path().join("state"),
                workflow_store: dir.path().join("state/data.db"),
                workflow_dirs: vec![workflow_dir],
                allowed_env: Vec::new(),
                allowed_cmds: None,
                agents: Vec::new(),
                config_sets: BTreeMap::from([("default".to_string(), limits)]),
            },
            mock_runtime_dependencies(None, Some(factory.clone())),
        )
        .await
        .unwrap()
        .with_deterministic_selector();

        let completed_source_request = "mode=complete; change=alpha";
        let failed_source_request = "mode=fail; change=beta";
        let completed_restart_request = "mode=complete; change=alpha-restarted";
        let failed_restart_request = "mode=complete; change=beta-restarted";
        let completed_source = runtime
            .start_run_with_workflow("parent", completed_source_request)
            .await
            .unwrap();
        let failed_source = runtime
            .start_run_with_workflow("parent", failed_source_request)
            .await
            .unwrap();
        assert!(matches!(completed_source.run.status, RunStatus::Completed));
        assert!(matches!(
            failed_source.run.status,
            RunStatus::Failed { ref reason } if reason == "fixture requested failure"
        ));
        let completed_source_tree = fixture_run_tree(&runtime, completed_source.run.clone()).await;
        let failed_source_tree = fixture_run_tree(&runtime, failed_source.run.clone()).await;
        let completed_before = fixture_tree_value(&completed_source_tree);
        let failed_before = fixture_tree_value(&failed_source_tree);

        let completed_restart = runtime
            .restart_run(&completed_source.run.id, completed_restart_request)
            .await
            .unwrap();
        let failed_restart = runtime
            .restart_run(&failed_source.run.id, failed_restart_request)
            .await
            .unwrap();
        let completed_restart_tree =
            fixture_run_tree(&runtime, completed_restart.run.clone()).await;
        let failed_restart_tree = fixture_run_tree(&runtime, failed_restart.run.clone()).await;
        let completed_after = fixture_tree_value(
            &fixture_run_tree(
                &runtime,
                runtime.load_run(&completed_source.run.id).await.unwrap(),
            )
            .await,
        );
        let failed_after = fixture_tree_value(
            &fixture_run_tree(
                &runtime,
                runtime.load_run(&failed_source.run.id).await.unwrap(),
            )
            .await,
        );
        assert_eq!(completed_before, completed_after);
        assert_eq!(failed_before, failed_after);

        let prompt_sessions = factory.prompt_sessions();
        let prompts = factory.prompts();
        let mut session_records = Vec::new();
        let mut prompt_records = Vec::new();
        for (tree_name, source_tree, restart_tree, restart_request) in [
            (
                "completed",
                &completed_source_tree,
                &completed_restart_tree,
                completed_restart_request,
            ),
            (
                "failed",
                &failed_source_tree,
                &failed_restart_tree,
                failed_restart_request,
            ),
        ] {
            for ((label, source_run), (_, restart_run)) in
                source_tree.iter().zip(restart_tree.iter())
            {
                let agent_records = fixture_agent_records(&runtime, restart_run).await;
                for role in ["planner", "implementer"] {
                    let source_session = runtime
                        .store()
                        .unwrap()
                        .load_role_session(&source_run.id, role)
                        .await
                        .unwrap()
                        .unwrap();
                    let final_target = runtime
                        .store()
                        .unwrap()
                        .load_role_session(&restart_run.id, role)
                        .await
                        .unwrap()
                        .unwrap();
                    let mut seeded_target = source_session.clone();
                    seeded_target.run_id = restart_run.id.clone();
                    seeded_target.backend = PROVIDED_SESSION_BACKEND.to_string();
                    seeded_target.last_sent_input_sequence = None;
                    seeded_target.updated_at = restart_run.created_at;
                    session_records.push(serde_json::json!({
                        "tree": tree_name,
                        "run_label": label,
                        "role": role,
                        "source": fixture_session_value(&source_session),
                        "seeded_target": fixture_session_value(&seeded_target),
                        "final_target": fixture_session_value(&final_target),
                    }));

                    let prompt_indexes = prompt_sessions
                        .iter()
                        .enumerate()
                        .filter_map(|(index, session)| {
                            (session == &final_target.session_id).then_some(index)
                        })
                        .collect::<Vec<_>>();
                    assert_eq!(prompt_indexes.len(), 2);
                    let record = &agent_records[role];
                    prompt_records.push(serde_json::json!({
                        "tree": tree_name,
                        "run_label": label,
                        "role": role,
                        "session_id": final_target.session_id,
                        "restart_request": restart_request,
                        "prompt": prompts[prompt_indexes[1]],
                        "included_blocks": record.input.context["prompt_blocks"],
                        "role_sentinel": format!("ROLE_{}_{}_SENTINEL", source_run.workflow.name, role),
                        "task_sentinel": format!("TASK_{}_{}_SENTINEL", source_run.workflow.name, role),
                    }));
                }
            }
        }
        factory.assert_exhausted();

        write_fixture_json(
            &evidence_dir,
            "fixture-config.json",
            &serde_json::json!({
                "schema_version": 1,
                "limits": {
                    "max_steps_per_run": 16,
                    "max_visits_per_step": 4,
                    "max_retries_per_run": 0,
                    "max_retries_per_step": 0,
                },
                "requests": {
                    "completed_source": completed_source_request,
                    "failed_source": failed_source_request,
                    "completed_restart": completed_restart_request,
                    "failed_restart": failed_restart_request,
                },
            }),
        );
        for (name, value) in [
            ("completed-source-before.json", completed_before),
            ("completed-source-after.json", completed_after),
            (
                "completed-restart-tree.json",
                fixture_tree_value(&completed_restart_tree),
            ),
            ("failed-source-before.json", failed_before),
            ("failed-source-after.json", failed_after),
            (
                "failed-restart-tree.json",
                fixture_tree_value(&failed_restart_tree),
            ),
            (
                "session-inheritance.json",
                serde_json::json!({"schema_version": 1, "records": session_records}),
            ),
            (
                "agent-prompts.json",
                serde_json::json!({"schema_version": 1, "records": prompt_records}),
            ),
        ] {
            write_fixture_json(&evidence_dir, name, &value);
        }
        println!("EVIDENCE restart-fixture artifacts_written=true");
    }

    #[tokio::test]
    async fn lists_no_runs_for_fresh_store() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = WorkflowRuntime::new(RuntimeConfig {
            cwd: dir.path().to_path_buf(),
            state_dir: dir.path().join("state"),
            workflow_store: dir.path().join("state/data.db"),
            workflow_dirs: Vec::new(),
            allowed_env: Vec::new(),
            allowed_cmds: None,
            agents: vec![AgentRuntimeConfig {
                name: "default".to_string(),
                command: "agent".to_string(),
                args: Vec::new(),
                backend: DEFAULT_BACKEND_KIND.to_string(),
                model: Some(ModelInfo::default()),
                access: AgentAccess::default(),
                allowed_env: Vec::new(),
                watchdog: AgentWatchdogRuntimeConfig::default(),
                startup_readiness: None,
            }],
            config_sets: BTreeMap::from([(
                "default".to_string(),
                RunnerLimitsConfig {
                    max_steps_per_run: 5,
                    max_visits_per_step: 5,
                    max_retries_per_run: 200,
                    max_retries_per_step: 2,
                },
            )]),
        })
        .await
        .unwrap();
        assert!(runtime.list_runs(None).await.unwrap().is_empty());
    }

    fn progress(kind: AgentProgressKind) -> AgentProgress {
        AgentProgress {
            run_id: "run-1".to_string(),
            step_id: "implement".to_string(),
            kind,
        }
    }

    #[tokio::test]
    async fn maps_every_agent_progress_kind_to_typed_workflow_event() {
        let cases = vec![
            (
                progress(AgentProgressKind::SessionReady {
                    role: "developer".to_string(),
                    session_id: "session-1".to_string(),
                    descriptor: Some("gpt-5.6-sol-1m-high".to_string()),
                }),
                WorkflowEventKind::AgentSessionReady {
                    step_id: "implement".to_string(),
                    role: "developer".to_string(),
                    session_id: "session-1".to_string(),
                    descriptor: Some("gpt-5.6-sol-1m-high".to_string()),
                },
            ),
            (
                progress(AgentProgressKind::Prompt {
                    role: "developer".to_string(),
                    session_id: "session-1".to_string(),
                    prompt: "Do work".to_string(),
                }),
                WorkflowEventKind::AgentPrompt {
                    step_id: "implement".to_string(),
                    role: "developer".to_string(),
                    session_id: "session-1".to_string(),
                    prompt: "Do work".to_string(),
                },
            ),
            (
                progress(AgentProgressKind::Response {
                    content: "input".to_string(),
                }),
                WorkflowEventKind::AgentResponse {
                    step_id: "implement".to_string(),
                    content: "input".to_string(),
                },
            ),
            (
                progress(AgentProgressKind::Thought {
                    content: "thinking".to_string(),
                }),
                WorkflowEventKind::AgentThought {
                    step_id: "implement".to_string(),
                    content: "thinking".to_string(),
                },
            ),
            (
                progress(AgentProgressKind::ToolCall {
                    tool_call_id: "call_1".to_string(),
                    title: "Read file".to_string(),
                    tool_kind: "read".to_string(),
                    status: "pending".to_string(),
                }),
                WorkflowEventKind::AgentToolCall {
                    step_id: "implement".to_string(),
                    tool_call_id: "call_1".to_string(),
                    title: "Read file".to_string(),
                    tool_kind: "read".to_string(),
                    status: "pending".to_string(),
                },
            ),
            (
                progress(AgentProgressKind::ToolCallUpdate {
                    tool_call_id: "call_1".to_string(),
                    title: "Read file".to_string(),
                    status: "completed".to_string(),
                    content: Some(serde_json::json!({"text":"done"})),
                }),
                WorkflowEventKind::AgentToolCallUpdate {
                    step_id: "implement".to_string(),
                    tool_call_id: "call_1".to_string(),
                    title: "Read file".to_string(),
                    status: "completed".to_string(),
                    content: Some(serde_json::json!({"text":"done"})),
                },
            ),
            (
                progress(AgentProgressKind::Plan {
                    entries: vec![serde_json::json!({"content":"first"})],
                }),
                WorkflowEventKind::AgentPlan {
                    step_id: "implement".to_string(),
                    entries: vec![serde_json::json!({"content":"first"})],
                },
            ),
        ];

        for (progress, expected) in cases {
            let mapped = WorkflowRuntime::workflow_event_kind_from_agent_progress(progress);
            assert_eq!(mapped, expected);
            assert!(
                !matches!(mapped, WorkflowEventKind::StepProgress { .. }),
                "typed agent progress must not map to generic step progress"
            );
        }
    }

    #[tokio::test]
    async fn agent_progress_workflow_events_use_run_creation_timestamp_and_active_duration() {
        let run_started_at = Utc::now() - chrono::Duration::hours(1);
        let mut run = summary_test_run("run-1", RunStatus::Running, None);
        run.created_at = run_started_at;
        run.active_duration_ms = 6_000;
        let active_clock = ActiveRunClock::open_at(&run, Utc::now());
        let event = WorkflowRuntime::workflow_event_from_agent_progress(
            progress(AgentProgressKind::Response {
                content: "input".to_string(),
            }),
            &active_clock,
        );

        assert_eq!(event.run_id, "run-1");
        assert_eq!(event.run_started_at, Some(run_started_at));
        let active_ms = event
            .run_active_duration_ms
            .expect("agent progress event active duration");
        assert!(active_ms >= 6_000, "{event:#?}");
        assert!(active_ms < 7_000, "{event:#?}");
        assert!(matches!(
            &event.kind,
            WorkflowEventKind::AgentResponse { content, .. } if content == "input"
        ));
    }

    async fn runtime_for_workflow_files(
        dir: &tempfile::TempDir,
        files: &[(&str, &str)],
        config_sets: BTreeMap<String, RunnerLimitsConfig>,
    ) -> WorkflowRuntime {
        let workflow_dir = dir.path().join("workflows");
        fs::create_dir(&workflow_dir).unwrap();
        for (name, source) in files {
            fs::write(workflow_dir.join(name), source).unwrap();
        }
        runtime_for_workflow_dir_with_config_sets(dir, workflow_dir, config_sets).await
    }

    fn default_config_sets() -> BTreeMap<String, RunnerLimitsConfig> {
        BTreeMap::from([("default".to_string(), RunnerLimitsConfig::default())])
    }

    fn waiting_workflow_input_id(run: &Run) -> &str {
        let RunStatus::WaitingForInput { input_id, .. } = &run.status else {
            panic!("expected waiting input, got {:?}", run.status);
        };
        input_id
    }

    #[tokio::test]
    async fn workflow_action_batch_starts_all_children_without_throttling() {
        use std::sync::atomic::Ordering;
        let dir = tempfile::tempdir().unwrap();
        let workflow_dir = dir.path().join("workflows");
        fs::create_dir(&workflow_dir).unwrap();
        fs::write(workflow_dir.join("child.lua"), r#"
            local worker = role("worker", { instructions = "Complete the task" })
            local work = step("work", { role = worker })
            work.run = function(ctx)
              return action.agent { role = worker, prompt = ctx.request, output = { status = { "success" } } }
            end
            return workflow("child", work)
        "#).unwrap();
        fs::write(
            workflow_dir.join("parent.lua"),
            r#"
            local call = step("call")
            call.run = function(ctx)
              local calls = {}
              for i = 1, 6 do
                calls[i] = { id = tostring(i), workflow = "child", request = tostring(i) }
              end
              return action.workflow { workflows = calls }
            end
            return workflow("parent", call)
        "#,
        )
        .unwrap();
        let (gate, mut entered) = ScriptedPromptGate::new();
        let factory =
            ScriptedAgentFactory::new(vec!["---\nstatus: success\n---\ndone".to_string(); 6])
                .with_prompt_gate(gate.clone());
        let runtime = scripted_restart_runtime(&dir, workflow_dir, factory.clone()).await;
        let executing = runtime.clone();
        let task =
            tokio::spawn(async move { executing.start_run_with_workflow("parent", "batch").await });
        tokio::time::timeout(Duration::from_secs(10), async {
            for _ in 0..6 {
                entered.recv().await.unwrap();
            }
        })
        .await
        .expect("all six child prompts must overlap before any are released");
        assert_eq!(gate.active.load(Ordering::SeqCst), 6);
        assert!(entered.try_recv().is_err());
        gate.release.add_permits(6);
        let report = tokio::time::timeout(Duration::from_secs(10), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(report.run.status, RunStatus::Completed);
        assert_eq!(gate.maximum_active.load(Ordering::SeqCst), 6);
        assert_eq!(gate.active.load(Ordering::SeqCst), 0);
        assert_eq!(factory.prompts().len(), 6);
        factory.assert_exhausted();
        let record = runtime
            .store()
            .unwrap()
            .load_step_record(report.run.step.head.as_ref().unwrap())
            .await
            .unwrap();
        let output = record.output.unwrap();
        assert_eq!(output.status, "completed");
        assert_eq!(output.fields["results"].as_object().unwrap().len(), 6);
        for id in 1..=6 {
            let id = id.to_string();
            assert_eq!(output.fields["results"][&id]["state"], "completed");
            assert_eq!(output.fields["results"][&id]["output"]["status"], "success");
        }
        assert_eq!(runtime.list_runs(None).await.unwrap().len(), 7);
    }

    #[tokio::test]
    async fn workflow_action_batch_routes_identical_input_ids_sequentially() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = runtime_for_workflow_files(
            &dir,
            &[
                ("child.lua", &interactive_child_source("child")),
                (
                    "parent.lua",
                    r#"
                local call = step("call")
                call.run = function(ctx)
                  return action.workflow { workflows = {
                    { id = "left", workflow = "child", request = "left" },
                    { id = "right", workflow = "child", request = "right" },
                  } }
                end
                return workflow("parent", call)
                "#,
                ),
            ],
            default_config_sets(),
        )
        .await;
        let started = runtime
            .start_run_with_workflow("parent", "req")
            .await
            .unwrap();
        let first_input = waiting_workflow_input_id(&started.run).to_string();
        assert_ne!(first_input, "confirm");
        let runs = runtime.list_runs(None).await.unwrap();
        for child in runs.iter().filter(|run| run.workflow_name == "child") {
            let run = runtime.load_run(&child.run_id).await.unwrap();
            assert_eq!(waiting_workflow_input_id(&run), "confirm");
        }
        let first = runtime
            .provide_input_run(&started.run.id, &first_input, "yes")
            .await
            .unwrap();
        let second_input = waiting_workflow_input_id(&first.run).to_string();
        assert_ne!(first_input, second_input);
        assert_ne!(second_input, "confirm");
        let stale = runtime
            .provide_input_run(&started.run.id, &first_input, "yes")
            .await;
        assert!(
            stale.is_err(),
            "previous branch input must not route to the next branch"
        );
        let finished = runtime
            .provide_input_run(&started.run.id, &second_input, "yes")
            .await
            .unwrap();
        assert_eq!(finished.run.status, RunStatus::Completed);
        assert_eq!(finished.run.step.executed, 1);
        assert_eq!(finished.run.step.visits["call"], 1);
        assert!(finished.run.step.pending_workflow.is_none());
        let record = runtime
            .store()
            .unwrap()
            .load_step_record(finished.run.step.head.as_ref().unwrap())
            .await
            .unwrap();
        let output = record.output.unwrap();
        assert_eq!(output.status, "completed");
        for branch in ["left", "right"] {
            assert_eq!(output.fields["results"][branch]["state"], "completed");
            assert_eq!(
                output.fields["results"][branch]["output"]["fields"]["input"],
                "yes"
            );
        }
        assert_ne!(
            output.fields["results"]["left"]["child_run_id"],
            output.fields["results"]["right"]["child_run_id"]
        );
        assert_eq!(runtime.list_runs(None).await.unwrap().len(), 3);
    }

    #[tokio::test]
    async fn workflow_action_rejects_stale_answers_when_child_reuses_input_id() {
        let dir = tempfile::tempdir().unwrap();
        let child_source = r#"
            local finish = step("finish")
            finish.run = function(ctx)
              return action.status { status = "success", fields = { input = ctx.prev.fields.input } }
            end
            local second = step("second")
            second.run = function(ctx)
              return action.wait_for_input { id = "confirm", message = "Confirm again?" }
            end
            second:on("provided", finish)
            local first = step("first")
            first.run = function(ctx)
              return action.wait_for_input { id = "confirm", message = "Confirm?" }
            end
            first:on("provided", second)
            return workflow("child", first)
        "#;
        let runtime = runtime_for_workflow_files(
            &dir,
            &[
                ("child.lua", child_source),
                ("parent.lua", parent_calls_child_source()),
            ],
            default_config_sets(),
        )
        .await;
        let first = runtime
            .start_run_with_workflow("parent", "req")
            .await
            .unwrap();
        let first_id = waiting_workflow_input_id(&first.run).to_string();
        let second = runtime
            .provide_input_run(&first.run.id, &first_id, "first answer")
            .await
            .unwrap();
        let second_id = waiting_workflow_input_id(&second.run).to_string();
        assert_ne!(first_id, second_id);
        assert!(
            runtime
                .provide_input_run(&first.run.id, &first_id, "stale answer")
                .await
                .is_err()
        );
        let finished = runtime
            .provide_input_run(&first.run.id, &second_id, "second answer")
            .await
            .unwrap();
        assert_eq!(finished.run.status, RunStatus::Completed);
        let child_id = child_run_id_for(&first.run.id, "call", None);
        let child = runtime.load_run(&child_id).await.unwrap();
        let record = runtime
            .store()
            .unwrap()
            .load_step_record(child.step.head.as_ref().unwrap())
            .await
            .unwrap();
        assert_eq!(record.output.unwrap().fields["input"], "second answer");
    }

    #[tokio::test]
    async fn workflow_action_retry_exhausted_child_routes_failed_without_parent_resume() {
        for (run_limit, step_limit) in [(0, 2), (200, 0), (1, 2), (200, 1)] {
            let dir = tempfile::tempdir().unwrap();
            let workflow_dir = dir.path().join("workflows");
            fs::create_dir(&workflow_dir).unwrap();
            fs::write(workflow_dir.join("child.lua"), r#"
                local worker = role("worker", { instructions = "Complete the task" })
                local work = step("work", { role = worker })
                work.run = function(ctx)
                  return action.agent { role = worker, prompt = ctx.request, output = { status = { "success" } } }
                end
                return workflow("child", work)
            "#).unwrap();
            fs::write(workflow_dir.join("parent.lua"), r#"
                local finish = step("finish")
                finish.run = function(ctx)
                  return action.status { status = "success", fields = { aggregate = ctx.prev.fields } }
                end
                local call = step("call")
                call.run = function(ctx)
                  return action.workflow { workflows = {
                    { id = "broken", workflow = "child", request = "bad output" },
                    { id = "good", workflow = "good", request = "good" },
                  } }
                end
                call:on("failed", finish)
                return workflow("parent", call)
            "#).unwrap();
            fs::write(
                workflow_dir.join("good.lua"),
                r#"
                local finish = step("finish")
                finish.run = function(ctx) return action.status { status = "success" } end
                return workflow("good", finish)
            "#,
            )
            .unwrap();
            let expected_attempts = run_limit.min(step_limit) as usize + 1;
            let factory = ScriptedAgentFactory::new(vec![
                "missing structured output".to_string();
                expected_attempts
            ]);
            let mut runtime = scripted_restart_runtime(&dir, workflow_dir, factory.clone()).await;
            let limits = runtime.config.config_sets.get_mut("default").unwrap();
            limits.max_retries_per_run = run_limit;
            limits.max_retries_per_step = step_limit;
            let report = runtime
                .start_run_with_workflow("parent", "req")
                .await
                .unwrap();
            assert_eq!(report.run.status, RunStatus::Completed);
            let record = runtime
                .store()
                .unwrap()
                .load_step_record(report.run.step.head.as_ref().unwrap())
                .await
                .unwrap();
            assert_eq!(record.step, "finish");
            let results = &record.output.unwrap().fields["aggregate"]["results"];
            assert_eq!(results["broken"]["state"], "failed");
            assert!(
                results["broken"]["output"]["fields"]["reason"]
                    .as_str()
                    .unwrap()
                    .contains("retry budget")
            );
            assert_eq!(results["good"]["state"], "completed");
            assert_eq!(factory.prompts().len(), expected_attempts);
            let failed_child = runtime
                .load_run(results["broken"]["child_run_id"].as_str().unwrap())
                .await
                .unwrap();
            assert_eq!(failed_child.retries_used, expected_attempts as u32 - 1);
            factory.assert_exhausted();
        }
    }

    #[tokio::test]
    async fn workflow_action_retry_exhausted_after_input_routes_failed_without_parent_resume() {
        let dir = tempfile::tempdir().unwrap();
        let workflow_dir = dir.path().join("workflows");
        fs::create_dir(&workflow_dir).unwrap();
        fs::write(workflow_dir.join("child.lua"), r#"
            local worker = role("worker", { instructions = "Complete the task" })
            local work = step("work", { role = worker })
            work.run = function(ctx)
              return action.agent { role = worker, prompt = ctx.request, output = { status = { "success" } } }
            end
            local confirm = step("confirm")
            confirm.run = function(ctx) return action.wait_for_input { id = "confirm", message = "Continue?" } end
            confirm:on("provided", work)
            return workflow("child", confirm)
        "#).unwrap();
        fs::write(workflow_dir.join("parent.lua"), r#"
            local finish = step("finish")
            finish.run = function(ctx) return action.status { status = "success", fields = ctx.prev.fields } end
            local call = step("call")
            call.run = function(ctx)
              return action.workflow { workflows = {{ id = "child", workflow = "child", request = "bad output" }} }
            end
            call:on("failed", finish)
            return workflow("parent", call)
        "#).unwrap();
        let factory = ScriptedAgentFactory::new(vec!["missing structured output".to_string()]);
        let mut runtime = scripted_restart_runtime(&dir, workflow_dir, factory.clone()).await;
        runtime
            .config
            .config_sets
            .get_mut("default")
            .unwrap()
            .max_retries_per_run = 0;
        let started = runtime
            .start_run_with_workflow("parent", "req")
            .await
            .unwrap();
        let report = runtime
            .provide_input_run(
                &started.run.id,
                waiting_workflow_input_id(&started.run),
                "yes",
            )
            .await
            .unwrap();
        assert_eq!(report.run.status, RunStatus::Completed);
        let record = runtime
            .store()
            .unwrap()
            .load_step_record(report.run.step.head.as_ref().unwrap())
            .await
            .unwrap();
        assert_eq!(record.step, "finish");
        assert_eq!(
            record.output.unwrap().fields["results"]["child"]["state"],
            "failed"
        );
        factory.assert_exhausted();
    }

    #[tokio::test]
    async fn workflow_action_reconciliation_reloads_settled_children_under_lock() {
        for failed in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let runtime = runtime_for_workflow_files(
                &dir,
                &[
                    ("child.lua", &interactive_child_source("child")),
                    ("parent.lua", parent_calls_child_source()),
                ],
                default_config_sets(),
            )
            .await;
            let report = runtime
                .start_run_with_workflow("parent", "req")
                .await
                .unwrap();
            let RunStatus::WaitingForInput {
                resume_callback, ..
            } = &report.run.status
            else {
                panic!("expected waiting parent");
            };
            let pending: PendingWorkflowBatch =
                serde_json::from_value(resume_callback.payload().clone()).unwrap();
            let branch = pending.workflows[0].clone();
            let guard = runtime.run_locks.acquire(&branch.child_run_id).unwrap();
            let mut settled = runtime.load_run(&branch.child_run_id).await.unwrap();
            if failed {
                settled.status = RunStatus::Failed {
                    reason: "settled while locked".to_string(),
                };
            }
            let mut running = settled.clone();
            running.status = RunStatus::Running;
            runtime.store().unwrap().save_run(&running).await.unwrap();
            let operation = runtime.execute_workflow_child(&pending, &branch, None);
            tokio::pin!(operation);
            tokio::select! {
                result = &mut operation => panic!("child must wait for held lock: {result:?}"),
                _ = tokio::time::sleep(Duration::from_millis(30)) => {}
            }
            runtime.store().unwrap().save_run(&settled).await.unwrap();
            drop(guard);
            let reconciled = tokio::time::timeout(Duration::from_secs(5), operation)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(reconciled, settled);
            assert_eq!(
                runtime.load_run(&branch.child_run_id).await.unwrap(),
                settled
            );
        }
    }

    #[tokio::test]
    async fn workflow_action_execution_errors_drain_siblings_before_recovery() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = runtime_for_workflow_files(
            &dir,
            &[
                (
                    "parent.lua",
                    r#"
                    local call = step("call")
                    call.run = function(ctx)
                      return action.workflow { workflows = {
                        { id = "broken", workflow = "broken", request = "broken" },
                        { id = "good", workflow = "good", request = "good" },
                      } }
                    end
                    return workflow("parent", call)
                "#,
                ),
                (
                    "broken.lua",
                    r#"
                    local call = step("call")
                    call.run = function(ctx)
                      return action.workflow { workflows = {
                        { id = "missing", workflow = "missing", request = "missing" },
                      } }
                    end
                    return workflow("broken", call)
                "#,
                ),
                (
                    "good.lua",
                    r#"
                    local finish = step("finish")
                    finish.run = function(ctx)
                      return action.status { status = "success", fields = { marker = "retained" } }
                    end
                    return workflow("good", finish)
                "#,
                ),
            ],
            default_config_sets(),
        )
        .await;
        let error = runtime
            .start_run_with_workflow("parent", "req")
            .await
            .unwrap_err();
        assert!(error.to_string().contains("missing"));
        let runs = runtime.list_runs(None).await.unwrap();
        assert_eq!(runs.len(), 3);
        let parent = runs
            .iter()
            .find(|run| run.workflow_name == "parent")
            .unwrap();
        assert!(matches!(parent.status, RunStatus::Failed { .. }));
        let good_id = &runs
            .iter()
            .find(|run| run.workflow_name == "good")
            .unwrap()
            .run_id;
        let good = runtime.load_run(good_id).await.unwrap();
        assert_eq!(good.status, RunStatus::Completed);
        let recovered = runtime.resume_run(&parent.run_id).await.unwrap();
        assert_eq!(recovered.run.status, RunStatus::Completed);
        let record = runtime
            .store()
            .unwrap()
            .load_step_record(recovered.run.step.head.as_ref().unwrap())
            .await
            .unwrap();
        let output = record.output.unwrap();
        assert_eq!(output.status, "failed");
        assert_eq!(
            output.fields["results"]["good"]["output"]["fields"]["marker"],
            "retained"
        );
        assert_eq!(runtime.load_run(good_id).await.unwrap(), good);
    }

    #[tokio::test]
    async fn workflow_action_invalid_batch_has_no_branch_side_effects() {
        let cases = [
            (r#"{ workflows = {} }"#, "workflows"),
            (
                r#"{ concurrency = 0, workflows = {{ id = "good", workflow = "child", request = "req" }} }"#,
                "concurrency",
            ),
            (
                r#"{ workflows = {{ id = "same", workflow = "child", request = "one" }, { id = "same", workflow = "child", request = "two" }} }"#,
                "duplicate",
            ),
            (
                r#"{ workflows = {{ id = "good", workflow = "child", request = "req" }, { id = "bad", workflow = "missing", request = "req" }} }"#,
                "missing",
            ),
            (
                r#"{ workflows = {{ id = "good", workflow = "child", request = "req" }, { id = "cycle", workflow = "parent", request = "req" }} }"#,
                "parent -> parent",
            ),
        ];
        for (action, expected) in cases {
            let dir = tempfile::tempdir().unwrap();
            let parent = format!(
                r#"
                local call = step("call")
                call.run = function(ctx) return action.workflow {action} end
                return workflow("parent", call)
            "#
            );
            let runtime = runtime_for_workflow_files(
                &dir,
                &[
                    ("parent.lua", &parent),
                    (
                        "child.lua",
                        r#"
                    local finish = step("finish")
                    finish.run = function(ctx) return action.status { status = "success" } end
                    return workflow("child", finish)
                    "#,
                    ),
                ],
                default_config_sets(),
            )
            .await;
            let error = runtime
                .start_run_with_workflow("parent", "req")
                .await
                .unwrap_err();
            assert!(error.to_string().contains(expected), "{action}: {error}");
            let runs = runtime.list_runs(None).await.unwrap();
            assert_eq!(runs.len(), 1, "invalid batch created children: {runs:?}");
            assert_eq!(runs[0].workflow_name, "parent");
            for branch in ["good", "bad", "same", "cycle"] {
                let child_id = format!(
                    "run-{}",
                    workflow_branch_invocation_id(&runs[0].run_id, "call", None, branch)
                );
                assert_eq!(crate::run_lock::lock_probe::count(&child_id), 0);
                assert_eq!(executor_probe::count(&child_id), 0);
            }
            let events = fs::read_dir(dir.path().join("state/events"))
                .unwrap()
                .count();
            assert_eq!(events, 1, "invalid batch emitted child event files");
        }
    }

    #[tokio::test]
    async fn workflow_action_cancellation_and_reconstruction_reuse_completed_siblings() {
        let dir = tempfile::tempdir().unwrap();
        let workflow_dir = dir.path().join("workflows");
        fs::create_dir(&workflow_dir).unwrap();
        fs::write(
            workflow_dir.join("fast.lua"),
            r#"
            local finish = step("finish")
            finish.run = function(ctx) return action.status { status = "fast_ok" } end
            return workflow("fast", finish)
        "#,
        )
        .unwrap();
        fs::write(workflow_dir.join("slow.lua"), r#"
            local worker = role("worker", { instructions = "Complete the task" })
            local work = step("work", { role = worker })
            work.run = function(ctx)
              return action.agent { role = worker, prompt = ctx.request, output = { status = { "success" } } }
            end
            return workflow("slow", work)
        "#).unwrap();
        fs::write(
            workflow_dir.join("parent.lua"),
            r#"
            local call = step("call")
            call.run = function(ctx)
              return action.workflow { workflows = {
                { id = "fast", workflow = "fast", request = "fast" },
                { id = "slow", workflow = "slow", request = tostring(ctx.steps_executed) },
              } }
            end
            return workflow("parent", call)
        "#,
        )
        .unwrap();
        let (gate, mut entered) = ScriptedPromptGate::new();
        let factory =
            ScriptedAgentFactory::new(vec!["---\nstatus: success\n---\ndone".to_string(); 2])
                .with_prompt_gate(gate);
        let mut runtime =
            scripted_restart_runtime(&dir, workflow_dir.clone(), factory.clone()).await;
        runtime
            .config
            .config_sets
            .get_mut("default")
            .unwrap()
            .max_steps_per_run = 1;
        runtime
            .config
            .config_sets
            .get_mut("default")
            .unwrap()
            .max_visits_per_step = 1;
        let executing = runtime.clone();
        let task =
            tokio::spawn(async move { executing.start_run_with_workflow("parent", "req").await });
        tokio::time::timeout(Duration::from_secs(10), entered.recv())
            .await
            .unwrap()
            .unwrap();
        let (parent_id, fast_before, slow_id) =
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    let runs = runtime.list_runs(None).await.unwrap();
                    if let Some(fast) = runs.iter().find(|run| {
                        run.workflow_name == "fast" && run.status == RunStatus::Completed
                    }) {
                        let parent = runs
                            .iter()
                            .find(|run| run.workflow_name == "parent")
                            .unwrap();
                        let slow = runs.iter().find(|run| run.workflow_name == "slow").unwrap();
                        break (
                            parent.run_id.clone(),
                            runtime.load_run(&fast.run_id).await.unwrap(),
                            slow.run_id.clone(),
                        );
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("completed sibling must persist while the other child is blocked");
        let fast_before = {
            let _guard = tokio::time::timeout(
                Duration::from_secs(10),
                runtime.run_locks.acquire_wait(&fast_before.id),
            )
            .await
            .unwrap()
            .unwrap();
            runtime.load_run(&fast_before.id).await.unwrap()
        };
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        for run_id in [&parent_id, &slow_id] {
            let guard = tokio::time::timeout(
                Duration::from_secs(10),
                runtime.run_locks.acquire_wait(run_id),
            )
            .await
            .unwrap()
            .unwrap();
            drop(guard);
        }
        let pending = runtime.load_run(&parent_id).await.unwrap();
        assert!(pending.step.pending_workflow.is_some());
        assert_eq!(pending.step.executed, 1);
        assert_eq!(pending.step.visits["call"], 1);
        factory.state.lock().prompt_gate = None;
        runtime.store().unwrap().close().await;
        let mut rebuilt = scripted_restart_runtime(&dir, workflow_dir, factory.clone()).await;
        rebuilt
            .config
            .config_sets
            .get_mut("default")
            .unwrap()
            .max_steps_per_run = 1;
        rebuilt
            .config
            .config_sets
            .get_mut("default")
            .unwrap()
            .max_visits_per_step = 1;
        let finished =
            tokio::time::timeout(Duration::from_secs(10), rebuilt.resume_run(&parent_id))
                .await
                .unwrap()
                .unwrap();
        assert_eq!(finished.run.status, RunStatus::Completed);
        assert_eq!(finished.run.step.executed, 1);
        assert_eq!(finished.run.step.visits["call"], 1);
        assert!(finished.run.step.pending_workflow.is_none());
        let fast_after = rebuilt.load_run(&fast_before.id).await.unwrap();
        assert_eq!(
            fast_after, fast_before,
            "completed sibling must not execute again"
        );
        assert_eq!(rebuilt.list_runs(None).await.unwrap().len(), 3);
        assert_eq!(factory.prompts().len(), 2);
        factory.assert_exhausted();
    }

    #[tokio::test]
    async fn workflow_action_restart_inherits_pending_children_without_catalog() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = runtime_for_workflow_files(
            &dir,
            &[
                (
                    "child.lua",
                    r#"
                    local worker = role("worker", { instructions = "Remember the task" })
                    local work = step("work", { role = worker })
                    work.run = function(ctx)
                      if ctx.request == "completed" then
                        return action.status { status = "success", body = "source snapshot" }
                      end
                      return action.wait_for_input { id = "confirm", message = "Continue?" }
                    end
                    return workflow("child", work)
                "#,
                ),
                (
                    "parent.lua",
                    r#"
                    local call = step("call")
                    call.run = function(ctx)
                      return action.workflow { workflows = {
                        { id = "completed", workflow = "child", request = "completed" },
                        { id = "waiting", workflow = "child", request = "waiting" },
                        { id = "running", workflow = "child", request = "running" },
                        { id = "cancelled", workflow = "child", request = "cancelled" },
                      } }
                    end
                    return workflow("parent", call)
                "#,
                ),
            ],
            default_config_sets(),
        )
        .await;
        let mut source = runtime
            .start_run_with_workflow("parent", "source")
            .await
            .unwrap()
            .run;
        let store = runtime.store().unwrap();
        assert!(source.step.head.is_none());
        assert!(source.step.pending_workflow.is_some());
        assert_eq!(source.step.visits["call"], 1);
        let mut children = Vec::new();
        let mut sessions = Vec::new();
        for branch in ["completed", "waiting", "running", "cancelled"] {
            let id = format!(
                "run-{}",
                workflow_branch_invocation_id(&source.id, "call", None, branch)
            );
            let mut child = store.load_run(&id).await.unwrap();
            match branch {
                "completed" => assert_eq!(child.status, RunStatus::Completed),
                "running" => child.status = RunStatus::Running,
                "cancelled" => child.status = RunStatus::Cancelled,
                _ => assert!(matches!(child.status, RunStatus::WaitingForInput { .. })),
            }
            store.save_run(&child).await.unwrap();
            let session = RoleSession {
                run_id: id,
                role_id: "worker".to_string(),
                backend: "source-backend".to_string(),
                session_id: format!("session-{branch}"),
                updated_at: child.updated_at,
                role_instructions_sent: true,
                last_sent_input_sequence: Some(3),
                delivered_task_contracts: BTreeMap::from([(
                    "task".to_string(),
                    "fingerprint".to_string(),
                )]),
            };
            store.save_role_session(session.clone()).await.unwrap();
            sessions.push(session);
            children.push(child);
        }
        source.status = RunStatus::Failed {
            reason: "interrupted invocation".to_string(),
        };
        store.save_run(&source).await.unwrap();
        fs::remove_file(dir.path().join("workflows/child.lua")).unwrap();
        let source_child_guard = runtime.run_locks.acquire(&children[1].id).unwrap();
        let executing = runtime.clone();
        let source_id = source.id.clone();
        let restart =
            tokio::spawn(async move { executing.restart_run(&source_id, "restart").await });
        let restarted_parent_id = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                for head in store.list_runs().await.unwrap() {
                    let run = store.load_run(&head.run_id).await.unwrap();
                    if run.restart_source_run_id.as_ref() == Some(&source.id) {
                        return run.id;
                    }
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let waiting_target = format!(
            "run-{}",
            workflow_branch_invocation_id(&restarted_parent_id, "call", None, "waiting")
        );
        assert!(matches!(
            store.load_run(&waiting_target).await,
            Err(cowboy_workflow_store::Error::RunNotFound(_))
        ));
        assert!(
            store
                .load_role_session(&waiting_target, "worker")
                .await
                .unwrap()
                .is_none()
        );
        assert!(!restart.is_finished());
        drop(source_child_guard);
        let restarted = tokio::time::timeout(Duration::from_secs(10), restart)
            .await
            .unwrap()
            .unwrap()
            .unwrap()
            .run;
        assert!(matches!(
            restarted.status,
            RunStatus::WaitingForInput { .. }
        ));
        assert_eq!(restarted.workflow, source.workflow);
        for (child, session) in children.iter().zip(&sessions) {
            let branch = &child.original_request;
            let id = format!(
                "run-{}",
                workflow_branch_invocation_id(&restarted.id, "call", None, branch)
            );
            let target = store.load_run(&id).await.unwrap();
            assert_ne!(target.id, child.id);
            assert_eq!(target.workflow, child.workflow);
            assert_eq!(target.restart_source_run_id.as_ref(), Some(&child.id));
            assert_eq!(target.parent.as_ref().unwrap().run_id, restarted.id);
            let inherited = store
                .load_role_session(&id, "worker")
                .await
                .unwrap()
                .unwrap();
            assert_eq!(inherited.session_id, session.session_id);
            assert_eq!(inherited.backend, PROVIDED_SESSION_BACKEND);
            assert_eq!(
                inherited.delivered_task_contracts,
                session.delivered_task_contracts
            );
            assert!(inherited.role_instructions_sent);
            assert_eq!(inherited.last_sent_input_sequence, None);
            assert_eq!(store.load_run(&child.id).await.unwrap(), *child);
            assert_eq!(
                store
                    .load_role_session(&child.id, "worker")
                    .await
                    .unwrap()
                    .as_ref(),
                Some(session)
            );
        }
        assert_eq!(store.load_run(&source.id).await.unwrap(), source);
        for child in children.iter().skip(1) {
            assert!(
                runtime
                    .restart_run(&child.id, "top level denied")
                    .await
                    .is_err()
            );
        }
    }

    #[tokio::test]
    async fn workflow_action_restart_pending_matches_only_the_current_occurrence() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = runtime_for_workflow_files(
            &dir,
            &[
                ("child.lua", &interactive_child_source("child")),
                ("parent.lua", r#"
                    local call = step("call")
                    call.run = function(ctx)
                      return action.workflow { workflows = {{ id = "child", workflow = "child", request = tostring(ctx.steps_executed) }} }
                    end
                    call:on("completed", call)
                    return workflow("parent", call)
                "#),
            ],
            default_config_sets(),
        ).await;
        let first = runtime
            .start_run_with_workflow("parent", "source")
            .await
            .unwrap()
            .run;
        let mut source = runtime
            .provide_input_run(&first.id, waiting_workflow_input_id(&first), "yes")
            .await
            .unwrap()
            .run;
        assert_eq!(source.step.visits["call"], 2);
        assert!(source.step.head.is_some());
        assert!(source.step.pending_workflow.is_some());
        source.status = RunStatus::Failed {
            reason: "interrupted".to_string(),
        };
        let store = runtime.store().unwrap();
        store.save_run(&source).await.unwrap();
        let target_id = format!("run-{}", Uuid::new_v4());
        let mut target = lineage_run(&target_id, "parent", "restart", None);
        target.restart_source_run_id = Some(source.id.clone());
        store.save_run(&target).await.unwrap();
        let mut context = ExecutionContext {
            run_id: target_id,
            step_id: "call".to_string(),
            step_record_id: "record".to_string(),
            prev: None,
            role: None,
            attempt: 1,
            retry_reason: None,
            initial_input_kind: cowboy_workflow_core::UserInputKind::Restart,
            step_visit: 1,
            original_request: "restart".to_string(),
            run_created_at: target.created_at,
            user_prompts: Vec::new(),
        };
        let call = WorkflowCall {
            id: "child".to_string(),
            workflow: "child".to_string(),
            request: "new request".to_string(),
        };
        let completed = runtime
            .matching_restart_source_child(&context, &call)
            .await
            .unwrap()
            .unwrap();
        context.step_visit = 2;
        let pending = runtime
            .matching_restart_source_child(&context, &call)
            .await
            .unwrap()
            .unwrap();
        assert_ne!(completed.id, pending.id);
        assert_eq!(completed.id, child_run_id_for(&source.id, "call", None));
        assert_eq!(
            pending.id,
            child_run_id_for(&source.id, "call", source.step.head.as_deref())
        );
        for visit in [0, 3] {
            context.step_visit = visit;
            assert!(
                runtime
                    .matching_restart_source_child(&context, &call)
                    .await
                    .unwrap()
                    .is_none()
            );
        }
        for corruption in 0..3 {
            let mut retained_source = source.clone();
            let mut retained_child = pending.clone();
            match corruption {
                1 => retained_child.original_request = "corrupt request".to_string(),
                2 => {
                    retained_source
                        .step
                        .pending_workflow
                        .as_mut()
                        .unwrap()
                        .workflows[0]
                        .id = "other".to_string();
                }
                _ => {}
            }
            store.save_run(&retained_source).await.unwrap();
            store.save_run(&retained_child).await.unwrap();
            let workflows = ["good", "child"]
                .into_iter()
                .map(|id| {
                    let invocation_id =
                        workflow_branch_invocation_id(&target.id, "call", None, id).to_string();
                    PendingWorkflowChild {
                        id: id.to_string(),
                        workflow: "child".to_string(),
                        request: "new request".to_string(),
                        child_run_id: format!("run-{invocation_id}"),
                        invocation_id,
                        restart_source_run_id: (id == "child").then(|| pending.id.clone()),
                    }
                })
                .collect::<Vec<_>>();
            let waiting = PendingWorkflowInput {
                branch_id: "child".to_string(),
                child_input_id: waiting_workflow_input_id(&pending).to_string(),
                status: pending.status.clone(),
                previous_head: pending.step.head.clone(),
                steps_executed: pending.step.executed,
            };
            let batch = PendingWorkflowBatch {
                parent_run_id: target.id.clone(),
                parent_step_id: "call".to_string(),
                parent_record_id: "record".to_string(),
                parent_previous_head: None,
                workflows,
                started_at: Utc::now(),
                input: Some(waiting.clone()),
            };
            target.step.next = "call".to_string();
            target
                .step
                .visits
                .insert("call".to_string(), if corruption == 0 { 1 } else { 2 });
            target.step.pending_workflow = Some(batch.action());
            store.save_run(&target).await.unwrap();
            let callback = ResumeCallback::new(
                WORKFLOW_CHILD_CALLBACK_KIND,
                serde_json::to_value(&batch).unwrap(),
            )
            .unwrap();
            let error = runtime
                .resume_workflow_child(
                    &callback,
                    ResumeInput {
                        step: "call".to_string(),
                        input_id: workflow_branch_input_id(&batch.workflows[1], &waiting),
                        message: String::new(),
                        choices: Vec::new(),
                        input: "yes".to_string(),
                        completed_at: Utc::now(),
                    },
                )
                .await
                .unwrap_err();
            assert!(matches!(error, WorkflowError::InvalidAction(_)), "{error}");
            for branch in &batch.workflows {
                assert!(matches!(
                    store.load_run(&branch.child_run_id).await,
                    Err(cowboy_workflow_store::Error::RunNotFound(_))
                ));
                assert_eq!(crate::run_lock::lock_probe::count(&branch.child_run_id), 0);
                assert_eq!(executor_probe::count(&branch.child_run_id), 0);
            }
        }
        store.save_run(&pending).await.unwrap();
        context.step_visit = 2;
        source.step.visits.insert("call".to_string(), 3);
        store.save_run(&source).await.unwrap();
        assert!(
            runtime
                .matching_restart_source_child(&context, &call)
                .await
                .unwrap()
                .is_none()
        );
        source.step.visits.insert("call".to_string(), 2);
        store.save_run(&source).await.unwrap();
        let mut corrupted = pending.clone();
        corrupted.original_request = "wrong request".to_string();
        store.save_run(&corrupted).await.unwrap();
        assert!(
            runtime
                .matching_restart_source_child(&context, &call)
                .await
                .is_err()
        );
        store.save_run(&pending).await.unwrap();
        corrupted = pending.clone();
        corrupted.parent.as_mut().unwrap().previous_head = None;
        store.save_run(&corrupted).await.unwrap();
        assert!(
            runtime
                .matching_restart_source_child(&context, &call)
                .await
                .is_err()
        );
        store.delete_run(&pending.id).await.unwrap();
        assert!(
            runtime
                .matching_restart_source_child(&context, &call)
                .await
                .unwrap()
                .is_none()
        );
    }

    fn child_run_id_for(parent_id: &str, step_id: &str, prev: Option<&str>) -> String {
        format!(
            "run-{}",
            workflow_branch_invocation_id(parent_id, step_id, prev, "child")
        )
    }

    #[test]
    fn workflow_action_invocation_ids_are_deterministic_and_branch_qualified() {
        let parent = "run-parent";
        let step = "delegate";
        let first = workflow_branch_invocation_id(parent, step, None, "child");
        assert_eq!(
            first,
            workflow_branch_invocation_id(parent, step, None, "child")
        );
        let ids = [
            first,
            workflow_branch_invocation_id(parent, step, None, "sibling"),
            workflow_branch_invocation_id("run-other", step, None, "child"),
            workflow_branch_invocation_id(parent, "other-step", None, "child"),
            workflow_branch_invocation_id(parent, step, Some("abc123"), "child"),
            workflow_branch_invocation_id(parent, step, Some(""), "child"),
            workflow_branch_invocation_id("ab", "c", None, "child"),
            workflow_branch_invocation_id("a", "bc", None, "child"),
            workflow_branch_invocation_id(parent, "a", Some("bc"), "d"),
            workflow_branch_invocation_id(parent, "ab", Some("c"), "d"),
            workflow_branch_invocation_id(parent, step, Some("a"), "bc"),
            workflow_branch_invocation_id(parent, step, Some("ab"), "c"),
        ];
        assert_eq!(ids.into_iter().collect::<BTreeSet<_>>().len(), ids.len());
    }

    fn lineage_run(id: &str, workflow_name: &str, request: &str, parent: Option<ParentRun>) -> Run {
        let now = Utc::now();
        Run {
            id: id.to_string(),
            workflow: WorkflowSnapshot {
                name: workflow_name.to_string(),
                api_version: 1,
                hash: "hash".to_string(),
                sources: BTreeMap::new(),
            },
            original_request: request.to_string(),
            fields: BTreeMap::new(),
            request_topic: None,
            config_set: Default::default(),
            parent,
            restart_source_run_id: None,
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
            retries_used: 0,
            active_duration_ms: 0,
            created_at: now,
            updated_at: now,
        }
    }

    #[tokio::test]
    async fn workflow_action_child_uses_shared_executor_and_persists_lineage() {
        let dir = tempfile::tempdir().unwrap();
        let careful = RunnerLimitsConfig {
            max_steps_per_run: 9,
            max_visits_per_step: 8,
            max_retries_per_run: 7,
            max_retries_per_step: 6,
        };
        let config_sets = BTreeMap::from([
            ("default".to_string(), RunnerLimitsConfig::default()),
            ("careful".to_string(), careful),
        ]);
        let runtime = runtime_for_workflow_files(
            &dir,
            &[
                (
                    "child.lua",
                    r#"
                    local finish = step("finish")
                    finish.run = function(ctx)
                      return action.status { status = "child_ok", fields = { marker = "child-output" }, body = "child done" }
                    end
                    return workflow("smoke-child", finish, { config_set = "careful" })
                    "#,
                ),
                (
                    "parent.lua",
                    r#"
                    local finish = step("finish")
                    finish.run = function(ctx)
                      return action.status { status = "success", fields = { child_status = ctx.prev.fields.results.child.output.status } }
                    end
                    local call_child = step("call_child")
                    call_child.run = function(ctx)
                      return action.workflow { workflows = {{ id = "child", workflow = "child", request = "exact child request" }} }
                    end
                    call_child:on("completed", finish)
                    return workflow("smoke-parent", call_child)
                    "#,
                ),
            ],
            config_sets,
        )
        .await;

        let report = runtime
            .start_run_with_workflow("parent", "parent request")
            .await
            .unwrap();
        assert_eq!(report.run.status, RunStatus::Completed);
        let parent_id = report.run.id.clone();
        let child_id = child_run_id_for(&parent_id, "call_child", None);

        let runs = runtime.list_runs(None).await.unwrap();
        assert_eq!(
            runs.len(),
            2,
            "expected exactly parent + child runs: {runs:#?}"
        );

        let parent = runtime.load_run(&parent_id).await.unwrap();
        let child = runtime.load_run(&child_id).await.unwrap();

        assert_eq!(child.workflow.name, "child");
        assert_eq!(child.original_request, "exact child request");
        assert_eq!(child.config_set.name, "careful");
        assert_eq!(
            runtime.resolve_limits("careful").limits.max_steps_per_run,
            9
        );
        assert_ne!(
            runtime.resolve_limits("careful"),
            runtime.resolve_limits("default")
        );

        let lineage = child.parent.clone().expect("child lineage present");
        assert_eq!(lineage.run_id, parent_id);
        assert_eq!(lineage.step_id, "call_child");
        assert_eq!(lineage.previous_head, None);
        assert_eq!(
            lineage.invocation_id,
            workflow_branch_invocation_id(&parent_id, "call_child", None, "child").to_string()
        );

        assert_ne!(child.workflow.hash, parent.workflow.hash);
        let catalog = runtime.catalog().unwrap();
        let child_source = catalog.workflows.get("child").expect("child source ref");
        let (_, _, child_hash) = runtime.compile_source(child_source).await.unwrap();
        assert_eq!(child.workflow.hash, child_hash);

        let parent_events = runtime.load_events(&parent_id).unwrap();
        assert!(
            parent_events
                .iter()
                .any(|e| matches!(e.kind, WorkflowEventKind::RunStarted { .. }))
        );
        assert!(
            parent_events
                .iter()
                .any(|e| matches!(e.kind, WorkflowEventKind::RunCompleted))
        );
        let child_events = runtime.load_events(&child_id).unwrap();
        assert!(
            child_events
                .iter()
                .any(|e| matches!(e.kind, WorkflowEventKind::RunStarted { .. }))
        );
        assert!(
            child_events
                .iter()
                .any(|e| matches!(e.kind, WorkflowEventKind::RunCompleted))
        );

        assert_eq!(executor_probe::count(&parent_id), 1);
        assert_eq!(executor_probe::count(&child_id), 1);
    }

    fn interactive_child_source(name: &str) -> String {
        format!(
            r#"
            local finish = step("finish")
            finish.run = function(ctx)
              return action.status {{ status = "child_ok", fields = {{ input = ctx.prev.fields.input }} }}
            end
            local confirm = step("confirm")
            confirm.run = function(ctx)
              return action.wait_for_input {{ id = "confirm", message = "Go?", choices = {{ yes = "Approve" }} }}
            end
            confirm:on("provided", finish)
            return workflow("{name}", confirm)
            "#
        )
    }

    fn parent_calls_child_source() -> &'static str {
        r#"
        local finish = step("finish")
        finish.run = function(ctx)
          return action.status { status = "success", fields = { child_status = ctx.prev.fields.results.child.output.status } }
        end
        local call = step("call")
        call.run = function(ctx)
          return action.workflow { workflows = {{ id = "child", workflow = "child", request = "child req" }} }
        end
        call:on("completed", finish)
        return workflow("parent", call)
        "#
    }

    #[tokio::test]
    async fn workflow_action_retry_and_resume_reuse_child_invocation() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = runtime_for_workflow_files(
            &dir,
            &[
                ("child.lua", &interactive_child_source("child")),
                ("parent.lua", parent_calls_child_source()),
            ],
            default_config_sets(),
        )
        .await;

        let started = runtime
            .start_run_with_workflow("parent", "parent request")
            .await
            .unwrap();
        assert!(matches!(
            started.run.status,
            RunStatus::WaitingForInput { .. }
        ));
        let parent_id = started.run.id.clone();
        let expected_child_id = child_run_id_for(&parent_id, "call", None);
        let expected_invocation =
            workflow_branch_invocation_id(&parent_id, "call", None, "child").to_string();

        let child = runtime.load_run(&expected_child_id).await.unwrap();
        assert_eq!(
            child.parent.as_ref().unwrap().invocation_id,
            expected_invocation
        );
        assert_eq!(runtime.list_runs(None).await.unwrap().len(), 2);

        // Retry: re-dispatch the same workflow action with an identical durable
        // context reuses the same child invocation and creates no new run.
        let ctx = ExecutionContext {
            run_id: parent_id.clone(),
            step_id: "call".to_string(),
            step_record_id: "retry-record".to_string(),
            prev: None,
            role: None,
            attempt: 2,
            retry_reason: Some("transient".to_string()),
            initial_input_kind: cowboy_workflow_core::UserInputKind::Initial,
            step_visit: 1,
            original_request: started.run.original_request.clone(),
            run_created_at: started.run.created_at,
            user_prompts: Vec::new(),
        };
        let retried = runtime
            .run_workflow_action(
                WorkflowAction {
                    workflows: vec![cowboy_workflow_core::WorkflowCall {
                        id: "child".to_string(),
                        workflow: "child".to_string(),
                        request: "child req".to_string(),
                    }],
                },
                ctx,
            )
            .await
            .unwrap();
        assert!(matches!(
            retried,
            ActionResult::Blocked(RunStatus::WaitingForInput { .. })
        ));
        assert_eq!(runtime.list_runs(None).await.unwrap().len(), 2);
        let child_after_retry = runtime.load_run(&expected_child_id).await.unwrap();
        assert_eq!(
            child_after_retry.parent.as_ref().unwrap().invocation_id,
            expected_invocation
        );

        // Resume after full runtime reconstruction reuses the same child.
        // Close the store's SQLite pool directly (not `runtime.shutdown()`):
        // `shutdown()` also calls `terminate_all_agent_processes`, which
        // operates on a process-wide registry shared by every real-connector
        // runtime in this test binary and would kill OTHER concurrently
        // running tests' agent subprocesses. A bare `drop` only schedules
        // async pool cleanup and can race the rebuilt runtime's pool open
        // with "database is locked", so close the pool deterministically
        // instead.
        runtime.store().unwrap().close().await;
        // A closed sqlx pool has released its own connections, but SQLite's
        // WAL/shm file locks can lag the close by a few OS scheduler ticks
        // under heavy contention. A short settle delay avoids racing the
        // rebuilt runtime's pool open into "database is locked".
        tokio::time::sleep(Duration::from_millis(50)).await;
        let rebuilt = runtime_for_workflow_dir_with_config_sets(
            &dir,
            dir.path().join("workflows"),
            default_config_sets(),
        )
        .await;
        let provided = rebuilt
            .provide_input_run(&parent_id, waiting_workflow_input_id(&started.run), "yes")
            .await
            .unwrap();
        assert_eq!(provided.run.status, RunStatus::Completed);
        assert_eq!(rebuilt.list_runs(None).await.unwrap().len(), 2);
        let child_final = rebuilt.load_run(&expected_child_id).await.unwrap();
        assert_eq!(child_final.status, RunStatus::Completed);
        assert_eq!(
            child_final.parent.as_ref().unwrap().invocation_id,
            expected_invocation
        );
    }

    #[tokio::test]
    async fn workflow_action_rejects_mismatched_existing_child() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = runtime_for_empty_state(&dir).await;

        let parent = ParentRun {
            run_id: "run-parent".to_string(),
            step_id: "call".to_string(),
            previous_head: None,
            invocation_id: "invocation".to_string(),
        };
        let spec = CatalogRunSpec {
            run_id: "run-child".to_string(),
            workflow_id: "child".to_string(),
            request: "child req".to_string(),
            parent: Some(parent.clone()),
            start_options: RunStartOptions::default(),
        };
        let matching = lineage_run("run-child", "child", "child req", Some(parent.clone()));
        runtime
            .validate_catalog_run_match(&matching, &spec)
            .unwrap();

        // Mutated workflow id.
        let mut mismatch = matching.clone();
        mismatch.workflow.name = "other".to_string();
        let err = runtime
            .validate_catalog_run_match(&mismatch, &spec)
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("does not match workflow invocation"),
            "{err}"
        );

        // Mutated request.
        let mut mismatch = matching.clone();
        mismatch.original_request = "different".to_string();
        let err = runtime
            .validate_catalog_run_match(&mismatch, &spec)
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("does not match workflow invocation"),
            "{err}"
        );

        // Mutated lineage (invocation id component).
        let mut mismatch = matching.clone();
        mismatch.parent = Some(ParentRun {
            invocation_id: "changed".to_string(),
            ..parent.clone()
        });
        let err = runtime
            .validate_catalog_run_match(&mismatch, &spec)
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("does not match workflow invocation"),
            "{err}"
        );

        // Mutated lineage (parent run id component).
        let mut mismatch = matching;
        mismatch.parent = Some(ParentRun {
            run_id: "run-other-parent".to_string(),
            ..parent
        });
        let err = runtime
            .validate_catalog_run_match(&mismatch, &spec)
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("does not match workflow invocation"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn workflow_action_rejects_direct_cycle_before_lock() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = runtime_for_workflow_files(
            &dir,
            &[(
                "loop.lua",
                r#"
                local call = step("call")
                call.run = function(ctx)
                  return action.workflow { workflows = {{ id = "child", workflow = "loop", request = "again" }} }
                end
                return workflow("loop", call)
                "#,
            )],
            default_config_sets(),
        )
        .await;

        let err = runtime
            .start_run_with_workflow("loop", "start")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("loop -> loop"), "{err}");

        let runs = runtime.list_runs(None).await.unwrap();
        assert_eq!(runs.len(), 1, "no child run should be created: {runs:#?}");
        let parent_id = runs[0].run_id.clone();
        let would_be_child = child_run_id_for(&parent_id, "call", None);
        assert_eq!(crate::run_lock::lock_probe::count(&would_be_child), 0);
        assert_eq!(executor_probe::count(&would_be_child), 0);
        assert!(runtime.load_run(&would_be_child).await.is_err());
    }

    #[tokio::test]
    async fn workflow_action_rejects_indirect_cycle_before_lock() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = runtime_for_workflow_files(
            &dir,
            &[
                (
                    "a.lua",
                    r#"
                    local call = step("call")
                    call.run = function(ctx)
                      return action.workflow { workflows = {{ id = "child", workflow = "b", request = "to b" }} }
                    end
                    return workflow("a", call)
                    "#,
                ),
                (
                    "b.lua",
                    r#"
                    local call = step("call")
                    call.run = function(ctx)
                      return action.workflow { workflows = {{ id = "child", workflow = "a", request = "to a" }} }
                    end
                    return workflow("b", call)
                    "#,
                ),
            ],
            default_config_sets(),
        )
        .await;

        let _ = runtime.start_run_with_workflow("a", "start").await;

        let runs = runtime.list_runs(None).await.unwrap();
        let b_summary = runs
            .iter()
            .find(|r| r.workflow_name == "b")
            .expect("child b run exists");
        let b_run = runtime.load_run(&b_summary.run_id).await.unwrap();
        match &b_run.status {
            RunStatus::Failed { reason } => {
                assert!(reason.contains("a -> b -> a"), "{reason}")
            }
            other => panic!("expected b to fail on cycle, got {other:?}"),
        }

        // The grandchild that would re-enter workflow "a" is never created/locked.
        let grandchild = child_run_id_for(&b_summary.run_id, "call", None);
        assert_eq!(crate::run_lock::lock_probe::count(&grandchild), 0);
        assert_eq!(executor_probe::count(&grandchild), 0);
        assert!(runtime.load_run(&grandchild).await.is_err());
        assert!(runs.iter().all(|r| r.workflow_name != "a" || {
            // exactly one `a` run (the top-level), never a re-entrant one
            runs.iter().filter(|x| x.workflow_name == "a").count() == 1
        }));
    }

    #[tokio::test]
    async fn workflow_action_propagates_terminal_child_output() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = runtime_for_workflow_files(
            &dir,
            &[
                (
                    "child.lua",
                    r#"
                    local finish = step("finish")
                    finish.run = function(ctx)
                      return action.status {
                        status = "child_custom",
                        fields = { a = 1, b = "two" },
                        body = "child body",
                      }
                    end
                    return workflow("child", finish)
                    "#,
                ),
                (
                    "parent.lua",
                    r#"
                    local finish = step("finish")
                    finish.run = function(ctx)
                      return action.status { status = "success", fields = { got = ctx.prev.fields.results.child.output.status } }
                    end
                    local call = step("call")
                    call.run = function(ctx)
                      return action.workflow { workflows = {{ id = "child", workflow = "child", request = "req" }} }
                    end
                    call:on("completed", finish)
                    return workflow("parent", call)
                    "#,
                ),
            ],
            default_config_sets(),
        )
        .await;

        let report = runtime
            .start_run_with_workflow("parent", "req")
            .await
            .unwrap();
        assert_eq!(report.run.status, RunStatus::Completed);
        let parent_id = report.run.id.clone();
        let child_id = child_run_id_for(&parent_id, "call", None);

        let parent = runtime.load_run(&parent_id).await.unwrap();
        let child = runtime.load_run(&child_id).await.unwrap();
        let store = runtime.store().unwrap();

        let final_record = store
            .load_step_record(parent.step.head.as_ref().unwrap())
            .await
            .unwrap();
        let workflow_record = store
            .load_step_record(final_record.prev.as_ref().unwrap())
            .await
            .unwrap();
        let child_record = store
            .load_step_record(child.step.head.as_ref().unwrap())
            .await
            .unwrap();

        assert_eq!(workflow_record.action, "workflow");
        let output = workflow_record.output.as_ref().unwrap();
        assert_eq!(output.status, "completed");
        let result = &output.fields["results"]["child"];
        assert_eq!(result["child_run_id"], child_id);
        assert_eq!(result["state"], "completed");
        assert_eq!(
            result["output"],
            serde_json::to_value(child_record.output.as_ref().unwrap()).unwrap()
        );
        assert!(workflow_record.input.context.get("concurrency").is_none());
        let call = &workflow_record.input.context["workflows"][0];
        assert_eq!(call["id"], "child");
        assert_eq!(call["workflow"], "child");
        assert_eq!(call["request"], "req");
        assert_eq!(call["child_run_id"], child_id);
        assert_eq!(workflow_record.detail.backend.as_deref(), Some("workflow"));

        assert_eq!(
            final_record.output.as_ref().unwrap().fields["got"],
            "child_custom"
        );
    }

    #[tokio::test]
    async fn workflow_action_maps_failed_and_cancelled_children() {
        for include_failure in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let failure_call = if include_failure {
                r#", { id = "bad", workflow = "failed", request = "bad req" }"#
            } else {
                ""
            };
            let parent_source = format!(
                r#"
                local call = step("call")
                call.run = function(ctx)
                  return action.workflow {{ workflows = {{
                    {{ id = "good", workflow = "completed", request = "good req" }},
                    {{ id = "stopped", workflow = "waiting", request = "stop req" }}
                    {failure_call}
                  }} }}
                end
                return workflow("parent", call)
                "#
            );
            let runtime = runtime_for_workflow_files(
                &dir,
                &[
                    ("parent.lua", &parent_source),
                    ("waiting.lua", &interactive_child_source("waiting")),
                    ("completed.lua", r#"
                    local finish = step("finish")
                    finish.run = function(ctx)
                      return action.status { status = "custom_ok", fields = { marker = 42 }, body = "complete body" }
                    end
                    return workflow("completed", finish)
                    "#),
                    ("failed.lua", r#"
                    local fail = step("fail")
                    fail.run = function(ctx) return action.fail { reason = "boom" } end
                    return workflow("failed", fail)
                    "#),
                ],
                default_config_sets(),
            )
            .await;
            let started = runtime
                .start_run_with_workflow("parent", "req")
                .await
                .unwrap();
            assert!(matches!(
                started.run.status,
                RunStatus::WaitingForInput { .. }
            ));
            let runs = runtime.list_runs(None).await.unwrap();
            let stopped_id = &runs
                .iter()
                .find(|run| run.workflow_name == "waiting")
                .unwrap()
                .run_id;
            let mut stopped = runtime.load_run(stopped_id).await.unwrap();
            stopped.status = RunStatus::Cancelled;
            runtime.store().unwrap().save_run(&stopped).await.unwrap();

            let report = runtime.resume_run(&started.run.id).await.unwrap();
            assert_eq!(report.run.status, RunStatus::Completed);
            let record = runtime
                .store()
                .unwrap()
                .load_step_record(report.run.step.head.as_ref().unwrap())
                .await
                .unwrap();
            assert_eq!(record.action, "workflow");
            assert_eq!(record.detail.backend.as_deref(), Some("workflow"));
            let output = record.output.as_ref().unwrap();
            assert_eq!(
                output.status,
                if include_failure {
                    "failed"
                } else {
                    "cancelled"
                }
            );
            let results = &output.fields["results"];
            assert_eq!(results["good"]["state"], "completed");
            assert_eq!(results["good"]["output"]["status"], "custom_ok");
            assert_eq!(results["good"]["output"]["fields"]["marker"], 42);
            assert_eq!(results["good"]["output"]["body"], "complete body");
            assert_eq!(results["stopped"]["state"], "cancelled");
            assert_eq!(results["stopped"]["child_run_id"], stopped_id.as_str());
            assert_eq!(results["stopped"]["output"]["status"], "cancelled");
            if include_failure {
                assert_eq!(results["bad"]["state"], "failed");
                assert_eq!(results["bad"]["output"]["status"], "failed");
                assert_eq!(results["bad"]["output"]["fields"]["reason"], "boom");
            }
            for call in record.input.context["workflows"].as_array().unwrap() {
                let branch = call["id"].as_str().unwrap();
                assert_eq!(call["child_run_id"], results[branch]["child_run_id"]);
                assert!(call["invocation_id"].as_str().is_some());
                assert!(call["request"].as_str().is_some());
                assert!(call["workflow"].as_str().is_some());
                let _: StepOutput =
                    serde_json::from_value(results[branch]["output"].clone()).unwrap();
            }
        }
    }

    #[tokio::test]
    async fn workflow_action_parent_inputs_repeated_child_prompts() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = runtime_for_workflow_files(
            &dir,
            &[
                (
                    "child.lua",
                    r#"
                    local finish = step("finish")
                    finish.run = function(ctx)
                      return action.status { status = "child_ok", fields = { input = ctx.prev.fields.input } }
                    end
                    local second = step("second")
                    second.run = function(ctx)
                      return action.wait_for_input { id = "second-confirm", message = "Second?", choices = { b1 = "Option B1", b2 = "Option B2" } }
                    end
                    second:on("provided", finish)
                    local first = step("first")
                    first.run = function(ctx)
                    return action.wait_for_input { id = "first-confirm", message = "First?", choices = { a1 = "Option A1", a2 = "Option A2" } }
                    end
                    first:on("provided", second)
                    return workflow("child", first)
                    "#,
                ),
                ("parent.lua", parent_calls_child_source()),
            ],
            default_config_sets(),
        )
        .await;

        let started = runtime
            .start_run_with_workflow("parent", "parent request")
            .await
            .unwrap();
        let parent_id = started.run.id.clone();
        let child_id = child_run_id_for(&parent_id, "call", None);

        match &started.run.status {
            RunStatus::WaitingForInput {
                input_id,
                message,
                choices,
                ..
            } => {
                assert_ne!(input_id, "first-confirm");
                assert!(input_id.contains("child"));
                assert!(message.ends_with("First?"));
                assert_eq!(
                    choices,
                    &vec![
                        Choice {
                            key: "a1".to_string(),
                            description: "Option A1".to_string(),
                        },
                        Choice {
                            key: "a2".to_string(),
                            description: "Option A2".to_string(),
                        },
                    ]
                );
            }
            other => panic!("expected first prompt, got {other:?}"),
        }

        let provided_first = runtime
            .provide_input_run(&parent_id, waiting_workflow_input_id(&started.run), "a1")
            .await
            .unwrap();
        match &provided_first.run.status {
            RunStatus::WaitingForInput {
                input_id,
                message,
                choices,
                ..
            } => {
                assert_ne!(input_id, "second-confirm");
                assert!(input_id.contains("child"));
                assert!(message.ends_with("Second?"));
                assert_eq!(
                    choices,
                    &vec![
                        Choice {
                            key: "b1".to_string(),
                            description: "Option B1".to_string(),
                        },
                        Choice {
                            key: "b2".to_string(),
                            description: "Option B2".to_string(),
                        },
                    ]
                );
            }
            other => panic!("expected second prompt, got {other:?}"),
        }
        // Child id is unchanged between prompts.
        assert_eq!(runtime.load_run(&child_id).await.unwrap().id, child_id);

        let provided_second = runtime
            .provide_input_run(
                &parent_id,
                waiting_workflow_input_id(&provided_first.run),
                "b1",
            )
            .await
            .unwrap();
        assert_eq!(provided_second.run.status, RunStatus::Completed);
        assert_eq!(provided_second.run.id, parent_id);
        assert_eq!(
            runtime.load_run(&child_id).await.unwrap().status,
            RunStatus::Completed
        );
        assert_eq!(runtime.list_runs(None).await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn workflow_action_parent_prompt_survives_runtime_reconstruction() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = runtime_for_workflow_files(
            &dir,
            &[
                ("child.lua", &interactive_child_source("child")),
                ("parent.lua", parent_calls_child_source()),
            ],
            default_config_sets(),
        )
        .await;

        let started = runtime
            .start_run_with_workflow("parent", "parent request")
            .await
            .unwrap();
        let parent_id = started.run.id.clone();
        let child_id = child_run_id_for(&parent_id, "call", None);
        assert!(matches!(
            started.run.status,
            RunStatus::WaitingForInput { .. }
        ));

        // Close the store's SQLite pool directly (not `runtime.shutdown()`):
        // `shutdown()` also calls `terminate_all_agent_processes`, which
        // operates on a process-wide registry shared by every real-connector
        // runtime in this test binary and would kill OTHER concurrently
        // running tests' agent subprocesses. A bare `drop` only schedules
        // async pool cleanup and can race the rebuilt runtime's pool open
        // with "database is locked", so close the pool deterministically
        // instead.
        runtime.store().unwrap().close().await;
        // A closed sqlx pool has released its own connections, but SQLite's
        // WAL/shm file locks can lag the close by a few OS scheduler ticks
        // under heavy contention. A short settle delay avoids racing the
        // rebuilt runtime's pool open into "database is locked".
        tokio::time::sleep(Duration::from_millis(50)).await;
        let rebuilt = runtime_for_workflow_dir_with_config_sets(
            &dir,
            dir.path().join("workflows"),
            default_config_sets(),
        )
        .await;

        let provided = rebuilt
            .provide_input_run(&parent_id, waiting_workflow_input_id(&started.run), "yes")
            .await
            .unwrap();
        assert_eq!(provided.run.status, RunStatus::Completed);
        let child = rebuilt.load_run(&child_id).await.unwrap();
        assert_eq!(child.status, RunStatus::Completed);
        assert_eq!(child.parent.as_ref().unwrap().run_id, parent_id);
    }

    #[tokio::test]
    async fn workflow_action_nested_events_are_isolated_and_parent_reports_progress() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = runtime_for_workflow_files(
            &dir,
            &[
                ("child.lua", &interactive_child_source("child")),
                ("parent.lua", parent_calls_child_source()),
            ],
            default_config_sets(),
        )
        .await;

        let report_start = runtime
            .start_run_with_workflow("parent", "parent request")
            .await
            .unwrap();
        let parent_id = report_start.run.id.clone();
        let child_id = child_run_id_for(&parent_id, "call", None);
        assert!(matches!(
            report_start.run.status,
            RunStatus::WaitingForInput { .. }
        ));

        let report_input = runtime
            .provide_input_run(
                &parent_id,
                waiting_workflow_input_id(&report_start.run),
                "yes",
            )
            .await
            .unwrap();
        assert_eq!(report_input.run.status, RunStatus::Completed);

        // Every event in each parent operation report carries the parent run id.
        for report in [&report_start, &report_input] {
            assert!(
                report.events.iter().all(|e| e.run_id == parent_id),
                "parent report leaked non-parent events"
            );
        }

        let child_progress = report_start
            .events
            .iter()
            .chain(report_input.events.iter())
            .filter_map(|event| match &event.kind {
                WorkflowEventKind::StepProgress { message, .. }
                    if message.starts_with("workflow branch ") =>
                {
                    Some(message.clone())
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            child_progress,
            vec![
                format!("workflow branch child: child {child_id} (child) started/reconciled"),
                format!("workflow branch child: child {child_id} (child) waiting_for_input"),
                format!("workflow branch child: child {child_id} (child) started/reconciled"),
                format!("workflow branch child: child {child_id} (child) completed"),
            ]
        );

        // Persisted parent file: only parent events, exactly one workflow StepCompleted.
        let parent_file = runtime.load_events(&parent_id).unwrap();
        assert!(!parent_file.is_empty());
        assert!(parent_file.iter().all(|e| e.run_id == parent_id));
        let workflow_completions = parent_file
            .iter()
            .filter(|e| {
                matches!(
                    &e.kind,
                    WorkflowEventKind::StepCompleted { action, .. } if action == "workflow"
                )
            })
            .count();
        assert_eq!(workflow_completions, 1);

        // Persisted child file: only child events, contains RunCompleted.
        let child_file = runtime.load_events(&child_id).unwrap();
        assert!(!child_file.is_empty());
        assert!(child_file.iter().all(|e| e.run_id == child_id));
        assert!(
            child_file
                .iter()
                .any(|e| matches!(e.kind, WorkflowEventKind::RunCompleted))
        );
    }
}

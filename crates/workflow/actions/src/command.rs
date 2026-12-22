#[cfg(windows)]
use std::path::Path;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::{Duration, Instant};

use chrono::Utc;
use cowboy_workflow_core::{
    ActionResult, CommandAction, ExecutionContext, MAX_COMMAND_STDIN_BYTES, Result, StepDetail,
    StepInput, StepOutput, StepRecord, WorkflowError,
};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::{ChildStdin, Command};
use tokio::task::JoinHandle;
use tokio::time;
#[cfg(unix)]
struct ProcessGroupGuard(Option<i32>);

#[cfg(unix)]
impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        if let Some(group) = self.0.take() {
            let _ = kill_command_group(group);
        }
    }
}

struct CaptureGuard<T>(JoinHandle<T>);

impl<T> Drop for CaptureGuard<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[cfg(unix)]
fn kill_command_group(group: i32) -> std::io::Result<()> {
    // SAFETY: the spawned child is the leader of this dedicated process group.
    if unsafe { libc::killpg(group, libc::SIGKILL) } == 0 {
        return Ok(());
    }

    let error = std::io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::ESRCH) {
        Ok(())
    } else {
        Err(error)
    }
}

const CAPTURE_LIMIT_BYTES: usize = 64 * 1024;

fn apply_command_environment(command: &mut Command, allowed_env: &[String]) {
    for name in allowed_env {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
}

#[cfg(windows)]
fn allowed_environment_value(allowed_env: &[String], name: &str) -> Option<std::ffi::OsString> {
    allowed_env
        .iter()
        .any(|allowed| allowed.eq_ignore_ascii_case(name))
        .then(|| std::env::var_os(name))
        .flatten()
}

#[cfg(windows)]
fn resolve_program(program: &str, allowed_env: &[String]) -> PathBuf {
    let program_path = Path::new(program);
    if program_path.components().count() > 1 {
        return program_path.to_path_buf();
    }

    let Some(path) = allowed_environment_value(allowed_env, "PATH") else {
        return program_path.to_path_buf();
    };
    let path_ext = allowed_environment_value(allowed_env, "PATHEXT");
    resolve_program_in_path(program_path, &path, path_ext.as_deref())
        .unwrap_or_else(|| program_path.to_path_buf())
}

#[cfg(windows)]
fn resolve_program_in_path(
    program: &Path,
    path: &std::ffi::OsStr,
    path_ext: Option<&std::ffi::OsStr>,
) -> Option<PathBuf> {
    let extensions = path_ext
        .and_then(|value| value.to_str())
        .unwrap_or(".COM;.EXE;.BAT;.CMD")
        .split(';')
        .filter(|extension| !extension.is_empty());

    for directory in std::env::split_paths(path) {
        let candidate = directory.join(program);
        if program.extension().is_none() {
            for extension in extensions.clone() {
                let candidate =
                    directory.join(format!("{}{}", program.to_string_lossy(), extension));
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
        if candidate.is_file() {
            return Some(candidate);
        }
    }

    None
}

#[cfg(not(windows))]
fn resolve_program(program: &str, _allowed_env: &[String]) -> PathBuf {
    PathBuf::from(program)
}

#[derive(Debug, Clone)]
pub struct CommandActionRunner {
    cwd: PathBuf,
    allowed_env: Vec<String>,
    allowed_cmds: Option<Vec<String>>,
    capture_limit_bytes: usize,
}

impl CommandActionRunner {
    pub fn new(cwd: impl Into<PathBuf>, allowed_env: Vec<String>) -> Self {
        Self {
            cwd: cwd.into(),
            allowed_env,
            allowed_cmds: None,
            capture_limit_bytes: CAPTURE_LIMIT_BYTES,
        }
    }

    pub fn with_allowed_cmds(mut self, allowed_cmds: Option<Vec<String>>) -> Self {
        self.allowed_cmds = allowed_cmds;
        self
    }

    #[cfg(test)]
    pub(crate) fn with_capture_limit(
        cwd: impl Into<PathBuf>,
        allowed_env: Vec<String>,
        capture_limit_bytes: usize,
    ) -> Self {
        Self {
            cwd: cwd.into(),
            allowed_env,
            allowed_cmds: None,
            capture_limit_bytes,
        }
    }

    pub async fn run(
        &self,
        action: CommandAction,
        context: ExecutionContext,
    ) -> Result<ActionResult> {
        if self
            .allowed_cmds
            .as_ref()
            .is_some_and(|allowed| !allowed.contains(&action.program))
        {
            return Err(WorkflowError::InvalidAction(format!(
                "command {:?} is not permitted by allowed_cmds",
                action.program
            )));
        }

        if action
            .stdin
            .as_ref()
            .is_some_and(|input| input.len() > MAX_COMMAND_STDIN_BYTES)
        {
            return Err(WorkflowError::InvalidAction(format!(
                "command stdin exceeds {MAX_COMMAND_STDIN_BYTES} bytes"
            )));
        }

        let started_at = Utc::now();
        let timer = Instant::now();
        let program = resolve_program(&action.program, &self.allowed_env);
        let mut command = Command::new(program);
        command
            .args(&action.args)
            .current_dir(&self.cwd)
            .env_clear()
            .stdin(if action.stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        apply_command_environment(&mut command, &self.allowed_env);
        #[cfg(unix)]
        command.process_group(0);

        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(err) => {
                return Ok(ActionResult::completed(
                    self.spawn_error_record(action, context, started_at, timer, err),
                ));
            }
        };

        #[cfg(unix)]
        let group = child.id().map(|pid| pid as i32).ok_or_else(|| {
            WorkflowError::InvalidAction("command process id unavailable".to_string())
        })?;
        #[cfg(unix)]
        let mut group_guard = ProcessGroupGuard(Some(group));
        let stdin = if let Some(input) = action.stdin.as_deref() {
            let pipe = child.stdin.take().ok_or_else(|| {
                WorkflowError::InvalidAction("command stdin pipe unavailable".to_string())
            })?;
            Some((pipe, input))
        } else {
            None
        };
        let stdout = child.stdout.take().ok_or_else(|| {
            WorkflowError::InvalidAction("command stdout pipe was not captured".to_string())
        })?;
        let stderr = child.stderr.take().ok_or_else(|| {
            WorkflowError::InvalidAction("command stderr pipe was not captured".to_string())
        })?;
        let stdout_capture = std::sync::Arc::new(std::sync::Mutex::new(CapturedStream {
            incomplete: true,
            ..Default::default()
        }));
        let stderr_capture = std::sync::Arc::new(std::sync::Mutex::new(CapturedStream {
            incomplete: true,
            ..Default::default()
        }));
        let mut stdout_task = CaptureGuard(capture_stream(
            stdout,
            self.capture_limit_bytes,
            stdout_capture.clone(),
        ));
        let mut stderr_task = CaptureGuard(capture_stream(
            stderr,
            self.capture_limit_bytes,
            stderr_capture.clone(),
        ));

        // Write and drain concurrently so a child can emit output before reading stdin.
        let execution = async {
            tokio::try_join!(
                async { child.wait().await.map_err(command_io_error) },
                join_capture(&mut stdout_task.0),
                join_capture(&mut stderr_task.0),
                async { Ok(write_stdin(stdin).await) }
            )
        };
        let result = if let Some(timeout_ms) = action.timeout_ms {
            time::timeout_at(
                time::Instant::from_std(timer + Duration::from_millis(timeout_ms)),
                execution,
            )
            .await
        } else {
            Ok(execution.await)
        };

        let (exit_status, stdout, stderr, stdin_error, timed_out) = match result {
            Ok(Ok((status, stdout, stderr, stdin_error))) => {
                (Some(status), stdout, stderr, stdin_error, false)
            }
            failure => {
                stdout_task.0.abort();
                stderr_task.0.abort();
                #[cfg(unix)]
                kill_command_group(group).map_err(command_io_error)?;
                #[cfg(not(unix))]
                child.start_kill().map_err(command_io_error)?;

                // Reap only the direct child; never wait on inherited pipe EOF here.
                let _ = time::timeout(Duration::from_secs(1), child.wait()).await;
                match failure {
                    Err(_) => (
                        None,
                        stdout_capture.lock().unwrap().clone(),
                        stderr_capture.lock().unwrap().clone(),
                        None,
                        true,
                    ),
                    Ok(Err(err)) => return Err(err),
                    Ok(Ok(_)) => unreachable!(),
                }
            }
        };
        #[cfg(unix)]
        {
            group_guard.0 = None;
        }

        Ok(ActionResult::completed(self.record(
            action,
            context,
            started_at,
            timer,
            CommandOutcome {
                stdout,
                stderr,
                timed_out,
                exit_code: exit_status.and_then(|status| status.code()),
                spawn_error: None,
                stdin_error,
            },
        )))
    }

    fn spawn_error_record(
        &self,
        action: CommandAction,
        context: ExecutionContext,
        started_at: chrono::DateTime<Utc>,
        timer: Instant,
        err: std::io::Error,
    ) -> StepRecord {
        self.record(
            action,
            context,
            started_at,
            timer,
            CommandOutcome {
                stdout: CapturedStream::default(),
                stderr: CapturedStream::default(),
                timed_out: false,
                exit_code: None,
                spawn_error: Some(err.to_string()),
                stdin_error: None,
            },
        )
    }

    fn record(
        &self,
        action: CommandAction,
        context: ExecutionContext,
        started_at: chrono::DateTime<Utc>,
        timer: Instant,
        outcome: CommandOutcome,
    ) -> StepRecord {
        let completed_at = Utc::now();
        let success = !outcome.timed_out
            && outcome.spawn_error.is_none()
            && outcome.stdin_error.is_none()
            && outcome.exit_code == Some(0);
        // Preserve a nonzero exit's routing. An incomplete write cannot route
        // as exit zero even when the child reported success.
        let status_exit_code = outcome
            .exit_code
            .filter(|code| *code != 0 || outcome.stdin_error.is_none());
        let status = action.status_for(
            status_exit_code,
            outcome.timed_out,
            outcome.spawn_error.is_some(),
        );
        let fields = command_fields(&action, &outcome, success);
        let body = command_body(success, &outcome);
        let raw = Value::Null;

        StepRecord {
            id: context.step_record_id,
            prev: context.prev,
            step: context.step_id,
            action: "command".to_string(),
            input: StepInput {
                prompt: None,
                context: Value::Null,
            },
            output: Some(StepOutput {
                status,
                fields,
                body,
                raw,
            }),
            detail: StepDetail {
                backend: None,
                session_id: None,
                duration_ms: elapsed_ms(timer),
                turn_count: 0,
                usage: None,
            },
            started_at,
            completed_at: Some(completed_at),
        }
    }
}

#[derive(Debug, Clone, Default)]
struct CapturedStream {
    bytes: Vec<u8>,
    truncated: bool,
    incomplete: bool,
}

impl CapturedStream {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.bytes).into_owned()
    }
}

#[derive(Debug, Clone)]
struct CommandOutcome {
    stdout: CapturedStream,
    stderr: CapturedStream,
    timed_out: bool,
    exit_code: Option<i32>,
    spawn_error: Option<String>,
    stdin_error: Option<String>,
}

async fn write_stdin(stdin: Option<(ChildStdin, &str)>) -> Option<String> {
    let (mut pipe, input) = stdin?;
    pipe.write_all(input.as_bytes())
        .await
        .err()
        .map(|error| error.to_string())
}

fn capture_stream<R>(
    mut stream: R,
    limit: usize,
    captured: std::sync::Arc<std::sync::Mutex<CapturedStream>>,
) -> JoinHandle<Result<CapturedStream>>
where
    R: AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let mut buffer = [0_u8; 8192];

        loop {
            let read = stream.read(&mut buffer).await.map_err(command_io_error)?;
            let mut state = captured.lock().unwrap();
            if read == 0 {
                state.incomplete = false;
                break;
            }

            if state.bytes.len() < limit {
                let retained = read.min(limit - state.bytes.len());
                state.bytes.extend_from_slice(&buffer[..retained]);
                state.truncated |= retained < read;
            } else {
                state.truncated = true;
            }
        }

        Ok(captured.lock().unwrap().clone())
    })
}

async fn join_capture(task: &mut JoinHandle<Result<CapturedStream>>) -> Result<CapturedStream> {
    task.await.map_err(|err| {
        WorkflowError::InvalidAction(format!("command output capture task failed: {err}"))
    })?
}

fn command_fields(action: &CommandAction, outcome: &CommandOutcome, success: bool) -> Value {
    let mut fields = action
        .fields
        .iter()
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect::<serde_json::Map<String, Value>>();
    let metadata = json!({
        "program": &action.program,
        "args": &action.args,
        "success": success,
        "exit_code": outcome.exit_code,
        "stdout": outcome.stdout.text(),
        "stderr": outcome.stderr.text(),
        "timed_out": outcome.timed_out,
        "stdout_truncated": outcome.stdout.truncated,
        "stderr_truncated": outcome.stderr.truncated,
        "stdout_incomplete": outcome.stdout.incomplete,
        "stderr_incomplete": outcome.stderr.incomplete,
    });
    let Value::Object(metadata) = metadata else {
        unreachable!("command metadata is always an object")
    };
    fields.extend(metadata);

    if let Some(spawn_error) = &outcome.spawn_error {
        fields.insert(
            "spawn_error".to_string(),
            Value::String(spawn_error.clone()),
        );
    }

    if action.stdin.is_some() {
        fields.insert("stdin_error".to_string(), json!(outcome.stdin_error));
    }

    Value::Object(fields)
}

fn command_body(success: bool, outcome: &CommandOutcome) -> String {
    if success {
        return outcome.stdout.text();
    }

    if !outcome.stderr.bytes.is_empty() {
        return outcome.stderr.text();
    }

    if !outcome.stdout.bytes.is_empty() {
        return outcome.stdout.text();
    }

    if let Some(spawn_error) = &outcome.spawn_error {
        return spawn_error.clone();
    }

    if let Some(stdin_error) = &outcome.stdin_error {
        return stdin_error.clone();
    }

    if outcome.timed_out {
        return "command timed out".to_string();
    }

    String::new()
}

fn command_io_error(err: std::io::Error) -> WorkflowError {
    WorkflowError::InvalidAction(format!("command execution failed: {err}"))
}

fn elapsed_ms(timer: Instant) -> u64 {
    timer.elapsed().as_millis().try_into().unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::time::Duration;
    use tokio::sync::{Mutex, MutexGuard};

    use cowboy_workflow_core::ExecutionContext;

    use super::*;

    static COMMAND_TEST_LOCK: Mutex<()> = Mutex::const_new(());

    const EXPECTED_COMMAND_ENV_ALLOW_LIST: [&str; 9] = [
        "PATH",
        "PATHEXT",
        "SystemRoot",
        "USERPROFILE",
        "LOCALAPPDATA",
        "APPDATA",
        "TEMP",
        "TMP",
        "HOME",
    ];
    const UNAPPROVED_COMMAND_ENV: &str = "COWBOY_COMMAND_UNAPPROVED";

    async fn command_test_lock() -> MutexGuard<'static, ()> {
        COMMAND_TEST_LOCK.lock().await
    }

    fn context() -> ExecutionContext {
        ExecutionContext {
            run_id: "run".to_string(),
            step_id: "step".to_string(),
            step_record_id: "record".to_string(),
            prev: None,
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

    fn action(program: PathBuf, args: Vec<String>) -> CommandAction {
        CommandAction {
            program: program.to_string_lossy().to_string(),
            args,
            stdin: None,
            fields: Default::default(),
            status_map: BTreeMap::from([
                ("0".to_string(), "ok".to_string()),
                ("_".to_string(), "bad".to_string()),
            ]),
            timeout_ms: None,
        }
    }

    fn helper_args() -> Vec<String> {
        vec![
            "--exact".to_string(),
            "command::tests::command_test_helper".to_string(),
            "--ignored".to_string(),
            "--nocapture".to_string(),
        ]
    }

    fn helper_program(dir: &Path, mode: &str) -> PathBuf {
        let source = std::env::current_exe().unwrap();
        let helper = dir.join(format!(
            "cowboy-command-helper-{mode}{}",
            std::env::consts::EXE_SUFFIX
        ));
        fs::copy(source, &helper).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let mut permissions = fs::metadata(&helper).unwrap().permissions();
            permissions.set_mode(0o755);
            fs::set_permissions(&helper, permissions).unwrap();
        }
        helper
    }

    #[cfg(windows)]
    #[test]
    fn command_runner_resolves_pathext_scripts_from_path() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("ado-tool"), "#!/bin/sh\n").unwrap();
        let script = dir.path().join("ado-tool.CMD");
        fs::write(&script, "@echo off\r\n").unwrap();
        let path = std::env::join_paths([dir.path()]).unwrap();

        assert_eq!(
            resolve_program_in_path(
                Path::new("ado-tool"),
                &path,
                Some(std::ffi::OsStr::new(".EXE;.CMD"))
            ),
            Some(script)
        );
    }

    fn command_record(result: ActionResult) -> StepRecord {
        let ActionResult::Completed(record) = result else {
            panic!("expected completed command record")
        };
        assert_eq!(record.action, "command");
        *record
    }

    fn command_output(result: ActionResult) -> StepOutput {
        command_record(result).output.unwrap()
    }

    #[tokio::test]
    async fn command_runner_records_success_output() {
        let _guard = command_test_lock().await;
        let dir = tempfile::tempdir().unwrap();
        let program = helper_program(dir.path(), "success");
        let runner = CommandActionRunner::new(dir.path(), Vec::new());
        let mut command = action(program, helper_args());
        command.fields.insert(
            "plan_doc".to_string(),
            Value::String("docs/plans/test.md".to_string()),
        );

        let output = command_output(runner.run(command, context()).await.unwrap());

        assert_eq!(output.fields["exit_code"], 0);
        assert_eq!(output.status, "ok");
        assert_eq!(output.fields["plan_doc"], "docs/plans/test.md");
        assert_eq!(output.fields["success"], true);
        assert!(
            output.fields["stdout"]
                .as_str()
                .unwrap()
                .contains("helper stdout")
        );
        assert_eq!(output.fields["stderr"], "");
        assert!(output.body.contains("helper stdout"));
    }

    #[tokio::test]
    async fn command_runner_feeds_stdin_while_draining_output() {
        let _guard = command_test_lock().await;
        let directory = tempfile::tempdir().unwrap();
        let program = helper_program(directory.path(), "stdin");
        let runner = CommandActionRunner::new(directory.path(), Vec::new());
        let mut command = action(program, helper_args());
        command.stdin = Some("é".repeat(MAX_COMMAND_STDIN_BYTES / 2));
        command.timeout_ms = Some(5000);

        let output = command_output(runner.run(command, context()).await.unwrap());
        assert_eq!(output.status, "ok", "fields: {}", output.fields);
        assert_eq!(output.fields["stdout_truncated"], true);
        assert_eq!(output.fields["stdin_error"], Value::Null);
        assert!(output.fields.get("stdin").is_none());
    }

    #[tokio::test]
    async fn command_runner_rejects_oversized_stdin_before_spawning() {
        let directory = tempfile::tempdir().unwrap();
        let runner = CommandActionRunner::new(directory.path(), Vec::new());
        let mut command = action(directory.path().join("missing-command"), Vec::new());
        command.stdin = Some("x".repeat(MAX_COMMAND_STDIN_BYTES + 1));

        let error = runner.run(command, context()).await.unwrap_err();
        assert!(error.to_string().contains("stdin exceeds"));
    }

    #[test]
    fn stdin_write_error_preserves_nonzero_exit_routing() {
        let runner = CommandActionRunner::new(".", Vec::new());
        let mut command = action(PathBuf::from("fixture"), Vec::new());
        command.stdin = Some("input".to_string());
        command
            .status_map
            .insert("7".to_string(), "rejected".to_string());

        for (code, expected_status) in [(0, "bad"), (7, "rejected")] {
            let record = runner.record(
                command.clone(),
                context(),
                Utc::now(),
                Instant::now(),
                CommandOutcome {
                    stdout: CapturedStream::default(),
                    stderr: CapturedStream::default(),
                    timed_out: false,
                    exit_code: Some(code),
                    spawn_error: None,
                    stdin_error: Some("broken pipe".to_string()),
                },
            );
            let output = record.output.unwrap();
            assert_eq!(output.status, expected_status);
            assert_eq!(output.fields["exit_code"], code);
            assert_eq!(output.fields["success"], false);
            assert_eq!(output.fields["stdin_error"], "broken pipe");
        }
    }

    #[tokio::test]
    async fn command_runner_allows_exact_configured_program() {
        let _guard = command_test_lock().await;
        let dir = tempfile::tempdir().unwrap();
        let program = helper_program(dir.path(), "success");
        let runner = CommandActionRunner::new(dir.path(), Vec::new())
            .with_allowed_cmds(Some(vec![program.to_string_lossy().into_owned()]));

        let output = command_output(
            runner
                .run(action(program, helper_args()), context())
                .await
                .unwrap(),
        );

        assert_eq!(output.status, "ok");
        assert_eq!(output.fields["success"], true);
    }

    #[tokio::test]
    async fn command_runner_denies_unlisted_program_before_spawn() {
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("missing-program");
        for allowed in [Vec::new(), vec!["other-program".to_string()]] {
            let runner =
                CommandActionRunner::new(dir.path(), Vec::new()).with_allowed_cmds(Some(allowed));
            let error = runner
                .run(action(program.clone(), Vec::new()), context())
                .await
                .unwrap_err();

            assert!(matches!(error, WorkflowError::InvalidAction(_)));
            assert!(error.to_string().contains("allowed_cmds"));
            assert!(error.to_string().contains("missing-program"));
        }
    }

    #[tokio::test]
    async fn command_runner_does_not_normalize_or_pattern_match_programs() {
        let runner = CommandActionRunner::new(".", Vec::new())
            .with_allowed_cmds(Some(vec!["git".to_string(), "tool*".to_string()]));

        for program in ["Git", "/usr/bin/git", "./git", " git", "git ", "tool-name"] {
            let error = runner
                .run(action(PathBuf::from(program), Vec::new()), context())
                .await
                .unwrap_err();

            assert!(matches!(error, WorkflowError::InvalidAction(_)));
        }
    }

    #[tokio::test]
    async fn command_runner_uses_sanitized_environment() {
        let _guard = command_test_lock().await;
        let dir = tempfile::tempdir().unwrap();
        let program = helper_program(dir.path(), "env");
        let runner = CommandActionRunner::new(dir.path(), Vec::new());

        let output = command_output(
            runner
                .run(action(program, helper_args()), context())
                .await
                .unwrap(),
        );

        assert_eq!(output.status, "ok");
        assert!(
            output.fields["stdout"]
                .as_str()
                .unwrap()
                .contains("HOME=missing")
        );
        assert!(
            output.fields["stdout"]
                .as_str()
                .unwrap()
                .contains("CARGO=missing")
        );
    }

    #[tokio::test]
    async fn command_runner_forwards_only_configured_environment_variables() {
        let temp_dir = tempfile::tempdir().unwrap();
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "command::tests::command_runner_environment_allow_list_probe",
                "--ignored",
                "--nocapture",
            ])
            .env_clear()
            .envs(EXPECTED_COMMAND_ENV_ALLOW_LIST.map(|name| (name, "test-marker")))
            .env("CARGO", "test-marker")
            .env(UNAPPROVED_COMMAND_ENV, "test-marker")
            .env("TEMP", temp_dir.path())
            .env("TMP", temp_dir.path())
            .output()
            .await
            .unwrap();

        assert!(
            output.status.success(),
            "environment allow-list probe failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[tokio::test]
    #[ignore]
    async fn command_runner_environment_allow_list_probe() {
        let _guard = command_test_lock().await;
        let dir = tempfile::tempdir().unwrap();
        let program = helper_program(dir.path(), "environment_allow_list");
        let runner = CommandActionRunner::new(
            dir.path(),
            EXPECTED_COMMAND_ENV_ALLOW_LIST.map(str::to_string).to_vec(),
        );

        let output = command_output(
            runner
                .run(action(program, helper_args()), context())
                .await
                .unwrap(),
        );
        let stdout = output.fields["stdout"].as_str().unwrap();

        assert_eq!(output.status, "ok");
        for name in EXPECTED_COMMAND_ENV_ALLOW_LIST {
            assert!(
                stdout.contains(&format!("{name}=set")),
                "{name} was not forwarded: {stdout}"
            );
        }

        for name in ["CARGO", UNAPPROVED_COMMAND_ENV] {
            assert!(
                stdout.contains(&format!("{name}=missing")),
                "{name} was unexpectedly forwarded: {stdout}"
            );
        }
    }

    #[tokio::test]
    async fn command_runner_preserves_system_root_for_child_runtime_initialization() {
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "command::tests::command_runner_system_root_probe",
                "--ignored",
                "--nocapture",
            ])
            .env("SystemRoot", r"C:\Windows")
            .output()
            .await
            .unwrap();

        assert!(
            output.status.success(),
            "SystemRoot probe failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[tokio::test]
    #[ignore]
    async fn command_runner_system_root_probe() {
        let _guard = command_test_lock().await;
        let dir = tempfile::tempdir().unwrap();
        let program = helper_program(dir.path(), "system_root");
        let runner = CommandActionRunner::new(dir.path(), vec!["SystemRoot".to_string()]);

        let output = command_output(
            runner
                .run(action(program, helper_args()), context())
                .await
                .unwrap(),
        );

        assert_eq!(output.status, "ok");
        assert!(
            output.fields["stdout"]
                .as_str()
                .unwrap()
                .contains("SystemRoot=set"),
            "fields: {}",
            output.fields
        );
    }

    #[tokio::test]
    async fn command_runner_does_not_persist_cwd_or_duplicate_raw_streams() {
        let _guard = command_test_lock().await;
        let dir = tempfile::tempdir().unwrap();
        let program = helper_program(dir.path(), "success");
        let runner = CommandActionRunner::new(dir.path(), Vec::new());

        let record = command_record(
            runner
                .run(action(program, helper_args()), context())
                .await
                .unwrap(),
        );
        let output = record.output.unwrap();

        assert_eq!(record.input.context, Value::Null);
        assert_eq!(output.raw, Value::Null);
        assert!(
            output.fields["stdout"]
                .as_str()
                .unwrap()
                .contains("helper stdout")
        );
    }

    #[tokio::test]
    async fn command_runner_records_failure_output() {
        let _guard = command_test_lock().await;
        let dir = tempfile::tempdir().unwrap();
        let program = helper_program(dir.path(), "failure");
        let runner = CommandActionRunner::new(dir.path(), Vec::new());

        let output = command_output(
            runner
                .run(action(program, helper_args()), context())
                .await
                .unwrap(),
        );

        assert_eq!(output.status, "bad");
        assert_eq!(output.fields["success"], false);
        assert_eq!(output.fields["exit_code"], 7);
        assert!(
            output.fields["stdout"]
                .as_str()
                .unwrap()
                .contains("failure stdout")
        );
        assert!(
            output.fields["stderr"]
                .as_str()
                .unwrap()
                .contains("failure stderr")
        );
        assert!(output.body.contains("failure stderr"));
    }

    #[tokio::test]
    async fn command_runner_records_spawn_error() {
        let dir = tempfile::tempdir().unwrap();
        let runner = CommandActionRunner::new(dir.path(), Vec::new());

        let output = command_output(
            runner
                .run(
                    action(dir.path().join("missing-command"), Vec::new()),
                    context(),
                )
                .await
                .unwrap(),
        );

        assert_eq!(output.status, "bad");
        assert_eq!(output.fields["success"], false);
        assert_eq!(output.fields["exit_code"], Value::Null);
        let spawn_error = output.fields["spawn_error"].as_str().unwrap();
        assert!(!spawn_error.is_empty());
        assert_eq!(output.body, *spawn_error);
    }

    #[tokio::test]
    async fn command_runner_kills_timed_out_child() {
        let _guard = command_test_lock().await;
        let dir = tempfile::tempdir().unwrap();
        let program = helper_program(dir.path(), "slow");
        let runner = CommandActionRunner::new(dir.path(), Vec::new());
        let mut action = action(program, helper_args());
        action.stdin = Some("x".repeat(MAX_COMMAND_STDIN_BYTES));
        action.timeout_ms = Some(50);

        let output = command_output(runner.run(action, context()).await.unwrap());

        assert_eq!(output.status, "bad");
        assert_eq!(output.fields["success"], false);
        assert_eq!(output.fields["timed_out"], true);
    }
    #[tokio::test]
    async fn command_runner_default_timeout_status_is_failed() {
        let _guard = command_test_lock().await;
        let dir = tempfile::tempdir().unwrap();
        let program = helper_program(dir.path(), "slow");
        let runner = CommandActionRunner::new(dir.path(), Vec::new());
        let mut command = action(program, helper_args());
        command.status_map.clear();
        command.timeout_ms = Some(50);

        let output = command_output(runner.run(command, context()).await.unwrap());
        assert_eq!(output.status, "failed");
        assert_eq!(output.fields["success"], false);
        assert_eq!(output.fields["timed_out"], true);
        assert_eq!(output.fields["stdout_incomplete"], true);
        assert_eq!(output.fields["stderr_incomplete"], true);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn command_runner_times_out_after_parent_exit_and_kills_descendant() {
        let _guard = command_test_lock().await;
        let dir = tempfile::tempdir().unwrap();
        let program = helper_program(dir.path(), "inherited_pipe");
        let runner = CommandActionRunner::new(dir.path(), Vec::new());

        for iteration in 0..3 {
            let marker = dir.path().join(format!("survived-{iteration}"));
            let mut args = helper_args();
            args.push(marker.to_string_lossy().into_owned());
            let mut command = action(program.clone(), args);
            command.timeout_ms = Some(200);
            let output = command_output(
                time::timeout(Duration::from_secs(2), runner.run(command, context()))
                    .await
                    .expect("runner must return within a bounded time")
                    .unwrap(),
            );

            assert_eq!(output.status, "bad");
            assert_eq!(output.fields["timed_out"], true);
            assert_eq!(output.fields["success"], false);
            time::sleep(Duration::from_millis(400)).await;
            assert!(!marker.exists(), "descendant survived group termination");
        }
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn command_runner_abort_kills_descendant() {
        let _guard = command_test_lock().await;
        let dir = tempfile::tempdir().unwrap();
        let program = helper_program(dir.path(), "abort_parent");
        let marker = dir.path().join("survived");
        let mut args = helper_args();
        args.push(marker.to_string_lossy().into_owned());
        let runner = CommandActionRunner::new(dir.path(), Vec::new());
        let task = tokio::spawn(async move { runner.run(action(program, args), context()).await });
        let ready = marker.with_extension("ready");
        time::timeout(Duration::from_secs(2), async {
            while !ready.exists() {
                time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        task.abort();
        time::timeout(Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap_err();
        time::sleep(Duration::from_millis(450)).await;
        assert!(!marker.exists(), "descendant survived cancellation");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn command_runner_retains_timeout_diagnostics() {
        let _guard = command_test_lock().await;
        let dir = tempfile::tempdir().unwrap();
        let runner = CommandActionRunner::new(dir.path(), Vec::new());
        let mut command = action(
            PathBuf::from("/bin/sh"),
            vec![
                "-c".to_string(),
                "printf '%s\\n' 'parent diagnostic' >&2; exec /bin/sleep 5".to_string(),
            ],
        );
        command.timeout_ms = Some(200);
        command.status_map.insert("_".into(), "success".into());
        let output = command_output(runner.run(command, context()).await.unwrap());
        assert_eq!(output.status, "success");
        assert_eq!(output.fields["success"], false);
        assert_eq!(output.fields["timed_out"], true);
        assert!(
            output.fields["stderr"]
                .as_str()
                .unwrap()
                .contains("parent diagnostic")
        );
        assert!(output.body.contains("parent diagnostic"));
        assert_eq!(output.fields["stderr_incomplete"], true);
        assert_eq!(output.fields["stdout_incomplete"], true);
    }

    #[tokio::test]
    async fn command_runner_times_out_while_draining_oversized_output() {
        let _guard = command_test_lock().await;
        let dir = tempfile::tempdir().unwrap();
        let program = helper_program(dir.path(), "continuous_output");
        let runner = CommandActionRunner::with_capture_limit(dir.path(), Vec::new(), 8);
        let mut command = action(program, helper_args());
        command.timeout_ms = Some(100);

        let output = command_output(
            time::timeout(Duration::from_secs(2), runner.run(command, context()))
                .await
                .expect("continuous output must not extend deadline")
                .unwrap(),
        );

        assert_eq!(output.status, "bad");
        assert_eq!(output.fields["success"], false);
        assert_eq!(output.fields["timed_out"], true);
    }

    #[tokio::test]
    async fn command_runner_marks_truncated_streams() {
        let _guard = command_test_lock().await;
        let dir = tempfile::tempdir().unwrap();
        let stdout_program = helper_program(dir.path(), "large_stdout");
        let runner = CommandActionRunner::with_capture_limit(dir.path(), Vec::new(), 8);

        let stdout_output = command_output(
            runner
                .run(action(stdout_program, helper_args()), context())
                .await
                .unwrap(),
        );

        assert_eq!(stdout_output.status, "ok");
        assert_eq!(stdout_output.fields["stdout"].as_str().unwrap().len(), 8);
        assert_eq!(stdout_output.fields["stdout_truncated"], true);
        assert_eq!(stdout_output.fields["stderr_truncated"], false);

        let stderr_program = helper_program(dir.path(), "large_stderr");
        let stderr_runner = CommandActionRunner::with_capture_limit(dir.path(), Vec::new(), 512);
        let stderr_output = command_output(
            stderr_runner
                .run(action(stderr_program, helper_args()), context())
                .await
                .unwrap(),
        );

        assert_eq!(stderr_output.status, "ok");
        assert_eq!(stderr_output.fields["stderr"].as_str().unwrap().len(), 512);
        assert_eq!(stderr_output.fields["stderr_truncated"], true);
        assert_eq!(stderr_output.fields["stdout_truncated"], false);
    }

    #[tokio::test]
    async fn command_runner_uses_configured_working_directory() {
        let _guard = command_test_lock().await;
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("cwd");
        fs::create_dir(&cwd).unwrap();
        let program = helper_program(dir.path(), "cwd");
        let runner = CommandActionRunner::new(&cwd, Vec::new());

        let output = command_output(
            runner
                .run(action(program, helper_args()), context())
                .await
                .unwrap(),
        );

        assert_eq!(output.status, "ok", "fields: {}", output.fields);
        assert!(
            output.fields["stdout"]
                .as_str()
                .unwrap()
                .contains(&format!("{}\n", cwd.display()))
        );
    }

    #[test]
    #[ignore]
    fn command_test_helper() {
        let mode = std::env::args()
            .next()
            .and_then(|path| {
                PathBuf::from(path)
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
            })
            .and_then(|name| {
                name.strip_prefix("cowboy-command-helper-").map(|mode| {
                    mode.strip_suffix(std::env::consts::EXE_SUFFIX)
                        .unwrap_or(mode)
                        .to_string()
                })
            })
            .expect("helper mode is encoded in argv[0]");

        match mode.as_str() {
            "success" => {
                println!("helper stdout");
            }
            "stdin" => {
                use std::io::{Read, Write};

                let mut stdout = std::io::stdout().lock();
                stdout
                    .write_all(&vec![b'x'; CAPTURE_LIMIT_BYTES + 1])
                    .unwrap();
                stdout.flush().unwrap();
                let mut input = String::new();
                std::io::stdin().read_to_string(&mut input).unwrap();
                assert_eq!(input, "é".repeat(MAX_COMMAND_STDIN_BYTES / 2));
            }
            "failure" => {
                println!("failure stdout");
                eprintln!("failure stderr");
                std::process::exit(7);
            }
            "slow" => {
                std::thread::sleep(Duration::from_secs(5));
                println!("too late");
            }

            #[cfg(unix)]
            "inherited_pipe" => {
                let marker = PathBuf::from(std::env::args().next_back().unwrap());
                if std::env::var_os("COWBOY_DESCENDANT").is_some() {
                    std::thread::sleep(Duration::from_millis(400));
                    fs::write(marker, "survived").unwrap();
                } else {
                    // Deliberately leave the child unreaped to exercise parent-exit cleanup.
                    #[allow(clippy::zombie_processes)]
                    let child = std::process::Command::new(std::env::current_exe().unwrap())
                        .args(helper_args())
                        .arg(marker)
                        .env("COWBOY_DESCENDANT", "1")
                        .spawn()
                        .unwrap();
                    // The descendant must already exist before the parent exits.
                    assert!(child.id() > 0);
                    eprintln!("parent diagnostic");
                }
            }
            #[cfg(unix)]
            "abort_parent" => {
                let marker = PathBuf::from(std::env::args().next_back().unwrap());
                if std::env::var_os("COWBOY_DESCENDANT").is_some() {
                    fs::write(marker.with_extension("ready"), "ready").unwrap();
                    std::thread::sleep(Duration::from_millis(400));
                    fs::write(marker, "survived").unwrap();
                } else {
                    #[allow(clippy::zombie_processes)]
                    let _child = std::process::Command::new(std::env::current_exe().unwrap())
                        .args(helper_args())
                        .arg(marker)
                        .env("COWBOY_DESCENDANT", "1")
                        .spawn()
                        .unwrap();
                    std::thread::sleep(Duration::from_secs(5));
                }
            }
            "continuous_output" => {
                use std::io::Write;

                loop {
                    std::io::stdout().write_all(&[b'x'; 8192]).unwrap();
                }
            }
            "large_stdout" => {
                println!("abcdefghijklmnopqrstuvwxyz");
            }
            "large_stderr" => {
                eprintln!("{}", "x".repeat(1024));
            }
            "env" => {
                let home = if std::env::var_os("HOME").is_some() {
                    "set"
                } else {
                    "missing"
                };
                let cargo = if std::env::var_os("CARGO").is_some() {
                    "set"
                } else {
                    "missing"
                };
                println!("HOME={home}");
                println!("CARGO={cargo}");
            }
            "environment_allow_list" => {
                for name in EXPECTED_COMMAND_ENV_ALLOW_LIST {
                    let state = if std::env::var_os(name).is_some() {
                        "set"
                    } else {
                        "missing"
                    };
                    println!("{name}={state}");
                }

                for name in ["CARGO", UNAPPROVED_COMMAND_ENV] {
                    let state = if std::env::var_os(name).is_some() {
                        "set"
                    } else {
                        "missing"
                    };
                    println!("{name}={state}");
                }
            }
            "system_root" => {
                let system_root = if std::env::var_os("SystemRoot").is_some() {
                    "set"
                } else {
                    "missing"
                };
                println!("SystemRoot={system_root}");
            }
            "cwd" => {
                println!("{}", std::env::current_dir().unwrap().display());
            }
            other => panic!("unknown helper mode {other}"),
        }
    }
}

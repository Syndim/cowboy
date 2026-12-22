#![cfg(unix)]

use cowboy_agent_claude::ClaudeCodeBackendConnector;
use cowboy_agent_client::{
    AgentAccess, AgentLaunchSpec, AgentWatchdogOptions, BackendRegistry, Client, Event, ModelInfo,
    PromptContent, PromptTurnCancellation, StopReason,
};
use serde_json::Value;
use std::{fs, path::Path, sync::Arc, time::Duration};

fn registry() -> BackendRegistry {
    BackendRegistry::new(vec![Arc::new(ClaudeCodeBackendConnector)])
}

fn spec(command: &str, args: Vec<String>) -> AgentLaunchSpec {
    AgentLaunchSpec {
        agent: "claude".into(),
        backend: "claude-code".into(),
        command: command.into(),
        args,
        allowed_env: vec![],
        access: AgentAccess::Default,
        watchdog: AgentWatchdogOptions {
            response_timeout_seconds: 3,
            cancel_timeout_seconds: 3,
            recovery_operation_timeout_seconds: 3,
        },
        startup_readiness: None,
        model: None,
    }
}

fn fake_spec(log: &Path, mode: &str) -> AgentLaunchSpec {
    fs::create_dir(log).unwrap();
    fs::write(log.join("mode"), format!("{mode}\n")).unwrap();
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/protocol.sh");
    let executable = log.join("claude");
    // Run an existing executable so parallel tests cannot inherit an open
    // write handle to the script while another test launches it.
    std::os::unix::fs::symlink(script, &executable).unwrap();
    spec(executable.to_str().unwrap(), vec![])
}

fn read_log(log: &Path, name: &str) -> String {
    fs::read_to_string(log.join(name)).unwrap()
}

fn arg_value<'a>(args: &'a [&str], flag: &str) -> Option<&'a str> {
    for (index, arg) in args.iter().enumerate() {
        if *arg == flag {
            return args.get(index + 1).copied();
        }
        if let Some((name, value)) = arg.split_once('=')
            && name == flag
        {
            return Some(value);
        }
    }
    None
}

fn messages(log: &Path) -> Vec<Value> {
    read_log(log, "input")
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn assert_request(message: &Value, id: &str) {
    assert_eq!(message["type"], "control_request");
    assert_eq!(message["request_id"], id);
    assert_eq!(message["request"]["subtype"], id);
}

fn assert_user(message: &Value, text: &str) {
    assert_eq!(message["type"], "user");
    assert_eq!(message["message"]["role"], "user");
    let content = &message["message"]["content"];
    if let Some(blocks) = content.as_array() {
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0]["type"], "text");
        assert_eq!(blocks[0]["text"], text);
    } else {
        assert_eq!(content, text);
    }
}

fn message_text(events: &[Event]) -> String {
    events
        .iter()
        .filter_map(|event| match event {
            Event::MessageChunk { content } => Some(content["text"].as_str().unwrap()),
            _ => None,
        })
        .collect()
}

async fn prompt(
    client: &mut dyn Client,
    session: &str,
    text: &str,
    events: &mut Vec<Event>,
) -> StopReason {
    client
        .prompt(
            session,
            vec![PromptContent::text(text)],
            PromptTurnCancellation::disabled(),
            &mut |event| events.push(event),
        )
        .await
        .unwrap()
}

#[tokio::test]
async fn sessions_stream_deny_tools_and_resume_without_replay() {
    tokio::time::timeout(Duration::from_secs(20), async {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project with spaces");
        fs::create_dir(&project).unwrap();
        let cwd = project.to_str().unwrap();
        let new_log = dir.path().join("new");
        let mut launch = fake_spec(&new_log, "new");
        launch.model = Some(ModelInfo::with_id("requested-model"));
        let connection = registry().connect(&launch).await.unwrap();
        let mut client = connection.client;
        assert!(client.supports_load_session());
        let session = client
            .new_session(cwd, &[], connection.model.as_ref())
            .await
            .unwrap();
        assert!(client.is_connected());
        assert_eq!(client.session_id(), Some(session.as_str()));

        let mut events = Vec::new();
        let stop = prompt(client.as_mut(), &session, "Read example.txt", &mut events).await;
        assert!(matches!(stop, StopReason::EndTurn));
        // The final assistant record repeats the streamed text; it must not be emitted twice.
        assert_eq!(message_text(&events), "Hello");
        let tools: Vec<_> = events
            .iter()
            .filter(|event| matches!(event, Event::ToolCall { .. } | Event::ToolCallUpdate { .. }))
            .collect();
        let [
            Event::ToolCall { tool_call_id, .. },
            Event::ToolCallUpdate {
                tool_call_id: updated,
                status,
                ..
            },
        ] = tools.as_slice()
        else {
            panic!("unexpected tool events: {tools:?}");
        };
        assert_eq!(tool_call_id, "toolu_read");
        assert_eq!(updated, tool_call_id);
        assert_eq!(status, "failed");
        assert_eq!(
            client.session_descriptor().unwrap().model.as_deref(),
            Some("reported-model")
        );
        client.close().await.unwrap();
        assert!(!client.is_connected());

        let args = read_log(&new_log, "args");
        let args: Vec<_> = args.lines().collect();
        assert!(args.contains(&"--safe-mode"));
        assert_eq!(arg_value(&args, "--model"), Some("requested-model"));
        assert_eq!(arg_value(&args, "--session-id"), Some(session.as_str()));
        assert_eq!(arg_value(&args, "--resume"), None);
        let uuid_parts: Vec<_> = session.split('-').collect();
        assert_eq!(
            uuid_parts.iter().map(|part| part.len()).collect::<Vec<_>>(),
            [8, 4, 4, 4, 12]
        );
        assert!(
            uuid_parts
                .iter()
                .all(|part| part.bytes().all(|byte| byte.is_ascii_hexdigit()))
        );
        assert_eq!(
            read_log(&new_log, "cwd").trim_end(),
            project.canonicalize().unwrap().to_str().unwrap()
        );
        let input = messages(&new_log);
        assert_eq!(input.len(), 3, "unexpected new-session input: {input:?}");
        assert_request(&input[0], "initialize");
        assert_user(&input[1], "Read example.txt");
        assert_eq!(input[2]["type"], "control_response");
        assert_eq!(input[2]["response"]["request_id"], "permission-1");
        assert_eq!(input[2]["response"]["subtype"], "success");
        assert_eq!(input[2]["response"]["response"]["behavior"], "deny");

        let resume_log = dir.path().join("resume");
        let mut launch = fake_spec(&resume_log, "resume");
        launch.model = Some(ModelInfo::with_id("requested-model"));
        let mut resumed = registry().connect(&launch).await.unwrap().client;
        let history = resumed.load_session(&session, cwd, &[]).await.unwrap();
        assert!(history.is_empty(), "native resume does not replay history");
        assert_eq!(resumed.session_id(), Some(session.as_str()));
        let mut events = Vec::new();
        let stop = prompt(resumed.as_mut(), &session, "Continue", &mut events).await;
        assert!(matches!(stop, StopReason::EndTurn));
        assert_eq!(message_text(&events), "Resumed");
        resumed.close().await.unwrap();
        assert!(!resumed.is_connected());

        let args = read_log(&resume_log, "args");
        let args: Vec<_> = args.lines().collect();
        assert!(args.contains(&format!("--resume={session}").as_str()));
        assert_eq!(arg_value(&args, "--session-id"), None);
        assert_eq!(arg_value(&args, "--model"), Some("requested-model"));
        let input = messages(&resume_log);
        assert_eq!(input.len(), 2, "unexpected resume input: {input:?}");
        assert_request(&input[0], "initialize");
        assert_user(&input[1], "Continue");
    })
    .await
    .expect("session contract test timed out");
}

#[tokio::test]
async fn cancellation_interrupts_and_settles_before_next_prompt() {
    tokio::time::timeout(Duration::from_secs(20), async {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("cancel");
        let mut client = registry()
            .connect(&fake_spec(&log, "cancel"))
            .await
            .unwrap()
            .client;
        let session = client
            .new_session(dir.path().to_str().unwrap(), &[], None)
            .await
            .unwrap();
        let (cancel, cancelled) = tokio::sync::oneshot::channel();
        let mut cancel = Some(cancel);
        let stop = client
            .prompt(
                &session,
                vec![PromptContent::text("Cancel this turn")],
                PromptTurnCancellation::from_future(async { cancelled.await.unwrap() }),
                &mut |event| {
                    if matches!(event, Event::MessageChunk { content } if content["text"] == "Started")
                        && let Some(cancel) = cancel.take()
                    {
                        cancel.send(()).unwrap();
                    }
                },
            )
            .await
            .unwrap();
        assert!(matches!(stop, StopReason::Cancelled));
        let mut events = Vec::new();
        let stop = prompt(client.as_mut(), &session, "Try again", &mut events).await;
        assert!(matches!(stop, StopReason::EndTurn));
        assert_eq!(message_text(&events), "Recovered");
        client.close().await.unwrap();
        assert!(!client.is_connected());

        let input = messages(&log);
        assert_eq!(input.len(), 4, "unexpected cancellation input: {input:?}");
        assert_request(&input[0], "initialize");
        assert_user(&input[1], "Cancel this turn");
        assert_request(&input[2], "interrupt");
        assert_user(&input[3], "Try again");
    })
    .await
    .expect("cancellation contract test timed out");
}

#[tokio::test]
async fn failed_result_does_not_expose_provider_payload() {
    tokio::time::timeout(Duration::from_secs(15), async {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("error");
        let mut client = registry()
            .connect(&fake_spec(&log, "error"))
            .await
            .unwrap()
            .client;
        let session = client
            .new_session(dir.path().to_str().unwrap(), &[], None)
            .await
            .unwrap();
        let error = client
            .prompt(
                &session,
                vec![PromptContent::text("Fail this turn")],
                PromptTurnCancellation::disabled(),
                &mut |_| {},
            )
            .await
            .unwrap_err();
        let diagnostic = format!("{error:#}");
        assert!(diagnostic.to_lowercase().contains("failed"), "{diagnostic}");
        assert!(!diagnostic.contains("test-secret-do-not-expose"));
        client.close().await.unwrap();
        assert!(!client.is_connected());
    })
    .await
    .expect("error contract test timed out");
}

#[tokio::test]
async fn response_watchdog_disconnects_and_reaps_process() {
    tokio::time::timeout(Duration::from_secs(15), async {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("hang");
        let mut launch = fake_spec(&log, "hang");
        launch.watchdog.response_timeout_seconds = 1;
        let mut client = registry().connect(&launch).await.unwrap().client;
        let session = client
            .new_session(dir.path().to_str().unwrap(), &[], None)
            .await
            .unwrap();
        let error = client
            .prompt(
                &session,
                vec![PromptContent::text("Never finishes")],
                PromptTurnCancellation::disabled(),
                &mut |_| {},
            )
            .await
            .unwrap_err();
        let diagnostic = format!("{error:#}");
        assert!(
            diagnostic.to_lowercase().contains("timed out"),
            "{diagnostic}"
        );
        assert!(!client.is_connected());
        let pid = read_log(&log, "pid").trim().parse::<u32>().unwrap();
        assert!(
            !std::process::Command::new("/bin/sh")
                .args([
                    "-c",
                    "kill -0 \"$1\" 2>/dev/null",
                    "check-child",
                    &pid.to_string()
                ])
                .status()
                .unwrap()
                .success(),
            "watchdog left the fake Claude process alive"
        );
        client.close().await.unwrap();
    })
    .await
    .expect("response watchdog contract test timed out");
}

/// Opt in with `cargo test -p cowboy-agent-claude --test protocol real_claude_smoke -- --ignored`.
/// Requires a Claude Code CLI (`claude` on PATH) with native stream-json support,
/// network access, a billed ANTHROPIC_API_KEY, and CLAUDE_CONFIG_DIR pointing to
/// an empty, writable absolute directory. The test makes two billable turns.
#[tokio::test]
#[ignore = "requires Claude Code, network access, a billed API key, and isolated Claude config"]
async fn real_claude_smoke() {
    assert!(std::env::var_os("ANTHROPIC_API_KEY").is_some_and(|key| !key.is_empty()));
    let config = std::path::PathBuf::from(
        std::env::var_os("CLAUDE_CONFIG_DIR").expect("set CLAUDE_CONFIG_DIR to an empty directory"),
    );
    assert!(config.is_absolute() && config.is_dir());
    assert!(fs::read_dir(&config).unwrap().next().is_none());
    let project = tempfile::tempdir().unwrap();
    let cwd = project.path().to_str().unwrap();
    let mut launch = spec("claude", vec![]);
    launch.allowed_env = [
        "PATH",
        "HOME",
        "TMPDIR",
        "ANTHROPIC_API_KEY",
        "CLAUDE_CONFIG_DIR",
    ]
    .map(str::to_owned)
    .to_vec();
    launch.watchdog.response_timeout_seconds = 120;
    launch.watchdog.recovery_operation_timeout_seconds = 120;

    tokio::time::timeout(Duration::from_secs(300), async {
        let mut client = registry().connect(&launch).await.unwrap().client;
        let session = client.new_session(cwd, &[], None).await.unwrap();
        let mut events = Vec::new();
        let stop = prompt(
            client.as_mut(),
            &session,
            "Remember the word bluebird for this conversation. Reply with just that word, without using tools.",
            &mut events,
        ).await;
        assert!(matches!(stop, StopReason::EndTurn));
        assert!(message_text(&events).to_lowercase().contains("bluebird"));
        client.close().await.unwrap();

        let mut resumed = registry().connect(&launch).await.unwrap().client;
        assert!(resumed.load_session(&session, cwd, &[]).await.unwrap().is_empty());
        events.clear();
        let stop = prompt(
            resumed.as_mut(),
            &session,
            "Reply with just the word I asked you to remember, without using tools.",
            &mut events,
        ).await;
        assert!(matches!(stop, StopReason::EndTurn));
        assert!(message_text(&events).to_lowercase().contains("bluebird"));
        resumed.close().await.unwrap();
    })
    .await
    .expect("live Claude smoke test timed out");
}

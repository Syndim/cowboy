use std::sync::Arc;

use cowboy_workflow_core::{StepAction, WorkflowSourceSnapshot};
use mlua::{Function, Table, Value};
use parking_lot::Mutex;

use crate::api::ImportMode;
use crate::convert::{action_from_value, json_to_lua, json_to_lua_preserving_null};
use crate::imports::normalize_relative_path;
use crate::loader::setup_lua;
use crate::{Error, Result};

/// Result of running one Lua step function.
#[derive(Debug, Clone, PartialEq)]
pub struct RunStepResult {
    /// Declarative action returned by `step.run(ctx)`.
    pub action: StepAction,
}

/// Execute one step's `run(ctx)` function from a snapshotted workflow source.
pub fn run_step(
    bundle: &WorkflowSourceSnapshot,
    step_id: &str,
    ctx: serde_json::Value,
) -> Result<RunStepResult> {
    let lua = setup_lua(ImportMode::Snapshot {
        sources: Arc::new(Mutex::new(bundle.files.clone())),
    })?;
    let entry = normalize_relative_path(&bundle.entry)?;
    let source = bundle
        .files
        .get(&entry)
        .ok_or_else(|| Error::MissingEntry(entry.clone()))?;
    lua.load(source).set_name(&entry).eval::<Value>()?;
    let steps: Table = lua.globals().get("__cowboy_steps")?;
    let step: Table = steps.get(step_id)?;
    let run: Function = step.get("run")?;
    let lua_ctx = json_to_lua(&lua, &ctx)?;
    if let (Value::Table(ctx_table), Some(fields)) = (&lua_ctx, ctx.pointer("/prev/fields")) {
        let prev: Table = ctx_table.get("prev")?;
        prev.set("fields", json_to_lua_preserving_null(&lua, fields, 0)?)?;
    }

    let ctx = lua_ctx;
    let value = run.call::<Value>(ctx)?;
    Ok(RunStepResult {
        action: action_from_value(value)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use cowboy_workflow_core::{Choice, default_command_status_map};
    use std::collections::BTreeMap;

    fn snapshot(source: &str) -> WorkflowSourceSnapshot {
        WorkflowSourceSnapshot {
            root: None,
            entry: "main.lua".into(),
            files: BTreeMap::from([("main.lua".into(), source.into())]),
        }
    }

    #[test]
    fn converts_agent_action() {
        let source = snapshot(
            r#"
            local role = role("developer", "implement things")
            local step = step("implement", { role = role })
            step.run = function(ctx)
              return action.agent {
                role = role,
                prompt = "Implement " .. ctx.request,
                output = { status = { "success", "failed" }, fields = { summary = "string" } }
              }
            end
            return workflow("wf", step)
            "#,
        );
        let result = run_step(
            &source,
            "implement",
            serde_json::json!({"request": "feature"}),
        )
        .unwrap();
        let StepAction::Agent(action) = result.action else {
            panic!("expected agent action")
        };
        assert_eq!(action.role, "developer");
        assert_eq!(action.prompt, "Implement feature");
        assert_eq!(action.task, None);
        assert_eq!(action.output.unwrap().statuses, vec!["success", "failed"]);
    }

    #[test]
    fn converts_structured_agent_task_contract() {
        let source = snapshot(
            r#"
            local role = role("developer", "implement things")
            local step = step("implement", { role = role })
            step.run = function(ctx)
              return action.agent {
                role = role,
                prompt = "Fix only the retry",
                task = {
                  key = "implementation",
                  instructions = "Implement the approved plan.",
                  recovery_context = "Plan doc: docs/plans/retry.md",
                },
              }
            end
            return workflow("wf", step)
            "#,
        );
        let result = run_step(&source, "implement", serde_json::json!({})).unwrap();
        let StepAction::Agent(action) = result.action else {
            panic!("expected agent action")
        };
        let task = action.task.unwrap();
        assert_eq!(task.key, "implementation");
        assert_eq!(task.instructions, "Implement the approved plan.");
        assert_eq!(task.recovery_context, "Plan doc: docs/plans/retry.md");
    }

    #[test]
    fn legacy_agent_prompt_remains_supported() {
        let source = snapshot(
            r#"
            local role = role("developer", "implement things")
            local step = step("implement", { role = role })
            step.run = function(ctx)
              return action.agent { role = role, prompt = "Legacy full prompt" }
            end
            return workflow("wf", step)
            "#,
        );
        let result = run_step(&source, "implement", serde_json::json!({})).unwrap();
        let StepAction::Agent(action) = result.action else {
            panic!("expected agent action")
        };
        assert_eq!(action.prompt, "Legacy full prompt");
        assert!(action.task.is_none());
    }

    #[test]
    fn rejects_blank_structured_agent_task_key() {
        let source = snapshot(
            r#"
            local role = role("developer", "implement things")
            local step = step("implement", { role = role })
            step.run = function(ctx)
              return action.agent {
                role = role,
                prompt = "turn",
                task = { key = " ", instructions = "task" },
              }
            end
            return workflow("wf", step)
            "#,
        );
        let err = run_step(&source, "implement", serde_json::json!({})).unwrap_err();
        assert!(err.to_string().contains("task.key"));
        assert!(err.to_string().contains("non-empty"));
    }

    #[test]
    fn agent_action_rejects_blank_structured_task_key() {
        rejects_blank_structured_agent_task_key();
    }

    #[test]
    fn agent_action_legacy_prompt_remains_supported() {
        legacy_agent_prompt_remains_supported();
    }

    #[test]
    fn converts_wait_for_input_action() {
        let source = snapshot(
            r#"
            local step = step("approve")
            step.run = function(ctx)
              return action.wait_for_input { id = "approval", message = "Approve?", choices = { yes = "Approve the release", no = "Reject the release" }, status = "accepted", fields = { plan = "ship" } }
            end
            return workflow("wf", step)
            "#,
        );
        let result = run_step(&source, "approve", serde_json::json!({})).unwrap();
        let StepAction::WaitForInput(action) = result.action else {
            panic!("expected wait_for_input action")
        };
        assert_eq!(action.id, "approval");
        assert_eq!(
            action.choices,
            vec![
                Choice {
                    key: "no".to_string(),
                    description: "Reject the release".to_string(),
                },
                Choice {
                    key: "yes".to_string(),
                    description: "Approve the release".to_string(),
                },
            ]
        );
        assert_eq!(action.status, "accepted");
        assert_eq!(action.fields["plan"], "ship");
    }

    #[test]
    fn removed_ask_user_function_is_not_compatible() {
        let source = snapshot(
            r#"
            local step = step("approve")
            step.run = function(ctx)
              return action.ask_user { id = "approval", message = "Approve?" }
            end
            return workflow("wf", step)
            "#,
        );
        let err = run_step(&source, "approve", serde_json::json!({})).unwrap_err();
        assert!(
            err.to_string().contains("attempt to call a nil value"),
            "{err}"
        );
    }

    #[test]
    fn converter_rejects_removed_ask_user_action_kind() {
        let source = snapshot(
            r#"
            local step = step("approve")
            step.run = function(ctx)
              local pending = action.wait_for_input { id = "approval", message = "Approve?" }
              pending.action = "ask_user"
              return pending
            end
            return workflow("wf", step)
            "#,
        );
        let err = run_step(&source, "approve", serde_json::json!({})).unwrap_err();
        assert!(matches!(err, Error::UnknownAction(kind) if kind == "ask_user"));
    }

    #[test]
    fn workflow_action_converts_and_preserves_request() {
        let source = snapshot(
            r#"
            local step = step("delegate")
            step.run = function(ctx)
              return action.workflow {
                workflows = {
                  { id = "security", workflow = "review/security", request = "  Review this\nexactly  " },
                  { id = "style", workflow = "review/style", request = "" },
                },
              }
            end
            return workflow("wf", step)
            "#,
        );
        let result = run_step(&source, "delegate", serde_json::json!({})).unwrap();
        let StepAction::Workflow(action) = result.action else {
            panic!("expected workflow action")
        };
        assert_eq!(action.workflows.len(), 2);
        assert_eq!(action.workflows[0].id, "security");
        assert_eq!(action.workflows[0].workflow, "review/security");
        assert_eq!(action.workflows[0].request, "  Review this\nexactly  ");
        assert_eq!(action.workflows[1].id, "style");
        assert_eq!(action.workflows[1].workflow, "review/style");
        assert_eq!(action.workflows[1].request, "");
    }

    #[test]
    fn workflow_action_rejects_invalid_fields() {
        let cases = [
            ("missing workflows", "", "workflows"),
            ("empty workflows", "workflows = {}", "workflows"),
            ("non-table workflows", "workflows = 1", "workflows"),
            (
                "legacy shape",
                r#"workflow = "child", request = "x""#,
                "unknown field",
            ),
            (
                "old workflow alongside list",
                r#"workflows = {}, workflow = "child""#,
                "unknown field",
            ),
            (
                "old request alongside list",
                r#"workflows = {}, request = "x""#,
                "unknown field",
            ),
            (
                "top-level typo",
                "workflows = {}, concurency = 2",
                "unknown field",
            ),
            (
                "non-string top-level key",
                "workflows = {}, [1] = true",
                "field names",
            ),
            ("non-table entry", "workflows = {false}", "workflows[1]"),
            (
                "missing id",
                r#"workflows = {{workflow = "child", request = "x"}}"#,
                "id",
            ),
            (
                "blank id",
                r#"workflows = {{id = " \t", workflow = "child", request = "x"}}"#,
                "id",
            ),
            (
                "non-string id",
                r#"workflows = {{id = 1, workflow = "child", request = "x"}}"#,
                "id",
            ),
            (
                "missing workflow",
                r#"workflows = {{id = "a", request = "x"}}"#,
                "workflow",
            ),
            (
                "blank workflow",
                r#"workflows = {{id = "a", workflow = " \n", request = "x"}}"#,
                "workflow",
            ),
            (
                "non-string workflow",
                r#"workflows = {{id = "a", workflow = false, request = "x"}}"#,
                "workflow",
            ),
            (
                "missing request",
                r#"workflows = {{id = "a", workflow = "child"}}"#,
                "request",
            ),
            (
                "non-string request",
                r#"workflows = {{id = "a", workflow = "child", request = 1}}"#,
                "request",
            ),
            (
                "unknown entry field",
                r#"workflows = {{id = "a", workflow = "child", request = "x", requests = "typo"}}"#,
                "unknown field",
            ),
            (
                "non-string entry key",
                r#"workflows = {{id = "a", workflow = "child", request = "x", [1] = true}}"#,
                "field names",
            ),
            (
                "duplicate ids",
                r#"workflows = {{id = "a", workflow = "one", request = "x"}, {id = "a", workflow = "two", request = "y"}}"#,
                "duplicate id",
            ),
        ];
        let valid = r#"{id = "a", workflow = "child", request = "x"}"#;
        let mut cases: Vec<_> = cases
            .into_iter()
            .map(|(name, fields, expected)| (name.to_string(), fields.to_string(), expected))
            .collect();
        for key in [
            "0",
            "-1",
            "2",
            "128",
            "129",
            "9223372036854775807",
            "1.5",
            "'1'",
            "true",
            "'extra'",
        ] {
            cases.push((
                format!("invalid list key {key}"),
                format!("workflows = {{[{key}] = {valid}}}"),
                "workflows",
            ));
        }
        cases.push((
            "sparse list".to_string(),
            format!("workflows = {{[1] = {valid}, [3] = {valid}}}"),
            "contiguous",
        ));
        cases.push((
            "mixed list".to_string(),
            format!("workflows = {{{valid}, extra = {valid}}}"),
            "contiguous",
        ));
        for concurrency in [
            "0", "1", "4", "128", "129", "-1", "1.5", "'4'", "true", "{}", "1/0", "0/0",
        ] {
            cases.push((
                format!("removed concurrency {concurrency}"),
                format!("workflows = {{{valid}}}, concurrency = {concurrency}"),
                "unknown field \"concurrency\"",
            ));
        }

        for (name, fields, expected) in cases {
            let source = snapshot(&format!(
                r#"
                local step = step("delegate")
                step.run = function(ctx)
                  return action.workflow {{ {fields} }}
                end
                return workflow("wf", step)
                "#
            ));
            let err = run_step(&source, "delegate", serde_json::json!({})).unwrap_err();
            assert!(
                err.to_string().contains(expected),
                "{name}: expected error containing {expected:?}, got {err}"
            );
        }
    }

    #[test]
    fn workflow_action_accepts_large_lists() {
        for count in [1, 128, 129, 256] {
            let source = snapshot(&format!(
                r#"
                local step = step("delegate")
                step.run = function(ctx)
                  local calls = {{}}
                  for i = 1, {count} do
                    calls[i] = {{ id = "branch-" .. i, workflow = "child", request = "  exact\nrequest  " }}
                  end
                  return action.workflow {{ workflows = calls }}
                end
                return workflow("wf", step)
                "#
            ));
            let result = run_step(&source, "delegate", serde_json::json!({})).unwrap();
            let StepAction::Workflow(action) = result.action else {
                panic!("expected workflow action")
            };
            assert_eq!(action.workflows.len(), count);
            for (index, call) in action.workflows.iter().enumerate() {
                assert_eq!(call.id, format!("branch-{}", index + 1));
                assert_eq!(call.workflow, "child");
                assert_eq!(call.request, "  exact\nrequest  ");
            }
        }
    }

    #[test]
    fn converts_command_action() {
        let source = snapshot(
            r#"
            local step = step("run_command")
            step.run = function(ctx)
              return action.command {
                program = "printf",
                args = { "hello", ctx.request },
                fields = { plan_doc = "docs/plans/test.md" },
                status_map = { ["0"] = "ok", ["_"] = "bad" },
                timeout_ms = 1000,
              }
            end
            return workflow("wf", step)
            "#,
        );
        let result = run_step(
            &source,
            "run_command",
            serde_json::json!({"request": "world"}),
        )
        .unwrap();
        let StepAction::Command(action) = result.action else {
            panic!("expected command action")
        };
        assert_eq!(action.program, "printf");
        assert_eq!(action.args, vec!["hello", "world"]);
        assert_eq!(
            action.fields.get("plan_doc"),
            Some(&serde_json::json!("docs/plans/test.md"))
        );
        assert_eq!(
            action.status_map,
            BTreeMap::from([
                ("0".to_string(), "ok".to_string()),
                ("_".to_string(), "bad".to_string())
            ])
        );
        assert_eq!(action.timeout_ms, Some(1000));
    }

    #[test]
    fn rejects_invalid_delay_durations() {
        for duration in ["nil", "0", "-1", "1.5", "\"1000\"", "86400001"] {
            let source = snapshot(&format!(
                r#"
                local step = step("wait")
                step.run = function() return action.delay {{ duration_ms = {duration} }} end
                return workflow("wf", step)
                "#
            ));
            let error = run_step(&source, "wait", serde_json::json!({})).unwrap_err();
            assert!(
                error.to_string().contains("duration_ms"),
                "{duration}: {error}"
            );
        }
    }

    #[test]
    fn command_action_defaults_optional_fields() {
        let source = snapshot(
            r#"
            local step = step("run_command")
            step.run = function(ctx)
              return action.command { program = "true" }
            end
            return workflow("wf", step)
            "#,
        );
        let result = run_step(&source, "run_command", serde_json::json!({})).unwrap();
        let StepAction::Command(action) = result.action else {
            panic!("expected command action")
        };
        assert_eq!(action.program, "true");
        assert!(action.args.is_empty());
        assert_eq!(action.stdin, None);
        assert!(action.fields.is_empty());
        assert_eq!(action.status_map, default_command_status_map());
        assert_eq!(action.timeout_ms, None);
    }

    #[test]
    fn rejects_invalid_command_actions() {
        let cases = [
            (
                "missing program",
                "return action.command { args = { \"x\" } }",
                "program",
            ),
            (
                "empty program",
                "return action.command { program = \" \" }",
                "non-empty",
            ),
            (
                "non-table args",
                "return action.command { program = \"echo\", args = \"x\" }",
                "args",
            ),
            (
                "non-string arg",
                "return action.command { program = \"echo\", args = { 1 } }",
                "args",
            ),
            (
                "non-string stdin",
                "return action.command { program = \"echo\", stdin = 42 }",
                "stdin",
            ),
            (
                "non-table status_map",
                "return action.command { program = \"echo\", status_map = \"x\" }",
                "status_map",
            ),
            (
                "invalid status_map key",
                "return action.command { program = \"echo\", status_map = { foo = \"ok\" } }",
                "status_map",
            ),
            (
                "empty status_map value",
                "return action.command { program = \"echo\", status_map = { [\"0\"] = \"\" } }",
                "status_map",
            ),
            (
                "zero timeout",
                "return action.command { program = \"echo\", timeout_ms = 0 }",
                "timeout_ms",
            ),
            (
                "float timeout",
                "return action.command { program = \"echo\", timeout_ms = 0.5 }",
                "timeout_ms",
            ),
        ];

        for (name, command, expected) in cases {
            let source = snapshot(&format!(
                r#"
                local step = step("run_command")
                step.run = function(ctx)
                  {command}
                end
                return workflow("wf", step)
                "#
            ));
            let err = run_step(&source, "run_command", serde_json::json!({})).unwrap_err();
            assert!(
                err.to_string().contains(expected),
                "{name}: expected error containing {expected:?}, got {err}"
            );
        }
    }

    #[test]
    fn action_suspend_is_unavailable() {
        let source = snapshot(
            r#"
            local step = step("pause")
            step.run = function(ctx)
              return action.suspend { reason = "pause" }
            end
            return workflow("wf", step)
            "#,
        );

        let err = run_step(&source, "pause", serde_json::json!({})).unwrap_err();
        assert!(err.to_string().contains("suspend"));
    }
}

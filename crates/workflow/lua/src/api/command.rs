use mlua::{Lua, LuaString, Table, Value};

use super::result_table;
use crate::Result;

pub(super) fn install(lua: &Lua, cowboy: &Table) -> Result<()> {
    let command = lua.create_table()?;
    command.set(
        "stdout",
        lua.create_function(|lua, (previous, options)| {
            result_table(lua, stdout(previous, options))
        })?,
    )?;
    cowboy.set("command", command)?;
    Ok(())
}

fn stdout(previous: Value, options: Value) -> std::result::Result<LuaString, &'static str> {
    let max_bytes = match options {
        Value::Nil => None,
        Value::Table(options) => match options.raw_get("max_bytes") {
            Ok(Value::Nil) => None,
            Ok(Value::Integer(limit)) => {
                Some(usize::try_from(limit).map_err(|_| "invalid_options")?)
            }
            _ => return Err("invalid_options"),
        },
        _ => return Err("invalid_options"),
    };

    let Value::Table(previous) = previous else {
        return Err("invalid_result");
    };
    if !matches!(previous.raw_get::<Value>("action"), Ok(Value::String(action)) if action.as_bytes().as_ref() == b"command")
    {
        return Err("invalid_result");
    }

    let fields = previous
        .raw_get::<Table>("fields")
        .map_err(|_| "invalid_result")?;
    let flag = |name| match fields.raw_get(name) {
        Ok(Value::Boolean(flag)) => Ok(flag),
        _ => Err("invalid_result"),
    };

    if flag("timed_out")? {
        return Err("timed_out");
    }
    if !flag("success")? {
        return Err("command_failed");
    }
    if flag("stdout_truncated")? {
        return Err("stdout_truncated");
    }
    if flag("stdout_incomplete")? {
        return Err("stdout_incomplete");
    }

    let Ok(Value::String(stdout)) = fields.raw_get("stdout") else {
        return Err("invalid_result");
    };
    if max_bytes.is_some_and(|max_bytes| stdout.as_bytes().len() > max_bytes) {
        return Err("stdout_too_large");
    }

    Ok(stdout)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stdout_only_returns_complete_successful_command_output() {
        let lua = crate::sandbox::create_sandbox().unwrap();
        let cowboy = lua.create_table().unwrap();
        install(&lua, &cowboy).unwrap();
        lua.globals().set("cowboy", cowboy).unwrap();
        lua.load(
            r#"
            local stdout = cowboy.command.stdout
            local function previous()
              return { action = "command", fields = {
                stdout = "café", success = true, timed_out = false,
                stdout_truncated = false, stdout_incomplete = false
              } }
            end
            local result = stdout(previous(), { max_bytes = 5 })
            assert(result.ok == true and result.value == "café" and result.error == nil)

            local function check_error(result, expected)
              assert(result.ok == false and result.value == nil and result.error == expected)
            end
            check_error(stdout(nil), "invalid_result")
            check_error(stdout({ action = "status", fields = previous().fields }), "invalid_result")
            check_error(stdout(previous(), { max_bytes = -1 }), "invalid_options")
            check_error(stdout(previous(), { max_bytes = 4 }), "stdout_too_large")

            local cases = {
              { key = "timed_out", value = true, code = "timed_out" },
              { key = "success", value = false, code = "command_failed" },
              { key = "stdout_truncated", value = true, code = "stdout_truncated" },
              { key = "stdout_incomplete", value = true, code = "stdout_incomplete" },
              { key = "stdout_incomplete", value = "false", code = "invalid_result" },
              { key = "stdout", code = "invalid_result" },
            }
            for _, case in ipairs(cases) do
              local input = previous()
              input.fields[case.key] = case.value
              check_error(stdout(input), case.code)
            end
            "#,
        )
        .exec()
        .unwrap();
    }
}

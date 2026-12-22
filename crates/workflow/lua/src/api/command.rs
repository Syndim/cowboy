use mlua::{Lua, LuaString, Table, Value};

use super::result_table;
use crate::Result;

pub(super) fn install(lua: &Lua, cowboy: &Table) -> Result<()> {
    let command = lua.create_table()?;
    command.set(
        "output",
        lua.create_function(|lua, (previous, options)| {
            let result = match output(previous, options) {
                Ok((stdout, stderr)) => {
                    let streams = lua.create_table_with_capacity(0, 2)?;
                    streams.raw_set("stdout", stdout)?;
                    streams.raw_set("stderr", stderr)?;
                    Ok(streams)
                }
                Err(code) => Err(code),
            };
            result_table(lua, result)
        })?,
    )?;
    cowboy.set("command", command)?;
    Ok(())
}

fn output(
    previous: Value,
    options: Value,
) -> std::result::Result<(LuaString, LuaString), &'static str> {
    let (max_stdout_bytes, max_stderr_bytes) = match options {
        Value::Nil => (None, None),
        Value::Table(options) => (
            byte_limit(&options, "max_stdout_bytes")?,
            byte_limit(&options, "max_stderr_bytes")?,
        ),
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
    if flag("stderr_truncated")? {
        return Err("stderr_truncated");
    }
    if flag("stderr_incomplete")? {
        return Err("stderr_incomplete");
    }

    let stdout = stream(&fields, "stdout", max_stdout_bytes, "stdout_too_large")?;
    let stderr = stream(&fields, "stderr", max_stderr_bytes, "stderr_too_large")?;
    Ok((stdout, stderr))
}

fn byte_limit(options: &Table, field: &str) -> std::result::Result<Option<usize>, &'static str> {
    match options.raw_get(field) {
        Ok(Value::Nil) => Ok(None),
        Ok(Value::Integer(limit)) => usize::try_from(limit)
            .map(Some)
            .map_err(|_| "invalid_options"),
        _ => Err("invalid_options"),
    }
}

fn stream(
    fields: &Table,
    field: &str,
    max_bytes: Option<usize>,
    too_large: &'static str,
) -> std::result::Result<LuaString, &'static str> {
    let Ok(Value::String(text)) = fields.raw_get(field) else {
        return Err("invalid_result");
    };
    if max_bytes.is_some_and(|max_bytes| text.as_bytes().len() > max_bytes) {
        return Err(too_large);
    }

    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn returns_both_complete_streams_from_a_successful_command() {
        let lua = crate::sandbox::create_sandbox().unwrap();
        let cowboy = lua.create_table().unwrap();
        install(&lua, &cowboy).unwrap();
        lua.globals().set("cowboy", cowboy).unwrap();
        lua.load(
            r#"
            local output = cowboy.command.output
            local function previous()
              return { action = "command", fields = {
                stdout = "café", stderr = "warning", success = true, timed_out = false,
                stdout_truncated = false, stdout_incomplete = false,
                stderr_truncated = false, stderr_incomplete = false
              } }
            end
            local result = output(previous(), { max_stdout_bytes = 5, max_stderr_bytes = 7 })
            assert(result.ok == true and result.error == nil)
            assert(result.value.stdout == "café" and result.value.stderr == "warning")

            local function check_error(result, expected)
              assert(result.ok == false and result.value == nil and result.error == expected)
            end
            check_error(output(nil), "invalid_result")
            check_error(output({ action = "status", fields = previous().fields }), "invalid_result")
            check_error(output(previous(), { max_stdout_bytes = -1 }), "invalid_options")
            check_error(output(previous(), { max_stderr_bytes = "7" }), "invalid_options")
            check_error(output(previous(), { max_stdout_bytes = 4 }), "stdout_too_large")
            check_error(output(previous(), { max_stderr_bytes = 6 }), "stderr_too_large")

            local cases = {
              { key = "timed_out", value = true, code = "timed_out" },
              { key = "success", value = false, code = "command_failed" },
              { key = "stdout_truncated", value = true, code = "stdout_truncated" },
              { key = "stdout_incomplete", value = true, code = "stdout_incomplete" },
              { key = "stdout_incomplete", value = "false", code = "invalid_result" },
              { key = "stdout", code = "invalid_result" },
              { key = "stderr_truncated", value = true, code = "stderr_truncated" },
              { key = "stderr_incomplete", value = true, code = "stderr_incomplete" },
              { key = "stderr", code = "invalid_result" },
            }
            for _, case in ipairs(cases) do
              local input = previous()
              input.fields[case.key] = case.value
              check_error(output(input), case.code)
            end
            "#,
        )
        .exec()
        .unwrap();
    }
}

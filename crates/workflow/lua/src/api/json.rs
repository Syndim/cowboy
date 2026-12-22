use mlua::{IntoLua, LightUserData, Lua, Table, Value};

use crate::Result;
use crate::convert::{json_to_lua_preserving_null, lua_to_strict_json};

pub(crate) static JSON_NULL: u8 = 0;
pub(crate) const MAX_JSON_DEPTH: usize = 64;
pub(crate) const MAX_JSON_BYTES: usize = 64 * 1024;
pub(crate) const MAX_SAFE_JSON_FLOAT: f64 = 9_007_199_254_740_992.0;

// serde_json rounds integer lexemes beyond u64 into f64. Check the original
// lexemes before parsing so such integers cannot silently change value.
fn check_numbers(text: &[u8]) -> mlua::Result<()> {
    let mut index = 0;
    while index < text.len() {
        if text[index] == b'"' {
            index += 1;
            while index < text.len() {
                if text[index] == b'\\' {
                    index += 2;
                } else if text[index] == b'"' {
                    index += 1;
                    break;
                } else {
                    index += 1;
                }
            }

            continue;
        }

        if text[index] == b'-' || text[index].is_ascii_digit() {
            let start = index;
            index += 1;
            while index < text.len()
                && (text[index].is_ascii_digit()
                    || matches!(text[index], b'.' | b'e' | b'E' | b'+' | b'-'))
            {
                index += 1;
            }

            let lexeme = std::str::from_utf8(&text[start..index]).map_err(mlua::Error::external)?;
            if !lexeme.contains(['.', 'e', 'E']) && lexeme.parse::<i64>().is_err() {
                return Err(mlua::Error::external(
                    "JSON integer exceeds Lua signed integer range",
                ));
            }

            if lexeme.contains(['.', 'e', 'E'])
                && lexeme
                    .parse::<f64>()
                    .is_ok_and(|n| !n.is_finite() || n.abs() > MAX_SAFE_JSON_FLOAT)
            {
                return Err(mlua::Error::external(
                    "JSON number exceeds safe floating-point range",
                ));
            }

            continue;
        }

        index += 1;
    }

    Ok(())
}

fn decode(lua: &Lua, text: Value) -> mlua::Result<Value> {
    let Value::String(text) = text else {
        return Err(mlua::Error::external("expected a JSON string"));
    };

    let bytes = text.as_bytes();
    if bytes.len() > MAX_JSON_BYTES {
        return Err(mlua::Error::external("JSON input exceeds 64 KiB"));
    }

    check_numbers(&bytes)?;
    let value = serde_json::from_slice(&bytes).map_err(mlua::Error::external)?;
    json_to_lua_preserving_null(lua, &value, 0).map_err(mlua::Error::external)
}

fn encode(value: Value) -> mlua::Result<String> {
    let mut value = lua_to_strict_json(value).map_err(mlua::Error::external)?;
    value.sort_all_objects();
    let text = serde_json::to_string(&value).map_err(mlua::Error::external)?;
    if text.len() > MAX_JSON_BYTES {
        return Err(mlua::Error::external("JSON output exceeds 64 KiB"));
    }

    Ok(text)
}

fn json_result(lua: &Lua, result: mlua::Result<impl IntoLua>) -> mlua::Result<Table> {
    let table = lua.create_table_with_capacity(0, 2)?;
    match result {
        Ok(value) => {
            table.raw_set("ok", true)?;
            table.raw_set("value", value)?;
        }
        Err(error) => {
            table.raw_set("ok", false)?;
            table.raw_set("error", error.to_string())?;
        }
    }

    Ok(table)
}

pub(super) fn install(lua: &Lua, cowboy: &mlua::Table) -> Result<()> {
    let json = lua.create_table()?;
    json.set(
        "null",
        Value::LightUserData(LightUserData((&JSON_NULL as *const u8).cast_mut().cast())),
    )?;
    json.set(
        "decode",
        lua.create_function(|lua, text| json_result(lua, decode(lua, text)))?,
    )?;
    json.set(
        "encode",
        lua.create_function(|lua, value| json_result(lua, encode(value)))?,
    )?;
    cowboy.set("json", json)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use cowboy_workflow_core::{StepAction, WorkflowSourceSnapshot};

    use crate::runtime::run_step;

    fn source(expression: &str) -> WorkflowSourceSnapshot {
        WorkflowSourceSnapshot {
            root: None,
            entry: "main.lua".into(),
            files: BTreeMap::from([(
                "main.lua".into(),
                format!(
                    "local s = step('decode')\ns.run = function(ctx)\n {expression}\nend\nreturn workflow('json', s)"
                ),
            )]),
        }
    }

    #[test]
    fn encodes_sorted_json_with_empty_containers_and_null() {
        let workflow = source(
            r#"local json = cowboy.json
local function unwrap(result)
  assert(result.ok == true and result.error == nil, result.error)
  return result.value
end
local value = { z = {}, a = unwrap(json.decode('{}')), items = {true, json.null, 42, "café"} }
local encoded = unwrap(json.encode(value))
assert(encoded == '{"a":{},"items":[true,null,42,"café"],"z":[]}')
assert(unwrap(json.encode(unwrap(json.decode(encoded)))) == encoded)
assert(unwrap(json.encode(unwrap(json.decode('9223372036854775807')))) == '9223372036854775807')
assert(unwrap(json.encode(nil)) == 'null')
return action.status { status = 'success' }"#,
        );
        run_step(&workflow, "decode", serde_json::json!({})).unwrap();
    }

    #[test]
    fn rejects_unsupported_or_unbounded_encode_values() {
        for expression in [
            "return {[2] = 'sparse'}",
            "return {1, label = 'mixed'}",
            "return {[false] = 'invalid key'}",
            "return 1e100",
            "return 0 / 0",
            "return string.char(255)",
            "return string.rep(string.char(0), 12000)",
            "local t = {}; t.self = t; return t",
            "local t = {}; for i = 1, 25 do t = {t, t} end; return t",
        ] {
            let workflow = source(&format!(
                "local function invalid() {expression} end\n\
                 local result = cowboy.json.encode(invalid())\n\
                 assert(result.ok == false and result.value == nil)\n\
                 assert(type(result.error) == 'string' and #result.error > 0)\n\
                 return action.status {{ status = 'retry' }}"
            ));
            run_step(&workflow, "decode", serde_json::json!({})).unwrap_or_else(|error| {
                panic!("failed to return a reason for {expression}: {error}")
            });
        }
    }

    #[test]
    fn decode_returns_a_recoverable_error_and_preserves_false_and_null() {
        let workflow = source(
            r#"local json = cowboy.json
local result = json.decode(ctx.prev.fields.input)
assert(result.ok == false and result.value == nil)
assert(result.error:find(ctx.prev.fields.expected, 1, true))
result = json.decode('false')
assert(result.ok == true and result.value == false and result.error == nil)
result = json.decode('null')
assert(result.ok == true and result.value == json.null and result.error == nil)
return action.status { status = 'retry' }"#,
        );
        for (input, expected) in [
            (serde_json::json!(42), "expected a JSON string"),
            (serde_json::json!("{"), "EOF"),
            (serde_json::json!("{} true"), "trailing characters"),
            (serde_json::json!(r#""\x""#), "invalid escape"),
            (
                serde_json::json!("9223372036854775808"),
                "JSON integer exceeds Lua signed integer range",
            ),
            (
                serde_json::json!("-9223372036854775809"),
                "JSON integer exceeds Lua signed integer range",
            ),
            (
                serde_json::json!("18446744073709551616"),
                "JSON integer exceeds Lua signed integer range",
            ),
            (
                serde_json::json!("[{\"n\":-9223372036854775809}]"),
                "JSON integer exceeds Lua signed integer range",
            ),
            (
                serde_json::json!("{\"nested\":[18446744073709551616]}"),
                "JSON integer exceeds Lua signed integer range",
            ),
            (
                serde_json::json!("1e100"),
                "JSON number exceeds safe floating-point range",
            ),
            (
                serde_json::json!("x".repeat(64 * 1024 + 1)),
                "JSON input exceeds 64 KiB",
            ),
            (
                serde_json::json!(format!("{}0{}", "[".repeat(65), "]".repeat(65))),
                "JSON nesting exceeds 64 levels",
            ),
        ] {
            let result = run_step(
                &workflow,
                "decode",
                serde_json::json!({"prev": {"fields": {"input": input, "expected": expected}}}),
            )
            .unwrap();
            let StepAction::Status(status) = result.action else {
                panic!("expected status action");
            };

            assert_eq!(status.status, "retry");
        }
    }

    #[test]
    fn decodes_command_stdout_into_typed_status_fields() {
        let workflow = source(
            r#"assert(json == nil and os == nil and io == nil and package == nil and load == nil and setmetatable == nil)
local result = cowboy.json.decode(ctx.prev.fields.stdout)
assert(result.ok, result.error)
local data = result.value
assert(data.items[2] == cowboy.json.null)
return action.status { status = 'success', fields = { items = data.items, title = data.title, absent = data.absent } }"#,
        );
        crate::compile_snapshot(&workflow).unwrap();

        let result = run_step(&workflow, "decode", serde_json::json!({
            "prev": {"fields": {"stdout": "{\n\"items\": [true, null, 42], \"title\": \"café\", \"absent\": null}"}}
        })).unwrap();
        let StepAction::Status(status) = result.action else {
            panic!("expected status action");
        };

        assert_eq!(status.fields["items"], serde_json::json!([true, null, 42]));
        assert_eq!(status.fields["title"], "café");
        assert_eq!(status.fields["absent"], serde_json::Value::Null);
    }

    #[test]
    fn preserves_empty_containers_across_status_and_next_step() {
        let command = source(
            "return action.command { program = 'printf', args = { '{\"object\":{},\"array\":[],\"nested\":{\"a\":{},\"b\":[]},\"items\":[null,{}]}' } }",
        );
        let StepAction::Command(command) = run_step(&command, "decode", serde_json::json!({}))
            .unwrap()
            .action
        else {
            panic!("expected command action");
        };

        let stdout = command.args[0].clone();

        let workflow = source(
            r#"local result = cowboy.json.decode(ctx.prev.fields.stdout)
assert(result.ok, result.error)
local value = result.value
assert(value.nested.a ~= value.nested.b)
assert(getmetatable == nil and setmetatable == nil and debug == nil)
return action.status { status = 'success', fields = { object = value.object, array = value.array, nested = value.nested, items = value.items, plain = {} } }"#,
        );
        let result = run_step(
            &workflow,
            "decode",
            serde_json::json!({"prev": {"fields": {"stdout": stdout}}}),
        )
        .unwrap();
        let StepAction::Status(status) = result.action else {
            panic!("expected status action");
        };

        assert_eq!(status.fields["object"], serde_json::json!({}));
        assert_eq!(status.fields["array"], serde_json::json!([]));
        assert_eq!(
            status.fields["nested"],
            serde_json::json!({"a": {}, "b": []})
        );
        assert_eq!(status.fields["items"], serde_json::json!([null, {}]));
        assert_eq!(status.fields["plain"], serde_json::json!([]));

        let consumer = source(
            "assert(ctx.prev.fields.object ~= nil and ctx.prev.fields.nested.a ~= nil)\nreturn action.status { status = 'success', fields = { saved = ctx.prev.fields } }",
        );
        let next = run_step(
            &consumer,
            "decode",
            serde_json::json!({"prev": {"fields": status.fields}}),
        )
        .unwrap();
        let StepAction::Status(next) = next.action else {
            panic!("expected status action");
        };

        assert_eq!(
            next.fields["saved"]["nested"],
            serde_json::json!({"a": {}, "b": []})
        );
    }
}

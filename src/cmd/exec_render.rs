use super::exec::Reply;
use crate::console::{self, plain_error};
use crate::dispatch::Clamp;
use crate::util;
use serde_json::Value;

pub(super) const MAX_CELL: usize = 60;

pub(super) fn reply_field(reply: &Reply, key: &str) -> String {
    match reply.get(key) {
        Some(value) => util::go_value_string(value),
        None => "<nil>".to_string(),
    }
}

pub(super) fn argument_warnings(reply: &Reply) -> Vec<String> {
    let kind = match reply.get("kind").and_then(Value::as_str) {
        Some(kind) if !kind.is_empty() => kind,
        _ => "the command",
    };
    let mut warnings = Vec::new();
    if let Some(Value::Array(ignored)) = reply.get("ignored") {
        let names: Vec<String> = ignored
            .iter()
            .map(cell)
            .filter(|name| !name.is_empty())
            .collect();
        match names.as_slice() {
            [] => {}
            [name] => warnings.push(format!(
                "ignored: {name} ({kind} doesn't take this argument)"
            )),
            _ => warnings.push(format!(
                "ignored: {} ({kind} doesn't take these arguments)",
                names.join(", ")
            )),
        }
    }
    if let Some(Value::Array(clamped)) = reply.get("clamped") {
        for clamp in clamped {
            if let Ok(clamp) = serde_json::from_value::<Clamp>(clamp.clone()) {
                warnings.push(format!(
                    "clamped: {} from {} to {} (outside the allowed range)",
                    clamp.param, clamp.from, clamp.to
                ));
            }
        }
    }
    warnings
}

pub(super) fn print_exec_result(reply: &Reply, ok: bool) {
    for warning in argument_warnings(reply) {
        crate::errln!("{warning}");
    }
    if !ok {
        crate::errln!(
            "command failed: {}",
            plain_error(&reply_field(reply, "error"))
        );
        if let Some(detail) = reply.get("detail")
            && !detail.is_null()
        {
            crate::errln!("{}", util::go_pretty_json(detail));
        }
        return;
    }
    match reply.get("result") {
        None | Some(Value::Null) => crate::outln!("ok"),
        Some(Value::String(text)) => crate::outln!("{text}"),
        Some(other) => match render_table(other) {
            Some(text) => crate::outln!("{text}"),
            None => crate::outln!("{}", util::go_pretty_json(other)),
        },
    }
    if let Some(note) = native_exit_note(reply) {
        crate::errln!("{note}");
    }
}

pub(super) fn native_exit_note(reply: &Reply) -> Option<String> {
    let code = reply.get("result")?.get("native_exit_code")?.as_i64()?;
    (code != 0)
        .then(|| format!("note: the last program or script it called exited with code {code}"))
}

pub(super) fn cell(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::String(text) => text.trim().to_string(),
        Value::Number(_) | Value::Bool(_) => util::go_value_string(value),
        other => serde_json::to_string(other).unwrap_or_default(),
    }
}

fn rows_of(list: &[Value]) -> Option<(Vec<String>, Vec<Vec<String>>)> {
    if list.is_empty() {
        return None;
    }
    let mut headers: Vec<String> = Vec::new();
    for item in list {
        match item {
            Value::Object(map) => {
                for key in map.keys() {
                    if !headers.contains(key) {
                        headers.push(key.clone());
                    }
                }
            }
            Value::Null | Value::Array(_) => return None,
            _ => {}
        }
    }
    if headers.is_empty() {
        let rows = list.iter().map(|value| vec![cell(value)]).collect();
        return Some((vec!["Value".to_string()], rows));
    }
    let rows = list
        .iter()
        .map(|item| match item {
            Value::Object(map) => headers
                .iter()
                .map(|header| map.get(header).map_or_default(cell))
                .collect(),
            other => {
                let mut row = vec![cell(other)];
                row.resize(headers.len(), String::new());
                row
            }
        })
        .collect();
    Some((headers, rows))
}

#[must_use]
pub fn render_table(result: &Value) -> Option<String> {
    match result {
        Value::Array(list) => {
            let (headers, rows) = rows_of(list)?;
            Some(console::table(&headers, &rows, MAX_CELL))
        }
        Value::Object(map) => {
            let lists: Vec<(&String, &Vec<Value>)> = map
                .iter()
                .filter_map(|(key, value)| match value {
                    Value::Array(list) if list.iter().any(Value::is_object) => Some((key, list)),
                    _ => None,
                })
                .collect();
            if lists.len() != 1 {
                return None;
            }
            let (name, list) = lists[0];
            if map
                .iter()
                .any(|(key, value)| key != name && (value.is_object() || value.is_array()))
            {
                return None;
            }
            let (headers, rows) = rows_of(list)?;
            let mut out = Vec::new();
            let width = map.keys().map(std::string::String::len).max().unwrap_or(0);
            for (key, value) in map {
                if key != name {
                    out.push(format!("{}  {}", console::pad(key, width), cell(value)));
                }
            }
            if !out.is_empty() {
                out.push(String::new());
            }
            out.push(format!("{name}:"));
            out.push(console::table(&headers, &rows, MAX_CELL));
            Some(out.join("\n"))
        }
        _ => None,
    }
}

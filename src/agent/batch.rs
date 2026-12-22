//! Expand a single provider call before scheduling, then put its results back
//! under the original ID. No secondary executor, permissions or scripting.
use super::*;

const MEMBERS: &[&str] = &[
    "read", "grep", "glob", "map", "symbol", "edit", "write", "patch", "files", "bash", "fetch", "search",
];
const LIMIT: usize = 8;
pub(crate) fn definition() -> Value {
    json!({
        "name":"batch",
        "description":"If you can only issue one call, bundle 2–8 independent native calls here. Prefer multiple direct calls when available. Each item takes a tool name and its normal arguments encoded as a JSON object string. Results follow request order. Each write, shell command and fetch has its usual approval. No nesting or result references.",
        "input_schema":{"type":"object","properties":{
            "calls":{"type":"array","minItems":2,"maxItems":LIMIT,"items":{
                "type":"object","properties":{
                    "name":{"type":"string","enum":MEMBERS},
                    "arguments":{"type":"string","description":"JSON object, e.g. {\"path\":\"README.md\"}"}
                },"required":["name","arguments"],"additionalProperties":false
            }}
        },"required":["calls"],"additionalProperties":false}
    })
}

pub(super) struct Group {
    start: usize,
    len: usize,
    id: String,
}

fn members(call: &Value, tools: &Value) -> Res<Vec<Value>> {
    let list = call["input"]["calls"]
        .as_array()
        .filter(|a| (2..=LIMIT).contains(&a.len()))
        .ok_or("batch expects 2–8 calls")?;
    let defs = tools.as_array().ok_or("No tools available")?;
    if !defs.iter().any(|d| d["name"] == "batch") {
        return Err("batch unavailable in this session".into());
    }
    list.iter()
        .enumerate()
        .map(|(i, item)| {
            let name = item["name"].as_str().unwrap_or("");
            let Some(def) = defs
                .iter()
                .find(|d| d["name"] == name)
                .filter(|_| MEMBERS.contains(&name))
            else {
                return Err(format!("batch item {}: unavailable tool {name:?}", i + 1));
            };
            let raw = item.get("arguments").unwrap_or(&item["input"]);
            let input = match raw.as_str() {
                Some(s) => serde_json::from_str(s)
                    .map_err(|_| format!("batch item {}: invalid JSON", i + 1))?,
                None => raw.clone(),
            };
            if !input.is_object() || input.get("_invalid_json").is_some() {
                return Err(format!("batch item {}: expected object arguments", i + 1));
            }
            for key in def["input_schema"]["required"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
            {
                if input[key].is_null() {
                    return Err(format!("batch item {}: {name} requires {key}", i + 1));
                }
            }
            Ok(json!({"type":"tool_use","name":name,"input":input}))
        })
        .collect()
}

// Only synthetic IDs live inside the scheduler. They never enter conversation history.
pub(super) fn expand(original: Vec<Value>, tools: &Value) -> (Vec<Value>, Vec<Group>) {
    if !original.iter().any(|c| c["name"] == "batch") {
        return (original, vec![]);
    }
    let mut ids: HashSet<String> = original
        .iter()
        .filter_map(|c| c["id"].as_str().map(String::from))
        .collect();
    let mut calls = Vec::new();
    let mut groups = Vec::new();
    let mut seq = 0;
    for mut c in original {
        if c["name"] != "batch" || c["input"].get("_invalid_json").is_some() {
            calls.push(c);
            continue;
        }
        match members(&c, tools) {
            Ok(mut children) => {
                groups.push(Group {
                    start: calls.len(),
                    len: children.len(),
                    id: c["id"].as_str().unwrap_or_default().into(),
                });
                for child in &mut children {
                    loop {
                        seq += 1;
                        let id = format!("atom_batch_{seq}");
                        if ids.insert(id.clone()) {
                            child["id"] = id.into();
                            child["_batch"] = c["id"].clone();
                            break;
                        }
                    }
                }
                calls.extend(children);
            }
            Err(reason) => {
                c["_batch_error"] = reason.into();
                calls.push(c)
            }
        }
    }
    (calls, groups)
}

pub(super) fn collect(groups: Vec<Group>, calls: &[Value], results: &mut Vec<Value>) {
    for group in groups.into_iter().rev() {
        let mut parts = Vec::new();
        let mut failed = false;
        for (i, mut r) in results
            .drain(group.start..group.start + group.len)
            .enumerate()
        {
            let name = calls[group.start + i]["name"].as_str().unwrap_or_default();
            let error = r["is_error"] == true;
            failed |= error;
            let status = if error { "error" } else { "ok" };
            parts.push(text(format!("[{} · {name} · {status}]", i + 1)));
            match r["content"].take() {
                Value::Array(a) => parts.extend(a),
                Value::String(s) => parts.push(text(s)),
                v => parts.push(text(v.to_string())),
            }
        }
        let mut result = json!({"type":"tool_result","tool_use_id":group.id,"content":parts});
        if failed {
            result["is_error"] = true.into()
        }
        results.insert(group.start, result);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_malformed_unavailable_or_nested_members_before_scheduling() {
        let tools = json!([definition(),{"name":"read"},{"name":"write","input_schema":{"required":["content"]}}]);
        for bad in [
            json!({"name":"batch","arguments":{}}),
            json!({"name":"python","arguments":{}}),
            json!({"name":"read","arguments":"{"}),
            json!({"name":"write","arguments":{"path":"x"}}),
            json!({"name":"search","arguments":{"query":"test"}}),
        ] {
            let original = json!({"name":"batch","id":"g","input":{"calls":[{"name":"write","arguments":{"path":"x","content":"new"}},bad]}});
            let (calls, groups) = expand(vec![original], &tools);
            assert!(groups.is_empty());
            assert_eq!(calls.len(), 1);
            assert!(calls[0]["_batch_error"].is_string());
        }
    }
}

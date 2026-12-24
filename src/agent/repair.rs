//! Puts right the small mistakes models make in tool calls, so a usable call
//! runs instead of costing a round: another agent's tool and argument names,
//! slightly broken JSON, numbers sent as strings, calls written as text. What a
//! call means is never guessed, and a repaired call needs the usual approval.
use super::*;

/// Names other agents give these tools.
const TOOLS: &[(&str, &[&str])] = &[
    ("read", &["read_file", "readfile", "open_file", "view", "view_file", "cat", "list_dir", "list_directory", "ls"]),
    ("write", &["write_file", "writefile", "create_file", "save_file", "write_to_file"]),
    ("edit", &["edit_file", "str_replace", "str_replace_editor", "replace_in_file", "search_replace"]),
    ("bash", &["shell", "sh", "terminal", "run_command", "execute_command", "run_shell_command", "run_terminal_cmd", "exec"]),
    ("grep", &["grep_search", "search_files", "search_code", "ripgrep", "rg"]),
    ("glob", &["glob_search", "find_files", "file_search", "list_files", "find"]),
    ("search", &["web_search", "websearch", "google_search"]),
    ("fetch", &["web_fetch", "webfetch", "fetch_url", "http_request"]),
];

/// Names other agents give these arguments. Used only when the tool has the
/// first name and doesn't have the other.
const ARGS: &[(&str, &[&str])] = &[
    ("path", &["file_path", "filepath", "filePath", "file", "filename", "file_name", "target_file", "directory", "dir", "dir_path"]),
    ("paths", &["files", "file_paths"]),
    ("old_string", &["old_str", "oldString", "old_text", "old", "search"]),
    ("new_string", &["new_str", "newString", "new_text", "new", "replace", "replacement"]),
    ("replace_all", &["replaceAll"]),
    ("content", &["contents", "file_text", "text", "data", "body"]),
    ("command", &["cmd", "shell_command", "script"]),
    ("pattern", &["regex", "query", "glob", "search"]),
    ("query", &["q", "search_query"]),
    ("offset", &["start_line", "line_start"]),
    ("url", &["uri", "link"]),
];

fn other<'a>(table: &'a [(&str, &[&str])], name: &'a str) -> impl Iterator<Item = &'a str> {
    table.iter().filter(move |(_, others)| others.contains(&name)).map(|(ours, _)| *ours)
}

fn def<'a>(tools: &'a Value, name: &str) -> Option<&'a Value> {
    tools.as_array()?.iter().find(|d| d["name"] == name)
}

/// Repairs the `tool_use` block `call` for `tools`, the definitions the model
/// got. The same call always comes out the same: it runs once while the reply
/// streams in and again on the whole reply.
pub(super) fn call(call: &mut Value, tools: &Value) {
    if call["type"] != "tool_use" {
        return;
    }
    let sent = call["input"]["_invalid_json"].as_str().or_else(|| call["input"].as_str());
    if let Some(fixed) = sent.and_then(json_object) {
        call["input"] = fixed;
    }
    let name = call["name"].as_str().unwrap_or("").to_string();
    let name = match def(tools, &name) {
        Some(_) => name,
        None => match our_name(&name, tools) {
            Some(ours) => {
                call["name"] = ours.as_str().into();
                ours
            }
            None => return,
        },
    };
    let props = def(tools, &name).map_or(&Value::Null, |d| &d["input_schema"]["properties"]);
    if call["input"].get("_invalid_json").is_some() || !props.is_object() {
        return;
    }
    // {"arguments": {...}} around the arguments.
    for wrapper in ["arguments", "parameters", "input", "args"] {
        let input = &call["input"];
        if props.get(wrapper).is_none() && input.as_object().is_some_and(|o| o.len() == 1) && input[wrapper].is_object() {
            call["input"] = call["input"][wrapper].take();
        }
    }
    let ours = !(name.starts_with("my_") || crate::mcp::is_mcp(&name) || crate::plugins::is_tool(&name));
    arguments(&mut call["input"], props, ours);
    if name == "edit"
        && let Some(edits) = call["input"].get_mut("edits").and_then(Value::as_array_mut)
    {
        for e in edits {
            arguments(e, &props["edits"]["items"]["properties"], ours);
        }
    }
    // A JSON file's content sent as JSON.
    if name == "write" && matches!(call["input"]["content"], Value::Object(_) | Value::Array(_)) {
        call["input"]["content"] = serde_json::to_string_pretty(&call["input"]["content"]).unwrap_or_default().into();
    }
}

/// The offered tool that `name` means: `functions.read`, `Read`, `read_file`.
fn our_name(name: &str, tools: &Value) -> Option<String> {
    let low = name.trim().to_ascii_lowercase();
    let low = ["functions.", "functions/", "tools.", "default_api.", "atom."].iter().find_map(|p| low.strip_prefix(p)).unwrap_or(&low);
    std::iter::once(low).chain(other(TOOLS, low)).find(|n| def(tools, n).is_some()).map(String::from)
}

fn arguments(input: &mut Value, props: &Value, rename: bool) {
    let (Some(input), Some(props)) = (input.as_object_mut(), props.as_object()) else { return };
    if rename {
        let strange: Vec<String> = input.keys().filter(|k| !props.contains_key(*k)).cloned().collect();
        for key in strange {
            let ours = other(ARGS, &key).find(|n| props.get(*n).is_some_and(|p| fits(&input[&key], p)) && !input.contains_key(*n));
            if let Some(ours) = ours {
                let v = input.remove(&key).unwrap_or_default();
                input.insert(ours.into(), v);
            }
        }
    }
    for (key, v) in input.iter_mut() {
        if let Some(fixed) = props.get(key).and_then(|p| retyped(v, p)) {
            *v = fixed;
        }
    }
}

fn fits(v: &Value, prop: &Value) -> bool {
    match prop["type"].as_str() {
        Some("string") => v.is_string(),
        Some("array") => v.is_array(),
        Some("boolean") => v.is_boolean(),
        Some("integer") => v.is_u64(),
        _ => false,
    }
}

/// `v` as the type the schema asks for, when it says the same thing.
fn retyped(v: &Value, prop: &Value) -> Option<Value> {
    match (prop["type"].as_str()?, v) {
        ("integer", Value::String(s)) => s.trim().parse::<i64>().ok().map(Value::from),
        ("integer", Value::Number(n)) if !n.is_i64() && !n.is_u64() => n.as_f64().filter(|f| f.fract() == 0.0 && f.abs() < 1e15).map(|f| (f as i64).into()),
        ("boolean", Value::String(s)) => s.trim().to_ascii_lowercase().parse::<bool>().ok().map(Value::from),
        ("string", Value::Number(n)) => Some(n.to_string().into()),
        ("array", Value::String(s)) => {
            let listed = serde_json::from_str(s).ok().filter(Value::is_array);
            listed.or_else(|| (prop["items"]["type"] == "string" && !s.trim_start().starts_with('[')).then(|| json!([s])))
        }
        _ => None,
    }
}

/// The object in `s`, which strict parsing refused: fenced, encoded twice, with
/// raw newlines or `\d` in strings, trailing commas or Python literals. An
/// object that doesn't end is a call that was cut off, and stays refused.
fn json_object(s: &str) -> Option<Value> {
    let mut s = s.trim();
    if let Some(fenced) = s.strip_prefix("```") {
        s = fenced.trim_start_matches(|c: char| c.is_ascii_alphanumeric()).trim().strip_suffix("```")?.trim();
    }
    match serde_json::from_str(s) {
        Ok(v @ Value::Object(_)) => return Some(v),
        Ok(Value::String(inner)) => return serde_json::from_str(&inner).ok().filter(Value::is_object),
        Ok(_) => return None,
        Err(_) => {}
    }
    if !s.starts_with('{') {
        return None;
    }
    let (mut out, mut rest) = (String::with_capacity(s.len() + 16), s);
    let (mut depth, mut quoted) = (0i32, false);
    while let Some(c) = rest.chars().next() {
        let after = &rest[c.len_utf8()..];
        rest = after;
        match c {
            '"' => {
                quoted = !quoted;
                out.push(c);
            }
            '\\' if quoted => {
                let next = after.chars().next()?;
                let known = match next {
                    'u' => after.get(1..5).is_some_and(|h| h.bytes().all(|b| b.is_ascii_hexdigit())),
                    n => "\"\\/bfnrt".contains(n),
                };
                if known {
                    out.push('\\');
                    out.push(next);
                    rest = &after[next.len_utf8()..];
                } else {
                    out.push_str("\\\\");
                }
            }
            c if quoted && c.is_ascii_control() => out.push_str(&format!("\\u{:04x}", c as u32)),
            _ if quoted => out.push(c),
            ',' if after.trim_start().starts_with(['}', ']']) => {}
            '{' | '[' => {
                depth += 1;
                out.push(c);
            }
            '}' | ']' => {
                depth -= 1;
                out.push(c);
                if depth == 0 {
                    // One bracket too many is a common slip; anything else isn't.
                    return rest.chars().all(|c| c == '}' || c.is_whitespace()).then(|| serde_json::from_str(&out).ok()).flatten();
                }
            }
            _ => {
                let python = [("True", "true"), ("False", "false"), ("None", "null")].into_iter().find(|(p, _)| c == p.as_bytes()[0] as char && after.starts_with(&p[1..]));
                match python {
                    Some((p, json)) => {
                        out.push_str(json);
                        rest = &after[p.len() - 1..];
                    }
                    None => out.push(c),
                }
            }
        }
    }
    None
}

/// The complete calls a reply ends in, written as text instead of made, and
/// where they start. `bare` also takes the plain JSON of a call, as the whole
/// reply or in a code block at its end, which is how the smallest models do it.
pub(super) fn from_text(reply: &str, tools: &Value, bare: bool) -> Option<(usize, Vec<Value>)> {
    const MARKS: &[&str] = &["<tool_call", "<|tool_call", "<function=", "<function_calls>", "<invoke name=", "[TOOL_CALLS]"];
    let start = MARKS.iter().filter_map(|m| reply.find(m)).min();
    let (start, found) = match start {
        Some(at) => (at, marked(&reply[at..])?),
        None if bare => {
            let end = reply.trim_end();
            let block = end.strip_suffix("```").and_then(|s| s.rfind("```")).unwrap_or(0);
            (block, listed(unfenced(&end[block..]))?)
        }
        None => return None,
    };
    let calls: Option<Vec<Value>> = found
        .into_iter()
        .map(|(name, input)| {
            let mut c = json!({"type": "tool_use", "name": name, "input": input});
            call(&mut c, tools);
            let input_schema = &def(tools, c["name"].as_str()?)?["input_schema"];
            let required = input_schema["required"].as_array().into_iter().flatten().filter_map(Value::as_str);
            (c["input"].is_object() && required.into_iter().all(|k| !c["input"][k].is_null())).then_some(c)
        })
        .collect();
    calls.filter(|c| !c.is_empty()).map(|c| (start, c))
}

fn unfenced(s: &str) -> &str {
    let s = s.trim();
    let inner = s.strip_prefix("```").and_then(|t| t.strip_suffix("```"));
    inner.map_or(s, |t| t.trim_start_matches(|c: char| c.is_ascii_alphanumeric() || c == '_').trim())
}

/// `{"name": …, "arguments": {…}}`, or a list of them.
fn listed(s: &str) -> Option<Vec<(String, Value)>> {
    let v = serde_json::from_str(s).ok().or_else(|| json_object(s))?;
    let list = if let Value::Array(a) = v { a } else { vec![v] };
    list.into_iter()
        .map(|mut c| {
            if c["function"].is_object() {
                c = c["function"].take();
            }
            let key = ["arguments", "parameters", "input"].into_iter().find(|k| c.get(k).is_some())?;
            Some((c["name"].as_str()?.to_string(), c[key].take()))
        })
        .collect()
}

/// Calls in markup, with nothing but calls from the first one to the end.
fn marked(s: &str) -> Option<Vec<(String, Value)>> {
    const WRAPPERS: &[&str] = &["<tool_call>", "</tool_call>", "<|tool_call|>", "<|tool_call>", "<tool_call|>", "<function_calls>", "</function_calls>", "[TOOL_CALLS]", "[/TOOL_CALLS]"];
    let mut calls = vec![];
    let mut s = s.trim();
    while !s.is_empty() {
        if let Some(rest) = WRAPPERS.iter().find_map(|w| s.strip_prefix(w)) {
            s = rest.trim_start();
        } else if let Some((name, end, body)) = opening(s, "function").or_else(|| opening(s, "invoke")) {
            // Up to its own closing tag; the parameters are cut out by theirs.
            let (input, rest) = parameters(body, &end)?;
            calls.push((name, input));
            s = rest.trim_start();
        } else {
            let end = WRAPPERS.iter().filter_map(|w| s.find(w)).min().unwrap_or(s.len());
            calls.extend(listed(s[..end].trim())?);
            s = &s[end..];
        }
    }
    Some(calls)
}

/// `<tag=name>` or `<tag name="name">`: the name, the closing tag and what follows.
fn opening<'a>(s: &'a str, tag: &str) -> Option<(String, String, &'a str)> {
    let rest = s.strip_prefix('<')?.strip_prefix(tag)?;
    let rest = rest.strip_prefix('=').or_else(|| rest.strip_prefix(" name="))?;
    let (name, body) = rest.split_once('>')?;
    Some((name.trim().trim_matches('"').to_string(), format!("</{tag}>"), body))
}

fn parameters<'a>(mut s: &'a str, end: &str) -> Option<(Value, &'a str)> {
    let mut input = json!({});
    loop {
        s = s.trim_start();
        if let Some(rest) = s.strip_prefix(end) {
            return Some((input, rest));
        }
        let (name, close, body) = opening(s, "parameter")?;
        let (value, rest) = body.split_once(close.as_str())?;
        let value = value.strip_prefix('\n').unwrap_or(value);
        input[name] = value.strip_suffix('\n').unwrap_or(value).into();
        s = rest;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixed(name: &str, input: Value) -> (String, Value) {
        let mut c = json!({"type": "tool_use", "id": "1", "name": name, "input": input});
        call(&mut c, &tools::defs(false, true));
        let again = {
            let mut c = c.clone();
            call(&mut c, &tools::defs(false, true));
            c
        };
        assert_eq!(c, again);
        (c["name"].as_str().unwrap().into(), c["input"].clone())
    }

    #[test]
    fn names_from_other_agents_become_ours() {
        assert_eq!(fixed("Read", json!({"file_path": "a.rs", "limit": "20"})), ("read".into(), json!({"path": "a.rs", "limit": 20})));
        assert_eq!(fixed("functions.run_command", json!({"cmd": "ls"})), ("bash".into(), json!({"command": "ls"})));
        assert_eq!(fixed("grep", json!({"query": "x", "directory": "src"})), ("grep".into(), json!({"pattern": "x", "path": "src"})));
        assert_eq!(
            fixed("str_replace", json!({"path": "a", "edits": [{"old_str": "x", "new_str": "y"}]})).1,
            json!({"path": "a", "edits": [{"old_string": "x", "new_string": "y"}]})
        );
        assert_eq!(fixed("read", json!({"arguments": {"path": "a"}})).1, json!({"path": "a"}));
        assert_eq!(fixed("write", json!({"path": "a.json", "content": {"a": 1}})).1["content"], "{\n  \"a\": 1\n}");
        // Right calls, unknown tools and clashing names stay as they are.
        let good = json!({"path": "a", "old_string": "1", "new_string": "2", "replace_all": true});
        assert_eq!(fixed("edit", good.clone()).1, good);
        assert_eq!(fixed("frobnicate", json!({"file": "a"})), ("frobnicate".into(), json!({"file": "a"})));
        assert_eq!(fixed("read", json!({"path": "a", "file": "b"})).1, json!({"path": "a", "file": "b"}));
    }

    #[test]
    fn broken_json_is_mended_but_a_cut_off_call_never_runs() {
        let read = |s: &str| fixed("read", json!({"_invalid_json": s})).1;
        for s in ["```json\n{\"path\": \"a\"}\n```", "{\"path\": \"a\",}", "{\"path\": \"a\"}}", "\"{\\\"path\\\": \\\"a\\\"}\""] {
            assert_eq!(read(s), json!({"path": "a"}), "{s}");
        }
        assert_eq!(fixed("write", json!({"_invalid_json": "{\"path\": \"a\", \"content\": \"é\n\tb\"}"})).1["content"], "é\n\tb");
        assert_eq!(fixed("grep", json!({"_invalid_json": r#"{"pattern": "\d+\s", "files_only": True}"#})).1, json!({"pattern": r"\d+\s", "files_only": true}));
        for s in ["{\"path\": \"a\", \"content\": \"half a fi", "{\"path\": \"a\"", "{\"path\": \"a \"quoted\" b\"}", "{\"path\": \"a\"} and more", "nonsense", "{\"path\": \"a\\"] {
            assert_eq!(read(s), json!({"_invalid_json": s}));
        }
    }

    #[test]
    fn whole_calls_written_as_text_are_found() {
        let defs = tools::defs(false, true);
        let find = |s: &str, bare| from_text(s, &defs, bare).map(|(at, c)| (at, c.iter().map(|c| (c["name"].as_str().unwrap().to_string(), c["input"].clone())).collect::<Vec<_>>()));
        let read = vec![("read".to_string(), json!({"path": "a.rs"}))];
        for s in [
            "Ok.\n<tool_call>\n{\"name\": \"read\", \"arguments\": {\"path\": \"a.rs\"}}\n</tool_call>",
            "Ok.\n<tool_call>\n<function=read>\n<parameter=path>\na.rs\n</parameter>\n</function>\n</tool_call>",
            "Ok.\n<function_calls><invoke name=\"read\"><parameter name=\"path\">a.rs</parameter></invoke></function_calls>",
            "Ok.\n[TOOL_CALLS][{\"name\": \"read_file\", \"arguments\": \"{\\\"path\\\": \\\"a.rs\\\"}\"}]",
        ] {
            assert_eq!(find(s, false), Some((4, read.clone())), "{s}");
        }
        let two = "<tool_call>{\"name\": \"read\", \"arguments\": {\"path\": \"a\"}}</tool_call>\n<tool_call>{\"name\": \"bash\", \"arguments\": {\"command\": \"ls\"}}</tool_call>";
        assert_eq!(find(two, false).unwrap().1.len(), 2);
        let json = "```json\n{\"name\": \"read\", \"arguments\": {\"path\": \"a.rs\"}}\n```";
        assert_eq!(find(json, true), Some((0, read.clone())));
        assert_eq!(find(&format!("Ok.\n{json}"), true), Some((4, read)));
        assert_eq!(find(json, false), None);
        // Cut off, incomplete, unknown or followed by prose: not a call to run.
        for s in [
            "<tool_call>{\"name\": \"read\"}</tool_call>",
            "<tool_call>{\"name\": \"read\", \"arguments\": {}}</tool_call><tool_call>{\"name\": \"bash\", \"arguments\": {}}",
            "<tool_call>{\"name\": \"write\", \"arguments\": {\"path\": \"a\", \"content\": \"ha",
            "<function=write><parameter=path>a</parameter><parameter=content>ha",
            "<tool_call>{\"name\": \"nope\", \"arguments\": {\"path\": \"a\"}}</tool_call>",
            "<tool_call>{\"name\": \"read\", \"arguments\": {\"path\": \"a\"}}</tool_call> is how a call looks",
            "{\"name\": \"demo\", \"version\": \"1.0\"}",
        ] {
            assert_eq!(find(s, true), None, "{s}");
        }
    }
}

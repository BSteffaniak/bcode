//! `OpenCode`'s permission rules, and its permission requests as approvals.
use crate::BRIDGE_TOOL_PREFIX;
use bcode_harness_models::MAX_HARNESS_ID_BYTES;
use serde_json::{Value, json};

/// What the rules of an agent say about something that `OpenCode` asks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Verdict {
    /// Every resource is allowed.
    Allow,
    /// Nothing is denied, but something is not allowed, or by a rule that this adapter does not know.
    Ask,
    /// Some resource is denied.
    Deny,
}

/// The strictest verdict of `rules` on `action` for all of `resources`.
///
/// `OpenCode` takes the last rule that matches. Whether letter case counts depends on its system, so
/// that both ways are tried.
#[must_use]
pub fn verdict(rules: &[Value], action: &str, resources: &[String]) -> Verdict {
    let one = |resource: &str, fold: bool| {
        let normal = |text: &str| {
            let text = text.replace('\\', "/");
            if fold { text.to_lowercase() } else { text }
        };
        let fits = |pattern: &Value, name: &str| {
            pattern.as_str().is_some_and(|pattern| {
                let (pattern, name) = (normal(pattern), normal(name));
                // "x *" also matches "x".
                matches(&pattern, &name)
                    || pattern
                        .strip_suffix(" *")
                        .is_some_and(|pattern| matches(pattern, &name))
            })
        };
        let last = rules
            .iter()
            .rfind(|rule| fits(&rule["action"], action) && fits(&rule["resource"], resource));
        match last.and_then(|rule| rule["effect"].as_str()) {
            Some("allow") => Verdict::Allow,
            Some("deny") => Verdict::Deny,
            _ => Verdict::Ask,
        }
    };
    resources
        .iter()
        .flat_map(|resource| [one(resource, false), one(resource, true)])
        .max()
        .unwrap_or(Verdict::Ask)
}

/// Whether `name` matches `OpenCode`'s wildcard `pattern` (`*` any text, `?` one character).
fn matches(pattern: &str, name: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let name: Vec<char> = name.chars().collect();
    let (mut at, mut read) = (0, 0);
    // The last `*`, and how much of the name it takes.
    let mut star = None;
    while read < name.len() {
        match pattern.get(at) {
            Some('*') => {
                star = Some((at, read));
                at += 1;
            }
            Some(expected) if *expected == '?' || *expected == name[read] => {
                at += 1;
                read += 1;
            }
            _ => {
                let Some((position, taken)) = star else {
                    return false;
                };
                star = Some((position, taken + 1));
                at = position + 1;
                read = taken + 1;
            }
        }
    }
    pattern[at..].iter().all(|rest| *rest == '*')
}

/// What one permission request asks for.
#[derive(Debug, PartialEq, Eq)]
pub struct Ask {
    /// The tool as Bcode's policy knows it: `OpenCode`'s action.
    pub tool_name: String,
    /// The whole input as compact JSON.
    pub input_json: String,
    /// One line for the user.
    pub summary: String,
    /// `OpenCode`'s action.
    pub action: String,
    /// What the action is for.
    pub resources: Vec<String>,
}

/// Read a `permission.asked` event. `input` is the input of the tool call that asks, if known.
/// `tools` are the wire names of Bcode's own tools.
#[must_use]
pub fn read_ask(request: &Value, input: Option<&Value>, tools: &[String]) -> Option<Ask> {
    let action = request["action"].as_str()?;
    let resources: Vec<&str> = request["resources"]
        .as_array()?
        .iter()
        .filter_map(Value::as_str)
        .collect();
    let mut input = input
        .or_else(|| request["metadata"].get("input"))
        .filter(|input| input.is_object())
        .cloned()
        .unwrap_or_else(|| json!({}));
    // What OpenCode checked counts, not what the call names it.
    match action {
        "edit" | "read" => {
            if let Some(input) = input.as_object_mut() {
                input.remove("path");
                input.remove("paths");
                if let [path] = resources[..] {
                    input.insert("path".to_owned(), json!(path));
                } else {
                    input.insert("paths".to_owned(), json!(resources));
                }
            }
        }
        // The pattern is what OpenCode checked. Bcode's rules are about paths.
        "glob" | "grep" => {
            // Without one, OpenCode searches the working directory.
            let path = &request["metadata"]["path"];
            input["path"] = if path.is_null() {
                json!(".")
            } else {
                path.clone()
            };
            input["resources"] = json!(resources);
        }
        "webfetch" => {
            if let [url] = resources[..] {
                input["url"] = json!(url);
            }
        }
        // A script that runs a command has it in its code, and may name another one here.
        "shell" if input["command"].is_string() && input["code"].is_null() => {}
        "shell" => {
            if let Some(input) = input.as_object_mut() {
                input.remove("command");
            }
            input["resources"] = json!(resources);
        }
        _ => input["resources"] = json!(resources),
    }
    // Only a tool that Bcode offers may carry its prefix, which lets it pass without a question.
    let own = action
        .strip_prefix(BRIDGE_TOOL_PREFIX)
        .is_none_or(|tool| tools.iter().any(|name| name == tool));
    let tool_name = if own {
        action.to_owned()
    } else {
        format!("mcp:{action}")
    };
    if tool_name.is_empty()
        || tool_name.len() > MAX_HARNESS_ID_BYTES
        || tool_name.trim() != tool_name
        || tool_name.chars().any(char::is_control)
    {
        return None;
    }
    let what = input["command"]
        .as_str()
        .filter(|_| action == "shell")
        .map_or_else(|| resources.join(", "), str::to_owned);
    Some(Ask {
        summary: if what.is_empty() || what == "*" {
            tool_name.clone()
        } else {
            format!("{tool_name}: {what}")
        },
        tool_name,
        input_json: serde_json::to_string(&input).ok()?,
        action: action.to_owned(),
        resources: resources.into_iter().map(str::to_owned).collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_strictest_verdict_counts_for_all_resources() {
        let rule = |action: &str, resource: &str, effect: &str| json!({"action": action, "resource": resource, "effect": effect});
        let rules = [
            rule("*", "*", "allow"),
            rule("edit", "secret/*", "deny"),
            rule("edit", "secret/open.txt", "allow"),
            rule("edit", "*.lock", "ask"),
            rule("edit", "*.new", "unknown"),
            rule("edit", "notes *", "deny"),
        ];
        for (resources, expected) in [
            (vec!["a.txt"], Verdict::Allow),
            (vec!["secret/a"], Verdict::Deny),
            (vec!["secret\\a"], Verdict::Deny),
            // On some systems this is the same file.
            (vec!["Secret/a"], Verdict::Deny),
            (vec!["secret/open.txt"], Verdict::Allow),
            (vec!["a.txt", "secret/a"], Verdict::Deny),
            (vec!["a.txt", "Cargo.lock"], Verdict::Ask),
            (vec!["a.new"], Verdict::Ask),
            (vec!["notes"], Verdict::Deny),
            (vec![], Verdict::Ask),
        ] {
            let resources: Vec<String> = resources.into_iter().map(str::to_owned).collect();
            assert_eq!(
                verdict(&rules, "edit", &resources),
                expected,
                "{resources:?}"
            );
        }
        assert_eq!(verdict(&[], "edit", &["a".to_owned()]), Verdict::Ask);
    }

    #[test]
    fn a_request_names_what_opencode_checked() {
        let ask = |request: Value, input: Option<&Value>| read_ask(&request, input, &["a".into()]);
        let edit = ask(
            json!({"action": "edit", "resources": ["b.txt"]}),
            Some(&json!({"path": "a.txt", "paths": ["a.txt"], "newString": "x"})),
        )
        .unwrap();
        assert_eq!(edit.tool_name, "edit");
        assert_eq!(edit.input_json, r#"{"newString":"x","path":"b.txt"}"#);

        let several = ask(json!({"action": "edit", "resources": ["a", "b"]}), None).unwrap();
        assert_eq!(several.input_json, r#"{"paths":["a","b"]}"#);

        let search = json!({
            "action": "grep", "resources": ["TODO"], "metadata": {"path": "secret"},
        });
        let grep = ask(search, Some(&json!({"path": "public", "pattern": "TODO"}))).unwrap();
        let grep: Value = serde_json::from_str(&grep.input_json).unwrap();
        assert_eq!(grep["path"], "secret");
        let glob = ask(json!({"action": "glob", "resources": ["*"]}), None).unwrap();
        assert_eq!(glob.input_json, r#"{"path":".","resources":["*"]}"#);

        // The command of a script is not what else the script's call says.
        let nested = ask(
            json!({"action": "shell", "resources": [":", "rm x"]}),
            Some(&json!({"code": "tools.shell(...)", "command": "ls"})),
        )
        .unwrap();
        assert!(!nested.input_json.contains("ls\""), "{nested:?}");
        assert_eq!(nested.summary, "shell: :, rm x");

        let own = ask(json!({"action": "bcode-tools_a", "resources": ["*"]}), None).unwrap();
        assert_eq!(own.tool_name, "bcode-tools_a");
        let foreign = ask(json!({"action": "bcode-tools_b", "resources": ["*"]}), None).unwrap();
        assert_eq!(foreign.tool_name, "mcp:bcode-tools_b");
    }
}

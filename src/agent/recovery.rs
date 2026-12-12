//! What went wrong with a failed call, in terms the model can act on, and
//! which failures are worth one more try without asking the model.

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Failure {
    InvalidInput,
    MissingTool,
    NotFound,
    StaleFile,
    Timeout,
    RateLimit,
    Network,
    Permission,
    Interrupted,
    /// A command's own failure, or anything not recognized.
    Other,
}

/// Tools whose failure text is atom's own, not a program's output.
fn speaks_for_itself(name: &str) -> bool {
    matches!(name, "bash" | "elevate" | "python" | "task" | "agent" | "peer")
        || name.starts_with("my_")
        || crate::plugins::is_tool(name)
        || crate::mcp::is_mcp(name)
}

pub fn classify(name: &str, out: &str) -> Failure {
    let head: String = out.chars().take(400).collect::<String>().to_lowercase();
    let has = |words: &[&str]| words.iter().any(|w| head.contains(w));
    if has(&["interrupted", "cancelled by the user"]) {
        return Failure::Interrupted;
    }
    if speaks_for_itself(name) {
        return Failure::Other;
    }
    if has(&["invalid json arguments", "expected object", "old_string not found", "old_string matches", "give old_string", "batch item", "expects "]) {
        Failure::InvalidInput
    } else if has(&["unknown tool", "is disabled", "unavailable tool", "batch unavailable"]) {
        Failure::MissingTool
    } else if has(&["changed on disk since"]) {
        Failure::StaleFile
    } else if has(&["permission denied", "operation not permitted", "read-only file system", "access is denied"]) {
        Failure::Permission
    } else if has(&["timed out", "timeout", "deadline exceeded"]) {
        Failure::Timeout
    } else if has(&["429", "rate limit", "too many requests"]) {
        Failure::RateLimit
    } else if has(&["connection reset", "connection refused", "connection closed", "forcibly closed", "connection aborted", "connection was aborted", "disconnected", "temporarily unavailable", "broken pipe", "unexpected eof", " 502", " 503", " 504", "dns"]) {
        Failure::Network
    } else if has(&["no such file", "not found", "does not exist", "cannot find"]) {
        Failure::NotFound
    } else {
        Failure::Other
    }
}

impl Failure {
    pub fn label(self) -> &'static str {
        match self {
            Failure::InvalidInput => "invalid input",
            Failure::MissingTool => "missing tool",
            Failure::NotFound => "not found",
            Failure::StaleFile => "stale file",
            Failure::Timeout => "timeout",
            Failure::RateLimit => "rate limit",
            Failure::Network => "network",
            Failure::Permission => "permission denied",
            Failure::Interrupted => "interrupted",
            Failure::Other => "failed",
        }
    }

    /// One useful next step for the model, if there is one worth the tokens.
    pub fn advice(self, name: &str) -> Option<&'static str> {
        Some(match (self, name) {
            (Failure::InvalidInput, "edit") => "copy old_string exactly from the text shown, with enough context to match once",
            (Failure::InvalidInput, _) => "fix the arguments instead of resending the same call",
            (Failure::MissingTool, _) => "use one of the tools you have",
            (Failure::NotFound, _) => "check the path with glob before trying again",
            (Failure::StaleFile, _) => "work from the current text shown, or read the file again",
            (Failure::Timeout, _) => "narrow the request, or run long work in the background",
            (Failure::RateLimit | Failure::Network, _) => "atom already retried; use another source or do other work first",
            (Failure::Permission, _) => "use a path you can write, or ask the user",
            (Failure::Interrupted | Failure::Other, _) => return None,
        })
    }

    /// Worth retrying a read-only call without asking the model.
    pub fn transient(self) -> bool {
        matches!(self, Failure::Timeout | Failure::RateLimit | Failure::Network)
    }
}

/// A wait the failure text asks for ("retry after 3s", "Retry-After: 3"), capped.
pub fn retry_after(out: &str) -> Option<std::time::Duration> {
    let low = out.to_lowercase();
    let at = low.find("retry after").or_else(|| low.find("retry-after"))?;
    let secs: String = low[at + 11..].chars().skip_while(|c| !c.is_ascii_digit()).take_while(|c| c.is_ascii_digit()).collect();
    let secs: u64 = secs.parse().ok()?;
    Some(std::time::Duration::from_secs(secs.min(10)))
}

/// The same call failing the same way: tool, input with whitespace in
/// strings normalized, and failure category.
pub fn signature(name: &str, input: &serde_json::Value, f: Failure) -> String {
    fn norm(v: &serde_json::Value) -> serde_json::Value {
        match v {
            serde_json::Value::String(s) => s.split_whitespace().collect::<Vec<_>>().join(" ").into(),
            serde_json::Value::Array(a) => a.iter().map(norm).collect(),
            serde_json::Value::Object(o) => o.iter().map(|(k, v)| (k.clone(), norm(v))).collect(),
            v => v.clone(),
        }
    }
    format!("{name}{}{f:?}", norm(input))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn classifies_failures_and_leaves_command_output_alone() {
        assert_eq!(classify("edit", "old_string not found in a.rs (it must match exactly)"), Failure::InvalidInput);
        assert_eq!(classify("read", "src/x.rs: No such file or directory (os error 2)"), Failure::NotFound);
        assert_eq!(classify("edit", "a.rs changed on disk since you last read/edited it"), Failure::StaleFile);
        assert_eq!(classify("fetch", "HTTP 429 Too Many Requests; retry after 2s"), Failure::RateLimit);
        assert_eq!(classify("fetch", "request timed out after 30s"), Failure::Timeout);
        // Windows words a dropped connection differently.
        let win = "http://127.0.0.1:1/x: io: An established connection was aborted by the software in your host machine. (os error 10053)";
        assert_eq!(classify("fetch", win), Failure::Network);
        assert_eq!(classify("fetch", "io: An existing connection was forcibly closed by the remote host. (os error 10054)"), Failure::Network);
        assert_eq!(classify("write", "/etc/x: Permission denied (os error 13)"), Failure::Permission);
        assert_eq!(classify("bash", "error: test parse::x ... timed out; file not found"), Failure::Other);
        assert_eq!(classify("bash", "interrupted"), Failure::Interrupted);
        assert!(Failure::Network.transient() && !Failure::NotFound.transient());
        assert_eq!(retry_after("429: retry after 3 seconds"), Some(std::time::Duration::from_secs(3)));
        assert_eq!(retry_after("Retry-After: 120"), Some(std::time::Duration::from_secs(10)));
        assert_eq!(retry_after("nope"), None);
        let a = signature("grep", &json!({"pattern": "fn  x", "path": "src"}), Failure::NotFound);
        let b = signature("grep", &json!({"pattern": "fn x ", "path": "src"}), Failure::NotFound);
        assert_eq!(a, b);
        assert_ne!(a, signature("grep", &json!({"pattern": "fn x", "path": "src"}), Failure::Timeout));
    }
}

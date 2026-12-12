use super::*;
const CHECKS: [&str; 12] = [
    "cargo test",
    "cargo check",
    "cargo clippy",
    "cargo fmt",
    "npm test",
    "npm run lint",
    "pnpm test",
    "go test",
    "pytest",
    "python -m pytest",
    "make test",
    "bun test",
];
fn load(cwd: &Path) -> Value {
    fs::read(memory_file(cwd).with_extension("checks"))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .filter(Value::is_object)
        .unwrap_or(json!({}))
}
pub fn learn_check(cwd: &Path, cmd: &str, ok: bool) {
    let Some(&key) = CHECKS.iter().find(|k| {
        cmd.trim()
            .strip_prefix(**k)
            .is_some_and(|s| s.is_empty() || s.starts_with(' '))
    }) else {
        return;
    };
    let _lock = MEMORY_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut counts = load(cwd);
    let field = if ok { "passed" } else { "failed" };
    let n = counts[key][field].as_u64().unwrap_or(0);
    counts[key][field] = json!(n.saturating_add(1));
    if fs::create_dir_all(memory_dir()).is_ok() {
        let _ = crate::config::write_private(
            &memory_file(cwd).with_extension("checks"),
            counts.to_string().as_bytes(),
        );
    }
}
pub fn patterns(cwd: &Path) -> String {
    let counts = load(cwd);
    let mut lines = vec![];
    for key in CHECKS {
        let fail = counts[key]["failed"].as_u64().unwrap_or(0);
        let pass = counts[key]["passed"].as_u64().unwrap_or(0);
        if fail >= 2 || pass >= 2 {
            lines.push(format!("{key} · {pass} passed, {fail} failed historically"))
        }
    }
    let root = memory_repo_root(cwd);
    for file in [
        ".editorconfig",
        "rustfmt.toml",
        ".rustfmt.toml",
        ".prettierrc",
        "biome.json",
        "ruff.toml",
    ] {
        if root.join(file).is_file() {
            lines.push(format!("Follow project formatting in {file}"))
        }
    }
    if lines.is_empty() {
        return String::new();
    }
    format!(
        "\n\n# Project patterns (historical, verify again)\n{}",
        lines.join("\n")
    )
}

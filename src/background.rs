use crate::Res;
#[cfg(unix)]
mod native;

pub fn run(args: &[String]) -> Res<()> {
    let [op, name] = args else {
        return Err("atom background NAME | atom background list | atom attach NAME".into());
    };
    if name.is_empty()
        || name.len() > 48
        || !name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
    {
        return Err("Use a short name with letters, digits, - or _".into());
    }
    #[cfg(unix)]
    return native::run(op, name).map_err(|e| format!("session {name}: {e}"));
    #[cfg(not(unix))]
    tmux(op, name)
}

#[cfg(not(unix))]
fn tmux(op: &str, name: &str) -> Res<()> {
    let mut cmd = std::process::Command::new("tmux");
    cmd.args(["-L", "atom", "-f", "/dev/null"]);
    let target = format!("atom-{name}");
    let start = op == "background" && name != "list";
    if start {
        cmd.args([
            "new-session",
            "-d",
            "-x",
            "110",
            "-y",
            "32",
            "-s",
            &target,
            "-c",
        ])
        .arg(std::env::current_dir().map_err(|e| e.to_string())?)
        .arg("env")
        .arg(std::env::current_exe().map_err(|e| e.to_string())?);
    } else if op == "attach" {
        cmd.args(["attach-session", "-t", &format!("={target}")]);
    } else {
        let result = cmd
            .args([
                "list-sessions",
                "-F",
                "#{session_name}  ·  #{session_attached} attached",
            ])
            .output()
            .map_err(|e| format!("tmux: {e}"))?;
        if result.status.success() {
            for l in String::from_utf8_lossy(&result.stdout).lines() {
                if let Some(n) = l.strip_prefix("atom-") {
                    println!("{n}")
                }
            }
        } else {
            println!("No running sessions")
        }
        return Ok(());
    }
    let status = cmd.status().map_err(|e| format!("tmux required: {e}"))?;
    if !status.success() {
        return Err("tmux failed · atom background list shows running sessions".into());
    }
    if start {
        println!("atom attach {name}  ·  Ctrl+B then D detaches")
    }
    Ok(())
}

use crate::{Res, config, tools};
use std::{
    fs,
    path::Path,
    process::{Command, Stdio},
    time::Instant,
};
fn git(dir: &Path, args: &[&str]) -> Res<Vec<u8>> {
    let o = Command::new("git")
        .current_dir(dir)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| e.to_string())?;
    if !o.status.success() {
        return Err(String::from_utf8_lossy(&o.stderr).into_owned());
    }
    Ok(o.stdout)
}
fn write(p: &Path, b: &[u8]) -> Res<()> {
    config::write_private(p, b).map_err(|e| e.to_string())
}
fn clean(root: &Path) -> Res<Vec<u8>> {
    if !git(root, &["rev-parse", "--show-prefix"])?
        .trim_ascii()
        .is_empty()
        || !git(root, &["status", "--porcelain"])?.is_empty()
    {
        return Err("Run from a clean Git repository root".into());
    }
    git(root, &["rev-parse", "HEAD"])
}
fn patch(dir: &Path, base: &str) -> Res<Vec<u8>> {
    git(dir, &["add", "-N", "--", "."])?;
    git(dir, &["diff", "--no-ext-diff", "--binary", base, "--", "."])
}
fn apply(root: &Path, file: &Path) -> Res<()> {
    let path = file.to_str().ok_or("invalid path")?;
    git(root, &["apply", "--check", path])?;
    git(root, &["apply", path])?;
    Ok(())
}
const USAGE: &str = "atom race --auto 'benchmark command' 'task'  (two auto-approved workers, trusted repos only) | atom race show ID | atom race apply ID 1|2";
pub fn run(args: &[String]) -> Res<String> {
    let root = std::env::current_dir().map_err(|e| e.to_string())?;
    let races = config::data_dir().join("races");
    if let [op, id, ..] = args
        && matches!(op.as_str(), "show" | "apply")
        && !id.is_empty()
        && id.bytes().all(|c| c.is_ascii_digit())
    {
        let dir = races.join(id);
        let read = |name: &str| fs::read_to_string(dir.join(name)).map_err(|e| e.to_string());
        if op == "show" {
            return read("report");
        }
        let n = args
            .get(2)
            .filter(|n| matches!(n.as_str(), "1" | "2"))
            .ok_or(USAGE)?;
        if read("root")? != root.to_string_lossy() || clean(&root)? != read("base")?.as_bytes() {
            return Err("Original clean checkout and HEAD required".into());
        }
        apply(&root, &dir.join(format!("{n}.patch")))?;
        return Ok(format!(
            "Applied candidate {n} · review with git status and git diff"
        ));
    }
    let [flag, bench, task] = args else {
        return Err(USAGE.into());
    };
    if flag != "--auto" || bench.trim().is_empty() || task.trim().is_empty() {
        return Err(USAGE.into());
    }
    let base = String::from_utf8(clean(&root)?).map_err(|e| e.to_string())?;
    let id = config::now_ms().to_string();
    let dir = races.join(&id);
    if dir.starts_with(&root) {
        return Err("Race data must be outside the repository".into());
    }
    fs::create_dir_all(&races)
        .and_then(|_| fs::create_dir(&dir))
        .map_err(|e| e.to_string())?;
    write(&dir.join("base"), base.as_bytes())?;
    write(&dir.join("root"), root.to_string_lossy().as_bytes())?;
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let strategies = [
        "Prefer a minimal, focused change.",
        "Explore an alternative design focused on maintainability and performance.",
    ];
    let mut report = format!("Trial {id} · {}", dir.display());
    for n in 1..=2 {
        let tree = dir.join(n.to_string());
        git(
            &root,
            &[
                "worktree",
                "add",
                "--detach",
                tree.to_str().ok_or("invalid path")?,
                base.trim(),
            ],
        )?;
    }
    let workers: Vec<_> = strategies
        .iter()
        .enumerate()
        .map(|(i, strategy)| {
            let tree = dir.join((i + 1).to_string());
            let task =
                format!("{task}\n{strategy} Work only in this worktree. Leave edits uncommitted.");
            let exe = exe.clone();
            std::thread::spawn(move || {
                Command::new(exe)
                    .current_dir(tree)
                    .args(["--no-plugins", "-p", &task])
                    .stdin(Stdio::null())
                    .output()
            })
        })
        .collect();
    let results: Vec<_> = workers
        .into_iter()
        .map(|w| w.join().ok().and_then(Result::ok))
        .collect();
    for (i, result) in results.into_iter().enumerate() {
        let n = i + 1;
        let tree = dir.join(n.to_string());
        let Some(out) = result else {
            report += &format!("\n{n} · worker unavailable");
            continue;
        };
        write(
            &dir.join(format!("{n}.log")),
            &[out.stdout, out.stderr].concat(),
        )?;
        if !out.status.success() {
            report += &format!("\n{n} · worker failed");
            continue;
        }
        let diff = patch(&tree, base.trim())?;
        if diff.is_empty() {
            report += &format!("\n{n} · no changes");
            continue;
        }
        let (shell, flags, _) = tools::shell();
        let now = Instant::now();
        let test = Command::new(shell)
            .args(flags)
            .arg(bench)
            .current_dir(&tree)
            .stdin(Stdio::null())
            .output()
            .map_err(|e| e.to_string())?;
        let elapsed = now.elapsed();
        let unchanged = patch(&tree, base.trim())? == diff;
        write(
            &dir.join(format!("{n}.bench")),
            &[test.stdout, test.stderr].concat(),
        )?;
        let status = if !unchanged {
            "benchmark changed files"
        } else if !test.status.success() {
            "failed"
        } else {
            write(&dir.join(format!("{n}.patch")), &diff)?;
            "passed"
        };
        report += &format!(
            "\n{n} · {status} · {:.2}s · {} patch bytes",
            elapsed.as_secs_f64(),
            diff.len()
        );
    }
    report += &format!("\nReview logs and patches before atom race apply {id} N");
    write(&dir.join("report"), report.as_bytes())?;
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn patch_includes_new_files() {
        let d = std::env::temp_dir().join(format!("atom-race-test-{}", std::process::id()));
        fs::create_dir(&d).unwrap();
        git(&d, &["init"]).unwrap();
        git(
            &d,
            &[
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "--allow-empty",
                "-m",
                "base",
            ],
        )
        .unwrap();
        fs::write(d.join("new"), "ok").unwrap();
        let diff = patch(&d, "HEAD").unwrap();
        git(&d, &["reset", "--hard"]).unwrap();
        write(&d.join("trial.patch"), &diff).unwrap();
        apply(&d, &d.join("trial.patch")).unwrap();
        assert_eq!(fs::read_to_string(d.join("new")).unwrap(), "ok");
        assert!(apply(&d, &d.join("trial.patch")).is_err());
        fs::remove_dir_all(d).unwrap();
    }
}

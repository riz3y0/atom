//! Skills: folders with a SKILL.md (Claude Code's format) that teach the model
//! a way of working. Only each skill's name and one-line description go in the
//! system prompt; the model loads a skill's text with the `skill` tool when a
//! task calls for it, so an unused skill costs one line, not its whole text.

use crate::Res;
use crate::config;
use serde_json::{Value, json};
use std::borrow::Cow;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

pub struct Skill {
    pub name: String,
    pub desc: String,
    /// Its folder; empty for a skill that ships inside atom or a mod.
    pub dir: PathBuf,
    text: Option<Cow<'static, str>>,
    /// The mod it comes from.
    from: Option<String>,
}

/// Skills that ship inside atom. An installed skill with the same name replaces one.
const BUNDLED: [&str; 14] = [
    include_str!("../skills/atom-code/SKILL.md"),
    include_str!("../skills/atom-frontend/SKILL.md"),
    include_str!("../skills/atom-debug/SKILL.md"),
    include_str!("../skills/atom-test/SKILL.md"),
    include_str!("../skills/atom-review/SKILL.md"),
    include_str!("../skills/atom-refactor/SKILL.md"),
    include_str!("../skills/atom-docs/SKILL.md"),
    include_str!("../skills/atom-api/SKILL.md"),
    include_str!("../skills/atom-security/SKILL.md"),
    include_str!("../skills/atom-perf/SKILL.md"),
    include_str!("../skills/atom-git/SKILL.md"),
    include_str!("../skills/atom-plan/SKILL.md"),
    include_str!("../skills/atom-mods/SKILL.md"),
    include_str!("../skills/atom-configure/SKILL.md"),
];

/// Suggested skills: (name, GitHub repo, folder in the repo, what it does).
pub const SUGGESTED: [(&str, &str, &str, &str); 5] = [
    ("taste-skill", "Leonxlnx/taste-skill", "skills/taste-skill", "art direction for frontends, so they don't look AI-generated"),
    ("impeccable", "pbakaus/impeccable", ".claude/skills/impeccable", "designs, critiques and polishes interfaces"),
    ("humanizer", "blader/humanizer", "", "removes the signs of AI-generated writing from text"),
    ("ponytail", "DietrichGebert/ponytail", "skills/ponytail", "the smallest change that fully solves the task"),
    ("caveman", "JuliusBrussee/caveman", "skills/caveman", "terse replies that keep every technical fact"),
];

/// Where skills live, first match wins: the project's, then atom's, then Claude Code's.
fn roots(cwd: &Path) -> Vec<PathBuf> {
    let mut r = vec![cwd.join(".atom/skills"), cwd.join(".claude/skills"), dir()];
    r.push(config::home().join(".claude/skills"));
    r
}

/// atom's own skills folder, where `atom skills add` installs.
pub fn dir() -> PathBuf {
    config::config_dir().join("skills")
}

/// The `name` and `description` from SKILL.md's front matter.
fn front(text: &str) -> (Option<String>, String) {
    let mut lines = text.lines();
    if lines.next().map(str::trim) != Some("---") {
        return (None, String::new());
    }
    let (mut name, mut desc, mut key) = (None, String::new(), "");
    for l in lines {
        if l.trim() == "---" {
            break;
        }
        let unquote = |s: &str| s.trim().trim_matches('"').trim_matches('\'').to_string();
        if !l.starts_with(' ') && !l.starts_with('\t') {
            if let Some((k, v)) = l.split_once(':') {
                key = if k == "name" || k == "description" { k } else { "" };
                let v = v.trim();
                let folded = v.is_empty() || v.starts_with('>') || v.starts_with('|');
                match key {
                    "name" => name = Some(unquote(v)),
                    "description" if !folded => desc = unquote(v),
                    _ => {}
                }
            }
        } else if key == "description" {
            if !desc.is_empty() {
                desc.push(' ');
            }
            desc.push_str(l.trim());
        }
    }
    (name.filter(|n| !n.is_empty()), desc)
}

fn body(text: &str) -> &str {
    let Some(rest) = text.strip_prefix("---") else { return text };
    rest.find("\n---").map_or(text, |i| rest[i + 4..].trim_start_matches(['-', '\r', '\n']))
}

pub fn installed(cwd: &Path) -> Vec<Skill> {
    let mut out: Vec<Skill> = vec![];
    for root in roots(cwd) {
        let Ok(rd) = fs::read_dir(&root) else { continue };
        let mut dirs: Vec<PathBuf> = rd.flatten().map(|e| e.path()).filter(|p| p.join("SKILL.md").is_file()).collect();
        dirs.sort();
        for d in dirs {
            let Ok(t) = fs::read_to_string(d.join("SKILL.md")) else { continue };
            let (name, desc) = front(&t);
            let name = name.unwrap_or_else(|| d.file_name().unwrap_or_default().to_string_lossy().into_owned());
            if !out.iter().any(|s| s.name == name) {
                out.push(Skill { name, desc, dir: d, text: None, from: None });
            }
        }
    }
    out
}

/// Every skill the model can load: the installed ones, atom's own, then those of mods.
pub fn all(cwd: &Path) -> Vec<Skill> {
    let mut out = installed(cwd);
    for t in BUNDLED {
        let (Some(name), desc) = front(t) else { continue };
        if !out.iter().any(|s| s.name == name) {
            out.push(Skill { name, desc, dir: PathBuf::new(), text: Some(t.into()), from: None });
        }
    }
    for (name, (id, s)) in &crate::mods::session().skills {
        if !out.iter().any(|s| s.name == *name) {
            out.push(Skill { name: name.clone(), desc: s.description.clone(), dir: PathBuf::new(), text: Some(s.text.clone().into()), from: Some(id.clone()) });
        }
    }
    out
}

/// Starts the skills in the system prompt, where they come last.
pub const HEADER: &str = "\n\n# Skills\nExpert guides for a kind of work. ";

/// The system prompt's list of skills: one line each.
pub fn prompt_section(cwd: &Path) -> String {
    let list = all(cwd);
    let mut s = String::from(HEADER);
    s.push_str(
        "When a substantial task matches one, load it with `skill` before you start and follow it: one is usually enough, two at most, each once. Skip them for small or routine changes and questions. The user's request and the project's conventions win over a skill.",
    );
    // atom's own and those of mods always stay on the list, however many are installed.
    let own = list.iter().filter(|k| k.text.is_some()).count();
    for k in list.iter().filter(|k| k.text.is_none()).take(40usize.saturating_sub(own)).chain(list.iter().filter(|k| k.text.is_some())) {
        let d = if k.desc.chars().count() > 84 {
            let short: String = k.desc.chars().take(83).collect();
            format!("{}…", short.rsplit_once(' ').map_or(short.as_str(), |(prefix, _)| prefix))
        } else {
            k.desc.clone()
        };
        s += &format!("\n- {}: {d}", k.name);
    }
    s
}

pub fn def() -> Value {
    json!({
        "name": "skill",
        "description": "Load a skill's instructions by name, e.g. atom-code or atom-frontend (the skills are listed in the system prompt). Load it once, before the work it covers.",
        "input_schema": {"type": "object", "properties": {"name": {"type": "string"}}, "required": ["name"]},
    })
}

pub fn load(i: &Value, cwd: &Path) -> Res<String> {
    let name = i["name"].as_str().unwrap_or("").trim();
    let list = all(cwd);
    // `frontend` is close enough to `atom-frontend`.
    let Some(k) = list.iter().find(|s| s.name == name).or_else(|| list.iter().find(|s| s.name.strip_prefix("atom-").is_some_and(|n| n == name))) else {
        return Err(format!("no skill `{name}`; available: {}", list.iter().map(|s| s.name.as_str()).collect::<Vec<_>>().join(", ")));
    };
    if let Some(t) = &k.text {
        let owner = k.from.as_ref().map_or("atom".into(), |id| format!("the mod {id}"));
        return Ok(format!("[skill {}, part of {owner}]\n{}", k.name, body(t).trim()));
    }
    let t = fs::read_to_string(k.dir.join("SKILL.md")).map_err(|e| e.to_string())?;
    let mut files = vec![];
    walk(&k.dir, &k.dir, &mut files);
    files.retain(|f| f != "SKILL.md");
    let mut s = format!("[skill {} from {}]\n{}", k.name, k.dir.display(), body(&t).trim());
    if !files.is_empty() {
        let n = files.len();
        files.truncate(60);
        s += &format!("\n\n[files in {} ({n}); read them when the skill refers to them]\n{}", k.dir.display(), files.join("\n"));
    }
    Ok(s)
}

/// Text files under a skill folder, relative, sorted.
fn walk(root: &Path, d: &Path, out: &mut Vec<String>) {
    let Ok(rd) = fs::read_dir(d) else { return };
    let mut es: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
    es.sort();
    for p in es {
        let name = p.file_name().unwrap_or_default().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        if p.is_dir() {
            walk(root, &p, out);
        } else if matches!(p.extension().and_then(|e| e.to_str()), Some("md" | "txt" | "py" | "sh" | "js" | "mjs" | "ts" | "json" | "yaml" | "yml" | "css" | "html")) {
            out.push(p.strip_prefix(root).unwrap_or(&p).to_string_lossy().replace('\\', "/"));
        }
    }
}

// ---- `atom skills` ----

pub fn cli(args: &[String]) -> Res<()> {
    match args.first().map(String::as_str) {
        None | Some("list") => {
            print!("{}", listing(&std::env::current_dir().unwrap_or_default()));
            Ok(())
        }
        Some("add") if args.len() > 1 => {
            let picks: Vec<String> = if args[1] == "--suggested" { SUGGESTED.iter().map(|s| s.0.to_string()).collect() } else { args[1..].to_vec() };
            for p in picks {
                let (repo, sub) = source(&p)?;
                let name = install(&repo, &sub)?;
                println!("installed {name} from github.com/{repo}");
            }
            Ok(())
        }
        Some("remove") if args.len() == 2 => {
            let d = dir().join(&args[1]);
            if !d.join("SKILL.md").is_file() {
                return Err(format!("no skill {} in {}", args[1], dir().display()));
            }
            fs::remove_dir_all(&d).map_err(|e| e.to_string())?;
            println!("removed {}", args[1]);
            Ok(())
        }
        Some("search") if args.len() > 1 => search(&args[1..].join(" ")),
        _ => Err("usage: atom skills [list | add NAME|OWNER/REPO[/PATH]|--suggested | remove NAME | search WORDS]".into()),
    }
}

/// Installed and suggested skills, for `atom skills` and `/skills`.
pub fn listing(cwd: &Path) -> String {
    let list = installed(cwd);
    let mut s = String::from("part of atom:\n");
    for k in all(cwd).iter().filter(|k| k.text.is_some()) {
        let from = k.from.as_ref().map(|id| format!(" (mod {id})")).unwrap_or_default();
        s += &format!("{:<20} {}{from}\n", k.name, k.desc);
    }
    s += if list.is_empty() { "\nnone installed\n" } else { "\ninstalled:\n" };
    for k in &list {
        let d: String = k.desc.chars().take(90).collect();
        s += &format!("{:<20} {d}\n  {}\n", k.name, k.dir.display());
    }
    // A skill may install under its own name (taste-skill is design-taste-frontend): match the source too.
    let from = |k: &Skill, repo: &str| fs::read_to_string(k.dir.join(".source")).is_ok_and(|s| s.starts_with(&format!("https://github.com/{repo} ")));
    let missing: Vec<_> = SUGGESTED.iter().filter(|g| !list.iter().any(|k| k.name == g.0 || from(k, g.1))).collect();
    if !missing.is_empty() {
        s += "\nsuggested (atom skills add NAME, or --suggested for all):\n";
        for (n, repo, _, what) in missing {
            s += &format!("{n:<20} {what} (github.com/{repo})\n");
        }
    }
    s += "\nfind more: atom skills search WORDS\n";
    s
}

/// A suggested name, `owner/repo[/path]`, or a GitHub URL, as (repo, folder).
fn source(s: &str) -> Res<(String, String)> {
    if let Some(g) = SUGGESTED.iter().find(|g| g.0 == s) {
        return Ok((g.1.to_string(), g.2.to_string()));
    }
    let s = s.trim_start_matches("https://").trim_start_matches("github.com/").trim_end_matches('/');
    let parts: Vec<&str> = s.split('/').collect();
    if parts.len() < 2 || parts[..2].iter().any(|p| p.is_empty()) {
        return Err(format!("`{s}` is neither a suggested skill nor owner/repo[/path]"));
    }
    // github.com/o/r/tree/<branch>/<path>: drop the tree/<branch> part.
    let rest = if parts.get(2) == Some(&"tree") { parts.get(4..).unwrap_or(&[]) } else { &parts[2..] };
    Ok((format!("{}/{}", parts[0], parts[1]), rest.join("/")))
}

fn git(dir: &Path, args: &[&str]) -> Res<String> {
    let o = Command::new("git").arg("-C").arg(dir).args(args).output().map_err(|e| format!("git: {e} (installing skills needs git)"))?;
    if !o.status.success() {
        return Err(format!("git {}: {}", args.join(" "), String::from_utf8_lossy(&o.stderr).trim()));
    }
    Ok(String::from_utf8_lossy(&o.stdout).trim().to_string())
}

/// Fetch only the skill's folder (sparse checkout) and copy it into atom's skills.
fn install(repo: &str, sub: &str) -> Res<String> {
    let tmp = std::env::temp_dir().join(format!("atom-skill-{}-{}", std::process::id(), config::now_ms()));
    let _ = fs::remove_dir_all(&tmp);
    let r = (|| {
        let url = format!("https://github.com/{repo}");
        let o = Command::new("git")
            .args(["clone", "--quiet", "--depth", "1", "--filter=blob:none", "--sparse", &url])
            .arg(&tmp)
            .output()
            .map_err(|e| format!("git: {e} (installing skills needs git)"))?;
        if !o.status.success() {
            return Err(format!("git clone {url}: {}", String::from_utf8_lossy(&o.stderr).trim()));
        }
        let mut found = tmp.join(sub);
        if !sub.is_empty() {
            git(&tmp, &["sparse-checkout", "set", sub])?;
        }
        if !found.join("SKILL.md").is_file() {
            // No path given and no SKILL.md at the root: look through the repo.
            git(&tmp, &["sparse-checkout", "disable"])?;
            let mut all = vec![];
            walk(&tmp, &tmp, &mut all);
            let skills: Vec<&String> = all.iter().filter(|f| f.ends_with("SKILL.md") && !f.contains("/.")).collect();
            match skills.as_slice() {
                [one] => found = tmp.join(one.trim_end_matches("SKILL.md")),
                [] => return Err(format!("no SKILL.md in github.com/{repo}/{sub}")),
                many => {
                    let opts: Vec<String> = many.iter().take(12).map(|f| format!("  atom skills add {repo}/{}", f.trim_end_matches("/SKILL.md"))).collect();
                    return Err(format!("github.com/{repo} has {} skills; pick one:\n{}", many.len(), opts.join("\n")));
                }
            }
        }
        let t = fs::read_to_string(found.join("SKILL.md")).map_err(|e| e.to_string())?;
        let fallback = found.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| repo.rsplit('/').next().unwrap_or("skill").to_string());
        let name: String = front(&t).0.unwrap_or(fallback).chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '-' }).collect();
        let dest = dir().join(&name);
        let _ = fs::remove_dir_all(&dest);
        copy(&found, &dest)?;
        let sha = git(&tmp, &["rev-parse", "HEAD"]).unwrap_or_default();
        fs::write(dest.join(".source"), format!("https://github.com/{repo} {sub} {sha}\n")).map_err(|e| e.to_string())?;
        Ok(name)
    })();
    let _ = fs::remove_dir_all(&tmp);
    r
}

fn copy(from: &Path, to: &Path) -> Res<()> {
    fs::create_dir_all(to).map_err(|e| format!("{}: {e}", to.display()))?;
    for e in fs::read_dir(from).map_err(|e| e.to_string())?.flatten() {
        let (p, name) = (e.path(), e.file_name());
        if name == ".git" {
            continue;
        }
        if p.is_dir() {
            copy(&p, &to.join(&name))?;
        } else {
            fs::copy(&p, to.join(&name)).map_err(|e| format!("{}: {e}", p.display()))?;
        }
    }
    Ok(())
}

/// The public skill browser: GitHub repositories about agent skills, by stars.
fn search(q: &str) -> Res<()> {
    let url = format!("https://api.github.com/search/repositories?q={}+skill&sort=stars&per_page=15", q.split_whitespace().collect::<Vec<_>>().join("+"));
    let r = crate::api::shared_http().get(&url).set("accept", "application/vnd.github+json").call().map_err(|e| format!("GitHub search: {e}"))?;
    let v: Value = serde_json::from_str(&r.into_string().map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
    let items = v["items"].as_array().cloned().unwrap_or_default();
    if items.is_empty() {
        println!("nothing found for `{q}`");
    }
    for it in items {
        let d: String = it["description"].as_str().unwrap_or("").chars().take(90).collect();
        println!("{:<40} ★{:<7} {d}", it["full_name"].as_str().unwrap_or(""), it["stargazers_count"]);
    }
    println!("\ninstall: atom skills add OWNER/REPO[/PATH]");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn front_matter_and_sources() {
        let t = "---\nname: ponytail\ndescription: >\n  Lazy senior dev mode:\n  the smallest change.\nlicense: MIT\n---\n\n# Body\nhi";
        assert_eq!(front(t), (Some("ponytail".into()), "Lazy senior dev mode: the smallest change.".into()));
        assert_eq!(body(t), "# Body\nhi");
        assert_eq!(front("---\nname: \"x\"\ndescription: 'one line'\n---\n"), (Some("x".into()), "one line".into()));
        assert_eq!(source("ponytail").unwrap(), ("DietrichGebert/ponytail".into(), "skills/ponytail".into()));
        assert_eq!(source("https://github.com/o/r/tree/main/skills/x").unwrap(), ("o/r".into(), "skills/x".into()));
        assert_eq!(source("o/r").unwrap(), ("o/r".into(), String::new()));
        assert!(source("nope").is_err());
    }

    #[test]
    fn a_project_skill_is_listed_and_loads() {
        let cwd = std::env::temp_dir().join(format!("atom-skills-{}", std::process::id()));
        let d = cwd.join(".atom/skills/tidy");
        fs::create_dir_all(d.join("refs")).unwrap();
        fs::write(d.join("SKILL.md"), "---\nname: tidy\ndescription: keeps code tidy\n---\nDo X.").unwrap();
        fs::write(d.join("refs/more.md"), "more").unwrap();
        assert!(prompt_section(&cwd).contains("\n- tidy: keeps code tidy"));
        let out = load(&json!({"name": "tidy"}), &cwd).unwrap();
        assert!(out.contains("Do X.") && out.contains("refs/more.md") && !out.contains("description:"), "{out}");
        assert!(load(&json!({"name": "nope"}), &cwd).unwrap_err().contains("tidy"));
        let _ = fs::remove_dir_all(&cwd);
    }

    #[test]
    fn atoms_own_skills_ship_whole_and_an_installed_one_replaces_them() {
        let cwd = std::env::temp_dir().join(format!("atom-skills-own-{}", std::process::id()));
        let prompt = prompt_section(&cwd);
        for t in BUNDLED {
            let (name, desc) = front(t);
            let name = name.expect("a name");
            assert!(name.starts_with("atom-"), "{name}");
            // Longer descriptions would be cut in the prompt.
            assert!((40..=84).contains(&desc.chars().count()), "{name}: {} chars", desc.chars().count());
            assert!(prompt.contains(&format!("\n- {name}: {desc}")), "{name}");
            assert!(listing(&cwd).contains(&name));
            let out = load(&json!({"name": name}), &cwd).unwrap();
            assert!(out.contains("\n# ") && !out.contains("description:"), "{out}");
            assert!(out.len() < 8_000, "{name} is too long for a small window");
        }
        assert!(load(&json!({"name": "frontend"}), &cwd).unwrap().contains("[skill atom-frontend"));
        let d = cwd.join(".atom/skills/mine");
        fs::create_dir_all(&d).unwrap();
        fs::write(d.join("SKILL.md"), "---\nname: atom-code\ndescription: our own rules\n---\nTabs only.").unwrap();
        assert!(load(&json!({"name": "atom-code"}), &cwd).unwrap().contains("Tabs only."));
        assert_eq!(prompt_section(&cwd).matches("\n- atom-code:").count(), 1);
        let _ = fs::remove_dir_all(&cwd);
    }
}

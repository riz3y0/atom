// Multi-language symbol graph, PageRank repo-map, surgical span extractor, and build/test detector.

use crate::tools::{list_files_within, list_workspace_files};
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const MAX_LIST_FILES: usize = 100_000;
/// Parsed at once. A bigger repo is covered a folder at a time, and the map says so.
const MAX_SOURCE_FILES: usize = if cfg!(test) { 300 } else { 4_000 };
const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;
const MAX_CACHED_REPOS: usize = 16;
const PAGERANK_ITERS: usize = 6;
const PAGERANK_DAMPING: f64 = 0.85;
const MAX_SIG_DISPLAY_CHARS: usize = 120;
const MAX_SNIPPET_CHARS: usize = 160;

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

/// Ultra-compact architectural blueprint (~400-900 tokens) for initial session context:
/// detected project type & build/test commands + PageRank-ranked key files and top symbols.
#[allow(dead_code)]
pub fn build_summary(cwd: &Path, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let commands = detect_commands(cwd);
    let mut header = String::new();
    if !commands.is_empty() {
        let _ = writeln!(header, "commands: {}", commands.join(" · "));
    }

    with_index(cwd, |index| {
        if index.files.is_empty() {
            return truncate_chars(header.trim_end(), max_chars);
        }
        let mut ranked: Vec<(&String, f64)> = index
            .files
            .keys()
            .map(|p| {
                let mut score = index.ranks.get(p).copied().unwrap_or(0.0);
                if is_test_path(p) {
                    score *= 0.35;
                }
                (p, score)
            })
            .collect();
        sort_ranked_files(&mut ranked, &index.files);

        let body = render_map(&ranked, &index.files, None, None, max_chars.saturating_sub(header.chars().count()), false);
        let combined = if header.is_empty() {
            body
        } else if body.is_empty() {
            header.trim_end().to_string()
        } else {
            format!("{header}{body}")
        };
        truncate_chars(combined.trim_end(), max_chars)
    })
}

/// On-demand focused Repo-Map (optionally biased toward `focus_files` and/or filtered by `query`).
#[allow(dead_code)]
pub fn focused_map(cwd: &Path, focus_files: &[String], query: Option<&str>, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let canon_cwd = canonical_dir(cwd);
    let focus_set: HashSet<String> = focus_files
        .iter()
        .filter_map(|f| {
            let trimmed = f.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(normalize_rel_path(cwd, &canon_cwd, Path::new(trimmed)))
            }
        })
        .collect();
    let focus_dirs: HashSet<String> = focus_set
        .iter()
        .filter_map(|p| p.rsplit_once('/').map(|(d, _)| d.to_string()))
        .collect();

    let query_clean = query.map(str::trim).filter(|q| !q.is_empty());
    let query_terms: Vec<String> = query_clean
        .map(tokenize_query)
        .unwrap_or_default();

    with_index(cwd, |index| {
        if index.files.is_empty() {
            return String::new();
        }

        // Collect 1-hop neighbors (both importers and imported files) of focus files.
        let mut neighbor_set: HashSet<String> = HashSet::new();
        for f in &focus_set {
            if let Some(outs) = index.outgoing.get(f) {
                for n in outs {
                    if !focus_set.contains(&**n) {
                        neighbor_set.insert(n.to_string());
                    }
                }
            }
            if let Some(ins) = index.incoming.get(f) {
                for n in ins {
                    if !focus_set.contains(&**n) {
                        neighbor_set.insert(n.to_string());
                    }
                }
            }
        }

        let mut ranked: Vec<(&String, f64)> = Vec::with_capacity(index.files.len());
        for (path, file) in &index.files {
            let base = index.ranks.get(path).copied().unwrap_or(0.0);
            let is_focus = focus_set.contains(path);
            let is_neighbor = neighbor_set.contains(path);

            let query_score = if let Some(q) = query_clean {
                score_file_for_query(path, file, q, &query_terms)
            } else {
                0.0
            };

            // When a query is supplied, filter out completely unrelated files (unless explicitly focused).
            if query_clean.is_some() && query_score == 0.0 && !is_focus {
                continue;
            }

            let mut score = base;
            if is_focus {
                score = score * 10.0 + 10.0;
            } else if is_neighbor {
                score = score * 3.0 + 2.0;
            } else if let Some((dir, _)) = path.rsplit_once('/') {
                if focus_dirs.contains(dir) {
                    score += 0.15;
                }
            }

            if query_clean.is_some() {
                score += query_score;
            } else if is_test_path(path) && !is_focus && !is_neighbor {
                score *= 0.4;
            }

            ranked.push((path, score));
        }

        sort_ranked_files(&mut ranked, &index.files);

        let body = render_map(
            &ranked,
            &index.files,
            Some(&focus_set),
            query_clean,
            max_chars,
            true,
        );
        truncate_chars(body.trim_end(), max_chars)
    })
}

/// The codebase on one page: how to build it, every source file with its size, purpose and
/// what it uses, and as many definitions (with line ranges) as `max_chars` holds, the code
/// that matters most first. `paths` zooms into files or folders, `query` into a topic.
pub fn digest(cwd: &Path, paths: &[String], query: Option<&str>, max_chars: usize) -> String {
    let canon = canonical_dir(cwd);
    let scopes: Vec<String> = paths
        .iter()
        .map(|p| normalize_rel_path(cwd, &canon, Path::new(p.trim())).trim_end_matches('/').to_string())
        .filter(|p| !p.is_empty() && p != ".")
        .collect();
    let in_scope = |p: &str| {
        scopes.is_empty()
            || scopes.iter().any(|s| p.strip_prefix(s.as_str()).is_some_and(|r| r.is_empty() || r.starts_with('/')))
    };
    let stems = query.map(search_stems).unwrap_or_default();
    let whole = scopes.is_empty() && stems.is_empty();
    let commands = if whole { detect_commands(cwd) } else { Vec::new() };

    with_index_of(cwd, Some(&in_scope), |index| {
        let unread: Vec<&str> = index.unread.iter().map(String::as_str).filter(|p| in_scope(p)).collect();
        let mut ranked: Vec<(&String, f64)> = index
            .files
            .iter()
            .filter(|(p, _)| in_scope(p))
            .filter_map(|(p, f)| {
                let hit = file_match(p, f, &stems);
                let score = if stems.is_empty() { index.ranks.get(p).copied().unwrap_or(0.0) } else { hit };
                let score = if is_test_path(p) { score * 0.35 } else { score };
                (stems.is_empty() || hit > 0.0).then_some((p, score))
            })
            .collect();
        if ranked.is_empty() && unread.is_empty() {
            return String::new();
        }
        sort_ranked_files(&mut ranked, &index.files);
        // On the whole-repo page tests are only worth their names.
        let (tests, code): (Vec<_>, Vec<_>) =
            ranked.into_iter().map(|(p, _)| (p.as_str(), &index.files[p])).partition(|(p, _)| whole && is_test_path(p));

        let mut top = String::new();
        if !commands.is_empty() {
            let _ = writeln!(top, "commands: {}", commands.join(" · "));
        }
        let lines: usize = code.iter().chain(&tests).map(|(_, f)| f.lines).sum();
        let _ = writeln!(top, "{} source files, {lines} lines. L = line range of a definition.", code.len() + tests.len());
        if !unread.is_empty() {
            let _ = writeln!(top, "NOT covered: {} more source files, too many to read at once. Name a folder in paths to cover it.", unread.len());
        }

        let mut tail = String::new();
        if !tests.is_empty() {
            let _ = writeln!(tail, "tests: {}", by_folder(tests.iter().map(|(p, _)| *p), 500));
        }
        if whole && !index.others.is_empty() {
            let _ = writeln!(tail, "other files: {}", by_folder(index.others.iter().map(String::as_str), 700));
        }

        // Files first, so none goes unmentioned; past 40% of the page they fold into folders.
        let budget = max_chars.saturating_sub(top.len() + tail.len() + 200);
        let mut heads: Vec<String> = Vec::new();
        let mut used = 0;
        for (p, f) in &code {
            let head = file_head(p, f, index.outgoing.get(*p).map_or(&[], Vec::as_slice));
            if used + head.len() > budget * 2 / 5 && !heads.is_empty() {
                break;
            }
            used += head.len();
            heads.push(head);
        }
        if heads.len() < code.len() || !unread.is_empty() {
            let folded = by_folder(code[heads.len()..].iter().map(|(p, _)| *p).chain(unread), budget / 5);
            let line = format!("more source files: {folded}\n");
            used += line.len();
            tail.insert_str(0, &line);
        }

        let mut picks: Vec<(f64, usize, usize, String)> = Vec::new();
        let mut total = 0;
        for (at, (_, f)) in code.iter().enumerate() {
            let mut defs: Vec<(f64, usize)> = f
                .defs
                .iter()
                .zip(&f.notes)
                .enumerate()
                .filter(|(_, (d, _))| !d.is_impl && d.priority > 1)
                .filter_map(|(n, (d, note))| {
                    let hit = def_match(d, note, &stems);
                    let size = note.end.saturating_sub(d.line).min(200) as f64 / 8.0;
                    let base = f64::from(d.priority) * 10.0 + if d.is_public { 25.0 } else { 0.0 } + size;
                    (stems.is_empty() || hit > 0.0).then_some((base + hit * 40.0, n))
                })
                .collect();
            total += defs.len();
            if at >= heads.len() {
                continue;
            }
            defs.sort_by(|a, b| b.0.total_cmp(&a.0));
            for (k, (score, n)) in defs.into_iter().enumerate() {
                // Each further definition of a file, and each further file, matters a little less.
                let score = score / (1.0 + k as f64 * 0.06) / (1.0 + at as f64 * 0.08);
                picks.push((score, at, f.defs[n].line, def_line(&f.defs[n], &f.notes[n])));
            }
        }
        picks.sort_by(|a, b| b.0.total_cmp(&a.0));
        picks.retain(|(_, _, _, line)| {
            let fits = used + line.len() <= budget;
            used += if fits { line.len() } else { 0 };
            fits
        });
        picks.sort_by_key(|(_, at, line, _)| (*at, *line));

        let shown = picks.len();
        let mut picks = picks.into_iter().peekable();
        let mut out = top;
        for (at, head) in heads.iter().enumerate() {
            out.push_str(head);
            while let Some((_, _, _, line)) = picks.next_if(|p| p.1 == at) {
                out.push_str(&line);
            }
        }
        out.push_str(&tail);
        if shown < total {
            let _ = write!(out, "[{shown} of {total} definitions fit; map a path or query for the rest of that part]");
        }
        truncate_chars(out.trim_end(), max_chars)
    })
}

/// `src/api.rs · 2140 lines · Talks to the providers. · uses auth.rs, tools.rs`
fn file_head(path: &str, file: &CachedFile, uses: &[Arc<str>]) -> String {
    let mut head = format!("{path} · {} lines", file.lines);
    if !file.about.is_empty() {
        let _ = write!(head, " · {}", file.about);
    }
    if !uses.is_empty() {
        let folder = path.rfind('/').map_or("", |i| &path[..=i]);
        let near: Vec<&str> = uses.iter().take(6).map(|u| u.strip_prefix(folder).unwrap_or(u)).collect();
        let _ = write!(head, " · uses {}", near.join(", "));
        if uses.len() > near.len() {
            let _ = write!(head, " +{}", uses.len() - near.len());
        }
    }
    head.push('\n');
    head
}

/// `  L129-160 pub struct Ctx {cwd, seen} · What a tool call can reach.`
fn def_line(def: &SymbolDef, note: &DefNote) -> String {
    let mut line = format!("  L{}", def.line);
    if note.end > def.line {
        let _ = write!(line, "-{}", note.end);
    }
    let _ = write!(line, " {}", def.signature);
    if !note.members.is_empty() {
        let _ = write!(line, " {{{}}}", note.members);
    }
    if !note.doc.is_empty() {
        let _ = write!(line, " · {}", note.doc);
    }
    line.push('\n');
    line
}

/// Names files folder by folder, `docs/ a.md, b.md; assets/ (31 files)`, within about `max` bytes.
fn by_folder<'a>(files: impl Iterator<Item = &'a str>, max: usize) -> String {
    let files: Vec<&str> = files.collect();
    let mut depth = files.iter().map(|f| f.matches('/').count()).max().unwrap_or(0);
    // More folders than there's room to name: the deepest go into their parents, so none is missing.
    let folders = loop {
        let mut folders: std::collections::BTreeMap<&str, Vec<&str>> = std::collections::BTreeMap::new();
        for f in &files {
            let (dir, name) = f.split_at(f.match_indices('/').take(depth).last().map_or(0, |(i, _)| i + 1));
            folders.entry(dir).or_default().push(name);
        }
        if depth <= 1 || folders.keys().map(|dir| dir.len() + 13).sum::<usize>() <= max {
            break folders;
        }
        depth -= 1;
    };
    let mut out = String::new();
    let count = folders.len();
    for (n, (dir, names)) in folders.into_iter().enumerate() {
        let sep = if out.is_empty() { "" } else { "; " };
        let full = format!("{sep}{dir}{}{}", if dir.is_empty() { "" } else { " " }, names.join(", "));
        let room = (max * (n + 1) / count).max(max / 4);
        if out.len() + full.len() <= room {
            out.push_str(&full);
        } else if out.len() < max {
            let _ = write!(out, "{sep}{dir} ({} files)", names.len());
        } else {
            let _ = write!(out, "; {} more folders", count - n);
            break;
        }
    }
    out
}

/// The words of a question worth matching, without endings: "how does pruning work" gives "prun".
fn search_stems(query: &str) -> Vec<String> {
    const FILLER: &[&str] = &[
        "the", "and", "for", "how", "does", "what", "where", "which", "when", "why", "are", "this", "that", "with", "from",
        "work", "works", "code", "file", "files", "function", "functions", "all", "who", "can", "its", "used", "uses",
    ];
    let words: Vec<String> = query
        .split(|c: char| !c.is_alphanumeric() && c != '_')
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
        .collect();
    let stem = |w: &String| {
        let cut = [("ing", 3), ("ed", 3), ("es", 4), ("s", 3)].iter().find_map(|(end, least)| {
            let root = w.strip_suffix(end)?;
            // "string" and "speed" only look like they have an ending.
            let real = root.contains(['a', 'e', 'i', 'o', 'u', 'y']) && !(*end == "ed" && root.ends_with('e'));
            (root.len() >= *least && real).then_some(root)
        });
        cut.unwrap_or(w).to_string()
    };
    let kept: Vec<String> = words.iter().filter(|w| w.len() > 2 && !FILLER.contains(&w.as_str())).map(stem).collect();
    if kept.is_empty() { words } else { kept }
}

fn def_match(def: &SymbolDef, note: &DefNote, stems: &[String]) -> f64 {
    if stems.is_empty() {
        return 0.0;
    }
    let name = def.qualified.as_deref().unwrap_or(&def.name).to_lowercase();
    let rest = format!("{} {} {}", def.signature, note.members, note.doc).to_lowercase();
    let score = |s: &String| match () {
        _ if def.name.eq_ignore_ascii_case(s) => 10.0,
        _ if name.contains(s.as_str()) => 6.0,
        _ if rest.contains(s.as_str()) => 2.0,
        _ => 0.0,
    };
    stems.iter().map(score).sum()
}

/// How much a file has to do with `stems`: its best definitions, then its name and purpose.
fn file_match(path: &str, file: &CachedFile, stems: &[String]) -> f64 {
    if stems.is_empty() {
        return 0.0;
    }
    let mut hits: Vec<f64> =
        file.defs.iter().zip(&file.notes).map(|(d, n)| def_match(d, n, stems)).filter(|s| *s > 0.0).collect();
    hits.sort_by(|a, b| b.total_cmp(a));
    let (path, about) = (path.to_lowercase(), file.about.to_lowercase());
    let named = |text: &str, points: f64| stems.iter().filter(|s| text.contains(s.as_str())).count() as f64 * points;
    hits.first().copied().unwrap_or(0.0) + hits.len().min(10) as f64 * 0.3 + named(&path, 5.0) + named(&about, 2.0)
}

/// Exact 1-based inclusive `(start_line, end_line)` span of a named definition
/// (fn/struct/enum/trait/class/def/func/method/const) in `content`, supporting both
/// brace-delimited languages (Rust/JS/TS/Go/C/C++/Java/C#/Kotlin/Swift/Zig) and
/// indentation-delimited languages (Python) + Ruby `def...end`.
#[allow(dead_code)]
pub fn find_symbol_span(content: &str, path: &Path, symbol: &str) -> Option<(usize, usize)> {
    let sym = symbol.trim();
    if sym.is_empty() || content.is_empty() {
        return None;
    }
    let lines: Vec<&str> = content.lines().collect();
    if lines.is_empty() {
        return None;
    }

    let lang = lang_from_path(path).unwrap_or_else(|| detect_lang_from_content(content));
    let (masked, starts_in_str) = mask_all_lines(&lines, lang);
    let defs = extract_definitions(&lines, &masked, lang);

    let target = select_best_def(&defs, sym)?;
    let def_idx = target.line.checked_sub(1)?;
    if def_idx >= lines.len() {
        return None;
    }

    let start_idx = expand_doc_start(&lines, def_idx, lang);
    let end_idx = def_end(&lines, &masked, &starts_in_str, def_idx, lang);

    Some((start_idx + 1, end_idx + 1))
}

/// Index of the last line of the definition that starts at `def_idx`.
fn def_end(lines: &[&str], masked: &[String], starts_in_str: &[bool], def_idx: usize, lang: Lang) -> usize {
    match lang {
        Lang::Python => find_python_span_end(lines, masked, starts_in_str, def_idx),
        Lang::Ruby => find_ruby_span_end(masked, def_idx),
        Lang::Elixir => find_elixir_span_end(masked, def_idx),
        Lang::Lua => find_lua_span_end(masked, def_idx),
        _ => find_brace_span_end(masked, def_idx, lang),
    }
}

/// Fast cross-file caller/reference lookup for `symbol` (whole-word identifier matching outside
/// comments/strings), excluding `exclude_path`. Returns up to `max` tuples of
/// `(rel_path, 1_based_line, trimmed_snippet)`.
#[allow(dead_code)]
pub fn find_callers(
    cwd: &Path,
    symbol: &str,
    exclude_path: &Path,
    max: usize,
) -> Vec<(String, usize, String)> {
    let sym = symbol.trim();
    if sym.is_empty() || max == 0 {
        return Vec::new();
    }
    let canon_cwd = canonical_dir(cwd);
    let exclude_rel = normalize_rel_path(cwd, &canon_cwd, exclude_path);

    // Phase 1: Use cached index to quickly identify only candidate files that reference `sym`.
    let candidates: Vec<(String, f64, Lang)> = with_index(cwd, |index| {
        let mut list: Vec<(String, f64, Lang)> = index
            .files
            .iter()
            .filter(|(rel, file)| {
                if !exclude_rel.is_empty() && paths_match(rel, &exclude_rel) {
                    return false;
                }
                contains_whole_word(&file.refs, sym)
            })
            .map(|(rel, file)| {
                let rank = index.ranks.get(rel).copied().unwrap_or(0.0);
                (rel.clone(), rank, file.lang)
            })
            .collect();
        list.sort_by(|a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.0.cmp(&b.0))
        });
        list
    });

    // Phase 2: Scan only matching files with comment/string masking to extract exact lines.
    let mut results = Vec::new();
    for (rel, _, lang) in candidates {
        if results.len() >= max {
            break;
        }
        let full_path = cwd.join(&rel);
        let Ok(bytes) = fs::read(&full_path) else {
            continue;
        };
        if is_binary_bytes(&bytes) {
            continue;
        }
        let Ok(content) = std::str::from_utf8(&bytes) else {
            continue;
        };
        let mut masker = LineMasker::new(lang);
        for (idx, line) in content.lines().enumerate() {
            let (masked, _) = masker.mask_line(line);
            if contains_whole_word(&masked, sym) {
                let snippet = truncate_chars(line.trim(), MAX_SNIPPET_CHARS);
                results.push((rel.clone(), idx + 1, snippet));
                if results.len() >= max {
                    break;
                }
            }
        }
    }

    results
}

/// Workspace-wide definition search matching `query` (case-insensitive substring, exact/prefix boosted).
/// Returns up to `max` tuples of `(rel_path, 1_based_line, signature_line)`.
#[allow(dead_code)]
pub fn find_definitions(cwd: &Path, query: &str, max: usize) -> Vec<(String, usize, String)> {
    let q = query.trim().to_ascii_lowercase();
    if q.is_empty() || max == 0 {
        return Vec::new();
    }

    with_index(cwd, |index| {
        let mut scored: Vec<(f64, String, usize, String)> = Vec::new();
        for (rel, file) in &index.files {
            let file_rank = index.ranks.get(rel).copied().unwrap_or(0.0);
            for def in &file.defs {
                let name_lc = def.name.to_ascii_lowercase();
                let qual_lc = def.qualified.as_deref().map(str::to_ascii_lowercase);
                let tier = if name_lc == q || qual_lc.as_deref() == Some(q.as_str()) {
                    100.0
                } else if name_lc.starts_with(&q)
                    || qual_lc.as_deref().is_some_and(|ql| ql.starts_with(&q))
                {
                    80.0
                } else if name_lc.contains(&q)
                    || qual_lc.as_deref().is_some_and(|ql| ql.contains(&q))
                {
                    60.0
                } else if def.signature.to_ascii_lowercase().contains(&q) {
                    30.0
                } else {
                    continue;
                };

                let mut score = tier + file_rank * 5.0 + (def.priority as f64) * 0.5;
                if def.is_public {
                    score += 4.0;
                }
                // Slight preference for shorter exact-ish names within the same tier.
                score -= (def.name.len().min(60) as f64) * 0.02;

                scored.push((score, rel.clone(), def.line, def.signature.clone()));
            }
        }

        scored.sort_by(|a, b| {
            b.0.partial_cmp(&a.0)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.1.cmp(&b.1))
                .then_with(|| a.2.cmp(&b.2))
        });
        scored.truncate(max);
        scored
            .into_iter()
            .map(|(_, rel, line, sig)| (rel, line, sig))
            .collect()
    })
}

/// Extract a clean structural outline of definitions in a single file `content`:
/// returns `(1_based_line, signature_line)` pairs.
#[allow(dead_code)]
pub fn file_outline(content: &str, path: &Path) -> Vec<(usize, String)> {
    if content.is_empty() {
        return Vec::new();
    }
    let lines: Vec<&str> = content.lines().collect();
    let lang = lang_from_path(path).unwrap_or_else(|| detect_lang_from_content(content));
    let (masked, _) = mask_all_lines(&lines, lang);
    extract_definitions(&lines, &masked, lang)
        .into_iter()
        .map(|d| (d.line, d.signature))
        .collect()
}

fn changed_public_symbols_with_lang(old: &str, new: &str, lang: Lang) -> Vec<String> {
    if old == new || old.trim().is_empty() {
        return Vec::new();
    }
    let old_map = extract_public_signature_map(old, lang);
    if old_map.order.is_empty() {
        return Vec::new();
    }
    let new_map = extract_public_signature_map(new, lang);

    let mut changed = Vec::new();
    let mut emitted: HashSet<String> = HashSet::new();

    for (key, plain_name) in &old_map.order {
        let old_sigs = &old_map.sigs[key];
        let is_changed = match new_map.sigs.get(key) {
            None => true, // Public symbol removed, renamed, or made private
            Some(new_sigs) => old_sigs != new_sigs,
        };
        if is_changed && emitted.insert(plain_name.clone()) {
            changed.push(plain_name.clone());
        }
    }

    changed
}

/// Detect public/exported symbol names whose definition/signature line changed between `old` and `new`
/// (e.g. `pub fn foo(a: i32)` -> `pub fn foo(a: i32, b: i32)`, `export function bar(...)`,
/// `def baz(...)`, `pub struct Qux`).
/// Returns deduplicated symbol names whose signature changed (ignoring pure body-only edits!).
#[allow(dead_code)]
pub fn changed_public_symbols(old: &str, new: &str) -> Vec<String> {
    if old == new || old.trim().is_empty() {
        return Vec::new();
    }
    let lang = detect_lang_from_pair(old, new);
    changed_public_symbols_with_lang(old, new, lang)
}

/// Path-aware variant of [`changed_public_symbols`]: returns an empty list immediately
/// for non-source files (e.g. `.md`, `.json`, `.toml`) where `lang_from_path(path)` is `None`.
#[allow(dead_code)]
pub fn changed_public_symbols_for_path(path: &Path, old: &str, new: &str) -> Vec<String> {
    let Some(lang) = lang_from_path(path) else {
        return Vec::new();
    };
    changed_public_symbols_with_lang(old, new, lang)
}

/// The size of the code under `cwd`, when it's too much to learn by opening files. Runs before the
/// first screen, so it goes by names, and by file sizes only when there are few files. Round numbers
/// keep the prompt it goes into the same from one session to the next.
pub fn big_repo(cwd: &Path) -> Option<String> {
    let time = Duration::from_millis(if cfg!(test) { 10_000 } else { 300 }); // CI machines are slow
    let mut files = list_files_within(cwd, MAX_LIST_FILES, time);
    files.retain(|rel| is_indexable_rel_path(rel));
    if files.len() >= 200 {
        return Some(format!("over {} source files", files.len() / 100 * 100));
    }
    let bytes: u64 = files.iter().filter_map(|rel| fs::metadata(cwd.join(rel)).ok()).map(|m| m.len()).sum();
    (bytes >= 500_000).then(|| format!("over {} KB of source", bytes / 100_000 * 100))
}

/// Files were added, moved or removed under `cwd`: list them again on the next look, so they show up
/// immediately. What's known about unchanged files stays.
pub fn invalidate(cwd: &Path) {
    let Some(map) = INDEX_CACHE.get() else { return };
    let index = map.lock().unwrap_or_else(|e| e.into_inner()).get(&canonical_dir(cwd)).cloned();
    if let Some((_, index)) = index {
        index.lock().unwrap_or_else(|e| e.into_inner()).last_list_at = None;
    }
}

/// Detect primary build/test/check commands for the repo from manifest files
/// (Cargo.toml, package.json, pyproject.toml, go.mod, Makefile, justfile, CMakeLists.txt).
#[allow(dead_code)]
pub fn detect_commands(cwd: &Path) -> Vec<String> {
    let mut cmds: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut push = |cmd: String| {
        if !cmd.is_empty() && seen.insert(cmd.clone()) {
            cmds.push(cmd);
        }
    };

    // 1. Rust (Cargo.toml)
    if cwd.join("Cargo.toml").is_file() {
        push("cargo test".to_string());
        push("cargo check".to_string());
    }

    // 2. Node / JS / TS (package.json)
    if let Ok(raw) = fs::read_to_string(cwd.join("package.json")) {
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) {
            let pm = if cwd.join("pnpm-lock.yaml").is_file() {
                "pnpm"
            } else if cwd.join("yarn.lock").is_file() {
                "yarn"
            } else if cwd.join("bun.lockb").is_file() || cwd.join("bun.lock").is_file() {
                "bun"
            } else {
                "npm"
            };
            if let Some(scripts) = val.get("scripts").and_then(|s| s.as_object()) {
                for key in ["test", "typecheck", "check", "lint", "build"] {
                    if let Some(body) = scripts.get(key).and_then(|v| v.as_str()) {
                        if key == "test" && body.contains("no test specified") {
                            continue;
                        }
                        let cmd = match (pm, key) {
                            ("npm", "test") => "npm test".to_string(),
                            ("npm", k) => format!("npm run {k}"),
                            ("pnpm", "test") => "pnpm test".to_string(),
                            ("pnpm", k) => format!("pnpm run {k}"),
                            ("bun", "test") => "bun test".to_string(),
                            ("bun", k) => format!("bun run {k}"),
                            ("yarn", k) => format!("yarn {k}"),
                            (_, k) => format!("{pm} run {k}"),
                        };
                        push(cmd);
                    }
                }
            }
        }
    }

    // 3. Python (pyproject.toml)
    if let Ok(raw) = fs::read_to_string(cwd.join("pyproject.toml")) {
        let prefix = if cwd.join("uv.lock").is_file() || raw.contains("[tool.uv") {
            "uv run "
        } else if cwd.join("poetry.lock").is_file() || raw.contains("[tool.poetry") {
            "poetry run "
        } else {
            ""
        };
        push(format!("{prefix}pytest"));
        if raw.contains("[tool.ruff") || raw.contains("\"ruff") || raw.contains("'ruff") {
            push(format!("{prefix}ruff check"));
        }
        if raw.contains("[tool.mypy") || raw.contains("\"mypy") || raw.contains("'mypy") {
            push(format!("{prefix}mypy ."));
        }
    }

    // 4. Go (go.mod)
    if cwd.join("go.mod").is_file() {
        push("go test ./...".to_string());
        push("go build ./...".to_string());
    }

    // 5. Makefile
    for mf in ["Makefile", "GNUmakefile", "makefile"] {
        if let Ok(raw) = fs::read_to_string(cwd.join(mf)) {
            let targets = parse_make_targets(&raw);
            for key in ["test", "check", "build", "lint"] {
                if targets.contains(key) {
                    push(format!("make {key}"));
                }
            }
            break;
        }
    }

    // 6. justfile
    for jf in ["justfile", "Justfile", ".justfile"] {
        if let Ok(raw) = fs::read_to_string(cwd.join(jf)) {
            let recipes = parse_just_recipes(&raw);
            for key in ["test", "check", "build", "lint"] {
                if recipes.contains(key) {
                    push(format!("just {key}"));
                }
            }
            break;
        }
    }

    // 7. CMake (CMakeLists.txt)
    if cwd.join("CMakeLists.txt").is_file() {
        push("cmake --build build".to_string());
        push("ctest --test-dir build".to_string());
    }

    cmds
}

// ---------------------------------------------------------------------------
// Language Detection & Path Helpers
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Lang {
    Rust,
    JsTs,
    Python,
    Go,
    CFamily,
    JavaCs,
    Kotlin,
    Swift,
    Ruby,
    Zig,
    Php,
    Elixir,
    Scala,
    Lua,
    Generic,
}

fn lang_from_path(path: &Path) -> Option<Lang> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    match ext.as_str() {
        "rs" => Some(Lang::Rust),
        "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" => Some(Lang::JsTs),
        "py" => Some(Lang::Python),
        "go" => Some(Lang::Go),
        "c" | "h" | "cc" | "cpp" | "cxx" | "hpp" => Some(Lang::CFamily),
        "java" | "cs" => Some(Lang::JavaCs),
        "kt" => Some(Lang::Kotlin),
        "swift" => Some(Lang::Swift),
        "rb" => Some(Lang::Ruby),
        "zig" => Some(Lang::Zig),
        "php" => Some(Lang::Php),
        "ex" | "exs" => Some(Lang::Elixir),
        "scala" => Some(Lang::Scala),
        "lua" => Some(Lang::Lua),
        _ => None,
    }
}

fn detect_lang_from_content(content: &str) -> Lang {
    let mut scores = [0i32; 14];
    // indices: 0=Rust, 1=JsTs, 2=Python, 3=Go, 4=CFamily, 5=JavaCs, 6=Kotlin, 7=Swift,
    // 8=Ruby, 9=Zig, 10=Php, 11=Elixir, 12=Scala, 13=Lua
    for line in content.lines().take(120) {
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        // Rust signals
        if t.starts_with("pub fn ")
            || t.starts_with("pub async fn ")
            || t.starts_with("pub unsafe fn ")
            || t.starts_with("pub const fn ")
            || t.starts_with("pub(")
            || t.starts_with("pub struct ")
            || t.starts_with("pub enum ")
            || t.starts_with("pub trait ")
            || t.starts_with("pub type ")
            || t.starts_with("pub mod ")
            || t.starts_with("impl ")
            || t.starts_with("impl<")
            || t.starts_with("macro_rules!")
            || t.starts_with("use crate::")
            || t.starts_with("use std::")
        {
            scores[0] += 5;
        } else if t.starts_with("fn ") || t.starts_with("async fn ") || t.starts_with("struct ") || t.starts_with("trait ") {
            scores[0] += 2;
        }

        // Zig signals
        if t.starts_with("const std = @import(") || t.contains("= struct {") || t.contains("= enum {") {
            scores[9] += 5;
        }

        // JS/TS signals
        if t.starts_with("export function ")
            || t.starts_with("export async function ")
            || t.starts_with("export default ")
            || t.starts_with("export const ")
            || t.starts_with("export interface ")
            || t.starts_with("export type ")
            || t.starts_with("export class ")
            || t.starts_with("export enum ")
            || t.starts_with("import {")
            || t.starts_with("function ")
            || t.starts_with("async function ")
        {
            scores[1] += 5;
        }

        // Python signals
        if ((t.starts_with("def ") || t.starts_with("async def ")) && (t.ends_with(':') || t.contains("->")))
            || (t.starts_with("class ") && t.ends_with(':'))
            || t.starts_with("from ") && t.contains(" import ")
        {
            scores[2] += 5;
        } else if t.starts_with("def ") || t.starts_with("async def ") {
            scores[2] += 2;
        }

        // Go signals
        if t.starts_with("package ")
            || t.starts_with("func (")
            || (t.starts_with("func ") && !t.contains("->"))
            || (t.starts_with("type ") && (t.contains(" struct") || t.contains(" interface")))
        {
            scores[3] += 5;
        }

        // Ruby signals
        if t.starts_with("module ") || t == "end" || t.starts_with("def self.") || t.starts_with("attr_") {
            scores[8] += 4;
        }
        if t.starts_with("def ") && !t.ends_with(':') && !t.contains("->") {
            scores[8] += 2;
        }

        // Elixir signals
        if t.starts_with("defmodule ") || t.starts_with("defp ") || t.ends_with(" do") {
            scores[11] += 5;
        }

        // Java / C# signals
        if t.starts_with("public class ")
            || t.starts_with("public interface ")
            || t.starts_with("public static ")
            || t.starts_with("public record ")
            || t.starts_with("namespace ")
            || t.starts_with("using System")
        {
            scores[5] += 5;
        }

        // Kotlin signals
        if t.starts_with("fun ") || t.starts_with("suspend fun ") || t.starts_with("data class ") {
            scores[6] += 5;
        }

        // Swift signals
        if t.starts_with("protocol ") || (t.starts_with("func ") && t.contains("->")) || t.starts_with("public func ") {
            scores[7] += 4;
        }

        // PHP signals
        if t.starts_with("<?php") || t.starts_with("public function ") {
            scores[10] += 5;
        }

        // Scala signals
        if t.starts_with("case class ") || (t.starts_with("def ") && t.contains(" = ")) {
            scores[12] += 5;
        }

        // Lua signals
        if t.starts_with("local function ") {
            scores[13] += 5;
        }

        // C/C++ signals
        if t.starts_with("#include ") || t.starts_with("#define ") {
            scores[4] += 5;
        }
    }

    let langs = [
        Lang::Rust,
        Lang::JsTs,
        Lang::Python,
        Lang::Go,
        Lang::CFamily,
        Lang::JavaCs,
        Lang::Kotlin,
        Lang::Swift,
        Lang::Ruby,
        Lang::Zig,
        Lang::Php,
        Lang::Elixir,
        Lang::Scala,
        Lang::Lua,
    ];
    let mut best_idx = None;
    let mut best_score = 0;
    for (i, &s) in scores.iter().enumerate() {
        if s > best_score {
            best_score = s;
            best_idx = Some(i);
        }
    }
    best_idx.map(|i| langs[i]).unwrap_or(Lang::Generic)
}

fn detect_lang_from_pair(old: &str, new: &str) -> Lang {
    let l1 = detect_lang_from_content(old);
    if l1 != Lang::Generic {
        return l1;
    }
    detect_lang_from_content(new)
}

fn is_indexable_rel_path(rel: &str) -> bool {
    if rel.is_empty() {
        return false;
    }
    // Skip noisy/generated directories even if not gitignored.
    for seg in rel.split('/') {
        if matches!(
            seg,
            ".git"
                | ".hg"
                | ".svn"
                | "node_modules"
                | "target"
                | "__pycache__"
                | ".venv"
                | "venv"
                | "dist"
                | "build"
                | ".next"
                | ".nuxt"
                | ".cache"
                | "vendor"
                | "Pods"
                | ".gradle"
                | "coverage"
                | ".tox"
        ) {
            return false;
        }
    }

    let file_name = rel.rsplit('/').next().unwrap_or(rel);
    let lower = file_name.to_ascii_lowercase();

    // Skip lockfiles, sourcemaps, minified/bundled files.
    if lower.ends_with(".lock")
        || lower.ends_with(".lockb")
        || lower.ends_with(".map")
        || lower.ends_with(".min.js")
        || lower.ends_with(".min.mjs")
        || lower.ends_with(".min.cjs")
        || lower.ends_with(".bundle.js")
        || lower.ends_with(".chunk.js")
        || matches!(
            lower.as_str(),
            "cargo.lock"
                | "package-lock.json"
                | "yarn.lock"
                | "pnpm-lock.yaml"
                | "poetry.lock"
                | "composer.lock"
                | "gemfile.lock"
                | "go.sum"
        )
    {
        return false;
    }

    lang_from_path(Path::new(rel)).is_some()
}

fn is_test_path(rel: &str) -> bool {
    let lower = rel.to_ascii_lowercase();
    for seg in lower.split('/') {
        if matches!(seg, "test" | "tests" | "__tests__" | "spec" | "specs" | "fixtures" | "testdata" | "benches" | "examples") {
            return true;
        }
    }
    let name = lower.rsplit('/').next().unwrap_or(&lower);
    name.starts_with("test_")
        || name.contains("_test.")
        || name.contains(".test.")
        || name.contains(".spec.")
        || name.ends_with("_tests.rs")
}

fn is_binary_bytes(bytes: &[u8]) -> bool {
    bytes.iter().take(2048).any(|&b| b == 0)
}

fn looks_minified(content: &str) -> bool {
    if content.len() < 4096 {
        return false;
    }
    let line_count = content.lines().count().max(1);
    content.len() / line_count > 400
}

fn canonical_dir(cwd: &Path) -> PathBuf {
    fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf())
}

fn normalize_rel_path(cwd: &Path, canon_cwd: &Path, p: &Path) -> String {
    let rel_buf = if p.is_absolute() {
        if let Ok(stripped) = p.strip_prefix(cwd) {
            stripped.to_path_buf()
        } else if let Ok(stripped) = p.strip_prefix(canon_cwd) {
            stripped.to_path_buf()
        } else if let Ok(cp) = fs::canonicalize(p) {
            cp.strip_prefix(canon_cwd)
                .map(Path::to_path_buf)
                .unwrap_or(cp)
        } else {
            p.to_path_buf()
        }
    } else {
        p.to_path_buf()
    };

    let s = rel_buf.to_string_lossy().replace('\\', "/");
    s.trim_start_matches("./").trim_start_matches('/').to_string()
}

fn paths_match(a: &str, b: &str) -> bool {
    #[cfg(windows)]
    {
        a.eq_ignore_ascii_case(b)
    }
    #[cfg(not(windows))]
    {
        a == b
    }
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let mut chars = s.char_indices();
    match chars.nth(max_chars) {
        None => s.to_string(),
        Some((byte_idx, _)) => s[..byte_idx].to_string(),
    }
}

// ---------------------------------------------------------------------------
// Multi-Language Comment & String Masker
// ---------------------------------------------------------------------------

struct LineMasker {
    lang: Lang,
    block_comment_depth: usize,
    in_double_str: bool,
    in_single_str: bool,
    in_triple_double: bool,
    in_triple_single: bool,
    in_backtick_str: bool,
    /// For JS/TS template literals: brace nesting stack inside `${...}` interpolations.
    template_expr_braces: Vec<usize>,
    /// For Rust raw strings `r#"..."#`: `Some(hash_count)`.
    rust_raw_hashes: Option<usize>,
}

impl LineMasker {
    fn new(lang: Lang) -> Self {
        Self {
            lang,
            block_comment_depth: 0,
            in_double_str: false,
            in_single_str: false,
            in_triple_double: false,
            in_triple_single: false,
            in_backtick_str: false,
            template_expr_braces: Vec::new(),
            rust_raw_hashes: None,
        }
    }

    fn is_inside_multiline_string(&self) -> bool {
        self.in_triple_double
            || self.in_triple_single
            || self.in_backtick_str
            || self.rust_raw_hashes.is_some()
            || self.in_double_str
            || self.in_single_str
    }

    /// Mask comments and string/char literals into ASCII spaces while preserving exact byte length.
    /// Returns `(masked_line, started_inside_multiline_string)`.
    fn mask_line(&mut self, line: &str) -> (String, bool) {
        let started_in_str = self.is_inside_multiline_string();
        let bytes = line.as_bytes();
        let len = bytes.len();
        let mut out = Vec::with_capacity(len);
        let mut i = 0;

        let supports_slash_line = matches!(
            self.lang,
            Lang::Rust
                | Lang::JsTs
                | Lang::Go
                | Lang::CFamily
                | Lang::JavaCs
                | Lang::Kotlin
                | Lang::Swift
                | Lang::Zig
                | Lang::Php
                | Lang::Scala
                | Lang::Generic
        );
        let supports_c_block = matches!(
            self.lang,
            Lang::Rust
                | Lang::JsTs
                | Lang::Go
                | Lang::CFamily
                | Lang::JavaCs
                | Lang::Kotlin
                | Lang::Swift
                | Lang::Php
                | Lang::Scala
                | Lang::Generic
        );
        let nestable_c_block = matches!(self.lang, Lang::Rust | Lang::Kotlin | Lang::Swift);
        let supports_hash_comment = matches!(
            self.lang,
            Lang::Python | Lang::Ruby | Lang::Elixir | Lang::Php
        );
        let supports_triple_quotes = matches!(
            self.lang,
            Lang::Python | Lang::Elixir | Lang::Kotlin | Lang::Scala | Lang::Swift
        );
        let single_quote_is_string = matches!(
            self.lang,
            Lang::JsTs | Lang::Python | Lang::Ruby | Lang::Php | Lang::Lua | Lang::Elixir
        );

        while i < len {
            // 1. Inside Rust raw string
            if let Some(hashes) = self.rust_raw_hashes {
                out.push(b' ');
                if bytes[i] == b'"' && i + hashes < len && bytes[i + 1..=i + hashes].iter().all(|&b| b == b'#') {
                    for _ in 0..hashes {
                        out.push(b' ');
                    }
                    i += 1 + hashes;
                    self.rust_raw_hashes = None;
                } else {
                    i += 1;
                }
                continue;
            }

            // 2. Inside block comment (/* ... */ or Lua --[[ ... ]])
            if self.block_comment_depth > 0 {
                if self.lang == Lang::Lua {
                    if i + 1 < len && bytes[i] == b']' && bytes[i + 1] == b']' {
                        out.push(b' ');
                        out.push(b' ');
                        i += 2;
                        self.block_comment_depth = 0;
                    } else {
                        out.push(b' ');
                        i += 1;
                    }
                } else if nestable_c_block && i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
                    out.push(b' ');
                    out.push(b' ');
                    i += 2;
                    self.block_comment_depth += 1;
                } else if i + 1 < len && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    out.push(b' ');
                    out.push(b' ');
                    i += 2;
                    self.block_comment_depth -= 1;
                } else {
                    out.push(b' ');
                    i += 1;
                }
                continue;
            }

            // 3. Inside triple-quoted string
            if self.in_triple_double {
                if bytes[i] == b'\\' && i + 1 < len {
                    out.push(b' ');
                    out.push(b' ');
                    i += 2;
                } else if i + 2 < len && bytes[i] == b'"' && bytes[i + 1] == b'"' && bytes[i + 2] == b'"' {
                    out.extend_from_slice(b"   ");
                    i += 3;
                    self.in_triple_double = false;
                } else {
                    out.push(b' ');
                    i += 1;
                }
                continue;
            }
            if self.in_triple_single {
                if bytes[i] == b'\\' && i + 1 < len {
                    out.push(b' ');
                    out.push(b' ');
                    i += 2;
                } else if i + 2 < len && bytes[i] == b'\'' && bytes[i + 1] == b'\'' && bytes[i + 2] == b'\'' {
                    out.extend_from_slice(b"   ");
                    i += 3;
                    self.in_triple_single = false;
                } else {
                    out.push(b' ');
                    i += 1;
                }
                continue;
            }

            // 4. Inside backtick string (Go raw string / JS template literal)
            if self.in_backtick_str {
                if self.lang == Lang::JsTs {
                    if bytes[i] == b'\\' && i + 1 < len {
                        out.push(b' ');
                        out.push(b' ');
                        i += 2;
                    } else if i + 1 < len && bytes[i] == b'$' && bytes[i + 1] == b'{' {
                        // Enter template expression `${...}`: keep braces balanced and unmask inner code.
                        out.push(b' ');
                        out.push(b'{');
                        i += 2;
                        self.template_expr_braces.push(0);
                        self.in_backtick_str = false;
                    } else if bytes[i] == b'`' {
                        out.push(b' ');
                        i += 1;
                        self.in_backtick_str = false;
                    } else {
                        out.push(b' ');
                        i += 1;
                    }
                } else {
                    // Go raw backtick string (no escapes)
                    out.push(b' ');
                    if bytes[i] == b'`' {
                        self.in_backtick_str = false;
                    }
                    i += 1;
                }
                continue;
            }

            // 5. Inside double-quoted string
            if self.in_double_str {
                if bytes[i] == b'\\' && i + 1 < len {
                    out.push(b' ');
                    out.push(b' ');
                    i += 2;
                } else if bytes[i] == b'"' {
                    out.push(b' ');
                    i += 1;
                    self.in_double_str = false;
                } else {
                    out.push(b' ');
                    i += 1;
                }
                continue;
            }

            // 6. Inside single-quoted string
            if self.in_single_str {
                if bytes[i] == b'\\' && i + 1 < len {
                    out.push(b' ');
                    out.push(b' ');
                    i += 2;
                } else if bytes[i] == b'\'' {
                    out.push(b' ');
                    i += 1;
                    self.in_single_str = false;
                } else {
                    out.push(b' ');
                    i += 1;
                }
                continue;
            }

            // --- Normal code state ---
            let b = bytes[i];

            // Line comments
            if supports_slash_line && b == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
                out.resize(len, b' ');
                break;
            }
            if supports_hash_comment && b == b'#' {
                out.resize(len, b' ');
                break;
            }
            if self.lang == Lang::Generic && b == b'#' && !looks_like_attr_or_preproc(bytes, i) {
                out.resize(len, b' ');
                break;
            }
            if self.lang == Lang::Lua && b == b'-' && i + 1 < len && bytes[i + 1] == b'-' {
                if i + 3 < len && bytes[i + 2] == b'[' && bytes[i + 3] == b'[' {
                    out.extend_from_slice(b"    ");
                    i += 4;
                    self.block_comment_depth = 1;
                    continue;
                }
                out.resize(len, b' ');
                break;
            }
            // Zig multiline string `\\...`
            if self.lang == Lang::Zig && b == b'\\' && i + 1 < len && bytes[i + 1] == b'\\' {
                out.resize(len, b' ');
                break;
            }

            // Block comment start `/*`
            if supports_c_block && b == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
                out.push(b' ');
                out.push(b' ');
                i += 2;
                self.block_comment_depth = 1;
                continue;
            }

            // Rust raw string: r"...", r#"..."#, br#"..."#, cr#"..."#
            if matches!(self.lang, Lang::Rust | Lang::Generic) && b == b'r' {
                let valid_prefix = i == 0
                    || !is_ident_byte(bytes[i - 1])
                    || ((bytes[i - 1] == b'b' || bytes[i - 1] == b'c')
                        && (i < 2 || !is_ident_byte(bytes[i - 2])));
                if valid_prefix {
                    let mut h = 0;
                    while i + 1 + h < len && bytes[i + 1 + h] == b'#' {
                        h += 1;
                    }
                    if i + 1 + h < len && bytes[i + 1 + h] == b'"' {
                        out.push(b' ');
                        for _ in 0..=h {
                            out.push(b' ');
                        }
                        i += 2 + h;
                        self.rust_raw_hashes = Some(h);
                        continue;
                    }
                }
            }

            // Triple-quoted strings
            if supports_triple_quotes && b == b'"' && i + 2 < len && bytes[i + 1] == b'"' && bytes[i + 2] == b'"' {
                out.extend_from_slice(b"   ");
                i += 3;
                self.in_triple_double = true;
                continue;
            }
            if self.lang == Lang::Python && b == b'\'' && i + 2 < len && bytes[i + 1] == b'\'' && bytes[i + 2] == b'\'' {
                out.extend_from_slice(b"   ");
                i += 3;
                self.in_triple_single = true;
                continue;
            }

            // Backtick strings (JS/TS template literals, Go raw strings)
            if matches!(self.lang, Lang::JsTs | Lang::Go | Lang::Generic) && b == b'`' {
                out.push(b' ');
                i += 1;
                self.in_backtick_str = true;
                continue;
            }

            // Double-quoted string
            if b == b'"' {
                out.push(b' ');
                i += 1;
                self.in_double_str = true;
                continue;
            }

            // Single-quoted string OR char literal (preserving Rust lifetimes!)
            if b == b'\'' {
                if single_quote_is_string {
                    out.push(b' ');
                    i += 1;
                    self.in_single_str = true;
                    continue;
                }
                if let Some(end_excl) = match_char_literal(line, i) {
                    for _ in i..end_excl {
                        out.push(b' ');
                    }
                    i = end_excl;
                    continue;
                }
            }

            // Track braces inside JS/TS template interpolations `${...}`
            if self.lang == Lang::JsTs && !self.template_expr_braces.is_empty() {
                if b == b'{' {
                    if let Some(top) = self.template_expr_braces.last_mut() {
                        *top += 1;
                    }
                    out.push(b'{');
                    i += 1;
                    continue;
                } else if b == b'}' {
                    if let Some(&top) = self.template_expr_braces.last() {
                        if top == 0 {
                            self.template_expr_braces.pop();
                            self.in_backtick_str = true;
                            out.push(b'}');
                            i += 1;
                            continue;
                        } else if let Some(top_mut) = self.template_expr_braces.last_mut() {
                            *top_mut -= 1;
                        }
                    }
                }
            }

            // Copy non-comment, non-string byte verbatim (UTF-8 safe).
            out.push(b);
            i += 1;
        }

        // Single-line double/single-quoted strings don't cross unescaped line breaks in most languages
        // (prevents a stray unclosed quote in a comment-like macro or regex from poisoning the whole file).
        if !matches!(self.lang, Lang::Rust | Lang::Php) {
            let ends_with_continuation = bytes.last() == Some(&b'\\');
            if !ends_with_continuation {
                self.in_double_str = false;
                self.in_single_str = false;
            }
        }

        // Safety: every byte copied outside strings/comments is verbatim from valid UTF-8 `line`,
        // and inside strings/comments every byte was replaced by ASCII `b' '`.
        let masked = String::from_utf8(out).unwrap_or_else(|_| " ".repeat(len));
        (masked, started_in_str)
    }
}

fn looks_like_attr_or_preproc(bytes: &[u8], i: usize) -> bool {
    if i + 1 >= bytes.len() {
        return false;
    }
    let next = bytes[i + 1];
    if next == b'[' || (next == b'!' && i + 2 < bytes.len() && bytes[i + 2] == b'[') {
        return true;
    }
    let rest = &bytes[i + 1..];
    for kw in [
        b"include".as_slice(),
        b"define",
        b"ifdef",
        b"ifndef",
        b"if ",
        b"elif",
        b"else",
        b"endif",
        b"pragma",
        b"undef",
        b"error",
        b"warning",
    ] {
        if rest.starts_with(kw) {
            return true;
        }
    }
    false
}

/// Match a character literal like `'a'`, `'{'`, `'\''`, `'\n'`, `'\x7b'`, `'\u{7b}'`, `'🦀'`.
/// Returns exclusive end byte index if valid, `None` for Rust lifetimes like `'a` or `'static`.
fn match_char_literal(line: &str, start: usize) -> Option<usize> {
    let bytes = line.as_bytes();
    let len = bytes.len();
    if start + 2 >= len || bytes[start] != b'\'' {
        return None;
    }
    if bytes[start + 1] == b'\\' {
        // Escaped char literal: scan up to 12 bytes for closing `'`
        let mut j = start + 2;
        if j >= len {
            return None;
        }
        // Skip the escaped character itself (e.g. `\'` or `\\`)
        j += 1;
        let limit = (start + 14).min(len);
        while j < limit {
            if bytes[j] == b'\'' {
                return Some(j + 1);
            }
            if bytes[j].is_ascii_whitespace() {
                return None;
            }
            j += 1;
        }
        return None;
    }
    if bytes[start + 1] == b'\'' {
        return None;
    }
    let ch = line[start + 1..].chars().next()?;
    let end_quote = start + 1 + ch.len_utf8();
    if end_quote < len && bytes[end_quote] == b'\'' {
        Some(end_quote + 1)
    } else {
        None
    }
}

fn mask_all_lines(lines: &[&str], lang: Lang) -> (Vec<String>, Vec<bool>) {
    let mut masker = LineMasker::new(lang);
    let mut masked = Vec::with_capacity(lines.len());
    let mut starts_in_str = Vec::with_capacity(lines.len());
    for line in lines {
        let (m, s) = masker.mask_line(line);
        masked.push(m);
        starts_in_str.push(s);
    }
    (masked, starts_in_str)
}

// ---------------------------------------------------------------------------
// Identifier & Token Helpers
// ---------------------------------------------------------------------------

#[inline]
fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

#[inline]
fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn contains_whole_word(masked: &str, word: &str) -> bool {
    let wb = word.as_bytes();
    let mb = masked.as_bytes();
    if wb.is_empty() || wb.len() > mb.len() {
        return false;
    }
    let mut start = 0;
    while let Some(rel) = masked[start..].find(word) {
        let pos = start + rel;
        let left_ok = pos == 0 || !is_ident_byte(mb[pos - 1]);
        let right_pos = pos + wb.len();
        let right_ok = right_pos == mb.len() || !is_ident_byte(mb[right_pos]);
        if left_ok && right_ok {
            return true;
        }
        start = pos + word.chars().next().map_or(1, char::len_utf8);
    }
    false
}

/// The names a file mentions, one per line. A single text, because a set of strings per file takes
/// several times the memory and a big repo has thousands of files.
fn extract_identifiers(masked_lines: &[String]) -> Box<str> {
    let mut refs: HashSet<&str> = HashSet::new();
    for line in masked_lines {
        let b = line.as_bytes();
        let mut i = 0;
        while i < b.len() {
            if is_ident_start(b[i]) {
                let start = i;
                i += 1;
                while i < b.len() && is_ident_byte(b[i]) {
                    i += 1;
                }
                if i - start >= 2 {
                    refs.insert(&line[start..i]);
                }
            } else {
                i += 1;
            }
        }
    }
    let mut names: Vec<&str> = refs.into_iter().collect();
    names.sort_unstable();
    names.join("\n").into()
}

fn leading_indent(line: &str) -> usize {
    let mut cols = 0;
    for b in line.bytes() {
        match b {
            b' ' => cols += 1,
            b'\t' => cols += 4,
            _ => break,
        }
    }
    cols
}

fn brace_delta(masked: &str) -> (usize, usize) {
    let mut opens = 0;
    let mut closes = 0;
    for b in masked.bytes() {
        match b {
            b'{' => opens += 1,
            b'}' => closes += 1,
            _ => {}
        }
    }
    (opens, closes)
}

fn leading_closing_braces(masked: &str) -> usize {
    let mut count = 0;
    for b in masked.bytes() {
        match b {
            b' ' | b'\t' => {}
            b'}' => count += 1,
            _ => break,
        }
    }
    count
}

fn next_ident(s: &str) -> Option<(&str, &str)> {
    let s = s.trim_start();
    let b = s.as_bytes();
    if b.is_empty() || !is_ident_start(b[0]) {
        return None;
    }
    let mut end = 1;
    while end < b.len() && is_ident_byte(b[end]) {
        end += 1;
    }
    Some((&s[..end], &s[end..]))
}

fn strip_kw<'a>(s: &'a str, kw: &str) -> Option<&'a str> {
    let s = s.trim_start();
    let rest = s.strip_prefix(kw)?;
    if rest.is_empty() || !is_ident_byte(rest.as_bytes()[0]) {
        Some(rest)
    } else {
        None
    }
}

/// Extract clean signature from `lines[idx..]` stopping before `{` (for brace langs) or
/// at header `:` (for Python) or end of statement `;`, collapsing whitespace neatly.
fn build_signature(lines: &[&str], masked: &[String], idx: usize, lang: Lang, max_chars: usize) -> String {
    let raw = collect_header_text(lines, masked, idx, lang, false);
    let collapsed = collapse_whitespace(&raw);
    truncate_chars(&collapsed, max_chars)
}

/// Collect the header text for a definition starting at `idx`.
/// When `strip_bodies` is true, also strips single-line bodies (`{ ... }`, Python `: body`, TS `=> body`).
fn collect_header_text(
    lines: &[&str],
    masked: &[String],
    idx: usize,
    lang: Lang,
    strip_bodies: bool,
) -> String {
    let mut out = String::new();
    let mut paren_depth: i32 = 0;
    let mut angle_depth: i32 = 0;
    let mut saw_eq = false;
    let mut saw_close_paren = false;
    let max_lines = (idx + 10).min(lines.len());

    for j in idx..max_lines {
        let orig = lines[j];
        let mask = &masked[j];
        let mb = mask.as_bytes();

        // Trim trailing comment region using masked line (comments became spaces at EOL).
        let code_end = mb.iter().rposition(|&b| !b.is_ascii_whitespace()).map(|p| p + 1).unwrap_or(0);
        if code_end == 0 {
            if j > idx {
                break;
            }
            continue;
        }

        let mut slice_end = code_end;
        let mut done = false;

        let mut k = 0;
        while k < code_end {
            match mb[k] {
                b'(' | b'[' => paren_depth += 1,
                b')' | b']' => {
                    if mb[k] == b')' {
                        saw_close_paren = true;
                    }
                    paren_depth = (paren_depth - 1).max(0);
                }
                b'<' if matches!(lang, Lang::Rust | Lang::JsTs | Lang::JavaCs | Lang::Kotlin | Lang::Swift | Lang::CFamily | Lang::Scala | Lang::Generic) => {
                    angle_depth += 1;
                }
                b'>' if angle_depth > 0 => {
                    // Ignore `->` and `=>`
                    if k == 0 || (mb[k - 1] != b'-' && mb[k - 1] != b'=') {
                        angle_depth -= 1;
                    }
                }
                b'{' if paren_depth == 0 => {
                    slice_end = k;
                    done = true;
                    break;
                }
                b';' if paren_depth == 0 => {
                    slice_end = k;
                    done = true;
                    break;
                }
                b':' if lang == Lang::Python && paren_depth == 0 => {
                    // Python header ends at `:` after `)` or after `class Name`
                    let is_class = lines[idx].trim_start().starts_with("class ");
                    if saw_close_paren || is_class {
                        slice_end = if strip_bodies { k } else { k + 1 };
                        done = true;
                        break;
                    }
                }
                b'=' => {
                    if k + 1 < code_end && mb[k + 1] == b'>' {
                        // Arrow function `=>` in JS/TS (only after top-level `=` assignment)
                        if strip_bodies && matches!(lang, Lang::JsTs | Lang::Generic) && paren_depth == 0 && angle_depth == 0 && saw_eq {
                            slice_end = k;
                            done = true;
                            break;
                        }
                        k += 1;
                    } else if paren_depth == 0 && angle_depth == 0 {
                        saw_eq = true;
                    }
                }
                _ => {}
            }
            k += 1;
        }

        // Take corresponding slice from original line (preserving string literals in default args)
        // while skipping pure-comment regions.
        let part = orig[..slice_end.min(orig.len())].trim();
        if !part.is_empty() {
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str(part);
        }

        if done {
            break;
        }

        // Stop on single-line definitions for languages without `{` or `;`
        if paren_depth == 0 && angle_depth == 0 {
            if matches!(lang, Lang::Ruby | Lang::Elixir | Lang::Lua) {
                break;
            }
            // In Rust/Go/TS/etc., only keep reading continuation lines if header clearly continues
            // (e.g., `where` clause, open parens, or trailing return type arrow / comma).
            let trimmed_m = mask[..code_end].trim_end();
            let next_is_where = j + 1 < max_lines && masked[j + 1].trim_start().starts_with("where");
            let next_starts_brace = j + 1 < max_lines && masked[j + 1].trim_start().starts_with('{');
            let continues = trimmed_m.ends_with(',')
                || trimmed_m.ends_with("->")
                || trimmed_m.ends_with('(')
                || trimmed_m.ends_with('<')
                || trimmed_m == "where"
                || trimmed_m.ends_with(" where")
                || next_is_where;
            if !continues || next_starts_brace {
                break;
            }
        }
    }

    out.trim_end_matches(['{', ';', ' ']).to_string()
}

fn collapse_whitespace(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_ws = false;
    for ch in s.chars() {
        if ch.is_whitespace() {
            if !prev_ws && !out.is_empty() {
                out.push(' ');
                prev_ws = true;
            }
        } else {
            out.push(ch);
            prev_ws = false;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

// ---------------------------------------------------------------------------
// Multi-Language Definition Extractor
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct SymbolDef {
    name: String,
    qualified: Option<String>,
    line: usize,
    signature: String,
    is_public: bool,
    is_impl: bool,
    priority: u8,
}

fn extract_definitions(lines: &[&str], masked: &[String], lang: Lang) -> Vec<SymbolDef> {
    match lang {
        Lang::Rust => extract_rust_defs(lines, masked),
        Lang::JsTs => extract_jsts_defs(lines, masked),
        Lang::Python => extract_python_defs(lines, masked),
        Lang::Go => extract_go_defs(lines, masked),
        Lang::CFamily => extract_c_family_defs(lines, masked),
        Lang::JavaCs => extract_java_cs_defs(lines, masked),
        Lang::Kotlin => extract_kotlin_defs(lines, masked),
        Lang::Swift => extract_swift_defs(lines, masked),
        Lang::Ruby => extract_ruby_defs(lines, masked),
        Lang::Zig => extract_zig_defs(lines, masked),
        Lang::Php => extract_php_defs(lines, masked),
        Lang::Elixir => extract_elixir_defs(lines, masked),
        Lang::Scala => extract_scala_defs(lines, masked),
        Lang::Lua => extract_lua_defs(lines, masked),
        Lang::Generic => extract_generic_defs(lines, masked),
    }
}

fn extract_rust_defs(lines: &[&str], masked: &[String]) -> Vec<SymbolDef> {
    let mut defs = Vec::new();
    let mut brace_depth: usize = 0;
    // Stack of (depth_inside_block, target_type_name) for impl / trait blocks.
    let mut scope_stack: Vec<(usize, String)> = Vec::new();
    let mut pending_scope: Option<String> = None;
    let mut in_fn_depth: Option<usize> = None;
    let mut pending_fn_block = false;
    let mut in_test_mod_depth: Option<usize> = None;
    let mut pending_test_mod = false;
    let mut saw_cfg_test = false;
    let mut saw_test_attr = false;
    let mut saw_macro_export = false;

    for idx in 0..lines.len() {
        let orig = lines[idx].trim();
        let m = masked[idx].trim();

        // Update depth for leading closing braces before inspecting current line.
        let lead_close = leading_closing_braces(&masked[idx]);
        let effective_depth = brace_depth.saturating_sub(lead_close);
        while scope_stack.last().is_some_and(|(d, _)| *d > effective_depth) {
            scope_stack.pop();
        }
        if in_fn_depth.is_some_and(|d| d > effective_depth) {
            in_fn_depth = None;
        }
        if in_test_mod_depth.is_some_and(|d| d > effective_depth) {
            in_test_mod_depth = None;
        }

        if orig.starts_with("#[") {
            if orig.contains("cfg(test)") {
                saw_cfg_test = true;
            }
            if orig.contains("test]") || orig.contains("::test]") || orig.contains("tokio::test") {
                saw_test_attr = true;
            }
            if orig.contains("macro_export") {
                saw_macro_export = true;
            }
        } else if !m.is_empty() {
            let inside_fn = in_fn_depth.is_some();
            let inside_test = in_test_mod_depth.is_some() || saw_test_attr || saw_cfg_test;
            let current_scope = scope_stack.last().map(|(_, s)| s.as_str());

            if let Some((mut def, opens_scope, is_fn, is_mod)) =
                parse_rust_line(lines, masked, idx, current_scope, inside_fn, saw_macro_export)
            {
                if inside_test {
                    def.priority = 1;
                }
                defs.push(def);
                if let Some(sc) = opens_scope {
                    pending_scope = Some(sc);
                }
                if is_fn {
                    pending_fn_block = true;
                }
                if is_mod && saw_cfg_test {
                    pending_test_mod = true;
                }
            }
            if !orig.starts_with("///") && !orig.starts_with("//") {
                saw_cfg_test = false;
                saw_test_attr = false;
                saw_macro_export = false;
            }
        }

        let (opens, closes) = brace_delta(&masked[idx]);
        let prev_depth = brace_depth;
        brace_depth = brace_depth.saturating_add(opens).saturating_sub(closes);

        if opens > 0 {
            let block_depth = prev_depth.saturating_sub(lead_close) + 1;
            if let Some(sc) = pending_scope.take() {
                if brace_depth >= block_depth {
                    scope_stack.push((block_depth, sc));
                }
            }
            if pending_fn_block {
                pending_fn_block = false;
                if brace_depth >= block_depth && in_fn_depth.is_none() {
                    in_fn_depth = Some(block_depth);
                }
            }
            if pending_test_mod {
                pending_test_mod = false;
                if brace_depth >= block_depth {
                    in_test_mod_depth = Some(block_depth);
                }
            }
        } else if m.ends_with(';') {
            pending_scope = None;
            pending_fn_block = false;
            pending_test_mod = false;
        }

        while scope_stack.last().is_some_and(|(d, _)| *d > brace_depth) {
            scope_stack.pop();
        }
        if in_fn_depth.is_some_and(|d| d > brace_depth) {
            in_fn_depth = None;
        }
        if in_test_mod_depth.is_some_and(|d| d > brace_depth) {
            in_test_mod_depth = None;
        }
    }

    defs
}

fn parse_rust_line(
    lines: &[&str],
    masked: &[String],
    idx: usize,
    current_scope: Option<&str>,
    inside_fn: bool,
    saw_macro_export: bool,
) -> Option<(SymbolDef, Option<String>, bool, bool)> {
    let mut s = masked[idx].trim_start();
    if s.is_empty() {
        return None;
    }

    // macro_rules! name
    if let Some(rest) = s.strip_prefix("macro_rules!") {
        let (name, _) = next_ident(rest)?;
        let sig = build_signature(lines, masked, idx, Lang::Rust, MAX_SIG_DISPLAY_CHARS);
        return Some((
            SymbolDef {
                name: name.to_string(),
                qualified: None,
                line: idx + 1,
                signature: sig,
                is_public: saw_macro_export,
                is_impl: false,
                priority: if saw_macro_export { 6 } else { 3 },
            },
            None,
            false,
            false,
        ));
    }

    // Visibility: pub / pub(...)
    let mut is_public = false;
    if let Some(rest) = strip_kw(s, "pub") {
        is_public = true;
        s = rest.trim_start();
        if s.starts_with('(') {
            if let Some(close) = s.find(')') {
                s = s[close + 1..].trim_start();
            }
        }
    }

    // Optional modifiers before item keyword
    loop {
        if let Some(r) = strip_kw(s, "default")
            .or_else(|| strip_kw(s, "async"))
            .or_else(|| strip_kw(s, "unsafe"))
            .or_else(|| strip_kw(s, "extern"))
        {
            s = r.trim_start();
        } else if let Some(r) = strip_kw(s, "const") {
            // Distinguish `const fn` from `const FOO: ...`
            let after = r.trim_start();
            if strip_kw(after, "fn").is_some()
                || strip_kw(after, "unsafe").is_some()
                || strip_kw(after, "extern").is_some()
            {
                s = after;
            } else {
                break;
            }
        } else {
            break;
        }
    }

    // fn <name>
    if let Some(rest) = strip_kw(s, "fn") {
        let (name, _) = next_ident(rest)?;
        let qualified = current_scope.map(|sc| format!("{sc}::{name}"));
        let sig = build_signature(lines, masked, idx, Lang::Rust, MAX_SIG_DISPLAY_CHARS);
        let priority = if inside_fn {
            1
        } else if is_public {
            7
        } else {
            4
        };
        return Some((
            SymbolDef {
                name: name.to_string(),
                qualified,
                line: idx + 1,
                signature: sig,
                is_public: is_public && !inside_fn,
                is_impl: false,
                priority,
            },
            None,
            true,
            false,
        ));
    }

    // Skip non-fn items inside function bodies to keep outlines & graphs noise-free.
    if inside_fn {
        return None;
    }

    // struct / enum / trait
    for (kw, prio, opens_scope) in [("struct", 9, false), ("enum", 9, false), ("trait", 9, true)] {
        if let Some(rest) = strip_kw(s, kw) {
            let (name, _) = next_ident(rest)?;
            let sig = build_signature(lines, masked, idx, Lang::Rust, MAX_SIG_DISPLAY_CHARS);
            return Some((
                SymbolDef {
                    name: name.to_string(),
                    qualified: None,
                    line: idx + 1,
                    signature: sig,
                    is_public,
                    is_impl: false,
                    priority: if is_public { prio } else { prio - 2 },
                },
                opens_scope.then(|| name.to_string()),
                false,
                false,
            ));
        }
    }

    // type <Name>
    if let Some(rest) = strip_kw(s, "type") {
        let (name, _) = next_ident(rest)?;
        let sig = build_signature(lines, masked, idx, Lang::Rust, MAX_SIG_DISPLAY_CHARS);
        return Some((
            SymbolDef {
                name: name.to_string(),
                qualified: current_scope.map(|sc| format!("{sc}::{name}")),
                line: idx + 1,
                signature: sig,
                is_public,
                is_impl: false,
                priority: if is_public { 6 } else { 3 },
            },
            None,
            false,
            false,
        ));
    }

    // const / static (public or top-level constants only)
    if let Some(rest) = strip_kw(s, "const").or_else(|| strip_kw(s, "static")) {
        let rest = strip_kw(rest, "mut").unwrap_or(rest);
        let (name, after) = next_ident(rest)?;
        if after.trim_start().starts_with(':') && (is_public || current_scope.is_none()) {
            let sig = build_signature(lines, masked, idx, Lang::Rust, MAX_SIG_DISPLAY_CHARS);
            return Some((
                SymbolDef {
                    name: name.to_string(),
                    qualified: current_scope.map(|sc| format!("{sc}::{name}")),
                    line: idx + 1,
                    signature: sig,
                    is_public,
                    is_impl: false,
                    priority: if is_public { 5 } else { 2 },
                },
                None,
                false,
                false,
            ));
        }
    }

    // mod <name>
    if let Some(rest) = strip_kw(s, "mod") {
        let (name, _) = next_ident(rest)?;
        let sig = build_signature(lines, masked, idx, Lang::Rust, MAX_SIG_DISPLAY_CHARS);
        return Some((
            SymbolDef {
                name: name.to_string(),
                qualified: None,
                line: idx + 1,
                signature: sig,
                is_public,
                is_impl: false,
                priority: if is_public { 5 } else { 2 },
            },
            None,
            false,
            true,
        ));
    }

    // impl [<...>] [Trait for] Type [<...>]
    if let Some(rest) = strip_kw(s, "impl") {
        let target = extract_rust_impl_target(rest)?;
        let sig = build_signature(lines, masked, idx, Lang::Rust, MAX_SIG_DISPLAY_CHARS);
        return Some((
            SymbolDef {
                name: target.clone(),
                qualified: None,
                line: idx + 1,
                signature: sig,
                is_public: false,
                is_impl: true,
                priority: 3,
            },
            Some(target),
            false,
            false,
        ));
    }

    None
}

fn extract_rust_impl_target(rest: &str) -> Option<String> {
    let mut s = rest.trim_start();
    // Skip leading generic params `<...>` on `impl<T: ...>`
    if s.starts_with('<') {
        s = skip_balanced_angles(s)?;
    }
    // Truncate at `{` or `where`
    let end_pos = s.find('{').unwrap_or(s.len());
    let mut head = s[..end_pos].trim();
    if let Some(w) = find_kw_pos(head, "where") {
        head = head[..w].trim();
    }
    // If `Trait for Type`, take the part after ` for `
    if let Some(for_pos) = find_kw_pos(head, "for") {
        head = head[for_pos + 3..].trim();
    }
    // Strip leading `&`, `mut`, `dyn`, `'` lifetime
    let head = head.trim_start_matches(['&', ' ']);
    let head = strip_kw(head, "mut").unwrap_or(head).trim_start();
    // Strip trailing generic args `<...>` from the target type
    let before_gen = head.split('<').next().unwrap_or(head).trim();
    // Take final path segment (`crate::foo::Bar` -> `Bar`)
    let ident_part = before_gen.rsplit("::").next().unwrap_or(before_gen).trim();
    let (name, _) = next_ident(ident_part)?;
    Some(name.to_string())
}

fn skip_balanced_angles(s: &str) -> Option<&str> {
    let b = s.as_bytes();
    if b.first() != Some(&b'<') {
        return Some(s);
    }
    let mut depth = 0usize;
    for (i, &c) in b.iter().enumerate() {
        match c {
            b'<' => depth += 1,
            b'>' if i == 0 || (b[i - 1] != b'-' && b[i - 1] != b'=') => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(s[i + 1..].trim_start());
                }
            }
            _ => {}
        }
    }
    None
}

fn find_kw_pos(s: &str, kw: &str) -> Option<usize> {
    let b = s.as_bytes();
    let kb = kw.as_bytes();
    let mut depth = 0usize;
    let mut i = 0;
    while i + kb.len() <= b.len() {
        match b[i] {
            b'<' | b'(' | b'[' => depth += 1,
            b'>' | b')' | b']' => depth = depth.saturating_sub(1),
            _ if depth == 0 && &b[i..i + kb.len()] == kb => {
                let left_ok = i == 0 || !is_ident_byte(b[i - 1]);
                let right_ok = i + kb.len() == b.len() || !is_ident_byte(b[i + kb.len()]);
                if left_ok && right_ok {
                    return Some(i);
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

fn extract_jsts_defs(lines: &[&str], masked: &[String]) -> Vec<SymbolDef> {
    let mut defs = Vec::new();
    let mut brace_depth: usize = 0;
    // (depth_inside_class, class_name, class_is_public)
    let mut class_stack: Vec<(usize, String, bool)> = Vec::new();
    let mut pending_class: Option<(String, bool)> = None;

    for idx in 0..lines.len() {
        let lead_close = leading_closing_braces(&masked[idx]);
        let eff_depth = brace_depth.saturating_sub(lead_close);
        while class_stack.last().is_some_and(|(d, _, _)| *d > eff_depth) {
            class_stack.pop();
        }

        let m = masked[idx].trim();
        if !m.is_empty() {
            let class_ctx = class_stack
                .last()
                .filter(|(d, _, _)| *d == eff_depth)
                .map(|(_, name, pub_flag)| (name.as_str(), *pub_flag));

            if let Some((def, opens_class)) = parse_jsts_line(lines, masked, idx, eff_depth, class_ctx) {
                defs.push(def);
                if let Some(cls) = opens_class {
                    pending_class = Some(cls);
                }
            }
        }

        let (opens, closes) = brace_delta(&masked[idx]);
        let prev_depth = brace_depth;
        brace_depth = brace_depth.saturating_add(opens).saturating_sub(closes);

        if opens > 0 {
            let block_depth = prev_depth.saturating_sub(lead_close) + 1;
            if let Some((cname, cpub)) = pending_class.take() {
                if brace_depth >= block_depth {
                    class_stack.push((block_depth, cname, cpub));
                }
            }
        }
        while class_stack.last().is_some_and(|(d, _, _)| *d > brace_depth) {
            class_stack.pop();
        }
    }

    defs
}

fn parse_jsts_line(
    lines: &[&str],
    masked: &[String],
    idx: usize,
    brace_depth: usize,
    class_ctx: Option<(&str, bool)>,
) -> Option<(SymbolDef, Option<(String, bool)>)> {
    let mut s = masked[idx].trim_start();
    if s.is_empty() {
        return None;
    }

    let mut is_exported = false;
    if let Some(r) = strip_kw(s, "export") {
        is_exported = true;
        s = r.trim_start();
        if let Some(r2) = strip_kw(s, "default") {
            s = r2.trim_start();
        }
    }
    if let Some(r) = strip_kw(s, "declare") {
        s = r.trim_start();
    }
    if let Some(r) = strip_kw(s, "abstract") {
        s = r.trim_start();
    }
    if let Some(r) = strip_kw(s, "async") {
        // Keep note for class methods too
        if strip_kw(r.trim_start(), "function").is_some() {
            s = r.trim_start();
        }
    }

    // function [*] <name>(...)
    if let Some(r) = strip_kw(s, "function") {
        let r = r.trim_start().strip_prefix('*').unwrap_or(r).trim_start();
        let (name, _) = next_ident(r)?;
        let sig = build_signature(lines, masked, idx, Lang::JsTs, MAX_SIG_DISPLAY_CHARS);
        return Some((
            SymbolDef {
                name: name.to_string(),
                qualified: None,
                line: idx + 1,
                signature: sig,
                is_public: is_exported,
                is_impl: false,
                priority: if is_exported { 8 } else if brace_depth == 0 { 5 } else { 2 },
            },
            None,
        ));
    }

    // class / interface / type / enum / namespace
    for (kw, prio, is_class) in [
        ("class", 9, true),
        ("interface", 9, false),
        ("enum", 8, false),
        ("type", 7, false),
        ("namespace", 6, false),
    ] {
        // Handle `const enum`
        let check = if kw == "enum" {
            strip_kw(s, "const").unwrap_or(s)
        } else {
            s
        };
        if let Some(r) = strip_kw(check, kw) {
            let (name, after) = next_ident(r)?;
            if kw == "type" && !after.trim_start().starts_with(['=', '<']) {
                continue;
            }
            let sig = build_signature(lines, masked, idx, Lang::JsTs, MAX_SIG_DISPLAY_CHARS);
            let opens_cls = is_class.then(|| (name.to_string(), is_exported));
            return Some((
                SymbolDef {
                    name: name.to_string(),
                    qualified: None,
                    line: idx + 1,
                    signature: sig,
                    is_public: is_exported,
                    is_impl: false,
                    priority: if is_exported { prio } else { prio - 2 },
                },
                opens_cls,
            ));
        }
    }

    // Top-level / exported `const foo = (...) =>` or `const foo = function(...)` or exported const
    if brace_depth == 0 || is_exported {
        if let Some(r) = strip_kw(s, "const")
            .or_else(|| strip_kw(s, "let"))
            .or_else(|| strip_kw(s, "var"))
        {
            let (name, after) = next_ident(r)?;
            let after_t = after.trim_start();
            if after_t.starts_with(['=', ':']) {
                let is_fn_val = after.contains("=>")
                    || after.contains("function")
                    || after.contains("class ");
                if is_exported || is_fn_val {
                    let sig = build_signature(lines, masked, idx, Lang::JsTs, MAX_SIG_DISPLAY_CHARS);
                    return Some((
                        SymbolDef {
                            name: name.to_string(),
                            qualified: None,
                            line: idx + 1,
                            signature: sig,
                            is_public: is_exported,
                            is_impl: false,
                            priority: if is_exported && is_fn_val { 7 } else if is_exported { 5 } else { 4 },
                        },
                        None,
                    ));
                }
            }
        }
    }

    // Class methods (only directly at class body depth!)
    if let Some((class_name, class_pub)) = class_ctx {
        let mut ms = masked[idx].trim_start();
        let mut is_private = false;
        loop {
            if let Some(r) = strip_kw(ms, "private").or_else(|| strip_kw(ms, "protected")) {
                is_private = true;
                ms = r.trim_start();
            } else if let Some(r) = strip_kw(ms, "public")
                .or_else(|| strip_kw(ms, "static"))
                .or_else(|| strip_kw(ms, "readonly"))
                .or_else(|| strip_kw(ms, "override"))
                .or_else(|| strip_kw(ms, "abstract"))
                .or_else(|| strip_kw(ms, "async"))
                .or_else(|| strip_kw(ms, "get"))
                .or_else(|| strip_kw(ms, "set"))
            {
                ms = r.trim_start();
            } else {
                break;
            }
        }
        let ms = ms.strip_prefix('*').unwrap_or(ms).trim_start();
        if let Some((name, after)) = next_ident(ms) {
            if !is_control_keyword(name) {
                let mut after_t = after.trim_start();
                if after_t.starts_with('<') {
                    if let Some(rest) = skip_balanced_angles(after_t) {
                        after_t = rest;
                    }
                }
                if after_t.starts_with('(') {
                    let sig = build_signature(lines, masked, idx, Lang::JsTs, MAX_SIG_DISPLAY_CHARS);
                    let pub_method = class_pub && !is_private && !name.starts_with('_');
                    return Some((
                        SymbolDef {
                            name: name.to_string(),
                            qualified: Some(format!("{class_name}::{name}")),
                            line: idx + 1,
                            signature: sig,
                            is_public: pub_method,
                            is_impl: false,
                            priority: if pub_method { 6 } else { 4 },
                        },
                        None,
                    ));
                }
            }
        }
    }

    None
}

fn extract_python_defs(lines: &[&str], masked: &[String]) -> Vec<SymbolDef> {
    let mut defs = Vec::new();
    // (indent, class_name, class_is_public)
    let mut class_stack: Vec<(usize, String, bool)> = Vec::new();

    for idx in 0..lines.len() {
        let m = masked[idx].trim();
        if m.is_empty() {
            continue;
        }
        let indent = leading_indent(lines[idx]);
        while class_stack.last().is_some_and(|(ci, _, _)| indent <= *ci) {
            class_stack.pop();
        }

        let mut s = m;
        if let Some(r) = strip_kw(s, "async") {
            s = r.trim_start();
        }

        if let Some(r) = strip_kw(s, "def") {
            if let Some((name, _)) = next_ident(r) {
                let parent = class_stack.last();
                let parent_pub = parent.map(|(_, _, p)| *p).unwrap_or(true);
                let is_public = !name.starts_with('_') && parent_pub && (indent == 0 || parent.is_some());
                let qualified = parent.map(|(_, c, _)| format!("{c}.{name}"));
                let sig = build_signature(lines, masked, idx, Lang::Python, MAX_SIG_DISPLAY_CHARS);
                defs.push(SymbolDef {
                    name: name.to_string(),
                    qualified,
                    line: idx + 1,
                    signature: sig,
                    is_public,
                    is_impl: false,
                    priority: if is_public { 7 } else if indent == 0 { 4 } else { 3 },
                });
            }
        } else if let Some(r) = strip_kw(s, "class") {
            if let Some((name, _)) = next_ident(r) {
                let is_public = !name.starts_with('_');
                let sig = build_signature(lines, masked, idx, Lang::Python, MAX_SIG_DISPLAY_CHARS);
                defs.push(SymbolDef {
                    name: name.to_string(),
                    qualified: None,
                    line: idx + 1,
                    signature: sig,
                    is_public,
                    is_impl: false,
                    priority: if is_public { 9 } else { 5 },
                });
                class_stack.push((indent, name.to_string(), is_public));
            }
        }
    }

    defs
}

fn extract_go_defs(lines: &[&str], masked: &[String]) -> Vec<SymbolDef> {
    let mut defs = Vec::new();
    let mut in_type_group = false;

    for idx in 0..lines.len() {
        let m = masked[idx].trim();
        if m.is_empty() {
            continue;
        }
        if in_type_group {
            if m.starts_with(')') {
                in_type_group = false;
                continue;
            }
            if let Some((name, after)) = next_ident(m) {
                if !after.trim().is_empty() {
                    let is_public = name.as_bytes().first().is_some_and(u8::is_ascii_uppercase);
                    let sig = build_signature(lines, masked, idx, Lang::Go, MAX_SIG_DISPLAY_CHARS);
                    defs.push(SymbolDef {
                        name: name.to_string(),
                        qualified: None,
                        line: idx + 1,
                        signature: sig,
                        is_public,
                        is_impl: false,
                        priority: if is_public { 8 } else { 5 },
                    });
                }
            }
            continue;
        }

        if let Some(rest) = strip_kw(m, "func") {
            let rest = rest.trim_start();
            let (recv_type, after_recv) = if rest.starts_with('(') {
                if let Some(close) = rest.find(')') {
                    let recv = extract_go_receiver_type(&rest[1..close]);
                    (recv, rest[close + 1..].trim_start())
                } else {
                    continue;
                }
            } else {
                (None, rest)
            };
            if let Some((name, _)) = next_ident(after_recv) {
                let is_public = name.as_bytes().first().is_some_and(u8::is_ascii_uppercase);
                let qualified = recv_type.map(|r| format!("{r}::{name}"));
                let sig = build_signature(lines, masked, idx, Lang::Go, MAX_SIG_DISPLAY_CHARS);
                defs.push(SymbolDef {
                    name: name.to_string(),
                    qualified,
                    line: idx + 1,
                    signature: sig,
                    is_public,
                    is_impl: false,
                    priority: if is_public { 7 } else { 4 },
                });
            }
        } else if let Some(rest) = strip_kw(m, "type") {
            let rest = rest.trim_start();
            if rest.starts_with('(') {
                in_type_group = true;
                continue;
            }
            if let Some((name, _)) = next_ident(rest) {
                let is_public = name.as_bytes().first().is_some_and(u8::is_ascii_uppercase);
                let sig = build_signature(lines, masked, idx, Lang::Go, MAX_SIG_DISPLAY_CHARS);
                defs.push(SymbolDef {
                    name: name.to_string(),
                    qualified: None,
                    line: idx + 1,
                    signature: sig,
                    is_public,
                    is_impl: false,
                    priority: if is_public { 9 } else { 5 },
                });
            }
        }
    }

    defs
}

fn extract_go_receiver_type(recv: &str) -> Option<String> {
    // Handles `(s *Server)`, `(*Server)`, `(s *Server[T])`, `(Server)`
    let last_part = recv.split_whitespace().last()?;
    let stripped = last_part.trim_start_matches('*');
    let before_gen = stripped.split('[').next().unwrap_or(stripped);
    let (name, _) = next_ident(before_gen)?;
    Some(name.to_string())
}

fn extract_c_family_defs(lines: &[&str], masked: &[String]) -> Vec<SymbolDef> {
    let mut defs = Vec::new();
    let mut brace_depth: usize = 0;
    let mut scope_stack: Vec<(usize, String, bool)> = Vec::new(); // (depth, name, is_private)
    let mut pending_scope: Option<(String, bool)> = None;

    for idx in 0..lines.len() {
        let lead_close = leading_closing_braces(&masked[idx]);
        let eff_depth = brace_depth.saturating_sub(lead_close);
        while scope_stack.last().is_some_and(|(d, _, _)| *d > eff_depth) {
            scope_stack.pop();
        }

        let m = masked[idx].trim();
        if !m.is_empty() && !m.starts_with('#') {
            // C++ access specifiers
            if m == "private:" || m == "protected:" {
                if let Some(top) = scope_stack.last_mut() {
                    top.2 = true;
                }
            } else if m == "public:" {
                if let Some(top) = scope_stack.last_mut() {
                    top.2 = false;
                }
            } else if eff_depth == 0 || scope_stack.last().is_some_and(|(d, _, _)| *d == eff_depth) {
                let in_scope = scope_stack.last().filter(|(d, _, _)| *d == eff_depth);
                let scope_name = in_scope.map(|(_, n, _)| n.as_str());
                let scope_private = in_scope.map(|(_, _, p)| *p).unwrap_or(false);

                if let Some((def, opens)) = parse_c_family_line(lines, masked, idx, scope_name, scope_private) {
                    defs.push(def);
                    if let Some(op) = opens {
                        pending_scope = Some(op);
                    }
                }
            }
        }

        let (opens, closes) = brace_delta(&masked[idx]);
        let prev_depth = brace_depth;
        brace_depth = brace_depth.saturating_add(opens).saturating_sub(closes);
        if opens > 0 {
            let block_depth = prev_depth.saturating_sub(lead_close) + 1;
            if let Some((sname, priv_default)) = pending_scope.take() {
                if brace_depth >= block_depth {
                    scope_stack.push((block_depth, sname, priv_default));
                }
            }
        } else if m.ends_with(';') {
            pending_scope = None;
        }
        while scope_stack.last().is_some_and(|(d, _, _)| *d > brace_depth) {
            scope_stack.pop();
        }
    }

    defs
}

fn parse_c_family_line(
    lines: &[&str],
    masked: &[String],
    idx: usize,
    scope_name: Option<&str>,
    scope_private: bool,
) -> Option<(SymbolDef, Option<(String, bool)>)> {
    let m = masked[idx].trim();
    let mut s = m;
    if let Some(r) = strip_kw(s, "template") {
        let r = r.trim_start();
        if r.starts_with('<') {
            s = skip_balanced_angles(r).unwrap_or(r);
        }
    }
    if let Some(r) = strip_kw(s, "typedef") {
        s = r.trim_start();
    }

    // namespace / class / struct / enum / union
    for (kw, prio, opens, priv_default) in [
        ("class", 9, true, true),
        ("struct", 9, true, false),
        ("enum", 8, false, false),
        ("union", 7, false, false),
        ("namespace", 6, true, false),
    ] {
        if let Some(r) = strip_kw(s, kw) {
            let r = if kw == "enum" {
                strip_kw(r, "class").or_else(|| strip_kw(r, "struct")).unwrap_or(r)
            } else {
                r
            };
            if let Some((name, after)) = next_ident(r) {
                // Skip forward declarations like `struct Foo;` only? Actually `struct Foo {` or `class Foo :`
                if after.trim_start().starts_with(';') && kw != "namespace" {
                    return None;
                }
                let sig = build_signature(lines, masked, idx, Lang::CFamily, MAX_SIG_DISPLAY_CHARS);
                let opens_scope = opens.then(|| (name.to_string(), priv_default));
                return Some((
                    SymbolDef {
                        name: name.to_string(),
                        qualified: scope_name.map(|sc| format!("{sc}::{name}")),
                        line: idx + 1,
                        signature: sig,
                        is_public: !scope_private,
                        is_impl: false,
                        priority: prio,
                    },
                    opens_scope,
                ));
            }
        }
    }

    // Top-level or class-level C/C++ function definition/declaration
    if let Some(paren_pos) = m.find('(') {
        let before = m[..paren_pos].trim_end();
        if before.is_empty() || before.contains('=') {
            return None;
        }
        // Extract trailing identifier (possibly `Class::method`)
        let (qual, name) = extract_trailing_cpp_ident(before)?;
        if is_control_keyword(name) || name == "operator" {
            return None;
        }
        let prefix = before[..before.len() - qual.len()].trim_end();
        // Must have a return type / qualifier before name, OR be a constructor matching scope_name.
        let is_ctor = scope_name == Some(name);
        if prefix.is_empty() && !is_ctor {
            return None;
        }
        // Exclude `return foo(...)` or `delete ...`
        if let Some((first_kw, _)) = next_ident(prefix) {
            if is_control_keyword(first_kw) {
                return None;
            }
        }
        // Require `{` on this/next line or `;` (prototype) to avoid stray macros
        let has_body_or_semi = m.contains('{')
            || m.ends_with(';')
            || m.ends_with(')')
            || m.ends_with("const")
            || m.ends_with("override")
            || m.ends_with("noexcept")
            || lines.get(idx + 1).is_some_and(|nl| nl.trim_start().starts_with('{'));
        if !has_body_or_semi {
            return None;
        }
        let is_static = strip_kw(m, "static").is_some();
        let qualified = if qual.contains("::") {
            Some(qual.to_string())
        } else {
            scope_name.map(|sc| format!("{sc}::{name}"))
        };
        let sig = build_signature(lines, masked, idx, Lang::CFamily, MAX_SIG_DISPLAY_CHARS);
        let is_public = !is_static && !scope_private;
        return Some((
            SymbolDef {
                name: name.to_string(),
                qualified,
                line: idx + 1,
                signature: sig,
                is_public,
                is_impl: false,
                priority: if is_public { 6 } else { 4 },
            },
            None,
        ));
    }

    None
}

fn extract_trailing_cpp_ident(s: &str) -> Option<(&str, &str)> {
    let b = s.as_bytes();
    let mut end = b.len();
    while end > 0 && b[end - 1].is_ascii_whitespace() {
        end -= 1;
    }
    let mut start = end;
    while start > 0 && is_ident_byte(b[start - 1]) {
        start -= 1;
    }
    if start == end || !is_ident_start(b[start]) {
        return None;
    }
    let name = &s[start..end];
    let mut qstart = start;
    while qstart >= 2 && &b[qstart - 2..qstart] == b"::" {
        let mut p = qstart - 2;
        while p > 0 && is_ident_byte(b[p - 1]) {
            p -= 1;
        }
        if p == qstart - 2 {
            break;
        }
        qstart = p;
    }
    Some((&s[qstart..end], name))
}

fn extract_java_cs_defs(lines: &[&str], masked: &[String]) -> Vec<SymbolDef> {
    let mut defs = Vec::new();
    let mut brace_depth: usize = 0;
    let mut class_stack: Vec<(usize, String, bool)> = Vec::new();
    let mut pending_class: Option<(String, bool)> = None;

    for idx in 0..lines.len() {
        let lead_close = leading_closing_braces(&masked[idx]);
        let eff_depth = brace_depth.saturating_sub(lead_close);
        while class_stack.last().is_some_and(|(d, _, _)| *d > eff_depth) {
            class_stack.pop();
        }

        let m = masked[idx].trim();
        if !m.is_empty() && !m.starts_with('@') && !m.starts_with('[') {
            let mut s = m;
            let mut is_public = false;
            let mut has_visibility = false;
            loop {
                if let Some(r) = strip_kw(s, "public") {
                    is_public = true;
                    has_visibility = true;
                    s = r.trim_start();
                } else if let Some(r) = strip_kw(s, "private")
                    .or_else(|| strip_kw(s, "protected"))
                    .or_else(|| strip_kw(s, "internal"))
                {
                    has_visibility = true;
                    s = r.trim_start();
                } else if let Some(r) = strip_kw(s, "static")
                    .or_else(|| strip_kw(s, "final"))
                    .or_else(|| strip_kw(s, "abstract"))
                    .or_else(|| strip_kw(s, "sealed"))
                    .or_else(|| strip_kw(s, "partial"))
                    .or_else(|| strip_kw(s, "readonly"))
                    .or_else(|| strip_kw(s, "virtual"))
                    .or_else(|| strip_kw(s, "override"))
                    .or_else(|| strip_kw(s, "async"))
                    .or_else(|| strip_kw(s, "synchronized"))
                    .or_else(|| strip_kw(s, "extern"))
                    .or_else(|| strip_kw(s, "unsafe"))
                {
                    s = r.trim_start();
                } else {
                    break;
                }
            }

            let mut matched_type = false;
            for (kw, is_iface) in [
                ("class", false),
                ("interface", true),
                ("enum", false),
                ("struct", false),
                ("record", false),
            ] {
                if let Some(r) = strip_kw(s, kw) {
                    if let Some((name, _)) = next_ident(r) {
                        let sig = build_signature(lines, masked, idx, Lang::JavaCs, MAX_SIG_DISPLAY_CHARS);
                        defs.push(SymbolDef {
                            name: name.to_string(),
                            qualified: None,
                            line: idx + 1,
                            signature: sig,
                            is_public,
                            is_impl: false,
                            priority: if is_public { 9 } else { 6 },
                        });
                        pending_class = Some((name.to_string(), is_public || is_iface));
                        matched_type = true;
                    }
                    break;
                }
            }

            // Methods directly inside a class/interface/struct
            if !matched_type {
                if let Some((_, cname, c_is_iface_or_pub)) =
                    class_stack.last().filter(|(d, _, _)| *d == eff_depth)
                {
                    if let Some(paren_pos) = s.find('(') {
                        let before = s[..paren_pos].trim_end();
                        if !before.contains('=') {
                            if let Some((_, name)) = extract_trailing_cpp_ident(before) {
                                if !is_control_keyword(name) {
                                    let prefix = before[..before.len() - name.len()].trim_end();
                                    if !prefix.is_empty() || name == cname {
                                        let sig = build_signature(lines, masked, idx, Lang::JavaCs, MAX_SIG_DISPLAY_CHARS);
                                        let method_pub = is_public || (!has_visibility && *c_is_iface_or_pub);
                                        defs.push(SymbolDef {
                                            name: name.to_string(),
                                            qualified: Some(format!("{cname}::{name}")),
                                            line: idx + 1,
                                            signature: sig,
                                            is_public: method_pub,
                                            is_impl: false,
                                            priority: if method_pub { 6 } else { 4 },
                                        });
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        let (opens, closes) = brace_delta(&masked[idx]);
        let prev_depth = brace_depth;
        brace_depth = brace_depth.saturating_add(opens).saturating_sub(closes);
        if opens > 0 {
            let block_depth = prev_depth.saturating_sub(lead_close) + 1;
            if let Some((cname, cpub)) = pending_class.take() {
                if brace_depth >= block_depth {
                    class_stack.push((block_depth, cname, cpub));
                }
            }
        }
        while class_stack.last().is_some_and(|(d, _, _)| *d > brace_depth) {
            class_stack.pop();
        }
    }

    defs
}

fn extract_kotlin_defs(lines: &[&str], masked: &[String]) -> Vec<SymbolDef> {
    extract_keyword_brace_defs(
        lines,
        masked,
        Lang::Kotlin,
        &["data", "sealed", "open", "abstract", "inner", "enum", "value", "annotation", "suspend", "inline", "override", "operator", "infix", "tailrec", "external", "companion"],
        &["class", "interface", "object", "fun", "typealias"],
        &["private", "protected", "internal"],
        true,
    )
}

fn extract_swift_defs(lines: &[&str], masked: &[String]) -> Vec<SymbolDef> {
    extract_keyword_brace_defs(
        lines,
        masked,
        Lang::Swift,
        &["final", "static", "class", "mutating", "nonmutating", "override", "async", "indirect", "convenience", "required", "lazy"],
        &["class", "struct", "enum", "protocol", "actor", "extension", "func", "typealias"],
        &["private", "fileprivate"],
        true,
    )
}

fn extract_scala_defs(lines: &[&str], masked: &[String]) -> Vec<SymbolDef> {
    extract_keyword_brace_defs(
        lines,
        masked,
        Lang::Scala,
        &["sealed", "abstract", "final", "case", "implicit", "lazy", "override", "given"],
        &["class", "trait", "object", "enum", "def", "type"],
        &["private", "protected"],
        true,
    )
}

fn extract_keyword_brace_defs(
    lines: &[&str],
    masked: &[String],
    lang: Lang,
    modifiers: &[&str],
    item_kws: &[&str],
    private_kws: &[&str],
    default_public: bool,
) -> Vec<SymbolDef> {
    let mut defs = Vec::new();
    let mut brace_depth: usize = 0;
    let mut scope_stack: Vec<(usize, String)> = Vec::new();
    let mut pending_scope: Option<String> = None;

    for idx in 0..lines.len() {
        let lead_close = leading_closing_braces(&masked[idx]);
        let eff_depth = brace_depth.saturating_sub(lead_close);
        while scope_stack.last().is_some_and(|(d, _)| *d > eff_depth) {
            scope_stack.pop();
        }

        let m = masked[idx].trim();
        if !m.is_empty() {
            let mut s = m;
            let mut is_public = default_public;
            loop {
                let mut advanced = false;
                if let Some(r) = strip_kw(s, "public").or_else(|| strip_kw(s, "open")) {
                    is_public = true;
                    s = r.trim_start();
                    advanced = true;
                } else {
                    for &pk in private_kws {
                        if let Some(r) = strip_kw(s, pk) {
                            is_public = false;
                            s = r.trim_start();
                            advanced = true;
                            break;
                        }
                    }
                }
                if !advanced {
                    for &mk in modifiers {
                        if let Some(r) = strip_kw(s, mk) {
                            // Don't consume `class` modifier if followed by a class name!
                            if mk == "class" && !strip_kw(r.trim_start(), "func").is_some() {
                                continue;
                            }
                            s = r.trim_start();
                            advanced = true;
                            break;
                        }
                    }
                }
                if !advanced {
                    break;
                }
            }

            for &kw in item_kws {
                if let Some(mut r) = strip_kw(s, kw) {
                    r = r.trim_start();
                    if r.starts_with('<') {
                        r = skip_balanced_angles(r).unwrap_or(r);
                    }
                    // Kotlin extension functions `fun Foo.bar(...)`
                    if let Some((first, after)) = next_ident(r) {
                        let (name, qual) = if after.starts_with('.') {
                            if let Some((mname, _)) = next_ident(&after[1..]) {
                                (mname, Some(format!("{first}::{mname}")))
                            } else {
                                (first, scope_stack.last().map(|(_, sc)| format!("{sc}::{first}")))
                            }
                        } else {
                            (first, scope_stack.last().map(|(_, sc)| format!("{sc}::{first}")))
                        };
                        let is_type = matches!(kw, "class" | "struct" | "enum" | "interface" | "trait" | "protocol" | "object" | "actor" | "extension");
                        let sig = build_signature(lines, masked, idx, lang, MAX_SIG_DISPLAY_CHARS);
                        defs.push(SymbolDef {
                            name: name.to_string(),
                            qualified: if is_type { None } else { qual },
                            line: idx + 1,
                            signature: sig,
                            is_public,
                            is_impl: kw == "extension",
                            priority: if is_type { 9 } else if is_public { 7 } else { 4 },
                        });
                        if is_type {
                            pending_scope = Some(name.to_string());
                        }
                    }
                    break;
                }
            }
        }

        let (opens, closes) = brace_delta(&masked[idx]);
        let prev_depth = brace_depth;
        brace_depth = brace_depth.saturating_add(opens).saturating_sub(closes);
        if opens > 0 {
            let block_depth = prev_depth.saturating_sub(lead_close) + 1;
            if let Some(sc) = pending_scope.take() {
                if brace_depth >= block_depth {
                    scope_stack.push((block_depth, sc));
                }
            }
        }
        while scope_stack.last().is_some_and(|(d, _)| *d > brace_depth) {
            scope_stack.pop();
        }
    }

    defs
}

fn extract_ruby_defs(lines: &[&str], masked: &[String]) -> Vec<SymbolDef> {
    let mut defs = Vec::new();
    let mut scope_stack: Vec<(usize, String, bool)> = Vec::new(); // (indent, name, is_private)

    for idx in 0..lines.len() {
        let m = masked[idx].trim();
        if m.is_empty() {
            continue;
        }
        let indent = leading_indent(lines[idx]);
        if m == "end" {
            if scope_stack.last().is_some_and(|(si, _, _)| *si >= indent) {
                scope_stack.pop();
            }
            continue;
        }
        if m == "private" || m == "protected" {
            if let Some(top) = scope_stack.last_mut() {
                top.2 = true;
            }
            continue;
        }
        if m == "public" {
            if let Some(top) = scope_stack.last_mut() {
                top.2 = false;
            }
            continue;
        }

        if let Some(r) = strip_kw(m, "class").or_else(|| strip_kw(m, "module")) {
            if let Some((name, _)) = next_ident(r) {
                let sig = build_signature(lines, masked, idx, Lang::Ruby, MAX_SIG_DISPLAY_CHARS);
                defs.push(SymbolDef {
                    name: name.to_string(),
                    qualified: None,
                    line: idx + 1,
                    signature: sig,
                    is_public: true,
                    is_impl: false,
                    priority: 9,
                });
                scope_stack.push((indent, name.to_string(), false));
            }
        } else if let Some(r) = strip_kw(m, "def") {
            let r = r.trim_start();
            let r = r.strip_prefix("self.").unwrap_or(r);
            if let Some((name, _)) = next_ident(r) {
                let is_private = scope_stack.last().map(|(_, _, p)| *p).unwrap_or(false) || name.starts_with('_');
                let qualified = scope_stack.last().map(|(_, sc, _)| format!("{sc}::{name}"));
                let sig = build_signature(lines, masked, idx, Lang::Ruby, MAX_SIG_DISPLAY_CHARS);
                defs.push(SymbolDef {
                    name: name.to_string(),
                    qualified,
                    line: idx + 1,
                    signature: sig,
                    is_public: !is_private,
                    is_impl: false,
                    priority: if is_private { 4 } else { 7 },
                });
            }
        }
    }

    defs
}

fn extract_zig_defs(lines: &[&str], masked: &[String]) -> Vec<SymbolDef> {
    let mut defs = Vec::new();
    for idx in 0..lines.len() {
        let mut s = masked[idx].trim();
        if s.is_empty() {
            continue;
        }
        let mut is_public = false;
        if let Some(r) = strip_kw(s, "pub") {
            is_public = true;
            s = r.trim_start();
        }
        loop {
            if let Some(r) = strip_kw(s, "export")
                .or_else(|| strip_kw(s, "extern"))
                .or_else(|| strip_kw(s, "inline"))
                .or_else(|| strip_kw(s, "noinline"))
                .or_else(|| strip_kw(s, "comptime"))
            {
                s = r.trim_start();
            } else {
                break;
            }
        }
        if let Some(r) = strip_kw(s, "fn") {
            if let Some((name, _)) = next_ident(r) {
                let sig = build_signature(lines, masked, idx, Lang::Zig, MAX_SIG_DISPLAY_CHARS);
                defs.push(SymbolDef {
                    name: name.to_string(),
                    qualified: None,
                    line: idx + 1,
                    signature: sig,
                    is_public,
                    is_impl: false,
                    priority: if is_public { 7 } else { 4 },
                });
            }
        } else if let Some(r) = strip_kw(s, "const") {
            if let Some((name, after)) = next_ident(r) {
                let is_type_def = after.contains("struct") || after.contains("enum") || after.contains("union") || after.contains("opaque");
                if is_type_def || (is_public && leading_indent(lines[idx]) == 0) {
                    let sig = build_signature(lines, masked, idx, Lang::Zig, MAX_SIG_DISPLAY_CHARS);
                    defs.push(SymbolDef {
                        name: name.to_string(),
                        qualified: None,
                        line: idx + 1,
                        signature: sig,
                        is_public,
                        is_impl: false,
                        priority: if is_type_def { 9 } else { 5 },
                    });
                }
            }
        }
    }
    defs
}

fn extract_php_defs(lines: &[&str], masked: &[String]) -> Vec<SymbolDef> {
    extract_keyword_brace_defs(
        lines,
        masked,
        Lang::Php,
        &["static", "abstract", "final", "readonly"],
        &["class", "interface", "trait", "enum", "function"],
        &["private", "protected"],
        true,
    )
}

fn extract_elixir_defs(lines: &[&str], masked: &[String]) -> Vec<SymbolDef> {
    let mut defs = Vec::new();
    let mut current_mod: Option<String> = None;
    for idx in 0..lines.len() {
        let m = masked[idx].trim();
        if m.is_empty() {
            continue;
        }
        for (kw, is_pub, is_mod, prio) in [
            ("defmodule", true, true, 9),
            ("defprotocol", true, true, 9),
            ("def", true, false, 7),
            ("defmacro", true, false, 6),
            ("defp", false, false, 4),
            ("defmacrop", false, false, 3),
        ] {
            if let Some(r) = strip_kw(m, kw) {
                if let Some((name, _)) = next_ident(r) {
                    let sig = build_signature(lines, masked, idx, Lang::Elixir, MAX_SIG_DISPLAY_CHARS);
                    if is_mod {
                        current_mod = Some(name.to_string());
                    }
                    defs.push(SymbolDef {
                        name: name.to_string(),
                        qualified: if is_mod { None } else { current_mod.as_ref().map(|md| format!("{md}.{name}")) },
                        line: idx + 1,
                        signature: sig,
                        is_public: is_pub,
                        is_impl: false,
                        priority: prio,
                    });
                }
                break;
            }
        }
    }
    defs
}

fn extract_lua_defs(lines: &[&str], masked: &[String]) -> Vec<SymbolDef> {
    let mut defs = Vec::new();
    for idx in 0..lines.len() {
        let m = masked[idx].trim();
        if m.is_empty() {
            continue;
        }
        let (is_local, rest) = if let Some(r) = strip_kw(m, "local") {
            (true, r.trim_start())
        } else {
            (false, m)
        };
        if let Some(r) = strip_kw(rest, "function") {
            let r = r.trim_start();
            // Handles `function foo(...)`, `function M.bar(...)`, `function M:baz(...)`
            if let Some((first, after)) = next_ident(r) {
                let (name, qual) = if after.starts_with(['.', ':']) {
                    if let Some((mname, _)) = next_ident(&after[1..]) {
                        (mname, Some(format!("{first}::{mname}")))
                    } else {
                        (first, None)
                    }
                } else {
                    (first, None)
                };
                let sig = build_signature(lines, masked, idx, Lang::Lua, MAX_SIG_DISPLAY_CHARS);
                defs.push(SymbolDef {
                    name: name.to_string(),
                    qualified: qual,
                    line: idx + 1,
                    signature: sig,
                    is_public: !is_local,
                    is_impl: false,
                    priority: if is_local { 4 } else { 7 },
                });
            }
        }
    }
    defs
}

fn extract_generic_defs(lines: &[&str], masked: &[String]) -> Vec<SymbolDef> {
    // Fallback multi-syntax extractor when no filename or clear language signal is available.
    let mut defs = Vec::new();
    for idx in 0..lines.len() {
        let m = masked[idx].trim();
        if m.is_empty() {
            continue;
        }
        if let Some((def, _, _, _)) = parse_rust_line(lines, masked, idx, None, false, false) {
            defs.push(def);
            continue;
        }
        if let Some((def, _)) = parse_jsts_line(lines, masked, idx, 0, None) {
            defs.push(def);
            continue;
        }
        let mut s = m;
        if let Some(r) = strip_kw(s, "async") {
            s = r.trim_start();
        }
        if let Some(r) = strip_kw(s, "def") {
            if let Some((name, _)) = next_ident(r) {
                let sig = build_signature(lines, masked, idx, Lang::Generic, MAX_SIG_DISPLAY_CHARS);
                defs.push(SymbolDef {
                    name: name.to_string(),
                    qualified: None,
                    line: idx + 1,
                    signature: sig,
                    is_public: !name.starts_with('_'),
                    is_impl: false,
                    priority: 7,
                });
            }
        } else if let Some(r) = strip_kw(s, "func") {
            let r = r.trim_start();
            let after_recv = if r.starts_with('(') {
                r.find(')').map(|p| r[p + 1..].trim_start()).unwrap_or(r)
            } else {
                r
            };
            if let Some((name, _)) = next_ident(after_recv) {
                let sig = build_signature(lines, masked, idx, Lang::Generic, MAX_SIG_DISPLAY_CHARS);
                defs.push(SymbolDef {
                    name: name.to_string(),
                    qualified: None,
                    line: idx + 1,
                    signature: sig,
                    is_public: name.as_bytes().first().is_some_and(u8::is_ascii_uppercase),
                    is_impl: false,
                    priority: 7,
                });
            }
        }
    }
    defs
}

fn is_control_keyword(word: &str) -> bool {
    matches!(
        word,
        "if" | "else"
            | "for"
            | "while"
            | "do"
            | "switch"
            | "case"
            | "default"
            | "return"
            | "break"
            | "continue"
            | "throw"
            | "try"
            | "catch"
            | "finally"
            | "new"
            | "delete"
            | "typeof"
            | "sizeof"
            | "alignof"
            | "decltype"
            | "void"
            | "await"
            | "yield"
            | "super"
            | "this"
            | "self"
            | "match"
            | "loop"
            | "in"
            | "of"
    )
}

// ---------------------------------------------------------------------------
// Public Signature Normalization (for `changed_public_symbols`)
// ---------------------------------------------------------------------------

struct PublicSigMap {
    /// Ordered list of `(comparison_key, plain_symbol_name)` in order of first appearance.
    order: Vec<(String, String)>,
    /// `comparison_key -> sorted list of normalized signatures`.
    sigs: HashMap<String, Vec<String>>,
}

fn extract_public_signature_map(content: &str, lang: Lang) -> PublicSigMap {
    let lines: Vec<&str> = content.lines().collect();
    let (masked, _) = mask_all_lines(&lines, lang);
    let defs = extract_definitions(&lines, &masked, lang);

    let mut order: Vec<(String, String)> = Vec::new();
    let mut sigs: HashMap<String, Vec<String>> = HashMap::new();

    for def in defs {
        if !def.is_public || def.is_impl {
            continue;
        }
        let idx = match def.line.checked_sub(1) {
            Some(i) if i < lines.len() => i,
            _ => continue,
        };
        let header = collect_header_text(&lines, &masked, idx, lang, true);
        let norm = collapse_whitespace(&header);
        let key = def.qualified.clone().unwrap_or_else(|| def.name.clone());
        if !sigs.contains_key(&key) {
            order.push((key.clone(), def.name.clone()));
        }
        sigs.entry(key).or_default().push(norm);
    }

    for v in sigs.values_mut() {
        v.sort();
    }

    PublicSigMap { order, sigs }
}

// ---------------------------------------------------------------------------
// Surgical Symbol Span Finder
// ---------------------------------------------------------------------------

fn select_best_def<'a>(defs: &'a [SymbolDef], symbol: &str) -> Option<&'a SymbolDef> {
    let sym_norm = symbol.replace('.', "::");
    let sym_lc = sym_norm.to_ascii_lowercase();

    // 1. Exact match on qualified name (e.g. `Ctx::new` or `Engine.run`)
    if let Some(d) = defs.iter().find(|d| {
        d.qualified
            .as_deref()
            .is_some_and(|q| q.replace('.', "::") == sym_norm)
    }) {
        return Some(d);
    }

    // 2. Exact match on plain name, preferring non-impl definitions over impl blocks
    if let Some(d) = defs.iter().find(|d| !d.is_impl && d.name == symbol) {
        return Some(d);
    }

    // 3. Exact match including impl blocks (e.g. `Foo` when only `impl Foo` exists, or `impl Foo`)
    if let Some(target) = symbol.strip_prefix("impl ") {
        let target = target.trim();
        if let Some(d) = defs.iter().find(|d| d.is_impl && d.name == target) {
            return Some(d);
        }
    }
    if let Some(d) = defs.iter().find(|d| d.name == symbol) {
        return Some(d);
    }

    // 4. Case-insensitive fallback on qualified or plain name
    if let Some(d) = defs.iter().find(|d| {
        d.qualified
            .as_deref()
            .is_some_and(|q| q.replace('.', "::").to_ascii_lowercase() == sym_lc)
    }) {
        return Some(d);
    }
    defs.iter()
        .find(|d| !d.is_impl && d.name.to_ascii_lowercase() == sym_lc)
        .or_else(|| defs.iter().find(|d| d.name.to_ascii_lowercase() == sym_lc))
}

fn expand_doc_start(lines: &[&str], def_idx: usize, lang: Lang) -> usize {
    let mut start = def_idx;
    while start > 0 {
        let prev = lines[start - 1].trim();
        if prev.is_empty() {
            break;
        }
        // Multi-line block comment `/* ... */` or `/** ... */` directly preceding definition
        if prev.ends_with("*/") {
            let mut j = start - 1;
            let mut found_open = false;
            loop {
                if lines[j].contains("/*") {
                    found_open = true;
                    break;
                }
                if j == 0 || lines[j - 1].trim().is_empty() {
                    break;
                }
                j -= 1;
            }
            if found_open {
                start = j;
                continue;
            }
            break;
        }

        // Multi-line Rust attribute `#[...]` or C# attribute `[...]`
        if prev.ends_with(']') && !prev.starts_with("#[") && !prev.starts_with('[') && matches!(lang, Lang::Rust | Lang::JavaCs) {
            let mut j = start - 1;
            let mut found_attr = false;
            while j > 0 {
                j -= 1;
                let t = lines[j].trim();
                if t.is_empty() {
                    break;
                }
                if t.starts_with("#[") || (lang == Lang::JavaCs && t.starts_with('[')) {
                    found_attr = true;
                    break;
                }
            }
            if found_attr {
                start = j;
                continue;
            }
        }

        // Multi-line decorator `@foo(\n ... \n)`
        if prev.ends_with(')') && !prev.starts_with('@') && matches!(lang, Lang::Python | Lang::JsTs | Lang::JavaCs | Lang::Kotlin | Lang::Swift) {
            let mut j = start - 1;
            let mut found_dec = false;
            while j > 0 {
                j -= 1;
                let t = lines[j].trim();
                if t.is_empty() {
                    break;
                }
                if t.starts_with('@') {
                    found_dec = true;
                    break;
                }
            }
            if found_dec {
                start = j;
                continue;
            }
        }

        let is_doc_or_attr = match lang {
            Lang::Rust => prev.starts_with("///") || prev.starts_with("#[") || prev.starts_with("//"),
            Lang::Python => prev.starts_with('@') || prev.starts_with('#'),
            Lang::Ruby => prev.starts_with('#'),
            Lang::Elixir => prev.starts_with('@') || prev.starts_with('#'),
            Lang::Lua => prev.starts_with("--"),
            Lang::Zig => prev.starts_with("///") || prev.starts_with("//"),
            Lang::JavaCs => prev.starts_with("///") || prev.starts_with("//") || prev.starts_with('@') || prev.starts_with('['),
            _ => prev.starts_with("///") || prev.starts_with("//") || prev.starts_with('@'),
        };

        if is_doc_or_attr {
            start -= 1;
        } else {
            break;
        }
    }
    start
}

fn find_brace_span_end(masked: &[String], def_idx: usize, lang: Lang) -> usize {
    let mut brace_depth: usize = 0;
    let mut paren_depth: usize = 0;
    let mut seen_open = false;

    for i in def_idx..masked.len() {
        let mb = masked[i].as_bytes();
        for &b in mb {
            match b {
                b'(' | b'[' => paren_depth += 1,
                b')' | b']' => paren_depth = paren_depth.saturating_sub(1),
                b'{' => {
                    brace_depth += 1;
                    seen_open = true;
                }
                b'}' => {
                    if brace_depth > 0 {
                        brace_depth -= 1;
                        if seen_open && brace_depth == 0 {
                            return i;
                        }
                    }
                }
                b';' if !seen_open && paren_depth == 0 => {
                    return i;
                }
                _ => {}
            }
        }

        // Single-line / ASI definitions without `{` or `;` (e.g. Go `type Foo int`, TS `export const f = x => x + 1`).
        if !seen_open && paren_depth == 0 {
            let trimmed = masked[i].trim_end();
            if lang == Lang::Go && trimmed.starts_with("type ") && !trimmed.ends_with(['(', '{']) {
                return i;
            }
            if lang == Lang::JsTs {
                let is_arrow_expr = trimmed.contains("=>") && !trimmed.ends_with("=>");
                let is_type_alias = trimmed.contains("type ") && trimmed.contains('=');
                let next_opens = masked.get(i + 1).is_some_and(|n| n.trim_start().starts_with('{'));
                if (is_arrow_expr || is_type_alias) && !next_opens && !trimmed.ends_with([',', '(', '=', '|', '&', '?', ':']) {
                    return i;
                }
            }
            // Prevent runaway scan on malformed brace-less declarations
            if i >= def_idx + 24 {
                return def_idx;
            }
        }
    }

    def_idx
}

fn find_python_span_end(
    lines: &[&str],
    masked: &[String],
    starts_in_str: &[bool],
    def_idx: usize,
) -> usize {
    let def_indent = leading_indent(lines[def_idx]);
    let mut paren_depth: i32 = 0;
    let mut header_end = def_idx;
    let mut single_line_body = false;

    for i in def_idx..masked.len() {
        let mb = masked[i].as_bytes();
        let mut found_colon = None;
        for (k, &b) in mb.iter().enumerate() {
            match b {
                b'(' | b'[' | b'{' => paren_depth += 1,
                b')' | b']' | b'}' => paren_depth = (paren_depth - 1).max(0),
                b':' if paren_depth == 0 => {
                    found_colon = Some(k);
                    break;
                }
                _ => {}
            }
        }
        if let Some(col) = found_colon {
            header_end = i;
            if !masked[i][col + 1..].trim().is_empty() {
                single_line_body = true;
            }
            break;
        }
        header_end = i;
    }

    if single_line_body {
        return header_end;
    }

    let mut last_body = header_end;
    for i in (header_end + 1)..lines.len() {
        if starts_in_str[i] {
            last_body = i;
            continue;
        }
        let trimmed = lines[i].trim();
        if trimmed.is_empty() {
            continue;
        }
        let ind = leading_indent(lines[i]);
        if trimmed.starts_with('#') {
            if ind > def_indent {
                last_body = i;
            }
            continue;
        }
        if ind <= def_indent {
            break;
        }
        last_body = i;
    }

    last_body
}

fn find_ruby_span_end(masked: &[String], def_idx: usize) -> usize {
    // Endless Ruby 3 method: `def foo(x) = x + 1`
    let first = masked[def_idx].trim();
    if let Some(after_paren) = first.rfind(')') {
        if first[after_paren + 1..].trim_start().starts_with('=') {
            return def_idx;
        }
    }

    let mut depth: usize = 0;
    let mut seen_open = false;
    for i in def_idx..masked.len() {
        let tokens = scan_word_tokens(&masked[i]);
        for (ti, &(byte_pos, tok)) in tokens.iter().enumerate() {
            match tok {
                "def" | "class" | "module" | "begin" | "case" | "for" | "do" => {
                    depth += 1;
                    seen_open = true;
                }
                "if" | "unless" | "while" | "until" => {
                    // Postfix modifier `return if cond` does not open a block; only statement/expr-start does.
                    let before = masked[i][..byte_pos].trim_end();
                    let is_block_start = ti == 0
                        || before.ends_with(['=', ';', '('])
                        || matches!(
                            tokens.get(ti - 1).map(|&(_, t)| t),
                            Some("then" | "else" | "do")
                        );
                    if is_block_start {
                        depth += 1;
                        seen_open = true;
                    }
                }
                "end" => {
                    if depth > 0 {
                        depth -= 1;
                        if seen_open && depth == 0 {
                            return i;
                        }
                    }
                }
                _ => {}
            }
        }
    }
    def_idx
}

fn find_elixir_span_end(masked: &[String], def_idx: usize) -> usize {
    // Inline single-line form: `def foo(x), do: x + 1`
    if masked[def_idx].contains("do:") {
        return def_idx;
    }
    let mut depth: usize = 0;
    let mut seen_open = false;
    for i in def_idx..masked.len() {
        let line = &masked[i];
        let b = line.as_bytes();
        let mut p = 0;
        while p < b.len() {
            if is_ident_start(b[p]) {
                let start = p;
                p += 1;
                while p < b.len() && is_ident_byte(b[p]) {
                    p += 1;
                }
                let word = &line[start..p];
                let followed_by_colon = p < b.len() && b[p] == b':';
                if word == "do" && !followed_by_colon {
                    depth += 1;
                    seen_open = true;
                } else if word == "end" && !followed_by_colon && depth > 0 {
                    depth -= 1;
                    if seen_open && depth == 0 {
                        return i;
                    }
                }
            } else {
                p += 1;
            }
        }
    }
    def_idx
}

fn find_lua_span_end(masked: &[String], def_idx: usize) -> usize {
    let mut depth: usize = 0;
    let mut seen_open = false;
    for i in def_idx..masked.len() {
        for &(_, tok) in &scan_word_tokens(&masked[i]) {
            match tok {
                "function" | "if" | "do" => {
                    depth += 1;
                    seen_open = true;
                }
                "end" => {
                    if depth > 0 {
                        depth -= 1;
                        if seen_open && depth == 0 {
                            return i;
                        }
                    }
                }
                _ => {}
            }
        }
    }
    def_idx
}

fn scan_word_tokens(line: &str) -> Vec<(usize, &str)> {
    let b = line.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if is_ident_start(b[i]) {
            let start = i;
            i += 1;
            while i < b.len() && is_ident_byte(b[i]) {
                i += 1;
            }
            out.push((start, &line[start..i]));
        } else {
            i += 1;
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Incremental Thread-Safe Cache & PageRank Symbol Graph
// ---------------------------------------------------------------------------

struct CachedFile {
    mtime: SystemTime,
    size: u64,
    lang: Lang,
    lines: usize,
    /// What the file says it is for, from the comment it opens with.
    about: String,
    defs: Vec<SymbolDef>,
    /// One per entry in `defs`.
    notes: Vec<DefNote>,
    /// The names it mentions, one per line.
    refs: Box<str>,
}

/// What a definition's own line doesn't say.
struct DefNote {
    /// Last line of the definition (1-based).
    end: usize,
    /// First sentence of its doc comment.
    doc: String,
    /// Field, variant or key names of a data type.
    members: String,
}

#[derive(Default)]
struct CachedIndex {
    files: HashMap<String, CachedFile>,
    ranks: HashMap<String, f64>,
    /// Files each file uses, and is used by. A file has hundreds of these, so they share the names.
    outgoing: HashMap<String, Vec<Arc<str>>>,
    incoming: HashMap<String, Vec<Arc<str>>>,
    /// Every source file there is, parsed or not.
    cached_paths: Vec<String>,
    /// Those past `MAX_SOURCE_FILES`, which the last look left out.
    unread: Vec<String>,
    /// Everything listed that isn't source: docs, config, styles, assets.
    others: Vec<String>,
    watched_dirs: Vec<(PathBuf, SystemTime, usize)>,
    last_list_at: Option<Instant>,
    graph_dirty: bool,
}

/// Each repo's index, and when it was last asked for.
static INDEX_CACHE: OnceLock<Mutex<HashMap<PathBuf, (Instant, Arc<Mutex<CachedIndex>>)>>> = OnceLock::new();

fn with_index<R>(cwd: &Path, f: impl FnOnce(&CachedIndex) -> R) -> R {
    with_index_of(cwd, None, f)
}

/// `wanted` says which files matter to the caller, for a repo too big to parse whole.
fn with_index_of<R>(cwd: &Path, wanted: Option<&dyn Fn(&str) -> bool>, f: impl FnOnce(&CachedIndex) -> R) -> R {
    let canon = canonical_dir(cwd);
    let repo_lock = {
        let map_mutex = INDEX_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
        let mut map = map_mutex.lock().unwrap_or_else(|e| e.into_inner());
        if map.len() >= MAX_CACHED_REPOS && !map.contains_key(&canon) {
            if let Some(oldest) = map.iter().min_by_key(|(_, (used, _))| *used).map(|(dir, _)| dir.clone()) {
                map.remove(&oldest);
            }
        }
        let (used, index) = map.entry(canon).or_insert_with(|| (Instant::now(), Arc::default()));
        *used = Instant::now();
        index.clone()
    };

    let mut index = repo_lock.lock().unwrap_or_else(|e| e.into_inner());
    refresh_index(cwd, &mut index, wanted);
    f(&index)
}

fn dirs_unchanged(watched_dirs: &[(PathBuf, SystemTime, usize)]) -> bool {
    if watched_dirs.is_empty() || watched_dirs.len() > 64 {
        return false;
    }
    watched_dirs.iter().all(|(dir, saved_mtime, saved_count)| {
        let Ok(meta) = fs::metadata(dir) else {
            return false;
        };
        let Ok(now_mtime) = meta.modified() else {
            return false;
        };
        if now_mtime != *saved_mtime {
            return false;
        }
        let Ok(rd) = fs::read_dir(dir) else {
            return false;
        };
        rd.count() == *saved_count
    })
}

fn collect_watched_dirs(cwd: &Path, rel_paths: &[String]) -> Vec<(PathBuf, SystemTime, usize)> {
    let mut dirs: HashSet<PathBuf> = HashSet::new();
    dirs.insert(cwd.to_path_buf());
    for rel in rel_paths {
        let mut p = Path::new(rel);
        while let Some(parent) = p.parent() {
            if parent.as_os_str().is_empty() {
                break;
            }
            dirs.insert(cwd.join(parent));
            p = parent;
        }
        if dirs.len() > 64 {
            return Vec::new();
        }
    }
    dirs.into_iter()
        .filter_map(|d| {
            let mtime = fs::metadata(&d).and_then(|m| m.modified()).ok()?;
            let count = fs::read_dir(&d).ok()?.count();
            Some((d, mtime, count))
        })
        .collect()
}

fn refresh_index(cwd: &Path, index: &mut CachedIndex, wanted: Option<&dyn Fn(&str) -> bool>) {
    let list_fresh = index
        .last_list_at
        .is_some_and(|t| t.elapsed() < Duration::from_secs(5))
        && dirs_unchanged(&index.watched_dirs);

    if !list_fresh {
        let listed = list_workspace_files(cwd, MAX_LIST_FILES);
        (index.cached_paths, index.others) = listed.into_iter().partition(|rel| is_indexable_rel_path(rel));
        index.watched_dirs = collect_watched_dirs(cwd, &index.cached_paths);
        index.last_list_at = Some(Instant::now());
    }
    let mut current_paths = index.cached_paths.clone();
    index.unread.clear();
    if current_paths.len() > MAX_SOURCE_FILES {
        // What was asked for, then what's parsed already, then the top folders before the deep ones.
        let asked = |p: &str| wanted.is_none_or(|w| w(p));
        current_paths.retain(|p| asked(p) || index.files.contains_key(p));
        current_paths.sort_by_key(|p| (!asked(p), !index.files.contains_key(p), p.matches('/').count()));
        index.unread = current_paths.split_off(MAX_SOURCE_FILES.min(current_paths.len()));
    }

    let current_set: HashSet<&str> = current_paths.iter().map(String::as_str).collect();
    let before_len = index.files.len();
    index.files.retain(|k, _| current_set.contains(k.as_str()));
    if index.files.len() != before_len {
        index.graph_dirty = true;
    }

    let mut stale: Vec<Stale> = Vec::new();
    for rel in current_paths {
        let meta = fs::metadata(cwd.join(&rel)).ok().filter(|m| (1..=MAX_FILE_BYTES).contains(&m.len()));
        let Some(meta) = meta else {
            index.graph_dirty |= index.files.remove(&rel).is_some();
            continue;
        };
        let size = meta.len();
        let mtime = meta.modified().unwrap_or(UNIX_EPOCH);
        if index.files.get(&rel).is_some_and(|f| f.mtime == mtime && f.size == size) {
            continue;
        }
        if let Some(lang) = lang_from_path(Path::new(&rel)) {
            stale.push(Stale { rel, mtime, size, lang });
        }
    }
    for (rel, file) in parse_files(cwd, stale) {
        match file {
            Some(file) => {
                index.files.insert(rel, file);
                index.graph_dirty = true;
            }
            None => index.graph_dirty |= index.files.remove(&rel).is_some(),
        }
    }

    if index.graph_dirty || (index.ranks.is_empty() && !index.files.is_empty()) {
        recompute_graph(index);
        index.graph_dirty = false;
    }
}

struct Stale {
    rel: String,
    mtime: SystemTime,
    size: u64,
    lang: Lang,
}

/// Parses new and changed files on a few threads, biggest first so one large file doesn't finish
/// alone. A file that turns out binary, minified or unreadable comes back as `None`.
fn parse_files(cwd: &Path, mut stale: Vec<Stale>) -> Vec<(String, Option<CachedFile>)> {
    stale.sort_by_key(|s| std::cmp::Reverse(s.size));
    let total: u64 = stale.iter().map(|s| s.size).sum();
    let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
    let threads = if total < 64 * 1024 { 1 } else { cores.min(8).min(stale.len()) };
    let next = std::sync::atomic::AtomicUsize::new(0);
    let work = || {
        let mut done = Vec::new();
        while let Some(s) = stale.get(next.fetch_add(1, std::sync::atomic::Ordering::Relaxed)) {
            done.push((s.rel.clone(), parse_file(cwd, s)));
        }
        done
    };
    if threads <= 1 {
        return work();
    }
    std::thread::scope(|scope| {
        let others: Vec<_> = (1..threads).map(|_| scope.spawn(work)).collect();
        let mut done = work();
        for t in others {
            done.extend(t.join().unwrap_or_default());
        }
        done
    })
}

fn parse_file(cwd: &Path, s: &Stale) -> Option<CachedFile> {
    let bytes = fs::read(cwd.join(&s.rel)).ok()?;
    if is_binary_bytes(&bytes) {
        return None;
    }
    let content = std::str::from_utf8(&bytes).ok()?;
    if looks_minified(content) {
        return None;
    }
    let lines: Vec<&str> = content.lines().collect();
    let (masked, starts_in_str) = mask_all_lines(&lines, s.lang);
    let mut defs = extract_definitions(&lines, &masked, s.lang);
    defs.shrink_to_fit();
    let notes = defs.iter().map(|d| describe_def(&lines, &masked, &starts_in_str, d, s.lang)).collect();
    Some(CachedFile {
        mtime: s.mtime,
        size: s.size,
        lang: s.lang,
        lines: lines.len(),
        about: file_about(&lines, s.lang),
        refs: extract_identifiers(&masked),
        notes,
        defs,
    })
}

fn describe_def(lines: &[&str], masked: &[String], starts_in_str: &[bool], def: &SymbolDef, lang: Lang) -> DefNote {
    let idx = def.line.saturating_sub(1).min(lines.len().saturating_sub(1));
    let end = def_end(lines, masked, starts_in_str, idx, lang).max(idx);
    let above = lines[expand_doc_start(lines, idx, lang).min(idx)..idx].iter();
    // Python puts the docstring under the header.
    let below = lines[idx + 1..(end + 1).min(idx + 12).max(idx + 1)].iter();
    let doc = if lang == Lang::Python {
        below.map(|l| l.trim()).find(|l| l.starts_with("\"\"\"") || l.starts_with("'''")).and_then(|l| comment_text(l, lang))
    } else {
        above.filter_map(|l| comment_text(l, lang)).find(|t| !t.is_empty())
    };
    DefNote {
        end: end + 1,
        doc: first_sentence(doc.unwrap_or(""), 100),
        members: member_names(masked, idx, end, lang),
    }
}

/// Field, variant or key names of a struct, enum, interface or similar, in source order.
fn member_names(masked: &[String], idx: usize, end: usize, lang: Lang) -> String {
    let is_data = scan_word_tokens(&masked[idx]).iter().any(|(_, w)| matches!(*w, "struct" | "enum" | "interface" | "union" | "type" | "record"));
    if !is_data || lang == Lang::Python || end <= idx + 1 {
        return String::new();
    }
    let body = &masked[idx + 1..end];
    let Some(indent) = body.iter().find(|l| !l.trim().is_empty()).map(|l| leading_indent(l)) else {
        return String::new();
    };
    let mut names: Vec<&str> = Vec::new();
    for line in body.iter().filter(|l| leading_indent(l) == indent) {
        let text = line.trim_start();
        if !text.starts_with(|c: char| c.is_alphabetic() || c == '_') {
            continue;
        }
        let words = scan_word_tokens(text);
        let skip = ["pub", "crate", "super", "readonly", "public", "private", "protected", "static", "final", "const", "var", "let", "mut"];
        if words.iter().any(|(_, w)| matches!(*w, "fn" | "func" | "function" | "def")) {
            continue;
        }
        // C-family fields name the type first.
        let name = if matches!(lang, Lang::CFamily | Lang::JavaCs) && text.contains(';') {
            words.iter().rev().map(|(_, w)| *w).find(|w| !w.starts_with(|c: char| c.is_ascii_digit()))
        } else {
            words.iter().map(|(_, w)| *w).find(|w| !skip.contains(w))
        };
        names.extend(name.filter(|n| !names.contains(n)));
    }
    let more = names.len().saturating_sub(16);
    names.truncate(16);
    match (names.is_empty(), more) {
        (true, _) => String::new(),
        (_, 0) => names.join(", "),
        _ => format!("{}, +{more}", names.join(", ")),
    }
}

/// The text of a comment line without its markers; `None` when the line isn't a comment.
fn comment_text(line: &str, lang: Lang) -> Option<&str> {
    let t = line.trim();
    let markers: &[&str] = match lang {
        Lang::Python => &["\"\"\"", "'''", "#"],
        Lang::Ruby | Lang::Elixir => &["#"],
        Lang::Lua => &["---", "--[[", "--"],
        Lang::Php => &["/**", "/*", "//", "*", "#"],
        _ => &["//!", "///", "//", "/**", "/*", "*"],
    };
    if t.starts_with("#!") || t.starts_with("#[") {
        return None;
    }
    let text = markers.iter().find_map(|m| t.strip_prefix(m))?;
    Some(text.trim_end_matches("*/").trim_end_matches("\"\"\"").trim_end_matches("'''").trim())
}

/// What a file says it is for: the first real sentence of the comment it opens with.
fn file_about(lines: &[&str], lang: Lang) -> String {
    for line in lines.iter().take(40).filter(|l| !l.trim().is_empty()) {
        let t = line.trim();
        if t.starts_with("#!") || t.starts_with("<?php") || t.starts_with("'use ") || t.starts_with("\"use ") {
            continue;
        }
        let Some(text) = comment_text(line, lang) else { break };
        let lower = text.to_lowercase();
        let boilerplate = ["copyright", "license", "spdx", "eslint", "coding:", "@ts-", "all rights", "prettier", "generated by"];
        if text.split_whitespace().count() >= 3 && !boilerplate.iter().any(|b| lower.contains(b)) {
            return first_sentence(text, 140);
        }
    }
    String::new()
}

fn first_sentence(text: &str, max: usize) -> String {
    let one = text.find(". ").map_or(text, |i| &text[..i]).trim_end_matches(['.', ':']).trim();
    let cut = truncate_chars(one, max);
    if cut.len() < one.len() { format!("{}…", cut.trim_end()) } else { cut }
}

fn is_graph_stop_word(ident: &str) -> bool {
    if ident.len() < 3 {
        return true;
    }
    matches!(
        ident,
        "new"
            | "get"
            | "set"
            | "run"
            | "main"
            | "len"
            | "ok"
            | "err"
            | "from"
            | "into"
            | "clone"
            | "default"
            | "test"
            | "tests"
            | "init"
            | "str"
            | "int"
            | "fmt"
            | "add"
            | "sub"
            | "push"
            | "pop"
            | "next"
            | "read"
            | "write"
            | "open"
            | "close"
            | "load"
            | "save"
            | "call"
            | "drop"
            | "cmp"
            | "hash"
            | "clear"
            | "reset"
            | "empty"
            | "is_empty"
            | "iter"
            | "into_iter"
            | "as_ref"
            | "as_str"
            | "to_string"
            | "toString"
            | "valueOf"
            | "constructor"
            | "__init__"
            | "__str__"
            | "__repr__"
            | "__len__"
            | "__eq__"
            | "__hash__"
            | "setup"
            | "teardown"
            | "true"
            | "false"
            | "none"
            | "null"
            | "self"
            | "this"
            | "super"
            | "return"
            | "async"
            | "await"
            | "const"
            | "static"
            | "class"
            | "struct"
            | "enum"
            | "trait"
            | "impl"
            | "pub"
            | "mod"
            | "use"
            | "import"
            | "export"
            | "function"
            | "def"
            | "func"
            | "type"
            | "var"
            | "let"
            | "for"
            | "while"
            | "loop"
            | "else"
            | "match"
            | "switch"
            | "case"
            | "break"
            | "continue"
            | "try"
            | "catch"
            | "finally"
            | "throw"
            | "with"
            | "print"
            | "println"
            | "format"
            | "string"
            | "number"
            | "boolean"
            | "void"
            | "any"
            | "object"
            | "array"
            | "undefined"
            | "unknown"
            | "never"
            | "usize"
            | "isize"
            | "u16"
            | "u32"
            | "u64"
            | "u128"
            | "i16"
            | "i32"
            | "i64"
            | "i128"
            | "f32"
            | "f64"
            | "bool"
            | "char"
    )
}

fn recompute_graph(index: &mut CachedIndex) {
    let mut paths: Vec<String> = index.files.keys().cloned().collect();
    paths.sort();
    let n = paths.len();
    index.ranks.clear();
    index.outgoing.clear();
    index.incoming.clear();
    if n == 0 {
        return;
    }

    // Build symbol -> defining file indices (+ is_public flag per file).
    let mut sym_defs: HashMap<&str, Vec<(usize, bool)>> = HashMap::new();
    for (file_idx, path) in paths.iter().enumerate() {
        let file = &index.files[path];
        let mut seen_in_file: HashSet<&str> = HashSet::new();
        for def in &file.defs {
            if def.is_impl || is_graph_stop_word(&def.name) {
                continue;
            }
            if seen_in_file.insert(def.name.as_str()) {
                sym_defs
                    .entry(def.name.as_str())
                    .or_default()
                    .push((file_idx, def.is_public));
            }
        }
    }

    // Map unique module stems (e.g. `repomap` for `src/repomap.rs`) -> file indices.
    let mut stem_defs: HashMap<String, Vec<usize>> = HashMap::new();
    for (file_idx, path) in paths.iter().enumerate() {
        if let Some(stem) = Path::new(path).file_stem().and_then(|s| s.to_str()) {
            if stem.len() >= 4
                && !matches!(
                    stem,
                    "main" | "lib" | "mod" | "index" | "init" | "__init__" | "utils" | "types" | "tests" | "test" | "common" | "helpers"
                )
            {
                stem_defs.entry(stem.to_string()).or_default().push(file_idx);
            }
        }
    }

    // Build weighted directed edges: A -> B if A references an identifier defined in B (A != B).
    let mut adj: Vec<Vec<(usize, f64)>> = vec![Vec::new(); n];
    let mut out_sums: Vec<f64> = vec![0.0; n];
    let mut in_edges: Vec<Vec<(usize, f64)>> = vec![Vec::new(); n];

    for (src_idx, src_path) in paths.iter().enumerate() {
        let src_file = &index.files[src_path];
        let mut weights: HashMap<usize, f64> = HashMap::new();

        for ident in src_file.refs.lines() {
            if is_graph_stop_word(ident) {
                continue;
            }
            if let Some(targets) = sym_defs.get(ident) {
                let k = targets.len();
                if k == 0 || k > 8 {
                    continue;
                }
                let mut base = (ident.len().min(20) as f64 / 6.0).max(1.0) / (k as f64);
                if ident.contains('_') || ident.bytes().any(|b| b.is_ascii_uppercase()) {
                    base *= 1.25;
                }
                for &(dst_idx, is_pub) in targets {
                    if dst_idx != src_idx {
                        let w = if is_pub { base * 1.5 } else { base };
                        *weights.entry(dst_idx).or_insert(0.0) += w;
                    }
                }
            }
            if let Some(targets) = stem_defs.get(ident) {
                if targets.len() <= 2 {
                    let w = 1.5 / (targets.len() as f64);
                    for &dst_idx in targets {
                        if dst_idx != src_idx {
                            *weights.entry(dst_idx).or_insert(0.0) += w;
                        }
                    }
                }
            }
        }

        let mut edges: Vec<(usize, f64)> = weights.into_iter().collect();
        edges.sort_by(|a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.0.cmp(&b.0))
        });
        let sum: f64 = edges.iter().map(|(_, w)| *w).sum();
        out_sums[src_idx] = sum;
        for &(dst_idx, w) in &edges {
            in_edges[dst_idx].push((src_idx, w));
        }
        adj[src_idx] = edges;
    }

    // 6 iterations of damped PageRank (d = 0.85) with dangling mass redistribution.
    let mut pr = vec![1.0 / (n as f64); n];
    for _ in 0..PAGERANK_ITERS {
        let mut next = vec![(1.0 - PAGERANK_DAMPING) / (n as f64); n];
        let mut dangling = 0.0_f64;
        for i in 0..n {
            if out_sums[i] == 0.0 {
                dangling += pr[i];
            } else {
                let factor = PAGERANK_DAMPING * pr[i] / out_sums[i];
                for &(j, w) in &adj[i] {
                    next[j] += factor * w;
                }
            }
        }
        if dangling > 0.0 {
            let share = PAGERANK_DAMPING * dangling / (n as f64);
            for v in &mut next {
                *v += share;
            }
        }
        pr = next;
    }

    // Store normalized scores and neighbor adjacency lists.
    let names: Vec<Arc<str>> = paths.iter().map(|p| p.as_str().into()).collect();
    for (i, path) in paths.iter().enumerate() {
        index.ranks.insert(path.clone(), pr[i]);
        if !adj[i].is_empty() {
            let outs = adj[i].iter().map(|&(j, _)| names[j].clone()).collect();
            index.outgoing.insert(path.clone(), outs);
        }
        if !in_edges[i].is_empty() {
            in_edges[i].sort_by(|a, b| {
                b.1.partial_cmp(&a.1)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| a.0.cmp(&b.0))
            });
            let ins = in_edges[i].iter().map(|&(j, _)| names[j].clone()).collect();
            index.incoming.insert(path.clone(), ins);
        }
    }
}

// ---------------------------------------------------------------------------
// Summary & Focused Map Rendering
// ---------------------------------------------------------------------------

fn sort_ranked_files(ranked: &mut [(&String, f64)], files: &HashMap<String, CachedFile>) {
    ranked.sort_by(|(pa, sa), (pb, sb)| {
        sb.partial_cmp(sa)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| {
                let pub_a = files.get(*pa).map(|f| f.defs.iter().filter(|d| d.is_public).count()).unwrap_or(0);
                let pub_b = files.get(*pb).map(|f| f.defs.iter().filter(|d| d.is_public).count()).unwrap_or(0);
                pub_b.cmp(&pub_a)
            })
            .then_with(|| pa.cmp(pb))
    });
}

fn tokenize_query(q: &str) -> Vec<String> {
    let mut terms: Vec<String> = q
        .split(|c: char| !c.is_alphanumeric() && c != '_')
        .filter(|t| !t.is_empty())
        .map(str::to_ascii_lowercase)
        .collect();
    let full = q.trim().to_ascii_lowercase();
    if !full.is_empty() && !terms.contains(&full) {
        terms.insert(0, full);
    }
    terms
}

fn score_file_for_query(path: &str, file: &CachedFile, query: &str, terms: &[String]) -> f64 {
    let q_lc = query.to_ascii_lowercase();
    let mut score = 0.0_f64;

    let path_lc = path.to_ascii_lowercase();
    if path_lc.contains(&q_lc) {
        score += 4.5;
    } else {
        for t in terms {
            if path_lc.contains(t.as_str()) {
                score += 2.0;
            }
        }
    }

    let mut best_def = 0.0_f64;
    let mut def_hits = 0usize;
    for def in &file.defs {
        let name_lc = def.name.to_ascii_lowercase();
        let qual_lc = def.qualified.as_deref().map(str::to_ascii_lowercase);
        let s = if name_lc == q_lc || qual_lc.as_deref() == Some(q_lc.as_str()) {
            20.0
        } else if name_lc.starts_with(&q_lc) || qual_lc.as_deref().is_some_and(|ql| ql.starts_with(&q_lc)) {
            11.0
        } else if name_lc.contains(&q_lc) || def.signature.to_ascii_lowercase().contains(&q_lc) {
            6.0
        } else {
            let mut ts = 0.0;
            for t in terms {
                if name_lc == *t {
                    ts += 8.0;
                } else if name_lc.contains(t.as_str()) {
                    ts += 3.5;
                } else if def.signature.to_ascii_lowercase().contains(t.as_str()) {
                    ts += 1.5;
                }
            }
            ts
        };
        if s > 0.0 {
            def_hits += 1;
            if s > best_def {
                best_def = s;
            }
        }
    }
    score += best_def + (def_hits.min(5) as f64) * 0.6;

    if score == 0.0 {
        for r in file.refs.lines() {
            let r_lc = r.to_ascii_lowercase();
            if r_lc == q_lc {
                score += 2.0;
                break;
            } else if terms.iter().any(|t| t.len() >= 3 && r_lc.contains(t.as_str())) {
                score += 1.0;
                break;
            }
        }
    }

    score
}

fn render_map(
    ranked: &[(&String, f64)],
    files: &HashMap<String, CachedFile>,
    focus_set: Option<&HashSet<String>>,
    query: Option<&str>,
    max_chars: usize,
    is_focused: bool,
) -> String {
    if max_chars == 0 || ranked.is_empty() {
        return String::new();
    }
    let q_lc = query.map(str::to_ascii_lowercase);
    let q_terms = query.map(tokenize_query).unwrap_or_default();

    let mut out = String::new();
    let mut used_chars = 0usize;

    for (rank_idx, (path, _)) in ranked.iter().enumerate() {
        let Some(file) = files.get(*path) else {
            continue;
        };
        let is_focus_file = focus_set.is_some_and(|fs| fs.contains(*path));
        if file.defs.is_empty() && !is_focus_file && ranked.len() > 6 {
            continue;
        }

        let max_defs = if is_focus_file {
            16
        } else if is_focused && rank_idx < 4 {
            10
        } else if rank_idx < 5 {
            8
        } else if rank_idx < 12 {
            5
        } else {
            3
        };

        let chosen = pick_top_defs(&file.defs, max_defs, q_lc.as_deref(), &q_terms);

        let mut header_line = String::with_capacity(path.len() + 2);
        header_line.push_str(path);
        header_line.push('\n');
        let header_chars = header_line.chars().count();
        let min_needed = if chosen.is_empty() {
            header_chars
        } else {
            header_chars + 18
        };
        if used_chars + min_needed > max_chars {
            break;
        }
        out.push_str(&header_line);
        used_chars += header_chars;

        for def in chosen {
            let mut line = String::new();
            let _ = writeln!(line, "  L{} {}", def.line, def.signature);
            let line_chars = line.chars().count();
            if used_chars + line_chars > max_chars {
                // If budget is very tight and we haven't added any defs for this file yet, try truncating once.
                let rem = max_chars.saturating_sub(used_chars);
                if rem > 16 {
                    let trunc = truncate_chars(line.trim_end(), rem.saturating_sub(1));
                    out.push_str(&trunc);
                    out.push('\n');
                }
                return out;
            }
            out.push_str(&line);
            used_chars += line_chars;
        }
    }

    out
}

fn pick_top_defs<'a>(
    defs: &'a [SymbolDef],
    limit: usize,
    q_lc: Option<&str>,
    q_terms: &[String],
) -> Vec<&'a SymbolDef> {
    if defs.is_empty() || limit == 0 {
        return Vec::new();
    }
    let mut scored: Vec<(i32, usize, &'a SymbolDef)> = defs
        .iter()
        .enumerate()
        .filter(|(_, d)| !d.is_impl || defs.len() <= limit)
        .map(|(idx, d)| {
            let mut s = (d.priority as i32) * 10 + if d.is_public { 25 } else { 0 };
            if let Some(q) = q_lc {
                let n = d.name.to_ascii_lowercase();
                if n == q {
                    s += 200;
                } else if n.starts_with(q) {
                    s += 120;
                } else if n.contains(q) || d.signature.to_ascii_lowercase().contains(q) {
                    s += 70;
                } else if q_terms.iter().any(|t| n.contains(t.as_str())) {
                    s += 45;
                }
            }
            (s, idx, d)
        })
        .collect();

    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    scored.truncate(limit);
    // Present selected definitions in natural file line order.
    scored.sort_by_key(|(_, _, d)| d.line);
    scored.into_iter().map(|(_, _, d)| d).collect()
}

// ---------------------------------------------------------------------------
// Manifest Parsers (`Makefile`, `justfile`)
// ---------------------------------------------------------------------------

fn parse_make_targets(content: &str) -> HashSet<String> {
    let mut targets = HashSet::new();
    for line in content.lines() {
        if line.is_empty() || line.starts_with([' ', '\t', '#', '.']) {
            continue;
        }
        let Some((lhs, rhs)) = line.split_once(':') else {
            continue;
        };
        // Skip variable assignments like `FOO := bar` or `FOO ::= bar`
        if rhs.starts_with('=') {
            continue;
        }
        for tok in lhs.split_whitespace() {
            if !tok.is_empty()
                && !tok.starts_with('.')
                && !tok.contains('$')
                && !tok.contains('%')
                && tok.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
            {
                targets.insert(tok.to_string());
            }
        }
    }
    targets
}

fn parse_just_recipes(content: &str) -> HashSet<String> {
    let mut recipes = HashSet::new();
    for line in content.lines() {
        if line.is_empty() || line.starts_with([' ', '\t', '#', '@']) {
            continue;
        }
        let trimmed = line.trim_start_matches('@');
        if trimmed.contains(":=") {
            continue;
        }
        let Some((lhs, _)) = trimmed.split_once(':') else {
            continue;
        };
        if let Some((name, _)) = next_ident(lhs) {
            if !matches!(name, "set" | "alias" | "export" | "import" | "mod") {
                recipes.insert(name.to_string());
            }
        }
    }
    recipes
}

// ---------------------------------------------------------------------------
// Unit Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(1);

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(label: &str) -> Self {
            let id = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "atom_repomap_test_{label}_{}_{id}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self { path: dir }
        }

        fn write(&self, rel: &str, content: &str) {
            let full = self.path.join(rel);
            if let Some(parent) = full.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(full, content).unwrap();
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn detect_commands_cargo_package_pyproject_go_make_just_cmake() {
        // Cargo.toml
        let d_rust = TempDir::new("cmd_rust");
        d_rust.write("Cargo.toml", "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n");
        let cmds = detect_commands(&d_rust.path);
        assert!(cmds.contains(&"cargo test".to_string()), "got {cmds:?}");
        assert!(cmds.contains(&"cargo check".to_string()), "got {cmds:?}");

        // package.json (npm + pnpm)
        let d_npm = TempDir::new("cmd_npm");
        d_npm.write(
            "package.json",
            r#"{"name":"app","scripts":{"test":"vitest","build":"tsc","lint":"eslint ."}}"#,
        );
        let cmds = detect_commands(&d_npm.path);
        assert!(cmds.contains(&"npm test".to_string()), "got {cmds:?}");
        assert!(cmds.contains(&"npm run build".to_string()), "got {cmds:?}");
        assert!(cmds.contains(&"npm run lint".to_string()), "got {cmds:?}");

        let d_pnpm = TempDir::new("cmd_pnpm");
        d_pnpm.write("pnpm-lock.yaml", "lockfileVersion: '9.0'\n");
        d_pnpm.write("package.json", r#"{"scripts":{"test":"jest","typecheck":"tsc --noEmit"}}"#);
        let cmds = detect_commands(&d_pnpm.path);
        assert!(cmds.contains(&"pnpm test".to_string()), "got {cmds:?}");
        assert!(cmds.contains(&"pnpm run typecheck".to_string()), "got {cmds:?}");

        // pyproject.toml
        let d_py = TempDir::new("cmd_py");
        d_py.write(
            "pyproject.toml",
            "[project]\nname = \"demo\"\n[tool.ruff]\nline-length = 100\n[tool.mypy]\nstrict = true\n",
        );
        let cmds = detect_commands(&d_py.path);
        assert!(cmds.contains(&"pytest".to_string()), "got {cmds:?}");
        assert!(cmds.contains(&"ruff check".to_string()), "got {cmds:?}");
        assert!(cmds.contains(&"mypy .".to_string()), "got {cmds:?}");

        // go.mod
        let d_go = TempDir::new("cmd_go");
        d_go.write("go.mod", "module example.com/demo\n\ngo 1.22\n");
        let cmds = detect_commands(&d_go.path);
        assert!(cmds.contains(&"go test ./...".to_string()), "got {cmds:?}");
        assert!(cmds.contains(&"go build ./...".to_string()), "got {cmds:?}");

        // Makefile + justfile + CMakeLists.txt
        let d_misc = TempDir::new("cmd_misc");
        d_misc.write("Makefile", ".PHONY: test build\ntest:\n\techo ok\nbuild:\n\techo build\n");
        d_misc.write("justfile", "check:\n    echo check\n");
        d_misc.write("CMakeLists.txt", "cmake_minimum_required(VERSION 3.20)\n");
        let cmds = detect_commands(&d_misc.path);
        assert!(cmds.contains(&"make test".to_string()), "got {cmds:?}");
        assert!(cmds.contains(&"make build".to_string()), "got {cmds:?}");
        assert!(cmds.contains(&"just check".to_string()), "got {cmds:?}");
        assert!(cmds.contains(&"cmake --build build".to_string()), "got {cmds:?}");
    }

    #[test]
    fn build_summary_and_pagerank_ranks_core_lib_above_leaves() {
        let dir = TempDir::new("pagerank");
        dir.write("Cargo.toml", "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n");
        dir.write(
            "src/core_engine.rs",
            r#"
pub struct QuantumCore {
    pub capacity: usize,
}

impl QuantumCore {
    pub fn execute_pipeline(&self, payload: &str) -> usize {
        payload.len() + self.capacity
    }
}

pub fn hydrate_state(seed: u64) -> QuantumCore {
    QuantumCore { capacity: seed as usize }
}
"#,
        );
        for name in ["alpha", "beta", "gamma", "delta"] {
            dir.write(
                &format!("src/leaf_{name}.rs"),
                &format!(
                    r#"
use crate::core_engine::{{QuantumCore, hydrate_state}};

pub fn leaf_{name}_entry() -> usize {{
    let core: QuantumCore = hydrate_state(42);
    core.execute_pipeline("{name}")
}}
"#
                ),
            );
        }

        let summary = build_summary(&dir.path, 2000);
        assert!(summary.contains("commands: cargo test · cargo check"), "summary:\n{summary}");
        assert!(summary.chars().count() <= 2000);

        let core_pos = summary.find("src/core_engine.rs").expect("core_engine should appear");
        for name in ["alpha", "beta", "gamma", "delta"] {
            let leaf_pos = summary
                .find(&format!("src/leaf_{name}.rs"))
                .expect("leaf should appear");
            assert!(
                core_pos < leaf_pos,
                "expected core_engine.rs ({core_pos}) to rank above leaf_{name}.rs ({leaf_pos})!\nsummary:\n{summary}"
            );
        }

        // Strict max_chars check even for tiny budgets
        let tiny = build_summary(&dir.path, 60);
        assert!(tiny.chars().count() <= 60, "tiny exceeded budget: len={}", tiny.chars().count());
    }

    #[test]
    fn focused_map_boosts_focus_file_and_neighbors_and_filters_query() {
        let dir = TempDir::new("focused");
        dir.write(
            "src/hub.rs",
            "pub struct CentralHub {}\npub fn hub_dispatch() {}\n",
        );
        for i in 1..=5 {
            dir.write(
                &format!("src/hub_user_{i}.rs"),
                &format!("pub fn use_hub_{i}() {{ let _ = CentralHub {{}}; hub_dispatch(); }}\n"),
            );
        }
        // Isolated subsystem: auth_token <-> login_handler
        dir.write(
            "src/auth_token.rs",
            "pub struct AuthToken { pub raw: String }\npub fn verify_jwt_signature(tok: &AuthToken) -> bool { !tok.raw.is_empty() }\n",
        );
        dir.write(
            "src/login_handler.rs",
            "pub fn handle_login(tok: &AuthToken) -> bool { verify_jwt_signature(tok) }\n",
        );

        let map = focused_map(&dir.path, &["src/login_handler.rs".to_string()], None, 2000);
        let focus_pos = map.find("src/login_handler.rs").expect("focus file missing");
        let neighbor_pos = map.find("src/auth_token.rs").expect("1-hop neighbor missing");
        let hub_pos = map.find("src/hub.rs").expect("hub missing");

        assert!(
            focus_pos < neighbor_pos && neighbor_pos < hub_pos,
            "expected focus ({focus_pos}) < neighbor ({neighbor_pos}) < unrelated hub ({hub_pos}):\n{map}"
        );

        // Query filtering
        let qmap = focused_map(&dir.path, &[], Some("verify_jwt"), 1000);
        assert!(qmap.contains("src/auth_token.rs"), "query map missing auth_token:\n{qmap}");
        assert!(qmap.contains("verify_jwt_signature"), "query map missing symbol:\n{qmap}");
        assert!(!qmap.contains("src/hub.rs"), "unrelated file leaked into query map:\n{qmap}");
    }

    #[test]
    fn find_symbol_span_rust_doc_comments_nested_braces_and_strings() {
        let src = r##"// unrelated top comment

/// Computes a formatted bracket string.
/// Handles nested braces and tricky literals.
#[inline]
pub fn format_braces<'a>(input: &'a str, flag: bool) -> &'a str {
    let fake_open = "{ { {";
    let fake_close = "} } }";
    let raw_str = r#"raw { string } with "quotes" {"#;
    let ch_brace = '{';
    let ch_close = '}';
    // comment with { and }
    /* multi-line
       comment with }}}} */
    if flag {
        let _ = (fake_open, fake_close, raw_str, ch_brace, ch_close);
        input
    } else {
        "fallback"
    }
}

pub type Alias = Vec<String>;

pub struct Widget {
    pub id: u64,
}

impl Widget {
    /// Returns the widget ID.
    pub fn get_id(&self) -> u64 {
        self.id
    }
}
"##;
        let path = Path::new("src/sample.rs");
        // format_braces: lines 3..=21 (includes `///` doc comments and `#[inline]`, stops at matching `}`)
        let span = find_symbol_span(src, path, "format_braces");
        assert_eq!(span, Some((3, 21)), "span={span:?}");

        // Single-line type alias
        let alias_span = find_symbol_span(src, path, "Alias");
        assert_eq!(alias_span, Some((23, 23)), "alias={alias_span:?}");

        // Struct vs impl: looking up `Widget` selects `struct Widget` (lines 25..=27), not `impl Widget`
        let struct_span = find_symbol_span(src, path, "Widget");
        assert_eq!(struct_span, Some((25, 27)), "struct={struct_span:?}");

        // Qualified method `Widget::get_id` includes its doc comment (lines 30..=33)
        let method_span = find_symbol_span(src, path, "Widget::get_id");
        assert_eq!(method_span, Some((30, 33)), "method={method_span:?}");
    }

    #[test]
    fn find_symbol_span_typescript_and_python_and_ruby() {
        // TypeScript with JSDoc, template literal containing `}`, and class method
        let ts = r#"/**
 * Parses a config blob.
 */
export async function parseConfig(raw: string): Promise<number> {
  const tricky = `hello } ${raw.length > 0 ? "{}" : "}"}`;
  if (tricky.length > 0) {
    return 1;
  }
  return 0;
}

export class Service {
  // Runs job
  async execute(id: string): Promise<void> {
    console.log(id);
  }
}
"#;
        assert_eq!(
            find_symbol_span(ts, Path::new("src/cfg.ts"), "parseConfig"),
            Some((1, 10))
        );
        assert_eq!(
            find_symbol_span(ts, Path::new("src/cfg.ts"), "Service::execute"),
            Some((13, 16))
        );

        // Python with stacked decorators, multiline docstring at col 0, and nested block
        let py = r#"# module banner

@cached
@route("/compute")
def compute_metrics(items: list[int]) -> int:
    """
Multi-line docstring
at column zero!
    """
    total = 0
    for x in items:
        if x > 0:
            total += x

    return total

def next_fn():
    return 1
"#;
        assert_eq!(
            find_symbol_span(py, Path::new("app/metrics.py"), "compute_metrics"),
            Some((3, 15))
        );
        assert_eq!(
            find_symbol_span(py, Path::new("app/metrics.py"), "next_fn"),
            Some((17, 18))
        );

        // Ruby with postfix `if` (must not increment depth!) and nested block `if...end`
        let rb = r#"# Greets a user
def greet(name)
  return "anon" if name.nil?
  if name == "admin"
    "welcome boss"
  else
    "hi #{name}"
  end
end

def farewell
  "bye"
end
"#;
        assert_eq!(
            find_symbol_span(rb, Path::new("lib/greet.rb"), "greet"),
            Some((1, 9))
        );
        assert_eq!(
            find_symbol_span(rb, Path::new("lib/greet.rb"), "farewell"),
            Some((11, 13))
        );
    }

    #[test]
    fn find_callers_ignores_comments_strings_and_excludes_defining_file() {
        let dir = TempDir::new("callers");
        dir.write(
            "src/calc.rs",
            r#"
pub fn compute_tax(amount: f64) -> f64 {
    amount * 0.1
}
"#,
        );
        dir.write(
            "src/checkout.rs",
            r#"
// compute_tax is mentioned in a comment here
/* compute_tax inside a block comment */
pub fn invoice(sub: f64) -> f64 {
    let label = "compute_tax should be ignored in strings";
    let _not_whole = compute_tax_extra(sub);
    let tax = compute_tax(sub);
    sub + tax + label.len() as f64
}
fn compute_tax_extra(x: f64) -> f64 { x }
"#,
        );
        dir.write(
            "src/report.rs",
            r#"
pub fn summary(v: f64) -> f64 {
    crate::calc::compute_tax(v)
}
"#,
        );

        let callers = find_callers(&dir.path, "compute_tax", Path::new("src/calc.rs"), 20);
        assert_eq!(callers.len(), 2, "callers={callers:?}");
        assert!(
            callers.iter().any(|(p, line, snip)| p == "src/checkout.rs" && *line == 7 && snip.contains("let tax = compute_tax(sub);")),
            "missing checkout.rs:7 in {callers:?}"
        );
        assert!(
            callers.iter().any(|(p, line, snip)| p == "src/report.rs" && *line == 3 && snip.contains("compute_tax(v)")),
            "missing report.rs:3 in {callers:?}"
        );
        // Must also work when exclude_path is passed as an absolute path
        let callers_abs = find_callers(&dir.path, "compute_tax", &dir.path.join("src/calc.rs"), 20);
        assert_eq!(callers_abs.len(), 2, "abs exclude failed: {callers_abs:?}");
    }

    #[test]
    fn find_definitions_and_file_outline_work_across_languages() {
        let dir = TempDir::new("defs");
        dir.write(
            "src/router.rs",
            "pub struct HttpRouter {}\npub fn route_request(path: &str) {}\nfn route_helper() {}\n",
        );
        dir.write(
            "web/client.ts",
            "export interface RouteConfig { path: string; }\nexport function createRouter() {}\n",
        );

        let defs = find_definitions(&dir.path, "route_request", 10);
        assert_eq!(defs.len(), 1);
        assert_eq!(defs[0].0, "src/router.rs");
        assert_eq!(defs[0].1, 2);

        // Prefix/exact boost over substring
        let broad = find_definitions(&dir.path, "route", 10);
        assert!(broad.len() >= 3, "broad={broad:?}");
        // Exact prefix matches (`route_request`, `RouteConfig`, `route_helper`) should outrank `HttpRouter` / `createRouter`
        let top_names: Vec<&str> = broad.iter().take(3).map(|d| d.2.as_str()).collect();
        assert!(
            top_names.iter().any(|s| s.contains("route_request")),
            "expected route_request in top 3: {broad:?}"
        );

        // file_outline on Go file
        let go_src = r#"package api

type Server struct {
    Addr string
}

func (s *Server) Start() error {
    return nil
}

func helper() {}
"#;
        let outline = file_outline(go_src, Path::new("api/server.go"));
        assert_eq!(outline.len(), 3, "outline={outline:?}");
        assert_eq!(outline[0].0, 3);
        assert!(outline[0].1.contains("type Server struct"));
        assert_eq!(outline[1].0, 7);
        assert!(outline[1].1.contains("func (s *Server) Start() error"));
        assert_eq!(outline[2].0, 11);
    }

    #[test]
    fn changed_public_symbols_fires_on_signature_change_not_body_edit() {
        // 1. Rust: body-only edit -> EMPTY!
        let rust_old = r#"
pub struct Qux {
    pub x: i32,
}

pub fn foo(a: i32) -> i32 {
    a + 1
}

pub fn inline_body(x: i32) -> i32 { x + 1 }

fn private_helper(a: i32) -> i32 { a }
"#;
        let rust_body_only = r#"
pub struct Qux {
    pub x: i32,
}

pub fn foo(a: i32) -> i32 {
    let doubled = a * 2;
    doubled + 10
}

pub fn inline_body(x: i32) -> i32 {
    x * 42
}

fn private_helper(a: i32, b: i32) -> i32 { a + b }
"#;
        assert_eq!(
            changed_public_symbols(rust_old, rust_body_only),
            Vec::<String>::new(),
            "body-only edit and private fn change must not trigger!"
        );

        // 2. Rust: public signature change + removed public symbol -> FIRED!
        let rust_sig_changed = r#"
pub struct Qux<T> {
    pub x: T,
}

pub fn foo(a: i32, b: i32) -> i32 {
    a + b
}

fn inline_body(x: i32) -> i32 { x + 1 }

pub fn newly_added() {}
"#;
        let changed = changed_public_symbols(rust_old, rust_sig_changed);
        assert_eq!(changed, vec!["Qux", "foo", "inline_body"]);

        // 3. TypeScript: body edit vs signature edit
        let ts_old = "export function bar(a: number): string {\n  return String(a);\n}\nexport const add = (x: number, y: number): number => x + y;\n";
        let ts_body = "export function bar(a: number): string {\n  return `${a}!`;\n}\nexport const add = (x: number, y: number): number => x * y;\n";
        assert!(changed_public_symbols(ts_old, ts_body).is_empty());

        let ts_sig = "export function bar(a: number, radix: number): string {\n  return a.toString(radix);\n}\nexport const add = (x: number, y: number): number => x + y;\n";
        assert_eq!(changed_public_symbols(ts_old, ts_sig), vec!["bar"]);

        // 4. Python: body edit vs signature edit, ignoring `_private`
        let py_old = "def baz(x: int) -> int:\n    return x + 1\n\ndef _secret(a):\n    return a\n";
        let py_body = "def baz(x: int) -> int:\n    return x * 99\n\ndef _secret(a, b):\n    return a + b\n";
        assert!(changed_public_symbols(py_old, py_body).is_empty());

        let py_sig = "def baz(x: int, y: int = 0) -> int:\n    return x + y\n\ndef _secret(a):\n    return a\n";
        assert_eq!(changed_public_symbols(py_old, py_sig), vec!["baz"]);
    }

    #[test]
    fn incremental_cache_updates_when_file_changes() {
        let dir = TempDir::new("cache_inc");
        dir.write("src/lib.rs", "pub fn alpha_one() {}\n");
        let d1 = find_definitions(&dir.path, "alpha_one", 10);
        assert_eq!(d1.len(), 1);

        // Modify existing file (changes size, invalidates cached entry)
        dir.write("src/lib.rs", "pub fn alpha_one() {}\npub fn beta_two(x: usize) -> usize { x }\n");
        let d2 = find_definitions(&dir.path, "beta_two", 10);
        assert_eq!(d2.len(), 1);
        assert_eq!(d2[0].1, 2);

        // Create a brand-new file immediately (invalidates watched dir cache!)
        dir.write("src/gamma.rs", "pub fn gamma_three() -> bool { true }\n");
        let d3 = find_definitions(&dir.path, "gamma_three", 10);
        assert_eq!(d3.len(), 1);
        assert_eq!(d3[0].0, "src/gamma.rs");
    }

    #[test]
    fn changed_public_symbols_handles_multiline_where_and_python_signatures() {
        let rust_old = r#"
pub fn transform<T>(
    value: T,
) -> T
where
    T: Clone,
{
    value.clone()
}
"#;
        let rust_body_only = r#"
pub fn transform<T>(
    value: T,
) -> T
where
    T: Clone,
{
    let copy = value.clone();
    copy
}
"#;
        let rust_where_changed = r#"
pub fn transform<T>(
    value: T,
) -> T
where
    T: Clone + Send,
{
    value.clone()
}
"#;
        assert!(changed_public_symbols(rust_old, rust_body_only).is_empty());
        assert_eq!(changed_public_symbols(rust_old, rust_where_changed), vec!["transform"]);

        let py_old = "def fetch(\n    url: str,\n    timeout: float,\n) -> dict[\n    str, str\n]:\n    return {}\n";
        let py_body = "def fetch(\n    url: str,\n    timeout: float,\n) -> dict[\n    str, str\n]:\n    return {'ok': '1'}\n";
        let py_sig = "def fetch(\n    url: str,\n    timeout: int,\n) -> dict[\n    str, str\n]:\n    return {}\n";
        assert!(changed_public_symbols(py_old, py_body).is_empty());
        assert_eq!(changed_public_symbols(py_old, py_sig), vec!["fetch"]);
    }

    #[test]
    fn multi_language_outlines_and_spans_cpp_java_zig_lua_elixir() {
        let cpp = "class Engine {\npublic:\n    int compute(int x) {\n        return x * 2;\n    }\n};\n";
        let cpp_out = file_outline(cpp, Path::new("src/engine.cpp"));
        assert_eq!(cpp_out.len(), 2, "cpp={cpp_out:?}");
        assert_eq!(find_symbol_span(cpp, Path::new("src/engine.cpp"), "Engine::compute"), Some((3, 5)));

        let java = "public class Worker {\n    public void process(String item) {\n        System.out.println(item);\n    }\n}\n";
        let java_out = file_outline(java, Path::new("src/Worker.java"));
        assert_eq!(java_out.len(), 2, "java={java_out:?}");
        assert_eq!(find_symbol_span(java, Path::new("src/Worker.java"), "Worker::process"), Some((2, 4)));

        let zig = "pub const Vec2 = struct {\n    x: f32,\n    y: f32,\n};\npub fn dot(a: Vec2, b: Vec2) f32 {\n    return a.x * b.x + a.y * b.y;\n}\n";
        let zig_out = file_outline(zig, Path::new("src/math.zig"));
        assert_eq!(zig_out.len(), 2, "zig={zig_out:?}");
        assert_eq!(find_symbol_span(zig, Path::new("src/math.zig"), "dot"), Some((5, 7)));

        let lua = "function M.sum(a, b)\n  if a > 0 then\n    return a + b\n  end\n  return b\nend\n";
        assert_eq!(find_symbol_span(lua, Path::new("lib/math.lua"), "M::sum"), Some((1, 6)));

        let ex = "defmodule Math do\n  def double(x) do\n    x * 2\n  end\nend\n";
        assert_eq!(find_symbol_span(ex, Path::new("lib/math.ex"), "double"), Some((2, 4)));
    }

    #[test]
    fn skips_binary_minified_and_oversized_files() {
        let dir = TempDir::new("skips");
        dir.write("src/real.js", "export function realSymbol() { return 1; }\n");
        dir.write("src/bundle.min.js", "export function minifiedSymbol() { return 2; }\n");
        dir.write("src/bundle.js.map", "{\"version\":3}\n");
        fs::write(dir.path.join("src/corrupt.rs"), b"pub fn bin_sym() {}\0\0\0binary").unwrap();
        let big = format!("pub fn huge_sym() {{}}\n{}", "// a\n".repeat(MAX_FILE_BYTES as usize / 5));
        dir.write("src/huge.rs", &big);

        let all = find_definitions(&dir.path, "Symbol", 20);
        assert_eq!(all.len(), 1, "only real.js should be indexed: {all:?}");
        assert_eq!(all[0].0, "src/real.js");
        assert!(find_definitions(&dir.path, "bin_sym", 10).is_empty());
        assert!(find_definitions(&dir.path, "huge_sym", 10).is_empty());
    }

    #[test]
    fn self_repo_summary_respects_budget_and_uses_cache() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let summary = build_summary(root, 2400);
        let warm = build_summary(root, 2400);

        assert_eq!(summary, warm);
        assert!(summary.chars().count() <= 2400);
        assert!(summary.contains("commands: cargo test · cargo check"));
        assert!(summary.contains("src/"), "expected src files in summary:\n{summary}");

        let defs = find_definitions(root, "build_summary", 5);
        assert!(
            defs.iter().any(|(p, _, sig)| p == "src/repomap.rs" && sig.contains("build_summary")),
            "expected build_summary in defs: {defs:?}"
        );
    }

    #[test]
    fn digest_explains_a_repo_and_zooms_into_paths_and_topics() {
        let dir = TempDir::new("digest");
        dir.write("Cargo.toml", "[package]\nname = \"demo\"\n");
        dir.write("README.md", "# demo\n");
        dir.write(
            "src/store.rs",
            "//! Keeps sessions on disk.\n\n/// One saved chat. Newest wins.\npub struct Session {\n    pub id: u64,\n    pub title: String,\n}\n\n/// Writes a session.\npub fn save_session(s: &Session) -> bool {\n    s.id > 0\n}\n",
        );
        dir.write("src/main.rs", "fn main() {\n    save_session(&todo!());\n}\n");
        dir.write("tests/store_test.rs", "fn checks_store() {}\n");

        let page = digest(&dir.path, &[], None, 4000);
        for want in [
            "commands: cargo test",
            "3 source files, 16 lines",
            "src/store.rs · 12 lines · Keeps sessions on disk\n",
            "src/main.rs · 3 lines · uses store.rs",
            "  L4-7 pub struct Session {id, title} · One saved chat\n",
            "  L10-12 pub fn save_session(s: &Session) -> bool · Writes a session\n",
            "tests: tests/ store_test.rs",
            "README.md",
        ] {
            assert!(page.contains(want), "missing {want:?} in:\n{page}");
        }
        assert!(!page.contains("checks_store"), "tests are only worth their names:\n{page}");

        let part = digest(&dir.path, &["src/main.rs".into()], None, 4000);
        assert!(part.contains("fn main") && !part.contains("save_session(s"), "{part}");
        let topic = digest(&dir.path, &[], Some("how does saving work"), 4000);
        assert!(topic.contains("save_session") || topic.contains("One saved chat"), "{topic}");
        assert!(digest(&dir.path, &["nope".into()], None, 4000).is_empty());
        assert!(digest(&dir.path, &[], None, 300).chars().count() <= 300);
    }

    #[test]
    fn many_folders_fold_into_their_parents() {
        let files: Vec<String> = (0..400).map(|n| format!("{}/part{}/inner/f{n}.rs", ["app", "lib", "web"][n % 3], n / 10)).collect();
        let list = by_folder(files.iter().map(String::as_str), 200);
        assert_eq!(list, "app/ (134 files); lib/ (133 files); web/ (133 files)");
        assert_eq!(by_folder(["a.rs", "x/y/b.rs"].into_iter(), 200), "a.rs; x/y/ b.rs");
    }

    #[test]
    fn a_repo_too_big_to_read_whole_is_mapped_by_folder() {
        let dir = TempDir::new("too_big");
        dir.write("top.rs", "pub fn top() {}\n");
        for n in 0..MAX_SOURCE_FILES {
            dir.write(&format!("a/deep/f{n}.rs"), &format!("pub fn deep_{n}() {{}}\n"));
        }
        for n in 0..20 {
            dir.write(&format!("z/inner/far/g{n}.rs"), &format!("pub fn far_{n}() {{}}\n"));
        }
        let page = digest(&dir.path, &[], None, 30_000);
        assert!(page.contains("NOT covered: 21 more source files"), "{page}");
        assert!(page.contains("fn top()") && page.contains("z/inner/far/"), "top folders come first, the rest is named:\n{page}");
        let part = digest(&dir.path, &["z".into()], None, 30_000);
        assert!(part.contains("20 source files") && part.contains("fn far_19()") && !part.contains("NOT covered"), "{part}");
        for n in 0..2 * MAX_CACHED_REPOS {
            assert!(find_callers(&dir.path, "far_19", Path::new(""), 5).len() == 1, "what was mapped stays known, {n} other repos later");
            let other = TempDir::new("other");
            other.write("lib.rs", "pub fn other() {}\n");
            assert_eq!(find_definitions(&other.path, "other", 5).len(), 1);
        }
        assert!(digest(&dir.path, &[], Some("nowhere"), 30_000).contains("NOT covered"));
    }

    #[test]
    fn digest_of_this_repo_names_every_file_and_is_quick() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let start = Instant::now();
        let page = digest(root, &[], None, 30_000);
        let cold = start.elapsed();
        let start = Instant::now();
        digest(root, &[], None, 30_000);
        println!("{page}\n\ncold {cold:?}, warm {:?}, {} chars", start.elapsed(), page.chars().count());

        assert!(page.chars().count() <= 30_000);
        for file in ["src/agent.rs", "src/api.rs", "src/tools.rs", "src/tui.rs", "src/repomap.rs"] {
            assert!(page.contains(&format!("\n{file} · ")), "{file} is missing");
        }
    }

    #[test]
    fn contains_whole_word_handles_non_ascii_without_panicking() {
        assert!(!contains_whole_word("aé_foo b", "é"));
        assert!(contains_whole_word("aé_foo é bar", "é"));
        assert!(!contains_whole_word("fooαbar", "α"));
        assert!(contains_whole_word("fooαbar (α)", "α"));
        assert!(!contains_whole_word("x🚀y", "🚀"));
        assert!(contains_whole_word("x🚀y + 🚀", "🚀"));
    }

    #[test]
    fn changed_public_symbols_for_path_skips_non_source_files() {
        let old = "pub fn demo(a: i32) -> i32 { a }\n";
        let new = "pub fn demo(a: i32, b: i32) -> i32 { a + b }\n";

        assert!(changed_public_symbols_for_path(Path::new("README.md"), old, new).is_empty());
        assert!(changed_public_symbols_for_path(Path::new("config.json"), old, new).is_empty());
        assert!(changed_public_symbols_for_path(Path::new("Cargo.toml"), old, new).is_empty());
        assert_eq!(
            changed_public_symbols_for_path(Path::new("src/demo.rs"), old, new),
            vec!["demo"]
        );
    }

    #[test]
    fn invalidate_and_dirty_graph_on_binary_or_minified_transition() {
        let dir = TempDir::new("invalidate_dirty");
        dir.write("src/lib.rs", "pub fn alpha_keep() {}\n");
        // Pre-create an empty directory that won't be in watched_dirs initially.
        fs::create_dir_all(dir.path.join("empty_pkg")).unwrap();

        assert_eq!(find_definitions(&dir.path, "alpha_keep", 10).len(), 1);
        assert!(find_definitions(&dir.path, "fresh_sym", 10).is_empty());

        // Write a brand-new file inside the previously empty directory and invalidate.
        dir.write("empty_pkg/new_mod.rs", "pub fn fresh_sym() { alpha_keep(); }\n");
        invalidate(&dir.path);
        let found = find_definitions(&dir.path, "fresh_sym", 10);
        assert_eq!(found.len(), 1, "expected fresh_sym after invalidate: {found:?}");
        assert_eq!(found[0].0, "empty_pkg/new_mod.rs");

        // Now turn `empty_pkg/new_mod.rs` into binary bytes -> must be removed AND recompute graph!
        fs::write(dir.path.join("empty_pkg/new_mod.rs"), b"\0\0\0binary_payload_longer_than_before").unwrap();
        assert!(find_definitions(&dir.path, "fresh_sym", 10).is_empty());
        with_index(&dir.path, |idx| {
            assert!(!idx.files.contains_key("empty_pkg/new_mod.rs"));
            assert!(!idx.ranks.contains_key("empty_pkg/new_mod.rs"));
            assert!(!idx.outgoing.contains_key("empty_pkg/new_mod.rs"));
        });
    }
}

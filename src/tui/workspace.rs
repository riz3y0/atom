use super::*;
impl Ui {
    pub(super) fn split_workspace(&self, view: &mut [String], left: usize, w: usize) {
        let mut rows = vec![format!("{BOLD}{CYAN}Workspace{RST}")];
        let mut files = vec![];
        let mut latest = None;
        let mut notices = vec![];
        for it in self.items.iter().rev().take(100) {
            if let Kind::Tool {
                name, input, done, ..
            } = &it.kind
            {
                let Some(path) = input["path"].as_str() else {
                    continue;
                };
                if files.len() < 4 && !files.contains(&path) {
                    files.push(path);
                    rows.push(format!(
                        "{PLUM_MUTED}{}  {}{RST}",
                        sanitize_raw(name),
                        sanitize_raw(path).replace('\n', " ")
                    ))
                }
                if let Some((ok, out)) = done {
                    if !ok && notices.is_empty() {
                        notices.push(sanitize_raw(out.lines().next().unwrap_or("")).into_owned())
                    }
                    if matches!(name.as_str(), "edit" | "write" | "read") && latest.is_none() {
                        latest = Some((name, input, out));
                    }
                    if name == "edit" && notices.is_empty() {
                        notices = render_post_edit_notices(
                            &extract_post_edit_notices(&sanitize_raw(out)).0,
                            w,
                            false,
                        )
                    }
                }
            }
        }
        if !notices.is_empty() {
            rows.push(format!("{CYAN}Diagnostics{RST}"));
            rows.extend(notices.into_iter().take(3))
        }
        let path = self.workspace.as_deref().unwrap_or("");
        if !path.is_empty() {
            rows.push(format!("{CYAN}{}{RST}", sanitize_raw(path)));
            let body = std::fs::metadata(path)
                .ok()
                .filter(|m| m.is_file() && m.len() < 1_000_000)
                .and_then(|_| std::fs::read_to_string(path).ok())
                .unwrap_or_else(|| "Expected text file under 1 MB".into());
            rows.extend(
                sanitize_raw(&body)
                    .lines()
                    .take(view.len())
                    .map(|l| highlight_code_line(l, lang_from_path(path))),
            );
        } else if let Some((name, input, out)) = latest {
            rows.push(format!(
                "{CYAN}{}{RST}",
                sanitize_raw(input["path"].as_str().unwrap_or(""))
            ));
            if name == "edit" {
                rows.extend(
                    edit_diff_lines(input, out)
                        .iter()
                        .take(view.len())
                        .map(|l| colorize_diff_line(&sanitize_raw(l), w)),
                )
            } else {
                rows.extend(
                    sanitize_raw(input["content"].as_str().unwrap_or(out))
                        .lines()
                        .take(view.len())
                        .map(String::from),
                )
            }
        } else {
            rows.push("Waiting for file activity".into());
            rows.push("/workspace PATH to pin a file".into())
        }
        for (i, l) in view.iter_mut().enumerate() {
            let a = trunc_styled(l, left);
            let b = rows.get(i).map_or(String::new(), |r| {
                trunc_styled(&r.replace(['\n', '\r'], " "), w)
            });
            *l = format!(
                "{a}{RST}{} {PLUM_FAINT}│{RST} {b}{RST}",
                " ".repeat(left.saturating_sub(vis(&a)))
            );
        }
    }
}

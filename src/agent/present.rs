use super::*;

pub enum Presentation {
    Preview(String),
    Output,
    Markdown(String),
    Workspace(String),
    Timeline,
    Status,
    Context(String),
}

pub(super) fn definition(eager: bool) -> Value {
    let mut d = json!({
    "name":"present",
    "description":"Show a view in the user's terminal when requested or useful for reviewing a result. preview: target is an existing workspace file (Markdown, text, HTML, raster image) or HTTP(S) URL (page text, no JS). markdown: text is inline Markdown. output: last shell output. workspace: split pane with recent files, diff and diagnostics, optionally target a file. status, timeline and context open inspection panels. Opens one view, returns no displayed data. Never claim you saw it. Do not retry if dismissed.",
    "input_schema":{"type":"object","properties":{
    "view":{"type":"string","enum":["preview","markdown","output","workspace","timeline","status","context"]},
    "target":{"type":"string"},"text":{"type":"string"}},"required":["view"],"additionalProperties":false}
    });
    if eager {
        d["eager_input_streaming"] = true.into()
    }
    d
}
impl Agent {
    pub(super) fn present(&self, input: &Value, emit: Emit) -> Res<String> {
        if self.sub || !self.interactive {
            return Err("Presentation requires the main interactive session".into());
        }
        let target = input["target"].as_str().unwrap_or("");
        let file = || -> Res<String> {
            if target.is_empty() || target.chars().any(char::is_control) {
                return Err("Expected a workspace file".into());
            }
            let path = self
                .tctx
                .cwd
                .join(target)
                .canonicalize()
                .map_err(|_| "File unavailable")?;
            if !path.starts_with(self.tctx.cwd.canonicalize().map_err(|e| e.to_string())?)
                || !path.is_file()
            {
                return Err("Choose a regular file inside the workspace".into());
            }
            Ok(path.to_string_lossy().into_owned())
        };
        let view = match input["view"].as_str().unwrap_or("") {
            "preview" if target.starts_with("http://") || target.starts_with("https://") => {
                if target.chars().any(char::is_whitespace) || target.chars().any(char::is_control) {
                    return Err("Invalid URL".into());
                }
                Presentation::Preview(target.into())
            }
            "preview" => Presentation::Preview(file()?),
            "workspace" => Presentation::Workspace(if target.is_empty() {
                String::new()
            } else {
                file()?
            }),
            "output" => Presentation::Output,
            "markdown" => Presentation::Markdown(
                input["text"]
                    .as_str()
                    .filter(|s| !s.trim().is_empty() && s.len() <= 65536)
                    .ok_or("Expected Markdown up to 64 KiB")?
                    .into(),
            ),
            "status" => Presentation::Status,
            "timeline" => Presentation::Timeline,
            "context" => Presentation::Context(self.context_index()),
            _ => return Err("Unsupported view".into()),
        };
        let (tx, rx) = mpsc::channel();
        emit(Ev::Present(view, tx));
        let start = Instant::now();
        while !self.cancel.load(Relaxed) && start.elapsed() < Duration::from_secs(35) {
            match rx.recv_timeout(Duration::from_millis(100)) {
                Ok(result) => {
                    return result.map(|_| {
                        "View opened in the terminal. Only the user sees its contents.".into()
                    });
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
        }
        Err("Presentation interrupted".into())
    }
}

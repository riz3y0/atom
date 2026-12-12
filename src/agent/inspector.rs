use super::*;
impl Agent {
    pub fn inspect(&mut self, op: &str, arg: &str, emit: Emit) {
        let index = arg.parse::<usize>().ok().and_then(|i| i.checked_sub(1));
        match op {
            "context" => {
                let detail = match arg {
                    "" => self.context_index(),
                    "system" => self.request_system(),
                    "tools" => format!("{:#}", self.tools),
                    _ => match index.and_then(|i| self.msgs.get(i)) {
                        Some(m) => format!("{m:#}"),
                        None => {
                            return emit(Ev::Error(
                                "Use /context [system|tools|message number]".into(),
                            ));
                        }
                    },
                };
                return emit(Ev::Inspect(detail));
            }
            "pin" if !arg.is_empty() && arg.len() <= 4096 && self.pins.len() < 16 => {
                self.pins.push(arg.into())
            }
            "pin" => return emit(Ev::Error("Use /pin TEXT · 16 pins, 4096 bytes each".into())),
            "unpin" => {
                if let Some(i) = index.filter(|i| *i < self.pins.len()) {
                    self.pins.remove(i);
                } else {
                    return emit(Ev::Error("Choose a pin number from /context".into()));
                }
            }
            "drop" => {
                let Some(blocks) = index
                    .and_then(|i| self.msgs.get_mut(i))
                    .and_then(|m| m["content"].as_array_mut())
                else {
                    return emit(Ev::Error("Use /drop MESSAGE_NUMBER from /context".into()));
                };
                let mut changed = false;
                for b in blocks {
                    if b["type"] == "tool_result" {
                        b["content"] = json!("[user removed this tool output]");
                        changed = true
                    }
                }
                if !changed {
                    return emit(Ev::Error("This message contains no tool results".into()));
                }
                self.tctx.forget_except(&HashSet::new());
            }
            _ => return,
        }
        self.api.reset_thread();
        self.stats.ctx = self.estimate_tokens();
        self.save_or_emit(emit);
        emit(Ev::Stats(self.stats()));
        emit(Ev::Info(format!(
            "Context updated · {} pins · ~{} tokens",
            self.pins.len(),
            self.stats.ctx
        )))
    }
    pub(super) fn context_index(&self) -> String {
        let mut s = format!(
            "{} · ~{} tokens · {} last reported context · ~{} prunable\n/context system  ~{} tokens   /context tools  ~{} tokens\n/context N to inspect  ·  /drop N removes tool results\n",
            self.shown_model(),
            self.estimate_tokens(),
            self.stats.ctx,
            self.estimate_prunable_tokens(2),
            self.request_system().len() / 4,
            self.tools.to_string().len() / 4
        );
        for (i, p) in self.pins.iter().enumerate() {
            s += &format!("Pin {}  {p}\n", i + 1)
        }
        for (i, m) in self.msgs.iter().enumerate() {
            let labels = m["content"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|b| b["type"].as_str().unwrap_or("?"))
                .collect::<Vec<_>>()
                .join(", ");
            let excerpt = result_text(&m["content"])
                .chars()
                .take(72)
                .collect::<String>()
                .replace('\n', " ");
            s += &format!(
                "\n{}  {}  ~{}  {}   {}",
                i + 1,
                m["role"].as_str().unwrap_or("?"),
                estimate_msg_tokens(m),
                labels,
                excerpt
            )
        }
        s
    }
}

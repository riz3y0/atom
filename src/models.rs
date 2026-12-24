//! What atom knows about models: the facts in `models.tsv` (made by
//! `scripts/models.py`) and, for the many local models no list covers, the
//! size written in their name.

use std::collections::HashMap;
use std::sync::OnceLock;

/// One model's row. `None` and empty mean unknown.
#[derive(Debug)]
pub struct Facts {
    pub window: u64,
    pub max_output: u64,
    /// USD per million tokens: input, cache read, cache write, output.
    pub rates: Option<(f64, f64, f64, f64)>,
    /// The last month its training data covers, as `2026-06` or `2026-06-30`.
    pub cutoff: &'static str,
    pub released: &'static str,
    pub reasons: bool,
    pub images: bool,
}

/// How much prompt and how many tools a model can handle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tier {
    /// Up to 4B parameters: a handful of tools and one plain page of rules.
    Tiny,
    /// Up to 14B: the plain rules, without the tools for running other models.
    Small,
    Full,
}

impl Tier {
    /// The tier of `model`, unless the config's `model_tier` names one.
    pub fn of(model: &str, configured: Option<&str>) -> Tier {
        match configured {
            Some("tiny") => return Tier::Tiny,
            Some("small") => return Tier::Small,
            Some("full") => return Tier::Full,
            _ => {}
        }
        match billions(model) {
            Some(b) if b <= 4.0 => Tier::Tiny,
            Some(b) if b <= 14.0 => Tier::Small,
            _ => Tier::Full,
        }
    }

    /// Whether a model of this tier is offered atom's built-in tool `name`.
    pub fn offers(self, name: &str) -> bool {
        match self {
            Tier::Tiny => matches!(name, "read" | "write" | "edit" | "grep" | "glob" | "bash" | "job"),
            Tier::Small => !matches!(name, "agent" | "task" | "swarm" | "peer" | "batch" | "make_tool" | "settings" | "present"),
            Tier::Full => true,
        }
    }
}

fn table() -> &'static HashMap<&'static str, Facts> {
    static TABLE: OnceLock<HashMap<&'static str, Facts>> = OnceLock::new();
    TABLE.get_or_init(|| include_str!("models.tsv").lines().filter_map(row).collect())
}

fn row(line: &'static str) -> Option<(&'static str, Facts)> {
    let mut cells = line.split('\t');
    let mut next = || cells.next().unwrap_or("");
    let (id, window, max_output) = (next(), next().parse().ok()?, next().parse().ok()?);
    let [input, read, write, output] = [next(), next(), next(), next()].map(|c| c.parse::<f64>().ok());
    // Without a listed cache price, cached tokens cost what input does.
    let rates = input.zip(output).map(|(i, o)| (i, read.unwrap_or(i), write.unwrap_or(i), o));
    let (cutoff, released, flags) = (next(), next(), next());
    Some((id, Facts { window, max_output, rates, cutoff, released, reasons: flags.contains('r'), images: flags.contains('v') }))
}

/// The spelling `models.tsv` uses: no provider, region, vendor or Bedrock
/// version, and dashes for `.`, `:` and `_`. `key` in scripts/models.py is its twin.
fn canon(model: &str) -> String {
    const REGIONS: [&str; 10] = ["us-gov.", "us.", "eu.", "ca.", "in.", "au.", "jp.", "apac.", "global.", "apne."];
    const VENDORS: [&str; 15] = [
        "anthropic.", "openai.", "amazon.", "meta.", "mistral.", "deepseek.", "qwen.", "zai.", "minimax.", "nvidia.", "google.",
        "moonshotai.", "moonshot.", "cohere.", "writer.",
    ];
    let low = crate::api::strip_provider(model).to_ascii_lowercase();
    let mut s = low.as_str();
    for prefixes in [&REGIONS[..], &VENDORS[..]] {
        s = prefixes.iter().find_map(|p| s.strip_prefix(p)).unwrap_or(s);
    }
    let s = s.strip_suffix("[1m]").unwrap_or(s);
    // Bedrock's "-v1:0".
    let digits = |t: &str| !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit());
    let s = match s.rsplit_once(':') {
        Some((left, minor)) if digits(minor) => match left.rsplit_once('-') {
            Some((name, major)) if digits(major.strip_prefix('v').unwrap_or(major)) => name,
            _ => s,
        },
        _ => s,
    };
    s.replace(['.', ':', '_'], "-")
}

/// The facts for a model id as any provider spells it.
pub fn facts(model: &str) -> Option<&'static Facts> {
    let table = table();
    let mut id = canon(model);
    loop {
        if let Some(f) = table.get(id.as_str()) {
            return Some(f);
        }
        // An alias of a snapshot: `claude-sonnet-4-5` for `claude-sonnet-4-5-20250929`.
        let dated = table.iter().filter(|(k, _)| k.strip_prefix(id.as_str()).is_some_and(is_date)).max_by_key(|(k, _)| **k);
        if let Some((_, f)) = dated {
            return Some(f);
        }
        let shorter = without_suffix(&id)?.len();
        id.truncate(shorter);
    }
}

/// `-20250929`, `-2025-09-29`.
fn is_date(s: &str) -> bool {
    s.starts_with("-20") && matches!(s.len(), 9 | 11) && s.bytes().filter(u8::is_ascii_digit).count() == 8
}

/// `id` without one ending that doesn't change which model it is.
fn without_suffix(id: &str) -> Option<&str> {
    const SAME: [&str; 8] = ["-free", "-beta", "-latest", "-preview", "-extended", "-nitro", "-floor", "-online"];
    SAME.iter().find_map(|s| id.strip_suffix(s)).or_else(|| {
        [9, 11].into_iter().filter_map(|n| id.len().checked_sub(n)).find(|&at| id.get(at..).is_some_and(is_date)).map(|at| &id[..at])
    })
}

/// Billions of parameters, when the name says: `qwen3.5:0.8b`, `gemma-4-e2b`, `mixtral-8x7b`.
pub fn billions(model: &str) -> Option<f64> {
    let low = model.to_ascii_lowercase();
    let named = low.split(['-', '_', ':', '/', '@']).find_map(|word| {
        let n = word.strip_suffix('b')?;
        let n = n.strip_prefix('e').unwrap_or(n);
        match n.split_once('x') {
            Some((experts, each)) => Some(experts.parse::<f64>().ok()? * each.parse::<f64>().ok()?),
            None => n.parse().ok(),
        }
    });
    named.or_else(|| ["tinyllama", "smollm", "phi-3-mini", "phi3-mini", "phi-4-mini", "phi4-mini"].iter().any(|t| low.contains(t)).then_some(4.0))
}

/// `$2/$10`: input and output price per million tokens.
fn price(f: &Facts) -> Option<String> {
    f.rates.map(|(input, _, _, output)| format!("${}/${}", round(input), round(output)))
}

fn round(n: f64) -> f64 {
    (n * 100.0).round() / 100.0
}

/// `id` and what helps to pick it for a job: ` ($2/$10, 1000k, reasons, images)`.
pub fn labelled(id: &str) -> String {
    let Some(f) = facts(id) else { return id.into() };
    let mut about: Vec<String> = price(f).into_iter().collect();
    about.push(format!("{}k", f.window / 1000));
    if f.reasons {
        about.push("reasons".into());
    }
    if f.images {
        about.push("images".into());
    }
    format!("{id} ({})", about.join(", "))
}

/// What a model should know about itself, as clauses that follow its name.
pub fn about(model: &str) -> String {
    let mut s = String::new();
    if let Some(b) = billions(model) {
        s += &format!(", {b}B parameters");
    }
    let Some(f) = facts(model) else { return s };
    if !f.released.is_empty() {
        s += &format!(", released {}", f.released);
    }
    s += &format!(", up to {}k tokens per reply", f.max_output / 1000);
    if let Some(p) = price(f) {
        s += &format!(", {p} per million tokens in/out");
    }
    s += if f.images { ", you can see images" } else { ", you can't see images" };
    if !f.cutoff.is_empty() {
        s += &format!(", training data up to {} (look up anything newer, such as library versions, instead of recalling it)", f.cutoff);
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_row_parses_under_the_spelling_canon_gives() {
        let lines = include_str!("models.tsv").lines().count();
        assert_eq!(table().len(), lines);
        for id in table().keys() {
            assert_eq!(canon(id), *id);
        }
    }

    #[test]
    fn a_model_is_found_however_a_provider_spells_it() {
        let opus = facts("claude-opus-4-6").unwrap() as *const Facts;
        for id in ["claude-opus-4.6", "anthropic/claude-opus-4.6", "openrouter:anthropic/claude-opus-4.6:free", "claude-opus-4-6[1m]", "Claude-Opus-4-6-20260204", "us.anthropic.claude-opus-4-6-v1:0"] {
            assert!(std::ptr::eq(facts(id).unwrap(), opus), "{id}");
        }
        assert_eq!(facts("claude-sonnet-4-5").unwrap().max_output, 64_000);
        assert!(facts("my-own-finetune").is_none());
        // A sibling is not a match.
        assert!(facts("claude-opus-4-6-someone-elses").is_none());
    }

    #[test]
    fn size_in_the_name_sets_the_tier() {
        for (id, b, tier) in [
            ("ollama:qwen3.5:0.8b", Some(0.8), Tier::Tiny),
            ("unsloth/Qwen3.5-0.8B-GGUF", Some(0.8), Tier::Tiny),
            ("local:/data/models/Qwen3.5-0.8B-Q4_K_M.gguf", Some(0.8), Tier::Tiny),
            ("gemma-4-e2b", Some(2.0), Tier::Tiny),
            ("llama3.1:8b-instruct-q4_K_M", Some(8.0), Tier::Small),
            ("mixtral-8x7b", Some(56.0), Tier::Full),
            ("gpt-oss-120b", Some(120.0), Tier::Full),
            ("gemma-4-26b-a4b", Some(26.0), Tier::Full),
            ("claude-opus-5-6", None, Tier::Full),
        ] {
            assert_eq!((billions(id), Tier::of(id, None)), (b, tier), "{id}");
        }
        assert_eq!(Tier::of("qwen3.5:0.8b", Some("full")), Tier::Full);
        assert_eq!(Tier::of("my-finetune", Some("tiny")), Tier::Tiny);
    }
}

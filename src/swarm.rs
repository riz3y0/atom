//! `/swarm TEXT`: the main agent leads others on one big job. It asks the user how many agents
//! may work at once, starts them with its usual `agent` and `task` tools, and works along.
//!
//! What is kept here is the number: no agent starts before the user has chosen it, and those
//! beyond it wait for a free place. It lasts until the job is over.
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::Duration;

const MAX_AGENTS: usize = 256;

/// How many agents the user agreed to.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Plan {
    /// No swarm: agents start freely.
    Open,
    /// None starts before the user has chosen.
    Due,
    Chosen(usize),
}

struct Crew {
    plan: Plan,
    /// Agents in the middle of a turn.
    at_work: usize,
}

struct Gate {
    crew: Mutex<Crew>,
    changed: Condvar,
}

static GATE: Gate = Gate::new();

/// A working agent's place; dropping it lets the next one start.
pub struct Place<'a>(&'a Gate);

impl Drop for Place<'_> {
    fn drop(&mut self) {
        self.0.crew().at_work -= 1;
        self.0.changed.notify_all();
    }
}

impl Gate {
    const fn new() -> Self {
        Gate { crew: Mutex::new(Crew { plan: Plan::Open, at_work: 0 }), changed: Condvar::new() }
    }

    fn crew(&self) -> MutexGuard<'_, Crew> {
        self.crew.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn set(&self, plan: Plan) {
        self.crew().plan = plan;
        self.changed.notify_all();
    }

    fn may_start(&self) -> Result<(), String> {
        match self.crew().plan {
            Plan::Due => Err(format!("The user hasn't chosen how many agents may work on this. {ASK}")),
            Plan::Chosen(1) => Err("The user chose one agent: do the job yourself.".into()),
            _ => Ok(()),
        }
    }

    fn place(&self, cancel: &AtomicBool) -> Option<Place<'_>> {
        let mut c = self.crew();
        while matches!(c.plan, Plan::Chosen(n) if c.at_work >= n) {
            if cancel.load(Relaxed) {
                return None;
            }
            c = self.changed.wait_timeout(c, Duration::from_millis(200)).unwrap_or_else(|e| e.into_inner()).0;
        }
        c.at_work += 1;
        Some(Place(self))
    }

    fn answered(&self, question: &str, options: &[String], answer: Option<&str>) -> Option<String> {
        if self.crew().plan != Plan::Due {
            return None;
        }
        let offered: Vec<(usize, &str)> = options.iter().filter_map(|o| Some((leading_number(o)?, o.as_str()))).collect();
        let about_agents = if options.is_empty() { question.to_lowercase().contains("agent") } else { offered.len() == options.len() };
        if !about_agents {
            return None;
        }
        let recommended = offered.iter().find(|o| o.1.contains("(recommended)")).or(offered.first()).map(|o| o.0);
        let (n, how) = match answer {
            Some(a) => match chosen(a, &offered, recommended) {
                Some(n) => (n, format!("The user answered: {a}")),
                None => return Some(format!("The user answered: {a}\nThat doesn't settle on a number. Take it into account and ask again; no agent can start before.")),
            },
            None => (recommended?, "The user closed the question without choosing, so your recommendation counts. Say so in your report.".to_string()),
        };
        let (n, clamped) = clamp(n);
        self.set(Plan::Chosen(n));
        Some(match n {
            1 => format!("{how}\nOne agent{clamped}: do the job yourself now."),
            n => format!("{how}\nAt most {n} agents work at once{clamped}, follow-ups included; more than that wait for a free place. Start them now, and work along."),
        })
    }

    fn next_prompt(&self, text: &str, busy: bool) {
        let plan = self.crew().plan;
        match plan {
            // The model asked in plain text, and this is the answer.
            Plan::Due => self.set(chosen(text, &[], None).map_or(Plan::Open, |n| Plan::Chosen(clamp(n).0))),
            Plan::Chosen(_) if !busy => self.set(Plan::Open),
            _ => {}
        }
    }
}

const ASK: &str = "Ask with the `ask` tool: how the job splits in one sentence, and 2 to 4 options that each start with the number, the best one first, like `6 agents (recommended): one per folder` and `1 agent: no merging`.";

/// `/swarm TEXT`: the prompt for the leader, and a note for the user when TEXT has the number
/// of agents already. Without one the leader has to ask before any agent starts.
pub fn begin(text: &str) -> Result<(String, Option<String>), String> {
    let (n, goal) = number_in_command(text);
    if goal.is_empty() {
        return Err("say what the swarm should do: /swarm TEXT, or /swarm 20 TEXT for at most 20 agents".into());
    }
    let n = n.map(clamp);
    GATE.set(n.as_ref().map_or(Plan::Due, |c| Plan::Chosen(c.0)));
    let note = n.as_ref().map(|(n, clamped)| match n {
        1 => format!("1 agent: the model does it itself{clamped}"),
        n => format!("at most {n} agents at once{clamped}"),
    });
    Ok((lead(goal, n.map(|c| c.0)), note))
}

fn lead(goal: &str, agents: Option<usize>) -> String {
    let how = match agents {
        Some(1) => return format!("{goal}\n\n[The user wants one agent on this: do it yourself, without others.]"),
        Some(n) => format!("The user set the number: at most {n} agents at once. Look around just enough to split the work well."),
        None => format!("First look around just enough to see how the work splits. Then let the user choose how many agents work at once. {ASK} Recommend the number that finishes best and soonest: count the pieces that can really go on at the same time, not what is possible. Shared files, a slow build and merging limit it; often 1 (you alone) or 2 is best."),
    };
    format!(
        "Lead a team of agents on this: {goal}\n\n{how}\n\
         Start them with your `agent` tool: a piece of its own for each, a result you can check, the goal, paths and conventions it needs, and no file that another one edits.\n\
         You work along: keep a real piece for yourself and do it while they run. Read each report as it comes in, look at the changes, and correct an agent early with `redirect`. When only pieces are left that you have to wait for, give them to `task` calls in the foreground, several in one response, instead of leaving work in the background and ending your turn.\n\
         Check the whole outcome yourself before you report."
    )
}

/// Whether another agent may be started at all right now, or what to do instead.
pub fn may_start() -> Result<(), String> {
    GATE.may_start()
}

/// Waits until one more agent may work; None if it was cancelled before that.
pub fn place(cancel: &AtomicBool) -> Option<Place<'static>> {
    GATE.place(cancel)
}

/// What the `ask` tool returns if this was the question for the number of agents.
pub fn answered(question: &str, options: &[String], answer: Option<&str>) -> Option<String> {
    GATE.answered(question, options, answer)
}

/// The user sends something new: the number was for the last job, unless agents still work on it.
pub fn next_prompt(text: &str, busy: bool) {
    GATE.next_prompt(text, busy);
}

/// Forgets the number (exit, /clear, another session).
pub fn clear() {
    GATE.set(Plan::Open);
}

pub fn status() -> String {
    let c = GATE.crew();
    match c.plan {
        Plan::Open => "no swarm at work".into(),
        Plan::Due => "swarm: the number of agents isn't chosen yet".into(),
        Plan::Chosen(n) => format!("swarm: {} at work, at most {n} at once", c.at_work),
    }
}

/// The number within what is possible, and a remark if that changed it.
fn clamp(n: usize) -> (usize, String) {
    let to = n.clamp(1, MAX_AGENTS);
    (to, if to == n { String::new() } else { format!(" ({n} isn't possible: 1 to {MAX_AGENTS})") })
}

/// A word that is a whole number, whatever punctuation is around it.
fn number(word: &str) -> Option<usize> {
    let w = word.trim_matches(|c: char| ".,;:!?()\"'~".contains(c)).replace(',', "");
    // Digits that don't fit are still a number, only far too large.
    (!w.is_empty() && w.bytes().all(|b| b.is_ascii_digit())).then(|| w.parse().unwrap_or(usize::MAX))
}

fn bare(word: &str) -> String {
    word.trim_matches(|c: char| !c.is_alphanumeric()).to_lowercase()
}

fn means_agents(word: &str) -> bool {
    matches!(bare(word).as_str(), "agent" | "agents" | "worker" | "workers" | "subagent" | "subagents")
}

/// The number of an option like `6 agents: one per folder`.
fn leading_number(option: &str) -> Option<usize> {
    let mut words = option.split_whitespace();
    let n = number(words.next()?)?;
    means_agents(words.next()?).then_some(n)
}

/// The number of agents in `20 migrate …`, `20 agents: migrate …` or `migrate … with 20 agents`,
/// and the job, without a leading `20 agents`.
fn number_in_command(text: &str) -> (Option<usize>, &str) {
    let text = text.trim();
    let (first, rest) = text.split_once(char::is_whitespace).unwrap_or((text, ""));
    let rest = rest.trim_start();
    if let Some(n) = number(first) {
        let (second, after) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
        if means_agents(second) {
            return (Some(n), after.trim_start());
        }
        // A year, say, is no number of agents. A smaller one may still count something in the
        // job (`3 bugs to fix`), so the job keeps it.
        if (1..=1000).contains(&n) {
            return (Some(n), if rest.is_empty() { rest } else { text });
        }
    }
    let words: Vec<&str> = text.split_whitespace().collect();
    let said = words.windows(3).find_map(|w| number(w[1]).filter(|_| means_agents(w[2]) && matches!(bare(w[0]).as_str(), "with" | "use" | "using")));
    (said, text)
}

/// The number an answer means, if it surely means one: a picked option, `20`, `use 20 please`,
/// `20 agents, but leave the docs`. Anything else is for the leader to understand.
fn chosen(answer: &str, options: &[(usize, &str)], recommended: Option<usize>) -> Option<usize> {
    let answer = answer.trim();
    if let Some((n, _)) = options.iter().find(|(_, o)| o.trim() == answer) {
        return Some(*n);
    }
    let words: Vec<&str> = answer.split_whitespace().collect();
    let filler = |w: &str| {
        ["", "use", "take", "go", "with", "just", "make", "it", "let's", "lets", "do", "try", "ok", "okay", "yes", "please", "i", "want", "thanks"].contains(&bare(w).as_str()) || means_agents(w)
    };
    let numbers: Vec<usize> = words.iter().filter_map(|w| number(w)).collect();
    match numbers[..] {
        [] if matches!(bare(answer).as_str(), "recommended" | "the recommended one" | "yes" | "ok" | "okay" | "default") => recommended,
        [n] => {
            let named = words.windows(2).any(|w| number(w[0]).is_some() && means_agents(w[1]));
            let unsure = |w: &&str| ["not", "no", "don't", "dont", "than", "under", "over", "or", "why", "most", "least"].contains(&bare(w).as_str()) || w.contains('?');
            (words.iter().all(|w| number(w).is_some() || filler(w)) || named && !words.iter().any(|w| unsure(&w))).then_some(n)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    fn options() -> Vec<String> {
        ["6 agents: one per folder", "20 agents (recommended): one per module / file", "1 agent: no merging"].map(String::from).to_vec()
    }

    #[test]
    fn only_a_clear_answer_is_a_number() {
        let all = options();
        let o: Vec<(usize, &str)> = all.iter().map(|o| (leading_number(o).unwrap(), o.as_str())).collect();
        for (answer, n) in [
            (o[0].1, Some(6)), (o[1].1, Some(20)), (o[2].1, Some(1)),
            ("20", Some(20)), (" 20 agents ", Some(20)), ("use 20 please", Some(20)), ("Let's go with 12.", Some(12)), ("1,000", Some(1000)),
            ("30 agents, but leave the docs alone", Some(30)), ("recommended", Some(20)), ("99999999999999999999999", Some(usize::MAX)),
            ("split it by file", None), ("option 2", None), ("20 minutes at most", None), ("not 20 agents", None), ("why 20 agents?", None),
            ("10 or 20", None), ("fewer than 20 agents", None), ("20-30", None),
        ] {
            assert_eq!(chosen(answer, &o, Some(20)), n, "{answer:?}");
        }
    }

    #[test]
    fn no_agent_starts_before_the_choice() {
        let (g, o) = (Gate::new(), options());
        assert!(g.may_start().is_ok(), "agents without a swarm");
        assert_eq!(g.answered("How many agents?", &o, Some("20")), None, "nobody waits for a number");

        g.set(Plan::Due);
        assert!(g.may_start().unwrap_err().contains("`ask` tool"));
        assert_eq!(g.answered("Which color?", &["red".into(), "2 blues".into()], Some("red")), None, "another question");
        assert!(g.answered("How many agents?", &o, Some("split it by file")).unwrap().contains("split it by file"));
        assert!(g.may_start().is_err(), "words settle nothing");
        assert!(g.answered("How many agents?", &o, Some("use 12")).unwrap().contains("At most 12"));
        assert!(g.may_start().is_ok());

        g.set(Plan::Due);
        assert!(g.answered("How many agents?", &o, None).unwrap().contains("closed the question"));
        assert_eq!(g.crew().plan, Plan::Chosen(20), "the recommended one, wherever it stands");

        g.set(Plan::Due);
        assert_eq!(g.answered("How many agents?", &[], None), None, "nothing was recommended");
        assert!(g.answered("How many agents?", &[], Some("5000")).unwrap().contains("5000 isn't possible"));
        assert_eq!(g.crew().plan, Plan::Chosen(MAX_AGENTS));

        g.set(Plan::Due);
        assert!(g.answered("How many agents?", &o, Some(&o[2])).unwrap().contains("yourself"));
        assert!(g.may_start().unwrap_err().contains("yourself"));
    }

    #[test]
    fn the_number_lasts_as_long_as_the_job() {
        let g = Gate::new();
        g.set(Plan::Chosen(3));
        g.next_prompt("also fix the docs", true);
        assert_eq!(g.crew().plan, Plan::Chosen(3), "its agents are still at work");
        g.next_prompt("something else", false);
        assert_eq!(g.crew().plan, Plan::Open);
        g.set(Plan::Due);
        g.next_prompt("4 agents please", false);
        assert_eq!(g.crew().plan, Plan::Chosen(4), "answered in the chat");
        g.set(Plan::Due);
        g.next_prompt("never mind", false);
        assert_eq!(g.crew().plan, Plan::Open);
    }

    #[test]
    fn more_agents_than_the_number_wait_for_a_place() {
        let g = Gate::new();
        g.set(Plan::Chosen(3));
        let (now, most, go) = (AtomicUsize::new(0), AtomicUsize::new(0), AtomicBool::new(false));
        std::thread::scope(|s| {
            for _ in 0..12 {
                s.spawn(|| {
                    let _place = g.place(&go).unwrap();
                    most.fetch_max(now.fetch_add(1, Relaxed) + 1, Relaxed);
                    std::thread::sleep(Duration::from_millis(5));
                    now.fetch_sub(1, Relaxed);
                });
            }
        });
        assert!(most.load(Relaxed) <= 3 && g.crew().at_work == 0);

        let held: Vec<Place> = (0..3).map(|_| g.place(&go).unwrap()).collect();
        assert!(g.place(&AtomicBool::new(true)).is_none(), "stopped while it waited");
        drop(held);
        assert!(g.place(&go).is_some());
    }

    #[test]
    fn a_number_in_the_command_is_taken() {
        for (text, n, goal) in [
            ("20 migrate the tests", Some(20), "20 migrate the tests"),
            ("3 bugs to fix", Some(3), "3 bugs to fix"),
            ("20 agents: migrate", Some(20), "migrate"),
            ("5000 agents migrate", Some(5000), "migrate"),
            ("migrate it with 20 agents", Some(20), "migrate it with 20 agents"),
            ("migrate all 20 modules", None, "migrate all 20 modules"),
            ("make the pool take 20 workers", None, "make the pool take 20 workers"),
            ("2026 roadmap research", None, "2026 roadmap research"),
            ("20", Some(20), ""),
        ] {
            assert_eq!(number_in_command(text), (n, goal), "{text}");
        }
        assert_eq!((clamp(5000).0, clamp(0).0, clamp(7)), (MAX_AGENTS, 1, (7, String::new())));
        assert!(lead("x", None).contains("`ask`") && lead("x", Some(9)).contains("at most 9") && lead("x", Some(1)).contains("yourself"));
    }
}

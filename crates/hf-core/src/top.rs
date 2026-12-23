//! `HF_SCHED=top`: every five seconds, print which threads used the time.
//!
//! One thread runs at a time, so whatever one of them takes, all others wait
//! for: the longest turn matters as much as the sum. (`*`: an urgent thread.)

use std::collections::HashMap;
use std::time::{Duration, Instant};

const EVERY: Duration = Duration::from_secs(5);
const SHOWN: usize = 14;

#[derive(Default)]
struct Used {
    who: String,
    urgent: bool,
    turns: u32,
    sum: Duration,
    longest: Duration,
}

pub struct Top {
    names: HashMap<u64, String>,
    used: HashMap<u64, Used>,
    idle: Duration,
    /// The thread that has the turn, and since when.
    now: Option<(u64, Instant)>,
    printed: Instant,
}

impl Top {
    pub fn new() -> Option<Self> {
        let on = std::env::var("HF_SCHED").is_ok_and(|v| v == "top");
        on.then(|| Self { names: HashMap::new(), used: HashMap::new(), idle: Duration::ZERO, now: None, printed: Instant::now() })
    }

    /// Thread `tid` called itself `name`.
    pub fn name(&mut self, tid: u64, name: &[u8]) {
        let end = name.iter().position(|&c| c == 0).unwrap_or(name.len());
        self.names.insert(tid, String::from_utf8_lossy(&name[..end]).into_owned());
    }

    /// The turn of the running thread is over: the scheduler looks for the next.
    pub fn stop(&mut self) {
        if let Some((tid, t0)) = self.now.take() {
            let took = t0.elapsed();
            let u = self.used.entry(tid).or_default();
            u.turns += 1;
            u.sum += took;
            u.longest = u.longest.max(took);
        }
    }

    pub fn start(&mut self, tid: u64, exe: &str, urgent: bool) {
        let u = self.used.entry(tid).or_default();
        if u.who.is_empty() {
            let name = self.names.get(&tid).map_or("", |s| s.as_str());
            u.who = format!("{} {tid} {name}", exe.rsplit('/').next().unwrap_or(""));
        }
        u.urgent = urgent;
        self.now = Some((tid, Instant::now()));
    }

    pub fn idled(&mut self, d: Duration) {
        self.idle += d;
    }

    /// The report, when it is time for one.
    pub fn report(&mut self) -> Option<String> {
        let span = self.printed.elapsed();
        if span < EVERY {
            return None;
        }
        self.printed = Instant::now();
        let mut v: Vec<Used> = std::mem::take(&mut self.used).into_values().collect();
        let sum: Duration = v.iter().map(|u| u.sum).sum();
        let pct = |d: Duration| 100.0 * d.as_secs_f64() / span.as_secs_f64();
        let mut s = format!("[top] threads {:.0}%, idle {:.0}%, switching {:.0}%", pct(sum), pct(self.idle), pct(span.saturating_sub(sum + self.idle)));
        self.idle = Duration::ZERO;
        let line = |u: &Used| {
            let star = if u.urgent { "*" } else { " " };
            format!("\n[top] {:5.1}% {:6} turns, longest {:6.1} ms {star}{}", pct(u.sum), u.turns, u.longest.as_secs_f64() * 1e3, u.who)
        };
        v.sort_by_key(|u| std::cmp::Reverse(u.sum));
        v.iter().enumerate().filter(|(i, u)| *i < SHOWN || u.urgent).for_each(|(_, u)| s += &line(u));
        s += "\n[top] the longest turns:";
        v.sort_by_key(|u| std::cmp::Reverse(u.longest));
        v.iter().take(5).for_each(|u| s += &line(u));
        Some(s)
    }
}

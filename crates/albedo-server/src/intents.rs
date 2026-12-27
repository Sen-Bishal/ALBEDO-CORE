//! One submit, one run, for an app with no database.
//!
//! Every form carries an intent that names the submission. With a database the
//! claim on it is a row, committed with what the action wrote
//! (`aperture::admission`). An app that keeps nothing here still must not charge
//! a card twice for a double click, so this process remembers each intent and
//! answers a repeat with the first run's result.
//!
//! A restart forgets. A submit repeated across one runs again, and its calls
//! carry the same `Idempotency-Key`, which is what the service on the other end
//! deduplicates by.

use dom_render_compiler::ir::opcode::Instruction;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// How long a finished submit answers its repeats.
const REMEMBERED: Duration = Duration::from_secs(10 * 60);
/// The most finished submits remembered. Past it the oldest is forgotten.
const MOST: usize = 4096;

/// What a finished run answered with.
#[derive(Clone, Debug, PartialEq)]
pub struct Answer {
    /// The instructions the action returned.
    pub instructions: Arc<[Instruction]>,
    /// Its `Set-Cookie` lines.
    pub cookies: Vec<String>,
}

#[derive(Debug)]
struct Entry {
    digest: String,
    /// `None` while the first run is still going.
    answer: Option<Answer>,
}

#[derive(Debug, Default)]
struct Seen {
    by_intent: HashMap<String, Entry>,
    /// Finished intents, oldest first.
    finished: VecDeque<(Instant, String)>,
}

/// The intents this process has seen.
#[derive(Clone, Debug, Default)]
pub struct Intents(Arc<Mutex<Seen>>);

/// What to do with a submit.
#[derive(Debug)]
pub enum Verdict {
    /// Run it, and tell the claim how it went.
    Run(Claim),
    /// It already ran.
    Ran(Answer),
    /// The first run has not finished.
    Running,
    /// The intent was used for a different request.
    Mismatch,
}

/// The right to run one intent. Dropped unfinished — the body failed, or its
/// caller went away — it leaves the intent free to be tried again.
#[derive(Debug)]
pub struct Claim {
    intents: Intents,
    intent: String,
    finished: bool,
}

impl Intents {
    fn lock(&self) -> MutexGuard<'_, Seen> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Claim `intent` for a request whose content is `digest`.
    #[must_use]
    pub fn claim(&self, intent: &str, digest: &str, now: Instant) -> Verdict {
        let mut seen = self.lock();
        while let Some((at, _)) = seen.finished.front() {
            if seen.finished.len() <= MOST && now.saturating_duration_since(*at) < REMEMBERED {
                break;
            }
            if let Some((_, old)) = seen.finished.pop_front() {
                seen.by_intent.remove(&old);
            }
        }
        match seen.by_intent.get(intent) {
            Some(entry) if entry.digest != digest => Verdict::Mismatch,
            Some(Entry {
                answer: Some(answer),
                ..
            }) => Verdict::Ran(answer.clone()),
            Some(_) => Verdict::Running,
            None => {
                seen.by_intent.insert(
                    intent.to_string(),
                    Entry {
                        digest: digest.to_string(),
                        answer: None,
                    },
                );
                Verdict::Run(Claim {
                    intents: self.clone(),
                    intent: intent.to_string(),
                    finished: false,
                })
            }
        }
    }
}

impl Claim {
    /// The run finished with `answer`; a repeat gets it from now on.
    pub fn finish(mut self, answer: Answer, now: Instant) {
        self.finished = true;
        let mut seen = self.intents.lock();
        if let Some(entry) = seen.by_intent.get_mut(&self.intent) {
            entry.answer = Some(answer);
            seen.finished.push_back((now, self.intent.clone()));
        }
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        if !self.finished {
            self.intents.lock().by_intent.remove(&self.intent);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn answer(cookie: &str) -> Answer {
        Answer {
            instructions: Arc::from(Vec::new()),
            cookies: vec![cookie.to_string()],
        }
    }

    fn run(intents: &Intents, intent: &str, now: Instant) -> Claim {
        match intents.claim(intent, "d", now) {
            Verdict::Run(claim) => claim,
            other => panic!("{intent}: {other:?}"),
        }
    }

    #[test]
    fn a_repeat_gets_the_first_answer_and_a_failure_may_be_tried_again() {
        let (intents, now) = (Intents::default(), Instant::now());
        let first = run(&intents, "a", now);
        assert!(matches!(intents.claim("a", "d", now), Verdict::Running));
        assert!(matches!(
            intents.claim("a", "other", now),
            Verdict::Mismatch
        ));
        first.finish(answer("x=1"), now);
        match intents.claim("a", "d", now) {
            Verdict::Ran(seen) => assert_eq!(seen, answer("x=1")),
            other => panic!("{other:?}"),
        }
        // A run that never finished leaves nothing behind.
        drop(run(&intents, "b", now));
        drop(run(&intents, "b", now));
        // And an answer is not kept for ever.
        drop(run(&intents, "a", now + REMEMBERED));
    }

    #[test]
    fn what_is_remembered_is_bounded() {
        let (intents, now) = (Intents::default(), Instant::now());
        for n in 0..MOST + 50 {
            run(&intents, &n.to_string(), now).finish(answer("x=1"), now);
        }
        drop(run(&intents, "last", now));
        let seen = intents.lock();
        assert!(seen.by_intent.len() <= MOST && seen.finished.len() <= MOST);
    }
}

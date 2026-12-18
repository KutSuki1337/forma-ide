//! Budgeted traversal of regex-automata's ordered Thompson program. No parser,
//! backtracking paths, capture storage, determinization, or unbounded caches.
//! At any byte, equivalent (state, position) paths have the same continuation:
//! keep only the first, which has higher priority. This yields the upstream
//! leftmost-first order, with actual cancellation inside a single search.
use super::RegexError;
use regex_automata::{
    nfa::thompson::{State, NFA},
    util::primitives::StateID,
};
use std::ops::Range;

// One global ceiling for the entire query, not for each result. A greedy
// branch that repeatedly looks far ahead can otherwise cause quadratic work.
const WORK_LIMIT: u32 = 48 * 1024 * 1024;
const CHECK_EVERY: u32 = 1_024;

struct Work<F> {
    cancel: F,
    left: u32,
    unchecked: u32,
}
impl<F: Fn() -> bool> Work<F> {
    #[inline]
    fn charge(&mut self, units: u32) -> Result<(), RegexError> {
        if self.unchecked + units >= CHECK_EVERY || units > self.left {
            if (self.cancel)() {
                return Err(RegexError::Cancelled);
            }
            self.unchecked = 0;
        } else {
            self.unchecked += units;
        }
        self.left = self.left.checked_sub(units).ok_or(RegexError::WorkLimit)?;
        Ok(())
    }

    fn active(&self) -> Result<(), RegexError> {
        if (self.cancel)() {
            Err(RegexError::Cancelled)
        } else {
            Ok(())
        }
    }
}

#[derive(Clone, Copy)]
struct Thread {
    state: StateID,
    origin: usize,
}
impl Thread {
    fn at(self, state: StateID) -> Self {
        Self { state, ..self }
    }
}

struct Runner<'a> {
    nfa: &'a NFA,
    hay: &'a str,
    visited: Vec<u32>,
    generation: u32,
    here: Vec<Thread>,
    next: Vec<Thread>,
    pending: Vec<Thread>,
}
impl<'a> Runner<'a> {
    fn new(nfa: &'a NFA, hay: &'a str) -> Self {
        let states = nfa.states().len();
        Self {
            nfa,
            hay,
            visited: vec![0; states],
            generation: 0,
            here: Vec::new(),
            next: Vec::new(),
            pending: Vec::new(),
        }
    }

    fn first(
        &mut self,
        start: usize,
        work: &mut Work<impl Fn() -> bool>,
    ) -> Result<Option<Range<usize>>, RegexError> {
        let mut best = None;
        self.here.clear();
        self.next.clear();
        self.pending.clear();
        let anchored = self.nfa.is_always_start_anchored();
        if anchored && start != 0 {
            return Ok(None);
        }
        for byte in start..=self.hay.len() {
            work.charge(1)?;
            // Every generation consumes a unit, so this cannot wrap under the
            // cumulative budget, even with multiple calls on the same prefix.
            self.generation += 1;
            if best.is_none() && (!anchored || byte == 0) && self.hay.is_char_boundary(byte) {
                self.here.push(Thread {
                    state: self.nfa.start_anchored(),
                    origin: byte,
                });
            }
            let ch = self.hay.as_bytes().get(byte).copied();
            'priority: for &seed in &self.here {
                self.pending.push(seed);
                while let Some(path) = self.pending.pop() {
                    work.charge(1)?;
                    let visited = &mut self.visited[path.state.as_usize()];
                    if *visited == self.generation {
                        continue;
                    }
                    *visited = self.generation;
                    let next = match self.nfa.state(path.state) {
                        State::Match { .. } => {
                            if !self.hay.is_char_boundary(byte) {
                                return Err(RegexError::Engine);
                            }
                            best = Some(path.origin..byte);
                            // Consume only paths already queued at this byte:
                            // they can beat this candidate; all later seeds and
                            // pending alternatives lose regardless of length.
                            self.pending.clear();
                            break 'priority;
                        }
                        State::Fail => None,
                        State::ByteRange { trans } => {
                            ch.filter(|&b| trans.matches_byte(b)).map(|_| trans.next)
                        }
                        State::Sparse(trans) => {
                            let table = trans.transitions.as_ref();
                            match ch {
                                Some(b) if table.len() > 8 => {
                                    // Sparse transitions are non-overlapping
                                    // and sorted. Bound probes per state even
                                    // for a class with many disjoint ranges.
                                    work.charge(table.len().ilog2() + 1)?;
                                    let i = table.partition_point(|t| t.end < b);
                                    table.get(i).filter(|t| t.start <= b).map(|t| t.next)
                                }
                                Some(b) => {
                                    work.charge(table.len() as u32)?;
                                    trans.matches_byte(b)
                                }
                                None => None,
                            }
                        }
                        State::Dense(trans) => ch.and_then(|b| trans.matches_byte(b)),
                        State::Look { look, next } => {
                            if self
                                .nfa
                                .look_matcher()
                                .matches(*look, self.hay.as_bytes(), byte)
                            {
                                self.pending.push(path.at(*next));
                            }
                            None
                        }
                        State::Capture { next, .. } => {
                            self.pending.push(path.at(*next));
                            None
                        }
                        State::BinaryUnion { alt1, alt2 } => {
                            self.pending.push(path.at(*alt2));
                            self.pending.push(path.at(*alt1));
                            None
                        }
                        State::Union { alternates } => {
                            work.charge(alternates.len() as u32)?;
                            self.pending
                                .extend(alternates.iter().rev().map(|&s| path.at(s)));
                            None
                        }
                    };
                    if let Some(state) = next {
                        self.next.push(path.at(state));
                    }
                }
            }
            if self.next.is_empty() && (best.is_some() || anchored) {
                break;
            }
            std::mem::swap(&mut self.here, &mut self.next);
            self.next.clear();
        }
        Ok(best)
    }
}

pub(super) fn find(
    nfa: &NFA,
    text: &str,
    limit: usize,
    cancel: impl Fn() -> bool,
) -> Result<(Vec<Range<u64>>, bool), RegexError> {
    scan(
        nfa,
        text,
        limit,
        Work {
            cancel,
            left: WORK_LIMIT,
            unchecked: 0,
        },
    )
}

fn scan(
    nfa: &NFA,
    text: &str,
    limit: usize,
    mut work: Work<impl Fn() -> bool>,
) -> Result<(Vec<Range<u64>>, bool), RegexError> {
    work.active()?;
    let mut runner = Runner::new(nfa, text);
    let mut ranges: Vec<Range<u64>> = Vec::new();
    let mut from = 0;
    while let Some(hit) = runner.first(from, &mut work)? {
        let end = hit.end;
        let empty = hit.is_empty();
        // If a nonempty result ended here, suppress the immediately adjacent
        // empty match in the same position, just like Unicode regex FindIter.
        if !empty || ranges.last().is_none_or(|old| old.end != end as u64) {
            if ranges.len() == limit {
                work.active()?;
                return Ok((ranges, true));
            }
            ranges.push(hit.start as u64..end as u64);
        }
        if end == text.len() {
            break;
        }
        from = if empty {
            // The origin and result end were both verified character edges.
            end + text[end..]
                .chars()
                .next()
                .ok_or(RegexError::Engine)?
                .len_utf8()
        } else {
            end
        };
    }
    work.active()?;
    Ok((ranges, false))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn cancel_during_first_nonmatching_attempt_not_just_between_results() {
        let nfa = NFA::new(r"(a+)+b").unwrap();
        let text = "a".repeat(1 << 20);
        let checks = Cell::new(0);
        let got = find(&nfa, &text, 1, || {
            checks.set(checks.get() + 1);
            checks.get() == 5
        });
        assert_eq!(got, Err(RegexError::Cancelled));
        assert_eq!(checks.get(), 5);
    }

    #[test]
    fn cumulative_budget_applies_even_when_previous_matches_were_successful() {
        let nfa = NFA::new("abc").unwrap();
        let got = scan(
            &nfa,
            &"abc".repeat(256),
            256,
            Work {
                cancel: || false,
                left: 64,
                unchecked: 0,
            },
        );
        assert_eq!(got, Err(RegexError::WorkLimit));
    }
}

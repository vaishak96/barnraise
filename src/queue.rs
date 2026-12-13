//! The job queue at the core of the pool.
//!
//! Every request becomes a [`Job`]. When no member can take it right now, it waits here
//! instead of failing. Waiting jobs are served fair-share across API keys (round-robin, one
//! job per key per turn, so a key with 100 queued jobs cannot starve a key with 1) and in
//! arrival order within a key. The queue is in memory: it is not persisted.

use std::collections::{BTreeMap, VecDeque};
use std::time::{Duration, Instant};
use tokio::sync::oneshot;

/// What a job needs from the cluster. New kinds (embeddings, batch, eval, pod jobs) are new
/// variants plus a match arm in [`Job::model`] and [`Job::kind`]; the queue itself, the
/// fairness rule and the expiry rule do not change.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Job {
    /// A chat completion for `model`. `keep_local` limits it to the operator's own machines.
    Chat {
        model: String,
        keep_local: bool,
        /// Conversation key: prefer the member that served it last.
        affinity: Option<String>,
        /// How many tokens the answer is expected to have (for placing it on the right machine).
        out_tokens: u32,
        /// Prompt plus answer tokens (how much memory the request needs beyond the weights).
        ctx_tokens: u32,
    },
}

impl Job {
    pub fn model(&self) -> &str {
        match self {
            Job::Chat { model, .. } => model,
        }
    }

    pub fn keep_local(&self) -> bool {
        match self {
            Job::Chat { keep_local, .. } => *keep_local,
        }
    }

    pub fn kind(&self) -> &'static str {
        match self {
            Job::Chat { .. } => "chat",
        }
    }
}

/// One waiting job. `G` is what the dispatcher hands it when a place frees up.
pub struct Waiter<G> {
    pub id: u64,
    pub key: i64,
    pub job: Job,
    pub since: Instant,
    pub tx: oneshot::Sender<G>,
}

pub struct Queue<G> {
    per_key: BTreeMap<i64, VecDeque<Waiter<G>>>,
    /// The key served last: the next turn starts after it.
    last_key: Option<i64>,
    next_id: u64,
}

impl<G> Default for Queue<G> {
    fn default() -> Self {
        Queue {
            per_key: BTreeMap::new(),
            last_key: None,
            next_id: 1,
        }
    }
}

/// The key already has its cap of jobs waiting.
#[derive(Debug, PartialEq, Eq)]
pub struct Full;

/// Per-key view for the dashboard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyDepth {
    pub key: i64,
    pub depth: usize,
    pub oldest: Duration,
}

impl<G> Queue<G> {
    pub fn depth(&self, key: i64) -> usize {
        self.per_key.get(&key).map_or(0, VecDeque::len)
    }

    pub fn len(&self) -> usize {
        self.per_key.values().map(VecDeque::len).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.per_key.is_empty()
    }

    /// Add a job unless `key` already has `cap` waiting.
    pub fn push(
        &mut self,
        key: i64,
        job: Job,
        now: Instant,
        cap: usize,
    ) -> Result<(u64, oneshot::Receiver<G>), Full> {
        if self.depth(key) >= cap {
            return Err(Full);
        }
        let (tx, rx) = oneshot::channel();
        let id = self.next_id;
        self.next_id += 1;
        self.per_key.entry(key).or_default().push_back(Waiter {
            id,
            key,
            job,
            since: now,
            tx,
        });
        Ok((id, rx))
    }

    pub fn remove(&mut self, id: u64) -> Option<Waiter<G>> {
        let key = self
            .per_key
            .iter()
            .find(|(_, q)| q.iter().any(|w| w.id == id))
            .map(|(k, _)| *k)?;
        let q = self.per_key.get_mut(&key)?;
        let i = q.iter().position(|w| w.id == id)?;
        let w = q.remove(i);
        if q.is_empty() {
            self.per_key.remove(&key);
        }
        w
    }

    /// Pick the next job to serve: keys take turns, starting after the key served last, and
    /// within a key the oldest job that `grant` can place goes first. `grant` returns what to
    /// hand over, or `None` when the job cannot be placed right now.
    pub fn grant_next(
        &mut self,
        mut grant: impl FnMut(&Job) -> Option<G>,
    ) -> Option<(Waiter<G>, G)> {
        let keys: Vec<i64> = self.per_key.keys().copied().collect();
        let start = self
            .last_key
            .and_then(|l| keys.iter().position(|k| *k > l))
            .unwrap_or(0);
        for k in keys.iter().cycle().skip(start).take(keys.len()) {
            let q = self.per_key.get_mut(k)?;
            for i in 0..q.len() {
                if let Some(g) = grant(&q[i].job) {
                    let w = q.remove(i)?;
                    if q.is_empty() {
                        self.per_key.remove(k);
                    }
                    self.last_key = Some(*k);
                    return Some((w, g));
                }
            }
        }
        None
    }

    /// Every waiting job, for the pod's view of how long people wait.
    pub fn waiting(&self) -> impl Iterator<Item = &Waiter<G>> {
        self.per_key.values().flatten()
    }

    pub fn snapshot(&self, now: Instant) -> Vec<KeyDepth> {
        self.per_key
            .iter()
            .map(|(k, q)| KeyDepth {
                key: *k,
                depth: q.len(),
                oldest: q
                    .front()
                    .map_or(Duration::ZERO, |w| now.duration_since(w.since)),
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chat(m: &str) -> Job {
        Job::Chat {
            model: m.into(),
            keep_local: false,
            affinity: None,
            out_tokens: 200,
            ctx_tokens: 200,
        }
    }

    fn drain(q: &mut Queue<u32>, can: impl Fn(&Job) -> bool) -> Vec<(i64, u64)> {
        let mut out = vec![];
        while let Some((w, _)) = q.grant_next(|j| can(j).then_some(0)) {
            out.push((w.key, w.id));
        }
        out
    }

    #[test]
    fn fifo_within_a_key() {
        let mut q = Queue::<u32>::default();
        let now = Instant::now();
        let ids: Vec<u64> = (0..3)
            .map(|_| q.push(1, chat("m"), now, 10).unwrap().0)
            .collect();
        assert_eq!(
            drain(&mut q, |_| true)
                .iter()
                .map(|x| x.1)
                .collect::<Vec<_>>(),
            ids
        );
    }

    #[test]
    fn keys_take_turns_so_a_heavy_key_cannot_starve_a_light_one() {
        let mut q = Queue::<u32>::default();
        let now = Instant::now();
        for _ in 0..6 {
            q.push(1, chat("m"), now, 10).unwrap();
        }
        for _ in 0..2 {
            q.push(2, chat("m"), now, 10).unwrap();
        }
        let keys: Vec<i64> = drain(&mut q, |_| true).iter().map(|x| x.0).collect();
        assert_eq!(keys, [1, 2, 1, 2, 1, 1, 1, 1]);
    }

    #[test]
    fn a_job_that_cannot_be_placed_does_not_block_the_ones_behind_it() {
        let mut q = Queue::<u32>::default();
        let now = Instant::now();
        q.push(1, chat("big"), now, 10).unwrap();
        let (b, _) = q.push(1, chat("small"), now, 10).unwrap();
        let got = drain(&mut q, |j| j.model() == "small");
        assert_eq!(got, [(1, b)]);
        assert_eq!(q.len(), 1);
    }

    #[test]
    fn per_key_cap_and_removal() {
        let mut q = Queue::<u32>::default();
        let now = Instant::now();
        let (id, _rx) = q.push(1, chat("m"), now, 2).unwrap();
        q.push(1, chat("m"), now, 2).unwrap();
        assert!(q.push(1, chat("m"), now, 2).is_err());
        assert!(q.push(2, chat("m"), now, 2).is_ok(), "the cap is per key");
        assert!(q.remove(id).is_some() && q.remove(id).is_none());
        assert_eq!(q.depth(1), 1);
        let snap = q.snapshot(now + Duration::from_secs(3));
        assert_eq!(
            snap[0],
            KeyDepth {
                key: 1,
                depth: 1,
                oldest: Duration::from_secs(3)
            }
        );
    }

    #[test]
    fn job_kinds_report_what_they_need() {
        let j = Job::Chat {
            model: "m".into(),
            keep_local: true,
            affinity: None,
            out_tokens: 200,
            ctx_tokens: 200,
        };
        assert_eq!((j.model(), j.keep_local(), j.kind()), ("m", true, "chat"));
    }
}

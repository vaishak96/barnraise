//! The job queue at the core of the pool.
//!
//! Every request becomes a [`Job`]. When no member can take it right now, it waits here
//! instead of failing. Waiting jobs are served fair-share across keys by weighted fair
//! queuing: every job gets an end tag and the smallest tag goes first, so with equal weights
//! keys take turns (a key with 100 queued jobs cannot starve a key with 1), a key of weight 4
//! gets four turns for each turn of a key of weight 1, and within a key jobs go in arrival
//! order. The queue is in memory: it is not persisted.

use std::collections::{BTreeMap, HashMap, VecDeque};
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

    /// What decides whether a place exists for the job: jobs of one class are placeable
    /// together or not at all (which conversation a job belongs to only changes which place is
    /// chosen, except that a job that has a machine of its own is never held back for a faster one).
    fn class(&self) -> (String, bool, u32, u32, bool) {
        match self {
            Job::Chat {
                model,
                keep_local,
                affinity,
                out_tokens,
                ctx_tokens,
            } => (
                model.clone(),
                *keep_local,
                *out_tokens,
                *ctx_tokens,
                affinity.is_some(),
            ),
        }
    }

    pub fn kind(&self) -> &'static str {
        match self {
            Job::Chat { .. } => "chat",
        }
    }
}

/// Tag units one job costs at weight 1; divisible by every weight from 1 to 4.
const TAG_UNIT: u64 = 12;
/// The largest weight a key can have in the queue.
pub const MAX_WEIGHT: u32 = 4;

/// One waiting job. `G` is what the dispatcher hands it when a place frees up.
pub struct Waiter<G> {
    pub id: u64,
    pub key: i64,
    pub job: Job,
    pub since: Instant,
    pub tx: oneshot::Sender<G>,
    /// Where the job starts and ends in virtual time; the job with the smallest end is served first.
    start: u64,
    tag: u64,
}

pub struct Queue<G> {
    per_key: BTreeMap<i64, VecDeque<Waiter<G>>>,
    /// The start of the job served last.
    virtual_time: u64,
    /// Where the newest job of each key ends (its start plus its cost), while that matters.
    last_tag: HashMap<i64, u64>,
    next_id: u64,
}

impl<G> Default for Queue<G> {
    fn default() -> Self {
        Queue {
            per_key: BTreeMap::new(),
            virtual_time: 0,
            last_tag: HashMap::new(),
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

    /// Add a job unless `key` already has `cap` waiting. `weight` (clamped to 1..=4) is the
    /// key's share of turns compared with other keys.
    pub fn push(
        &mut self,
        key: i64,
        job: Job,
        weight: u32,
        now: Instant,
        cap: usize,
    ) -> Result<(u64, oneshot::Receiver<G>), Full> {
        if self.depth(key) >= cap {
            return Err(Full);
        }
        let (tx, rx) = oneshot::channel();
        let id = self.next_id;
        self.next_id += 1;
        let weight = u64::from(weight.clamp(1, MAX_WEIGHT));
        // a key's jobs follow each other; a key that was idle starts at the present, so it
        // gets no burst, and a key arriving into a backlog is next in line at once
        let start = self
            .virtual_time
            .max(self.last_tag.get(&key).copied().unwrap_or(0));
        let tag = start + TAG_UNIT / weight;
        self.last_tag.insert(key, tag);
        self.per_key.entry(key).or_default().push_back(Waiter {
            id,
            key,
            job,
            since: now,
            tx,
            start,
            tag,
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
        self.forget_tags();
        w
    }

    /// A key with nothing waiting whose last job ended before the present needs no history.
    fn forget_tags(&mut self) {
        if self.per_key.is_empty() {
            // nobody waits: the next busy spell starts from zero
            self.last_tag.clear();
            self.virtual_time = 0;
            return;
        }
        let (per_key, now) = (&self.per_key, self.virtual_time);
        self.last_tag
            .retain(|k, tag| per_key.contains_key(k) || *tag > now);
    }

    /// Pick the next job to serve: the one with the smallest end tag (ties by arrival) that
    /// `grant` can place. `grant` returns what to hand over, or `None` when the job cannot be
    /// placed right now; a job that cannot be placed loses nothing. Once a job cannot be placed,
    /// later jobs of its class are not tried: a place that frees up while the queue is scanned
    /// must go to the earliest job, not to whichever job is looked at next.
    pub fn grant_next(
        &mut self,
        mut grant: impl FnMut(&Job) -> Option<G>,
    ) -> Option<(Waiter<G>, G)> {
        let mut order: Vec<(u64, u64, i64)> =
            self.waiting().map(|w| (w.tag, w.id, w.key)).collect();
        order.sort_unstable();
        let mut full = vec![];
        for (_, id, key) in order {
            let q = self.per_key.get_mut(&key)?;
            let i = q.iter().position(|w| w.id == id)?;
            let class = q[i].job.class();
            if full.contains(&class) {
                continue;
            }
            if let Some(g) = grant(&q[i].job) {
                let w = q.remove(i)?;
                if q.is_empty() {
                    self.per_key.remove(&key);
                }
                self.virtual_time = w.start;
                self.forget_tags();
                return Some((w, g));
            }
            full.push(class);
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
            .map(|_| q.push(1, chat("m"), 1, now, 10).unwrap().0)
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
            q.push(1, chat("m"), 1, now, 10).unwrap();
        }
        for _ in 0..2 {
            q.push(2, chat("m"), 1, now, 10).unwrap();
        }
        let keys: Vec<i64> = drain(&mut q, |_| true).iter().map(|x| x.0).collect();
        assert_eq!(keys, [1, 2, 1, 2, 1, 1, 1, 1]);
    }

    #[test]
    fn a_job_that_cannot_be_placed_does_not_block_the_ones_behind_it() {
        let mut q = Queue::<u32>::default();
        let now = Instant::now();
        q.push(1, chat("big"), 1, now, 10).unwrap();
        let (b, _) = q.push(1, chat("small"), 1, now, 10).unwrap();
        let got = drain(&mut q, |j| j.model() == "small");
        assert_eq!(got, [(1, b)]);
        assert_eq!(q.len(), 1);
    }

    #[test]
    fn per_key_cap_and_removal() {
        let mut q = Queue::<u32>::default();
        let now = Instant::now();
        let (id, _rx) = q.push(1, chat("m"), 1, now, 2).unwrap();
        q.push(1, chat("m"), 1, now, 2).unwrap();
        assert!(q.push(1, chat("m"), 1, now, 2).is_err());
        assert!(
            q.push(2, chat("m"), 1, now, 2).is_ok(),
            "the cap is per key"
        );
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

    /// Backlog `backlog` jobs for each (key, weight), then serve `grants` and count per key.
    fn shares(weights: &[(i64, u32)], backlog: usize, grants: usize) -> BTreeMap<i64, usize> {
        let mut q = Queue::<u32>::default();
        let now = Instant::now();
        for _ in 0..backlog {
            for (k, w) in weights {
                q.push(*k, chat("m"), *w, now, backlog).unwrap();
            }
        }
        let mut got = BTreeMap::new();
        for _ in 0..grants {
            let (w, _) = q.grant_next(|_| Some(0)).unwrap();
            *got.entry(w.key).or_insert(0) += 1;
        }
        got
    }

    #[test]
    fn ratio_four_to_one() {
        let got = shares(&[(1, 4), (2, 1)], 60, 50);
        assert!(
            got[&1].abs_diff(40) <= 1 && got[&2].abs_diff(10) <= 1,
            "{got:?}"
        );
    }

    #[test]
    fn weight_one_not_starved() {
        // weights 4, 4 and 1 share nine ways: the weight-1 key gets at least 1/9 of the grants
        let got = shares(&[(1, 4), (2, 4), (3, 1)], 60, 90);
        assert!(got[&3] >= 10, "{got:?}");
        // and it is served among the first few turns, not after the heavy backlog
        let mut q = Queue::<u32>::default();
        let now = Instant::now();
        for _ in 0..30 {
            q.push(1, chat("m"), 4, now, 30).unwrap();
        }
        q.push(2, chat("m"), 1, now, 30).unwrap();
        let order: Vec<i64> = drain(&mut q, |_| true).iter().map(|x| x.0).collect();
        let pos = order.iter().position(|k| *k == 2).unwrap();
        assert!(pos <= 5, "weight-1 key waited behind {pos} heavy jobs");
    }

    #[test]
    fn unplaceable_skipped() {
        // the weight-4 key's job cannot be placed: the weight-1 key is served, and the
        // heavy job is still there when it can be placed
        let mut q = Queue::<u32>::default();
        let now = Instant::now();
        let (heavy, _) = q.push(1, chat("big"), 4, now, 10).unwrap();
        let (light, _) = q.push(2, chat("small"), 1, now, 10).unwrap();
        let got = drain(&mut q, |j| j.model() == "small");
        assert_eq!(got, [(2, light)]);
        assert_eq!(q.len(), 1);
        assert_eq!(drain(&mut q, |_| true), [(1, heavy)]);
    }

    #[test]
    fn weight_clamped() {
        let zero = shares(&[(1, 0), (2, 1)], 20, 20);
        assert_eq!((zero[&1], zero[&2]), (10, 10), "weight 0 acts as 1");
        let nine = shares(&[(1, 9), (2, 1)], 60, 50);
        assert!(nine[&1].abs_diff(40) <= 1, "weight 9 acts as 4: {nine:?}");
    }

    #[test]
    fn tags_forgotten() {
        let mut q = Queue::<u32>::default();
        let now = Instant::now();
        for k in 0..20 {
            q.push(k, chat("m"), 1 + (k as u32 % 4), now, 5).unwrap();
        }
        let (gone, _) = q.push(99, chat("m"), 1, now, 5).unwrap();
        q.remove(gone);
        drain(&mut q, |_| true);
        assert!(q.is_empty());
        assert!(q.last_tag.is_empty(), "history of idle keys is dropped");
    }

    #[test]
    fn a_key_returning_after_a_long_idle_gets_no_burst() {
        let mut q = Queue::<u32>::default();
        let now = Instant::now();
        // key 2 is served once, then idles while key 1 keeps a backlog and is served 20 times
        q.push(2, chat("m"), 1, now, 5).unwrap();
        for _ in 0..25 {
            q.push(1, chat("m"), 1, now, 30).unwrap();
        }
        for _ in 0..21 {
            q.grant_next(|_| Some(0)).unwrap();
        }
        // key 2 comes back with a backlog of its own: the keys alternate, and key 2 does not
        // get the turns it missed
        for _ in 0..4 {
            q.push(2, chat("m"), 1, now, 5).unwrap();
        }
        let keys: Vec<i64> = drain(&mut q, |_| true).iter().map(|x| x.0).collect();
        assert_eq!(keys[..8], [2, 1, 2, 1, 2, 1, 2, 1]);
    }

    #[test]
    fn a_priority_job_goes_before_an_earlier_normal_job_when_each_key_has_one() {
        let mut q = Queue::<u32>::default();
        let now = Instant::now();
        let (normal, _) = q.push(1, chat("m"), 1, now, 5).unwrap();
        let (priority, _) = q.push(2, chat("m"), 4, now, 5).unwrap();
        assert_eq!(drain(&mut q, |_| true), [(2, priority), (1, normal)]);
    }

    #[test]
    fn a_key_arriving_into_a_backlog_is_next_in_line() {
        let mut q = Queue::<u32>::default();
        let now = Instant::now();
        for _ in 0..4 {
            q.push(1, chat("m"), 1, now, 5).unwrap();
        }
        q.grant_next(|_| Some(0)).unwrap();
        let (late, _) = q.push(2, chat("m"), 1, now, 5).unwrap();
        let (w, _) = q.grant_next(|_| Some(0)).unwrap();
        assert_eq!(w.id, late);
    }

    #[test]
    fn a_place_that_frees_during_the_scan_does_not_go_to_a_later_job_of_the_same_kind() {
        let mut q = Queue::<u32>::default();
        let now = Instant::now();
        q.push(1, chat("m"), 1, now, 10).unwrap();
        q.push(2, chat("m"), 1, now, 10).unwrap();
        q.push(3, chat("other"), 1, now, 10).unwrap();
        // the first try finds no place; a place then frees up for whoever is asked next
        let mut asked = vec![];
        let got = q.grant_next(|j| {
            asked.push(j.model().to_string());
            (asked.len() > 1).then_some(0)
        });
        assert_eq!(
            asked,
            ["m", "other"],
            "the second job of model m is not tried"
        );
        assert_eq!(got.unwrap().0.key, 3);
    }
}

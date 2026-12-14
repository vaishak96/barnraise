//! Per-machine statistics: one collection function feeds both the Prometheus text on
//! `GET /metrics` and the "Stats" section of the app, so the two always agree.
//!
//! Counters (requests, tokens, errors) come from the ledger the pool already keeps; they only
//! grow and survive restarts. Histograms live in memory and start at zero when the pool starts,
//! which Prometheus handles like any counter reset. Nothing here holds prompt text, key secrets
//! or addresses.

use crate::db::Totals;
use crate::pool::Pool;
use std::fmt::Write;

/// Upper bounds in seconds; the last bucket (+Inf) is implicit.
pub const BUCKETS: [f64; 11] = [0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0, 120.0];

/// A small cumulative histogram.
#[derive(Debug, Default, Clone)]
pub struct Hist {
    pub counts: [u64; BUCKETS.len()],
    pub count: u64,
    pub sum: f64,
}

impl Hist {
    pub fn observe(&mut self, secs: f64) {
        self.count += 1;
        self.sum += secs;
        for (i, b) in BUCKETS.iter().enumerate() {
            if secs <= *b {
                self.counts[i] += 1;
            }
        }
    }

    fn write(&self, out: &mut String, name: &str, labels: &str) {
        for (i, b) in BUCKETS.iter().enumerate() {
            let _ = writeln!(
                out,
                "{name}_bucket{{{labels},le=\"{b}\"}} {}",
                self.counts[i]
            );
        }
        let _ = writeln!(out, "{name}_bucket{{{labels},le=\"+Inf\"}} {}", self.count);
        let _ = writeln!(out, "{name}_sum{{{labels}}} {}", num(self.sum));
        let _ = writeln!(out, "{name}_count{{{labels}}} {}", self.count);
    }
}

fn num(x: f64) -> String {
    if x.is_finite() {
        format!("{x:.6}")
            .trim_end_matches('0')
            .trim_end_matches('.')
            .to_string()
    } else {
        "0".into()
    }
}

fn esc(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
}

/// Everything known about one machine.
#[derive(Debug, Clone)]
pub struct MemberStat {
    pub name: String,
    pub up: bool,
    pub serving: bool,
    pub in_flight: usize,
    pub max_concurrent: usize,
    pub totals: Totals,
    pub tokens_per_s: Option<f64>,
    pub ttfb_s: Option<f64>,
    pub last_seen_s: Option<f64>,
    pub error_rate: f64,
    pub on_ac: Option<bool>,
    pub profile: Option<crate::profile::Profile>,
    pub ttfb: Hist,
    pub duration: Hist,
    pub tuner: Option<crate::tuner::TunerStats>,
}

pub fn collect(p: &Pool) -> Vec<MemberStat> {
    let totals = p.db.totals_by_member();
    let now = p.clock();
    let members = p.db.members();
    members
        .iter()
        .map(|m| {
            let t = totals.get(&m.name).copied().unwrap_or_default();
            p.with_state(&m.name, |s| MemberStat {
                name: m.name.clone(),
                up: s.healthy,
                serving: s.healthy && s.info.accepting,
                in_flight: s.in_flight.max(s.info.in_flight),
                max_concurrent: s.info.max_concurrent,
                totals: Totals {
                    errors: s.errors as i64,
                    ..t
                },
                tokens_per_s: s.tps,
                ttfb_s: s.ttfb,
                error_rate: s.err_rate,
                on_ac: s.info.profile.as_ref().and_then(|pr| pr.on_ac),
                profile: s.info.profile.clone(),
                last_seen_s: s.last_seen.map(|x| (now - x).max(0.0)),
                ttfb: s.hist_ttfb.clone(),
                duration: s.hist_dur.clone(),
                tuner: s.info.tuner_stats.clone(),
            })
        })
        .collect()
}

fn family(out: &mut String, name: &str, kind: &str, help: &str) {
    let _ = writeln!(out, "# HELP {name} {help}");
    let _ = writeln!(out, "# TYPE {name} {kind}");
}

/// The machine tuner's numbers: counts summed over the machines now in the pool, gauges per machine.
fn tuner_metrics(o: &mut String, p: &Pool, stats: &[MemberStat]) {
    use std::collections::BTreeMap;
    let tuned: Vec<(&MemberStat, &crate::tuner::TunerStats)> = stats
        .iter()
        .filter_map(|s| s.tuner.as_ref().map(|t| (s, t)))
        .collect();
    let sum = |pick: &dyn Fn(&crate::tuner::TunerStats) -> &Vec<crate::tuner::Count>| {
        let mut by: BTreeMap<(String, String), u64> = BTreeMap::new();
        for (_, t) in &tuned {
            for c in pick(t) {
                *by.entry((c.kind.clone(), c.label.clone())).or_default() += c.n;
            }
        }
        by
    };
    family(
        o,
        "barnraise_tuner_actions_total",
        "counter",
        "What machine tuners did, by kind and mode, for machines now in the pool.",
    );
    for ((k, m), n) in sum(&|t| &t.actions) {
        let _ = writeln!(
            o,
            "barnraise_tuner_actions_total{{kind=\"{k}\",mode=\"{m}\"}} {n}"
        );
    }
    family(
        o,
        "barnraise_tuner_advice_total",
        "counter",
        "Machine tuner advice cards by kind and outcome.",
    );
    for ((k, out), n) in sum(&|t| &t.advice) {
        let _ = writeln!(
            o,
            "barnraise_tuner_advice_total{{kind=\"{k}\",outcome=\"{out}\"}} {n}"
        );
    }
    family(
        o,
        "barnraise_tuner_reloads_total",
        "counter",
        "Models requested again within 10 minutes of a tuner unload.",
    );
    let _ = writeln!(
        o,
        "barnraise_tuner_reloads_total {}",
        tuned.iter().map(|(_, t)| t.reloads).sum::<u64>()
    );
    family(
        o,
        "barnraise_tuner_limit",
        "gauge",
        "Requests at once the machine runs now.",
    );
    for (s, t) in &tuned {
        let _ = writeln!(
            o,
            "barnraise_tuner_limit{{member=\"{}\"}} {}",
            esc(&s.name),
            t.limit
        );
    }
    family(
        o,
        "barnraise_tuner_tight",
        "gauge",
        "1 when the machine's memory is short.",
    );
    for (s, t) in &tuned {
        let _ = writeln!(
            o,
            "barnraise_tuner_tight{{member=\"{}\"}} {}",
            esc(&s.name),
            u8::from(t.tight)
        );
    }
    family(
        o,
        "barnraise_pool_hints_total",
        "counter",
        "Hints the pool sent to machines, by kind.",
    );
    for k in [
        crate::tune::HintKind::KeepHot,
        crate::tune::HintKind::Release,
    ] {
        let _ = writeln!(
            o,
            "barnraise_pool_hints_total{{kind=\"{}\"}} {}",
            crate::tuner_service::kind_name(k),
            p.tuner.sent(k)
        );
    }
}

/// The Prometheus text exposition (version 0.0.4).
pub fn render(p: &Pool) -> String {
    let stats = collect(p);
    let mut o = String::new();
    let l = |s: &MemberStat| format!("member=\"{}\"", esc(&s.name));
    let gauge =
        |o: &mut String, name: &str, help: &str, f: &dyn Fn(&MemberStat) -> Option<String>| {
            family(o, name, "gauge", help);
            for s in &stats {
                if let Some(v) = f(s) {
                    let _ = writeln!(o, "{name}{{{}}} {v}", l(s));
                }
            }
        };
    gauge(
        &mut o,
        "barnraise_member_up",
        "1 if the pool can reach the machine.",
        &|s| Some(u8::from(s.up).to_string()),
    );
    gauge(
        &mut o,
        "barnraise_member_serving",
        "1 if the machine is accepting requests now.",
        &|s| Some(u8::from(s.serving).to_string()),
    );
    gauge(
        &mut o,
        "barnraise_member_in_flight",
        "Requests being answered now.",
        &|s| Some(s.in_flight.to_string()),
    );
    gauge(
        &mut o,
        "barnraise_member_max_concurrent",
        "Most requests the machine takes at once.",
        &|s| Some(s.max_concurrent.to_string()),
    );
    gauge(
        &mut o,
        "barnraise_member_tokens_per_second",
        "Measured generation speed (smoothed).",
        &|s| s.tokens_per_s.map(num),
    );
    gauge(
        &mut o,
        "barnraise_member_ttfb_estimate_seconds",
        "Smoothed time to first byte.",
        &|s| s.ttfb_s.map(num),
    );
    gauge(
        &mut o,
        "barnraise_member_last_seen_seconds",
        "Seconds since the machine last answered a health check.",
        &|s| s.last_seen_s.map(num),
    );
    family(
        &mut o,
        "barnraise_member_requests_total",
        "counter",
        "Requests answered successfully.",
    );
    for s in &stats {
        let _ = writeln!(
            o,
            "barnraise_member_requests_total{{{}}} {}",
            l(s),
            s.totals.requests
        );
    }
    family(
        &mut o,
        "barnraise_member_errors_total",
        "counter",
        "Failed attempts on this machine since the pool started (a failed attempt is retried elsewhere).",
    );
    for s in &stats {
        let _ = writeln!(
            o,
            "barnraise_member_errors_total{{{}}} {}",
            l(s),
            s.totals.errors
        );
    }
    family(
        &mut o,
        "barnraise_member_tokens_total",
        "counter",
        "Tokens read (in) and written (out).",
    );
    for s in &stats {
        let _ = writeln!(
            o,
            "barnraise_member_tokens_total{{{},direction=\"in\"}} {}",
            l(s),
            s.totals.tokens_in
        );
        let _ = writeln!(
            o,
            "barnraise_member_tokens_total{{{},direction=\"out\"}} {}",
            l(s),
            s.totals.tokens_out
        );
    }
    family(
        &mut o,
        "barnraise_member_ttfb_seconds",
        "histogram",
        "Time to first byte of streamed answers.",
    );
    for s in &stats {
        s.ttfb.write(&mut o, "barnraise_member_ttfb_seconds", &l(s));
    }
    family(
        &mut o,
        "barnraise_member_request_duration_seconds",
        "histogram",
        "Whole request time as the pool saw it.",
    );
    for s in &stats {
        s.duration
            .write(&mut o, "barnraise_member_request_duration_seconds", &l(s));
    }
    tuner_metrics(&mut o, p, &stats);
    family(
        &mut o,
        "barnraise_queue_depth",
        "gauge",
        "Requests waiting for a free machine.",
    );
    let _ = writeln!(o, "barnraise_queue_depth {}", p.queue_depth());
    family(
        &mut o,
        "barnraise_pod_suggestions_total",
        "counter",
        "Placement suggestions by outcome since the pool started.",
    );
    let (shown, loaded, hidden) = p.pod_counts();
    for (outcome, n) in [("shown", shown), ("loaded", loaded), ("hidden", hidden)] {
        let _ = writeln!(
            o,
            "barnraise_pod_suggestions_total{{outcome=\"{outcome}\"}} {n}"
        );
    }
    let points = p.points_counts();
    family(
        &mut o,
        "barnraise_points_earned_total",
        "counter",
        "Points credited to members since the pool started.",
    );
    let _ = writeln!(o, "barnraise_points_earned_total {}", points.earned);
    family(
        &mut o,
        "barnraise_points_burned_total",
        "counter",
        "Points burned for priority waits since the pool started.",
    );
    let _ = writeln!(o, "barnraise_points_burned_total {}", points.burned);
    family(
        &mut o,
        "barnraise_points_refunded_total",
        "counter",
        "Points given back because the waiting request was not served, since the pool started.",
    );
    let _ = writeln!(o, "barnraise_points_refunded_total {}", points.refunded);
    family(
        &mut o,
        "barnraise_points_skipped_total",
        "counter",
        "Answers that earned nothing, by reason, since the pool started.",
    );
    for (reason, n) in points.skipped {
        let _ = writeln!(
            o,
            "barnraise_points_skipped_total{{reason=\"{reason}\"}} {n}"
        );
    }
    family(
        &mut o,
        "barnraise_points_store_errors_total",
        "counter",
        "Credits lost because the database failed, since the pool started.",
    );
    let _ = writeln!(
        o,
        "barnraise_points_store_errors_total {}",
        points.store_errors
    );
    family(
        &mut o,
        "barnraise_key_requests_total",
        "counter",
        "Requests answered per key, revoked keys included (failed answers are not counted).",
    );
    let keys = p.db.totals_by_key();
    for (k, t) in &keys {
        let _ = writeln!(
            o,
            "barnraise_key_requests_total{{key=\"{}\"}} {}",
            esc(k),
            t.requests
        );
    }
    family(
        &mut o,
        "barnraise_key_tokens_total",
        "counter",
        "Tokens per key.",
    );
    for (k, t) in &keys {
        let _ = writeln!(
            o,
            "barnraise_key_tokens_total{{key=\"{}\",direction=\"in\"}} {}",
            esc(k),
            t.tokens_in
        );
        let _ = writeln!(
            o,
            "barnraise_key_tokens_total{{key=\"{}\",direction=\"out\"}} {}",
            esc(k),
            t.tokens_out
        );
    }
    o
}

/// The same numbers for the app, in plain fields.
pub fn view(p: &Pool) -> serde_json::Value {
    let rows: Vec<serde_json::Value> = collect(p)
        .iter()
        .map(|s| {
            let avg = (s.duration.count > 0).then(|| s.duration.sum / s.duration.count as f64);
            serde_json::json!({
                "name": s.name, "up": s.up, "serving": s.serving,
                "requests": s.totals.requests, "errors": s.totals.errors,
                "tokens_in": s.totals.tokens_in, "tokens_out": s.totals.tokens_out,
                "tokens_per_s": s.tokens_per_s.map(|t| (t * 10.0).round() / 10.0),
                "first_word_ms": s.ttfb_s.map(|t| (t * 1000.0).round() as i64),
                "avg_answer_s": avg.map(|a| (a * 10.0).round() / 10.0),
                "error_rate": (s.error_rate * 100.0).round() / 100.0,
                "on_ac": s.on_ac, "hardware": s.profile.as_ref().map(hardware_text),
                "last_seen_s": s.last_seen_s.map(|x| x.round() as i64),
            })
        })
        .collect();
    serde_json::Value::Array(rows)
}

/// One plain-words line for the Stats table, from what the machine chose to share.
pub fn hardware_text(p: &crate::profile::Profile) -> String {
    let mut bits = vec![];
    if let Some(c) = p.cpu_cores {
        bits.push(format!("{c} cores"));
    }
    if let Some(r) = p.ram_gb {
        bits.push(format!("{r} GB memory"));
    }
    match (&p.gpu, p.vram_gb) {
        (Some(g), Some(v)) => bits.push(format!("{g}, {v} GB")),
        (Some(g), None) => bits.push(g.clone()),
        _ => {}
    }
    match (p.on_ac, p.battery_pct) {
        (Some(true), _) => bits.push("on mains power".into()),
        (Some(false), Some(b)) => bits.push(format!("on battery ({b}%)")),
        (Some(false), None) => bits.push("on battery".into()),
        _ => {}
    }
    bits.join(", ")
}

//! Warm standby pool.
//!
//! The standby holds its own certificate. The primary must have approved that certificate's
//! fingerprint (`barnraise standby approve`). Every few seconds the standby fetches the
//! primary's members and their pins, hashed keys with quotas, and the ledger tail over mutual
//! TLS. Members keep their tunnel to the primary and move to the standby only when they cannot
//! reach the primary for `failover_after` seconds.
//!
//! The standby only serves clients while it is *active*, which needs two things at once: it has
//! not reached the primary for the takeover time, and a majority of the pool's members say the
//! same. See `docs/specs/11-ha-standby.md` for what this does and does not protect against.

use crate::pool::{Pool, lock};
use crate::tls;
use crate::util::ApiError;
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The standby's view of the primary.
pub struct StandbyState {
    pub primary_url: String,
    pub primary_fp: String,
    /// Since when the primary has not answered a sync.
    pub down_since: Option<Instant>,
    pub last_sync: Option<Instant>,
    pub last_error: String,
    pub active: bool,
    /// How long the primary must be unreachable before this standby may take over.
    pub takeover_after: Duration,
}

/// The takeover rule: the primary has been unreachable from here for `takeover_after`, and
/// more than half of all members report it unreachable as well. Members that are offline
/// count as not reporting, which makes the rule conservative on purpose.
pub fn should_activate(
    down_for: Option<Duration>,
    takeover_after: Duration,
    reporting_down: usize,
    total_members: usize,
) -> bool {
    down_for.is_some_and(|d| d >= takeover_after)
        && total_members > 0
        && reporting_down * 2 > total_members
}

impl Pool {
    /// Turn this pool into a standby of `primary_url` and start syncing.
    pub fn start_standby(
        self: &Arc<Self>,
        primary_url: &str,
        primary_fp: &str,
        every: Duration,
        takeover_after: Duration,
    ) {
        self.db.set_standby_ids(true);
        *lock(&self.standby) = Some(StandbyState {
            primary_url: primary_url.trim_end_matches('/').to_string(),
            primary_fp: primary_fp.to_string(),
            down_since: None,
            last_sync: None,
            last_error: String::new(),
            active: false,
            takeover_after,
        });
        let p = self.clone();
        tokio::spawn(async move {
            let mut after = p.db.replicated_usage_max();
            loop {
                p.sync_once(&mut after).await;
                p.standby_evaluate();
                tokio::select! {
                    _ = tokio::time::sleep(every) => {}
                    _ = p.stop_notified() => return,
                }
            }
        });
    }

    /// Fetch one snapshot from the primary and apply it.
    async fn sync_once(&self, after: &mut i64) {
        let Some((url, fp)) = lock(&self.standby)
            .as_ref()
            .map(|s| (s.primary_url.clone(), s.primary_fp.clone()))
        else {
            return;
        };
        let result = async {
            let c = tls::pinned_reqwest_mtls(&fp, &self.identity, 3.0, 15.0)?;
            let r = c
                .get(format!("{url}/pool/replicate?after={after}"))
                .send()
                .await
                .map_err(|_| "primary unreachable".to_string())?;
            match r.status().as_u16() {
                200 => {}
                401 | 403 => return Err("the primary has not approved this standby".to_string()),
                n => return Err(format!("primary answered {n}")),
            }
            let rep: crate::db::Replica = r.json().await.map_err(|e| e.to_string())?;
            self.db.import_replica(&rep).map_err(|e| e.to_string())?;
            Ok::<i64, String>(rep.usage.iter().map(|u| u.id).max().unwrap_or(*after))
        }
        .await;
        let mut g = lock(&self.standby);
        let Some(st) = g.as_mut() else { return };
        match result {
            Ok(max) => {
                *after = max;
                (st.down_since, st.last_sync, st.last_error) =
                    (None, Some(Instant::now()), String::new());
            }
            Err(e) => {
                st.down_since.get_or_insert_with(Instant::now);
                st.last_error = e;
            }
        }
    }

    /// Decide whether this standby should serve clients right now.
    pub fn standby_evaluate(&self) {
        let (down_for, takeover) = match lock(&self.standby).as_ref() {
            Some(s) => (s.down_since.map(|t| t.elapsed()), s.takeover_after),
            None => return,
        };
        let members = self.db.members();
        let half = takeover.as_secs_f64() / 2.0;
        let reporting = members
            .iter()
            .filter(|m| {
                self.with_state(&m.name, |s| {
                    s.healthy && s.info.primary_down_s.is_some_and(|d| d >= half)
                })
            })
            .count();
        let active = should_activate(down_for, takeover, reporting, members.len());
        if let Some(s) = lock(&self.standby).as_mut() {
            s.active = active;
        }
    }

    pub fn is_standby(&self) -> bool {
        lock(&self.standby).is_some()
    }

    /// Standbys refuse client work while the primary is believed to be up.
    pub(crate) fn standby_gate(&self) -> Result<(), ApiError> {
        match lock(&self.standby).as_ref() {
            Some(s) if !s.active => Err(ApiError::new(
                503,
                "this is a standby pool and the primary is reachable: use the primary",
            )
            .retry_after(5)),
            _ => Ok(()),
        }
    }

    pub fn standby_view(&self) -> Value {
        let approved: Vec<Value> = self
            .db
            .standbys()
            .into_iter()
            .map(|(fp, url)| json!({"fp": fp, "url": url}))
            .collect();
        match lock(&self.standby).as_ref() {
            Some(s) => json!({"role": "standby", "active": s.active, "primary": s.primary_url,
                "primary_down_s": s.down_since.map(|t| t.elapsed().as_secs()), "last_sync_s": s.last_sync.map(|t| t.elapsed().as_secs()),
                "error": s.last_error}),
            None => json!({"role": "primary", "approved": approved}),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const T: Duration = Duration::from_secs(15);

    #[test]
    fn takeover_needs_both_the_standby_and_a_majority_of_members() {
        let s = Duration::from_secs;
        assert!(should_activate(Some(s(20)), T, 2, 3));
        assert!(
            !should_activate(None, T, 3, 3),
            "the standby itself still reaches the primary"
        );
        assert!(!should_activate(Some(s(5)), T, 3, 3), "not long enough yet");
        assert!(
            !should_activate(Some(s(20)), T, 1, 3),
            "a minority of members is not enough"
        );
        assert!(
            !should_activate(Some(s(20)), T, 1, 2),
            "exactly half is not a majority"
        );
        assert!(
            !should_activate(Some(s(20)), T, 0, 0),
            "no members, nothing to take over"
        );
    }
}

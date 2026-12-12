//! Conversation-aware routing: remember which member served a conversation last, so the next
//! turn can go back to the machine that already holds the conversation's prompt in its cache.

use crate::util::sha;
use serde_json::Value;
use std::collections::HashMap;
use std::time::{Duration, Instant};

/// How long a conversation stays pinned to a member.
pub const TTL: Duration = Duration::from_secs(600);
/// Most conversations remembered; the least recently used go first.
pub const CAPACITY: usize = 4096;

fn text(m: &Value) -> String {
    match &m["content"] {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|p| p["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// The affinity key of a request: a hash of the model, the system prompt and the first user
/// message (the part every later turn repeats). A client-chosen session id overrides it.
/// `None` when there is nothing to pin on.
pub fn key(model: &str, body: &Value, session: Option<&str>) -> Option<String> {
    if let Some(s) = session.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(sha(&format!("session\0{model}\0{s}")));
    }
    let msgs = body["messages"].as_array()?;
    let role = |r: &str| msgs.iter().find(|m| m["role"] == r).map(text);
    let user = role("user")?;
    Some(sha(&format!(
        "conv\0{model}\0{}\0{user}",
        role("system").unwrap_or_default()
    )))
}

/// Conversation -> member, with a time limit and a size limit.
#[derive(Default)]
pub struct Affinity {
    map: HashMap<String, (String, Instant)>,
}

impl Affinity {
    pub fn get(&self, key: &str, now: Instant) -> Option<&str> {
        self.map
            .get(key)
            .filter(|(_, at)| now.duration_since(*at) < TTL)
            .map(|(m, _)| m.as_str())
    }

    pub fn put(&mut self, key: &str, member: &str, now: Instant) {
        if self.map.len() >= CAPACITY && !self.map.contains_key(key) {
            self.map.retain(|_, (_, at)| now.duration_since(*at) < TTL);
            if self.map.len() >= CAPACITY
                && let Some(oldest) = self
                    .map
                    .iter()
                    .min_by_key(|(_, (_, at))| *at)
                    .map(|(k, _)| k.clone())
            {
                self.map.remove(&oldest);
            }
        }
        self.map.insert(key.to_string(), (member.to_string(), now));
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn req(sys: &str, user: &str) -> Value {
        json!({"messages": [{"role": "system", "content": sys}, {"role": "user", "content": user}]})
    }

    #[test]
    fn later_turns_of_a_conversation_share_a_key() {
        let turn1 = req("be brief", "hello");
        let mut turn2 = turn1.clone();
        turn2["messages"].as_array_mut().unwrap().extend([
            json!({"role": "assistant", "content": "hi"}),
            json!({"role": "user", "content": "and then?"}),
        ]);
        assert_eq!(key("m", &turn1, None), key("m", &turn2, None));
        assert_ne!(
            key("m", &turn1, None),
            key("m", &req("be brief", "other"), None)
        );
        assert_ne!(
            key("m", &turn1, None),
            key("m", &req("be long", "hello"), None)
        );
        assert_ne!(key("m", &turn1, None), key("m2", &turn1, None));
        assert_eq!(key("m", &json!({"messages": []}), None), None);
    }

    #[test]
    fn a_session_header_overrides_the_content() {
        let a = key("m", &req("s", "one"), Some("abc"));
        assert_eq!(a, key("m", &req("s", "two"), Some("abc")));
        assert_ne!(a, key("m", &req("s", "one"), Some("abd")));
        assert_eq!(
            key("m", &req("s", "one"), Some("  ")),
            key("m", &req("s", "one"), None),
            "an empty header is ignored"
        );
    }

    #[test]
    fn content_parts_count_as_text() {
        let parts =
            json!({"messages": [{"role": "user", "content": [{"type": "text", "text": "hello"}]}]});
        assert_eq!(
            key("m", &parts, None),
            key(
                "m",
                &json!({"messages": [{"role": "user", "content": "hello"}]}),
                None
            )
        );
    }

    #[test]
    fn entries_expire_and_the_oldest_are_evicted() {
        let mut a = Affinity::default();
        let t0 = Instant::now();
        a.put("k", "alpha", t0);
        assert_eq!(a.get("k", t0 + Duration::from_secs(599)), Some("alpha"));
        assert_eq!(a.get("k", t0 + Duration::from_secs(601)), None);
        for i in 0..CAPACITY {
            a.put(
                &format!("c{i}"),
                "m",
                t0 + Duration::from_millis(i as u64 + 1),
            );
        }
        a.put("new", "m", t0 + Duration::from_secs(1));
        assert_eq!(a.len(), CAPACITY);
        assert_eq!(a.get("k", t0), None, "the oldest entry made room");
        assert_eq!(a.get("new", t0 + Duration::from_secs(1)), Some("m"));
    }
}

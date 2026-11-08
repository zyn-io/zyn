//! The dead-man watch: what a checker on another host looks at, and what it
//! makes of the answers. No sockets here beyond one `get`/`post` helper; the
//! judgement is in pure functions so each can be tested with a made-up reply.
//!
//! A node that has died cannot say so. These checks run elsewhere, poll the
//! health that is public or on a loopback the watcher can reach, and treat
//! *not answering* and *answering stale* as the same thing: a problem.

use serde_json::Value;
use std::time::Duration;

/// One thing to look at.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Kind {
    /// The object node's JSON-RPC (`zyn_status`).
    Node,
    /// ZynScan: `/health` and `/api/summary`.
    Scan,
    /// A process's `/health` door (`alert::serve_health`): bridges, lightd,
    /// replicas. The argument is the oldest a good pass may be, in seconds.
    Health(u64),
    /// Any URL that must answer 2xx (a mirror's index).
    Http,
    /// The relay's `/health`.
    Relay,
    /// The other watcher's `/heartbeat`.
    Peer,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    pub kind: Kind,
    pub label: String,
    pub url: String,
}

/// `kind|label|url[|arg]` entries separated by `;` or newlines. A bad entry
/// is an error naming its position, never a silently skipped check.
pub fn parse_targets(spec: &str) -> Result<Vec<Target>, String> {
    let mut out = Vec::new();
    for (i, raw) in spec.split(|c| c == ';' || c == '\n').map(str::trim).filter(|e| !e.is_empty()).enumerate() {
        let parts: Vec<&str> = raw.split('|').map(str::trim).collect();
        if parts.len() < 3 || parts[1].is_empty() || !(parts[2].starts_with("http://") || parts[2].starts_with("https://")) {
            return Err(format!("target {} is not kind|label|http(s)://url", i + 1));
        }
        let kind = match parts[0] {
            "node" => Kind::Node,
            "scan" => Kind::Scan,
            "health" => Kind::Health(parts.get(3).and_then(|a| a.parse().ok()).unwrap_or(600)),
            "http" => Kind::Http,
            "relay" => Kind::Relay,
            "peer" => Kind::Peer,
            other => return Err(format!("target {}: unknown kind {other:?}", i + 1)),
        };
        out.push(Target { kind, label: parts[1].to_string(), url: parts[2].to_string() });
    }
    Ok(out)
}

/// A reply from `zyn_status` (the `result` object). What is wrong with it,
/// if anything: the node's own sync error, books that do not reconcile.
pub fn judge_node(status: &Value) -> Result<(), String> {
    let r = status.get("result").unwrap_or(status);
    if r.get("epoch").and_then(Value::as_u64).is_none() {
        return Err("the reply has no epoch".into());
    }
    if let Some(e) = r.get("sync_error").and_then(Value::as_str).filter(|e| !e.is_empty()) {
        return Err(format!("the node reports a scan error: {}", e.chars().take(160).collect::<String>()));
    }
    if r.get("reconciled").and_then(Value::as_bool) == Some(false) {
        return Err("the node reports its books do not reconcile".into());
    }
    Ok(())
}

/// `(epoch, seq, anchored_epoch)` from a `zyn_status` reply.
pub fn node_progress(status: &Value) -> Option<(u64, u64, u64)> {
    let r = status.get("result").unwrap_or(status);
    Some((
        r.get("epoch")?.as_u64()?,
        r.get("seq")?.as_u64()?,
        r.get("anchored_epoch").and_then(Value::as_u64).unwrap_or(0),
    ))
}

/// ZynScan's summary against the clock: it must not carry an error, its
/// replay must not disagree with the node (`agrees` false is the one hard
/// failure; null means it is mid-catch-up), and it must have read the node
/// recently.
pub fn judge_scan(summary: &Value, now: u64, max_age: u64) -> Result<(), String> {
    if let Some(e) = summary.get("error").and_then(Value::as_str).filter(|e| !e.is_empty()) {
        return Err(format!("zynscan reports an error: {}", e.chars().take(160).collect::<String>()));
    }
    if summary.get("agrees").and_then(Value::as_bool) == Some(false) {
        return Err("zynscan's replay of the journal DISAGREES with the node's state root".into());
    }
    match summary.get("updated_at").and_then(Value::as_u64) {
        Some(t) if t > 0 && now.saturating_sub(t) > max_age => {
            Err(format!("zynscan last read the node {}s ago", now.saturating_sub(t)))
        }
        _ => Ok(()),
    }
}

/// A `/health` door: ok, and every component's last good pass recent.
pub fn judge_health(h: &Value, max_age: u64) -> Result<(), String> {
    if h.get("ok").and_then(Value::as_bool) != Some(true) {
        let down: Vec<String> = h
            .get("components")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|c| c.get("down").and_then(Value::as_bool) == Some(true))
            .filter_map(|c| c.get("name").and_then(Value::as_str).map(|s| s.chars().take(40).collect()))
            .collect();
        return Err(format!("reports itself down ({})", down.join(", ")));
    }
    for c in h.get("components").and_then(Value::as_array).into_iter().flatten() {
        if let Some(age) = c.get("last_ok_age").and_then(Value::as_u64) {
            if age > max_age {
                let name = c.get("name").and_then(Value::as_str).unwrap_or("?");
                return Err(format!("{name}: last good pass {age}s ago (limit {max_age}s)"));
            }
        }
    }
    Ok(())
}

/// The peer watcher's heartbeat: present, ok, and no older than `max_age`.
pub fn judge_peer(h: &Value, now: u64, max_age: u64) -> Result<(), String> {
    let t = h.get("time").and_then(Value::as_u64).ok_or("no heartbeat time")?;
    if now.saturating_sub(t) > max_age {
        return Err(format!("heartbeat is {}s old", now.saturating_sub(t)));
    }
    if h.get("ok").and_then(Value::as_bool) != Some(true) {
        return Err("the watcher reports it cannot do its job".into());
    }
    Ok(())
}

pub fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new().timeout(Duration::from_secs(10)).build()
}

/// GET and parse JSON. Errors name the label and the status, never the URL
/// (a URL may carry a token).
pub fn get_json(a: &ureq::Agent, url: &str, key: Option<&str>) -> Result<Value, String> {
    let mut r = a.get(url);
    if let Some(k) = key {
        r = r.set("X-Zyn-Watch-Key", k);
    }
    let resp = r.call().map_err(|e| describe(&e))?;
    resp.into_json::<Value>().map_err(|_| "answered with something that is not JSON".to_string())
}

pub fn describe(e: &ureq::Error) -> String {
    crate::alert::ureq_brief(e)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn targets_parse_and_bad_ones_are_named() {
        let t = parse_targets("node|contabo|http://10.0.0.2:8499/; scan|scan|https://scan.example/\nhealth|sol|http://127.0.0.1:9001/health|300").unwrap();
        assert_eq!(t.len(), 3);
        assert_eq!(t[2].kind, Kind::Health(300));
        assert!(parse_targets("node|x|ftp://nope").unwrap_err().contains("target 1"));
        assert!(parse_targets("nonsense|x|http://a").unwrap_err().contains("unknown kind"));
        assert!(parse_targets("node||http://a").is_err());
        assert!(parse_targets("").unwrap().is_empty());
    }

    #[test]
    fn a_node_reply_is_judged_on_its_own_word() {
        assert!(judge_node(&json!({"result":{"epoch":4,"reconciled":true,"sync_error":""}})).is_ok());
        assert!(judge_node(&json!({"result":{"epoch":4,"sync_error":"catch-up stopped"}})).unwrap_err().contains("scan error"));
        assert!(judge_node(&json!({"result":{"epoch":4,"reconciled":false}})).unwrap_err().contains("reconcile"));
        assert!(judge_node(&json!({"error":"x"})).is_err());
        assert!(judge_node(&json!("garbage")).is_err());
        assert_eq!(node_progress(&json!({"result":{"epoch":4,"seq":9,"anchored_epoch":2}})), Some((4, 9, 2)));
    }

    #[test]
    fn zynscan_must_agree_and_be_fresh() {
        assert!(judge_scan(&json!({"agrees":true,"updated_at":1000,"error":null}), 1100, 300).is_ok());
        assert!(judge_scan(&json!({"agrees":null,"updated_at":1000}), 1100, 300).is_ok());
        assert!(judge_scan(&json!({"agrees":false}), 0, 300).unwrap_err().contains("DISAGREES"));
        assert!(judge_scan(&json!({"agrees":true,"updated_at":1000}), 2000, 300).unwrap_err().contains("1000s ago"));
        assert!(judge_scan(&json!({"error":"cannot read"}), 0, 300).is_err());
    }

    #[test]
    fn a_health_door_and_a_heartbeat_go_stale() {
        let ok = json!({"ok":true,"components":[{"name":"sol bridge","down":false,"last_ok_age":20}]});
        assert!(judge_health(&ok, 600).is_ok());
        let stale = json!({"ok":true,"components":[{"name":"sol bridge","down":false,"last_ok_age":900}]});
        assert!(judge_health(&stale, 600).unwrap_err().contains("900s"));
        let down = json!({"ok":false,"components":[{"name":"anchors","down":true}]});
        assert!(judge_health(&down, 600).unwrap_err().contains("anchors"));
        assert!(judge_peer(&json!({"ok":true,"time":100}), 150, 90).is_ok());
        assert!(judge_peer(&json!({"ok":true,"time":100}), 300, 90).is_err());
        assert!(judge_peer(&json!({"ok":false,"time":100}), 101, 90).is_err());
        assert!(judge_peer(&json!([]), 1, 90).is_err());
    }
}

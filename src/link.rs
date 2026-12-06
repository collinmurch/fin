//! Plaid Hosted Link: Plaid serves the Link page (including bank OAuth redirects), and the
//! CLI polls /link/token/get for the result, so there is no local server or webhook.

use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::error::{Error, Result};
use crate::plaid::{LINK_LIFETIME_SECS, Plaid};

const POLL: Duration = Duration::from_secs(3);
/// /link/token/get can show a session as finished before its results are filled in.
const RESULT_GRACE: Duration = Duration::from_secs(60);

pub enum Outcome {
    /// New-item mode: each entry is an `item_add_results` object with `public_token` and
    /// `institution`.
    Added(Vec<Value>),
    /// Update mode finished without an exit.
    Updated,
    Exited(String),
}

enum State {
    Done(Outcome),
    FinishedEmpty,
    Waiting,
}

pub fn run(plaid: &Plaid, access_token: Option<&str>) -> Result<Outcome> {
    let (token, url) = plaid.link_token_create(access_token)?;
    let opened = Command::new("open")
        .arg(&url)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if opened {
        eprintln!(
            "Opened Plaid Link in your browser. Waiting for you to finish (Ctrl-C to cancel)."
        );
    } else {
        eprintln!("Open this link in your browser; it expires in 30 minutes:\n{url}");
    }

    let deadline = Instant::now() + Duration::from_secs(LINK_LIFETIME_SECS);
    let mut finished_at: Option<Instant> = None;
    while Instant::now() < deadline {
        thread::sleep(POLL);
        match state(&plaid.link_token_get(&token)?, access_token.is_some()) {
            State::Done(outcome) => return Ok(outcome),
            State::Waiting => finished_at = None,
            State::FinishedEmpty => {
                let since = *finished_at.get_or_insert_with(Instant::now);
                if since.elapsed() > RESULT_GRACE {
                    return Ok(Outcome::Exited(
                        "Link finished without connecting an institution".into(),
                    ));
                }
            }
        }
    }
    Err(Error::msg("the Link session expired before it finished"))
}

fn state(resp: &Value, update: bool) -> State {
    let sessions = resp["link_sessions"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let finished = |s: &&Value| !s["finished_at"].is_null();

    let added: Vec<Value> = sessions
        .iter()
        .filter(finished)
        .flat_map(|s| {
            s["results"]["item_add_results"]
                .as_array()
                .cloned()
                .unwrap_or_default()
        })
        .collect();
    if !added.is_empty() {
        return State::Done(Outcome::Added(added));
    }
    // A user who closes Link and reopens the URL starts a second session; wait for it.
    if sessions.is_empty() || sessions.iter().any(|s| s["finished_at"].is_null()) {
        return State::Waiting;
    }
    if let Some(exit) = sessions
        .iter()
        .rev()
        .map(|s| &s["exit"])
        .find(|e| !e.is_null())
    {
        return State::Done(Outcome::Exited(describe_exit(exit)));
    }
    if update {
        return State::Done(Outcome::Updated);
    }
    State::FinishedEmpty
}

fn describe_exit(exit: &Value) -> String {
    let err = &exit["error"];
    if let Some(code) = err["error_code"].as_str() {
        let msg = err["display_message"]
            .as_str()
            .or_else(|| err["error_message"].as_str())
            .unwrap_or("");
        return format!("Link exited with {code}: {msg}");
    }
    match exit["metadata"]["status"].as_str() {
        Some(status) => format!("Link was closed ({status})"),
        None => "Link was closed".into(),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn done(s: State) -> Option<Outcome> {
        match s {
            State::Done(o) => Some(o),
            _ => None,
        }
    }

    #[test]
    fn waits_until_a_session_finishes() {
        assert!(matches!(
            state(&json!({"link_sessions": []}), false),
            State::Waiting
        ));
        let r = json!({"link_sessions": [{"finished_at": null, "results": null, "exit": null}]});
        assert!(matches!(state(&r, false), State::Waiting));
    }

    #[test]
    fn returns_added_items() {
        let r = json!({"link_sessions": [{
            "finished_at": "2026-12-06T00:00:00Z",
            "results": {"item_add_results": [{"public_token": "public-x", "institution": {"name": "Bank"}}]},
            "exit": null,
        }]});
        match done(state(&r, false)) {
            Some(Outcome::Added(v)) => assert_eq!(v[0]["public_token"], "public-x"),
            _ => panic!("expected Added"),
        }
    }

    #[test]
    fn reports_exit_and_update() {
        let exited = json!({"link_sessions": [{
            "finished_at": "2026-12-06T00:00:00Z", "results": null,
            "exit": {"error": {"error_code": "INVALID_CREDENTIALS", "display_message": "bad password"}},
        }]});
        match done(state(&exited, false)) {
            Some(Outcome::Exited(m)) => assert!(m.contains("INVALID_CREDENTIALS"), "{m}"),
            _ => panic!("expected Exited"),
        }
        let updated = json!({"link_sessions": [{"finished_at": "2026-12-06T00:00:00Z", "results": null, "exit": null}]});
        assert!(matches!(
            done(state(&updated, true)),
            Some(Outcome::Updated)
        ));
        assert!(matches!(state(&updated, false), State::FinishedEmpty));
    }
}

use std::time::Duration;

use serde_json::{Value, json};

use crate::config::Env;
use crate::error::{Error, Result};
use crate::sync::Api;

const API_VERSION: &str = "2020-09-14";
const HISTORY_DAYS: u32 = 730;
const PAGE_SIZE: u32 = 500;
pub const LINK_LIFETIME_SECS: u64 = 30 * 60;

pub struct Plaid {
    agent: ureq::Agent,
    host: &'static str,
    client_id: String,
    secret: String,
}

enum Retry {
    Yes,
    No,
}

impl Plaid {
    pub fn new(env: Env, client_id: String, secret: String) -> Plaid {
        use ureq::tls::{RootCerts, TlsConfig, TlsProvider};
        let tls = TlsConfig::builder()
            .provider(TlsProvider::NativeTls)
            .root_certs(RootCerts::PlatformVerifier)
            .build();
        let agent = ureq::Agent::config_builder()
            .tls_config(tls)
            .https_only(true)
            .http_status_as_error(false)
            .timeout_global(Some(Duration::from_secs(120)))
            .user_agent("fin")
            .build()
            .into();
        Plaid {
            agent,
            host: env.host(),
            client_id,
            secret,
        }
    }

    /// Calls that are safe to repeat retry on network errors, 429, and 5xx. Exchanging a
    /// public token or removing an item is not, so those get one attempt.
    fn post(&self, path: &str, body: &Value, retry: Retry) -> Result<Value> {
        let attempts = match retry {
            Retry::Yes => 3,
            Retry::No => 1,
        };
        let mut attempt = 0;
        loop {
            attempt += 1;
            match self.send(path, body) {
                Ok(v) => return Ok(v),
                Err((e, transient)) if !transient || attempt >= attempts => return Err(e),
                Err(_) => std::thread::sleep(Duration::from_secs(1 << attempt)),
            }
        }
    }

    fn send(&self, path: &str, body: &Value) -> std::result::Result<Value, (Error, bool)> {
        let url = format!("{}{path}", self.host);
        let transport = |e: ureq::Error| (Error::msg(format!("{path}: {e}")), true);
        let mut resp = self
            .agent
            .post(&url)
            .header("Content-Type", "application/json")
            .header("PLAID-CLIENT-ID", &self.client_id)
            .header("PLAID-SECRET", &self.secret)
            .header("Plaid-Version", API_VERSION)
            .send(body.to_string())
            .map_err(transport)?;
        let status = resp.status().as_u16();
        let text = resp
            .body_mut()
            .with_config()
            .limit(64 << 20)
            .read_to_string()
            .map_err(transport)?;
        let parsed: Option<Value> = serde_json::from_str(&text).ok();
        if status < 400 {
            return parsed
                .ok_or_else(|| (Error::msg(format!("{path}: response is not JSON")), false));
        }
        let transient = status == 429 || status >= 500;
        let err = match parsed {
            Some(v) if v.get("error_code").is_some() => {
                let s = |k: &str| v.get(k).and_then(Value::as_str).unwrap_or("").to_owned();
                let message = Some(s("display_message"))
                    .filter(|m| !m.is_empty())
                    .unwrap_or_else(|| s("error_message"));
                Error::Plaid {
                    code: s("error_code"),
                    message,
                    request_id: s("request_id"),
                }
            }
            _ => Error::msg(format!("{path}: HTTP {status}")),
        };
        Err((err, transient))
    }

    /// Returns (link_token, hosted_link_url). With an access token, Link opens in update mode
    /// to repair that item's login instead of adding a new one.
    ///
    /// Either way the user consents to Investments without it being required, so any bank can
    /// still link; sync uses it only for items that have investment accounts, and an older item
    /// gains the consent the next time it goes through update mode.
    pub fn link_token_create(&self, access_token: Option<&str>) -> Result<(String, String)> {
        let mut body = json!({
            "client_name": "finance",
            "language": "en",
            "country_codes": ["US"],
            "user": {"client_user_id": "self"},
            "hosted_link": {"url_lifetime_seconds": LINK_LIFETIME_SECS},
            "additional_consented_products": ["investments"],
        });
        match access_token {
            Some(t) => body["access_token"] = json!(t),
            None => {
                body["products"] = json!(["transactions"]);
                body["transactions"] = json!({"days_requested": HISTORY_DAYS});
            }
        }
        let r = self.post("/link/token/create", &body, Retry::No)?;
        Ok((
            str_field(&r, "link_token")?,
            str_field(&r, "hosted_link_url")?,
        ))
    }

    pub fn link_token_get(&self, link_token: &str) -> Result<Value> {
        self.post(
            "/link/token/get",
            &json!({"link_token": link_token}),
            Retry::Yes,
        )
    }

    /// Returns (access_token, item_id).
    pub fn exchange(&self, public_token: &str) -> Result<(String, String)> {
        let r = self.post(
            "/item/public_token/exchange",
            &json!({"public_token": public_token}),
            Retry::No,
        )?;
        Ok((str_field(&r, "access_token")?, str_field(&r, "item_id")?))
    }

    pub fn item_remove(&self, access_token: &str) -> Result<()> {
        self.post(
            "/item/remove",
            &json!({"access_token": access_token}),
            Retry::No,
        )?;
        Ok(())
    }

    pub fn institution_name(&self, institution_id: &str) -> Result<String> {
        let r = self.post(
            "/institutions/get_by_id",
            &json!({"institution_id": institution_id, "country_codes": ["US"]}),
            Retry::Yes,
        )?;
        str_field(&r["institution"], "name")
    }

    pub fn sandbox_public_token(&self, institution_id: &str) -> Result<String> {
        let r = self.post(
            "/sandbox/public_token/create",
            &json!({
                "institution_id": institution_id,
                "initial_products": ["transactions"],
                "options": {"transactions": {"days_requested": HISTORY_DAYS}},
            }),
            Retry::No,
        )?;
        str_field(&r, "public_token")
    }
}

impl Api for Plaid {
    fn accounts(&self, access_token: &str) -> Result<Value> {
        self.post(
            "/accounts/get",
            &json!({"access_token": access_token}),
            Retry::Yes,
        )
    }

    fn transactions_sync(&self, access_token: &str, cursor: Option<&str>) -> Result<Value> {
        let mut body = json!({
            "access_token": access_token,
            "count": PAGE_SIZE,
            "options": {"include_original_description": true},
        });
        if let Some(c) = cursor {
            body["cursor"] = json!(c);
        }
        self.post("/transactions/sync", &body, Retry::Yes)
    }

    fn investments_holdings(&self, access_token: &str) -> Result<Value> {
        self.post(
            "/investments/holdings/get",
            &json!({"access_token": access_token}),
            Retry::Yes,
        )
    }

    fn investments_transactions(
        &self,
        access_token: &str,
        start: &str,
        end: &str,
        offset: usize,
    ) -> Result<Value> {
        self.post(
            "/investments/transactions/get",
            &json!({
                "access_token": access_token,
                "start_date": start,
                "end_date": end,
                "options": {"count": PAGE_SIZE, "offset": offset},
            }),
            Retry::Yes,
        )
    }
}

fn str_field(v: &Value, k: &str) -> Result<String> {
    v.get(k)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| Error::msg(format!("Plaid response is missing {k}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "network: cargo test -- --ignored"]
    fn reaches_plaid_and_parses_errors() {
        let p = Plaid::new(Env::Sandbox, "0".repeat(24), "0".repeat(30));
        let err = p.institution_name("ins_109508").unwrap_err();
        assert_eq!(err.plaid_code(), Some("INVALID_API_KEYS"), "{err}");
    }
}

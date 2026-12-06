use serde_json::Value;

use crate::error::{Error, Result};

pub const MUTATION: &str = "TRANSACTIONS_SYNC_MUTATION_DURING_PAGINATION";
pub const HISTORY_COMPLETE: &str = "HISTORICAL_UPDATE_COMPLETE";
const ATTEMPTS: usize = 3;

pub trait Api: Sync {
    fn accounts(&self, access_token: &str) -> Result<Value>;
    fn transactions_sync(&self, access_token: &str, cursor: Option<&str>) -> Result<Value>;
}

/// Everything one /transactions/sync run returned, held in memory until it is complete.
#[derive(Default, Debug)]
pub struct Fetched {
    pub accounts: Vec<Value>,
    pub added: Vec<Value>,
    pub modified: Vec<Value>,
    pub removed: Vec<String>,
    pub cursor: String,
    pub status: Option<String>,
}

/// Pages through /transactions/sync from `start`. Plaid requires restarting from the
/// original cursor when the data changes mid-pagination, so nothing is kept from a failed run.
pub fn fetch(api: &dyn Api, access_token: &str, start: Option<&str>) -> Result<Fetched> {
    for _ in 0..ATTEMPTS {
        match fetch_once(api, access_token, start) {
            Err(e) if e.plaid_code() == Some(MUTATION) => continue,
            result => return result,
        }
    }
    Err(Error::Plaid {
        code: MUTATION.into(),
        message: format!("data kept changing; gave up after {ATTEMPTS} attempts"),
        request_id: String::new(),
    })
}

fn take_array(page: &mut Value, key: &str) -> Vec<Value> {
    match page.get_mut(key).map(Value::take) {
        Some(Value::Array(v)) => v,
        _ => Vec::new(),
    }
}

fn fetch_once(api: &dyn Api, access_token: &str, start: Option<&str>) -> Result<Fetched> {
    let mut f = Fetched::default();
    let mut cursor = start.map(str::to_owned);
    loop {
        let mut page = api.transactions_sync(access_token, cursor.as_deref())?;
        f.added.extend(take_array(&mut page, "added"));
        f.modified.extend(take_array(&mut page, "modified"));
        for r in take_array(&mut page, "removed") {
            match r.get("transaction_id").and_then(Value::as_str) {
                Some(id) => f.removed.push(id.to_owned()),
                None => return Err(Error::msg("Plaid removed entry is missing transaction_id")),
            }
        }
        let next = page
            .get("next_cursor")
            .and_then(Value::as_str)
            .ok_or_else(|| Error::msg("Plaid response is missing next_cursor"))?
            .to_owned();
        f.status = page
            .get("transactions_update_status")
            .and_then(Value::as_str)
            .map(str::to_owned);
        if !page
            .get("has_more")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            f.accounts = take_array(&mut page, "accounts");
            f.cursor = next;
            break;
        }
        cursor = Some(next);
    }
    if f.accounts.is_empty() {
        f.accounts = take_array(&mut api.accounts(access_token)?, "accounts");
    }
    Ok(f)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Mutex;

    use serde_json::json;

    use super::*;
    use crate::db;

    fn account() -> Value {
        json!({
            "account_id": "acc1", "name": "Checking", "mask": "0000", "type": "depository",
            "subtype": "checking",
            "balances": {"current": 100.0, "available": 90.0, "limit": null, "iso_currency_code": "USD"},
        })
    }

    fn txn(id: &str, amount: f64, pending: bool) -> Value {
        json!({
            "transaction_id": id, "account_id": "acc1", "date": "2026-12-01", "name": format!("T {id}"),
            "merchant_name": null, "amount": amount, "iso_currency_code": "USD", "pending": pending,
            "personal_finance_category": {"primary": "FOOD_AND_DRINK", "detailed": "FOOD_AND_DRINK_COFFEE"},
            "payment_channel": "in store",
        })
    }

    fn page(
        added: Vec<Value>,
        modified: Vec<Value>,
        removed: &[&str],
        next: &str,
        has_more: bool,
    ) -> Value {
        let removed: Vec<Value> = removed
            .iter()
            .map(|id| json!({"transaction_id": id}))
            .collect();
        json!({
            "added": added, "modified": modified, "removed": removed, "next_cursor": next,
            "has_more": has_more, "transactions_update_status": "HISTORICAL_UPDATE_COMPLETE",
        })
    }

    struct Fake {
        pages: HashMap<Option<String>, Value>,
        fail_once_on: Mutex<Option<(String, &'static str)>>,
        calls: Mutex<Vec<Option<String>>>,
        account_calls: Mutex<usize>,
    }

    impl Fake {
        fn new(pages: Vec<(Option<&str>, Value)>) -> Fake {
            Fake {
                pages: pages
                    .into_iter()
                    .map(|(k, v)| (k.map(str::to_owned), v))
                    .collect(),
                fail_once_on: Mutex::new(None),
                calls: Mutex::new(Vec::new()),
                account_calls: Mutex::new(0),
            }
        }

        fn failing_once(self, cursor: &str, code: &'static str) -> Fake {
            *self.fail_once_on.lock().unwrap() = Some((cursor.to_owned(), code));
            self
        }

        fn calls(&self) -> Vec<Option<String>> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl Api for Fake {
        fn accounts(&self, _: &str) -> Result<Value> {
            *self.account_calls.lock().unwrap() += 1;
            Ok(json!({"accounts": [account()]}))
        }

        fn transactions_sync(&self, _: &str, cursor: Option<&str>) -> Result<Value> {
            self.calls.lock().unwrap().push(cursor.map(str::to_owned));
            let mut fail = self.fail_once_on.lock().unwrap();
            if let Some((c, code)) = fail.as_ref()
                && Some(c.as_str()) == cursor
            {
                let code = code.to_string();
                *fail = None;
                return Err(Error::Plaid {
                    code,
                    message: String::new(),
                    request_id: String::new(),
                });
            }
            Ok(self.pages[&cursor.map(str::to_owned)].clone())
        }
    }

    fn setup() -> rusqlite::Connection {
        let mut conn = db::open_memory().unwrap();
        db::add_item(&mut conn, "item1", "tok", Some("ins_1"), Some("Bank")).unwrap();
        conn
    }

    fn run(conn: &mut rusqlite::Connection, api: &Fake, as_of: &str) -> Fetched {
        let cursor = db::item(conn, "item1").unwrap().unwrap().cursor;
        let f = fetch(api, "tok", cursor.as_deref()).unwrap();
        db::apply_sync(conn, "item1", &f, as_of).unwrap();
        f
    }

    fn count(conn: &rusqlite::Connection, table: &str) -> i64 {
        conn.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))
            .unwrap()
    }

    #[test]
    fn pages_then_incremental() {
        let mut conn = setup();
        let mut last = page(
            vec![txn("c", -100.0, false)],
            vec![txn("a", 6.0, false)],
            &["b"],
            "c3",
            false,
        );
        last["accounts"] = json!([account()]);
        let api = Fake::new(vec![
            (
                None,
                page(vec![txn("a", 5.0, false)], vec![], &[], "c1", true),
            ),
            (
                Some("c1"),
                page(vec![txn("b", 7.5, true)], vec![], &[], "c2", false),
            ),
            (Some("c2"), last),
        ]);

        let f = run(&mut conn, &api, "2026-12-05");
        assert_eq!(f.added.len(), 2);
        assert_eq!(
            db::item(&conn, "item1").unwrap().unwrap().cursor.as_deref(),
            Some("c2")
        );
        assert_eq!(count(&conn, "transactions"), 2);
        assert_eq!(*api.account_calls.lock().unwrap(), 1);

        run(&mut conn, &api, "2026-12-06");
        assert_eq!(
            *api.account_calls.lock().unwrap(),
            1,
            "accounts come from the sync page"
        );
        let mut stmt = conn
            .prepare("SELECT transaction_id, flow FROM v_transactions ORDER BY 1")
            .unwrap();
        let rows: Vec<(String, f64)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(rows, vec![("a".into(), -6.0), ("c".into(), 100.0)]);
        assert_eq!(count(&conn, "balances"), 2);
        let raw: String = conn
            .query_row(
                "SELECT raw FROM transactions WHERE transaction_id = 'a'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(serde_json::from_str::<Value>(&raw).unwrap()["amount"], 6.0);
        let status: String = conn
            .query_row("SELECT sync_status FROM items", [], |r| r.get(0))
            .unwrap();
        assert_eq!(status, HISTORY_COMPLETE);
    }

    #[test]
    fn mutation_restarts_from_the_start_cursor() {
        let mut conn = setup();
        let api = Fake::new(vec![
            (
                None,
                page(vec![txn("a", 1.0, false)], vec![], &[], "c1", true),
            ),
            (
                Some("c1"),
                page(vec![txn("b", 2.0, false)], vec![], &[], "c2", false),
            ),
        ])
        .failing_once("c1", MUTATION);
        let f = run(&mut conn, &api, "2026-12-05");
        assert_eq!(
            api.calls(),
            vec![None, Some("c1".into()), None, Some("c1".into())]
        );
        assert_eq!((f.added.len(), count(&conn, "transactions")), (2, 2));
    }

    #[test]
    fn failed_fetch_writes_nothing() {
        let conn = setup();
        let api = Fake::new(vec![(
            None,
            page(vec![txn("a", 1.0, false)], vec![], &[], "c1", true),
        )])
        .failing_once("c1", "ITEM_LOGIN_REQUIRED");
        let err = fetch(&api, "tok", None).unwrap_err();
        assert_eq!(err.plaid_code(), Some("ITEM_LOGIN_REQUIRED"));
        assert_eq!(count(&conn, "transactions"), 0);
        assert_eq!(db::item(&conn, "item1").unwrap().unwrap().cursor, None);
    }

    #[test]
    fn empty_cursor_keeps_previous() {
        let mut conn = setup();
        let f = Fetched {
            cursor: "c9".into(),
            ..Default::default()
        };
        db::apply_sync(&mut conn, "item1", &f, "2026-12-05").unwrap();
        db::apply_sync(&mut conn, "item1", &Fetched::default(), "2026-12-05").unwrap();
        assert_eq!(
            db::item(&conn, "item1").unwrap().unwrap().cursor.as_deref(),
            Some("c9")
        );
    }

    #[test]
    fn transaction_for_unknown_account_keeps_it() {
        let mut conn = setup();
        let mut t = txn("z", 3.0, false);
        t["account_id"] = json!("closed");
        let f = Fetched {
            added: vec![t],
            cursor: "c1".into(),
            ..Default::default()
        };
        db::apply_sync(&mut conn, "item1", &f, "2026-12-05").unwrap();
        assert_eq!(count(&conn, "transactions"), 1);
    }
}

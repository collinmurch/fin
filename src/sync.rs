use rusqlite::{Connection, OptionalExtension, params};
use serde_json::Value;

use crate::db::{self, Item};
use crate::error::{Error, Result};

pub const HISTORY_COMPLETE: &str = "HISTORICAL_UPDATE_COMPLETE";
const MUTATION: &str = "TRANSACTIONS_SYNC_MUTATION_DURING_PAGINATION";
const ATTEMPTS: usize = 3;

pub trait Api: Sync {
    fn accounts(&self, access_token: &str) -> Result<Value>;
    fn transactions_sync(&self, access_token: &str, cursor: Option<&str>) -> Result<Value>;
}

/// Everything one /transactions/sync run returned, held in memory until it is complete.
#[derive(Default, Debug)]
pub struct Fetched {
    /// The cursor the run started from; the write is skipped if the item has moved on since.
    pub start: Option<String>,
    pub accounts: Vec<Value>,
    pub added: Vec<Value>,
    pub modified: Vec<Value>,
    pub removed: Vec<String>,
    pub cursor: String,
    pub status: Option<String>,
}

pub enum Outcome {
    Synced(Fetched),
    /// Another sync wrote this item first, or it was unlinked meanwhile; nothing was written.
    Skipped,
    Failed(Error),
}

/// Syncs every linked item. Fetching runs in parallel over the network; then one transaction
/// writes each item in its own savepoint, so a failed item leaves the rest, and rebuilds the
/// derived tables once. A failed item's error is saved on it, for `fin items`.
pub fn run(conn: &mut Connection, api: &dyn Api, today: &str) -> Result<Vec<(Item, Outcome)>> {
    let items = db::active_items(conn)?;
    let tokens: Vec<Result<String>> = items
        .iter()
        .map(|i| {
            db::access_token(conn, &i.item_id)?
                .ok_or_else(|| Error::msg(format!("no access token stored for item {}", i.item_id)))
        })
        .collect();
    let fetched: Vec<Result<Fetched>> = std::thread::scope(|s| {
        let handles: Vec<_> = items
            .iter()
            .zip(tokens)
            .map(|(item, token)| s.spawn(move || fetch(api, &token?, item.cursor.as_deref())))
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().expect("sync thread panicked"))
            .collect()
    });

    db::atomically(conn, |conn| {
        let mut outcomes = Vec::with_capacity(items.len());
        for (item, fetched) in items.into_iter().zip(fetched) {
            let written = fetched.and_then(|f| {
                db::atomically(conn, |c| write(c, &item.item_id, &f, today)).map(|w| (w, f))
            });
            let outcome = match written {
                Ok((true, f)) => Outcome::Synced(f),
                Ok((false, _)) => Outcome::Skipped,
                Err(e) => {
                    db::set_error(conn, &item.item_id, Some(&e.to_string()))?;
                    Outcome::Failed(e)
                }
            };
            outcomes.push((item, outcome));
        }
        if outcomes
            .iter()
            .any(|(_, o)| matches!(o, Outcome::Synced(_)))
        {
            db::rebuild_derived(conn)?;
        }
        Ok(outcomes)
    })
}

/// Pages through /transactions/sync from `start`. Plaid requires restarting from the
/// original cursor when the data changes mid-pagination, so nothing is kept from a failed run.
fn fetch(api: &dyn Api, access_token: &str, start: Option<&str>) -> Result<Fetched> {
    for _ in 0..ATTEMPTS {
        match fetch_once(api, access_token, start) {
            Err(e) if e.plaid_code() == Some(MUTATION) => continue,
            result => return result,
        }
    }
    Err(Error::msg(format!(
        "{MUTATION}: Plaid's data kept changing; gave up after {ATTEMPTS} attempts"
    )))
}

fn take_array(page: &mut Value, key: &str) -> Vec<Value> {
    match page.get_mut(key).map(Value::take) {
        Some(Value::Array(v)) => v,
        _ => Vec::new(),
    }
}

fn fetch_once(api: &dyn Api, access_token: &str, start: Option<&str>) -> Result<Fetched> {
    let mut f = Fetched {
        start: start.map(str::to_owned),
        ..Fetched::default()
    };
    let mut cursor = f.start.clone();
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
        let next = field(&page, "next_cursor")?.to_owned();
        f.status = opt_str(&page, "transactions_update_status").map(str::to_owned);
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

fn field<'a>(v: &'a Value, k: &str) -> Result<&'a str> {
    opt_str(v, k).ok_or_else(|| Error::msg(format!("Plaid response is missing {k}")))
}

fn opt_str<'a>(v: &'a Value, k: &str) -> Option<&'a str> {
    v.get(k).and_then(Value::as_str)
}

fn opt_f64(v: &Value, k: &str) -> Option<f64> {
    v.get(k).and_then(Value::as_f64)
}

fn currency(v: &Value) -> Option<&str> {
    opt_str(v, "iso_currency_code").or_else(|| opt_str(v, "unofficial_currency_code"))
}

/// Writes one item's sync run: accounts, today's balances, transaction changes, and the new
/// cursor. Returns false, having written nothing, if the item's cursor is no longer the one
/// the run started from. The caller supplies the transaction and rebuilds derived tables.
fn write(conn: &Connection, item_id: &str, f: &Fetched, as_of: &str) -> Result<bool> {
    let cursor: Option<Option<String>> = conn
        .query_row(
            "SELECT cursor FROM items WHERE item_id = ? AND removed_at IS NULL",
            [item_id],
            |r| r.get(0),
        )
        .optional()?;
    if cursor.as_ref() != Some(&f.start) {
        return Ok(false);
    }

    let mut upsert_account = conn.prepare(
        "INSERT INTO accounts (account_id, item_id, name, official_name, mask, type, subtype, currency)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT (account_id) DO UPDATE SET
           name = excluded.name, official_name = excluded.official_name, mask = excluded.mask,
           type = excluded.type, subtype = excluded.subtype, currency = excluded.currency",
    )?;
    let mut balance = conn.prepare(
        "INSERT OR REPLACE INTO balances (account_id, as_of, current, available, credit_limit)
         VALUES (?, ?, ?, ?, ?)",
    )?;
    for a in &f.accounts {
        let id = field(a, "account_id")?;
        let b = a.get("balances").unwrap_or(&Value::Null);
        upsert_account.execute(params![
            id,
            item_id,
            opt_str(a, "name"),
            opt_str(a, "official_name"),
            opt_str(a, "mask"),
            opt_str(a, "type"),
            opt_str(a, "subtype"),
            currency(b),
        ])?;
        balance.execute(params![
            id,
            as_of,
            opt_f64(b, "current"),
            opt_f64(b, "available"),
            opt_f64(b, "limit"),
        ])?;
    }

    // Closed accounts can still have transactions; keep them rather than fail the item.
    let mut placeholder =
        conn.prepare("INSERT OR IGNORE INTO accounts (account_id, item_id) VALUES (?, ?)")?;
    let mut upsert_txn = conn.prepare(
        "INSERT OR REPLACE INTO transactions (transaction_id, account_id, date, authorized_date,
           name, merchant_name, amount, currency, pending, category, category_detailed,
           payment_channel, raw)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )?;
    for t in f.added.iter().chain(&f.modified) {
        let account_id = field(t, "account_id")?;
        placeholder.execute(params![account_id, item_id])?;
        let amount = opt_f64(t, "amount")
            .ok_or_else(|| Error::msg("Plaid transaction is missing amount"))?;
        let pfc = t.get("personal_finance_category").unwrap_or(&Value::Null);
        upsert_txn.execute(params![
            field(t, "transaction_id")?,
            account_id,
            field(t, "date")?,
            opt_str(t, "authorized_date"),
            opt_str(t, "name"),
            opt_str(t, "merchant_name"),
            amount,
            currency(t),
            t.get("pending").and_then(Value::as_bool).unwrap_or(false),
            opt_str(pfc, "primary"),
            opt_str(pfc, "detailed"),
            opt_str(t, "payment_channel"),
            t.to_string(),
        ])?;
    }

    // A posted transaction replaces its pending version under a new id; notes follow it.
    let mut follow = conn.prepare(
        "UPDATE OR IGNORE note_transactions SET transaction_id = ?1 WHERE transaction_id = ?2",
    )?;
    let mut unfollowed = conn.prepare("DELETE FROM note_transactions WHERE transaction_id = ?")?;
    for t in &f.added {
        if let Some(pending_id) = opt_str(t, "pending_transaction_id") {
            follow.execute(params![field(t, "transaction_id")?, pending_id])?;
            unfollowed.execute([pending_id])?;
        }
    }

    let mut delete = conn.prepare("DELETE FROM transactions WHERE transaction_id = ?")?;
    for id in &f.removed {
        delete.execute([id])?;
    }

    conn.execute(
        &format!(
            "UPDATE items SET cursor = coalesce(nullif(?, ''), cursor), sync_status = ?,
               synced_at = {}, error = NULL
             WHERE item_id = ?",
            db::NOW
        ),
        params![f.cursor, f.status, item_id],
    )?;
    Ok(true)
}

/// For tests elsewhere: writes `f` as the next run for `item_id`, as `run` would.
#[cfg(test)]
pub fn apply(conn: &mut Connection, item_id: &str, mut f: Fetched, as_of: &str) -> Result<()> {
    f.start = db::item(conn, item_id)?.and_then(|i| i.cursor);
    db::atomically(conn, |c| {
        assert!(
            write(c, item_id, &f, as_of)?,
            "item {item_id} is not active"
        );
        db::rebuild_derived(c)
    })
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Mutex;

    use serde_json::json;

    use super::*;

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

    /// Serves pages by cursor. An item whose access token is "expired" needs a new login, and
    /// one whose token is "broken" gets a good transaction and then one missing its amount.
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

    fn plaid_error(code: &str) -> Error {
        Error::Plaid {
            code: code.into(),
            message: String::new(),
            request_id: String::new(),
        }
    }

    impl Api for Fake {
        fn accounts(&self, _: &str) -> Result<Value> {
            *self.account_calls.lock().unwrap() += 1;
            Ok(json!({"accounts": [account()]}))
        }

        fn transactions_sync(&self, token: &str, cursor: Option<&str>) -> Result<Value> {
            match token {
                "expired" => return Err(plaid_error("ITEM_LOGIN_REQUIRED")),
                "broken" => {
                    let mut bad = txn("bad", 1.0, false);
                    bad.as_object_mut().unwrap().remove("amount");
                    return Ok(page(
                        vec![txn("good", 1.0, false), bad],
                        vec![],
                        &[],
                        "b1",
                        false,
                    ));
                }
                _ => {}
            }
            self.calls.lock().unwrap().push(cursor.map(str::to_owned));
            let mut fail = self.fail_once_on.lock().unwrap();
            if let Some((c, code)) = fail.as_ref()
                && Some(c.as_str()) == cursor
            {
                let err = plaid_error(code);
                *fail = None;
                return Err(err);
            }
            Ok(self.pages[&cursor.map(str::to_owned)].clone())
        }
    }

    fn setup() -> Connection {
        let mut conn = db::open_memory().unwrap();
        db::add_item(&mut conn, "item1", "tok", Some("ins_1"), Some("Bank")).unwrap();
        conn
    }

    fn sync(conn: &mut Connection, api: &Fake, today: &str) -> Vec<(Item, Outcome)> {
        run(conn, api, today).unwrap()
    }

    fn one<T: rusqlite::types::FromSql>(conn: &Connection, sql: &str) -> T {
        conn.query_row(sql, [], |r| r.get(0)).unwrap()
    }

    fn cursor(conn: &Connection) -> Option<String> {
        db::item(conn, "item1").unwrap().unwrap().cursor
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

        let outcomes = sync(&mut conn, &api, "2026-12-05");
        assert!(matches!(&outcomes[0].1, Outcome::Synced(f) if f.added.len() == 2));
        assert_eq!(cursor(&conn).as_deref(), Some("c2"));
        assert_eq!(one::<i64>(&conn, "SELECT count(*) FROM transactions"), 2);
        assert_eq!(*api.account_calls.lock().unwrap(), 1);

        sync(&mut conn, &api, "2026-12-06");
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
        assert_eq!(one::<i64>(&conn, "SELECT count(*) FROM balances"), 2);
        let raw: String = one(
            &conn,
            "SELECT raw FROM transactions WHERE transaction_id = 'a'",
        );
        assert_eq!(serde_json::from_str::<Value>(&raw).unwrap()["amount"], 6.0);
        let status: String = one(&conn, "SELECT sync_status FROM items");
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
        sync(&mut conn, &api, "2026-12-05");
        assert_eq!(
            api.calls(),
            vec![None, Some("c1".into()), None, Some("c1".into())]
        );
        assert_eq!(one::<i64>(&conn, "SELECT count(*) FROM transactions"), 2);
    }

    #[test]
    fn a_failed_item_writes_nothing_and_the_others_still_sync() {
        let mut conn = setup();
        db::add_item(&mut conn, "item2", "expired", None, Some("Other")).unwrap();
        db::add_item(&mut conn, "item3", "tok", None, Some("Third")).unwrap();
        conn.execute("DELETE FROM secrets WHERE name = 'access_token.item3'", [])
            .unwrap();
        let api = Fake::new(vec![(
            None,
            page(vec![txn("a", 1.0, false)], vec![], &[], "c1", true),
        )])
        .failing_once("c1", "INTERNAL_SERVER_ERROR");
        let outcomes = sync(&mut conn, &api, "2026-12-05");
        assert!(
            outcomes
                .iter()
                .all(|(_, o)| matches!(o, Outcome::Failed(_)))
        );
        assert_eq!(one::<i64>(&conn, "SELECT count(*) FROM transactions"), 0);
        assert_eq!(cursor(&conn), None);

        let api = Fake::new(vec![(
            None,
            page(vec![txn("a", 1.0, false)], vec![], &[], "c1", false),
        )]);
        let outcomes = sync(&mut conn, &api, "2026-12-05");
        let states: Vec<(&str, bool)> = outcomes
            .iter()
            .map(|(i, o)| (i.item_id.as_str(), matches!(o, Outcome::Synced(_))))
            .collect();
        assert_eq!(
            states,
            vec![("item1", true), ("item2", false), ("item3", false)]
        );
        assert_eq!(one::<i64>(&conn, "SELECT count(*) FROM transactions"), 1);
        let errors: String = one(
            &conn,
            "SELECT group_concat(item_id || ': ' || coalesce(error, 'ok'), ', ')
             FROM (SELECT * FROM items ORDER BY item_id)",
        );
        assert_eq!(
            errors,
            "item1: ok, item2: ITEM_LOGIN_REQUIRED, item3: no access token stored for item item3"
        );
    }

    #[test]
    fn a_run_that_lost_a_race_is_skipped() {
        let mut conn = setup();
        let api = Fake::new(vec![(
            None,
            page(vec![txn("a", 1.0, false)], vec![], &[], "c1", false),
        )]);
        let late = fetch(&api, "tok", None).unwrap();
        sync(&mut conn, &api, "2026-12-05");
        assert_eq!(cursor(&conn).as_deref(), Some("c1"));
        let wrote = db::atomically(&mut conn, |c| write(c, "item1", &late, "2026-12-05"));
        assert!(!wrote.unwrap(), "a run from an older cursor must not write");

        let mut gone = setup();
        let early = fetch(&api, "tok", None).unwrap();
        db::remove_item(&mut gone, "item1").unwrap();
        let wrote = db::atomically(&mut gone, |c| write(c, "item1", &early, "2026-12-05"));
        assert!(!wrote.unwrap(), "an unlinked item must not be written");
        assert_eq!(one::<i64>(&gone, "SELECT count(*) FROM transactions"), 0);
    }

    #[test]
    fn a_failed_write_undoes_only_that_item() {
        let mut conn = setup();
        db::add_item(&mut conn, "item2", "broken", None, Some("Other")).unwrap();
        let api = Fake::new(vec![(
            None,
            page(vec![txn("a", 1.0, false)], vec![], &[], "c1", false),
        )]);
        let outcomes = sync(&mut conn, &api, "2026-12-05");
        assert!(matches!(outcomes[0].1, Outcome::Synced(_)));
        assert!(matches!(&outcomes[1].1, Outcome::Failed(e) if e.to_string().contains("amount")));
        let ids: String = one(
            &conn,
            "SELECT group_concat(transaction_id) FROM transactions",
        );
        assert_eq!(ids, "a", "the broken item's first transaction was undone");
        assert_eq!(db::item(&conn, "item2").unwrap().unwrap().cursor, None);
        assert!(conn.is_autocommit());
    }

    #[test]
    fn empty_cursor_keeps_previous() {
        let mut conn = setup();
        let f = Fetched {
            cursor: "c9".into(),
            ..Default::default()
        };
        apply(&mut conn, "item1", f, "2026-12-05").unwrap();
        apply(&mut conn, "item1", Fetched::default(), "2026-12-05").unwrap();
        assert_eq!(cursor(&conn).as_deref(), Some("c9"));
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
        apply(&mut conn, "item1", f, "2026-12-05").unwrap();
        assert_eq!(one::<i64>(&conn, "SELECT count(*) FROM transactions"), 1);
    }
}

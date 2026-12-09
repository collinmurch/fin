use std::collections::HashMap;

use rusqlite::{Connection, OptionalExtension, params};
use serde_json::Value;

use crate::db::{self, Item};
use crate::error::{Error, Result};
use crate::rules;

pub const HISTORY_COMPLETE: &str = "HISTORICAL_UPDATE_COMPLETE";
const MUTATION: &str = "TRANSACTIONS_SYNC_MUTATION_DURING_PAGINATION";
const NOT_READY: &str = "PRODUCT_NOT_READY";
const ATTEMPTS: usize = 3;
/// Plaid keeps 24 months of investment transactions. Every sync asks for all of them: Plaid
/// loads an item's history in the background after Investments is added, with no cursor to say
/// what's new, so a narrower window could miss history that arrives late. Writing a
/// transaction again changes nothing.
const INVESTMENT_HISTORY: &str = "-730 days";

pub trait Api: Sync {
    fn accounts(&self, access_token: &str) -> Result<Value>;
    fn transactions_sync(&self, access_token: &str, cursor: Option<&str>) -> Result<Value>;
    fn investments_holdings(&self, access_token: &str) -> Result<Value>;
    fn investments_transactions(
        &self,
        access_token: &str,
        start: &str,
        end: &str,
        offset: usize,
    ) -> Result<Value>;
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
    /// None when the item has no investment accounts. A failure here doesn't stop the item's
    /// transactions from being written; it's saved as the item's error instead.
    pub investments: Option<Result<Investments>>,
}

/// One item's holdings and investment transactions. Both are None while Plaid is still
/// loading them, which it reports as PRODUCT_NOT_READY for a while after Investments is added.
#[derive(Default, Debug)]
pub struct Investments {
    pub holdings: Option<Vec<Value>>,
    pub transactions: Option<Vec<Value>>,
    pub securities: Vec<Value>,
}

impl Investments {
    pub fn loading(&self) -> bool {
        self.holdings.is_none() || self.transactions.is_none()
    }
}

/// What writing one item changed that the fetch alone can't say: Plaid returns every investment
/// transaction and the whole holdings report each time, so what's new is worked out against the
/// database.
#[derive(Default, Debug, PartialEq)]
pub struct Changes {
    /// Investment transactions fin didn't have.
    pub new_investments: usize,
    /// None when no holdings report was written.
    pub holdings: Option<HoldingsChange>,
}

#[derive(Debug, PartialEq)]
pub struct HoldingsChange {
    pub positions: usize,
    /// Positions bought, sold, or resized since the previous report; None for an item's first.
    pub changed: Option<usize>,
}

pub enum Outcome {
    Synced(Box<Fetched>, Changes),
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
    let start: String = conn.query_row(
        &format!("SELECT date(?, '{INVESTMENT_HISTORY}')"),
        [today],
        |r| r.get(0),
    )?;
    let start = start.as_str();
    let fetched: Vec<Result<Fetched>> = std::thread::scope(|s| {
        let handles: Vec<_> = items
            .iter()
            .zip(tokens)
            .map(|(item, token)| {
                s.spawn(move || {
                    let token = token?;
                    let mut f = fetch(api, &token, item.cursor.as_deref())?;
                    if f.accounts
                        .iter()
                        .any(|a| opt_str(a, "type") == Some("investment"))
                    {
                        f.investments = Some(fetch_investments(api, &token, start, today));
                    }
                    Ok(f)
                })
            })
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
                Ok((Some(changes), f)) => Outcome::Synced(Box::new(f), changes),
                Ok((None, _)) => Outcome::Skipped,
                Err(e) => {
                    db::set_error(conn, &item.item_id, Some(&e.to_string()))?;
                    Outcome::Failed(e)
                }
            };
            outcomes.push((item, outcome));
        }
        if outcomes
            .iter()
            .any(|(_, o)| matches!(o, Outcome::Synced(..)))
        {
            rules::warn(&db::rebuild_derived(conn)?);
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

/// Holdings, then investment transactions from `start` to `end`, a page at a time. Plaid pages
/// these by offset, not cursor; a transaction that slips between pages comes back next sync.
fn fetch_investments(api: &dyn Api, token: &str, start: &str, end: &str) -> Result<Investments> {
    let mut inv = Investments::default();
    let mut h = match api.investments_holdings(token) {
        Err(e) if e.plaid_code() == Some(NOT_READY) => return Ok(inv),
        r => r?,
    };
    inv.securities = securities(&mut h)?;
    let holdings = take_array(&mut h, "holdings");
    require(
        &holdings,
        "holding",
        &["account_id", "security_id", "quantity"],
    )?;
    inv.holdings = Some(holdings);

    let mut transactions = Vec::new();
    loop {
        let mut page = match api.investments_transactions(token, start, end, transactions.len()) {
            Err(e) if e.plaid_code() == Some(NOT_READY) => return Ok(inv),
            r => r?,
        };
        let total = page
            .get("total_investment_transactions")
            .and_then(Value::as_u64)
            .ok_or_else(|| Error::msg("Plaid response is missing total_investment_transactions"))?;
        inv.securities.extend(securities(&mut page)?);
        let got = take_array(&mut page, "investment_transactions");
        require(
            &got,
            "investment transaction",
            &["investment_transaction_id", "account_id", "date", "amount"],
        )?;
        let empty = got.is_empty();
        transactions.extend(got);
        if empty || transactions.len() as u64 >= total {
            break;
        }
    }
    inv.transactions = Some(transactions);
    Ok(inv)
}

fn securities(page: &mut Value) -> Result<Vec<Value>> {
    let s = take_array(page, "securities");
    require(&s, "security", &["security_id"])?;
    Ok(s)
}

/// Checks the fields the write needs, so a bad response fails here, as an Investments error,
/// rather than in the write, where it would undo the item's transactions too.
fn require(rows: &[Value], what: &str, keys: &[&str]) -> Result<()> {
    for row in rows {
        if let Some(k) = keys
            .iter()
            .find(|k| row.get(**k).is_none_or(Value::is_null))
        {
            return Err(Error::msg(format!("Plaid {what} is missing {k}")));
        }
    }
    Ok(())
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
/// cursor. Returns None, having written nothing, if the item's cursor is no longer the one
/// the run started from. The caller supplies the transaction and rebuilds derived tables.
fn write(conn: &Connection, item_id: &str, f: &Fetched, as_of: &str) -> Result<Option<Changes>> {
    let cursor: Option<Option<String>> = conn
        .query_row(
            "SELECT cursor FROM items WHERE item_id = ? AND removed_at IS NULL",
            [item_id],
            |r| r.get(0),
        )
        .optional()?;
    if cursor.as_ref() != Some(&f.start) {
        return Ok(None);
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

    // A pull from the start lists every transaction Plaid still has, but not which pending ones
    // are gone, so clear them; any still pending come back among the added.
    if f.start.is_none() {
        conn.execute(
            "DELETE FROM transactions WHERE pending
               AND account_id IN (SELECT account_id FROM accounts WHERE item_id = ?)",
            [item_id],
        )?;
    }

    // Closed accounts can still have transactions; keep them rather than fail the item.
    let mut placeholder =
        conn.prepare("INSERT OR IGNORE INTO accounts (account_id, item_id) VALUES (?, ?)")?;
    let mut upsert_txn = conn.prepare(
        "INSERT OR REPLACE INTO transactions (transaction_id, account_id, date, authorized_date,
           name, merchant_name, original_description, amount, currency, pending,
           plaid_category, plaid_detailed, payment_channel, raw)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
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
            opt_str(t, "original_description"),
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

    let (changes, error) = match &f.investments {
        Some(Ok(inv)) => (write_investments(conn, item_id, inv, as_of)?, None),
        Some(Err(e)) => (Changes::default(), Some(format!("investments: {e}"))),
        None => (Changes::default(), None),
    };
    conn.execute(
        &format!(
            "UPDATE items SET cursor = coalesce(nullif(?, ''), cursor), sync_status = ?,
               synced_at = {}, error = ?
             WHERE item_id = ?",
            db::NOW
        ),
        params![f.cursor, f.status, error, item_id],
    )?;
    Ok(Some(changes))
}

/// Each position's quantity in an item's holdings report for one day.
fn positions(
    conn: &Connection,
    item_id: &str,
    as_of: &str,
) -> Result<HashMap<(String, String), f64>> {
    let mut stmt = conn.prepare(
        "SELECT account_id, security_id, quantity FROM holdings
         WHERE as_of = ?1 AND account_id IN (SELECT account_id FROM accounts WHERE item_id = ?2)",
    )?;
    let rows = stmt.query_map(params![as_of, item_id], |r| {
        Ok(((r.get(0)?, r.get(1)?), r.get(2)?))
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Positions in one report and not the other, or with a different quantity.
fn changed(
    before: &HashMap<(String, String), f64>,
    after: &HashMap<(String, String), f64>,
) -> usize {
    let differs = |a: Option<&f64>, b: Option<&f64>| match (a, b) {
        (Some(a), Some(b)) => (a - b).abs() > 1e-9,
        _ => true,
    };
    let gone = before.keys().filter(|k| !after.contains_key(*k)).count();
    after
        .iter()
        .filter(|(k, q)| differs(before.get(*k), Some(q)))
        .count()
        + gone
}

/// Writes one item's securities, today's holdings, and new investment transactions. Today's
/// holdings replace any written earlier today, so a position sold since then disappears.
/// Holdings changes are counted against the previous report, even one from earlier today.
fn write_investments(
    conn: &Connection,
    item_id: &str,
    inv: &Investments,
    as_of: &str,
) -> Result<Changes> {
    let mut changes = Changes::default();
    let mut security = conn.prepare(
        "INSERT INTO securities (security_id, name, ticker, type, is_cash_equivalent,
           close_price, close_price_as_of, currency, raw)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT (security_id) DO UPDATE SET
           name = excluded.name, ticker = excluded.ticker, type = excluded.type,
           is_cash_equivalent = excluded.is_cash_equivalent, close_price = excluded.close_price,
           close_price_as_of = excluded.close_price_as_of, currency = excluded.currency,
           raw = excluded.raw",
    )?;
    for s in &inv.securities {
        security.execute(params![
            field(s, "security_id")?,
            opt_str(s, "name"),
            opt_str(s, "ticker_symbol"),
            opt_str(s, "type"),
            s.get("is_cash_equivalent").and_then(Value::as_bool),
            opt_f64(s, "close_price"),
            opt_str(s, "close_price_as_of"),
            currency(s),
            s.to_string(),
        ])?;
    }

    // Plaid lists every security a response mentions, but a missing one mustn't fail the item.
    let mut placeholder_security =
        conn.prepare("INSERT OR IGNORE INTO securities (security_id, raw) VALUES (?, '{}')")?;
    let mut placeholder_account =
        conn.prepare("INSERT OR IGNORE INTO accounts (account_id, item_id) VALUES (?, ?)")?;

    if let Some(holdings) = &inv.holdings {
        let previous: Option<String> = conn.query_row(
            "SELECT holdings_as_of FROM items WHERE item_id = ?",
            [item_id],
            |r| r.get(0),
        )?;
        let before = match &previous {
            Some(day) => Some(positions(conn, item_id, day)?),
            None => None,
        };
        conn.execute(
            "DELETE FROM holdings WHERE as_of = ?1
               AND account_id IN (SELECT account_id FROM accounts WHERE item_id = ?2)",
            params![as_of, item_id],
        )?;
        // Some institutions split one position into several lots; they add up to the position.
        let mut holding = conn.prepare(
            "INSERT INTO holdings (account_id, security_id, as_of, quantity, price, price_as_of,
               value, cost_basis, currency)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT (account_id, as_of, security_id) DO UPDATE SET
               quantity = quantity + excluded.quantity,
               value = value + excluded.value,
               cost_basis = cost_basis + excluded.cost_basis",
        )?;
        for h in holdings {
            let account_id = field(h, "account_id")?;
            let security_id = field(h, "security_id")?;
            placeholder_account.execute(params![account_id, item_id])?;
            placeholder_security.execute([security_id])?;
            holding.execute(params![
                account_id,
                security_id,
                as_of,
                opt_f64(h, "quantity")
                    .ok_or_else(|| Error::msg("Plaid holding is missing quantity"))?,
                opt_f64(h, "institution_price"),
                opt_str(h, "institution_price_as_of"),
                opt_f64(h, "institution_value"),
                opt_f64(h, "cost_basis"),
                currency(h),
            ])?;
        }
        conn.execute(
            "UPDATE items SET holdings_as_of = ? WHERE item_id = ?",
            params![as_of, item_id],
        )?;
        let after = positions(conn, item_id, as_of)?;
        changes.holdings = Some(HoldingsChange {
            positions: after.len(),
            changed: before.map(|b| changed(&b, &after)),
        });
    }

    let mut txn = conn.prepare(
        "INSERT OR REPLACE INTO investment_transactions (investment_transaction_id, account_id,
           security_id, date, name, type, subtype, quantity, price, amount, fees, currency, raw)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )?;
    let mut known =
        conn.prepare("SELECT 1 FROM investment_transactions WHERE investment_transaction_id = ?")?;
    for t in inv.transactions.iter().flatten() {
        let id = field(t, "investment_transaction_id")?;
        if !known.exists([&id])? {
            changes.new_investments += 1;
        }
        let account_id = field(t, "account_id")?;
        let security_id = opt_str(t, "security_id");
        placeholder_account.execute(params![account_id, item_id])?;
        if let Some(id) = security_id {
            placeholder_security.execute([id])?;
        }
        txn.execute(params![
            id,
            account_id,
            security_id,
            field(t, "date")?,
            opt_str(t, "name"),
            opt_str(t, "type"),
            opt_str(t, "subtype"),
            opt_f64(t, "quantity"),
            opt_f64(t, "price"),
            opt_f64(t, "amount")
                .ok_or_else(|| Error::msg("Plaid investment transaction is missing amount"))?,
            opt_f64(t, "fees"),
            currency(t),
            t.to_string(),
        ])?;
    }
    Ok(changes)
}

/// For tests elsewhere: writes `f` as the next run for `item_id`, as `run` would.
#[cfg(test)]
pub fn apply(conn: &mut Connection, item_id: &str, mut f: Fetched, as_of: &str) -> Result<()> {
    f.start = db::item(conn, item_id)?.and_then(|i| i.cursor);
    db::atomically(conn, |c| {
        assert!(
            write(c, item_id, &f, as_of)?.is_some(),
            "item {item_id} is not active"
        );
        db::rebuild_derived(c).map(drop)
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
    ///
    /// An item whose token is "inv" has a brokerage account, and serves `holdings` (or the
    /// Plaid error code in its place) and `inv_txns` two to a page, recording each request.
    struct Fake {
        pages: HashMap<Option<String>, Value>,
        fail_once_on: Mutex<Option<(String, &'static str)>>,
        calls: Mutex<Vec<Option<String>>>,
        account_calls: Mutex<usize>,
        holdings: Mutex<std::result::Result<Vec<Value>, &'static str>>,
        inv_txns: Vec<Value>,
        inv_calls: Mutex<Vec<(String, usize)>>,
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
                holdings: Mutex::new(Ok(Vec::new())),
                inv_txns: Vec::new(),
                inv_calls: Mutex::new(Vec::new()),
            }
        }

        fn investing(holdings: Vec<Value>, inv_txns: Vec<Value>) -> Fake {
            Fake {
                holdings: Mutex::new(Ok(holdings)),
                inv_txns,
                ..Fake::new(vec![])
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
                "inv" => {
                    let mut p = page(vec![], vec![], &[], "i1", false);
                    p["accounts"] = json!([brokerage()]);
                    return Ok(p);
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

        fn investments_holdings(&self, _: &str) -> Result<Value> {
            match &*self.holdings.lock().unwrap() {
                Ok(h) => Ok(json!({"holdings": h, "securities": [security("s1", "VTI")]})),
                Err(code) => Err(plaid_error(code)),
            }
        }

        fn investments_transactions(
            &self,
            _: &str,
            start: &str,
            end: &str,
            offset: usize,
        ) -> Result<Value> {
            self.inv_calls
                .lock()
                .unwrap()
                .push((start.to_owned(), offset));
            let all: Vec<&Value> = self
                .inv_txns
                .iter()
                .filter(|t| (start..=end).contains(&t["date"].as_str().unwrap()))
                .collect();
            let page: Vec<&Value> = all.iter().skip(offset).take(2).copied().collect();
            Ok(json!({
                "investment_transactions": page,
                "securities": [security("s2", "VUSXX")],
                "total_investment_transactions": all.len(),
            }))
        }
    }

    fn brokerage() -> Value {
        json!({
            "account_id": "brk", "name": "Brokerage", "mask": "1111", "type": "investment",
            "subtype": "brokerage",
            "balances": {"current": 1000.0, "available": null, "limit": null, "iso_currency_code": "USD"},
        })
    }

    fn security(id: &str, ticker: &str) -> Value {
        json!({
            "security_id": id, "name": format!("Fund {ticker}"), "ticker_symbol": ticker,
            "type": "mutual fund", "is_cash_equivalent": false, "close_price": 1.0,
            "iso_currency_code": "USD",
        })
    }

    fn holding(security_id: &str, quantity: f64) -> Value {
        json!({
            "account_id": "brk", "security_id": security_id, "quantity": quantity,
            "institution_price": 2.0, "institution_value": quantity * 2.0,
            "cost_basis": quantity, "iso_currency_code": "USD",
        })
    }

    fn inv_txn(id: &str, date: &str, amount: f64) -> Value {
        json!({
            "investment_transaction_id": id, "account_id": "brk", "security_id": "s2",
            "date": date, "name": "DIVIDEND", "type": "cash", "subtype": "dividend",
            "quantity": 0.0, "price": 0.0, "amount": amount, "fees": 0.0,
            "iso_currency_code": "USD",
        })
    }

    fn investing_setup() -> Connection {
        let mut conn = db::open_memory().unwrap();
        db::add_item(&mut conn, "item1", "inv", None, Some("Broker")).unwrap();
        conn
    }

    fn holdings(conn: &Connection) -> Vec<(String, f64, f64, String)> {
        conn.prepare("SELECT ticker, quantity, gain, as_of FROM v_holdings ORDER BY ticker")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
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
        assert!(matches!(&outcomes[0].1, Outcome::Synced(f, _) if f.added.len() == 2));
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
            .map(|(i, o)| (i.item_id.as_str(), matches!(o, Outcome::Synced(..))))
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
        assert!(
            wrote.unwrap().is_none(),
            "a run from an older cursor must not write"
        );

        let mut gone = setup();
        let early = fetch(&api, "tok", None).unwrap();
        db::remove_item(&mut gone, "item1").unwrap();
        let wrote = db::atomically(&mut gone, |c| write(c, "item1", &early, "2026-12-05"));
        assert!(
            wrote.unwrap().is_none(),
            "an unlinked item must not be written"
        );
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
        assert!(matches!(outcomes[0].1, Outcome::Synced(..)));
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
    fn bank_items_never_ask_for_investments() {
        let mut conn = setup();
        let api = Fake::new(vec![(None, page(vec![], vec![], &[], "c1", false))]);
        let outcomes = sync(&mut conn, &api, "2026-12-05");
        assert!(matches!(&outcomes[0].1, Outcome::Synced(f, _) if f.investments.is_none()));
        assert!(api.inv_calls.lock().unwrap().is_empty());
    }

    #[test]
    fn holdings_are_kept_per_day_and_the_view_shows_the_latest_report() {
        let mut conn = investing_setup();
        let row = |t: &str, q: f64, g: f64, d: &str| (t.to_string(), q, g, d.to_string());

        let api = Fake::investing(
            vec![holding("s1", 3.0), holding("s1", 2.0), holding("s2", 4.0)],
            vec![],
        );
        sync(&mut conn, &api, "2026-12-05");
        assert_eq!(
            holdings(&conn),
            [
                row("VTI", 5.0, 5.0, "2026-12-05"),
                row("VUSXX", 4.0, 4.0, "2026-12-05")
            ],
            "lots of one security add up, and every listed security is known"
        );

        *api.holdings.lock().unwrap() = Ok(vec![holding("s1", 5.0)]);
        sync(&mut conn, &api, "2026-12-05");
        assert_eq!(
            holdings(&conn),
            [row("VTI", 5.0, 5.0, "2026-12-05")],
            "a sold position is gone"
        );

        *api.holdings.lock().unwrap() = Ok(vec![]);
        sync(&mut conn, &api, "2026-12-06");
        assert_eq!(holdings(&conn), [], "an emptied account shows nothing");
        assert_eq!(
            one::<i64>(&conn, "SELECT count(*) FROM holdings"),
            1,
            "history stays"
        );
    }

    #[test]
    fn sync_reports_new_investment_transactions_and_changed_positions() {
        let mut conn = investing_setup();
        let changes = |o: Vec<(Item, Outcome)>| match o.into_iter().next().unwrap().1 {
            Outcome::Synced(_, c) => c,
            _ => panic!("item didn't sync"),
        };
        let api = Fake::investing(
            vec![holding("s1", 3.0), holding("s1", 2.0), holding("s2", 4.0)],
            vec![inv_txn("i1", "2026-12-01", -1.0)],
        );
        assert_eq!(
            changes(sync(&mut conn, &api, "2026-12-05")),
            Changes {
                new_investments: 1,
                holdings: Some(HoldingsChange {
                    positions: 2,
                    changed: None
                }),
            },
            "a first report has nothing to compare with"
        );
        assert_eq!(
            changes(sync(&mut conn, &api, "2026-12-06")),
            Changes {
                new_investments: 0,
                holdings: Some(HoldingsChange {
                    positions: 2,
                    changed: Some(0)
                }),
            },
            "the same report again changes nothing, though Plaid sends it all"
        );

        let api = Fake::investing(
            vec![holding("s1", 6.0)],
            vec![
                inv_txn("i1", "2026-12-01", -1.0),
                inv_txn("i2", "2026-12-06", -2.0),
            ],
        );
        assert_eq!(
            changes(sync(&mut conn, &api, "2026-12-06")),
            Changes {
                new_investments: 1,
                holdings: Some(HoldingsChange {
                    positions: 1,
                    changed: Some(2)
                }),
            },
            "a bought and a sold position, against the report from earlier the same day"
        );
    }

    #[test]
    fn a_failed_investments_fetch_keeps_the_last_holdings_and_records_the_error() {
        let mut conn = investing_setup();
        let api = Fake::investing(vec![holding("s1", 1.0)], vec![]);
        sync(&mut conn, &api, "2026-12-05");

        *api.holdings.lock().unwrap() = Err("ADDITIONAL_CONSENT_REQUIRED");
        let outcomes = sync(&mut conn, &api, "2026-12-06");
        assert!(
            matches!(&outcomes[0].1, Outcome::Synced(f, _) if matches!(f.investments, Some(Err(_))))
        );
        assert_eq!(holdings(&conn).len(), 1);
        assert_eq!(
            one::<String>(&conn, "SELECT as_of FROM v_holdings"),
            "2026-12-05"
        );
        assert_eq!(
            one::<String>(&conn, "SELECT error FROM items"),
            "investments: ADDITIONAL_CONSENT_REQUIRED"
        );
        assert_eq!(
            one::<i64>(&conn, "SELECT count(*) FROM balances"),
            2,
            "the rest of the item still synced"
        );

        *api.holdings.lock().unwrap() = Ok(vec![holding("s1", 1.0)]);
        sync(&mut conn, &api, "2026-12-07");
        assert_eq!(
            one::<Option<String>>(&conn, "SELECT error FROM items"),
            None
        );
    }

    #[test]
    fn a_malformed_holding_fails_only_the_investments() {
        let mut conn = investing_setup();
        let mut bad = holding("s1", 1.0);
        bad.as_object_mut().unwrap().remove("quantity");
        let api = Fake::investing(vec![bad], vec![]);
        sync(&mut conn, &api, "2026-12-05");
        assert_eq!(
            one::<String>(&conn, "SELECT error FROM items"),
            "investments: Plaid holding is missing quantity"
        );
        assert_eq!(
            one::<Option<String>>(&conn, "SELECT cursor FROM items").as_deref(),
            Some("i1")
        );
        assert_eq!(one::<i64>(&conn, "SELECT count(*) FROM securities"), 0);
    }

    #[test]
    fn investments_that_are_still_loading_write_nothing_and_are_not_an_error() {
        let mut conn = investing_setup();
        let api = Fake::investing(vec![], vec![]);
        *api.holdings.lock().unwrap() = Err(NOT_READY);
        let outcomes = sync(&mut conn, &api, "2026-12-05");
        assert!(matches!(&outcomes[0].1, Outcome::Synced(f, _)
            if matches!(&f.investments, Some(Ok(inv)) if inv.loading())));
        assert_eq!(
            one::<Option<String>>(&conn, "SELECT holdings_as_of FROM items"),
            None
        );
        assert_eq!(
            one::<Option<String>>(&conn, "SELECT error FROM items"),
            None
        );
    }

    #[test]
    fn investment_transactions_page_through_two_years_and_take_late_history() {
        let mut conn = investing_setup();
        let mut txns = vec![
            inv_txn("old", "2024-01-01", -9.0),
            inv_txn("a", "2026-10-01", -1.0),
            inv_txn("b", "2026-11-01", -2.0),
            inv_txn("c", "2026-11-20", 100.0),
        ];
        let api = Fake::investing(vec![], txns.clone());
        sync(&mut conn, &api, "2026-12-05");
        assert_eq!(
            *api.inv_calls.lock().unwrap(),
            [("2024-12-05".to_string(), 0), ("2024-12-05".to_string(), 2)],
            "the first sync goes back as far as Plaid keeps"
        );
        let flows: String = one(
            &conn,
            "SELECT group_concat(investment_transaction_id || '=' || flow || ':' || ticker, ' ')
             FROM (SELECT * FROM v_investment_transactions ORDER BY date)",
        );
        assert_eq!(flows, "a=1.0:VUSXX b=2.0:VUSXX c=-100.0:VUSXX");

        txns.push(inv_txn("loaded_late", "2025-06-01", -3.0));
        let api = Fake::investing(vec![], txns);
        sync(&mut conn, &api, "2026-12-06");
        assert_eq!(
            *api.inv_calls.lock().unwrap(),
            [("2024-12-06".to_string(), 0), ("2024-12-06".to_string(), 2)],
            "every sync asks for the whole two years"
        );
        let ids: String = one(
            &conn,
            "SELECT group_concat(investment_transaction_id, ' ')
             FROM (SELECT * FROM investment_transactions ORDER BY date)",
        );
        assert_eq!(
            ids, "loaded_late a b c",
            "history Plaid loaded late is kept"
        );
    }

    #[test]
    fn a_pull_from_the_start_drops_pending_transactions_plaid_no_longer_lists() {
        let mut conn = setup();
        let pull = |added| Fetched {
            added,
            cursor: "c1".into(),
            ..Default::default()
        };
        let first = vec![
            txn("kept", 1.0, false),
            txn("posted_since", 4.0, true),
            txn("still_pending", 2.0, true),
        ];
        apply(&mut conn, "item1", pull(first), "2026-12-05").unwrap();
        conn.execute("UPDATE items SET cursor = NULL", []).unwrap();

        let mut posted = txn("posted", 4.0, false);
        posted["original_description"] = json!("POS 1234 CORNER CAFE");
        let again = vec![
            txn("kept", 1.0, false),
            txn("still_pending", 2.0, true),
            posted,
        ];
        apply(&mut conn, "item1", pull(again), "2026-12-06").unwrap();
        let rows: String = one(
            &conn,
            "SELECT group_concat(transaction_id || '=' || coalesce(description, ''), ' ')
             FROM (SELECT * FROM v_transactions ORDER BY transaction_id)",
        );
        assert_eq!(rows, "kept= posted=POS 1234 CORNER CAFE still_pending=");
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

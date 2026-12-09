use std::process::ExitCode;
use std::time::{Duration, Instant};

use rusqlite::hooks::{AuthContext, Authorization};
use rusqlite::types::Value as Sql;
use rusqlite::{Connection, ErrorCode, params};

use crate::args::Args;
use crate::db::{self, NOW};
use crate::error::{Error, Result};
use crate::output;

pub const USAGE: &str = "\
  rules                           list rules, how many transactions each categorizes, and how many
                                  of its matches an older rule or a note categorizes instead
  rule add CATEGORY CONDITION [--note TEXT]
                                  categorize every transaction, past and future, that matches
                                  CONDITION, an SQL expression over v_rule_input's columns
  rule edit ID [--category NAME] [--condition SQL] [--note TEXT]
                                  change a rule; an empty --note clears it
  rule delete ID                  delete a rule";

/// Conditions take milliseconds. The limit stops one that would never finish from hanging
/// every sync.
const TIME_LIMIT: Duration = Duration::from_secs(2);

/// A rule whose condition doesn't run, and why. It categorizes nothing until it's fixed.
pub type Broken = (i64, String);

/// Records in `derived` the oldest rule matching each transaction, and returns the rules whose
/// condition failed, so that one bad rule can't stop a sync or an upgrade.
pub fn rebuild(conn: &mut Connection) -> Result<Vec<Broken>> {
    let mut broken = Vec::new();
    let mut found = Vec::new();
    for (id, condition) in conditions(conn)? {
        match reading(conn, |c| matching(c, &condition)) {
            Ok(ids) => found.push((id, ids)),
            Err(e) => broken.push((id, e.to_string())),
        }
    }
    let mut insert = conn.prepare(
        "INSERT INTO derived (transaction_id, rule_id) VALUES (?, ?)
         ON CONFLICT (transaction_id) DO UPDATE SET rule_id = excluded.rule_id
         WHERE rule_id IS NULL",
    )?;
    for (id, ids) in found {
        for t in ids {
            insert.execute(params![t, id])?;
        }
    }
    Ok(broken)
}

pub fn warn(broken: &[Broken]) {
    for (id, e) in broken {
        eprintln!(
            "fin: rule {id} categorizes nothing until it's fixed (`fin rule edit {id}`): {e}"
        );
    }
}

fn conditions(conn: &Connection) -> Result<Vec<(i64, String)>> {
    Ok(conn
        .prepare("SELECT rule_id, condition FROM rules ORDER BY rule_id")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?)
}

fn matching(conn: &Connection, condition: &str) -> Result<Vec<String>> {
    let sql = format!("SELECT transaction_id FROM v_rule_input WHERE ({condition})");
    Ok(conn
        .prepare(&sql)?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?)
}

/// What happens to a rule's matches: how many it categorizes, how many an older rule
/// categorizes, and how many a note's category overrides.
fn outcome(conn: &Connection, id: i64, condition: &str) -> Result<(i64, i64, i64)> {
    let sql = format!(
        "SELECT count(*) FILTER (WHERE rule_id = {id} AND category_from = 'rule'),
                count(*) FILTER (WHERE rule_id <> {id}),
                count(*) FILTER (WHERE rule_id = {id} AND category_from = 'note')
         FROM v_transactions
         WHERE transaction_id IN (SELECT transaction_id FROM v_rule_input WHERE ({condition}))"
    );
    Ok(conn.query_row(&sql, [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?)
}

/// Runs `f` with a condition's limits: it only reads, never the secrets table, and stops after
/// TIME_LIMIT. A read-only connection keeps its read-only authorizer afterward.
fn reading<T>(conn: &mut Connection, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
    let deadline = Instant::now() + TIME_LIMIT;
    conn.authorizer(Some(db::read_only))?;
    conn.progress_handler(10_000, Some(move || Instant::now() > deadline))?;
    let result = f(conn);
    conn.progress_handler(0, None::<fn() -> bool>)?;
    if !conn.is_readonly(c"main")? {
        conn.authorizer(None::<fn(AuthContext<'_>) -> Authorization>)?;
    }
    result.map_err(|e| match e {
        Error::Db(rusqlite::Error::SqliteFailure(f, _)) => match f.code {
            ErrorCode::AuthorizationForStatementDenied => {
                Error::msg("a condition can only read transactions")
            }
            ErrorCode::OperationInterrupted => Error::msg(format!(
                "the condition ran longer than {}s",
                TIME_LIMIT.as_secs()
            )),
            _ => e,
        },
        e => e,
    })
}

fn usage() -> Error {
    Error::msg(format!("usage:\n{USAGE}"))
}

/// `fin rule add|edit|delete`. Each change re-matches every transaction before it commits,
/// so a condition that doesn't run is refused and nothing changes.
pub fn write(conn: &mut Connection, args: &[&str]) -> Result<ExitCode> {
    let Some((&action, rest)) = args.split_first() else {
        return Err(usage());
    };
    let a = Args::parse(rest, &["--category", "--condition", "--note"])?;
    let message = db::atomically(conn, |tx| {
        let id = match (action, a.words.as_slice()) {
            ("add", [category, condition])
                if a.get("--category").is_none() && a.get("--condition").is_none() =>
            {
                tx.execute(
                    &format!(
                        "INSERT INTO rules (category, condition, note, created_at)
                         VALUES (?, ?, ?, {NOW})"
                    ),
                    params![
                        category.trim(),
                        condition.trim(),
                        a.get("--note").filter(|n| !n.is_empty())
                    ],
                )
                .map_err(|_| Error::msg("a rule needs a category and a condition"))?;
                tx.last_insert_rowid()
            }
            ("edit", [id]) => {
                let id = db::find(tx, "rule", id)?;
                for column in ["category", "condition", "note"] {
                    if let Some(v) = a.get(&format!("--{column}")) {
                        tx.execute(
                            &format!("UPDATE rules SET {column} = nullif(?, '') WHERE rule_id = ?"),
                            params![v, id],
                        )
                        .map_err(|_| Error::msg(format!("a rule's {column} can't be empty")))?;
                    }
                }
                id
            }
            ("delete", [id]) => {
                let id = db::find(tx, "rule", id)?;
                tx.execute("DELETE FROM rules WHERE rule_id = ?", [id])?;
                let broken = db::rebuild_derived(tx)?;
                warn(&broken);
                return Ok(format!("Rule {id} deleted."));
            }
            _ => return Err(usage()),
        };
        let (others, this): (Vec<Broken>, Vec<Broken>) = db::rebuild_derived(tx)?
            .into_iter()
            .partition(|(b, _)| *b != id);
        if let Some((_, e)) = this.first() {
            return Err(Error::msg(format!("{e}; nothing was changed")));
        }
        warn(&others);
        let (category, condition): (String, String) = tx.query_row(
            "SELECT category, condition FROM rules WHERE rule_id = ?",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let (n, older, noted) = reading(tx, |c| outcome(c, id, &condition))?;
        let mut message = format!("Rule {id} categorizes {n} transaction(s) as {category}.");
        if older > 0 {
            message += &format!(" Older rules categorize {older} more that it matches.");
        }
        if noted > 0 {
            message += &format!(" Notes categorize {noted} more that it matches.");
        }
        Ok(message)
    })?;
    println!("{message}");
    Ok(ExitCode::SUCCESS)
}

/// `fin rules`. A rule whose condition fails shows why under `problem`.
pub fn list(conn: &mut Connection) -> Result<ExitCode> {
    let rules: Vec<(i64, String, String, Option<String>)> = conn
        .prepare("SELECT rule_id, category, condition, note FROM rules ORDER BY rule_id")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let count = |n: i64| if n == 0 { Sql::Null } else { Sql::Integer(n) };
    let mut rows = Vec::with_capacity(rules.len());
    for (id, category, condition, note) in rules {
        let (numbers, problem) = match reading(conn, |c| outcome(c, id, &condition)) {
            Ok((n, older, noted)) => ([Sql::Integer(n), count(older), count(noted)], Sql::Null),
            Err(e) => (
                [Sql::Integer(0), Sql::Null, Sql::Null],
                Sql::Text(e.to_string()),
            ),
        };
        let mut row = vec![Sql::Integer(id), Sql::Text(category)];
        row.extend(numbers);
        row.extend([
            Sql::Text(condition),
            note.map_or(Sql::Null, Sql::Text),
            problem,
        ]);
        rows.push(row);
    }
    let columns = [
        "id",
        "category",
        "txns",
        "older_rule",
        "note_wins",
        "condition",
        "note",
        "problem",
    ];
    output::table(&output::Rows {
        columns: columns.map(String::from).to_vec(),
        rows,
    });
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::notes;
    use crate::sync::{self, Fetched};
    use serde_json::{Value, json};

    fn txn(id: &str, date: &str, name: &str, amount: f64) -> Value {
        json!({
            "transaction_id": id, "account_id": "acc", "date": date, "name": name,
            "amount": amount, "pending": false,
            "personal_finance_category": {"primary": "TRANSFER_IN"},
        })
    }

    fn sync(conn: &mut Connection, added: Vec<Value>) {
        let f = Fetched {
            accounts: vec![json!({"account_id": "acc", "name": "Checking", "balances": {}})],
            added,
            cursor: "c".into(),
            ..Fetched::default()
        };
        sync::apply(conn, "item", f, "2026-03-01").unwrap();
    }

    fn setup(added: Vec<Value>) -> Connection {
        let mut conn = db::open_memory().unwrap();
        db::add_item(&mut conn, "item", "tok", None, Some("Bank")).unwrap();
        sync(&mut conn, added);
        conn
    }

    fn category(conn: &Connection, id: &str) -> Option<String> {
        conn.query_row(
            "SELECT category FROM v_transactions WHERE transaction_id = ?",
            [id],
            |r| r.get(0),
        )
        .unwrap()
    }

    fn rule_ids(conn: &Connection) -> Vec<Option<i64>> {
        conn.prepare("SELECT rule_id FROM v_transactions ORDER BY transaction_id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    #[test]
    fn rules_categorize_past_and_future_transactions() {
        let mut conn = setup(vec![
            txn("jan_check", "2026-01-03", "Check #101", 2000.0),
            txn("jan_share", "2025-12-28", "Zelle from Pat Example", -1000.0),
            txn("coffee", "2026-01-04", "Corner Cafe", 4.5),
        ]);
        write(
            &mut conn,
            &[
                "add",
                "rent",
                "(payee like 'Check #%' and flow = -2000) or (payee like '%Pat Example%' and flow = 1000)",
                "--note",
                "Pat's half of rent",
            ],
        )
        .unwrap();
        assert_eq!(category(&conn, "jan_check").as_deref(), Some("rent"));
        assert_eq!(category(&conn, "jan_share").as_deref(), Some("rent"));
        assert_eq!(category(&conn, "coffee").as_deref(), Some("transfer_in"));

        sync(
            &mut conn,
            vec![txn("feb_check", "2026-02-03", "Check #102", 2000.0)],
        );
        assert_eq!(category(&conn, "feb_check").as_deref(), Some("rent"));

        write(&mut conn, &["delete", "1"]).unwrap();
        assert_eq!(category(&conn, "jan_check").as_deref(), Some("transfer_in"));
    }

    #[test]
    fn a_note_outranks_a_rule_which_outranks_a_transfer_which_outranks_plaid() {
        let mut conn = db::open_memory().unwrap();
        db::add_item(&mut conn, "item", "tok", None, Some("Bank")).unwrap();
        let mut moved = txn("out", "2026-01-05", "out", 100.0);
        moved["account_id"] = json!("savings");
        moved["personal_finance_category"]["primary"] = json!("TRANSFER_OUT");
        let f = Fetched {
            accounts: ["acc", "savings"]
                .map(|a| json!({"account_id": a, "name": a, "balances": {}}))
                .to_vec(),
            added: vec![moved, txn("in", "2026-01-05", "in", -100.0)],
            cursor: "c".into(),
            ..Fetched::default()
        };
        sync::apply(&mut conn, "item", f, "2026-03-01").unwrap();
        let both = |conn: &Connection| (category(conn, "out"), category(conn, "in"));
        let some = |a: &str, b: &str| (Some(a.to_string()), Some(b.to_string()));
        assert_eq!(both(&conn), some("transfer", "transfer"));

        write(&mut conn, &["add", "saving", "payee = 'out'"]).unwrap();
        assert_eq!(both(&conn), some("saving", "transfer"));
        write(&mut conn, &["add", "moved", "transfer_id IS NOT NULL"]).unwrap();
        assert_eq!(
            both(&conn),
            some("saving", "moved"),
            "the older rule wins, and a rule sees transfer pairs"
        );

        notes::write(&mut conn, &["add", "--category", "gift", "A gift", "out"]).unwrap();
        assert_eq!(both(&conn), some("gift", "moved"));
        notes::write(&mut conn, &["edit", "1", "--category", ""]).unwrap();
        assert_eq!(both(&conn), some("saving", "moved"));
        write(&mut conn, &["delete", "1"]).unwrap();
        write(&mut conn, &["delete", "2"]).unwrap();
        assert_eq!(both(&conn), some("transfer", "transfer"));
    }

    #[test]
    fn a_rule_reports_what_older_rules_and_notes_take() {
        let mut conn = setup(vec![
            txn("a", "2026-01-01", "Shop", 5.0),
            txn("b", "2026-01-02", "Shop", 6.0),
            txn("c", "2026-01-03", "Shop", 7.0),
        ]);
        write(&mut conn, &["add", "first", "transaction_id = 'a'"]).unwrap();
        notes::write(&mut conn, &["add", "--category", "gift", "A gift", "b"]).unwrap();
        write(&mut conn, &["add", "shopping", "payee = 'Shop'"]).unwrap();
        let counts = reading(&mut conn, |c| outcome(c, 2, "payee = 'Shop'")).unwrap();
        assert_eq!(counts, (1, 1, 1));
        assert_eq!(rule_ids(&conn), [Some(1), Some(2), Some(2)]);
    }

    #[test]
    fn a_bad_or_unsafe_condition_changes_nothing() {
        let mut conn = setup(vec![txn("a", "2026-01-01", "Shop", 5.0)]);
        for condition in [
            "no_such_column = 1",
            "category = 'rent'",
            "flow > 0; DELETE FROM transactions",
            "exists (SELECT 1 FROM secrets)",
            "(WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n)
              SELECT count(*) FROM n) > 0",
        ] {
            assert!(
                write(&mut conn, &["add", "x", condition]).is_err(),
                "{condition}"
            );
        }
        let n: i64 = conn
            .query_row("SELECT count(*) FROM rules", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 0);
        assert!(conn.is_autocommit());
        write(&mut conn, &["add", "x", "payee like '%;%'"]).unwrap();
        conn.execute("UPDATE items SET error = NULL", [])
            .expect("a writable connection gets its writes back");
    }

    #[test]
    fn a_rule_that_stops_running_is_skipped_and_the_rest_still_apply() {
        let mut conn = setup(vec![txn("a", "2026-01-01", "Shop", 5.0)]);
        write(&mut conn, &["add", "shopping", "payee = 'Shop'"]).unwrap();
        write(&mut conn, &["add", "later", "flow < 0"]).unwrap();
        conn.execute(
            "UPDATE rules SET condition = 'gone_column = 1' WHERE rule_id = 1",
            [],
        )
        .unwrap();
        let broken = db::atomically(&mut conn, db::rebuild_derived).unwrap();
        assert_eq!(broken.len(), 1);
        assert_eq!(broken[0].0, 1);
        assert_eq!(category(&conn, "a").as_deref(), Some("later"));
        write(&mut conn, &["edit", "1", "--condition", "payee = 'Shop'"]).unwrap();
        assert_eq!(category(&conn, "a").as_deref(), Some("shopping"));
    }
}

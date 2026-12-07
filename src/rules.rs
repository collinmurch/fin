use std::process::ExitCode;

use rusqlite::hooks::{AuthContext, Authorization};
use rusqlite::{Connection, params};

use crate::args::Args;
use crate::db::{self, NOW};
use crate::error::{Error, Result};
use crate::output;

pub const USAGE: &str = "\
  rules                           list rules and how many transactions each categorizes
  rule add CATEGORY CONDITION [--note TEXT]
                                  categorize every transaction, past and future, that matches
                                  CONDITION, an SQL expression over v_transactions' columns;
                                  there, `category` is what it would be without any rules
  rule edit ID [--category NAME] [--condition SQL] [--note TEXT]
                                  change a rule; an empty --note clears it
  rule delete ID                  delete a rule";

/// Records in `derived` the oldest rule matching each transaction. Every condition runs before
/// any match is written, so none sees another rule's category. Conditions run under the same
/// read-only authorizer as `fin sql`, so a rule can't write or read secrets.
pub fn rebuild(conn: &mut Connection) -> Result<()> {
    let rules: Vec<(i64, String)> = conn
        .prepare("SELECT rule_id, condition FROM rules ORDER BY rule_id")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;

    conn.authorizer(Some(db::read_only))?;
    let found: Result<Vec<(i64, Vec<String>)>> = rules
        .into_iter()
        .map(|(id, condition)| {
            matching(conn, &condition)
                .map(|ids| (id, ids))
                .map_err(|e| Error::msg(format!("rule {id}: {e}")))
        })
        .collect();
    conn.authorizer(None::<fn(AuthContext<'_>) -> Authorization>)?;

    let mut insert = conn.prepare(
        "INSERT INTO derived (transaction_id, rule_id) VALUES (?, ?)
         ON CONFLICT (transaction_id) DO UPDATE SET rule_id = excluded.rule_id
         WHERE rule_id IS NULL",
    )?;
    for (id, ids) in found? {
        for t in ids {
            insert.execute(params![t, id])?;
        }
    }
    Ok(())
}

fn matching(conn: &Connection, condition: &str) -> Result<Vec<String>> {
    let sql = format!("SELECT transaction_id FROM v_transactions WHERE ({condition})");
    let mut stmt = conn.prepare(&sql).map_err(|e| match e {
        rusqlite::Error::SqliteFailure(f, _)
            if f.code == rusqlite::ErrorCode::AuthorizationForStatementDenied =>
        {
            Error::msg("a condition can only read transactions")
        }
        e => e.into(),
    })?;
    let ids = stmt
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(ids)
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
        let (id, deleted) = match (action, a.words.as_slice()) {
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
                (tx.last_insert_rowid(), false)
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
                (id, false)
            }
            ("delete", [id]) => {
                let id = db::find(tx, "rule", id)?;
                tx.execute("DELETE FROM rules WHERE rule_id = ?", [id])?;
                (id, true)
            }
            _ => return Err(usage()),
        };
        db::rebuild_derived(tx)?;
        if deleted {
            return Ok(format!("Rule {id} deleted."));
        }
        let (category, n): (String, i64) = tx.query_row(
            "SELECT category, (SELECT count(*) FROM derived WHERE rule_id = ?1)
             FROM rules WHERE rule_id = ?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        Ok(format!(
            "Rule {id} categorizes {n} transaction(s) as {category}."
        ))
    })?;
    println!("{message}");
    Ok(ExitCode::SUCCESS)
}

/// `fin rules`
pub fn list(conn: &Connection) -> Result<ExitCode> {
    let rows = output::query(
        conn,
        "SELECT r.rule_id AS id, r.category,
                (SELECT count(*) FROM derived d WHERE d.rule_id = r.rule_id) AS txns,
                r.condition, r.note
         FROM rules r ORDER BY r.rule_id",
        &[],
    )?;
    output::table(&rows);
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

    fn category(conn: &Connection, id: &str) -> Option<String> {
        conn.query_row(
            "SELECT category FROM v_transactions WHERE transaction_id = ?",
            [id],
            |r| r.get(0),
        )
        .unwrap()
    }

    #[test]
    fn rules_categorize_past_and_future_transactions() {
        let mut conn = db::open_memory().unwrap();
        db::add_item(&mut conn, "item", "tok", None, Some("Bank")).unwrap();
        sync(
            &mut conn,
            vec![
                txn("jan_check", "2026-01-03", "Check #101", 2000.0),
                txn("jan_share", "2025-12-28", "Zelle from Pat Example", -1000.0),
                txn("coffee", "2026-01-04", "Corner Cafe", 4.5),
            ],
        );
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
        let note: String = conn
            .query_row(
                "SELECT notes FROM v_transactions WHERE transaction_id = 'feb_check'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(note, "Pat's half of rent");

        notes::write(
            &mut conn,
            &[
                "add",
                "--category",
                "deposit",
                "Security deposit",
                "feb_check",
            ],
        )
        .unwrap();
        assert_eq!(category(&conn, "feb_check").as_deref(), Some("deposit"));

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
        write(
            &mut conn,
            &["add", "moved", "category IN ('saving', 'transfer')"],
        )
        .unwrap();
        assert_eq!(
            both(&conn),
            some("saving", "moved"),
            "the older rule wins, and the newer one doesn't see its category"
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
    fn a_bad_or_unsafe_condition_changes_nothing() {
        let mut conn = db::open_memory().unwrap();
        db::add_item(&mut conn, "item", "tok", None, Some("Bank")).unwrap();
        for condition in [
            "no_such_column = 1",
            "flow > 0; DELETE FROM transactions",
            "exists (SELECT 1 FROM secrets)",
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
    }
}

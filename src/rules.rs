use std::process::ExitCode;

use rusqlite::hooks::{AuthContext, Authorization};
use rusqlite::{Connection, OptionalExtension, params};

use crate::db;
use crate::error::{Error, Result};
use crate::output;

pub const USAGE: &str = "\
  rules                           list rules and how many transactions each categorizes
  rule add CATEGORY CONDITION [--note TEXT]
                                  categorize every transaction, past and future, that matches
                                  CONDITION, an SQL expression over v_transactions' columns
  rule edit ID [--category NAME] [--condition SQL] [--note TEXT]
                                  change a rule; an empty --note clears it
  rule delete ID                  delete a rule";

/// Replaces `rule_matches` with what every rule matches now. Conditions run under the same
/// read-only authorizer as `fin sql`, so a rule can't write or read secrets. When rules
/// overlap, the oldest wins; a category from a note outranks them all (see v_transactions).
pub fn rebuild(conn: &mut Connection) -> Result<()> {
    conn.execute("DELETE FROM rule_matches", [])?;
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

    let mut insert =
        conn.prepare("INSERT OR IGNORE INTO rule_matches (transaction_id, rule_id) VALUES (?, ?)")?;
    for (id, ids) in found? {
        for t in ids {
            insert.execute(params![t, id])?;
        }
    }
    Ok(())
}

fn matching(conn: &Connection, condition: &str) -> Result<Vec<String>> {
    if condition.contains(';') {
        return Err(Error::msg("a condition is one expression, without ';'"));
    }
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

fn rule_id(s: &str) -> Result<i64> {
    s.trim_start_matches('#')
        .parse()
        .map_err(|_| Error::msg(format!("'{s}' is not a rule id")))
}

#[derive(Default)]
struct Args<'a> {
    category: Option<&'a str>,
    condition: Option<&'a str>,
    note: Option<&'a str>,
    words: Vec<&'a str>,
}

fn parse<'a>(args: &[&'a str]) -> Result<Args<'a>> {
    let mut out = Args::default();
    let mut it = args.iter().copied();
    while let Some(a) = it.next() {
        let (name, inline) = match a.split_once('=') {
            Some((n, v)) if n.starts_with("--") => (n, Some(v)),
            _ => (a, None),
        };
        let slot = match name {
            "--category" => &mut out.category,
            "--condition" => &mut out.condition,
            "--note" => &mut out.note,
            _ if a.starts_with("--") => return Err(Error::msg(format!("unknown option {a}"))),
            _ => {
                out.words.push(a);
                continue;
            }
        };
        let value = match inline {
            Some(v) => v,
            None => it
                .next()
                .ok_or_else(|| Error::msg(format!("{name} needs a value")))?,
        };
        *slot = Some(value.trim());
    }
    Ok(out)
}

fn usage_error() -> Error {
    Error::msg(format!("usage:\n{USAGE}"))
}

/// `fin rule add|edit|delete`. Each change re-matches every transaction before it commits,
/// so a condition that doesn't run is refused and nothing changes.
pub fn write(conn: &mut Connection, args: &[&str]) -> Result<ExitCode> {
    let Some((&action, rest)) = args.split_first() else {
        return Err(usage_error());
    };
    let a = parse(rest)?;
    db::atomically(conn, |tx| {
        let id = match (action, a.words.as_slice()) {
            ("add", [category, condition]) if a.category.is_none() && a.condition.is_none() => {
                tx.execute(
                    "INSERT INTO rules (category, condition, note, created_at)
                 VALUES (?, ?, ?, strftime('%Y-%m-%dT%H:%M:%SZ', 'now'))",
                    params![
                        category.trim(),
                        condition.trim(),
                        a.note.filter(|n| !n.is_empty())
                    ],
                )
                .map_err(|_| Error::msg("a rule needs a category and a condition"))?;
                Some(tx.last_insert_rowid())
            }
            ("edit", [id]) => {
                let id = rule_id(id)?;
                require_rule(tx, id)?;
                for (column, value) in [
                    ("category", a.category),
                    ("condition", a.condition),
                    ("note", a.note),
                ] {
                    if let Some(v) = value {
                        tx.execute(
                            &format!("UPDATE rules SET {column} = nullif(?, '') WHERE rule_id = ?"),
                            params![v, id],
                        )
                        .map_err(|_| Error::msg(format!("a rule's {column} can't be empty")))?;
                    }
                }
                Some(id)
            }
            ("delete", [id]) => {
                let id = rule_id(id)?;
                require_rule(tx, id)?;
                tx.execute("DELETE FROM rules WHERE rule_id = ?", [id])?;
                println!("Rule {id} deleted.");
                None
            }
            _ => return Err(usage_error()),
        };
        db::rebuild_derived(tx)?;
        if let Some(id) = id {
            let (category, n): (String, i64) = tx.query_row(
                "SELECT category, (SELECT count(*) FROM rule_matches WHERE rule_id = ?1)
             FROM rules WHERE rule_id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            println!("Rule {id} categorizes {n} transaction(s) as {category}.");
        }
        Ok(())
    })?;
    Ok(ExitCode::SUCCESS)
}

fn require_rule(conn: &Connection, id: i64) -> Result<()> {
    conn.query_row("SELECT 1 FROM rules WHERE rule_id = ?", [id], |_| Ok(()))
        .optional()?
        .ok_or_else(|| Error::msg(format!("no rule {id}; see `fin rules`")))
}

/// `fin rules`
pub fn list(conn: &Connection) -> Result<ExitCode> {
    let rows = output::query(
        conn,
        "SELECT r.rule_id AS id, r.category,
                (SELECT count(*) FROM rule_matches m WHERE m.rule_id = r.rule_id) AS txns,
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
    use crate::sync::Fetched;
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
        db::apply_sync(conn, "item", &f, "2026-03-01").unwrap();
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
        conn.execute(
            "INSERT INTO items (item_id, linked_at) VALUES ('ok', 'now')",
            [],
        )
        .unwrap();
    }
}

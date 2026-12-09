use std::process::ExitCode;

use rusqlite::{Connection, OptionalExtension, params};

use crate::args::Args;
use crate::db::{self, NOW};
use crate::error::{Error, Result};
use crate::output;

pub const USAGE: &str = "\
  notes [--category NAME]         list notes, with how many transactions each covers and their net
  note show ID                    a note and its transactions
  note add [--category NAME] TEXT [TXN_ID...]
                                  write a note about one transaction, or a group of them
  note attach ID TXN_ID...        add transactions to a note
  note detach ID TXN_ID...        take transactions out of a note
  note edit ID [--category NAME] [TEXT]
                                  change a note; an empty --category clears it
  note delete ID                  delete a note (its transactions are untouched)";

/// A short description of a transaction as it looks now, kept with the link.
fn seen_as(conn: &Connection, transaction_id: &str) -> Result<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT t.date || '  ' || printf('%.2f', -t.amount) || '  '
                    || coalesce(a.name, '?') || coalesce(' ' || a.mask, '') || '  '
                    || coalesce(t.merchant_name, t.name, '')
             FROM transactions t JOIN accounts a USING (account_id)
             WHERE t.transaction_id = ?",
            [transaction_id],
            |r| r.get(0),
        )
        .optional()?)
}

/// Attaches every id or none: an unknown id, or one already in another note, fails the whole
/// call, since a transaction belongs to at most one note. Returns how many were new.
fn attach(conn: &Connection, id: i64, transaction_ids: &[&str]) -> Result<usize> {
    let mut seen = Vec::with_capacity(transaction_ids.len());
    let mut problems = Vec::new();
    for t in transaction_ids {
        let other: Option<i64> = conn
            .query_row(
                "SELECT note_id FROM note_transactions WHERE transaction_id = ? AND note_id <> ?",
                params![t, id],
                |r| r.get(0),
            )
            .optional()?;
        match (seen_as(conn, t)?, other) {
            (_, Some(other)) => problems.push(format!("{t} is in note {other}")),
            (Some(s), None) => seen.push((t, s)),
            (None, None) => problems.push(format!("no transaction with id {t}")),
        }
    }
    if !problems.is_empty() {
        return Err(Error::msg(format!(
            "{}; nothing was changed",
            problems.join(", ")
        )));
    }
    let mut insert = conn.prepare(
        "INSERT OR IGNORE INTO note_transactions (note_id, transaction_id, seen_as) VALUES (?, ?, ?)",
    )?;
    let mut added = 0;
    for (t, s) in seen {
        added += insert.execute(params![id, t, s])?;
    }
    Ok(added)
}

fn touch(conn: &Connection, id: i64) -> Result<()> {
    conn.execute(
        &format!("UPDATE notes SET updated_at = {NOW} WHERE note_id = ?"),
        [id],
    )?;
    Ok(())
}

/// Turns SQLite's CHECK failures into something a person can act on.
fn checked<T>(r: rusqlite::Result<T>) -> Result<T> {
    r.map_err(|e| match &e {
        rusqlite::Error::SqliteFailure(f, _)
            if f.code == rusqlite::ErrorCode::ConstraintViolation =>
        {
            Error::msg("a note's text can't be empty")
        }
        _ => e.into(),
    })
}

fn blank_to_null(v: Option<&str>) -> Option<&str> {
    v.filter(|s| !s.is_empty())
}

fn usage() -> Error {
    Error::msg(format!("usage:\n{USAGE}"))
}

/// `fin note add|attach|detach|edit|delete`: every write to notes goes through here.
/// v_transactions reads a note's category directly, so nothing derived needs rebuilding.
pub fn write(conn: &mut Connection, args: &[&str]) -> Result<ExitCode> {
    let Some((&action, rest)) = args.split_first() else {
        return Err(usage());
    };
    let a = Args::parse(rest, &["--category"])?;
    let category = a.get("--category");
    let message = db::atomically(conn, |tx| {
        let message = match (action, a.words.as_slice()) {
            ("add", [body, txns @ ..]) => {
                checked(tx.execute(
                    &format!(
                        "INSERT INTO notes (body, category, created_at, updated_at)
                         VALUES (?, ?, {NOW}, {NOW})"
                    ),
                    params![body.trim(), blank_to_null(category)],
                ))?;
                let id = tx.last_insert_rowid();
                let n = attach(tx, id, txns)?;
                format!("Note {id} written, covering {n} transaction(s).")
            }
            ("attach", [id, txns @ ..]) if !txns.is_empty() => {
                let id = db::find(tx, "note", id)?;
                let n = attach(tx, id, txns)?;
                touch(tx, id)?;
                format!("Note {id}: attached {n} transaction(s).")
            }
            ("detach", [id, txns @ ..]) if !txns.is_empty() => {
                let id = db::find(tx, "note", id)?;
                let mut n = 0;
                for t in txns {
                    n += tx.execute(
                        "DELETE FROM note_transactions WHERE note_id = ? AND transaction_id = ?",
                        params![id, t],
                    )?;
                }
                touch(tx, id)?;
                format!("Note {id}: detached {n} transaction(s).")
            }
            ("edit", [id, body @ ..]) if body.len() <= 1 => {
                let id = db::find(tx, "note", id)?;
                if let Some(body) = body.first() {
                    checked(tx.execute(
                        "UPDATE notes SET body = ? WHERE note_id = ?",
                        params![body.trim(), id],
                    ))?;
                }
                if category.is_some() {
                    tx.execute(
                        "UPDATE notes SET category = ? WHERE note_id = ?",
                        params![blank_to_null(category), id],
                    )?;
                }
                touch(tx, id)?;
                format!("Note {id} updated.")
            }
            ("delete", [id]) => {
                let id = db::find(tx, "note", id)?;
                tx.execute("DELETE FROM notes WHERE note_id = ?", [id])?;
                format!("Note {id} deleted.")
            }
            _ => return Err(usage()),
        };
        Ok(message)
    })?;
    println!("{message}");
    Ok(ExitCode::SUCCESS)
}

/// `fin notes`
pub fn list(conn: &Connection, args: &[&str]) -> Result<ExitCode> {
    let a = Args::parse(args, &["--category"])?;
    if !a.words.is_empty() {
        return Err(usage());
    }
    let rows = output::query(
        conn,
        "SELECT note_id AS id, category, first_date AS first, last_date AS last,
                transactions AS txns, nullif(missing, 0) AS missing,
                CASE WHEN flow IS NULL THEN NULL ELSE printf('%.2f', flow) END AS flow,
                body
         FROM v_notes
         WHERE ?1 IS NULL OR category = ?1
         ORDER BY coalesce(first_date, created_at) DESC, note_id DESC",
        &[&a.get("--category")],
    )?;
    output::table(&rows);
    Ok(ExitCode::SUCCESS)
}

/// `fin note show ID`
pub fn show(conn: &Connection, id: &str) -> Result<ExitCode> {
    let id = db::find(conn, "note", id)?;
    let (body, category, flow): (String, Option<String>, Option<f64>) = conn.query_row(
        "SELECT body, category, flow FROM v_notes WHERE note_id = ?",
        [id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    println!(
        "Note {id}{}{}",
        category.map(|t| format!(" [{t}]")).unwrap_or_default(),
        flow.map(|f| format!(", net {f:.2}")).unwrap_or_default()
    );
    println!("{body}\n");
    let rows = output::query(
        conn,
        "SELECT t.date, t.account, t.payee, printf('%.2f', t.flow) AS flow, t.transaction_id
         FROM note_transactions nt JOIN v_transactions t USING (transaction_id)
         WHERE nt.note_id = ?1
         UNION ALL
         SELECT NULL, NULL, 'missing, was: ' || nt.seen_as, NULL, nt.transaction_id
         FROM note_transactions nt
         WHERE nt.note_id = ?1
           AND NOT EXISTS (SELECT 1 FROM transactions t WHERE t.transaction_id = nt.transaction_id)
         ORDER BY 1",
        &[&id],
    )?;
    if !rows.rows.is_empty() {
        output::table(&rows);
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;
    use crate::sync::{self, Fetched};
    use serde_json::json;

    fn txn(id: &str, amount: f64, pending_id: Option<&str>) -> serde_json::Value {
        json!({
            "transaction_id": id, "account_id": "acc", "date": "2026-01-10",
            "name": format!("payee {id}"), "amount": amount, "pending": id == "pend",
            "pending_transaction_id": pending_id,
        })
    }

    fn sync(conn: &mut Connection, added: Vec<serde_json::Value>, removed: &[&str]) {
        let f = Fetched {
            accounts: vec![
                json!({"account_id": "acc", "name": "Checking", "mask": "0000", "balances": {}}),
            ],
            added,
            removed: removed.iter().map(|s| s.to_string()).collect(),
            cursor: "c".into(),
            ..Fetched::default()
        };
        sync::apply(conn, "item", f, "2026-01-10").unwrap();
    }

    fn setup() -> Connection {
        let mut conn = db::open_memory().unwrap();
        db::add_item(&mut conn, "item", "tok", None, Some("Bank")).unwrap();
        sync(
            &mut conn,
            vec![
                txn("a", 100.0, None),
                txn("b", -60.0, None),
                txn("pend", 5.0, None),
            ],
            &[],
        );
        conn
    }

    fn one<T: rusqlite::types::FromSql>(conn: &Connection, sql: &str) -> T {
        conn.query_row(sql, [], |r| r.get(0)).unwrap()
    }

    #[test]
    fn a_note_groups_transactions_and_sets_their_category() {
        let mut conn = setup();
        write(
            &mut conn,
            &[
                "add",
                "--category",
                "rent",
                "January rent, half paid back",
                "a",
                "b",
            ],
        )
        .unwrap();
        assert_eq!(
            one::<f64>(&conn, "SELECT flow FROM v_notes WHERE note_id = 1"),
            -40.0
        );
        assert_eq!(
            one::<String>(
                &conn,
                "SELECT note_id || ' ' || category || ' ' || category_from
                 FROM v_transactions WHERE transaction_id = 'b'"
            ),
            "1 rent note"
        );
        assert_eq!(
            one::<i64>(
                &conn,
                "SELECT count(*) FROM v_transactions WHERE note_id IS NULL"
            ),
            1
        );
    }

    #[test]
    fn a_transaction_belongs_to_one_note() {
        let mut conn = setup();
        write(&mut conn, &["add", "first", "a"]).unwrap();
        write(&mut conn, &["add", "second", "b"]).unwrap();
        let err = write(&mut conn, &["attach", "2", "pend", "a"]).unwrap_err();
        assert!(err.to_string().contains("a is in note 1"), "{err}");
        assert!(write(&mut conn, &["add", "third", "a"]).is_err());
        assert_eq!(one::<i64>(&conn, "SELECT count(*) FROM notes"), 2);
        write(&mut conn, &["attach", "1", "a"]).unwrap();
        write(&mut conn, &["detach", "1", "a"]).unwrap();
        write(&mut conn, &["attach", "2", "a"]).unwrap();
        assert_eq!(
            one::<String>(
                &conn,
                "SELECT group_concat(transaction_id) FROM
                   (SELECT transaction_id FROM note_transactions WHERE note_id = 2 ORDER BY 1)"
            ),
            "a,b"
        );
    }

    #[test]
    fn an_unknown_transaction_changes_nothing() {
        let mut conn = setup();
        assert!(write(&mut conn, &["add", "x", "a", "nope"]).is_err());
        assert_eq!(one::<i64>(&conn, "SELECT count(*) FROM notes"), 0);
        write(&mut conn, &["add", "x", "a"]).unwrap();
        assert!(write(&mut conn, &["attach", "1", "b", "nope"]).is_err());
        assert_eq!(
            one::<i64>(&conn, "SELECT count(*) FROM note_transactions"),
            1
        );
    }

    #[test]
    fn links_follow_pending_to_posted_and_survive_removal() {
        let mut conn = setup();
        write(&mut conn, &["add", "pending one", "pend", "a"]).unwrap();
        sync(&mut conn, vec![txn("posted", 5.0, Some("pend"))], &["pend"]);
        assert_eq!(
            one::<String>(
                &conn,
                "SELECT group_concat(transaction_id) FROM
                   (SELECT transaction_id FROM note_transactions ORDER BY 1)"
            ),
            "a,posted"
        );
        sync(&mut conn, vec![], &["a"]);
        assert_eq!(one::<i64>(&conn, "SELECT missing FROM v_notes"), 1);
        assert_eq!(
            one::<i64>(&conn, "SELECT count(*) FROM note_transactions"),
            2
        );
    }

    #[test]
    fn edit_changes_text_and_clears_a_category_with_an_empty_value() {
        let mut conn = setup();
        write(&mut conn, &["add", "--category=trip", "Ski weekend", "a"]).unwrap();
        assert!(write(&mut conn, &["edit", "1", " "]).is_err());
        write(
            &mut conn,
            &["edit", "1", "--category", "", "Ski weekend, cabin split"],
        )
        .unwrap();
        let (category, body): (Option<String>, String) = conn
            .query_row("SELECT category, body FROM notes", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!(
            (category, body.as_str()),
            (None, "Ski weekend, cabin split")
        );
        write(&mut conn, &["delete", "1"]).unwrap();
        assert!(write(&mut conn, &["delete", "1"]).is_err());
        assert_eq!(
            one::<i64>(&conn, "SELECT count(*) FROM note_transactions"),
            0
        );
    }
}

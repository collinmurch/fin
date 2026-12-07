use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::Duration;

use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
use rusqlite::{Connection, ErrorCode, OpenFlags, OptionalExtension, Row, params};
use serde_json::Value;

use crate::error::{Error, Result};
use crate::keychain::Key;
use crate::sync::Fetched;
use crate::{rules, transfers};

/// Each entry upgrades the schema by one version; `user_version` counts how many have run.
/// Never edit an entry once released: users' databases already ran it. Append a new one.
const MIGRATIONS: &[&str] = &[SCHEMA_V1, NOTES_V2, TRANSFERS_V3, CATEGORIES_V4];
const SCHEMA_VERSION: i64 = MIGRATIONS.len() as i64;

const SCHEMA_V1: &str = r#"
-- Plaid keys and access tokens. `fin sql` cannot read this table.
CREATE TABLE secrets (
    name  TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

CREATE TABLE items (
    item_id          TEXT PRIMARY KEY,
    institution_id   TEXT,
    institution_name TEXT,
    cursor           TEXT,
    sync_status      TEXT,
    error            TEXT,
    linked_at        TEXT NOT NULL,
    synced_at        TEXT,
    removed_at       TEXT
);

CREATE TABLE accounts (
    account_id    TEXT PRIMARY KEY,
    item_id       TEXT NOT NULL REFERENCES items(item_id),
    name          TEXT,
    official_name TEXT,
    mask          TEXT,
    type          TEXT,
    subtype       TEXT,
    currency      TEXT
);

CREATE TABLE balances (
    account_id   TEXT NOT NULL REFERENCES accounts(account_id),
    as_of        TEXT NOT NULL,
    current      REAL,
    available    REAL,
    credit_limit REAL,
    PRIMARY KEY (account_id, as_of)
);

CREATE TABLE transactions (
    transaction_id    TEXT PRIMARY KEY,
    account_id        TEXT NOT NULL REFERENCES accounts(account_id),
    date              TEXT NOT NULL,
    authorized_date   TEXT,
    name              TEXT,
    merchant_name     TEXT,
    amount            REAL NOT NULL,
    currency          TEXT,
    pending           INTEGER NOT NULL,
    category          TEXT,
    category_detailed TEXT,
    payment_channel   TEXT,
    raw               TEXT NOT NULL
);
CREATE INDEX transactions_date ON transactions(date);
CREATE INDEX transactions_account ON transactions(account_id);

CREATE VIEW v_transactions AS
SELECT t.date,
       i.institution_name AS institution,
       a.name AS account,
       coalesce(t.merchant_name, t.name) AS payee,
       -t.amount AS flow,
       t.category,
       t.category_detailed,
       t.pending,
       t.transaction_id
FROM transactions t
JOIN accounts a USING (account_id)
JOIN items i USING (item_id);

CREATE VIEW v_latest_balances AS
SELECT i.institution_name AS institution,
       a.name AS account,
       a.mask,
       a.type,
       a.subtype,
       b.as_of,
       b.current,
       b.available,
       b.credit_limit,
       a.account_id
FROM accounts a
JOIN items i USING (item_id)
JOIN balances b ON b.account_id = a.account_id
 AND b.as_of = (SELECT max(as_of) FROM balances WHERE account_id = a.account_id)
WHERE i.removed_at IS NULL;
"#;

const NOTES_V2: &str = r#"
-- What the user knows about their money. A note attached to one transaction explains it; attached
-- to several, it groups them (a trip, a split bill); with only dates, it describes a period.
CREATE TABLE notes (
    note_id    INTEGER PRIMARY KEY,
    body       TEXT NOT NULL CHECK (body <> ''),
    tag        TEXT CHECK (tag <> ''),
    starts     TEXT CHECK (starts IS date(starts)),
    ends       TEXT CHECK (ends IS date(ends)),
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    CHECK (starts IS NULL OR ends IS NULL OR starts <= ends)
);

-- No foreign key to transactions: Plaid can remove a transaction, and the note must survive.
-- `seen_as` records what the transaction looked like, so a lost link can be found again.
CREATE TABLE note_transactions (
    note_id        INTEGER NOT NULL REFERENCES notes(note_id) ON DELETE CASCADE,
    transaction_id TEXT NOT NULL,
    seen_as        TEXT NOT NULL,
    PRIMARY KEY (note_id, transaction_id)
);
CREATE INDEX note_transactions_transaction ON note_transactions(transaction_id);

DROP VIEW v_transactions;
CREATE VIEW v_transactions AS
SELECT t.date,
       i.institution_name AS institution,
       a.name AS account,
       coalesce(t.merchant_name, t.name) AS payee,
       -t.amount AS flow,
       t.category,
       t.category_detailed,
       t.pending,
       n.note_ids,
       n.tags,
       n.notes,
       t.transaction_id
FROM transactions t
JOIN accounts a USING (account_id)
JOIN items i USING (item_id)
LEFT JOIN (SELECT nt.transaction_id,
                  group_concat(n.note_id, ',') AS note_ids,
                  group_concat(n.tag, ',') AS tags,
                  group_concat(n.body, ' | ') AS notes
           FROM note_transactions nt
           JOIN notes n USING (note_id)
           GROUP BY nt.transaction_id) n USING (transaction_id);

CREATE VIEW v_notes AS
SELECT n.note_id,
       n.tag,
       n.starts,
       n.ends,
       count(nt.transaction_id) AS transactions,
       count(nt.transaction_id) - count(t.transaction_id) AS missing,
       round(sum(-t.amount), 2) AS flow,
       min(t.date) AS first_date,
       max(t.date) AS last_date,
       n.body,
       n.created_at,
       n.updated_at
FROM notes n
LEFT JOIN note_transactions nt USING (note_id)
LEFT JOIN transactions t USING (transaction_id)
GROUP BY n.note_id;
"#;

const TRANSFERS_V3: &str = r#"
-- Money the user moved between their own accounts, as pairs of transactions. Derived: fin
-- rebuilds it after every sync (see transfers.rs), so it is never edited by hand.
CREATE TABLE transfers (
    out_id TEXT PRIMARY KEY,
    in_id  TEXT NOT NULL UNIQUE,
    days   INTEGER NOT NULL
);

DROP VIEW v_transactions;
CREATE VIEW v_transactions AS
SELECT t.date,
       i.institution_name AS institution,
       a.name AS account,
       coalesce(t.merchant_name, t.name) AS payee,
       -t.amount AS flow,
       t.category,
       t.category_detailed,
       t.pending,
       coalesce(oa.name, oa.mask, x.other_account) AS transfer_account,
       x.other_id AS transfer_id,
       n.note_ids,
       n.tags,
       n.notes,
       t.transaction_id
FROM transactions t
JOIN accounts a USING (account_id)
JOIN items i USING (item_id)
LEFT JOIN (SELECT p.transaction_id, p.other_id, o.account_id AS other_account
           FROM (SELECT out_id AS transaction_id, in_id AS other_id FROM transfers
                 UNION ALL
                 SELECT in_id, out_id FROM transfers) p
           JOIN transactions o ON o.transaction_id = p.other_id) x USING (transaction_id)
LEFT JOIN accounts oa ON oa.account_id = x.other_account
LEFT JOIN (SELECT nt.transaction_id,
                  group_concat(n.note_id, ',') AS note_ids,
                  group_concat(n.tag, ',') AS tags,
                  group_concat(n.body, ' | ') AS notes
           FROM note_transactions nt
           JOIN notes n USING (note_id)
           GROUP BY nt.transaction_id) n USING (transaction_id);

CREATE VIEW v_transfers AS
SELECT o.date AS sent,
       i.date AS arrived,
       coalesce(oa.name, oa.mask, o.account_id) AS from_account,
       coalesce(ia.name, ia.mask, i.account_id) AS to_account,
       o.amount,
       CASE WHEN 'LOAN_PAYMENTS' IN (o.category, i.category) THEN 'payment' ELSE 'transfer' END
         AS kind,
       x.out_id,
       x.in_id
FROM transfers x
JOIN transactions o ON o.transaction_id = x.out_id
JOIN transactions i ON i.transaction_id = x.in_id
JOIN accounts oa ON oa.account_id = o.account_id
JOIN accounts ia ON ia.account_id = i.account_id;
"#;

const CATEGORIES_V4: &str = r#"
-- A category says what a transaction is (rent, poker, a trip). A note can set one for its
-- transactions; a rule sets one for every transaction its condition matches.
ALTER TABLE notes RENAME COLUMN tag TO category;

-- `condition` is an SQL expression over v_transactions' columns, run read-only.
CREATE TABLE rules (
    rule_id    INTEGER PRIMARY KEY,
    category   TEXT NOT NULL CHECK (category <> ''),
    condition  TEXT NOT NULL CHECK (condition <> ''),
    note       TEXT CHECK (note <> ''),
    created_at TEXT NOT NULL
);

-- Derived: rebuilt after every sync and rule change (see rules.rs). The oldest rule wins.
CREATE TABLE rule_matches (
    transaction_id TEXT PRIMARY KEY,
    rule_id        INTEGER NOT NULL
);

DROP VIEW v_notes;
CREATE VIEW v_notes AS
SELECT n.note_id,
       n.category,
       n.starts,
       n.ends,
       count(nt.transaction_id) AS transactions,
       count(nt.transaction_id) - count(t.transaction_id) AS missing,
       round(sum(-t.amount), 2) AS flow,
       min(t.date) AS first_date,
       max(t.date) AS last_date,
       n.body,
       n.created_at,
       n.updated_at
FROM notes n
LEFT JOIN note_transactions nt USING (note_id)
LEFT JOIN transactions t USING (transaction_id)
GROUP BY n.note_id;

-- category: a note's category, else a rule's, else 'transfer' for a matched pair, else Plaid's.
DROP VIEW v_transactions;
CREATE VIEW v_transactions AS
SELECT t.date,
       i.institution_name AS institution,
       a.name AS account,
       coalesce(t.merchant_name, t.name) AS payee,
       -t.amount AS flow,
       coalesce((SELECT n2.category
                 FROM note_transactions nt2 JOIN notes n2 USING (note_id)
                 WHERE nt2.transaction_id = t.transaction_id AND n2.category IS NOT NULL
                 ORDER BY n2.note_id DESC LIMIT 1),
                r.category,
                CASE WHEN x.other_id IS NOT NULL THEN 'transfer' END,
                lower(t.category)) AS category,
       t.pending,
       coalesce(n.notes, r.note) AS notes,
       n.note_ids,
       rm.rule_id,
       coalesce(oa.name, oa.mask, x.other_account) AS transfer_account,
       x.other_id AS transfer_id,
       t.category AS plaid_category,
       t.category_detailed AS plaid_detailed,
       t.transaction_id
FROM transactions t
JOIN accounts a USING (account_id)
JOIN items i USING (item_id)
LEFT JOIN rule_matches rm USING (transaction_id)
LEFT JOIN rules r ON r.rule_id = rm.rule_id
LEFT JOIN (SELECT p.transaction_id, p.other_id, o.account_id AS other_account
           FROM (SELECT out_id AS transaction_id, in_id AS other_id FROM transfers
                 UNION ALL
                 SELECT in_id, out_id FROM transfers) p
           JOIN transactions o ON o.transaction_id = p.other_id) x USING (transaction_id)
LEFT JOIN accounts oa ON oa.account_id = x.other_account
LEFT JOIN (SELECT nt.transaction_id,
                  group_concat(n.note_id, ',') AS note_ids,
                  group_concat(n.body, ' | ') AS notes
           FROM note_transactions nt
           JOIN notes n USING (note_id)
           GROUP BY nt.transaction_id) n USING (transaction_id);
"#;

/// Opens (creating if needed) the database for writing and brings the schema up to date.
pub fn open(path: &Path, key: &Key) -> Result<Connection> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    let mut conn = Connection::open(path)?;
    unlock(&conn, key)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    prepare(&mut conn)?;
    Ok(conn)
}

/// Opens the database for `fin sql` and the report commands: read-only, no secrets table,
/// no pragmas beyond schema inspection, no ATTACH. An older schema is upgraded first.
pub fn open_readonly(path: &Path, key: &Key) -> Result<Connection> {
    let mut conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    unlock(&conn, key)?;
    let version: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
    if version < SCHEMA_VERSION {
        drop(conn);
        drop(open(path, key)?);
        return open_readonly(path, key);
    }
    if version != SCHEMA_VERSION {
        return Err(Error::msg(format!(
            "database schema is version {version}; this fin only knows {SCHEMA_VERSION}"
        )));
    }
    conn.authorizer(Some(read_only))?;
    Ok(conn)
}

#[cfg(test)]
pub fn open_memory() -> Result<Connection> {
    let mut conn = Connection::open_in_memory()?;
    prepare(&mut conn)?;
    Ok(conn)
}

fn unlock(conn: &Connection, key: &Key) -> Result<()> {
    conn.pragma_update(None, "key", format!("x'{}'", key.hex()))?;
    match conn.query_row("SELECT count(*) FROM sqlite_schema", [], |r| {
        r.get::<_, i64>(0)
    }) {
        Ok(_) => Ok(()),
        Err(rusqlite::Error::SqliteFailure(e, _)) if e.code == ErrorCode::NotADatabase => {
            Err(Error::msg(
                "the Keychain key does not open this database (wrong key, or the file is damaged)",
            ))
        }
        Err(e) => Err(e.into()),
    }
}

fn prepare(conn: &mut Connection) -> Result<()> {
    conn.busy_timeout(Duration::from_secs(10))?;
    conn.pragma_update(None, "foreign_keys", true)?;
    let version: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
    if version > SCHEMA_VERSION {
        return Err(Error::msg(format!(
            "database schema is version {version}; this fin only knows {SCHEMA_VERSION}"
        )));
    }
    for (done, migration) in MIGRATIONS.iter().enumerate().skip(version as usize) {
        conn.execute_batch(&format!(
            "BEGIN; {migration} PRAGMA user_version = {}; COMMIT;",
            done + 1
        ))?;
    }
    if version < SCHEMA_VERSION {
        atomically(conn, rebuild_derived)?;
    }
    Ok(())
}

/// Runs `f` in one transaction, with the connection itself in hand (a rusqlite Transaction
/// can't install the read-only authorizer that rules need).
pub fn atomically<T>(
    conn: &mut Connection,
    f: impl FnOnce(&mut Connection) -> Result<T>,
) -> Result<T> {
    conn.execute_batch("BEGIN IMMEDIATE")?;
    match f(conn) {
        Ok(v) => {
            conn.execute_batch("COMMIT")?;
            Ok(v)
        }
        Err(e) => {
            let _ = conn.execute_batch("ROLLBACK");
            Err(e)
        }
    }
}

/// Recomputes the tables fin derives from transactions: transfer pairs and rule matches.
/// Callers run it inside the transaction that changed the data, via `atomically`.
pub fn rebuild_derived(conn: &mut Connection) -> Result<()> {
    transfers::rebuild(conn)?;
    rules::rebuild(conn)?;
    Ok(())
}

const READ_PRAGMAS: &[&str] = &[
    "table_info",
    "table_xinfo",
    "table_list",
    "index_list",
    "index_info",
    "foreign_key_list",
];

pub fn read_only(ctx: AuthContext<'_>) -> Authorization {
    let allowed = match ctx.action {
        AuthAction::Select | AuthAction::Recursive => true,
        AuthAction::Read { table_name, .. } => !table_name.eq_ignore_ascii_case("secrets"),
        AuthAction::Function { function_name } => {
            let f = function_name.to_ascii_lowercase();
            !f.starts_with("sqlcipher") && f != "load_extension"
        }
        AuthAction::Pragma { pragma_name, .. } => READ_PRAGMAS
            .iter()
            .any(|p| p.eq_ignore_ascii_case(pragma_name)),
        _ => false,
    };
    if allowed {
        Authorization::Allow
    } else {
        Authorization::Deny
    }
}

pub struct Item {
    pub item_id: String,
    pub institution_id: Option<String>,
    pub institution_name: Option<String>,
    pub cursor: Option<String>,
}

impl Item {
    pub fn label(&self) -> &str {
        self.institution_name.as_deref().unwrap_or(&self.item_id)
    }

    fn from_row(r: &Row) -> rusqlite::Result<Item> {
        Ok(Item {
            item_id: r.get("item_id")?,
            institution_id: r.get("institution_id")?,
            institution_name: r.get("institution_name")?,
            cursor: r.get("cursor")?,
        })
    }
}

pub fn item(conn: &Connection, item_id: &str) -> Result<Option<Item>> {
    Ok(conn
        .query_row(
            "SELECT * FROM items WHERE item_id = ?",
            [item_id],
            Item::from_row,
        )
        .optional()?)
}

pub fn active_items(conn: &Connection) -> Result<Vec<Item>> {
    let mut stmt =
        conn.prepare("SELECT * FROM items WHERE removed_at IS NULL ORDER BY institution_name")?;
    let rows = stmt.query_map([], Item::from_row)?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

pub fn token_name(item_id: &str) -> String {
    format!("access_token.{item_id}")
}

pub fn secret(conn: &Connection, name: &str) -> Result<Option<String>> {
    Ok(conn
        .query_row("SELECT value FROM secrets WHERE name = ?", [name], |r| {
            r.get(0)
        })
        .optional()?)
}

pub fn set_secret(conn: &Connection, name: &str, value: &str) -> Result<()> {
    conn.execute(
        "INSERT INTO secrets (name, value) VALUES (?, ?)
         ON CONFLICT (name) DO UPDATE SET value = excluded.value",
        params![name, value],
    )?;
    Ok(())
}

/// Records a newly linked item and its access token together.
pub fn add_item(
    conn: &mut Connection,
    item_id: &str,
    access_token: &str,
    institution_id: Option<&str>,
    institution_name: Option<&str>,
) -> Result<()> {
    let tx = conn.transaction()?;
    set_secret(&tx, &token_name(item_id), access_token)?;
    tx.execute(
        "INSERT INTO items (item_id, institution_id, institution_name, linked_at)
         VALUES (?, ?, ?, strftime('%Y-%m-%dT%H:%M:%SZ', 'now'))
         ON CONFLICT (item_id) DO UPDATE SET
           institution_id = coalesce(excluded.institution_id, institution_id),
           institution_name = coalesce(excluded.institution_name, institution_name),
           error = NULL, removed_at = NULL",
        params![item_id, institution_id, institution_name],
    )?;
    tx.commit()?;
    Ok(())
}

pub fn set_error(conn: &Connection, item_id: &str, error: Option<&str>) -> Result<()> {
    conn.execute(
        "UPDATE items SET error = ? WHERE item_id = ?",
        params![error, item_id],
    )?;
    Ok(())
}

/// Marks an item removed and deletes its access token; its history stays.
pub fn remove_item(conn: &mut Connection, item_id: &str) -> Result<()> {
    let tx = conn.transaction()?;
    tx.execute("DELETE FROM secrets WHERE name = ?", [token_name(item_id)])?;
    tx.execute(
        "UPDATE items SET removed_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now'), cursor = NULL
         WHERE item_id = ?",
        [item_id],
    )?;
    tx.commit()?;
    Ok(())
}

fn field<'a>(v: &'a Value, k: &str) -> Result<&'a str> {
    v.get(k)
        .and_then(Value::as_str)
        .ok_or_else(|| Error::msg(format!("Plaid response is missing {k}")))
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

/// Writes one complete sync run (accounts, today's balances, transaction changes, and the
/// new cursor) in a single transaction, so a failure leaves the item where it was.
pub fn apply_sync(conn: &mut Connection, item_id: &str, f: &Fetched, as_of: &str) -> Result<()> {
    atomically(conn, |conn| {
        {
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
            "INSERT OR REPLACE INTO transactions VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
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
            let mut unfollowed =
                conn.prepare("DELETE FROM note_transactions WHERE transaction_id = ?")?;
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
        }
        rebuild_derived(conn)?;
        conn.execute(
            "UPDATE items SET cursor = coalesce(nullif(?, ''), cursor), sync_status = ?,
           synced_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now'), error = NULL
         WHERE item_id = ?",
            params![f.cursor, f.status, item_id],
        )?;
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_path(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("fin-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir.join("test.db")
    }

    #[test]
    fn uses_commoncrypto() {
        let conn = Connection::open_in_memory().unwrap();
        conn.pragma_update(None, "key", "x'00'").unwrap();
        let provider: String = conn
            .query_row("PRAGMA cipher_provider", [], |r| r.get(0))
            .unwrap();
        assert_eq!(provider, "commoncrypto");
    }

    #[test]
    fn file_is_encrypted_and_needs_the_key() {
        let path = temp_path("enc");
        {
            let mut conn = open(&path, &Key::for_test('a')).unwrap();
            add_item(
                &mut conn,
                "item1",
                "access-secret-value",
                Some("ins_1"),
                Some("Bank"),
            )
            .unwrap();
        }
        let bytes = std::fs::read(&path).unwrap();
        assert!(!bytes.starts_with(b"SQLite format 3"));
        let needle = b"access-secret-value";
        assert!(!bytes.windows(needle.len()).any(|w| w == needle));

        let err = open(&path, &Key::for_test('b')).err().unwrap();
        assert!(err.to_string().contains("does not open"), "{err}");

        let conn = open_readonly(&path, &Key::for_test('a')).unwrap();
        let n: i64 = conn
            .query_row("SELECT count(*) FROM items", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 1);
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn old_databases_upgrade_in_place_even_when_opened_for_reading() {
        let path = temp_path("upgrade");
        {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let conn = Connection::open(&path).unwrap();
            unlock(&conn, &Key::for_test('a')).unwrap();
            conn.execute_batch(&format!(
                "{SCHEMA_V1} PRAGMA user_version = 1;
                 INSERT INTO items (item_id, linked_at) VALUES ('i', 'now');
                 INSERT INTO accounts (account_id, item_id) VALUES ('a', 'i'), ('b', 'i');
                 INSERT INTO transactions
                   (transaction_id, account_id, date, amount, pending, category, raw)
                 VALUES ('t', 'a', '2026-01-01', 1.5, 0, 'TRANSFER_OUT', '{{}}'),
                        ('u', 'b', '2026-01-02', -1.5, 0, 'TRANSFER_IN', '{{}}');"
            ))
            .unwrap();
        }
        let conn = open_readonly(&path, &Key::for_test('a')).unwrap();
        let (notes, transfer): (Option<String>, String) = conn
            .query_row(
                "SELECT notes, transfer_id FROM v_transactions WHERE transaction_id = 't'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((notes, transfer.as_str()), (None, "u"));
        let conn = open(&path, &Key::for_test('a')).unwrap();
        let version: i64 = conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn readonly_blocks_secrets_writes_and_attach() {
        let path = temp_path("ro");
        {
            let mut conn = open(&path, &Key::for_test('a')).unwrap();
            add_item(&mut conn, "item1", "tok", None, None).unwrap();
        }
        let conn = open_readonly(&path, &Key::for_test('a')).unwrap();
        for sql in [
            "SELECT * FROM secrets",
            "SELECT value FROM SECRETS",
            "SELECT * FROM main.secrets",
            "WITH s AS (SELECT * FROM secrets) SELECT * FROM s",
            "DELETE FROM items",
            "UPDATE items SET error = 'x'",
            "ATTACH DATABASE 'x.db' AS x",
            "PRAGMA key = 'x'",
            "PRAGMA rekey = 'x'",
            "SELECT sqlcipher_export('x')",
            "PRAGMA writable_schema = 1",
        ] {
            assert!(conn.prepare(sql).is_err(), "allowed: {sql}");
        }
        for sql in [
            "SELECT * FROM v_transactions",
            "SELECT name FROM sqlite_schema",
            "PRAGMA table_info(transactions)",
            "SELECT date('now'), printf('%.2f', 1.0), json_extract('{\"a\":1}', '$.a')",
        ] {
            conn.prepare(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
        }
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }
}

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::Duration;

use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
use rusqlite::{Connection, ErrorCode, OpenFlags, OptionalExtension, Row, params};
use serde_json::Value;

use crate::error::{Error, Result};
use crate::keychain::Key;
use crate::sync::Fetched;

const SCHEMA_VERSION: i64 = 1;

const SCHEMA: &str = r#"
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

/// Opens (creating if needed) the database for writing and brings the schema up to date.
pub fn open(path: &Path, key: &Key) -> Result<Connection> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    let conn = Connection::open(path)?;
    unlock(&conn, key)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    prepare(&conn)?;
    Ok(conn)
}

/// Opens the database for `fin sql` and the report commands: read-only, no secrets table,
/// no pragmas beyond schema inspection, no ATTACH.
pub fn open_readonly(path: &Path, key: &Key) -> Result<Connection> {
    let mut conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    unlock(&conn, key)?;
    let version: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
    if version != SCHEMA_VERSION {
        return Err(Error::msg(format!(
            "database schema is version {version}, expected {SCHEMA_VERSION}; run `fin sync` first"
        )));
    }
    conn.authorizer(Some(read_only))?;
    Ok(conn)
}

#[cfg(test)]
pub fn open_memory() -> Result<Connection> {
    let conn = Connection::open_in_memory()?;
    prepare(&conn)?;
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

fn prepare(conn: &Connection) -> Result<()> {
    conn.busy_timeout(Duration::from_secs(10))?;
    conn.pragma_update(None, "foreign_keys", true)?;
    let version: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
    if version > SCHEMA_VERSION {
        return Err(Error::msg(format!(
            "database schema is version {version}; this fin only knows {SCHEMA_VERSION}"
        )));
    }
    if version < 1 {
        conn.execute_batch(&format!(
            "BEGIN; {SCHEMA} PRAGMA user_version = {SCHEMA_VERSION}; COMMIT;"
        ))?;
    }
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

fn read_only(ctx: AuthContext<'_>) -> Authorization {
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
    let tx = conn.transaction()?;
    {
        let mut upsert_account = tx.prepare(
            "INSERT INTO accounts (account_id, item_id, name, official_name, mask, type, subtype, currency)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT (account_id) DO UPDATE SET
               name = excluded.name, official_name = excluded.official_name, mask = excluded.mask,
               type = excluded.type, subtype = excluded.subtype, currency = excluded.currency",
        )?;
        let mut balance = tx.prepare(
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
            tx.prepare("INSERT OR IGNORE INTO accounts (account_id, item_id) VALUES (?, ?)")?;
        let mut upsert_txn = tx.prepare(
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

        let mut delete = tx.prepare("DELETE FROM transactions WHERE transaction_id = ?")?;
        for id in &f.removed {
            delete.execute([id])?;
        }
    }
    tx.execute(
        "UPDATE items SET cursor = coalesce(nullif(?, ''), cursor), sync_status = ?,
           synced_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now'), error = NULL
         WHERE item_id = ?",
        params![f.cursor, f.status, item_id],
    )?;
    tx.commit()?;
    Ok(())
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

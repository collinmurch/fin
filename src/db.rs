use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::Duration;

use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
use rusqlite::{Connection, ErrorCode, OpenFlags, OptionalExtension, Row, params};

use crate::error::{Error, Result};
use crate::keychain::Key;
use crate::{rules, transfers};

/// Each entry upgrades the schema by one version; `user_version` counts how many have run.
/// Never edit an entry once released: users' databases already ran it. Append a new one.
const MIGRATIONS: &[&str] = &[
    include_str!("migrations/1_schema.sql"),
    include_str!("migrations/2_notes.sql"),
    include_str!("migrations/3_transfers.sql"),
    include_str!("migrations/4_categories.sql"),
    include_str!("migrations/5_cents.sql"),
    include_str!("migrations/6_derived.sql"),
    include_str!("migrations/7_investments.sql"),
    include_str!("migrations/8_groups.sql"),
    include_str!("migrations/9_plaid_category.sql"),
    include_str!("migrations/10_exact_views.sql"),
];
const SCHEMA_VERSION: i64 = MIGRATIONS.len() as i64;

/// The current UTC time in SQL, for `*_at` columns.
pub const NOW: &str = "strftime('%Y-%m-%dT%H:%M:%SZ', 'now')";

/// Opens (creating if needed) the database for writing and brings the schema up to date.
pub fn open(path: &Path, key: &Key) -> Result<Connection> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    let mut conn = Connection::open(path)?;
    unlock(&conn, key)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    conn.pragma_update(None, "foreign_keys", true)?;
    migrate(&mut conn)?;
    Ok(conn)
}

/// Opens the database for `fin sql` and the report commands: read-only, no secrets table,
/// no pragmas beyond schema inspection, no ATTACH. An older schema is upgraded first.
pub fn open_readonly(path: &Path, key: &Key) -> Result<Connection> {
    let mut conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    unlock(&conn, key)?;
    match version(&conn)? {
        v if v < SCHEMA_VERSION => {
            drop(conn);
            drop(open(path, key)?);
            return open_readonly(path, key);
        }
        v if v > SCHEMA_VERSION => return Err(too_new(v)),
        _ => {}
    }
    conn.authorizer(Some(read_only))?;
    Ok(conn)
}

#[cfg(test)]
pub fn open_memory() -> Result<Connection> {
    let mut conn = Connection::open_in_memory()?;
    conn.pragma_update(None, "foreign_keys", true)?;
    migrate(&mut conn)?;
    Ok(conn)
}

/// Keys the connection and checks the key opens the file. Waits for another fin's write to
/// finish rather than failing with "database is locked".
fn unlock(conn: &Connection, key: &Key) -> Result<()> {
    conn.busy_timeout(Duration::from_secs(10))?;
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

fn version(conn: &Connection) -> Result<i64> {
    Ok(conn.pragma_query_value(None, "user_version", |r| r.get(0))?)
}

fn too_new(version: i64) -> Error {
    Error::msg(format!(
        "database schema is version {version}; this fin only knows {SCHEMA_VERSION}"
    ))
}

/// Runs every pending migration and then rebuilds the derived tables, all in one transaction,
/// so a failure leaves the database as it was. The version is read again once the write lock
/// is held, so when two fins open an old database at once, the second finds the work done.
/// A file is checked for damage and copied to `<file>.v<old version>.bak` before it changes.
fn migrate(conn: &mut Connection) -> Result<()> {
    if version(conn)? == SCHEMA_VERSION {
        return Ok(());
    }
    atomically(conn, |conn| {
        let from = version(conn)?;
        if from > SCHEMA_VERSION {
            return Err(too_new(from));
        }
        if from == SCHEMA_VERSION {
            return Ok(());
        }
        if let Some(path) = conn.path().filter(|p| from > 0 && !p.is_empty()) {
            if let Some(first) = damage(conn)?.first() {
                return Err(Error::msg(format!(
                    "the database is damaged, so fin won't upgrade it ({first}); see `fin check`"
                )));
            }
            let copy = format!("{path}.v{from}.bak");
            std::fs::copy(path, &copy)
                .map_err(|e| Error::msg(format!("copying the database to {copy}: {e}")))?;
        }
        for migration in &MIGRATIONS[from as usize..] {
            conn.execute_batch(migration)?;
        }
        conn.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        rules::warn(&rebuild_derived(conn)?);
        Ok(())
    })
}

/// Opens the database read-only, without upgrading it, and lists everything wrong with it:
/// `damage`, plus rows whose parent row is gone. Empty when the database is sound.
pub fn check(path: &Path, key: &Key) -> Result<Vec<String>> {
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    unlock(&conn, key)?;
    let mut found = damage(&conn)?;
    let mut stmt = conn.prepare("PRAGMA foreign_key_check")?;
    let orphans = stmt.query_map([], |r| {
        Ok(format!(
            "{} row {} refers to a missing {} row",
            r.get::<_, String>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, String>(2)?
        ))
    })?;
    for orphan in orphans {
        found.push(orphan?);
    }
    Ok(found)
}

/// Reads every page: SQLCipher checks each page's HMAC, which fails if the file was damaged or
/// changed without the key, and then SQLite checks every table and index. SQLite can't read a
/// page that fails its HMAC, so its check runs only once every page passes.
fn damage(conn: &Connection) -> Result<Vec<String>> {
    for pragma in ["cipher_integrity_check", "integrity_check"] {
        let mut stmt = conn.prepare(&format!("PRAGMA {pragma}"))?;
        let found = stmt
            .query_map([], |r| r.get::<_, String>(0))?
            .filter(|line| !matches!(line.as_deref(), Ok("ok")))
            .collect::<rusqlite::Result<Vec<_>>>();
        match found {
            Ok(found) if found.is_empty() => {}
            Ok(found) => return Ok(found),
            Err(rusqlite::Error::SqliteFailure(e, msg)) if e.code == ErrorCode::DatabaseCorrupt => {
                return Ok(vec![msg.unwrap_or_else(|| e.to_string())]);
            }
            Err(e) => return Err(e.into()),
        }
    }
    Ok(Vec::new())
}

/// Runs `f` in one transaction, or in a savepoint when a transaction is already open, so a
/// failure undoes only what `f` did. It hands over the connection itself, since a rusqlite
/// Transaction can't install the read-only authorizer that rules need.
pub fn atomically<T>(
    conn: &mut Connection,
    f: impl FnOnce(&mut Connection) -> Result<T>,
) -> Result<T> {
    let (begin, commit, rollback) = if conn.is_autocommit() {
        ("BEGIN IMMEDIATE", "COMMIT", "ROLLBACK")
    } else {
        (
            "SAVEPOINT nested",
            "RELEASE nested",
            "ROLLBACK TO nested; RELEASE nested",
        )
    };
    conn.execute_batch(begin)?;
    match f(conn) {
        Ok(v) => {
            conn.execute_batch(commit)?;
            Ok(v)
        }
        Err(e) => {
            let _ = conn.execute_batch(rollback);
            Err(e)
        }
    }
}

/// Recomputes `derived`: transfer pairs, then the rules, which see the pairs. Callers run it
/// inside the transaction that changed transactions or rules, via `atomically`. Returns the
/// rules whose condition didn't run; the rest still apply.
pub fn rebuild_derived(conn: &mut Connection) -> Result<Vec<rules::Broken>> {
    conn.execute("DELETE FROM derived", [])?;
    transfers::rebuild(conn)?;
    rules::rebuild(conn)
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

/// Parses a note or rule id ("3" or "#3") and checks that it exists.
pub fn find(conn: &Connection, what: &str, id: &str) -> Result<i64> {
    let n: i64 = id
        .trim_start_matches('#')
        .parse()
        .map_err(|_| Error::msg(format!("'{id}' is not a {what} id")))?;
    conn.query_row(
        &format!("SELECT 1 FROM {what}s WHERE {what}_id = ?"),
        [n],
        |_| Ok(()),
    )
    .optional()?
    .ok_or_else(|| Error::msg(format!("no {what} {n}; see `fin {what}s`")))?;
    Ok(n)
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

fn token_name(item_id: &str) -> String {
    format!("access_token.{item_id}")
}

pub fn access_token(conn: &Connection, item_id: &str) -> Result<Option<String>> {
    secret(conn, &token_name(item_id))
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
    atomically(conn, |conn| {
        set_secret(conn, &token_name(item_id), access_token)?;
        conn.execute(
            &format!(
                "INSERT INTO items (item_id, institution_id, institution_name, linked_at)
                 VALUES (?, ?, ?, {NOW})
                 ON CONFLICT (item_id) DO UPDATE SET
                   institution_id = coalesce(excluded.institution_id, institution_id),
                   institution_name = coalesce(excluded.institution_name, institution_name),
                   error = NULL, removed_at = NULL"
            ),
            params![item_id, institution_id, institution_name],
        )?;
        Ok(())
    })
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
    atomically(conn, |conn| {
        conn.execute("DELETE FROM secrets WHERE name = ?", [token_name(item_id)])?;
        conn.execute(
            &format!("UPDATE items SET removed_at = {NOW}, cursor = NULL WHERE item_id = ?"),
            [item_id],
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

    /// A database as a release with schema `version` left it, plus `extra` SQL.
    fn old_database(name: &str, version: usize, extra: &str) -> std::path::PathBuf {
        let path = temp_path(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let conn = Connection::open(&path).unwrap();
        unlock(&conn, &Key::for_test('a')).unwrap();
        conn.execute_batch(&format!(
            "{} PRAGMA user_version = {version};
             INSERT INTO items (item_id, linked_at) VALUES ('i', 'now');
             INSERT INTO accounts (account_id, item_id) VALUES ('a', 'i'), ('b', 'i');
             INSERT INTO transactions
               (transaction_id, account_id, date, amount, pending, category, raw)
             VALUES ('t', 'a', '2026-01-01', 1.5, 0, 'TRANSFER_OUT', '{{}}'),
                    ('u', 'b', '2026-01-02', -1.5, 0, 'TRANSFER_IN', '{{}}');
             {extra}",
            MIGRATIONS[..version].concat()
        ))
        .unwrap();
        path
    }

    fn raw_version(path: &Path) -> i64 {
        let conn = Connection::open(path).unwrap();
        unlock(&conn, &Key::for_test('a')).unwrap();
        version(&conn).unwrap()
    }

    #[test]
    fn old_databases_upgrade_in_place_even_when_opened_for_reading() {
        let path = old_database("upgrade", 1, "");
        let conn = open_readonly(&path, &Key::for_test('a')).unwrap();
        let (note, transfer, cents): (Option<i64>, String, i64) = conn
            .query_row(
                "SELECT note_id, transfer_id, (SELECT cents FROM transactions WHERE transaction_id = 't')
                 FROM v_transactions WHERE transaction_id = 't'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!((note, transfer.as_str(), cents), (None, "u", 150));
        assert_eq!(raw_version(&path), SCHEMA_VERSION);

        let backup = path.with_extension("db.v1.bak");
        assert_eq!(
            raw_version(&backup),
            1,
            "the copy is the database as it was"
        );
        let mode = std::fs::metadata(&backup).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn notes_and_rules_categorize_the_same_after_an_upgrade() {
        let path = old_database(
            "categories",
            4,
            "INSERT INTO notes (note_id, body, category, created_at, updated_at)
               VALUES (1, 'A gift', 'gift', 'now', 'now');
             INSERT INTO note_transactions VALUES (1, 't', 'seen');
             INSERT INTO rules (rule_id, category, condition, created_at)
               VALUES (1, 'refund', 'flow > 0', 'now');
             INSERT INTO transfers VALUES ('t', 'u', 1);
             INSERT INTO rule_matches VALUES ('u', 1);",
        );
        let conn = open_readonly(&path, &Key::for_test('a')).unwrap();
        let rows: Vec<(String, String, String)> = conn
            .prepare(
                "SELECT category, transfer_id, category_from FROM v_transactions
                 ORDER BY transaction_id",
            )
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        let row = |c: &str, x: &str, n: &str| (c.to_string(), x.to_string(), n.to_string());
        assert_eq!(rows, [row("gift", "u", "note"), row("refund", "t", "rule")]);
        assert_eq!(raw_version(&path.with_extension("db.v4.bak")), 4);
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn notes_become_groups_on_upgrade_and_keep_what_they_said() {
        let path = old_database(
            "groups",
            7,
            "UPDATE items SET cursor = 'c';
             INSERT INTO notes (note_id, body, category, starts, ends, created_at, updated_at)
             VALUES (1, 'Trip', NULL, '2026-01-01', '2026-01-09', 'now', 'now'),
                    (2, 'Gift', 'gift', NULL, NULL, 'now', 'now'),
                    (3, 'Later', NULL, NULL, '2026-02-01', 'now', 'now');
             INSERT INTO note_transactions VALUES (1, 't', 'seen t'), (2, 't', 'seen t'),
                                                  (3, 't', 'seen t'), (3, 'u', 'seen u');",
        );
        let conn = open_readonly(&path, &Key::for_test('a')).unwrap();
        let all = |sql: &str| -> Vec<String> {
            conn.prepare(sql)
                .unwrap()
                .query_map([], |r| r.get(0))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        };
        assert_eq!(
            all("SELECT transaction_id || '=' || note_id FROM note_transactions ORDER BY 1"),
            ["t=2", "u=3"],
            "a transaction stays in the note whose category it showed"
        );
        assert_eq!(
            all("SELECT body FROM notes ORDER BY note_id"),
            [
                "Trip\n(2026-01-01 to 2026-01-09)\nAlso covered, now in note 2: seen t",
                "Gift",
                "Later\n(... to 2026-02-01)\nAlso covered, now in note 2: seen t",
            ]
        );
        assert_eq!(
            all("SELECT coalesce(cursor, 'none') FROM items"),
            ["none"],
            "each item pulls its history again for original descriptions"
        );
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_failed_upgrade_changes_nothing() {
        let path = old_database("failed", 1, "CREATE TABLE rules (x);");
        let err = open(&path, &Key::for_test('a')).err().unwrap();
        assert!(err.to_string().contains("rules"), "{err}");
        let conn = Connection::open(&path).unwrap();
        unlock(&conn, &Key::for_test('a')).unwrap();
        let tables: String = conn
            .query_row(
                "SELECT group_concat(name, ',') FROM
                   (SELECT name FROM sqlite_schema
                    WHERE name IN ('notes', 'transfers', 'rules') ORDER BY name)",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(tables, "rules", "migrations 2 and 3 were undone");
        assert_eq!(version(&conn).unwrap(), 1);
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    fn damage_last_page(path: &Path) {
        let mut bytes = std::fs::read(path).unwrap();
        let i = bytes.len() - 2000;
        bytes[i] ^= 0xff;
        std::fs::write(path, bytes).unwrap();
    }

    #[test]
    fn check_finds_a_damaged_page() {
        let path = temp_path("check");
        {
            let mut conn = open(&path, &Key::for_test('a')).unwrap();
            for i in 0..100 {
                add_item(
                    &mut conn,
                    &format!("item{i}"),
                    "tok",
                    None,
                    Some(&"x".repeat(200)),
                )
                .unwrap();
            }
        }
        assert_eq!(
            check(&path, &Key::for_test('a')).unwrap(),
            Vec::<String>::new()
        );
        damage_last_page(&path);
        let found = check(&path, &Key::for_test('a')).unwrap();
        assert!(found.iter().any(|p| p.contains("HMAC")), "{found:?}");
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_damaged_database_is_not_upgraded() {
        let path = old_database("damaged", 1, "");
        damage_last_page(&path);
        let err = open(&path, &Key::for_test('a')).err().unwrap();
        assert!(err.to_string().contains("damaged"), "{err}");
        assert!(!path.with_extension("db.v1.bak").exists());
        assert_eq!(raw_version(&path), 1);
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn fins_opening_an_old_database_at_once_upgrade_it_once() {
        let path = old_database("race", 1, "");
        std::thread::scope(|s| {
            let opens: Vec<_> = (0..6)
                .map(|_| s.spawn(|| open_readonly(&path, &Key::for_test('a')).map(drop)))
                .collect();
            for open in opens {
                open.join().unwrap().unwrap();
            }
        });
        assert_eq!(raw_version(&path), SCHEMA_VERSION);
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
        // VACUUM INTO writes even on a read-only connection; only the authorizer, refusing the
        // ATTACH it runs inside, stops it.
        let copy = path.with_extension("copy");
        for sql in ["VACUUM", &format!("VACUUM INTO '{}'", copy.display())] {
            assert!(conn.execute_batch(sql).is_err(), "allowed: {sql}");
        }
        assert!(!copy.exists());
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }
}

mod config;
mod db;
mod error;
mod keychain;
mod link;
mod output;
mod plaid;
mod sync;

use std::io::Read;
use std::process::ExitCode;

use rusqlite::Connection;

use config::{Env, Home};
use error::{Error, Result};
use plaid::Plaid;

const USAGE: &str = "\
usage: fin [--env sandbox|production] <command>

  init                            create fin.toml and the encrypted database; store Plaid keys from .env
  link [--update ITEM_ID]         connect an institution in the browser, or repair one
  sandbox-link [--institution ID] create a test item without the browser (sandbox only)
  sync                            pull accounts, balances, and transactions for every item
  items                           list linked institutions
  balances                        latest balance per account
  sql [--json] [QUERY]            run one read-only query (QUERY from stdin if omitted)
  schema                          print the tables and views
  unlink ITEM_ID                  remove an item at Plaid; its history stays

fin works in the nearest folder at or above the current one that has a fin.toml (or in
FIN_HOME). fin.toml names the environment; --env overrides it for one command.";

const REAUTH_CODES: &[&str] = &[
    "ITEM_LOGIN_REQUIRED",
    "PENDING_EXPIRATION",
    "PENDING_DISCONNECT",
];
const SANDBOX_INSTITUTION: &str = "ins_109508";
const CLIENT_ID: &str = "plaid.client_id";
const SECRET: &str = "plaid.secret";

fn main() -> ExitCode {
    match run(std::env::args().skip(1).collect()) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("fin: {e}");
            ExitCode::FAILURE
        }
    }
}

fn usage() -> Result<ExitCode> {
    eprintln!("{USAGE}");
    Ok(ExitCode::from(2))
}

fn run(args: Vec<String>) -> Result<ExitCode> {
    let mut env_name = None;
    let mut rest = Vec::new();
    let mut it = args.into_iter();
    while let Some(a) = it.next() {
        if a == "--env" {
            env_name = Some(it.next().ok_or_else(|| Error::msg("--env needs a value"))?);
        } else if let Some(v) = a.strip_prefix("--env=") {
            env_name = Some(v.to_owned());
        } else {
            rest.push(a);
        }
    }
    let env = env_name.as_deref().map(Env::parse).transpose()?;
    let rest: Vec<&str> = rest.iter().map(String::as_str).collect();
    let home = || Home::find(env);

    match rest.as_slice() {
        ["init"] => init(&Home::find_or_create(env)?),
        ["help" | "-h" | "--help"] => {
            println!("{USAGE}");
            Ok(ExitCode::SUCCESS)
        }
        ["link"] => link(&home()?, None),
        ["link", "--update", id] => link(&home()?, Some(id)),
        ["sandbox-link"] => sandbox_link(&home()?, SANDBOX_INSTITUTION),
        ["sandbox-link", "--institution", id] => sandbox_link(&home()?, id),
        ["sync"] => sync(&home()?),
        ["items"] => items(&home()?),
        ["balances"] => balances(&home()?),
        ["schema"] => schema(&home()?),
        ["sql", "--json", q @ ..] if q.len() <= 1 => sql(&home()?, q.first().copied(), true),
        ["sql", q @ ..] if q.len() <= 1 => sql(&home()?, q.first().copied(), false),
        ["unlink", id] => unlink(&home()?, id),
        _ => usage(),
    }
}

fn existing_db(home: &Home) -> Result<std::path::PathBuf> {
    let path = home.db_path();
    if !path.exists() {
        return Err(Error::msg(format!(
            "no {} database in {} yet; run `fin init`",
            home.env,
            home.dir.display()
        )));
    }
    Ok(path)
}

fn open_db(home: &Home) -> Result<Connection> {
    let env = home.env;
    let path = existing_db(home)?;
    let key = keychain::load(env)?.ok_or_else(|| {
        Error::msg(format!(
            "{} exists but the Keychain has no key for it (service {}, account {})",
            path.display(),
            keychain::SERVICE,
            keychain::account(env)
        ))
    })?;
    db::open(&path, &key)
}

fn open_readonly(home: &Home) -> Result<Connection> {
    let env = home.env;
    let path = existing_db(home)?;
    let key = keychain::load(env)?
        .ok_or_else(|| Error::msg(format!("the Keychain has no key for the {env} database")))?;
    db::open_readonly(&path, &key)
}

fn client(conn: &Connection, env: Env) -> Result<Plaid> {
    match (db::secret(conn, CLIENT_ID)?, db::secret(conn, SECRET)?) {
        (Some(id), Some(secret)) => Ok(Plaid::new(env, id, secret)),
        _ => Err(Error::msg(format!(
            "no Plaid keys stored for {env}; put them in .env and run `fin init`"
        ))),
    }
}

fn access_token(conn: &Connection, item_id: &str) -> Result<String> {
    db::secret(conn, &db::token_name(item_id))?
        .ok_or_else(|| Error::msg(format!("no access token stored for item {item_id}")))
}

fn init(home: &Home) -> Result<ExitCode> {
    let env = home.env;
    let path = home.db_path();
    let key = match (keychain::load(env)?, path.exists()) {
        (Some(key), _) => key,
        (None, true) => {
            return Err(Error::msg(format!(
                "{} exists but the Keychain has no key for it; refusing to create a new key",
                path.display()
            )));
        }
        (None, false) => {
            let key = keychain::Key::generate()?;
            keychain::store(env, &key)?;
            println!(
                "Stored a new database key in the login Keychain (service {}, account {}).",
                keychain::SERVICE,
                keychain::account(env)
            );
            println!(
                "Back it up in your password manager; without it the database cannot be read."
            );
            key
        }
    };
    let created = !path.exists();
    let conn = db::open(&path, &key)?;
    if created {
        println!("Created {}.", path.display());
    }

    match home.plaid_keys() {
        Some((id, secret)) => {
            db::set_secret(&conn, CLIENT_ID, &id)?;
            db::set_secret(&conn, SECRET, &secret)?;
            println!("Stored the Plaid {env} keys in the database. You can delete .env now.");
        }
        None if db::secret(&conn, SECRET)?.is_some() => {
            println!("Plaid {env} keys are already stored.");
        }
        None => {
            println!(
                "No Plaid keys found. Set PLAID_CLIENT_ID and PLAID_SECRET in .env, then run init again."
            );
            return Ok(ExitCode::FAILURE);
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn link(home: &Home, update: Option<&str>) -> Result<ExitCode> {
    let env = home.env;
    let mut conn = open_db(home)?;
    let plaid = client(&conn, env)?;

    if let Some(item_id) = update {
        if db::item(&conn, item_id)?.is_none() {
            return Err(Error::msg(format!(
                "unknown item {item_id}; see `fin items`"
            )));
        }
        let token = access_token(&conn, item_id)?;
        return match link::run(&plaid, Some(&token))? {
            link::Outcome::Updated | link::Outcome::Added(_) => {
                db::set_error(&conn, item_id, None)?;
                println!("Reconnected {item_id}. Run `fin sync`.");
                Ok(ExitCode::SUCCESS)
            }
            link::Outcome::Exited(why) => {
                println!("{why}");
                Ok(ExitCode::FAILURE)
            }
        };
    }

    let added = match link::run(&plaid, None)? {
        link::Outcome::Added(added) => added,
        link::Outcome::Updated => Vec::new(),
        link::Outcome::Exited(why) => {
            println!("{why}");
            return Ok(ExitCode::FAILURE);
        }
    };
    for result in added {
        let public = result["public_token"]
            .as_str()
            .ok_or_else(|| Error::msg("Link result is missing public_token"))?;
        let inst_id = result["institution"]["institution_id"].as_str();
        let inst_name = result["institution"]["name"].as_str();
        let label = inst_name.unwrap_or("institution");
        let dupes: Vec<db::Item> = db::active_items(&conn)?
            .into_iter()
            .filter(|i| inst_id.is_some() && i.institution_id.as_deref() == inst_id)
            .collect();

        let (token, item_id) = plaid.exchange(public)?;
        db::add_item(&mut conn, &item_id, &token, inst_id, inst_name)?;
        println!("Linked {label} as item {item_id}.");
        if let Some(d) = dupes.first() {
            println!(
                "warning: {label} was already linked as {}; unlink one so Plaid does not bill both",
                d.item_id
            );
        }
    }
    println!("Run `fin sync` to pull transactions.");
    Ok(ExitCode::SUCCESS)
}

fn sandbox_link(home: &Home, institution: &str) -> Result<ExitCode> {
    let env = home.env;
    if env != Env::Sandbox {
        return Err(Error::msg(
            "sandbox-link only works in sandbox: fin --env sandbox sandbox-link",
        ));
    }
    let mut conn = open_db(home)?;
    let plaid = client(&conn, env)?;
    let name = plaid.institution_name(institution)?;
    let (token, item_id) = plaid.exchange(&plaid.sandbox_public_token(institution)?)?;
    db::add_item(&mut conn, &item_id, &token, Some(institution), Some(&name))?;
    println!("Linked sandbox {name} as item {item_id}.");
    Ok(ExitCode::SUCCESS)
}

fn sync(home: &Home) -> Result<ExitCode> {
    let env = home.env;
    let mut conn = open_db(home)?;
    let plaid = client(&conn, env)?;
    let items = db::active_items(&conn)?;
    if items.is_empty() {
        println!("No linked items; run `fin link`.");
        return Ok(ExitCode::SUCCESS);
    }
    let tokens: Vec<Result<String>> = items
        .iter()
        .map(|i| access_token(&conn, &i.item_id))
        .collect();

    // Network work runs in parallel; writes happen afterwards on this thread, one
    // transaction per item.
    let fetched: Vec<Result<sync::Fetched>> = std::thread::scope(|s| {
        let handles: Vec<_> = items
            .iter()
            .zip(&tokens)
            .map(|(item, token)| {
                let plaid = &plaid;
                s.spawn(move || match token {
                    Ok(t) => sync::fetch(plaid, t, item.cursor.as_deref()),
                    Err(e) => Err(Error::msg(e.to_string())),
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| {
                h.join()
                    .unwrap_or_else(|_| Err(Error::msg("sync thread panicked")))
            })
            .collect()
    });
    drop(tokens);

    let today: String = conn.query_row("SELECT date('now', 'localtime')", [], |r| r.get(0))?;
    let mut failed = 0;
    for (item, result) in items.iter().zip(fetched) {
        let label = item.label();
        let applied =
            result.and_then(|f| db::apply_sync(&mut conn, &item.item_id, &f, &today).map(|()| f));
        match applied {
            Ok(f) => {
                print!(
                    "{label}: {} accounts, +{} ~{} -{} transactions",
                    f.accounts.len(),
                    f.added.len(),
                    f.modified.len(),
                    f.removed.len()
                );
                match f.status.as_deref() {
                    Some(sync::HISTORY_COMPLETE) | None => println!(),
                    Some(s) => println!(" (Plaid is still pulling history: {s}; sync again later)"),
                }
            }
            Err(e) => {
                failed += 1;
                db::set_error(&conn, &item.item_id, Some(&e.to_string()))?;
                println!("{label}: {e}");
                if e.plaid_code().is_some_and(|c| REAUTH_CODES.contains(&c)) {
                    println!("  reconnect with: fin link --update {}", item.item_id);
                }
            }
        }
    }
    Ok(if failed > 0 {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    })
}

fn items(home: &Home) -> Result<ExitCode> {
    let conn = open_readonly(home)?;
    let rows = output::query(
        &conn,
        "SELECT item_id, coalesce(institution_name, '?') AS institution,
                coalesce(synced_at, 'never') AS synced,
                CASE WHEN removed_at IS NOT NULL THEN 'removed'
                     WHEN error IS NOT NULL THEN 'error: ' || error
                     WHEN sync_status IS NOT NULL AND sync_status <> 'HISTORICAL_UPDATE_COMPLETE'
                       THEN 'ok (history still loading)'
                     ELSE 'ok' END AS state
         FROM items ORDER BY removed_at IS NOT NULL, institution_name",
        &[],
    )?;
    output::table(&rows);
    Ok(ExitCode::SUCCESS)
}

fn balances(home: &Home) -> Result<ExitCode> {
    let conn = open_readonly(home)?;
    let rows = output::query(
        &conn,
        "SELECT institution, account, mask, type,
                CASE WHEN current IS NULL THEN NULL ELSE printf('%.2f', current) END AS current,
                CASE WHEN available IS NULL THEN NULL ELSE printf('%.2f', available) END AS available,
                as_of
         FROM v_latest_balances ORDER BY institution, account",
        &[],
    )?;
    output::table(&rows);
    Ok(ExitCode::SUCCESS)
}

fn schema(home: &Home) -> Result<ExitCode> {
    let conn = open_readonly(home)?;
    let rows = output::query(
        &conn,
        "SELECT sql FROM sqlite_schema WHERE sql IS NOT NULL AND name <> 'secrets'
         ORDER BY type DESC, name",
        &[],
    )?;
    for row in rows.rows {
        if let rusqlite::types::Value::Text(s) = &row[0] {
            println!("{};\n", s.trim());
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn sql(home: &Home, query: Option<&str>, json: bool) -> Result<ExitCode> {
    let query = match query {
        Some(q) => q.to_owned(),
        None => {
            let mut s = String::new();
            std::io::stdin().read_to_string(&mut s)?;
            s
        }
    };
    let query = query.trim().trim_end_matches(';');
    if query.is_empty() {
        return usage();
    }
    let conn = open_readonly(home)?;
    let rows = match output::query(&conn, query, &[]) {
        Ok(r) => r,
        Err(Error::Db(rusqlite::Error::SqliteFailure(e, msg)))
            if e.code == rusqlite::ErrorCode::AuthorizationForStatementDenied =>
        {
            return Err(Error::msg(format!(
                "{}: fin sql is read-only and cannot read the secrets table",
                msg.unwrap_or_else(|| "not authorized".into())
            )));
        }
        Err(e) => return Err(e),
    };
    if json {
        output::json(&rows);
    } else {
        output::table(&rows);
    }
    Ok(ExitCode::SUCCESS)
}

fn unlink(home: &Home, item_id: &str) -> Result<ExitCode> {
    let env = home.env;
    let mut conn = open_db(home)?;
    if db::item(&conn, item_id)?.is_none() {
        return Err(Error::msg(format!(
            "unknown item {item_id}; see `fin items`"
        )));
    }
    if let Some(token) = db::secret(&conn, &db::token_name(item_id))? {
        match client(&conn, env)?.item_remove(&token) {
            Err(e) if e.plaid_code() != Some("ITEM_NOT_FOUND") => return Err(e),
            _ => {}
        }
    }
    db::remove_item(&mut conn, item_id)?;
    println!("Unlinked {item_id}; its history stays in the database.");
    Ok(ExitCode::SUCCESS)
}

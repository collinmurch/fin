mod args;
mod config;
mod db;
mod error;
mod keychain;
mod link;
mod notes;
mod output;
mod plaid;
mod rules;
mod session;
mod sync;
mod touchid;
mod transfers;

use std::io::Read;
use std::process::ExitCode;

use rusqlite::Connection;

use config::{Config, Env};
use error::{Error, Result};
use plaid::Plaid;

const USAGE: &str = "\
usage: fin <command>

  init                            make this folder your finance folder: the database and Plaid keys
  link [--update ITEM_ID]         connect an institution in the browser, or repair one
  sandbox-link [--institution ID] create a test item without the browser (sandbox only)
  sync                            pull accounts, balances, and transactions for every item
  items                           list linked institutions
  balances                        latest balance per account
  holdings                        what each investment account holds, as of its last sync
  sql [--json] [QUERY]            run one read-only query (QUERY from stdin if omitted)
  schema                          print the tables and views
  categories                      every category, yours first, with how many transactions have it
                                  and what sets it: a note, a rule, a transfer, or Plaid
  check                           read every page of the database and report any damage
  unlink ITEM_ID                  remove an item at Plaid; its history stays
  unlock                          ask for Touch ID now, so commands that can't show it can run
  lock                            end the session before its time is up

Every transaction has a category in v_transactions: its note's, else a rule's, else
`transfer` for money between your own accounts, else Plaid's; category_from says which.
{rules}

A note says what one transaction, or a group of them, was; a transaction is in at most one
note. v_transactions.note_id names it, and v_notes has its text and net once.
{notes}

~/.config/fin/config.toml says where your finance folder is (`home`), which Plaid
environment to use (`env`, production or sandbox), and how long one Touch ID keeps fin
unlocked (`session`, such as \"1h\"; \"0\" asks every time). `fin init` writes it.";

/// Errors that `fin link --update` fixes. Update mode also asks for consent to Investments,
/// which an item linked before fin used it lacks.
const REAUTH_CODES: &[&str] = &[
    "ITEM_LOGIN_REQUIRED",
    "PENDING_EXPIRATION",
    "PENDING_DISCONNECT",
    "ADDITIONAL_CONSENT_REQUIRED",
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

fn help() -> String {
    USAGE
        .replace("{rules}", rules::USAGE)
        .replace("{notes}", notes::USAGE)
}

fn usage() -> Result<ExitCode> {
    eprintln!("{}", help());
    Ok(ExitCode::from(2))
}

fn run(args: Vec<String>) -> Result<ExitCode> {
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let cfg = Config::load;

    match args.as_slice() {
        ["init"] => init(&Config::load_or_create()?),
        ["help" | "-h" | "--help"] => {
            println!("{}", help());
            Ok(ExitCode::SUCCESS)
        }
        ["link"] => link(&cfg()?, None),
        ["link", "--update", id] => link(&cfg()?, Some(id)),
        ["sandbox-link"] => sandbox_link(&cfg()?, SANDBOX_INSTITUTION),
        ["sandbox-link", "--institution", id] => sandbox_link(&cfg()?, id),
        ["sync"] => sync(&cfg()?),
        ["items"] => items(&cfg()?),
        ["balances"] => balances(&cfg()?),
        ["holdings"] => holdings(&cfg()?),
        ["schema"] => schema(&cfg()?),
        ["check"] => check(&cfg()?),
        ["sql", rest @ ..] => {
            let json = rest.contains(&"--json");
            match rest.iter().filter(|a| **a != "--json").collect::<Vec<_>>()[..] {
                [] => sql(&cfg()?, None, json),
                [q] => sql(&cfg()?, Some(q), json),
                _ => usage(),
            }
        }
        ["unlink", id] => unlink(&cfg()?, id),
        ["notes", rest @ ..] => notes::list(&open_readonly(&cfg()?)?, rest),
        ["note", "show", id] => notes::show(&open_readonly(&cfg()?)?, id),
        ["note", rest @ ..] => notes::write(&mut open_db(&cfg()?)?, rest),
        ["rules"] => rules::list(&mut open_readonly(&cfg()?)?),
        ["categories"] => categories(&cfg()?),
        ["rule", rest @ ..] => rules::write(&mut open_db(&cfg()?)?, rest),
        ["unlock"] => session::unlock_command(&cfg()?).map(|()| ExitCode::SUCCESS),
        ["lock"] => session::lock_command(&cfg()?).map(|()| ExitCode::SUCCESS),
        ["session", seconds, socket] => {
            session::serve(seconds, socket.as_ref()).map(|()| ExitCode::SUCCESS)
        }
        _ => usage(),
    }
}

fn existing_db(cfg: &Config) -> Result<std::path::PathBuf> {
    let path = cfg.db_path();
    if !path.exists() {
        return Err(Error::msg(format!(
            "no {} database in {} yet; run `fin init`",
            cfg.env,
            cfg.home.display()
        )));
    }
    Ok(path)
}

fn open_db(cfg: &Config) -> Result<Connection> {
    let path = existing_db(cfg)?;
    db::open(&path, &session::key(cfg)?)
}

fn open_readonly(cfg: &Config) -> Result<Connection> {
    let path = existing_db(cfg)?;
    db::open_readonly(&path, &session::key(cfg)?)
}

fn check(cfg: &Config) -> Result<ExitCode> {
    let path = existing_db(cfg)?;
    let found = db::check(&path, &session::key(cfg)?)?;
    if found.is_empty() {
        println!("{} is sound.", path.display());
        return Ok(ExitCode::SUCCESS);
    }
    for problem in &found {
        println!("{problem}");
    }
    println!(
        "{} has {} problem(s). Restore it from git or a .bak copy beside it.",
        path.display(),
        found.len()
    );
    Ok(ExitCode::FAILURE)
}

fn client(conn: &Connection, env: Env) -> Result<Plaid> {
    match (db::secret(conn, CLIENT_ID)?, db::secret(conn, SECRET)?) {
        (Some(id), Some(secret)) => Ok(Plaid::new(env, id, secret)),
        _ => Err(Error::msg(format!(
            "no Plaid keys stored for {env}; run `fin init`"
        ))),
    }
}

fn access_token(conn: &Connection, item_id: &str) -> Result<String> {
    db::access_token(conn, item_id)?
        .ok_or_else(|| Error::msg(format!("no access token stored for item {item_id}")))
}

fn init(cfg: &Config) -> Result<ExitCode> {
    let env = cfg.env;
    let path = cfg.db_path();
    let (key, stored) = match (keychain::load(env)?, path.exists()) {
        (Some(key), _) => (key, true),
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
            (key, false)
        }
    };
    let created = !path.exists();
    let conn = db::open(&path, &key)?;
    if created {
        println!("Created {}.", path.display());
    }
    if stored {
        keychain::reclaim(env, &key)?;
    }

    if db::secret(&conn, SECRET)?.is_some() {
        let answer = prompt(
            &format!("Plaid {env} keys are already stored. Replace them? [y/N] "),
            false,
        )?;
        if !answer.eq_ignore_ascii_case("y") {
            return Ok(ExitCode::SUCCESS);
        }
    } else {
        println!("Paste your Plaid keys from https://dashboard.plaid.com/developers/keys");
    }
    let id = prompt("Client ID: ", false)?;
    let secret = prompt(&format!("{} secret: ", capitalize(env.name())), true)?;
    if id.is_empty() || secret.is_empty() {
        return Err(Error::msg("both keys are needed; nothing was stored"));
    }
    db::set_secret(&conn, CLIENT_ID, &id)?;
    db::set_secret(&conn, SECRET, &secret)?;
    println!("Stored the Plaid keys in the encrypted database. Next: `fin link`.");
    Ok(ExitCode::SUCCESS)
}

fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    c.next()
        .map(|f| f.to_uppercase().chain(c).collect())
        .unwrap_or_default()
}

/// Reads one line from stdin. With `hidden`, terminal echo is off while typing, via
/// `stty`, so no terminal library is needed.
fn prompt(label: &str, hidden: bool) -> Result<String> {
    use std::io::{IsTerminal, Write};
    use std::process::{Command, Stdio};

    print!("{label}");
    std::io::stdout().flush()?;
    let stty = |arg: &str| {
        Command::new("stty")
            .arg(arg)
            .stdin(Stdio::inherit())
            .status()
            .map(|_| ())
    };
    let hide = hidden && std::io::stdin().is_terminal();
    if hide {
        stty("-echo")?;
    }
    let mut line = String::new();
    let read = std::io::stdin().read_line(&mut line);
    if hide {
        stty("echo")?;
        println!();
    }
    read?;
    Ok(line.trim().to_owned())
}

fn link(cfg: &Config, update: Option<&str>) -> Result<ExitCode> {
    let env = cfg.env;
    let mut conn = open_db(cfg)?;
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

fn sandbox_link(cfg: &Config, institution: &str) -> Result<ExitCode> {
    let env = cfg.env;
    if env != Env::Sandbox {
        return Err(Error::msg(
            "sandbox-link only works in sandbox: set env = \"sandbox\" in the config first",
        ));
    }
    let mut conn = open_db(cfg)?;
    let plaid = client(&conn, env)?;
    let name = plaid.institution_name(institution)?;
    let (token, item_id) = plaid.exchange(&plaid.sandbox_public_token(institution)?)?;
    db::add_item(&mut conn, &item_id, &token, Some(institution), Some(&name))?;
    println!("Linked sandbox {name} as item {item_id}.");
    Ok(ExitCode::SUCCESS)
}

fn sync(cfg: &Config) -> Result<ExitCode> {
    let mut conn = open_db(cfg)?;
    let plaid = client(&conn, cfg.env)?;
    let today: String = conn.query_row("SELECT date('now', 'localtime')", [], |r| r.get(0))?;
    let outcomes = sync::run(&mut conn, &plaid, &today)?;
    if outcomes.is_empty() {
        println!("No linked items; run `fin link`.");
    }
    let mut failed = false;
    let mut rows = Vec::new();
    for (item, outcome) in outcomes {
        let mut notes = Vec::new();
        let reconnect = |e: &Error, notes: &mut Vec<String>| {
            if e.plaid_code().is_some_and(|c| REAUTH_CODES.contains(&c)) {
                notes.push(format!(
                    "reconnect with: fin link --update {}",
                    item.item_id
                ));
            }
        };
        let cells = match outcome {
            sync::Outcome::Synced(f, changes) => {
                if let Some(s) = f.status.as_deref().filter(|s| *s != sync::HISTORY_COMPLETE) {
                    notes.push(format!(
                        "Plaid is still pulling history ({s}); sync again later"
                    ));
                }
                let mut holdings = String::new();
                match &f.investments {
                    Some(Ok(inv)) if inv.loading() => notes
                        .push("investments: Plaid is still loading them; sync again later".into()),
                    Some(Err(e)) => {
                        failed = true;
                        notes.push(format!("investments: {e}"));
                        reconnect(e, &mut notes);
                    }
                    _ => {}
                }
                if let Some(h) = &changes.holdings {
                    holdings = plural(h.positions, "holding");
                    if let Some(n) = h.changed.filter(|n| *n > 0) {
                        holdings.push_str(&format!(", {n} changed"));
                    }
                }
                let counts = [
                    (f.added.len() + changes.new_investments, "new"),
                    (f.modified.len(), "updated"),
                    (f.removed.len(), "removed"),
                ];
                let what: Vec<String> = counts
                    .iter()
                    .filter(|(n, _)| *n > 0)
                    .map(|(n, w)| format!("{n} {w}"))
                    .collect();
                let what = if what.is_empty() {
                    "nothing new".into()
                } else {
                    what.join(", ")
                };
                vec![plural(f.accounts.len(), "account"), what, holdings]
            }
            sync::Outcome::Skipped => vec!["another sync updated it first".into()],
            sync::Outcome::Failed(e) => {
                failed = true;
                notes.push(e.to_string());
                reconnect(&e, &mut notes);
                vec!["failed".into()]
            }
        };
        let mut row = vec![item.label().to_owned()];
        row.extend(cells);
        rows.push((row, notes));
    }
    let lines = output::columns(&rows.iter().map(|(r, _)| r.clone()).collect::<Vec<_>>());
    for (line, (_, notes)) in lines.iter().zip(&rows) {
        println!("{line}");
        for n in notes {
            println!("  {n}");
        }
    }
    Ok(if failed {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    })
}

fn plural(n: usize, noun: &str) -> String {
    format!("{n} {noun}{}", if n == 1 { "" } else { "s" })
}

fn items(cfg: &Config) -> Result<ExitCode> {
    let conn = open_readonly(cfg)?;
    let rows = output::query(
        &conn,
        "SELECT item_id, coalesce(institution_name, '?') AS institution,
                coalesce(synced_at, 'never') AS synced,
                CASE WHEN removed_at IS NOT NULL THEN 'removed'
                     WHEN error IS NOT NULL THEN 'error: ' || error
                     WHEN sync_status IS NOT NULL AND sync_status <> ?1
                       THEN 'ok (history still loading)'
                     ELSE 'ok' END AS state
         FROM items ORDER BY removed_at IS NOT NULL, institution_name",
        &[&sync::HISTORY_COMPLETE],
    )?;
    output::table(&rows);
    Ok(ExitCode::SUCCESS)
}

fn balances(cfg: &Config) -> Result<ExitCode> {
    let conn = open_readonly(cfg)?;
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

fn holdings(cfg: &Config) -> Result<ExitCode> {
    let conn = open_readonly(cfg)?;
    let rows = output::query(
        &conn,
        "SELECT institution, account, ticker, security, quantity,
                CASE WHEN value IS NULL THEN NULL ELSE printf('%.2f', value) END AS value,
                CASE WHEN gain IS NULL THEN NULL ELSE printf('%.2f', gain) END AS gain,
                as_of
         FROM v_holdings ORDER BY institution, account, v_holdings.value DESC",
        &[],
    )?;
    output::table(&rows);
    Ok(ExitCode::SUCCESS)
}

/// Categories from notes and rules count as yours even before any transaction has them.
fn categories(cfg: &Config) -> Result<ExitCode> {
    let conn = open_readonly(cfg)?;
    let rows = output::query(
        &conn,
        "WITH used AS (SELECT category, category_from FROM v_transactions
                       WHERE category IS NOT NULL
                       UNION ALL SELECT category, NULL FROM notes WHERE category IS NOT NULL
                       UNION ALL SELECT category, NULL FROM rules)
         SELECT category, count(category_from) AS txns,
                group_concat(DISTINCT category_from) AS set_by
         FROM used
         GROUP BY category
         ORDER BY max(category_from IS NULL) DESC, txns DESC, category",
        &[],
    )?;
    output::table(&rows);
    Ok(ExitCode::SUCCESS)
}

fn schema(cfg: &Config) -> Result<ExitCode> {
    let conn = open_readonly(cfg)?;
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

fn sql(cfg: &Config, query: Option<&str>, json: bool) -> Result<ExitCode> {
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
    let conn = open_readonly(cfg)?;
    let rows = match output::query(&conn, query, &[]) {
        Ok(r) => r,
        Err(Error::Db(rusqlite::Error::SqliteFailure(e, msg)))
            if e.code == rusqlite::ErrorCode::AuthorizationForStatementDenied =>
        {
            return Err(Error::msg(format!(
                "{}: fin sql only reads, and never the secrets table",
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

fn unlink(cfg: &Config, item_id: &str) -> Result<ExitCode> {
    let env = cfg.env;
    let mut conn = open_db(cfg)?;
    if db::item(&conn, item_id)?.is_none() {
        return Err(Error::msg(format!(
            "unknown item {item_id}; see `fin items`"
        )));
    }
    if let Some(token) = db::access_token(&conn, item_id)? {
        match client(&conn, env)?.item_remove(&token) {
            Err(e) if e.plaid_code() != Some("ITEM_NOT_FOUND") => return Err(e),
            _ => {}
        }
    }
    db::remove_item(&mut conn, item_id)?;
    println!("Unlinked {item_id}; its history stays in the database.");
    Ok(ExitCode::SUCCESS)
}

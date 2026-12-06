# fin

fin is a command-line tool that copies a person's accounts, balances, and transactions from Plaid
into an encrypted SQLite database on their Mac. The README explains it from the user's side;
read it first.

## How it's built, and why

- **The tool and the data are separate.** This repository is public and holds only code. Each
  user's data lives in their own finance folder, found by walking up from the current directory
  to a `fin.toml` (or by `FIN_HOME`). Nothing personal belongs here: no names, amounts, account
  details, or examples drawn from a real person's data. Tests and docs use made-up values.
- **One small binary.** Plain Rust, synchronous, four direct dependencies: rusqlite (bundled
  SQLCipher), security-framework, serde_json, and ureq. No async runtime, no HTTP framework,
  nothing from Homebrew, no services. Adding a dependency needs a reason the standard library
  can't meet.
- **Security is the design, not a layer.** The database is SQLCipher, and on macOS the bundled
  build uses CommonCrypto (a test checks this). Its raw 256-bit key lives in the login Keychain,
  whose access list trusts the `fin` binary. Plaid keys and access tokens live in the database's
  `secrets` table, so one Keychain item protects everything.
- **Reading is safe to hand to an agent.** `fin sql` opens the database read-only and installs a
  SQLite authorizer that allows only reads, refuses the `secrets` table, and refuses `ATTACH`,
  key pragmas, and SQLCipher functions. Every write goes through a named command (`sync`, `link`,
  `unlink`). Keep it that way: new kinds of writes get their own command, never a writable SQL
  path.
- **Sync never leaves a half-applied state.** Each bank login (a Plaid "item") is fetched over the
  network in parallel, and then written in its own transaction. If fetching fails partway, nothing
  for that item is written and its cursor stays where it was. If Plaid reports the data changed
  mid-fetch, fin starts that item over from the saved cursor.
- **Plaid's data is kept whole.** `transactions.raw` stores Plaid's full JSON so new questions can
  be answered without a schema change or a resync. Columns hold what queries use often.

## Where things are

The code is in `src/`, one module per concern: `main.rs` holds the commands, `db.rs` the schema,
writes, and the read-only connection, `sync.rs` the paging logic and most tests, `plaid.rs` the
HTTP client, `link.rs` Plaid's hosted login flow, `keychain.rs` the key, and `config.rs` finding
the finance folder.

Schema changes go through `SCHEMA_VERSION` and the migration in `db.rs`. Users' databases can't
be rebuilt from scratch, because Plaid keeps only about two years of history. A migration must
never drop data.

## Working on it

- Run `cargo test` and `cargo clippy --all-targets` before calling a change done. Tests use
  in-memory and temporary databases and fake Plaid responses. The one test that reaches Plaid is
  `#[ignore]`d; run it with `cargo test -- --include-ignored`.
- Don't run commands against a real finance folder while developing. `init` and `link` write to
  the Keychain and need the user's bank logins, and every command against real data reads the
  Keychain, which prompts after each rebuild.
- Never print or log access tokens, Plaid keys, or the database key, including in errors and test
  output.

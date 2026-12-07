# fin

fin is a command-line tool that copies a person's accounts, balances, and transactions from Plaid
into an encrypted SQLite database on their Mac. The README explains it from the user's side;
read it first.

## How it's built, and why

- **The tool and the data are separate.** This repository is public and holds only code. Each
  user's data lives in their own finance folder, which `~/.config/fin/config.toml` names; that
  file is the one way fin finds it. Nothing personal belongs here: no names, amounts, account
  details, or examples drawn from a real person's data. Tests and docs use made-up values.
- **One way to do each thing.** Simple and easy to use beats flexible: one config file, not flags
  plus variables plus search paths; one `category` column, not several to reconcile. Before
  adding an option, see whether an existing one can carry it.
- **One small binary.** Plain Rust, synchronous. Dependencies: rusqlite (bundled SQLCipher),
  security-framework, serde_json, and ureq; objc2-local-authentication with objc2, block2, and
  objc2-foundation for Touch ID; libc and core-foundation for checking a session's peer. No async
  runtime, no HTTP framework, nothing from Homebrew. Adding a dependency needs a reason the
  standard library can't meet.
- **Security is the design, not a layer.** The database is SQLCipher, and on macOS the bundled
  build uses CommonCrypto (a test checks this). Its raw 256-bit key lives in the login Keychain,
  whose access list trusts the `fin` binary. Plaid keys and access tokens live in the database's
  `secrets` table, so one Keychain item protects everything. The item trusts whichever signed fin
  created it; `fin init` on an existing key recreates it (`keychain::reclaim`, which keeps a
  `.moving` copy until the new item exists) so a newly signed fin can read it without a prompt.
- **One Touch ID per session.** `session::key` is the only way commands get the key: from a
  running session, or else Touch ID, then the Keychain, then a new session. A session is fin
  re-run as `fin session SECONDS SOCKET`, holding the key and listening on
  `~/.config/fin/session.<env>.sock` (mode 0600) until the config's `session` time is up or
  `fin lock`. It hands the key only to a peer, identified by audit token, that meets its own
  designated requirement, so a signed fin trusts other builds with the same certificate and an
  unsigned one trusts only the identical binary. Touch ID here is a check fin makes, not a
  Keychain access control; that would need an Apple-issued entitlement.
- **Reading is safe to hand to an agent.** `fin sql` opens the database read-only and installs a
  SQLite authorizer that allows only reads, refuses the `secrets` table, and refuses `ATTACH`,
  key pragmas, and SQLCipher functions. Every write goes through a named command (`sync`,
  `link`, `unlink`, `note`, `rule`). Rule conditions are SQL too, and run under the same
  authorizer. Keep it that way: new kinds of writes get their own command, never a
  writable SQL path.
- **Sync never leaves a half-applied state.** Each bank login (a Plaid "item") is fetched over the
  network in parallel. Then one transaction writes each item in its own savepoint and rebuilds
  the derived tables once (`sync::run`). If fetching or writing an item fails, nothing for that
  item is written and its cursor stays where it was. An item is written only if its cursor is
  still the one the fetch started from, so overlapping syncs can't move it backwards. If Plaid
  reports the data changed mid-fetch, fin starts that item over from the saved cursor.
- **Every write is one transaction.** `db::atomically` begins `IMMEDIATE`, or opens a savepoint
  when a transaction is already open; use it for every write. Every connection waits up to ten
  seconds for another fin's write rather than failing.
- **Notes and rules are the things fin can't fetch again.** A note is text with an optional category
  and dates, attached to any number of transactions. Plaid changes transaction ids (a pending
  transaction posts under a new id) and sometimes removes transactions, so links have no foreign
  key. Sync moves links from pending to posted, a removed transaction leaves its link in place
  (shown as missing), and each link keeps `seen_as`, a description to find it again by.
- **Derived data is rebuilt, never edited.** The `derived` table says where each
  transaction's category comes from, as ids, never copies: the newest note with a category, the
  oldest matching rule, and the other side of a transfer. `db::rebuild_derived` recomputes it at
  the end of every sync, note or rule change, and schema upgrade, inside the same transaction.
  Rules go last, and every condition runs before any match is written, so rules see notes and
  transfers but never each other's categories. `v_transactions.category` layers them: a note's
  category, then a rule's, then `transfer`, then Plaid's. `transfers.rs` pairs money leaving one account with the same
  amount arriving in another, looking amounts up through the indexed `transactions.cents`. Its
  rules (Plaid categories, a five-day window, one bank before two, app payments only with app
  deposits) came from checking real data for false pairs; test any change to them the same way,
  and add a test for each case it handles.
- **Plaid's data is kept whole.** `transactions.raw` stores Plaid's full JSON so new questions can
  be answered without a schema change or a resync. Columns hold what queries use often.

## Where things are

The code is in `src/`, one module per concern: `main.rs` holds the commands, `db.rs` opening
the database, migrations, the read-only authorizer, items, and secrets, `sync.rs` fetching and
writing a sync, `notes.rs` the note commands, `rules.rs` the rules, `args.rs` their flags,
`transfers.rs` the transfer matching, `plaid.rs` the HTTP client, `link.rs` Plaid's hosted login
flow, `keychain.rs` the key, `touchid.rs` and `session.rs` getting it, and `config.rs` the
config.

Schema changes are new files in `src/migrations/`, listed in `MIGRATIONS` in `db.rs`. They run
the next time fin opens the database, all in one transaction with the derived-table rebuild,
after fin checks every page for damage, as `fin check` does, and copies the file to
`<file>.v<old version>.bak`. Never edit a released migration, and never drop data in one:
users' databases can't be rebuilt, because Plaid keeps only about two years of history and
notes exist nowhere else.

## Working on it

- Run `cargo test` and `cargo clippy --all-targets` before calling a change done. Tests use
  in-memory and temporary databases and fake Plaid responses. The one test that reaches Plaid is
  `#[ignore]`d; run it with `cargo test -- --include-ignored`.
- Don't run commands against a real finance folder while developing. `init` and `link` write to
  the Keychain and need the user's bank logins, and every command against real data asks for
  Touch ID. A session started by one build refuses an unsigned rebuild, which then asks again.
- Never print or log access tokens, Plaid keys, or the database key, including in errors and test
  output.

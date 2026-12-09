# fin

fin copies accounts, balances, transactions, and investment holdings from Plaid into an encrypted
SQLite database on a Mac. The README explains it from the user's side; read it first. This file
covers what the code doesn't show on its own: the rules fin keeps, and why.

## Rules

- **Nothing personal goes in this repo.** It's public. Each user's data lives in their own
  finance folder, which `~/.config/fin/config.toml` names. Tests and docs use made-up names and
  amounts.
- **Never lose what can't be fetched again.** Plaid keeps only about two years of history, and
  notes and rules exist only in the database. Change the schema by adding a file to
  `src/migrations/`; never edit one that's been released, and never drop data in one.
- **Every write is a named command, in one transaction.** `fin sql` and rule conditions only
  read, and can't see the `secrets` table. A new kind of write gets its own command, never a
  writable SQL path. Wrap every write in `db::atomically`.
- **Derived data is rebuilt, never edited.** The `derived` table records what fin works out:
  the rule that matched each transaction, and the other side of each transfer.
  `db::rebuild_derived` recomputes it in the same transaction as any change to transactions or
  rules. Notes are the user's own, so `v_transactions` reads them directly.
- **Rules only see `v_rule_input`.** Conditions are saved SQL, so that view is a contract: add
  columns, never rename or remove one. It has no category, so rules never depend on each other.
  A condition that fails during a rebuild is skipped with a warning, so one bad rule can't stop
  a sync or an upgrade; `rule add` and `rule edit` refuse one that fails.
- **Keep it small.** One way to do each thing, one config file, plain synchronous Rust. Add a
  dependency only when the standard library can't do the job, and before adding an option, see
  whether an existing one can carry it.
- **Secrets never leave.** Never print or log access tokens, Plaid keys, or the database key,
  including in errors and tests.

## Things that aren't obvious from the code

- **One Keychain item protects everything.** It holds the database key; Plaid keys and access
  tokens live inside the encrypted database. The item trusts the signed fin that created it, so
  a fin signed with a different certificate gets a password prompt until `fin init` remakes it.
- **A Touch ID session gives the key only to the fin that started it.** After Touch ID, a
  background `fin session` holds the key on a socket until its time is up. It answers only a
  process run from its own file and signed the same way: the same certificate, or, if fin is
  unsigned, the identical binary. A development build, even one signed with the same certificate,
  gets nothing, so code an agent builds can't pull the key without the user's Touch ID.
- **Sync fetches in parallel, then writes all at once.** Each bank is written in its own
  savepoint, and only if its cursor hasn't moved since the fetch began, so a failed bank or an
  overlapping sync changes nothing for that bank.
- **Transaction ids change.** A pending transaction posts under a new id, and Plaid sometimes
  removes transactions, so note links have no foreign key. Sync moves links to the posted id,
  and each link keeps `seen_as` so a lost one can be found again.
- **Transfer matching was tuned on real data.** Its rules (a five-day window, one bank before
  two, app payments only with app deposits, and only cash deposits and withdrawals on a
  brokerage's side) each prevent false pairs seen in practice. Check any change the same way,
  and add a test for each case.
- **A transaction is in at most one note.** That keeps a note's category and net unambiguous.
- **Investments ride along with a bank's sync, but can't fail it.** Sync asks for them only
  when a bank has an investment account, and saves an Investments error on the bank without
  undoing its transactions. Holdings are kept per day, and `items.holdings_as_of` marks the
  newest complete report: `v_holdings` shows only that day's rows, so a sold position drops out,
  and a failed fetch leaves the last report showing.
- **`transactions.raw` keeps Plaid's full JSON,** so new questions don't need a schema change or
  a resync. A field Plaid sends only when asked, like `original_description`, is the exception:
  its migration clears each item's cursor, so the next sync pulls the history again from the
  start, and sync drops any pending transaction a pull from the start no longer lists.

## Working on it

- Run `cargo test` and `cargo clippy --all-targets` before calling a change done. The one test
  that reaches Plaid is ignored by default; `cargo test -- --include-ignored` runs it.
- Don't run a development build against a real finance folder. It would upgrade the schema
  before the migration is released, and a released migration can't change. `init` changes the
  Keychain, and `link` needs real bank logins, so only the user runs those.
- To try a change on real data, use a copy. Copy `data/production.db` into an empty folder's
  `data/`, and point `home` in `~/.config/fin/config.toml` at that folder for the test. Sign the
  build with the installed fin's certificate (`codesign -dvv ~/.cargo/bin/fin` names it) so the
  Keychain trusts it. Then the user runs `target/release/fin`, since it asks for Touch ID, and
  puts `home` back afterward. Its session replaces the installed fin's, so `fin unlock` again
  after. The copy has its own sync cursors, so the real database misses nothing. Don't override
  `HOME` instead: macOS finds the login Keychain through it, so fin finds no key.

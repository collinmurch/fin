# fin

fin copies accounts, balances, and transactions from Plaid into an encrypted SQLite database on a
Mac. The README explains it from the user's side; read it first. This file covers what the code
doesn't show on its own: the rules fin keeps, and why.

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
- **Derived data is rebuilt, never edited.** The `derived` table records where each
  transaction's category comes from: a note, a rule, or the other side of a transfer.
  `db::rebuild_derived` recomputes it in the same transaction as any change to transactions,
  notes, or rules.
- **Keep it small.** One way to do each thing, one config file, plain synchronous Rust. Add a
  dependency only when the standard library can't do the job, and before adding an option, see
  whether an existing one can carry it.
- **Secrets never leave.** Never print or log access tokens, Plaid keys, or the database key,
  including in errors and tests.

## Things that aren't obvious from the code

- **One Keychain item protects everything.** It holds the database key; Plaid keys and access
  tokens live inside the encrypted database. The item trusts the signed fin that created it, so
  a fin signed with a different certificate gets a password prompt until `fin init` remakes it.
- **A Touch ID session gives the key only to a matching fin.** After Touch ID, a background
  `fin session` holds the key on a socket until its time is up. It answers only a process signed
  with the same certificate, or, if fin is unsigned, the identical binary. That's why an unsigned
  rebuild asks for Touch ID again.
- **Sync fetches in parallel, then writes all at once.** Each bank is written in its own
  savepoint, and only if its cursor hasn't moved since the fetch began, so a failed bank or an
  overlapping sync changes nothing for that bank.
- **Transaction ids change.** A pending transaction posts under a new id, and Plaid sometimes
  removes transactions, so note links have no foreign key. Sync moves links to the posted id,
  and each link keeps `seen_as` so a lost one can be found again.
- **Transfer matching was tuned on real data.** Its rules (a five-day window, one bank before
  two, app payments only with app deposits) each prevent false pairs seen in practice. Check any
  change the same way, and add a test for each case.
- **`transactions.raw` keeps Plaid's full JSON,** so new questions don't need a schema change or
  a resync.

## Working on it

- Run `cargo test` and `cargo clippy --all-targets` before calling a change done. The one test
  that reaches Plaid is ignored by default; `cargo test -- --include-ignored` runs it.
- Don't run fin against a real finance folder while developing. Every command there asks for
  Touch ID, and `init` and `link` change the Keychain and need real bank logins.

# fin

fin copies your bank, card, and investment accounts from [Plaid](https://plaid.com) into an
encrypted database on your Mac, so you can ask questions of your money with SQL, or have an AI
agent do it for you.

```
fin sync        # pull the latest transactions and balances
fin balances    # what every account holds right now
fin sql "select date, name, flow from v_transactions where date >= '2026-11-01'"
```

It's a single program with no services to run. Your data stays on your machine, encrypted, and
the only network traffic is between fin and Plaid. It runs on macOS only, because it keeps its
encryption key in the macOS Keychain.

## How it's organized

fin keeps everything in one folder of your choosing, which we'll call your finance folder. It's
marked by a small `fin.toml` file, the way a git repository is marked by `.git`. Run fin from
anywhere inside that folder and it finds its database:

```
finance/
├── fin.toml               # marks the folder; says which Plaid environment to use
└── data/production.db     # your accounts and transactions, encrypted
```

The folder is yours. A good habit is to make it a private git repository and keep your own notes
about your money next to the data. The database is encrypted, so it's safe to commit too; see
[Backing up](#backing-up).

## Setup

You need a Plaid account with Production access and the Rust toolchain.

1. **Get Plaid access.** Sign up at [dashboard.plaid.com](https://dashboard.plaid.com) and request
   Production access for the Transactions product. Banks that make you log in on their own website
   (Chase, Bank of America, Wells Fargo, Schwab, and others) also need the forms in the dashboard's
   compliance center: app display info, company info, the service agreement, and the security
   questionnaire. Most banks are turned on within hours of finishing them.

2. **Install Rust** from [rustup.rs](https://rustup.rs) if `cargo` isn't already on your PATH.

3. **Install fin.** From a clone of this repository:

   ```
   cargo install --locked --path .
   ```

   This puts `fin` in `~/.cargo/bin`, which rustup already added to your PATH. Run the same
   command again to update.

4. **Make your finance folder** and put your Plaid keys in a file named `.env` inside it. The keys
   are on the dashboard's [Keys page](https://dashboard.plaid.com/developers/keys).

   ```
   PLAID_CLIENT_ID=...
   PLAID_SECRET=...
   ```

5. **Run `fin init`** in that folder. It creates `fin.toml` and the encrypted database, puts the
   database's key in your login Keychain, and moves your Plaid keys into the database. You can
   delete `.env` afterwards.

6. **Link each bank with `fin link`.** It opens Plaid in your browser. Pick the bank, log in, and
   select every account you want. Do this once per bank login, not once per account.

7. **Run `fin sync`.** Plaid can take a while to gather two years of history for a newly linked
   bank. If sync says history is still loading, run it again later.

## Day to day

| Command | What it does |
|---|---|
| `fin sync` | Pull new and changed transactions, and today's balances, from every bank |
| `fin balances` | The latest balance of every account |
| `fin items` | Your linked banks, when each last synced, and any errors |
| `fin sql "..."` | Run a read-only query; add `--json` for full values, or pipe the query in |
| `fin schema` | Show the tables and views |
| `fin link --update <item_id>` | Log in to a bank again when `fin sync` says it needs it |
| `fin unlink <item_id>` | Disconnect a bank and stop paying for it; its history stays |

Plaid bills per linked bank per month, so unlink banks you no longer use. Linking the same bank
twice costs twice.

## Reading the data

| Table or view | What's in it |
|---|---|
| `items` | One row per linked bank login, with its sync state and any error |
| `accounts` | Each account: name, last four digits, type, and subtype |
| `balances` | One balance per account per day you synced |
| `transactions` | Every transaction; `raw` holds Plaid's full record as JSON |
| `v_transactions` | Transactions with the bank, account, and payee filled in, and `flow` |
| `v_latest_balances` | The newest balance of every account |

A few things trip people up:

- **Signs.** In `transactions.amount`, positive means money left the account, which is Plaid's
  convention. `v_transactions.flow` flips it so money coming in is positive.
- **Cards and loans.** Their balance is what you owe, as a positive number.
- **Investments.** You get balances for brokerage and retirement accounts, but not holdings or
  trades.
- **Pending transactions** are later replaced by their posted versions. Leave them out of
  historical totals.
- **Plaid's categories are guesses.** They're usually right for shops and restaurants and often
  wrong for money moving between people and accounts. A transfer from checking to savings shows
  up twice, once out and once in. A check that pays your rent comes through as a transfer. A
  friend paying you back comes through as income.

## Backing up

Everything fin knows is in `data/production.db`, so backing up the finance folder backs up fin.
The file is useless without its key, which lives only in your login Keychain. If you keep a copy
of the database anywhere else, keep a copy of the key too, or that backup can never be opened.
To print the key and save it in your password manager:

```
security find-generic-password -s finance -a db.production -w
```

Plaid only goes back about two years. Once you've used fin for longer than that, your database is
the only copy of your older history, so it's worth backing up.

## Security

- **Encryption.** The database is a [SQLCipher](https://www.zetetic.net/sqlcipher/) file,
  encrypted with AES-256 under a random 256-bit key.
- **The key** lives in your login Keychain. Only the `fin` program can read it without asking.
  Anything else, including the `security` command above, needs your password. After you install a
  new version of fin, macOS asks once more; choose Always Allow.
- **Plaid credentials.** Your Plaid keys and each bank's access token are stored inside the
  encrypted database. `fin sql` opens the database read-only and refuses to read them, so it's
  safe to hand to an AI agent.

## Trying it without a real bank

Plaid's sandbox has fake banks. Add your sandbox secret to `.env` as `PLAID_SECRET_SANDBOX`, then
put `--env sandbox` before any command. Sandbox has its own database, `data/sandbox.db`.

```
fin --env sandbox init
fin --env sandbox sandbox-link
fin --env sandbox sync
```

`fin --env sandbox link` also works; log in with `user_good` and `pass_good`.

## Development

`cargo test` runs the tests, which use temporary databases and never touch the network.
`cargo test -- --include-ignored` also checks that fin can reach Plaid's sandbox.

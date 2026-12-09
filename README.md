# fin

fin copies your bank, card, and investment accounts from [Plaid](https://plaid.com) into an
encrypted database on your Mac. Then you, or an AI agent, can ask it questions with SQL.

```
fin sync
fin balances
fin sql "select date, payee, flow, category from v_transactions where date >= '2026-11-01'"
```

Your data stays on your Mac, and the only thing fin talks to is Plaid. It needs macOS, because it
keeps its key in the Keychain.

## Setup

1. **Get Plaid access.** Sign up at [dashboard.plaid.com](https://dashboard.plaid.com) and ask for
   Production access to Transactions, and to Investments if you want holdings. Some banks, such
   as Chase, Bank of America, and Schwab, also need the forms in the dashboard's compliance
   center.
2. **Install fin** with [Rust](https://rustup.rs), then sign it:
   ```
   cargo install --locked --git https://github.com/collinmurch/fin
   codesign --force --options runtime --sign "Apple Development" ~/.cargo/bin/fin
   ```
   Signing is how macOS knows a new build is still fin, so the Keychain doesn't ask for your
   password after every update. `--sign` takes part of the name of any code-signing certificate
   you have; `security find-identity -p codesigning` lists them. Xcode gives you an
   "Apple Development" one. If you have none, make one: in Keychain Access, choose Certificate
   Assistant > Create a Certificate, name it `fin`, and pick Self-Signed Root and Code Signing.
3. **Make a folder for your finances and run `fin init` in it.** It asks for your Plaid keys, sets
   up the encrypted database, and saves the folder in `~/.config/fin/config.toml`.
4. **Link each bank with `fin link`.** It opens your browser to log in. Run it once per bank login.
5. **Run `fin sync`.** A new bank can take a while to load two years of history; if sync says so,
   run it again later.

After that, fin works from any folder. To move your finances, move the folder and change `home`
in the config.

### Updating

Run both commands from step 2 again, signing with the same certificate. If fin asks for your
password after Touch ID, the new build isn't signed like the old one: sign it, or, if you've
switched certificates, run `fin init` once to hand the Keychain item to the new one. Answer no
when it offers to replace your Plaid keys.

## Commands

| Command | What it does |
|---|---|
| `fin sync` | Get new transactions and today's balances |
| `fin balances` | Show what each account holds |
| `fin holdings` | Show the funds and stocks in each investment account |
| `fin items` | Show your linked banks and any problems |
| `fin sql "..."` | Run a read-only query (`--json` for full values) |
| `fin schema` | Show the tables and views |
| `fin rules` / `fin notes` | Show your rules and notes (see below) |
| `fin categories` | Show every category, yours first, and how many transactions have each |
| `fin check` | Read the whole database and report any damage |
| `fin link --update <item_id>` | Log back in to a bank when sync asks you to |
| `fin unlink <item_id>` | Disconnect a bank; its history stays |
| `fin unlock` / `fin lock` | Start or end a Touch ID session (see below) |
| `fin help` | List every command |

Plaid charges per linked bank per month, so unlink banks you stop using.

## Touch ID

fin asks for Touch ID (or your Mac's password) before it opens the database, then stays unlocked
for an hour, so later commands don't ask. Set `session` in the config to change that: `"8h"`, or
`"0"` to ask every time. `fin lock` ends it early.

### Using fin from an AI agent's sandbox

A sandbox can't show Touch ID, so run `fin unlock` in a terminal first; the agent's fin then uses
that session. The session gives the key only to the fin that started it: the same file, signed
the same way. A build anywhere else, even one signed with your certificate, asks for Touch ID
itself. fin never prints the key.

The sandbox has to allow fin's socket. For Claude Code, add this to `.claude/settings.json` in
your finance folder (or `~/.claude/settings.json`), with your own home folder in the path:

```json
{
  "sandbox": {
    "network": {
      "allowUnixSockets": ["/Users/you/.config/fin/session.production.sock"]
    }
  }
}
```

## Reading the data

Start with `v_transactions` and `v_latest_balances`. Watch for these:

- `flow` is positive for money in and negative for money out.
- A card's balance is what you owe.
- Pending transactions get replaced when they post, so leave them out of totals.
- Money moved between your own accounts shows up twice, once leaving and once arriving. fin pairs
  the two sides: their category is `transfer`, `transfer_account` names the other account, and
  `v_transfers` lists every pair. Leave both sides out of income and spending. Money sent to a
  brokerage pairs with the deposit there, in `v_investment_transactions`. The pairing is a best
  guess from amounts, dates, and Plaid's categories, and a payment to a card fin can't see has
  no pair.
- `month` is the month of the purchase (`authorized_date`, else `date`), and `description` is
  the bank's own text for the transaction, before Plaid tidies it into `payee`.
- Plaid's categories are guesses, and often wrong when money moves between people: a friend
  paying you back looks like income. Rules and notes fix that.

### Investments

For a brokerage, retirement, or other investment account, `v_transactions` has nothing; fin
asks Plaid's Investments product instead. `v_holdings` shows what each account held at its last
sync, with `value`, `cost_basis`, and `gain` for the whole position, and `holdings` keeps a copy
from every day you synced. `v_investment_transactions` lists buys, sells, dividends, interest,
and fees for up to two years back, with `flow` positive when cash comes into the account, and
`transfer_account` set when the cash came from or went to one of your banks. Plaid
reports a reversal as a new row of type `cancel` rather than removing the old one.

A bank linked before fin used Investments has to agree to share it: when sync says so, run the
`fin link --update` it prints. Plaid bills Investments separately for each linked bank that uses
it, and fin uses it only for banks with investment accounts.

## Categories and rules

Each transaction's `category` comes from the first of these that applies: its note, a rule, a
transfer between your own accounts, or Plaid's guess. `category_from` says which, and
`fin categories` lists every category in use.

A rule categorizes every transaction that matches a condition, including future ones. The
condition is SQL over the columns of `v_rule_input`: `payee`, `name`, `merchant_name`,
`description`, `flow`, `date`, `month`, `account`, `institution`, `plaid_category`, and
`transfer_id`, among others. It has no `category`, so no rule depends on another, and its
columns never change, so a rule keeps working across updates.

```
fin rule add rent \
  "(payee like 'Check #%' and flow = -2400) or (payee like '%Zelle%Sam%' and flow = 1200)" \
  --note "Rent; the Zelle is Sam's half"
```

Try a condition first with `fin sql "select * from v_rule_input where <condition>"`. If two rules
match the same transaction, the older one wins; `fin rules` shows how many of each rule's matches
an older rule or a note takes instead. A condition that stops working (or runs longer than two
seconds) is skipped with a warning until you fix it, so it can't stop a sync.

## Notes

Plaid knows what happened, but not why. Notes are where you write the why:

```
fin note add --category trip "Ski weekend; my brother paid me back for the cabin" <id> <id> <id>
fin notes
fin note show 1
```

A note on one transaction explains it. A note on several groups them, such as a trip or a split
bill, and `fin notes` shows their net. A transaction belongs to at most one note, and a note's
category outranks any rule. In `v_transactions`, `note_id` names a transaction's note; the text
is in `v_notes`, once per note. `fin help` lists the rest of the note commands.

## Security and backups

Everything, including your notes, is in `data/production.db` inside your folder, encrypted with
a key kept in your Keychain. Only fin can read the key without asking for your password. Your
Plaid keys and bank logins are stored inside the encrypted database, and `fin sql` can't read
them.

Back up the folder to keep your history; Plaid only keeps about two years. When an update
changes the database's format, fin first checks it for damage and saves a copy beside it, such
as `data/production.db.v4.bak`; delete the copy once the update works. A backup is useless
without the key, so save the key in your password manager too:

```
security find-generic-password -s finance -a db.production -w
```

## Trying it out

Set `env = "sandbox"` in the config and run `fin init` to use Plaid's test banks, with their own
database and keys. Log in with `user_good` and `pass_good`. Set it back to `"production"` when
you're done.

## Development

`cargo test` runs the tests. `cargo test -- --include-ignored` also checks the connection to
Plaid.

use std::collections::HashSet;

use rusqlite::Connection;

use crate::error::Result;

/// Days a transfer may take to land in the other account.
const WINDOW_DAYS: i64 = 5;

/// Pairs money leaving one of the user's accounts with the same amount arriving in another, and
/// records each pair in `derived`, once from each side. Both sides must be posted and categorized by
/// Plaid as a transfer or a loan payment, which keeps out coincidences such as a fare and a fee
/// refund of the same amount. Money Plaid says went out through an app (Venmo and the like) is
/// usually a payment to someone, funded from the bank; it pairs only with money that Plaid says
/// came in from an app, as when the app's balance is cashed out. A brokerage's side is an
/// investment transaction that moves cash in or out of the account, such as a deposit or an IRA
/// contribution. Each transaction joins at most one pair. Pairs within one bank come first, since
/// those land at once, and then the closest dates, so a run of identical amounts pairs off in
/// order.
pub fn rebuild(conn: &Connection) -> Result<()> {
    let mut candidates = conn.prepare(CANDIDATES)?;
    let rows = candidates.query_map([WINDOW_DAYS], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
    })?;

    let mut insert = conn.prepare(
        "INSERT INTO derived (transaction_id, transfer_id) VALUES (?1, ?2), (?2, ?1)
         ON CONFLICT (transaction_id) DO UPDATE SET transfer_id = excluded.transfer_id",
    )?;
    let mut used = HashSet::new();
    for row in rows {
        let (out_id, in_id) = row?;
        if used.contains(&out_id) || used.contains(&in_id) {
            continue;
        }
        insert.execute([&out_id, &in_id])?;
        used.insert(out_id);
        used.insert(in_id);
    }
    Ok(())
}

/// Every possible pair, best first: bank to bank, bank to brokerage, and brokerage to bank. Each
/// looks up the opposite amount by index (`transactions_cents`, `investment_transactions_cents`);
/// without one it would compare every pair of transactions.
const CANDIDATES: &str = "
    SELECT o.transaction_id AS out_id, i.transaction_id AS in_id,
           abs(julianday(i.date) - julianday(o.date)) AS days,
           oa.item_id <> ia.item_id AS between_banks, o.date AS sent
    FROM transactions o
    JOIN transactions i
      ON i.cents = -o.cents
     AND i.account_id <> o.account_id
     AND abs(julianday(i.date) - julianday(o.date)) <= ?1
    JOIN accounts oa ON oa.account_id = o.account_id
    JOIN accounts ia ON ia.account_id = i.account_id
    WHERE o.amount > 0 AND NOT o.pending AND NOT i.pending
      AND o.plaid_category IN ('TRANSFER_OUT', 'LOAN_PAYMENTS')
      AND i.plaid_category IN ('TRANSFER_IN', 'LOAN_PAYMENTS')
      AND (o.plaid_detailed IS NOT 'TRANSFER_OUT_TRANSFER_OUT_FROM_APPS'
           OR i.plaid_detailed IS 'TRANSFER_IN_TRANSFER_IN_FROM_APPS')
    UNION ALL
    SELECT o.transaction_id, i.investment_transaction_id,
           abs(julianday(i.date) - julianday(o.date)),
           oa.item_id <> ia.item_id, o.date
    FROM transactions o
    JOIN investment_transactions i
      ON i.cents = -o.cents
     AND abs(julianday(i.date) - julianday(o.date)) <= ?1
    JOIN accounts oa ON oa.account_id = o.account_id
    JOIN accounts ia ON ia.account_id = i.account_id
    WHERE o.amount > 0 AND NOT o.pending
      AND o.plaid_category = 'TRANSFER_OUT'
      AND o.plaid_detailed IS NOT 'TRANSFER_OUT_TRANSFER_OUT_FROM_APPS'
      AND i.type IN ('cash', 'transfer')
      AND i.subtype IN ('deposit', 'contribution', 'transfer')
    UNION ALL
    SELECT o.investment_transaction_id, i.transaction_id,
           abs(julianday(i.date) - julianday(o.date)),
           oa.item_id <> ia.item_id, o.date
    FROM investment_transactions o
    JOIN transactions i
      ON i.cents = -o.cents
     AND abs(julianday(i.date) - julianday(o.date)) <= ?1
    JOIN accounts oa ON oa.account_id = o.account_id
    JOIN accounts ia ON ia.account_id = i.account_id
    WHERE o.amount > 0 AND NOT i.pending
      AND i.plaid_category = 'TRANSFER_IN'
      AND o.type IN ('cash', 'transfer')
      AND o.subtype IN ('withdrawal', 'distribution', 'transfer')
    ORDER BY between_banks, days, sent, out_id, in_id";

#[cfg(test)]
mod tests {
    use crate::db;
    use crate::sync::{self, Fetched};
    use rusqlite::Connection;
    use serde_json::{Value, json};

    fn txn(id: &str, account: &str, date: &str, amount: f64, category: &str) -> Value {
        let (primary, detailed) = category.split_once(':').unwrap_or((category, ""));
        json!({
            "transaction_id": id, "account_id": account, "date": date, "name": id,
            "amount": amount, "pending": id.starts_with("pend"),
            "personal_finance_category": {"primary": primary, "detailed": detailed},
        })
    }

    /// Checking, savings, and a card at one bank; a wallet app as a second item.
    fn setup(added: Vec<Value>) -> Connection {
        let mut conn = db::open_memory().unwrap();
        for (item, accounts) in [
            ("bank", &["checking", "savings", "card"][..]),
            ("app", &["wallet"]),
        ] {
            db::add_item(&mut conn, item, "tok", None, Some(item)).unwrap();
            let f = Fetched {
                accounts: accounts
                    .iter()
                    .map(|a| json!({"account_id": a, "name": a, "balances": {}}))
                    .collect(),
                added: added
                    .iter()
                    .filter(|t| accounts.contains(&t["account_id"].as_str().unwrap()))
                    .cloned()
                    .collect(),
                cursor: "c".into(),
                ..Fetched::default()
            };
            sync::apply(&mut conn, item, f, "2026-01-31").unwrap();
        }
        conn
    }

    fn pairs(conn: &Connection) -> Vec<(String, String)> {
        let mut s = conn
            .prepare("SELECT out_id, in_id FROM v_transfers ORDER BY out_id")
            .unwrap();
        s.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(|r| r.unwrap())
            .collect()
    }

    fn pair(a: &str, b: &str) -> (String, String) {
        (a.into(), b.into())
    }

    #[test]
    fn matches_moves_and_card_payments_but_not_lookalikes() {
        let conn = setup(vec![
            txn("save_out", "checking", "2026-01-05", 500.0, "TRANSFER_OUT"),
            txn("save_in", "savings", "2026-01-05", -500.0, "TRANSFER_IN"),
            txn("pay_out", "checking", "2026-01-10", 812.34, "LOAN_PAYMENTS"),
            txn("pay_in", "card", "2026-01-12", -812.34, "LOAN_PAYMENTS"),
            txn("fare", "card", "2026-01-15", 3.0, "TRANSPORTATION"),
            txn("refund", "checking", "2026-01-15", -3.0, "BANK_FEES"),
            txn(
                "same_acct_out",
                "checking",
                "2026-01-20",
                40.0,
                "TRANSFER_OUT",
            ),
            txn(
                "same_acct_in",
                "checking",
                "2026-01-20",
                -40.0,
                "TRANSFER_IN",
            ),
            txn("late_out", "savings", "2026-01-01", 75.0, "TRANSFER_OUT"),
            txn("late_in", "checking", "2026-01-09", -75.0, "TRANSFER_IN"),
            txn("pend_out", "checking", "2026-01-25", 60.0, "TRANSFER_OUT"),
            txn("pend_in", "savings", "2026-01-25", -60.0, "TRANSFER_IN"),
        ]);
        assert_eq!(
            pairs(&conn),
            vec![pair("pay_out", "pay_in"), pair("save_out", "save_in")]
        );
        let (account, kind): (String, String) = conn
            .query_row(
                "SELECT transfer_account, (SELECT kind FROM v_transfers WHERE out_id = 'pay_out')
                 FROM v_transactions WHERE transaction_id = 'pay_in'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((account.as_str(), kind.as_str()), ("checking", "payment"));
    }

    #[test]
    fn a_move_within_one_bank_wins_a_tie_with_another_bank() {
        let conn = setup(vec![
            txn("cash_out", "wallet", "2026-01-05", 600.0, "TRANSFER_OUT"),
            txn("save_out", "savings", "2026-01-05", 600.0, "TRANSFER_OUT"),
            txn("save_in", "checking", "2026-01-05", -600.0, "TRANSFER_IN"),
            txn("friend_in", "wallet", "2026-01-05", -600.0, "TRANSFER_IN"),
            txn("cash_in", "checking", "2026-01-06", -600.0, "TRANSFER_IN"),
        ]);
        assert_eq!(
            pairs(&conn),
            vec![pair("cash_out", "cash_in"), pair("save_out", "save_in")]
        );
    }

    #[test]
    fn an_app_payment_pairs_only_with_an_app_deposit() {
        let out = "TRANSFER_OUT:TRANSFER_OUT_TRANSFER_OUT_FROM_APPS";
        let app_in = "TRANSFER_IN:TRANSFER_IN_TRANSFER_IN_FROM_APPS";
        let conn = setup(vec![
            txn("funding", "checking", "2026-01-05", 30.0, out),
            txn(
                "friend_paid",
                "wallet",
                "2026-01-06",
                -30.0,
                "TRANSFER_IN:TRANSFER_IN_OTHER",
            ),
            txn("cash_out", "wallet", "2026-01-10", 55.0, out),
            txn("cash_in", "checking", "2026-01-11", -55.0, app_in),
        ]);
        assert_eq!(pairs(&conn), vec![pair("cash_out", "cash_in")]);
    }

    #[test]
    fn each_transaction_pairs_once_closest_first() {
        let conn = setup(vec![
            txn("a_out", "checking", "2026-01-05", 15.0, "TRANSFER_OUT"),
            txn("b_out", "card", "2026-01-06", 15.0, "TRANSFER_OUT"),
            txn("x_in", "savings", "2026-01-06", -15.0, "TRANSFER_IN"),
            txn("y_in", "savings", "2026-01-08", -15.0, "TRANSFER_IN"),
            txn("odd_out", "checking", "2026-01-10", 0.3, "TRANSFER_OUT"),
            txn(
                "odd_in",
                "savings",
                "2026-01-10",
                -(0.1 + 0.2),
                "TRANSFER_IN",
            ),
        ]);
        assert_eq!(
            pairs(&conn),
            vec![
                pair("a_out", "y_in"),
                pair("b_out", "x_in"),
                pair("odd_out", "odd_in"),
            ]
        );
    }

    #[test]
    fn matching_looks_amounts_up_by_index() {
        let conn = setup(vec![]);
        let plan: Vec<String> = conn
            .prepare(&format!("EXPLAIN QUERY PLAN {}", super::CANDIDATES))
            .unwrap()
            .query_map([super::WINDOW_DAYS], |r| r.get("detail"))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        let plan = plan.join("; ");
        for index in [
            "USING INDEX transactions_cents",
            "investment_transactions_cents",
        ] {
            assert!(plan.contains(index), "{plan}");
        }
    }

    #[test]
    fn listing_transfers_looks_each_side_up_by_key() {
        let conn = setup(vec![]);
        let plan: Vec<String> = conn
            .prepare("EXPLAIN QUERY PLAN SELECT * FROM v_transfers")
            .unwrap()
            .query_map([], |r| r.get("detail"))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        let scans: Vec<_> = plan
            .iter()
            .filter(|d| d.starts_with("SCAN") || d.starts_with("MATERIALIZE"))
            .collect();
        assert!(scans.iter().all(|d| d.starts_with("SCAN d")), "{plan:?}");
    }

    fn inv_txn(id: &str, date: &str, amount: f64, subtype: &str) -> Value {
        json!({
            "investment_transaction_id": id, "account_id": "brokerage", "date": date,
            "amount": amount, "type": "cash", "subtype": subtype, "name": id,
        })
    }

    #[test]
    fn money_moved_to_and_from_a_brokerage_pairs_with_its_cash_moves() {
        let mut conn = setup(vec![
            txn("to_broker", "checking", "2026-01-05", 500.0, "TRANSFER_OUT"),
            txn(
                "from_broker",
                "checking",
                "2026-01-12",
                -200.0,
                "TRANSFER_IN",
            ),
            txn("lookalike", "checking", "2026-01-20", 75.0, "TRANSFER_OUT"),
        ]);
        db::add_item(&mut conn, "broker", "tok", None, Some("Broker")).unwrap();
        let f = Fetched {
            accounts: vec![
                json!({"account_id": "brokerage", "name": "brokerage", "type": "investment", "balances": {}}),
            ],
            cursor: "c".into(),
            investments: Some(Ok(sync::Investments {
                holdings: Some(vec![]),
                transactions: Some(vec![
                    inv_txn("deposit", "2026-01-06", -500.0, "deposit"),
                    inv_txn("withdrawal", "2026-01-10", 200.0, "withdrawal"),
                    inv_txn("dividend", "2026-01-20", -75.0, "dividend"),
                ]),
                securities: vec![],
            })),
            ..Fetched::default()
        };
        sync::apply(&mut conn, "broker", f, "2026-01-31").unwrap();
        assert_eq!(
            pairs(&conn),
            vec![
                pair("to_broker", "deposit"),
                pair("withdrawal", "from_broker")
            ]
        );
        let accounts: Vec<(String, Option<String>)> = conn
            .prepare(
                "SELECT transaction_id, transfer_account FROM v_transactions
                 UNION ALL
                 SELECT investment_transaction_id, transfer_account FROM v_investment_transactions
                 ORDER BY 1",
            )
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        let row = |id: &str, a: Option<&str>| (id.to_string(), a.map(String::from));
        assert_eq!(
            accounts,
            [
                row("deposit", Some("checking")),
                row("dividend", None),
                row("from_broker", Some("brokerage")),
                row("lookalike", None),
                row("to_broker", Some("brokerage")),
                row("withdrawal", Some("checking")),
            ]
        );
    }

    #[test]
    fn pairs_are_rebuilt_when_plaid_removes_a_side() {
        let mut conn = setup(vec![
            txn("out", "checking", "2026-01-05", 500.0, "TRANSFER_OUT"),
            txn("in", "savings", "2026-01-05", -500.0, "TRANSFER_IN"),
        ]);
        assert_eq!(pairs(&conn).len(), 1);
        let f = Fetched {
            removed: vec!["in".into()],
            cursor: "c2".into(),
            ..Fetched::default()
        };
        sync::apply(&mut conn, "bank", f, "2026-01-31").unwrap();
        assert!(pairs(&conn).is_empty());
    }
}

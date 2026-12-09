-- `category` in v_transactions is the final answer, so the table's Plaid guesses get the names
-- the views already used. SQLite rewrites the views that name these columns, except where a
-- CTE passes one through, so v_transfers is made again.
DROP VIEW v_transfers;
ALTER TABLE transactions RENAME COLUMN category TO plaid_category;
ALTER TABLE transactions RENAME COLUMN category_detailed TO plaid_detailed;

CREATE VIEW v_transfers AS
WITH side AS (SELECT transaction_id AS id, account_id, date, amount, plaid_category
              FROM transactions
              UNION ALL
              SELECT investment_transaction_id, account_id, date, amount, NULL
              FROM investment_transactions)
SELECT o.date AS sent,
       i.date AS arrived,
       coalesce(oa.name, oa.mask, o.account_id) AS from_account,
       coalesce(ia.name, ia.mask, i.account_id) AS to_account,
       o.amount,
       CASE WHEN 'LOAN_PAYMENTS' IN (o.plaid_category, i.plaid_category) THEN 'payment'
            ELSE 'transfer' END AS kind,
       o.id AS out_id,
       i.id AS in_id
FROM derived d
JOIN side o ON o.id = d.transaction_id AND o.amount > 0
JOIN side i ON i.id = d.transfer_id
JOIN accounts oa ON oa.account_id = o.account_id
JOIN accounts ia ON ia.account_id = i.account_id;

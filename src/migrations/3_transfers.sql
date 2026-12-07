-- Money the user moved between their own accounts, as pairs of transactions. Derived: fin
-- rebuilds it after every sync (see transfers.rs), so it is never edited by hand.
CREATE TABLE transfers (
    out_id TEXT PRIMARY KEY,
    in_id  TEXT NOT NULL UNIQUE,
    days   INTEGER NOT NULL
);

DROP VIEW v_transactions;
CREATE VIEW v_transactions AS
SELECT t.date,
       i.institution_name AS institution,
       a.name AS account,
       coalesce(t.merchant_name, t.name) AS payee,
       -t.amount AS flow,
       t.category,
       t.category_detailed,
       t.pending,
       coalesce(oa.name, oa.mask, x.other_account) AS transfer_account,
       x.other_id AS transfer_id,
       n.note_ids,
       n.tags,
       n.notes,
       t.transaction_id
FROM transactions t
JOIN accounts a USING (account_id)
JOIN items i USING (item_id)
LEFT JOIN (SELECT p.transaction_id, p.other_id, o.account_id AS other_account
           FROM (SELECT out_id AS transaction_id, in_id AS other_id FROM transfers
                 UNION ALL
                 SELECT in_id, out_id FROM transfers) p
           JOIN transactions o ON o.transaction_id = p.other_id) x USING (transaction_id)
LEFT JOIN accounts oa ON oa.account_id = x.other_account
LEFT JOIN (SELECT nt.transaction_id,
                  group_concat(n.note_id, ',') AS note_ids,
                  group_concat(n.tag, ',') AS tags,
                  group_concat(n.body, ' | ') AS notes
           FROM note_transactions nt
           JOIN notes n USING (note_id)
           GROUP BY nt.transaction_id) n USING (transaction_id);

CREATE VIEW v_transfers AS
SELECT o.date AS sent,
       i.date AS arrived,
       coalesce(oa.name, oa.mask, o.account_id) AS from_account,
       coalesce(ia.name, ia.mask, i.account_id) AS to_account,
       o.amount,
       CASE WHEN 'LOAN_PAYMENTS' IN (o.category, i.category) THEN 'payment' ELSE 'transfer' END
         AS kind,
       x.out_id,
       x.in_id
FROM transfers x
JOIN transactions o ON o.transaction_id = x.out_id
JOIN transactions i ON i.transaction_id = x.in_id
JOIN accounts oa ON oa.account_id = o.account_id
JOIN accounts ia ON ia.account_id = i.account_id;

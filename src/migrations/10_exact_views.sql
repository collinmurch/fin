-- v_transfers looks each side up by key instead of combining both whole tables first, and has no
-- CTE, so a later column rename reaches it. v_notes sums whole cents, so a group's net is exact.
DROP VIEW v_transfers;
CREATE VIEW v_transfers AS
SELECT coalesce(o.date, oi.date) AS sent,
       coalesce(i.date, ii.date) AS arrived,
       coalesce(oa.name, oa.mask, oa.account_id) AS from_account,
       coalesce(ia.name, ia.mask, ia.account_id) AS to_account,
       coalesce(o.amount, oi.amount) AS amount,
       CASE WHEN 'LOAN_PAYMENTS' IN (o.plaid_category, i.plaid_category) THEN 'payment'
            ELSE 'transfer' END AS kind,
       d.transaction_id AS out_id,
       d.transfer_id AS in_id
FROM derived d
LEFT JOIN transactions o ON o.transaction_id = d.transaction_id
LEFT JOIN investment_transactions oi ON oi.investment_transaction_id = d.transaction_id
LEFT JOIN transactions i ON i.transaction_id = d.transfer_id
LEFT JOIN investment_transactions ii ON ii.investment_transaction_id = d.transfer_id
JOIN accounts oa ON oa.account_id = coalesce(o.account_id, oi.account_id)
JOIN accounts ia ON ia.account_id = coalesce(i.account_id, ii.account_id)
WHERE coalesce(o.amount, oi.amount) > 0;

DROP VIEW v_notes;
CREATE VIEW v_notes AS
SELECT n.note_id,
       n.category,
       count(nt.transaction_id) AS transactions,
       count(nt.transaction_id) - count(t.transaction_id) AS missing,
       -sum(t.cents) / 100.0 AS flow,
       min(t.date) AS first_date,
       max(t.date) AS last_date,
       n.body,
       n.created_at,
       n.updated_at
FROM notes n
LEFT JOIN note_transactions nt USING (note_id)
LEFT JOIN transactions t USING (transaction_id)
GROUP BY n.note_id;

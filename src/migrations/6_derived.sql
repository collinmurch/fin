-- One derived table replaces `transfers` and `rule_matches`. It holds ids, never copies, and says
-- why each transaction has its category; v_transactions turns them into the category. Rebuilt by
-- db::rebuild_derived, never edited, so dropping the old tables loses nothing.
DROP VIEW v_transactions;
DROP VIEW v_transfers;
DROP TABLE transfers;
DROP TABLE rule_matches;

CREATE TABLE derived (
    transaction_id TEXT PRIMARY KEY,
    note_id        INTEGER,     -- the newest note with a category
    rule_id        INTEGER,     -- the oldest rule whose condition matches
    transfer_id    TEXT UNIQUE  -- the other side of a transfer; a pair has a row for each side
) WITHOUT ROWID;
CREATE INDEX derived_rule ON derived(rule_id);

-- category: a note's, else a rule's, else 'transfer' for a matched pair, else Plaid's.
CREATE VIEW v_transactions AS
SELECT t.date,
       i.institution_name AS institution,
       a.name AS account,
       coalesce(t.merchant_name, t.name) AS payee,
       -t.amount AS flow,
       coalesce(n.category,
                r.category,
                CASE WHEN d.transfer_id IS NOT NULL THEN 'transfer' END,
                lower(t.category)) AS category,
       t.pending,
       coalesce((SELECT group_concat(n2.body, ' | ')
                 FROM note_transactions nt JOIN notes n2 USING (note_id)
                 WHERE nt.transaction_id = t.transaction_id),
                r.note) AS notes,
       (SELECT group_concat(nt.note_id, ',')
        FROM note_transactions nt
        WHERE nt.transaction_id = t.transaction_id) AS note_ids,
       d.rule_id,
       coalesce(oa.name, oa.mask, o.account_id) AS transfer_account,
       d.transfer_id,
       t.category AS plaid_category,
       t.category_detailed AS plaid_detailed,
       t.transaction_id
FROM transactions t
JOIN accounts a USING (account_id)
JOIN items i USING (item_id)
LEFT JOIN derived d USING (transaction_id)
LEFT JOIN notes n ON n.note_id = d.note_id
LEFT JOIN rules r ON r.rule_id = d.rule_id
LEFT JOIN transactions o ON o.transaction_id = d.transfer_id
LEFT JOIN accounts oa ON oa.account_id = o.account_id;

CREATE VIEW v_transfers AS
SELECT o.date AS sent,
       i.date AS arrived,
       coalesce(oa.name, oa.mask, o.account_id) AS from_account,
       coalesce(ia.name, ia.mask, i.account_id) AS to_account,
       o.amount,
       CASE WHEN 'LOAN_PAYMENTS' IN (o.category, i.category) THEN 'payment' ELSE 'transfer' END
         AS kind,
       o.transaction_id AS out_id,
       i.transaction_id AS in_id
FROM derived d
JOIN transactions o ON o.transaction_id = d.transaction_id AND o.amount > 0
JOIN transactions i ON i.transaction_id = d.transfer_id
JOIN accounts oa ON oa.account_id = o.account_id
JOIN accounts ia ON ia.account_id = i.account_id;

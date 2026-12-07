-- A category says what a transaction is (rent, poker, a trip). A note can set one for its
-- transactions; a rule sets one for every transaction its condition matches.
ALTER TABLE notes RENAME COLUMN tag TO category;

-- `condition` is an SQL expression over v_transactions' columns, run read-only.
CREATE TABLE rules (
    rule_id    INTEGER PRIMARY KEY,
    category   TEXT NOT NULL CHECK (category <> ''),
    condition  TEXT NOT NULL CHECK (condition <> ''),
    note       TEXT CHECK (note <> ''),
    created_at TEXT NOT NULL
);

-- Derived: rebuilt after every sync and rule change (see rules.rs). The oldest rule wins.
CREATE TABLE rule_matches (
    transaction_id TEXT PRIMARY KEY,
    rule_id        INTEGER NOT NULL
);

DROP VIEW v_notes;
CREATE VIEW v_notes AS
SELECT n.note_id,
       n.category,
       n.starts,
       n.ends,
       count(nt.transaction_id) AS transactions,
       count(nt.transaction_id) - count(t.transaction_id) AS missing,
       round(sum(-t.amount), 2) AS flow,
       min(t.date) AS first_date,
       max(t.date) AS last_date,
       n.body,
       n.created_at,
       n.updated_at
FROM notes n
LEFT JOIN note_transactions nt USING (note_id)
LEFT JOIN transactions t USING (transaction_id)
GROUP BY n.note_id;

-- category: a note's category, else a rule's, else 'transfer' for a matched pair, else Plaid's.
DROP VIEW v_transactions;
CREATE VIEW v_transactions AS
SELECT t.date,
       i.institution_name AS institution,
       a.name AS account,
       coalesce(t.merchant_name, t.name) AS payee,
       -t.amount AS flow,
       coalesce((SELECT n2.category
                 FROM note_transactions nt2 JOIN notes n2 USING (note_id)
                 WHERE nt2.transaction_id = t.transaction_id AND n2.category IS NOT NULL
                 ORDER BY n2.note_id DESC LIMIT 1),
                r.category,
                CASE WHEN x.other_id IS NOT NULL THEN 'transfer' END,
                lower(t.category)) AS category,
       t.pending,
       coalesce(n.notes, r.note) AS notes,
       n.note_ids,
       rm.rule_id,
       coalesce(oa.name, oa.mask, x.other_account) AS transfer_account,
       x.other_id AS transfer_id,
       t.category AS plaid_category,
       t.category_detailed AS plaid_detailed,
       t.transaction_id
FROM transactions t
JOIN accounts a USING (account_id)
JOIN items i USING (item_id)
LEFT JOIN rule_matches rm USING (transaction_id)
LEFT JOIN rules r ON r.rule_id = rm.rule_id
LEFT JOIN (SELECT p.transaction_id, p.other_id, o.account_id AS other_account
           FROM (SELECT out_id AS transaction_id, in_id AS other_id FROM transfers
                 UNION ALL
                 SELECT in_id, out_id FROM transfers) p
           JOIN transactions o ON o.transaction_id = p.other_id) x USING (transaction_id)
LEFT JOIN accounts oa ON oa.account_id = x.other_account
LEFT JOIN (SELECT nt.transaction_id,
                  group_concat(n.note_id, ',') AS note_ids,
                  group_concat(n.body, ' | ') AS notes
           FROM note_transactions nt
           JOIN notes n USING (note_id)
           GROUP BY nt.transaction_id) n USING (transaction_id);

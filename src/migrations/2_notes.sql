-- What the user knows about their money. A note attached to one transaction explains it; attached
-- to several, it groups them (a trip, a split bill); with only dates, it describes a period.
CREATE TABLE notes (
    note_id    INTEGER PRIMARY KEY,
    body       TEXT NOT NULL CHECK (body <> ''),
    tag        TEXT CHECK (tag <> ''),
    starts     TEXT CHECK (starts IS date(starts)),
    ends       TEXT CHECK (ends IS date(ends)),
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    CHECK (starts IS NULL OR ends IS NULL OR starts <= ends)
);

-- No foreign key to transactions: Plaid can remove a transaction, and the note must survive.
-- `seen_as` records what the transaction looked like, so a lost link can be found again.
CREATE TABLE note_transactions (
    note_id        INTEGER NOT NULL REFERENCES notes(note_id) ON DELETE CASCADE,
    transaction_id TEXT NOT NULL,
    seen_as        TEXT NOT NULL,
    PRIMARY KEY (note_id, transaction_id)
);
CREATE INDEX note_transactions_transaction ON note_transactions(transaction_id);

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
       n.note_ids,
       n.tags,
       n.notes,
       t.transaction_id
FROM transactions t
JOIN accounts a USING (account_id)
JOIN items i USING (item_id)
LEFT JOIN (SELECT nt.transaction_id,
                  group_concat(n.note_id, ',') AS note_ids,
                  group_concat(n.tag, ',') AS tags,
                  group_concat(n.body, ' | ') AS notes
           FROM note_transactions nt
           JOIN notes n USING (note_id)
           GROUP BY nt.transaction_id) n USING (transaction_id);

CREATE VIEW v_notes AS
SELECT n.note_id,
       n.tag,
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

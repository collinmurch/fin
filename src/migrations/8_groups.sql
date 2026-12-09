-- A note is now a group: each transaction belongs to at most one note, so a group's category and
-- net are never in doubt. Notes no longer carry dates. Nothing is lost: a note's dates move into
-- its text, and a transaction that was in several notes stays in the one whose category it
-- showed (else the newest), while each note it leaves records it in its text.
CREATE TABLE new_notes (
    note_id    INTEGER PRIMARY KEY,
    body       TEXT NOT NULL CHECK (body <> ''),
    category   TEXT CHECK (category <> ''),
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
INSERT INTO new_notes (note_id, body, category, created_at, updated_at)
SELECT note_id,
       body || CASE WHEN starts IS NULL AND ends IS NULL THEN ''
                    ELSE char(10) || '(' || coalesce(starts, '...') || ' to '
                         || coalesce(ends, 'now') || ')' END,
       category, created_at, updated_at
FROM notes;

-- No foreign key to transactions: Plaid can remove a transaction, and the note must survive.
-- `seen_as` records what the transaction looked like, so a lost link can be found again.
CREATE TABLE new_note_transactions (
    transaction_id TEXT PRIMARY KEY,
    note_id        INTEGER NOT NULL REFERENCES new_notes(note_id) ON DELETE CASCADE,
    seen_as        TEXT NOT NULL
);
INSERT INTO new_note_transactions (transaction_id, note_id, seen_as)
SELECT transaction_id, note_id, seen_as
FROM (SELECT nt.*, row_number() OVER (PARTITION BY nt.transaction_id
                                      ORDER BY n.category IS NOT NULL DESC, n.note_id DESC) AS rank
      FROM note_transactions nt JOIN notes n USING (note_id))
WHERE rank = 1;

UPDATE new_notes
SET body = body || (SELECT group_concat(char(10) || 'Also covered, now in note ' || k.note_id
                                        || ': ' || nt.seen_as, '')
                    FROM note_transactions nt
                    JOIN new_note_transactions k USING (transaction_id)
                    WHERE nt.note_id = new_notes.note_id AND k.note_id <> nt.note_id)
WHERE note_id IN (SELECT nt.note_id
                  FROM note_transactions nt JOIN new_note_transactions k USING (transaction_id)
                  WHERE k.note_id <> nt.note_id);

DROP VIEW v_transactions;
DROP VIEW v_notes;
DROP VIEW v_transfers;
DROP VIEW v_investment_transactions;
DROP TABLE note_transactions;
DROP TABLE notes;
ALTER TABLE new_notes RENAME TO notes;
ALTER TABLE new_note_transactions RENAME TO note_transactions;
CREATE INDEX note_transactions_note ON note_transactions(note_id);

-- Notes are read straight from note_transactions now, so `derived` holds only what fin works
-- out: the rule that matched, and the other side of a transfer, which may be an investment
-- transaction when money moved to or from a brokerage. A pair has a row for each side.
DROP TABLE derived;
CREATE TABLE derived (
    transaction_id TEXT PRIMARY KEY,   -- a transaction or an investment transaction
    rule_id        INTEGER,            -- the oldest rule whose condition matches
    transfer_id    TEXT UNIQUE
) WITHOUT ROWID;
CREATE INDEX derived_rule ON derived(rule_id);

-- Indexed like transactions.cents, so a bank transfer finds the brokerage side by amount.
ALTER TABLE investment_transactions ADD COLUMN cents INTEGER
    GENERATED ALWAYS AS (CAST(round(amount * 100) AS INTEGER)) VIRTUAL;
CREATE INDEX investment_transactions_cents ON investment_transactions(cents);

-- The bank's own text for a transaction, before Plaid cleans it up. Plaid sends it only when
-- asked, so each item pulls its history again once, from the start, to fill it in.
ALTER TABLE transactions ADD COLUMN original_description TEXT;
UPDATE items SET cursor = NULL;

-- What a rule's condition can see: Plaid's facts about a transaction and whether it's one side
-- of a transfer, but no category, so no rule depends on another. Conditions are saved SQL over
-- these columns, so a later migration may add columns here but never rename or remove one.
CREATE VIEW v_rule_input AS
SELECT t.transaction_id,
       t.date,
       t.authorized_date,
       substr(coalesce(t.authorized_date, t.date), 1, 7) AS month,
       i.institution_name AS institution,
       a.name AS account,
       a.mask,
       coalesce(t.merchant_name, t.name) AS payee,
       t.name,
       t.merchant_name,
       t.original_description AS description,
       -t.amount AS flow,
       t.pending,
       t.payment_channel,
       t.category AS plaid_category,
       t.category_detailed AS plaid_detailed,
       d.transfer_id
FROM transactions t
JOIN accounts a USING (account_id)
JOIN items i USING (item_id)
LEFT JOIN derived d USING (transaction_id);

-- category: the transaction's note's, else its rule's, else 'transfer' for one side of a pair,
-- else Plaid's. category_from says which.
CREATE VIEW v_transactions AS
SELECT r.date,
       r.month,
       r.institution,
       r.account,
       r.payee,
       r.flow,
       coalesce(n.category, ru.category,
                CASE WHEN r.transfer_id IS NOT NULL THEN 'transfer' END,
                lower(r.plaid_category)) AS category,
       CASE WHEN n.category IS NOT NULL THEN 'note'
            WHEN ru.category IS NOT NULL THEN 'rule'
            WHEN r.transfer_id IS NOT NULL THEN 'transfer'
            WHEN r.plaid_category IS NOT NULL THEN 'plaid' END AS category_from,
       r.pending,
       nt.note_id,
       d.rule_id,
       coalesce(oa.name, oa.mask, oa.account_id) AS transfer_account,
       r.transfer_id,
       r.plaid_category,
       r.plaid_detailed,
       r.description,
       r.authorized_date,
       r.transaction_id
FROM v_rule_input r
LEFT JOIN note_transactions nt USING (transaction_id)
LEFT JOIN notes n USING (note_id)
LEFT JOIN derived d USING (transaction_id)
LEFT JOIN rules ru ON ru.rule_id = d.rule_id
LEFT JOIN transactions o ON o.transaction_id = r.transfer_id
LEFT JOIN investment_transactions oi ON oi.investment_transaction_id = r.transfer_id
LEFT JOIN accounts oa ON oa.account_id = coalesce(o.account_id, oi.account_id);

CREATE VIEW v_notes AS
SELECT n.note_id,
       n.category,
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

CREATE VIEW v_transfers AS
WITH side AS (SELECT transaction_id AS id, account_id, date, amount, category
              FROM transactions
              UNION ALL
              SELECT investment_transaction_id, account_id, date, amount, NULL
              FROM investment_transactions)
SELECT o.date AS sent,
       i.date AS arrived,
       coalesce(oa.name, oa.mask, o.account_id) AS from_account,
       coalesce(ia.name, ia.mask, i.account_id) AS to_account,
       o.amount,
       CASE WHEN 'LOAN_PAYMENTS' IN (o.category, i.category) THEN 'payment' ELSE 'transfer' END
         AS kind,
       o.id AS out_id,
       i.id AS in_id
FROM derived d
JOIN side o ON o.id = d.transaction_id AND o.amount > 0
JOIN side i ON i.id = d.transfer_id
JOIN accounts oa ON oa.account_id = o.account_id
JOIN accounts ia ON ia.account_id = i.account_id;

CREATE VIEW v_investment_transactions AS
SELECT t.date,
       i.institution_name AS institution,
       a.name AS account,
       t.type,
       t.subtype,
       s.ticker,
       coalesce(s.name, t.name) AS security,
       t.quantity,
       t.price,
       -t.amount AS flow,
       t.fees,
       t.name,
       coalesce(oa.name, oa.mask, o.account_id) AS transfer_account,
       d.transfer_id,
       t.security_id,
       t.investment_transaction_id
FROM investment_transactions t
JOIN accounts a USING (account_id)
JOIN items i USING (item_id)
LEFT JOIN securities s USING (security_id)
LEFT JOIN derived d ON d.transaction_id = t.investment_transaction_id
LEFT JOIN transactions o ON o.transaction_id = d.transfer_id
LEFT JOIN accounts oa ON oa.account_id = o.account_id;

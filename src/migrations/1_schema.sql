-- Plaid keys and access tokens. `fin sql` cannot read this table.
CREATE TABLE secrets (
    name  TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

CREATE TABLE items (
    item_id          TEXT PRIMARY KEY,
    institution_id   TEXT,
    institution_name TEXT,
    cursor           TEXT,
    sync_status      TEXT,
    error            TEXT,
    linked_at        TEXT NOT NULL,
    synced_at        TEXT,
    removed_at       TEXT
);

CREATE TABLE accounts (
    account_id    TEXT PRIMARY KEY,
    item_id       TEXT NOT NULL REFERENCES items(item_id),
    name          TEXT,
    official_name TEXT,
    mask          TEXT,
    type          TEXT,
    subtype       TEXT,
    currency      TEXT
);

CREATE TABLE balances (
    account_id   TEXT NOT NULL REFERENCES accounts(account_id),
    as_of        TEXT NOT NULL,
    current      REAL,
    available    REAL,
    credit_limit REAL,
    PRIMARY KEY (account_id, as_of)
);

CREATE TABLE transactions (
    transaction_id    TEXT PRIMARY KEY,
    account_id        TEXT NOT NULL REFERENCES accounts(account_id),
    date              TEXT NOT NULL,
    authorized_date   TEXT,
    name              TEXT,
    merchant_name     TEXT,
    amount            REAL NOT NULL,
    currency          TEXT,
    pending           INTEGER NOT NULL,
    category          TEXT,
    category_detailed TEXT,
    payment_channel   TEXT,
    raw               TEXT NOT NULL
);
CREATE INDEX transactions_date ON transactions(date);
CREATE INDEX transactions_account ON transactions(account_id);

CREATE VIEW v_transactions AS
SELECT t.date,
       i.institution_name AS institution,
       a.name AS account,
       coalesce(t.merchant_name, t.name) AS payee,
       -t.amount AS flow,
       t.category,
       t.category_detailed,
       t.pending,
       t.transaction_id
FROM transactions t
JOIN accounts a USING (account_id)
JOIN items i USING (item_id);

CREATE VIEW v_latest_balances AS
SELECT i.institution_name AS institution,
       a.name AS account,
       a.mask,
       a.type,
       a.subtype,
       b.as_of,
       b.current,
       b.available,
       b.credit_limit,
       a.account_id
FROM accounts a
JOIN items i USING (item_id)
JOIN balances b ON b.account_id = a.account_id
 AND b.as_of = (SELECT max(as_of) FROM balances WHERE account_id = a.account_id)
WHERE i.removed_at IS NULL;

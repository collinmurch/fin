-- What investment accounts hold and what happens in them, from Plaid's Investments product.
-- Plaid only reports current holdings, so each sync keeps a dated copy, like balances.

-- The day of the item's newest complete holdings report. An account it no longer lists, or one
-- emptied since, has no rows on that day, so v_holdings never shows a position that's gone.
ALTER TABLE items ADD COLUMN holdings_as_of TEXT;

CREATE TABLE securities (
    security_id        TEXT PRIMARY KEY,
    name               TEXT,
    ticker             TEXT,
    type               TEXT,     -- equity, etf, mutual fund, fixed income, cash, ...
    is_cash_equivalent INTEGER,
    close_price        REAL,
    close_price_as_of  TEXT,
    currency           TEXT,
    raw                TEXT NOT NULL
);

-- Plaid reports value and cost basis for the whole position, not per share.
CREATE TABLE holdings (
    account_id  TEXT NOT NULL REFERENCES accounts(account_id),
    security_id TEXT NOT NULL REFERENCES securities(security_id),
    as_of       TEXT NOT NULL,
    quantity    REAL NOT NULL,
    price       REAL,
    price_as_of TEXT,
    value       REAL,
    cost_basis  REAL,
    currency    TEXT,
    PRIMARY KEY (account_id, as_of, security_id)
);

-- `amount` keeps Plaid's sign, positive when cash leaves the account (a buy); views show `flow`.
-- Plaid never removes these: a reversal is a new row of type 'cancel'.
CREATE TABLE investment_transactions (
    investment_transaction_id TEXT PRIMARY KEY,
    account_id                TEXT NOT NULL REFERENCES accounts(account_id),
    security_id               TEXT,
    date                      TEXT NOT NULL,
    name                      TEXT,
    type                      TEXT,     -- buy, sell, cash, fee, transfer, cancel
    subtype                   TEXT,     -- dividend, interest, contribution, ...
    quantity                  REAL,
    price                     REAL,
    amount                    REAL NOT NULL,
    fees                      REAL,
    currency                  TEXT,
    raw                       TEXT NOT NULL
);
CREATE INDEX investment_transactions_date ON investment_transactions(date);
CREATE INDEX investment_transactions_account ON investment_transactions(account_id);

CREATE VIEW v_holdings AS
SELECT i.institution_name AS institution,
       a.name AS account,
       s.ticker,
       s.name AS security,
       s.type,
       s.is_cash_equivalent AS cash,
       h.quantity,
       h.price,
       h.value,
       h.cost_basis,
       round(h.value - h.cost_basis, 2) AS gain,
       h.price_as_of,
       h.as_of,
       h.account_id,
       h.security_id
FROM holdings h
JOIN accounts a USING (account_id)
JOIN items i USING (item_id)
LEFT JOIN securities s USING (security_id)
WHERE i.removed_at IS NULL AND h.as_of = i.holdings_as_of;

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
       t.security_id,
       t.investment_transaction_id
FROM investment_transactions t
JOIN accounts a USING (account_id)
JOIN items i USING (item_id)
LEFT JOIN securities s USING (security_id);

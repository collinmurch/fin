-- The amount in whole cents, exact where `amount` is a float. Indexed so transfer matching
-- looks up the opposite amount instead of comparing every pair of transactions.
ALTER TABLE transactions ADD COLUMN cents INTEGER
    GENERATED ALWAYS AS (CAST(round(amount * 100) AS INTEGER)) VIRTUAL;
CREATE INDEX transactions_cents ON transactions(cents);

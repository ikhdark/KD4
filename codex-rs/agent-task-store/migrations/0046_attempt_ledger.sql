-- NULL means the attempt predates durable patch accounting, not that it wrote nothing.
ALTER TABLE attempts ADD COLUMN patch_ledger_json TEXT;

ALTER TABLE loss_positions ADD COLUMN confirmation INTEGER NOT NULL DEFAULT 0 CHECK (confirmation IN (0, 1));
ALTER TABLE loss_positions ADD COLUMN timing BLOB;
ALTER TABLE loss_positions ADD COLUMN commit_evidence BLOB;

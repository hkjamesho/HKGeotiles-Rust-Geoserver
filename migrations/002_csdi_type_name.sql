ALTER TABLE csdi_layers ADD COLUMN type_name TEXT NOT NULL DEFAULT '';
CREATE INDEX IF NOT EXISTS idx_csdi_type_name ON csdi_layers(type_name);

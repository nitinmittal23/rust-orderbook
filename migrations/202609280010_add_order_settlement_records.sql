ALTER TABLE trading_command_journal
    ADD COLUMN settlement_json TEXT,
    ADD CONSTRAINT trading_command_settlement_applied
        CHECK (settlement_json IS NULL OR outcome IS NOT DISTINCT FROM 'applied');

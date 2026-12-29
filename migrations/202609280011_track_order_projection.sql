-- Existing records and the current synchronous writer already have accounting rows.
ALTER TABLE trading_command_journal
    ADD COLUMN accounting_written BOOLEAN NOT NULL DEFAULT TRUE,
    ADD CONSTRAINT trading_command_unwritten_accounting
        CHECK (accounting_written OR settlement_json IS NOT NULL);

CREATE INDEX trading_command_journal_unwritten
    ON trading_command_journal (sequence)
    WHERE NOT accounting_written;

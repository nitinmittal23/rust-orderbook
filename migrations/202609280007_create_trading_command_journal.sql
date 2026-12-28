CREATE TABLE trading_command_journal (
    sequence BIGINT PRIMARY KEY CHECK (sequence > 0),
    command_json TEXT NOT NULL,
    outcome TEXT CHECK (outcome IN ('applied', 'rejected'))
);

CREATE INDEX trading_command_journal_pending
    ON trading_command_journal (sequence)
    WHERE outcome IS NULL;

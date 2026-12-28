ALTER TABLE trading_command_journal
    ADD COLUMN request_user_id BIGINT,
    ADD COLUMN request_id UUID,
    ADD COLUMN response_status INTEGER,
    ADD COLUMN response_json TEXT,
    ADD CONSTRAINT trading_command_request_key
        UNIQUE (request_user_id, request_id),
    ADD CONSTRAINT trading_command_receipt_fields
        CHECK (
            (request_user_id IS NULL) = (request_id IS NULL)
            AND (response_status IS NULL) = (response_json IS NULL)
            AND (response_status IS NULL OR (request_id IS NOT NULL AND outcome IS NOT NULL))
            AND (request_id IS NULL OR outcome IS NULL OR response_status IS NOT NULL)
        );

CREATE TABLE trading_catalog_revision (
    singleton BOOLEAN PRIMARY KEY DEFAULT TRUE CHECK (singleton),
    revision BIGINT NOT NULL DEFAULT 0
);

INSERT INTO trading_catalog_revision DEFAULT VALUES;

CREATE FUNCTION advance_trading_catalog_revision() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    UPDATE trading_catalog_revision SET revision = revision + 1;
    RETURN NULL;
END;
$$;

CREATE TRIGGER track_trading_users
AFTER INSERT OR DELETE OR TRUNCATE OR UPDATE OF id, enabled ON users
FOR EACH STATEMENT EXECUTE FUNCTION advance_trading_catalog_revision();

CREATE TRIGGER track_trading_assets
AFTER INSERT OR DELETE OR TRUNCATE OR UPDATE OF id, symbol, enabled ON assets
FOR EACH STATEMENT EXECUTE FUNCTION advance_trading_catalog_revision();

CREATE TRIGGER track_trading_markets
AFTER INSERT OR DELETE OR TRUNCATE OR UPDATE OF id, base_asset_id, quote_asset_id, enabled ON markets
FOR EACH STATEMENT EXECUTE FUNCTION advance_trading_catalog_revision();

ALTER TABLE inbound_updates ADD COLUMN telegram_private_pair INTEGER NOT NULL DEFAULT 0;

CREATE TABLE telegram_pairing_codes (
    bot_key       TEXT NOT NULL,
    user_id       INTEGER NOT NULL,
    update_id     INTEGER NOT NULL,
    code_hash     TEXT NOT NULL UNIQUE,
    expires_at_ms INTEGER NOT NULL,
    fallback_user_ids_json TEXT NOT NULL,
    PRIMARY KEY (bot_key, user_id)
);

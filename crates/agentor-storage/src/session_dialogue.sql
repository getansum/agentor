-- Optional additive cache for existing v1 databases. The canonical payload is untouched.
CREATE TABLE IF NOT EXISTS session_dialogue_v1 (
    session_id TEXT PRIMARY KEY NOT NULL,
    binding BLOB NOT NULL,
    generation BLOB NOT NULL,
    total INTEGER NOT NULL
) STRICT;

CREATE TABLE IF NOT EXISTS session_dialogue_rows_v1 (
    session_id TEXT NOT NULL,
    ordinal INTEGER NOT NULL,
    content BLOB NOT NULL,
    PRIMARY KEY (session_id, ordinal)
) WITHOUT ROWID, STRICT;

-- Kept separately so existing cached dialogue remains readable without migration.
CREATE TABLE IF NOT EXISTS session_dialogue_preview_v1 (
    session_id TEXT PRIMARY KEY NOT NULL,
    generation BLOB NOT NULL,
    eligible INTEGER NOT NULL CHECK (eligible IN (0, 1))
) STRICT;
CREATE TRIGGER IF NOT EXISTS delete_session_dialogue_preview_v1
AFTER DELETE ON session_dialogue_v1 BEGIN
    DELETE FROM session_dialogue_preview_v1 WHERE session_id=OLD.session_id;
END;

-- Invalidate even when an older executable writes the canonical snapshot. Some
-- writer connections do not enable foreign keys, so CASCADE alone is insufficient.
CREATE TRIGGER IF NOT EXISTS session_dialogue_updated_v1
AFTER UPDATE ON sessions BEGIN
    DELETE FROM session_dialogue_v1 WHERE session_id=OLD.id OR session_id=NEW.id;
    DELETE FROM session_dialogue_rows_v1 WHERE session_id=OLD.id OR session_id=NEW.id;
END;
CREATE TRIGGER IF NOT EXISTS session_dialogue_deleted_v1
AFTER DELETE ON sessions BEGIN
    DELETE FROM session_dialogue_v1 WHERE session_id=OLD.id;
    DELETE FROM session_dialogue_rows_v1 WHERE session_id=OLD.id;
END;
CREATE TRIGGER IF NOT EXISTS session_dialogue_inserted_v1
AFTER INSERT ON sessions BEGIN
    DELETE FROM session_dialogue_v1 WHERE session_id=NEW.id;
    DELETE FROM session_dialogue_rows_v1 WHERE session_id=NEW.id;
END;

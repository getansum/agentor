CREATE TABLE sessions (
    id TEXT PRIMARY KEY NOT NULL,
    payload_version INTEGER NOT NULL CHECK (payload_version BETWEEN 0 AND 4294967295),
    payload BLOB NOT NULL
) STRICT;

CREATE TABLE session_catalog (
    number INTEGER PRIMARY KEY AUTOINCREMENT,
    workspace TEXT NOT NULL,
    id TEXT NOT NULL UNIQUE,
    title TEXT NOT NULL,
    settings TEXT NOT NULL DEFAULT '{}',
    active INTEGER NOT NULL DEFAULT 0,
    revision INTEGER NOT NULL DEFAULT 0,
    last_active INTEGER
) STRICT;
CREATE INDEX workspace_sessions ON session_catalog(workspace, number);
CREATE UNIQUE INDEX selected_session ON session_catalog(workspace) WHERE active = 1;

CREATE TRIGGER session_catalog_activity AFTER UPDATE OF payload ON sessions
BEGIN
    UPDATE session_catalog SET last_active=unixepoch() WHERE id=NEW.id;
END;
CREATE TRIGGER session_catalog_first_activity AFTER INSERT ON sessions
BEGIN
    UPDATE session_catalog SET last_active=unixepoch() WHERE id=NEW.id;
END;

CREATE TABLE external_actions (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id TEXT NOT NULL,
    workspace BLOB NOT NULL,
    intent BLOB NOT NULL,
    outcome BLOB
) STRICT;
CREATE INDEX external_actions_owner ON external_actions(workspace, session_id, id);

CREATE TABLE session_teams (
    workspace BLOB NOT NULL,
    session_id TEXT NOT NULL,
    revision INTEGER NOT NULL,
    payload BLOB NOT NULL,
    PRIMARY KEY (workspace, session_id)
) STRICT;
CREATE TABLE session_workers (
    owner TEXT NOT NULL,
    agent TEXT NOT NULL,
    id TEXT UNIQUE NOT NULL,
    deleted INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (owner, agent)
) STRICT;

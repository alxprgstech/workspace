-- Each creation has its own diagnostic stream, including cache hits. An image
-- cache key is deliberately not an authorization handle.
CREATE TABLE image_builds (
  id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL UNIQUE REFERENCES workspaces(id) ON DELETE CASCADE,
  state TEXT NOT NULL CHECK(state IN ('queued','building','exporting','loading','ready','failed')),
  stage TEXT NOT NULL, error_code TEXT, created INTEGER NOT NULL, updated INTEGER NOT NULL,
  total INTEGER NOT NULL DEFAULT 0, dropped INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX image_builds_expiry ON image_builds(state,updated);
CREATE TABLE image_build_events (
  build_id TEXT NOT NULL REFERENCES image_builds(id) ON DELETE CASCADE, seq INTEGER NOT NULL,
  ts INTEGER NOT NULL, message TEXT NOT NULL, step INTEGER, PRIMARY KEY(build_id,seq)
) WITHOUT ROWID;
PRAGMA user_version=12;

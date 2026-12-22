-- Track task creation time independently from lifecycle updates (spec §6).
ALTER TABLE tasks ADD COLUMN created_at INTEGER NOT NULL DEFAULT 0;

UPDATE tasks SET created_at = updated_at WHERE created_at = 0;

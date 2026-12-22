-- Phase 18 one-shot ticket binding (spec section 10.5).
--
-- `allow_network` uses -1 for "not recorded". Legacy rows keep -1 and `binding_version` 0, so
-- no pre-existing ticket can match a fully bound consumption request: authority is granted only
-- by a ticket issued through the Phase 18 issue path, which writes `binding_version` 1.
ALTER TABLE sandbox_tickets ADD COLUMN allow_network INTEGER NOT NULL DEFAULT -1
    CHECK (allow_network IN (-1, 0, 1));
ALTER TABLE sandbox_tickets ADD COLUMN binding_version INTEGER NOT NULL DEFAULT 0
    CHECK (binding_version IN (0, 1));

-- Undoes the uploaders' catalogue filters (0.1.59) so the previous binary
-- opens catalog.db. Run against catalog.db with the coordinator stopped.
BEGIN IMMEDIATE;
DROP TABLE IF EXISTS catalog_facets;
DROP TABLE IF EXISTS catalog_facets_dirty;
DROP TABLE IF EXISTS catalog_facets_progress;
PRAGMA user_version = 3;
COMMIT;

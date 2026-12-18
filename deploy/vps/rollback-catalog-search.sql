-- Run against catalog.db with the coordinator stopped.
BEGIN IMMEDIATE;
DROP TABLE IF EXISTS catalog_file_search;
DROP TABLE IF EXISTS catalog_file_search_progress;
PRAGMA user_version = 2;
COMMIT;

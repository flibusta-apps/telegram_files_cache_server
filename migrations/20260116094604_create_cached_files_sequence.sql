-- The restored migration uses nextval() before its own CREATE SEQUENCE.
-- Bootstrap the sequence first on a clean database; existing databases already have it.
CREATE SEQUENCE IF NOT EXISTS cached_files_id_seq;

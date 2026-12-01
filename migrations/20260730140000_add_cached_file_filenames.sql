-- Legacy rows have no record of the filename returned with the actual download.
ALTER TABLE cached_files
    ADD COLUMN IF NOT EXISTS filename TEXT,
    ADD COLUMN IF NOT EXISTS filename_ascii TEXT;

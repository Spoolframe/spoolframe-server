-- P9-12 review: the source (a library's id, as `library_sources` names it)
-- each download's item was in when it was prepared. Reading a download
-- compares it with the sources hidden from its person, with no catalog
-- call per read. NULL for a download from before this, filled in at its
-- next read.
ALTER TABLE downloads ADD COLUMN source TEXT;

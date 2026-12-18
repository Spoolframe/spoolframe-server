# Fuzzing

The fuzz targets (PX-10) live in their own repository,
`ssh://forgejo@git.coldsteel.casa/Spoolframe/spoolframe-fuzz.git`. Its README
says how to run them and how to point them at a newer revision of this
repository. After a change to a fuzzed parser (`spoolframe-protocol`,
`spoolframe-media`, `spoolframe-plex`), bump the `rev` there.

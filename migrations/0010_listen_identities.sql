-- Keep name-based counters and exact MusicBrainz identities independently.
ALTER TABLE artists ADD COLUMN base_id int;
ALTER TABLE tracks ADD COLUMN base_id int;
DROP INDEX artists_name;
DROP INDEX tracks_name;
CREATE UNIQUE INDEX artists_name ON artists (lower(name)) WHERE base_id IS NULL;
CREATE UNIQUE INDEX tracks_name ON tracks (artist_id, lower(name)) WHERE base_id IS NULL;
CREATE UNIQUE INDEX artist_identity ON artists (base_id, mbid) WHERE base_id IS NOT NULL;
CREATE UNIQUE INDEX recording_identity ON tracks (base_id, mbid) WHERE base_id IS NOT NULL;

CREATE TABLE user_artist_identities (
    artist_id int NOT NULL,
    user_id int NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    plays int NOT NULL,
    PRIMARY KEY (user_id, artist_id)
);

ALTER TABLE tracks ADD COLUMN lookup_retry_after timestamptz;
UPDATE tracks SET released = NULL WHERE mbid IS NULL AND released = 0;

CREATE TABLE user_recording_identities (
    track_id int NOT NULL,
    user_id int NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    plays int NOT NULL,
    PRIMARY KEY (track_id, user_id)
);
ALTER TABLE tracks ADD COLUMN facts_retry_after timestamptz;
-- Older rows may use a selected reissue's year as the recording's first release.
UPDATE tracks SET released = NULL WHERE mbid IS NOT NULL;
CREATE TABLE featured_avatar (
    singleton boolean PRIMARY KEY DEFAULT true CHECK (singleton),
    release_group text NOT NULL,
    avatar_hash text NOT NULL
);

-- The server iceberg starts with guild members and sums their artist plays.
CREATE INDEX user_artists_user_rank ON user_artists (user_id, artist_id) INCLUDE (plays);

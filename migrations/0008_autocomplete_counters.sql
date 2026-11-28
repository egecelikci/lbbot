-- Limit autocomplete to one account. Keep the mutable play counts out of these indexes.
CREATE INDEX user_albums_by_user ON user_albums (user_id);
CREATE INDEX user_tracks_by_user ON user_tracks (user_id);

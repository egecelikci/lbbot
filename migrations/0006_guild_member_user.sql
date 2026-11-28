ALTER TABLE guild_members
    ADD CONSTRAINT guild_members_user_fk
    FOREIGN KEY (user_id) REFERENCES users (id) ON DELETE CASCADE NOT VALID;

DELETE FROM guild_members AS member
WHERE NOT EXISTS (SELECT 1 FROM users WHERE id = member.user_id);

ALTER TABLE guild_members VALIDATE CONSTRAINT guild_members_user_fk;

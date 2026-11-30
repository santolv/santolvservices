ALTER TABLE notes.notes
    ADD COLUMN parent_id uuid,
    ADD FOREIGN KEY (owner_id, parent_id) REFERENCES notes.notes(owner_id, id)
        ON DELETE SET NULL (parent_id),
    ADD CHECK (parent_id IS DISTINCT FROM id);

CREATE INDEX notes_parent ON notes.notes (owner_id, parent_id);

CREATE TABLE notes.images (
    id uuid PRIMARY KEY,
    owner_id uuid NOT NULL,
    note_id uuid NOT NULL,
    media_type text NOT NULL,
    content bytea NOT NULL CHECK (octet_length(content) BETWEEN 1 AND 8388608),
    FOREIGN KEY (owner_id, note_id) REFERENCES notes.notes(owner_id, id) ON DELETE CASCADE
);

CREATE INDEX notes_images_note ON notes.images (owner_id, note_id);

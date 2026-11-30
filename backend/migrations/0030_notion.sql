CREATE SCHEMA notion;

CREATE TABLE notion.pages (
    id uuid PRIMARY KEY,
    owner_id uuid NOT NULL REFERENCES public.users(id) ON DELETE CASCADE,
    title text NOT NULL CHECK (char_length(title) BETWEEN 1 AND 200),
    content text NOT NULL CHECK (char_length(content) <= 50000),
    archived_at timestamptz,
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now(),
    parent_id uuid,
    source_note_id uuid,
    UNIQUE (owner_id, id),
    FOREIGN KEY (owner_id, parent_id) REFERENCES notion.pages(owner_id, id)
        ON DELETE SET NULL (parent_id),
    CHECK (parent_id IS DISTINCT FROM id)
);

CREATE INDEX notion_active_pages ON notion.pages (owner_id, created_at DESC, id DESC)
    WHERE archived_at IS NULL;
CREATE INDEX notion_archived_pages ON notion.pages (owner_id, created_at DESC, id DESC)
    WHERE archived_at IS NOT NULL;
CREATE INDEX notion_parent ON notion.pages (owner_id, parent_id);

CREATE TABLE notion.images (
    id uuid PRIMARY KEY,
    owner_id uuid NOT NULL,
    page_id uuid NOT NULL,
    media_type text NOT NULL,
    content bytea NOT NULL CHECK (octet_length(content) BETWEEN 1 AND 8388608),
    FOREIGN KEY (owner_id, page_id) REFERENCES notion.pages(owner_id, id) ON DELETE CASCADE
);

CREATE INDEX notion_images_page ON notion.images (owner_id, page_id);

-- Keep a one-time copy of the library already served by the block editor.
-- Preserve identifiers and bytes so Markdown links and image references remain valid.
INSERT INTO notion.pages (id, owner_id, title, content, archived_at, created_at, updated_at, parent_id, source_note_id)
    SELECT id, owner_id, title, content, archived_at, created_at, updated_at, parent_id, id
    FROM notes.notes;

INSERT INTO notion.images (id, owner_id, page_id, media_type, content)
    SELECT id, owner_id, note_id, media_type, content FROM notes.images;

-- Inherit the initial access policy for the copied library. The settings then evolve independently.
INSERT INTO public.service_settings (id, enabled)
    VALUES ('notion', coalesce((SELECT enabled FROM public.service_settings WHERE id = 'notes'), false));

INSERT INTO public.service_user_denials (user_id, service_id)
    SELECT user_id, 'notion' FROM public.service_user_denials WHERE service_id = 'notes';

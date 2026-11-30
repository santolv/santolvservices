ALTER TABLE public.nodes ADD COLUMN file_owner_id uuid REFERENCES public.users(id);

-- Drive keeps only the current version. The first upload audit identifies the creator
-- even when another person has since saved the document.
UPDATE public.nodes AS n SET file_owner_id = first_upload.actor
FROM (
    SELECT DISTINCT ON (target) target, actor
    FROM public.audit WHERE action = 'upload_completed' AND target IS NOT NULL
    ORDER BY target, id
) AS first_upload
WHERE n.kind = 'file' AND n.id = first_upload.target;

UPDATE public.nodes AS n SET file_owner_id = s.owner_id
FROM public.spaces AS s
WHERE n.kind = 'file' AND n.file_owner_id IS NULL AND s.id = n.space_id;

CREATE FUNCTION public.remember_drive_file_owner() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    UPDATE public.nodes SET file_owner_id = NEW.created_by
    WHERE id = NEW.node_id AND file_owner_id IS NULL AND kind = 'file';
    RETURN NEW;
END;
$$;

CREATE TRIGGER drive_file_owner_on_first_version
BEFORE INSERT ON public.versions FOR EACH ROW
EXECUTE FUNCTION public.remember_drive_file_owner();

CREATE FUNCTION public.protect_drive_file_owner() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    IF OLD.file_owner_id IS NOT NULL AND NEW.file_owner_id IS DISTINCT FROM OLD.file_owner_id THEN
        RAISE EXCEPTION 'Drive file ownership is permanent' USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END;
$$;

CREATE TRIGGER drive_file_owner_immutable
BEFORE UPDATE OF file_owner_id ON public.nodes FOR EACH ROW
EXECUTE FUNCTION public.protect_drive_file_owner();

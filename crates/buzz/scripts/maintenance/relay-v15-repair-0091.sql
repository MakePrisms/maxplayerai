-- Stand-ins for objects migration 0091 drops but this database never had
-- (they come from upstream 0009, which this relay's history did not apply).
-- Statement-level no-op triggers: 0091 drops all of them on the next relay start.
BEGIN;
SET LOCAL lock_timeout = '5s';
DO $$
DECLARE
  fn text;
  tr record;
BEGIN
  FOREACH fn IN ARRAY ARRAY['guard_nip_rs_watermark','guard_nip_rs_hard_delete','purge_soft_deleted_nip_rs',
                            'purge_soft_deleted_buzz_mesh_status','guard_event_mention_live'] LOOP
    IF NOT EXISTS (SELECT 1 FROM pg_proc WHERE proname = fn AND pronamespace = 'public'::regnamespace) THEN
      EXECUTE format('CREATE FUNCTION public.%I() RETURNS trigger LANGUAGE plpgsql AS $f$BEGIN RETURN NULL; END$f$', fn);
      RAISE NOTICE 'created stand-in function %', fn;
    END IF;
  END LOOP;
  FOR tr IN SELECT * FROM (VALUES
      ('trg_events_nip_rs_watermark','events','guard_nip_rs_watermark'),
      ('trg_events_guard_nip_rs_hard_delete','events','guard_nip_rs_hard_delete'),
      ('trg_events_purge_soft_deleted_nip_rs','events','purge_soft_deleted_nip_rs'),
      ('trg_events_purge_soft_deleted_buzz_mesh_status','events','purge_soft_deleted_buzz_mesh_status'),
      ('trg_event_mentions_require_live_event','event_mentions','guard_event_mention_live')) v(tg, tbl, fn) LOOP
    IF NOT EXISTS (SELECT 1 FROM pg_trigger WHERE tgname = tr.tg AND tgrelid = ('public.' || tr.tbl)::regclass) THEN
      EXECUTE format('CREATE TRIGGER %I AFTER INSERT ON public.%I FOR EACH STATEMENT EXECUTE FUNCTION public.%I()', tr.tg, tr.tbl, tr.fn);
      RAISE NOTICE 'created stand-in trigger % on %', tr.tg, tr.tbl;
    END IF;
  END LOOP;
END $$;
COMMIT;

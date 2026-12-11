import importlib.util, unittest
from unittest.mock import patch
from pathlib import Path
path = Path(__file__).resolve().parents[2] / 'src/assets/region_init.py'
spec = importlib.util.spec_from_file_location('region_init', path)
m = importlib.util.module_from_spec(spec)
spec.loader.exec_module(m)

class RegionGeometryTests(unittest.TestCase):

    def test_missing_column_requires_geometry_repair(self):
        with patch.object(m, 'has_geometry_column', return_value=False), patch.object(m, 'psql') as sql:
            self.assertTrue(m.needs_geometry_repair([], 'db', 'public', 'sys_region'))
            sql.assert_not_called()

    def test_null_geometry_requires_repair(self):
        with patch.object(m, 'has_geometry_column', return_value=True), patch.object(m, 'psql', return_value='t'):
            self.assertTrue(m.needs_geometry_repair([], 'db', 'public', 'sys_region'))

    def test_complete_geometry_does_not_require_repair(self):
        with patch.object(m, 'has_geometry_column', return_value=True), patch.object(m, 'psql', return_value='f'):
            self.assertFalse(m.needs_geometry_repair([], 'db', 'public', 'sys_region'))

    def test_status_does_not_mislabel_missing_geometry_as_only_missing_index(self):
        with patch.object(m, 'inspect'), patch.object(m, 'target', return_value=[]), patch.object(m, 'pending_targets', return_value=([], list(m.TARGETS))), patch.object(m, 'needs_geometry_repair', side_effect=[False, True]), patch.object(m, 'has_spatial_index', return_value=True):
            status = m.check('unused')
            self.assertEqual(['cl-base.public.sys_region'], status['geometryRepairs'])
            self.assertEqual([], status['indexRepairs'])
            self.assertFalse(status['initialized'])

    def test_index_only_run_never_reimports_or_repairs_geometry(self):
        with patch.object(m, 'inspect', return_value='0' * 64), patch.object(m, 'target', return_value=[]), patch.object(m, 'pending_targets', return_value=([], list(m.TARGETS))), patch.object(m, 'needs_geometry_repair', return_value=False), patch.object(m, 'ensure_spatial_index', return_value='ready'), patch.object(m, 'import_one') as imp, patch.object(m, 'repair_geometry') as repair:
            m.run('unused')
            imp.assert_not_called()
            repair.assert_not_called()

    def test_write_source_accepts_navicat_dump_without_sequence_ddl(self):
        import io, tempfile, zipfile
        sql = '\n'.join([
            'DROP TABLE IF EXISTS "t_sys_region";',
            'CREATE TABLE "t_sys_region" (',
            '  "id" int4 NOT NULL DEFAULT nextval(\'cl.sys_region_id_seq\'::regclass)',
            ');',
            'BEGIN;',
            'INSERT INTO "t_sys_region" VALUES (1);',
            'COMMIT;',
            'CREATE INDEX "idx" ON "t_sys_region" USING gist ("geom" "public"."gist_geometry_ops_2d");',
        ]) + '\n'
        base_sql = sql.replace('t_sys_region', 'sys_region').replace("'cl.sys_region_id_seq'", "'sys_region_id_seq'")
        with tempfile.NamedTemporaryFile(suffix='.zip') as tmp:
            with zipfile.ZipFile(tmp.name, 'w') as zf:
                zf.writestr('sys_region_full_biz_cl.sql', sql)
                zf.writestr('sys_region_full_base.sql', base_sql)
            out1 = io.BytesIO()
            m.write_source(out1, tmp.name, 'sys_region_full_biz_cl.sql', 'stage_a', 't_sys_region', '"public"')
            text1 = out1.getvalue().decode('utf-8')
            self.assertNotIn('DROP TABLE', text1)
            self.assertNotIn('BEGIN;', text1)
            self.assertIn("'stage_a.sys_region_id_seq'::regclass", text1)
            out2 = io.BytesIO()
            m.write_source(out2, tmp.name, 'sys_region_full_base.sql', 'stage_b', 'sys_region', '"public"')
            self.assertIn("'stage_b.sys_region_id_seq'::regclass", out2.getvalue().decode('utf-8'))

    def test_write_source_preserves_legacy_dump_with_sequence_ddl(self):
        import io, tempfile, zipfile
        sql = '\n'.join([
            'DROP SEQUENCE IF EXISTS "sys_region_id_seq";',
            'CREATE SEQUENCE "sys_region_id_seq" INCREMENT 1;',
            'DROP TABLE IF EXISTS "t_sys_region";',
            'CREATE TABLE "t_sys_region" ("id" int4 DEFAULT nextval(\'cl.sys_region_id_seq\'::regclass));',
            'BEGIN;',
            'INSERT INTO "t_sys_region" VALUES (1);',
            'COMMIT;',
        ]) + '\n'
        with tempfile.NamedTemporaryFile(suffix='.zip') as tmp:
            with zipfile.ZipFile(tmp.name, 'w') as zf:
                zf.writestr('sys_region_full_biz_cl.sql', sql)
            out = io.BytesIO()
            m.write_source(out, tmp.name, 'sys_region_full_biz_cl.sql', 'stage_c', 't_sys_region', '"public"')
            text = out.getvalue().decode('utf-8')
            self.assertNotIn('DROP SEQUENCE', text)
            self.assertIn('CREATE SEQUENCE IF NOT EXISTS "sys_region_id_seq"', text)
            self.assertIn("'stage_c.sys_region_id_seq'::regclass", text)
if __name__ == '__main__':
    unittest.main()

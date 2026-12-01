import importlib.util
from pathlib import Path
import tempfile
import unittest

spec = importlib.util.spec_from_file_location(
    'cache_roots', Path(__file__).with_name('lean-cache-import-roots.py'))
scanner = importlib.util.module_from_spec(spec)
spec.loader.exec_module(scanner)


class CacheRootsTests(unittest.TestCase):
    def test_nested_comments_and_import_modifiers(self):
        self.assertEqual(list(scanner.imports('''
/- import Fake.A /- nested -/ -/
public meta import all Mathlib.Data.BitVec -- comment
import Lean
''')), ['Mathlib.Data.BitVec', 'Lean'])

    def test_unsupported_import_is_not_silently_omitted(self):
        with self.assertRaisesRegex(ValueError, 'unsupported import syntax'):
            list(scanner.imports('import A B'))

    def test_first_party_closure_across_packages(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            project = root / 'project'
            project.mkdir()
            (root / 'Main.lean').write_text('import Project\nimport Mathlib.Data.BitVec\n')
            (project / 'Project.lean').write_text('import Helper\nimport Std\n')
            (root / 'Helper.lean').write_text('import Mathlib.Data.BitVec\nimport Mathlib.Data.List.Chain\n')
            self.assertEqual(scanner.cache_roots(['Main'], [root, project]),
                             ['Mathlib.Data.BitVec', 'Mathlib.Data.List.Chain'])

    def test_unresolved_import_fails(self):
        with self.assertRaisesRegex(ValueError, 'unresolved import'):
            scanner.cache_roots(['Missing'], [])

    def test_empty_output_would_fetch_everything(self):
        with self.assertRaisesRegex(ValueError, 'no cache roots'):
            scanner.cache_roots(['Lean'], [])


if __name__ == '__main__':
    unittest.main()

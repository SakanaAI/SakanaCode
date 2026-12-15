import importlib.util
import tempfile
import unittest
from pathlib import Path


MODULE_PATH = Path(__file__).resolve().parents[1] / "manage.py"
SPEC = importlib.util.spec_from_file_location("persona_memory_manage", MODULE_PATH)
manage = importlib.util.module_from_spec(SPEC)
assert SPEC.loader is not None
SPEC.loader.exec_module(manage)


class ManageTests(unittest.TestCase):
    def test_profile_paths_are_scoped_to_the_expected_roots(self):
        home = Path("/tmp/test-home")
        cwd = Path("/tmp/test-project")
        self.assertEqual(
            manage.profile_path("global", home=home), home / ".sakana" / "persona.md"
        )
        self.assertEqual(
            manage.profile_path("project", cwd=cwd), cwd / "PERSONA.md"
        )

    def test_remember_adds_to_memory_without_replacing_persona(self):
        current = "# Profile\n\n## Persona\n\nUse Japanese.\n\n## Memory\n\n- Existing note.\n"
        updated = manage.append_memory(current, "Prefer concise explanations.")
        self.assertIn("Use Japanese.", updated)
        self.assertIn("- Existing note.", updated)
        self.assertIn("- Prefer concise explanations.", updated)

    def test_remember_is_idempotent_for_an_existing_note(self):
        current = manage.append_memory("", "Use Japanese.")
        self.assertEqual(manage.append_memory(current, "Use Japanese."), current)

    def test_remember_does_not_confuse_substring_with_duplicate(self):
        current = manage.append_memory("", "Use Japanese.")
        updated = manage.append_memory(current, "Use")
        self.assertIn("- Use\n", updated)
        self.assertNotEqual(updated, current)

    def test_global_file_is_written_with_owner_only_permissions(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / ".sakana" / "persona.md"
            manage.atomic_write(path, manage.TEMPLATE, private=True)
            self.assertEqual(path.read_text(encoding="utf-8"), manage.TEMPLATE)
            self.assertEqual(path.stat().st_mode & 0o777, 0o600)

    def test_profile_size_limit_matches_the_middleware(self):
        with self.assertRaises(ValueError):
            manage._validate_size("x" * (manage.MAX_PROFILE_BYTES + 1))


if __name__ == "__main__":
    unittest.main()

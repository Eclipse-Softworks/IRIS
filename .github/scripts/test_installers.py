"""The installers as people start them: read from the web and run as text."""
from pathlib import Path
import shutil
import subprocess
import unittest

ROOT = Path(__file__).resolve().parents[2]


class Installers(unittest.TestCase):
    def test_the_windows_installer_runs_from_the_web(self):
        # `irm .. | iex` hands a byte order mark on, and then nothing is read
        # right. Without the mark every character has to be plain.
        raw = (ROOT / "installer/install.ps1").read_bytes()
        self.assertTrue(raw.startswith(b"#Requires"), raw[:12])
        self.assertTrue(raw.isascii())

    @unittest.skipUnless(shutil.which("powershell"), "needs Windows PowerShell")
    def test_windows_powershell_reads_it_as_a_script_with_options(self):
        script = (
            "$text = [IO.File]::ReadAllText('%s'); "
            "([scriptblock]::Create($text)).Ast.ParamBlock.Parameters.Name.VariablePath.UserPath"
            % (ROOT / "installer/install.ps1")
        )
        said = subprocess.run(["powershell", "-NoProfile", "-Command", script],
                              capture_output=True, text=True)
        self.assertEqual(said.returncode, 0, said.stderr)
        self.assertIn("Version", said.stdout.split())

    def test_the_release_page_installs_its_own_version(self):
        # Without a version the scripts take the latest finished release.
        text = (ROOT / ".github/workflows/release.yml").read_text(encoding="utf-8")
        lines = [line for line in text.splitlines() if "/installer/install." in line]
        self.assertEqual(len(lines), 2)
        for line in lines:
            self.assertRegex(line, r"--?[Vv]ersion \$\{TAG\}")


if __name__ == "__main__":
    unittest.main()

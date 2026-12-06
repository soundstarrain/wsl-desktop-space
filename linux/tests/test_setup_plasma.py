from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[2]
WIZARD = ROOT / "linux/setup/setup_plasma_ubuntu.sh"
SOURCE = WIZARD.read_text(encoding="utf-8")
INI_EDITOR = SOURCE.split(" <<'PY'\n", 1)[1].split("\nPY\n", 1)[0]

# Replace the Linux identity and TTY checks before entering the real wizard.
# Mutation entry points record commands in a test-owned audit file.
HARNESS = r"""
source linux/setup/setup_plasma_ubuntu.sh

id() {
  case "$1" in
    -u) printf '%s\n' "$test_uid" ;;
    -un)
      if (( test_uid == 0 )); then printf 'root\n'; else printf 'desktop\n'; fi
      ;;
    *) return 2 ;;
  esac
}

getent() {
  local account
  local -a rows=(
    'root:x:0:0::/root:/bin/bash'
    'daemon:x:999:999::/nonexistent:/bin/bash'
    'nobody:x:65534:65534::/nonexistent:/bin/bash'
    'nologin:x:1001:1001::/home/nologin:/usr/sbin/nologin'
    'wronghome:x:1002:1002::/root:/bin/bash'
    'desktop:x:1000:1000::/home/desktop:/bin/bash'
  )
  if [[ ${created_account:-} == newdesk ]]; then
    rows+=('newdesk:x:1003:1003::/home/newdesk:/bin/bash')
  fi
  for account in "${rows[@]}"; do
    if [[ -z "${2-}" || $account == "$2:"* ]]; then
      printf '%s\n' "$account"
      if [[ -n "${2-}" ]]; then return 0; fi
    fi
  done
  [[ -z "${2-}" ]]
}

grep() {
  # Run the same account enumeration on native Bash, Git Bash and WSL.
  [[ "$*" == '-Fxq -- /bin/bash /etc/shells' ]]
}
interactive_terminal() { return 0; }
ubuntu_wsl() { return 0; }

audit() { printf '%s\n' "$*" >> "$audit_file"; }
run_admin() {
  audit "$@"
  if [[ $1 == useradd ]]; then created_account=${!#}; fi
}
run_desktop() { audit "$@"; }
set_ini_key() { audit "$@"; }
sudo() { audit sudo "$@"; return 99; }
apt-get() { audit apt-get "$@"; return 99; }
loginctl() { audit loginctl "$@"; return 99; }
useradd() { audit useradd "$@"; return 99; }
passwd() { audit passwd "$@"; return 99; }
python3() { audit python3 "$@"; return 99; }

audit_file=$1
test_uid=$2
shift 2
main "$@"
"""


def bash_command():
    if sys.platform == "win32":
        if wsl := shutil.which("wsl.exe"):
            command = [wsl, "-d", "Ubuntu-26.04", "--exec", "bash"]
            probe = subprocess.run(
                [*command, "-n", WIZARD.relative_to(ROOT).as_posix()],
                cwd=ROOT,
                capture_output=True,
                timeout=30,
            )
            if probe.returncode == 0:
                return command
        candidates = [
            Path(r"C:\Program Files\Git\bin\bash.exe"),
            Path(r"C:\Program Files (x86)\Git\bin\bash.exe"),
        ]
        if git := shutil.which("git.exe"):
            candidates.append(Path(git).resolve().parents[1] / "bin/bash.exe")
        for candidate in candidates:
            if candidate.is_file():
                return [str(candidate)]
    if bash := shutil.which("bash"):
        return [bash]
    raise RuntimeError("These tests require Bash or WSL Ubuntu-26.04.")


class SetupPlasmaTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.bash = bash_command()

    def run_wizard(self, root, *args, answers=""):
        # The relative file name works on Windows drives shared with WSL.
        # Bash reads the harness from -c, leaving stdin for real confirmation reads.
        with tempfile.TemporaryDirectory(dir=ROOT) as sandbox:
            audit_file = Path(sandbox) / "changes"
            result = subprocess.run(
                [
                    *self.bash, "-c", HARNESS, "test-setup", audit_file.relative_to(ROOT).as_posix(),
                    "0" if root else "1000", *args,
                ],
                input=answers.encode("utf-8"),
                cwd=ROOT,
                capture_output=True,
                timeout=30,
            )
            log = audit_file.read_text(encoding="utf-8").splitlines() if audit_file.exists() else []
            self.assertEqual(list(Path(sandbox).iterdir()), [audit_file] if log else [])
        stdout = result.stdout.decode("utf-8")
        stderr = result.stderr.decode("utf-8", errors="replace")
        self.assertEqual(result.returncode, 0, stdout + stderr)
        return stdout, stderr, log

    def test_dry_run_no_writes(self):
        for root in (False, True):
            for user in ((), ("--desktop-user", "newdesk")):
                with self.subTest(root=root, user=user):
                    stdout, stderr, log = self.run_wizard(root, "--dry-run", *user, answers="y\n" * 8)
                    self.assertEqual(log, [])
                    self.assertNotIn("[y/N]", stderr)
                    self.assertIn("Dry run: no changes applied.", stdout)
                    for step in range(1, 8):
                        self.assertIn(f"[{step}/7]", stdout)
                    self.assertNotIn("/root/.config", stdout)

    def test_root_reports_user_selection(self):
        stdout, _, log = self.run_wizard(True, "--dry-run")
        self.assertEqual(log, [])
        self.assertIn("Root login detected.", stdout)
        self.assertIn("desktop (UID 1000, home /home/desktop, shell /bin/bash)", stdout)
        self.assertIn("[1/7] Desktop user selection: desktop (existing", stdout)
        self.assertNotIn("/home/nologin", stdout)
        self.assertNotIn("wronghome", stdout)
        self.assertNotIn("daemon (UID", stdout)
        self.assertNotIn("nobody (UID", stdout)
        self.assertIn('user = "desktop"', stdout)
        self.assertIn("accepts an existing desktop user or a new account name", stdout)
        planned, _, _ = self.run_wizard(True, "--desktop-user", "newdesk", "--dry-run")
        self.assertIn("create newdesk with a home and sudo group membership", planned)
        self.assertIn("/home/newdesk/.config/kwinrc", planned)

    def test_cancelling_each_operation_is_safe(self):
        stdout, stderr, log = self.run_wizard(True, "--desktop-user", "desktop", answers="n\n" * 7)
        self.assertEqual(log, [])
        self.assertIn("Skipped (no desktop user selected)", stdout)
        self.assertEqual(stderr.count("[y/N]"), 4)  # User, systemd, packages and hints

        _, stderr, log = self.run_wizard(True, "--desktop-user", "desktop", answers="y\n" + "n\n" * 6)
        self.assertEqual(log, [])
        self.assertEqual(stderr.count("[y/N]"), 7)

        _, stderr, log = self.run_wizard(True, "--desktop-user", "newdesk", answers="n\n" * 4)
        self.assertIn("Create newdesk", stderr)
        self.assertEqual(log, [])

        _, stderr, log = self.run_wizard(True, "--desktop-user", "newdesk", answers="y\n" + "n\n" * 6)
        self.assertEqual(stderr.count("[y/N]"), 7)
        self.assertEqual(log, [
            "useradd --create-home --base-dir /home --shell /bin/bash "
            "--groups sudo --key UID_MIN=1000 --key UID_MAX=65533 -- newdesk",
            "passwd -- newdesk",
        ])

        # Declining one step must leave the other operations independently selectable.
        operations = {
            2: "/etc/wsl.conf boot systemd true",
            3: "loginctl enable-linger desktop",
            4: "/etc/wsl.conf user default desktop",
            5: "apt-get update",
            6: "/home/desktop/.config/kwinrc Wayland InputMethod[$e]",
        }
        for declined in range(2, 8):
            with self.subTest(declined=declined):
                answers = "".join("n\n" if step == declined else "y\n" for step in range(1, 8))
                stdout, _, log = self.run_wizard(True, "--desktop-user", "desktop", answers=answers)
                for step, operation in operations.items():
                    self.assertEqual(any(line.startswith(operation) for line in log), declined != step)
                self.assertEqual("XKB_CONFIG_EXTRA_PATH" in stdout, declined != 7)

        _, stderr, log = self.run_wizard(True, "--desktop-user", "desktop")
        self.assertEqual(log, [])
        self.assertIn("[7/7]", stderr)

    def test_atomic_config_edit_preserves_unrelated_keys(self):
        cases = (
            (
                "wsl.conf", "boot", "systemd", "true",
                b"# WSL options\r\n[boot] ; keep\r\ncommand=/bin/true\r\nsystemd = false ; keep\r\n"
                b"[network]\r\nhostname=testing\r\n[autofs]\r\nenabled=true",
                b"# WSL options\r\n[boot] ; keep\r\ncommand=/bin/true\r\nsystemd = true ; keep\r\n"
                b"[network]\r\nhostname=testing\r\n[autofs]\r\nenabled=true",
            ),
            (
                "kwinrc", "Wayland", "InputMethod[$e]", "/usr/share/applications/org.fcitx.Fcitx5.desktop",
                b"# KDE settings\n[Wayland]\nInputMethod=old\nOther=keep\n[Wayland][Nested]\nInputMethod=keep\n",
                b"# KDE settings\n[Wayland]\nInputMethod[$e]=/usr/share/applications/org.fcitx.Fcitx5.desktop\n"
                b"Other=keep\n[Wayland][Nested]\nInputMethod=keep\n",
            ),
        )
        with tempfile.TemporaryDirectory() as sandbox:
            for name, section, key, value, original, expected in cases:
                with self.subTest(name=name):
                    path = Path(sandbox) / name
                    path.write_bytes(original)
                    args = [sys.executable, "-I", "-c", INI_EDITOR, str(path), section, key, value]
                    result = subprocess.run(args, capture_output=True)
                    self.assertEqual(result.returncode, 0, result.stderr)
                    self.assertEqual(path.read_bytes(), expected)
                    mtime = path.stat().st_mtime_ns
                    subprocess.run(args, check=True, capture_output=True)
                    self.assertEqual(path.stat().st_mtime_ns, mtime)

                    fail_replace = (
                        "from unittest.mock import patch\n"
                        "with patch('os.replace', side_effect=OSError('simulated replace failure')):\n"
                        "    exec(compile(sys.argv.pop(1), '<editor>', 'exec'))\n"
                    )
                    result = subprocess.run(
                        [sys.executable, "-I", "-c", "import sys\n" + fail_replace, INI_EDITOR,
                         str(path), section, key, "different"],
                        capture_output=True,
                    )
                    self.assertNotEqual(result.returncode, 0)
                    self.assertIn(b"simulated replace failure", result.stderr)
                    self.assertEqual(path.read_bytes(), expected)
                    self.assertEqual(list(path.parent.glob(f".{name}.*")), [])


if __name__ == "__main__":
    unittest.main()

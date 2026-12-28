"""The busybox runner survives a guest that stops in the middle of a character."""
from pathlib import Path
import subprocess
import sys
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import linux_other_test as other


class ConsoleTests(unittest.TestCase):
    def popen(self, script):
        return other.ConsolePopen(
            script, shell=True, stdout=subprocess.PIPE, stderr=subprocess.STDOUT
        )

    def test_half_a_character_at_the_end_is_replaced(self):
        out, _ = self.popen(r"printf 'panicked at \342'").communicate(timeout=10)
        self.assertEqual(out.decode(), "panicked at \ufffd")

    def test_and_so_it_is_when_the_case_times_out(self):
        proc = self.popen(r"printf 'boot \342'; exec sleep 30")
        try:
            with self.assertRaises(subprocess.TimeoutExpired) as caught:
                proc.communicate(timeout=1)
            self.assertEqual(caught.exception.stdout.decode(), "boot \ufffd")
        finally:
            proc.kill()
            proc.communicate()

    def test_whole_characters_come_through_untouched(self):
        out, _ = self.popen("printf 'a — b'").communicate(timeout=10)
        self.assertEqual(out.decode(), "a — b")


if __name__ == "__main__":
    unittest.main()

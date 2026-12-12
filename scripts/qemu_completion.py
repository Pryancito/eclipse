"""Use guest exit markers instead of shell prompts to delimit QEMU test cases."""
import codecs
import os
import re
import shlex
import signal
import subprocess
import time
import uuid


# The guest shell's prompt, and how long a case may wait for it to come back
# before being typed anyway.
#
# A case must not be typed between the previous case's exit and the shell's
# return to its interactive read: the shell sets the console's termios there,
# and that set DISCARDS whatever is already queued on the serial line. The
# command then loses its leading bytes and the shell runs the tail, which is
# some suffix of a path and so "not found" -- an exit 127 that reads exactly
# like a missing binary. Measured in QEMU riscv64 (this container,
# 2026-11-05), 4 cases of 415:
#
#   Test 72: /libc-test/src/functional/string_strchr-static.exe
#   /libc-test/src/functional/string_strchr-static./ # exe; printf '\n__ZCORE...
#   sh: exe: not found
#     FAILED (0.196s, guest exit=127)
#
# The marker that ends a case is printed by `printf`, before the shell gets
# that far, so the marker alone is not permission to type the next one.
#
# The prompt is only usable as that permission if we can SEE it when it is
# printed. The submodule's console reader is line-buffered and `/ # ` carries
# no newline, so with it the prompt surfaced only when the next line arrived;
# `CompletionRunner.proc_reader` hands over every byte as it comes instead. A
# runner that knows the guest has a shell (`scripts/linux_libc_test.py` does)
# turns `prompt_sync` on and may point `prompt_pattern` at a prompt of its own.
PROMPT = re.compile(r"/ # ")
PROMPT_WAIT = 5.0


def exit_code(output, marker):
    # The guest's console ends the marker line in "\r\r\n" (measured on the
    # x86_64 serial console, 2026-11-05): one "\r" is not enough, and with
    # `\r?$` no baremetal case ever completed -- every one was a TIMEOUT.
    # The newline itself is required: the console is read as it arrives, not
    # by lines, so `...:1` may be all there is of a `...:127` so far.
    match = re.search(r"(?m)^" + re.escape(marker) + r":(\d+)\r*\n", output)
    return int(match[1]) if match else None


def completion_runner(base, statuses):
    class CompletionRunner(base):
        # Whether this console is known to show a shell prompt, and so whether
        # a case may only be typed once that prompt is back (see `PROMPT`). The
        # runner that waits for the prompt at boot sets it; a console that has
        # no prompt at all leaves it False, where waiting could only burn the
        # budget for nothing.
        prompt_sync = False
        # What a prompt looks like on this console. Overridden by a runner that
        # has given the guest a newline-terminated one.
        prompt_pattern = PROMPT

        def run_qemu(self):
            """Start the guest with an empty console buffer, and nothing else.

            The submodule's `run_qemu` sleeps 5 s, types a newline and then
            empties the buffer until it stays empty for 0.1 s: on a guest that
            boots in about that time (riscv64) the boot is thrown away, and
            whoever waits for the prompt or for init's last word afterwards
            waits for something already printed. Whoever needs the boot to be
            over waits for it in the console, which this keeps whole."""
            self.zcore_proc = subprocess.Popen(
                self.run_cmdline(),
                shell=True,
                stdin=subprocess.PIPE,
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
                start_new_session=True,
            )
            with self.lk:
                self.output = ""
            self._start_reader()

        def proc_reader(self):
            """Append the guest's console to `output` as it arrives.

            Not by lines, as the submodule's reader does: the shell's prompt
            (`/ # `) ends in no newline, and a line-buffered reader holds it
            back until the guest prints another line, which an idle shell
            never does. `Linux Libc Test Baremetal (riscv64)` failed that way
            22 times between 2026-12-01 and 2026-12-10, master among them:
            the kernel's tty echoed the newlines typed at the guest before its
            shell was up, the shell's termios set discarded them, and the
            prompt it printed then was never followed by anything -- "no
            guest prompt within 300s", with a console of one empty line."""
            fd = self.zcore_proc.stdout.fileno()
            decoder = codecs.getincrementaldecoder("utf-8")(errors="replace")
            while not self.thread_stop_flag:
                try:
                    chunk = os.read(fd, 4096)
                except OSError:
                    break
                text = decoder.decode(chunk, final=not chunk)
                if text:
                    with self.lk:
                        self.output += text
                if not chunk:
                    break

        def await_prompt(self):
            """Block until the guest shell's prompt is on screen, then clear
            the console buffer. Returns whether it was seen; a console that
            does not show one within `PROMPT_WAIT` is typed at anyway, which
            is what every run did before this existed."""
            start = time.monotonic()
            while time.monotonic() - start < PROMPT_WAIT:
                with self.lk:
                    seen = self.prompt_pattern.search(self.output) is not None
                if seen or self.zcore_proc.poll() is not None:
                    break
                time.sleep(0.005)
            with self.lk:
                seen = self.prompt_pattern.search(self.output) is not None
                if seen:
                    self.output = ""
            # Not seen means something went wrong -- a guest that died owes us
            # its last words, and clearing the buffer here would throw away
            # the panic that explains the case about to be reported. Measured:
            # a kernel that died between two cases reported the next one as a
            # bare BrokenPipeError with no console output at all.
            return seen

        def guest_command(self, name):
            """What is typed at the guest shell for case `name`: its path,
            quoted. A subclass that has to run a case some other way (as
            another user, say) overrides this and keeps the marker below."""
            return shlex.quote(name)

        def classified_output(self, output):
            """The part of a case's console window that `check_output` is to
            classify; all of it, by default. A subclass overrides this, not
            `check_output`: the submodule's `LinuxTestRunner` defines its own
            `check_output` on top of whatever `TestRunner` is, so a
            `check_output` here is never called."""
            return output

        def report_dead_guest(self):
            """The guest is gone -- it died on, or between, earlier cases.
            Report this one as failed WITH whatever it left on the console and
            let the run carry on to its summary: a `BrokenPipeError` out of
            `run_one` takes down the whole run and prints no console output at
            all, so the panic that caused it is nowhere to be found (measured
            on riscv64, a kernel that died between cases 11 and 12)."""
            with self.lk:
                output = self.output
                self.output = ""
            self.logger.println(output)
            self.logger.println(f"  {statuses.FAILED.name} (the guest is no longer running)\n")
            return statuses.FAILED

        def run_one(self, name, fast=False, timeout=10):
            marker = "__ZCORE_DONE_" + uuid.uuid4().hex
            # The echoed command contains the marker, but only printf produces
            # a complete marker line with the actual command's exit status.
            command = self.guest_command(name) + "; printf '\\n" + marker + ":%s\\n' \"$?\"\n"
            if self.zcore_proc.poll() is not None:
                return self.report_dead_guest()
            if self.prompt_sync:
                self.await_prompt()
            else:
                with self.lk:
                    self.output = ""
            start = time.monotonic()
            try:
                self.zcore_proc.stdin.write(command.encode())
                self.zcore_proc.stdin.flush()
            except (BrokenPipeError, ValueError):
                return self.report_dead_guest()
            code = None
            while time.monotonic() - start < timeout:
                with self.lk:
                    output = self.output
                code = exit_code(output, marker)
                if code is not None or self.zcore_proc.poll() is not None:
                    break
                time.sleep(0.01)
            with self.lk:
                output = self.output
                self.output = ""
            if code is None:
                status = statuses.TIMEOUT if self.zcore_proc.poll() is None else statuses.FAILED
            elif code != 0:
                status = statuses.FAILED
            else:
                status = self.check_output(self.classified_output(output))
            if status != statuses.OK or not fast:
                self.logger.println(output)
            else:
                self.logger.println_file_only(output)
            self.logger.println(f"  {status.name} ({time.monotonic() - start:.3f}s, guest exit={code})\n")
            return status

        def stop_qemu(self):
            # Unblock the reader before joining it; the original order could
            # leave a reader from the old process alive after a QEMU restart.
            self.thread_stop_flag = True
            if self.zcore_proc.poll() is None:
                os.killpg(os.getpgid(self.zcore_proc.pid), signal.SIGTERM)
                try:
                    self.zcore_proc.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    os.killpg(os.getpgid(self.zcore_proc.pid), signal.SIGKILL)
                    self.zcore_proc.wait()
            self.receiver_thread.join(timeout=5)
            if self.receiver_thread.is_alive():
                raise RuntimeError("QEMU output reader did not stop")
            self.thread_stop_flag = False

    return CompletionRunner

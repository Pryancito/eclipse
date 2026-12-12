import importlib.util
import io
from pathlib import Path
import unittest

spec = importlib.util.spec_from_file_location("zircon_runner", Path(__file__).parents[1] / "zircon_core_test.py")
runner = importlib.util.module_from_spec(spec)
spec.loader.exec_module(runner)

outcomes, unmet, verdict = runner.outcomes, runner.unmet, runner.verdict
triage, platform_entries, summary_line = runner.triage, runner.platform_entries, runner.summary_line

HARDWARE = {"Property.RegisterFsNoncanonical": "QEMU TCG lets the non-canonical WRFSBASE through"}


class SiftingTheGuestLog(unittest.TestCase):
    """The driver no longer holds a run's output in memory: a whole-suite run
    at `LOG=info` is gigabytes, and the host killed the driver for memory
    before it could give a verdict. What the verdict reads is kept; the
    kernel's own log is not; and the last lines come back for the human."""

    def test_only_the_markers_the_listing_and_the_exit_line_are_kept(self):
        import io
        guest = (
            b"\x1b[37m[1970-01-01 00:00:00 INFO zircon_syscall] channel.write\n"
            b"C11ThreadTest\n"
            b"  .SelfDetachAndFree\n"
            b"[ RUN      ] A.One\n"
            b"[       OK ] A.One (1 ms)\n"
            b"[ RUN      ] A.Two\n"
            b"[  SKIPPED ] A.Two (0 ms)\n"
            b"[ RUN      ] A.Three\n"
            b"[  FAILED  ] A.Three (0 ms)\n"
            b"[----------] 3 tests from A (1 ms total)\n"
            b"*** Exit status -1028 ***\n"
            b"Process exited, executing poweroff\n"
        )
        kept, tail = runner.sift(io.BytesIO(guest), tail=2)
        self.assertNotIn("channel.write", kept)
        self.assertEqual(runner.discovered_tests(kept), ["C11ThreadTest.SelfDetachAndFree"])
        self.assertEqual(outcomes(kept), {"A.One": "OK", "A.Two": "SKIPPED", "A.Three": "FAILED"})
        self.assertIn("*** Exit status -1028 ***", kept)
        self.assertEqual(tail, "*** Exit status -1028 ***\nProcess exited, executing poweroff\n")

    def test_a_serial_console_ends_its_lines_with_crlf_and_the_listing_still_counts(self):
        guest = (
            b"[  0.1 INFO 0 0:0 zcore] kernel noise\r\n"
            b"Timer\r\n"
            b"  .Basic\r\n"
            b"[ RUN      ] Timer.Basic\r\n"
            b"[       OK ] Timer.Basic (1 ms)\r\n"
            b"*** Exit status 0 ***\r\n"
        )
        kept, _ = runner.sift(io.BytesIO(guest))
        self.assertEqual(runner.discovered_tests(kept), ["Timer.Basic"])
        self.assertEqual(outcomes(kept), {"Timer.Basic": "OK"})
        self.assertEqual(runner.verdict("-l", kept, [], 0, False)[0], "OK")


class PerTestOutcomes(unittest.TestCase):
    def test_a_passing_case_is_met_and_a_missing_one_is_not(self):
        output = "[ RUN      ] Suite.Case\n[       OK ] Suite.Case (0 ms)\n*** Exit status 0 ***"
        self.assertEqual(runner.outcomes(output), {"Suite.Case": "OK"})
        self.assertEqual(runner.unmet(["Suite.Case"], runner.outcomes(output)), [])
        self.assertEqual(runner.unmet(["Suite.Missing"], runner.outcomes(output)), ["Suite.Missing"])

    def test_a_runtime_skip_counts_as_met(self):
        output = "[ RUN      ] Suite.Case\n[  SKIPPED ] Suite.Case (0 ms)\n"
        self.assertEqual(runner.outcomes(output), {"Suite.Case": "SKIPPED"})
        self.assertEqual(runner.unmet(["Suite.Case"], runner.outcomes(output)), [])

    def test_a_failure_is_not_met(self):
        output = "[ RUN      ] Suite.Case\n[  FAILED  ] Suite.Case (0 ms)\n"
        self.assertEqual(runner.outcomes(output), {"Suite.Case": "FAILED"})
        self.assertEqual(runner.unmet(["Suite.Case"], runner.outcomes(output)), ["Suite.Case"])

    def test_a_case_that_killed_the_process_is_named_as_such(self):
        """The one outcome worth its own word: started, never reported."""
        output = "[ RUN      ] Suite.Dies\n*** Exit status -1028 ***"
        self.assertEqual(runner.outcomes(output), {"Suite.Dies": "DID-NOT-FINISH"})
        self.assertEqual(runner.unmet(["Suite.Dies"], runner.outcomes(output)), ["Suite.Dies"])

    def test_a_case_never_started_is_unmet_without_an_outcome(self):
        self.assertEqual(runner.outcomes(""), {})
        self.assertEqual(runner.unmet(["Suite.Case"], {}), ["Suite.Case"])

    def test_a_verdict_whose_run_line_was_spliced_still_counts(self):
        """Six harts share one serial line, and a `[ RUN ]` line comes out
        spliced now and then; the case's own verdict, with its timing, is
        the result."""
        output = "[ RUN      ] Suite.A\n[       OK ] Suite.A (1 ms)\n[ RUN   [  0.1 WARN kernel] noise\n[       OK ] Suite.B (844 ms)\n"
        self.assertEqual(runner.outcomes(output), {"Suite.A": "OK", "Suite.B": "OK"})
        self.assertEqual(runner.unmet(["Suite.A", "Suite.B"], runner.outcomes(output)), [])

    def test_a_verdict_line_the_kernel_cut_in_two_is_put_back_together(self):
        """Six harts, one serial: a kernel log line lands in the middle of a
        gtest line and the gtest line goes on after it. The verdict reads the
        two halves as one (CI on 2150924: `Threads.ProcessStartOnSecondThread`
        had its `[ OK ]` cut and was DID-NOT-FINISH with 1002 cases passed)."""
        kernel = b"\x1b[37m[ 12.345678 \x1b[93mWARN \x1b[m \x1b[37m3 0:0 zircon_syscall]\x1b[m \x1b[33mnoise\x1b[m\r\n"
        stream = [
            b"[ RUN      ] Threads.ProcessStartOnSecondThread\r\n",
            b"[       OK ] Threads.ProcessStart" + kernel,
            b"OnSecondThread (1 ms)\r\n",
            b"[ RUN      ] Thr" + kernel,
            kernel,
            b"eads.Next\r\n",
            b"[  FAILED  ] Threads.Next (2 ms)\r\n",
            b"[ RUN      ] Suite.Cut" + kernel,
        ]
        text, _ = runner.sift(iter(stream))
        self.assertEqual(
            runner.outcomes(text),
            {"Threads.ProcessStartOnSecondThread": "OK", "Threads.Next": "FAILED", "Suite.Cut": "DID-NOT-FINISH"},
        )

    def test_a_kernel_line_on_its_own_is_not_kept(self):
        """The kernel's own lines go to the log on disk, not to the verdict,
        and a whole one does not glue itself to anything."""
        kernel = b"\x1b[37m[  0.132603 \x1b[93mWARN \x1b[m \x1b[37m0 0:0 kernel_hal]\x1b[m \x1b[33m[tsc] ok\x1b[m\r\n"
        stream = [b"[ RUN      ] A.B\r\n", kernel, b"[       OK ] A.B (0 ms)\r\n"]
        text, tail = runner.sift(iter(stream))
        self.assertEqual(runner.outcomes(text), {"A.B": "OK"})
        self.assertIn("[tsc] ok", tail)

    def test_the_summary_tally_is_not_what_decides(self):
        """A run sweeps up tests nobody asked for, so the guest's own total and
        its `[  FAILED  ]` lines cannot be the verdict: only the requested
        names are."""
        output = (
            "[ RUN      ] Asked.Case\n[       OK ] Asked.Case (0 ms)\n"
            "[ RUN      ] Unasked.Case\n[  FAILED  ] Unasked.Case (0 ms)\n"
            "[==========] 2 tests from 2 test cases ran (0 ms total).\n"
            "[  FAILED  ] 1 test, listed below:\n[  FAILED  ] Unasked.Case\n"
        )
        self.assertEqual(runner.unmet(["Asked.Case"], runner.outcomes(output)), [])


class Verdict(unittest.TestCase):
    PASSES = (
        "[ RUN      ] A.One\n[       OK ] A.One (1 ms)\n"
        "[ RUN      ] A.Two\n[       OK ] A.Two (1 ms)\n"
    )

    def test_a_killed_run_still_counts_what_came_back(self):
        """The bug this covers: a run the timeout killed reported every
        requested test `NOT-RUN` and `0/N passed`, with the whole log in hand.
        A kill says the run did not finish, not that nothing ran."""
        status, results, missing = verdict(
            "*", self.PASSES + "[ RUN      ] A.Hangs\n", ["A.One", "A.Two", "A.Hangs"], -9, True
        )
        self.assertEqual(status, "TIMEOUT")
        self.assertEqual(missing, ["A.Hangs"])
        self.assertEqual(results["A.One"], "OK")
        self.assertEqual(results["A.Hangs"], "DID-NOT-FINISH")

    def test_a_clean_run_with_everything_met_is_ok(self):
        status, _, missing = verdict("*", self.PASSES, ["A.One", "A.Two"], 0, False)
        self.assertEqual((status, missing), ("OK", []))

    def test_a_clean_run_is_not_ok_if_the_guest_exited_badly(self):
        """Both halves of the guard: a run can meet every name it was asked
        for and still have taken the whole process down afterwards."""
        status, _, missing = verdict("*", self.PASSES, ["A.One", "A.Two"], 1, False)
        self.assertEqual((status, missing), ("FAILED", []))
        status, _, missing = verdict("*", self.PASSES, ["A.One", "A.Three"], 0, False)
        self.assertEqual((status, missing), ("FAILED", ["A.Three"]))

    def test_the_listing_pass_is_judged_by_the_catalog_and_the_exit_line(self):
        listing = "startup\nSuite\n  .One\n*** Exit status 0 ***"
        self.assertEqual(verdict("-l", listing, [], 0, False)[0], "OK")
        # A catalog that came back empty, or a boot that did not reach the exit
        # line, is not a listing however clean the exit code looks.
        self.assertEqual(verdict("-l", "*** Exit status 0 ***", [], 0, False)[0], "FAILED")
        self.assertEqual(verdict("-l", "startup\nSuite\n  .One\n", [], 0, False)[0], "FAILED")
        self.assertEqual(verdict("-l", listing, [], 0, True)[0], "TIMEOUT")


class NeedsHardware(unittest.TestCase):
    """A case measured to be unreachable on an emulated CPU is neither run nor
    skipped quietly: it keeps its name, its reason and its own number."""

    catalog = ["Property.RegisterFs", "Property.RegisterFsNoncanonical"]

    def triage(self, include_skipped=False):
        return triage(self.catalog, ["*"], {"Property.RegisterFs": None}, HARDWARE, [], include_skipped)

    def test_it_is_never_asked_of_the_guest_and_never_counted_as_passed(self):
        selected, skipped, needs_hardware = self.triage()
        self.assertEqual(selected, ["Property.RegisterFs"])
        self.assertEqual(needs_hardware, HARDWARE)
        self.assertNotIn("Property.RegisterFsNoncanonical", skipped)

    def test_the_reason_travels_with_the_name(self):
        _, _, needs_hardware = self.triage()
        self.assertIn("WRFSBASE", needs_hardware["Property.RegisterFsNoncanonical"])

    def test_debugging_can_still_opt_into_running_it(self):
        selected, _, needs_hardware = self.triage(include_skipped=True)
        self.assertEqual(selected, self.catalog)
        self.assertEqual(needs_hardware, {})

    def test_it_is_not_swallowed_by_the_unclassified_bucket(self):
        """Without the category it was one more `Not yet classified` line, which
        reads as `we have not looked at it` rather than `it cannot run here`."""
        _, skipped, needs_hardware = triage(self.catalog, ["*"], {}, {}, [], False)
        self.assertEqual(skipped["Property.RegisterFsNoncanonical"], runner.UNCLASSIFIED)
        self.assertEqual(needs_hardware, {})

    def test_the_summary_line_gives_it_its_own_number(self):
        line = summary_line(5, 20, 1, 0, 3, 1, "target/test-logs")
        self.assertIn("5/20 requested tests passed", line)
        self.assertIn("1 not run for lack of hardware", line)

    def test_an_entry_only_applies_to_the_platforms_it_names(self):
        entries = [{"test": "Suite.Case", "platforms": ["x86_64-bare"], "reason": "why"}]
        self.assertEqual(platform_entries(entries, "x86_64-bare"), {"Suite.Case": "why"})
        self.assertEqual(platform_entries(entries, "x86_64-libos"), {})
        self.assertEqual(platform_entries([], "x86_64-bare"), {})


class GuestFilters(unittest.TestCase):
    def test_one_wildcard_per_test_case_and_in_the_order_asked(self):
        self.assertEqual(
            runner.guest_filters(["FifoTest.One", "SocketTest.*", "FifoTest.Two"]),
            ["FifoTest.*", "SocketTest.*"],
        )

    def test_a_pattern_with_no_literal_test_case_asks_for_everything(self):
        """`*` cannot be narrowed, and half a wildcard would silently drop the
        tests it does not cover."""
        self.assertEqual(runner.guest_filters(["*"]), ["*"])
        self.assertEqual(runner.guest_filters(["Port*.Cancel*"]), ["*"])
        self.assertEqual(runner.guest_filters(["FifoTest.One", "*"]), ["*"])

    def test_the_groups_this_driver_ships_all_resolve(self):
        for name, selection in runner.GROUPS.items():
            filters = runner.guest_filters(selection.split(","))
            self.assertTrue(filters, name)
            for pattern in filters:
                option = "--gtest_filter=" + pattern
                self.assertLessEqual(len(option), runner.MAX_OPTION_VALUE, f"{name}: {option}")

    def test_a_case_that_never_finishes_is_kept_out_of_its_suite_s_run(self):
        """gtest's `POSITIVE-NEGATIVE` form, with the loader's comma for the
        colon that cannot travel through the kernel's command line."""
        keep_out = ["Threads.ThreadLocalRegisterState", "Threads.X86AcFlagUserCopy"]
        self.assertEqual(
            runner.guest_filters(["Threads.One", "FifoTest.*"], keep_out),
            ["Threads.*,-Threads.ThreadLocalRegisterState,Threads.X86AcFlagUserCopy", "FifoTest.*"],
        )
        self.assertEqual(runner.guest_filters(["*"], keep_out), ["*,-" + ",".join(keep_out)])
        self.assertEqual(runner.guest_filters(["FifoTest.*"], keep_out), ["FifoTest.*"])

    def test_port_stress_is_one_run_and_ipc_port_is_one_per_test_case(self):
        self.assertEqual(runner.guest_filters(runner.GROUPS["port-stress"].split(",")), ["PortStressTest.*"])
        self.assertIn("FifoTest.*", runner.guest_filters(runner.GROUPS["ipc-port"].split(",")))


class HangingCases(unittest.TestCase):
    """A case that never finishes in the guest costs the rest of its suite's
    run (gtest shuffles, so everything after it in the boot is lost): it is
    skipped even when the known failures are opted into, and the only way to
    run it is to ask for it by its full name."""

    catalog = ["Threads.Good", "Threads.Hangs"]
    hangs = {"Threads.Hangs": "never comes back from a suspended syscall"}

    def test_it_is_skipped_with_its_reason(self):
        selected, skipped, _ = triage(self.catalog, ["*"], {}, {}, ["*"], False, self.hangs)
        self.assertEqual(selected, ["Threads.Good"])
        self.assertEqual(skipped, self.hangs)

    def test_opting_into_the_known_failures_does_not_run_it(self):
        selected, skipped, _ = triage(self.catalog, ["Threads.*"], {}, {}, ["*"], True, self.hangs)
        self.assertEqual(selected, ["Threads.Good"])
        self.assertEqual(skipped, self.hangs)

    def test_naming_it_in_full_does(self):
        selected, skipped, _ = triage(self.catalog, ["Threads.Hangs"], {}, {}, ["*"], True, self.hangs)
        self.assertEqual(selected, ["Threads.Hangs"])
        self.assertEqual(skipped, {})

    def test_a_hang_entry_may_be_a_pattern_so_the_guest_option_stays_short(self):
        hangs = {"Threads.Ha*": "cut short"}
        selected, skipped, _ = triage(self.catalog, ["*"], {}, {}, ["*"], False, hangs)
        self.assertEqual(selected, ["Threads.Good"])
        self.assertEqual(skipped, {"Threads.Hangs": "cut short"})
        self.assertEqual(runner.guest_filters(["*"], sorted(hangs)), ["*,-Threads.Ha*"])

    def test_a_hang_pattern_with_a_wildcard_suite_still_keeps_out_of_the_suite_it_names(self):
        keep_out = ["Sync*.SignalR*", "Threads.ThreadL*"]
        self.assertEqual(
            runner.guest_filters(["SyncCompletionTest.*"], keep_out),
            ["SyncCompletionTest.*,-Sync*.SignalR*"],
        )
        self.assertEqual(runner.guest_filters(["Threads.One"], keep_out), ["Threads.*,-Threads.ThreadL*"])
        self.assertEqual(runner.guest_filters(["FifoTest.*"], keep_out), ["FifoTest.*"])

    def test_a_hanger_asked_for_by_name_runs_alone_and_its_pattern_still_keeps_the_others_out(self):
        hangs = {"Threads.X86Ac*": "kills the guest"}
        selected = ["Threads.Good", "Threads.X86AcFlagUserCopy"]
        self.assertEqual(
            runner.planned_runs(selected, ["Threads.X86AcFlagUserCopy", "Threads.Good"], hangs),
            [
                ("Threads.X86AcFlagUserCopy", ["Threads.X86AcFlagUserCopy"]),
                ("Threads.*,-Threads.X86Ac*", ["Threads.Good"]),
            ],
        )
        self.assertEqual(
            runner.planned_runs(["Threads.Good"], ["*"], hangs),
            [("*,-Threads.X86Ac*", ["Threads.Good"])],
        )

    def test_a_supported_entry_may_name_the_platforms_it_was_measured_on(self):
        overrides = {"supported": [
            "CounterTest.*",
            {"test": "Threads.*", "platforms": ["*-libos"], "reason": "libos only"},
        ]}
        self.assertEqual(runner.supported_patterns(overrides, "x86_64-libos"), ["CounterTest.*", "Threads.*"])
        self.assertEqual(runner.supported_patterns(overrides, "x86_64-bare"), ["CounterTest.*"])

    def test_the_flag_is_read_off_the_skip_entry_for_the_platform(self):
        overrides = {"skips": [
            {"test": "Threads.Hangs", "platforms": ["*-libos"], "reason": "why", "hangs": True},
            {"test": "Threads.Slow", "platforms": ["*"], "reason": "fails"},
        ]}
        self.assertEqual(runner.hanging_cases(overrides, "x86_64-libos"), {"Threads.Hangs": "why"})
        self.assertEqual(runner.hanging_cases(overrides, "x86_64-bare"), {})


class Catalog(unittest.TestCase):
    def test_catalog_preserves_parameterized_names(self):
        self.assertEqual(runner.discovered_tests("startup text\nSuite\n  .One\n  .Two\n/Variant\n  .Case/arm64\n"), ["Suite.One", "Suite.Two", "/Variant.Case/arm64"])


if __name__ == "__main__":
    unittest.main()


class WhereATableComesFrom(unittest.TestCase):
    """`expectations_file`: this repository's own table first, then the
    submodule's, then the submodule's x86_64 table for the same mode."""

    def a_tree(self):
        import tempfile

        root = Path(tempfile.mkdtemp())
        (root / "scripts/test_expectations").mkdir(parents=True)
        (root / "tests/testcases/zircon_core_test").mkdir(parents=True)
        (root / "tests/testcases/zircon_core_test/x86_64_bare.txt").write_text("A.B  OK\n")
        (root / "tests/testcases/zircon_core_test/x86_64_libos.txt").write_text("A.B  OK\n")
        return root

    def test_an_architecture_without_a_table_falls_back_to_x86_64_of_its_mode(self):
        root = self.a_tree()
        self.assertEqual(
            runner.expectations_file("riscv64-bare", root),
            root / "tests/testcases/zircon_core_test/x86_64_bare.txt",
        )
        self.assertEqual(
            runner.expectations_file("aarch64-libos", root),
            root / "tests/testcases/zircon_core_test/x86_64_libos.txt",
        )

    def test_the_submodule_table_is_used_when_it_has_one(self):
        root = self.a_tree()
        theirs = root / "tests/testcases/zircon_core_test/riscv64_bare.txt"
        theirs.write_text("A.B  FAILED\n")
        self.assertEqual(runner.expectations_file("riscv64-bare", root), theirs)

    def test_this_repositorys_table_wins_over_the_submodules(self):
        root = self.a_tree()
        (root / "tests/testcases/zircon_core_test/riscv64_bare.txt").write_text("A.B  FAILED\n")
        ours = root / "scripts/test_expectations/riscv64_bare.txt"
        ours.write_text("A.B  OK\n")
        self.assertEqual(runner.expectations_file("riscv64-bare", root), ours)
        # And the x86_64 tables keep coming from the submodule: this
        # repository carries none of its own.
        self.assertEqual(
            runner.expectations_file("x86_64-bare", root),
            root / "tests/testcases/zircon_core_test/x86_64_bare.txt",
        )


class BootBudget(unittest.TestCase):
    """How long one boot may take before it is killed. The whole suite gets
    the long floor whether or not hang entries trail it as negative patterns:
    the first x86_64 boot with such a list was cut at the 90 s default, 284
    of 468 cases in."""

    def test_a_bare_wildcard_gets_the_floor(self):
        self.assertEqual(runner.budget("*", "x86_64", False, 90), 1200)
        self.assertEqual(runner.budget("-l", "x86_64", False, 90), 1200)

    def test_a_wildcard_with_hang_entries_behind_it_is_still_the_whole_suite(self):
        selection = "*,-Property.RegisterFsNoncanonical,Property.RegisterGsNoncanonical"
        self.assertEqual(runner.budget(selection, "x86_64", False, 90), 1200)

    def test_bare_metal_riscv64_gets_an_hour(self):
        self.assertEqual(runner.budget("*,-Bti.NoDelayedUnpin", "riscv64", False, 90), 3600)
        self.assertEqual(runner.budget("*", "riscv64", True, 90), 1200)

    def test_one_named_case_keeps_the_default(self):
        self.assertEqual(runner.budget("Threads.Good", "x86_64", False, 90), 90)
        self.assertEqual(runner.budget("PortStressTest.CancelKeyDuringMatchRace", "x86_64", False, 90), 1200)

    def test_a_longer_timeout_asked_for_wins(self):
        self.assertEqual(runner.budget("*", "x86_64", False, 5000), 5000)


class TheShippedHangListsFit(unittest.TestCase):
    """The hang entries of every platform ride in ONE guest option, behind
    `*,-`, and the guest cuts an option off past MAX_OPTION_VALUE without a
    word (a cut-off pattern matches nothing). Entries are patterns, so a long
    name goes in as its shortest unambiguous prefix (`Bti.NoD*`): the
    riscv64 list reached 204 characters with its seventh entry spelled out."""

    def test_every_platform_s_whole_suite_filter_fits(self):
        import json
        overrides = json.loads((runner.ROOT / "scripts/test_expectations/zircon.json").read_text())
        for platform in ("x86_64-bare", "riscv64-bare", "aarch64-bare", "x86_64-libos", "aarch64-libos"):
            hangs = runner.hanging_cases(overrides, platform)
            for pattern in runner.guest_filters(["*"], sorted(hangs)):
                option = "--gtest_filter=" + pattern
                self.assertLessEqual(len(option), runner.MAX_OPTION_VALUE, f"{platform}: {option}")


class WhatQemuSaid(unittest.TestCase):
    """A boot that ends before the firmware prints has only QEMU's stderr to
    explain it, and the job log is all CI keeps."""

    def test_the_last_lines_are_shown_framed(self):
        import tempfile

        with tempfile.TemporaryDirectory() as d:
            path = Path(d) / "0001.host.log"
            path.write_bytes(b"".join(b"line %d\n" % i for i in range(100)))
            shown = runner.host_tail(str(path), lines=3)
        self.assertEqual(
            shown,
            "---- the last lines QEMU wrote to stderr ----\nline 97\nline 98\nline 99\n---- end ----",
        )

    def test_nothing_written_or_no_file_shows_nothing(self):
        import tempfile

        with tempfile.TemporaryDirectory() as d:
            path = Path(d) / "0001.host.log"
            path.write_bytes(b"\n")
            self.assertEqual(runner.host_tail(str(path)), "")
            self.assertEqual(runner.host_tail(str(Path(d) / "missing.log")), "")

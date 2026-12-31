#!/usr/bin/env python3
"""Unit tests for the pure logic in varlink_integration_test.py.

The container orchestration needs Docker and a Fedora Rawhide image, but config
generation and output comparison are pure functions and are what actually decide
pass/fail — so they get tested here:

    ./varlink_integration_unittests.py
"""

import unittest

import varlink_integration_test as vit

STOCK_CONF = """\
[services]
chrony.service
sshd.service

[timers.allowlist]
fstrim.timer

[units.state_stats.allowlist]
# Remove 'd' so it works when I test on ubuntu
chrony.service
sshd.service

[boot]
enabled = false
cache_enabled = true
cache_dir = /tmp
num_slowest_units = 5

[verify]
enabled = false
cache_max_age_secs = 600

[verify.allowlist]
# example.service

[security]
enabled = false
failed_checks = false
cache_max_age_secs = 3600

[machines.allowlist]
fedora38

[varlink]
enabled = false
"""


def section_body(conf: str, header: str) -> str:
    """Return one section's lines, bounded at the next section header."""
    body = conf.split(f"{header}\n", 1)[1]
    return body.split("\n[", 1)[0]


class BuildCiConfigsTest(unittest.TestCase):
    def setUp(self) -> None:
        self.dbus_conf, self.varlink_conf = vit.build_ci_configs(STOCK_CONF)

    def test_allowlist_points_at_container_units(self) -> None:
        allowlist = section_body(self.dbus_conf, "[units.state_stats.allowlist]")
        self.assertIn("kmod-static-nodes.service", allowlist)
        self.assertIn("dbus-broker.service", allowlist)
        self.assertNotIn("chrony.service", allowlist)

    def test_services_section_tracks_a_real_unit(self) -> None:
        # Both paths now produce full per-service stats, so [services] points at
        # a unit the container actually has — otherwise service_stats stays
        # empty and the comparison proves nothing about them.
        services = section_body(self.dbus_conf, "[services]")
        self.assertIn("dbus-broker.service", services)
        self.assertNotIn("sshd.service", services)

    def test_services_section_tracks_cgroup_fixture(self) -> None:
        # The all-accounting-on fixture proves the cgroupfs reader (#221)
        # against real values; it rides along dbus-broker, not instead of it.
        services = section_body(self.dbus_conf, "[services]")
        self.assertIn(vit.CGROUP_FIXTURE_SERVICE, services)
        self.assertIn("dbus-broker.service", services)

    def test_timers_allowlist_emptied(self) -> None:
        self.assertNotIn("fstrim.timer", self.dbus_conf)

    def test_boot_blame_enabled_with_cache_off(self) -> None:
        # Enabled so it is compared at all, and uncached so the second run
        # actually collects instead of reading back what the first one wrote.
        boot = section_body(self.dbus_conf, "[boot]")
        self.assertIn("enabled = true", boot)
        self.assertIn("cache_enabled = false", boot)
        self.assertNotIn("cache_enabled = true", boot)

    def test_security_enabled_with_cache_off(self) -> None:
        # Uncached, or the second run would read back the first one's scores.
        security = section_body(self.dbus_conf, "[security]")
        self.assertIn("enabled = true", security)
        self.assertIn("failed_checks = true", security)
        self.assertIn("cache_max_age_secs = 0", security)

    def test_verify_enabled_with_fixture_allowlist(self) -> None:
        # Enabled so enumeration parity is compared at all, restricted to the
        # fixture units so analyze does not run over every unit twice.
        verify = section_body(self.dbus_conf, "[verify]")
        self.assertIn("enabled = true", verify)
        self.assertIn("cache_max_age_secs = 0", verify)
        allowlist = section_body(self.dbus_conf, "[verify.allowlist]")
        self.assertIn("dbus-broker.service", allowlist)
        self.assertIn("kmod-static-nodes.service", allowlist)
        self.assertIn(vit.VERIFY_FIXTURE_SLICE, allowlist)

    def test_verify_allowlist_drops_stock_body(self) -> None:
        # The fixture allowlist replaces the stock body: neither the commented
        # examples nor any uncommented entry may leak into the test run.
        conf = STOCK_CONF.replace(
            "[verify.allowlist]\n# example.service",
            "[verify.allowlist]\n# example.service\nintruder.service",
        )
        dbus_conf, _ = vit.build_ci_configs(conf)
        allowlist = section_body(dbus_conf, "[verify.allowlist]")
        self.assertNotIn("example.service", allowlist)
        self.assertNotIn("intruder.service", allowlist)

    def test_only_varlink_config_enables_varlink(self) -> None:
        self.assertIn("[varlink]\nenabled = false", self.dbus_conf)
        self.assertIn("[varlink]\nenabled = true", self.varlink_conf)

    def test_configs_differ_only_in_varlink_toggle(self) -> None:
        # Compared line by line rather than by a blanket string replace: the
        # configs contain several `enabled = ...` keys, and a global swap would
        # also rewrite unrelated ones like [boot] cache_enabled.
        dbus_lines = self.dbus_conf.splitlines()
        varlink_lines = self.varlink_conf.splitlines()
        self.assertEqual(len(dbus_lines), len(varlink_lines))
        differing = [
            (index, dbus, varlink)
            for index, (dbus, varlink) in enumerate(zip(dbus_lines, varlink_lines))
            if dbus != varlink
        ]
        self.assertEqual(len(differing), 1, f"expected one differing line, got {differing}")
        index, dbus, varlink = differing[0]
        self.assertEqual((dbus, varlink), ("enabled = false", "enabled = true"))
        # ...and it must be the one inside [varlink].
        preceding = [line for line in dbus_lines[:index] if line.startswith("[")]
        self.assertEqual(preceding[-1], "[varlink]")

    def test_missing_units_to_rename_fails_loudly(self) -> None:
        # A monitord.conf whose allowlist stops naming the units we rename would
        # silently produce a config tracking no units at all. Each guard
        # isolates its own section: the state allowlist here, the machines
        # allowlist in the next test.
        with self.assertRaises(SystemExit) as caught:
            vit.build_ci_configs(
                "[units.state_stats.allowlist]\nfoo.service\n\n"
                "[machines.allowlist]\nfedora38\n"
            )
        self.assertIn("dbus-broker.service", str(caught.exception))

    def test_missing_machine_to_rename_fails_loudly(self) -> None:
        # Mirror of the above for the machines allowlist: without the
        # fixture rename the machine assertions would cover nothing.
        # The message names the section to go fix.
        with self.assertRaises(SystemExit) as caught:
            vit.build_ci_configs(
                "[units.state_stats.allowlist]\nchrony.service\nsshd.service\n\n"
                "[machines.allowlist]\nsomething-else\n"
            )
        self.assertIn(vit.MACHINE_FIXTURE_NAME, str(caught.exception))
        self.assertIn("[machines.allowlist]", str(caught.exception))

    def test_fixture_units_named_elsewhere_do_not_count(self) -> None:
        # The fixture units also appear in other sections, so confirming the
        # rename by searching the whole config would pass with an empty state
        # allowlist — and the parity run would stop comparing per-unit state.
        conf = (
            "[services]\nkmod-static-nodes.service\ndbus-broker.service\n\n"
            "[units.state_stats.allowlist]\nsomething-else.service\n"
        )
        with self.assertRaises(SystemExit):
            vit.build_ci_configs(conf)

    def test_missing_varlink_toggle_fails_loudly(self) -> None:
        # With nothing to flip, both configs select the same collection path and
        # the parity comparison comes down to diffing a run against itself.
        conf = (
            "[units.state_stats.allowlist]\nchrony.service\nsshd.service\n\n"
            "[machines.allowlist]\nfedora38\n\n"
            "[varlink]\nenabled = true\n"
        )
        with self.assertRaises(SystemExit) as caught:
            vit.build_ci_configs(conf)
        self.assertIn("varlink", str(caught.exception))

    def test_machines_allowlist_points_at_fixture(self) -> None:
        # Stock monitord.conf names machines that do not exist here; the CI
        # configs must track the nspawn fixture instead, or the machine
        # fetch-counter assertions would cover an empty machine set.
        allowlist = section_body(self.dbus_conf, "[machines.allowlist]")
        for machine in vit.MACHINE_NAMES:
            self.assertIn(machine, allowlist.splitlines())
        self.assertNotIn("fedora38", allowlist)


class DiffOutputsTest(unittest.TestCase):
    def test_identical_outputs_have_no_differences(self) -> None:
        stats = {"monitord.units.active_units": 42, "monitord.version.major": 262}
        self.assertEqual(vit.diff_outputs(stats, dict(stats)), [])

    def test_differing_value_is_reported(self) -> None:
        differences = vit.diff_outputs(
            {"monitord.units.active_units": 42}, {"monitord.units.active_units": 41}
        )
        self.assertEqual(len(differences), 1)
        self.assertIn("monitord.units.active_units", differences[0])
        self.assertIn("dbus=42", differences[0])
        self.assertIn("varlink=41", differences[0])

    def test_key_missing_from_one_path_is_reported(self) -> None:
        differences = vit.diff_outputs({"monitord.units.jobs_queued": 0}, {})
        self.assertEqual(len(differences), 1)
        self.assertIn("varlink='<missing>'", differences[0])

    def test_volatile_keys_are_excluded(self) -> None:
        dbus_stats = {
            "monitord.pid1.cpu_user_time": 1,
            "monitord.machines.testbox.pid1.fd_count": 74,
            "monitord.stat_collection_run_time_ms": 10.0,
            "monitord.collector_timings.0.elapsed_ms": 1.0,
            "monitord.units.collection_timings.timer_dbus_fetches": 4,
            "monitord.varlink_usage.units": 0,
            "monitord.unit_states.foo.service.time_in_state_usecs": 100,
            "monitord.services.foo.service.cpuusage_nsec": 5,
            "monitord.services.foo.service.memory_current": 5,
            "monitord.services.foo.service.memory_available": 5,
        }
        varlink_stats = {key: 999 for key in dbus_stats}
        self.assertEqual(vit.diff_outputs(dbus_stats, varlink_stats), [])

    def test_stable_service_fields_are_compared(self) -> None:
        # The live cgroup counters are excluded, but the rest of ServiceStats
        # must still be diffed — that is what proves the varlink mapping,
        # including the unset sentinels systemd omits.
        for field in (
            "status_errno",
            "processes",
            "tasks_current",
            "restart_usec",
            "timeout_clean_usec",
            "ioread_bytes",
            "active_enter_timestamp",
        ):
            key = f"monitord.services.foo.service.{field}"
            self.assertEqual(
                len(vit.diff_outputs({key: 1}, {key: 2})), 1, f"{field} not compared"
            )


class CacheRecoversAfterMissTest(unittest.TestCase):
    def test_miss_then_hits(self) -> None:
        self.assertTrue(vit.cache_recovers_after_miss([0, 4, 4, 0, 4, 4]))

    def test_cold_first_cycle_is_not_the_miss(self) -> None:
        self.assertFalse(vit.cache_recovers_after_miss([0, 4, 4, 4]))

    def test_miss_on_last_cycle_has_not_recovered(self) -> None:
        self.assertFalse(vit.cache_recovers_after_miss([0, 4, 4, 0]))

    def test_never_hitting_fails(self) -> None:
        self.assertFalse(vit.cache_recovers_after_miss([0, 0, 0, 0]))


class EnumeratedVerifyUnitsTest(unittest.TestCase):
    LOG_LINE = (
        "D0918 12:00:00.000000 1 verify.rs:123] "
        "verify enumerated 3 units: a.service,b.service,c.service\n"
    )

    def test_extracts_unit_set(self) -> None:
        log = "I0918 monitord: starting\n" + self.LOG_LINE
        self.assertEqual(
            vit.enumerated_verify_units(log),
            {"a.service", "b.service", "c.service"},
        )

    def test_missing_line_fails_loudly(self) -> None:
        with self.assertRaises(SystemExit):
            vit.enumerated_verify_units("I0918 monitord: starting\n")

    def test_duplicate_lines_fail_loudly(self) -> None:
        with self.assertRaises(SystemExit):
            vit.enumerated_verify_units(self.LOG_LINE + self.LOG_LINE)

    def test_count_mismatch_fails_loudly(self) -> None:
        log = self.LOG_LINE.replace("3 units", "4 units")
        with self.assertRaises(SystemExit):
            vit.enumerated_verify_units(log)

    def test_empty_set_fails_loudly(self) -> None:
        with self.assertRaises(SystemExit):
            vit.enumerated_verify_units("verify enumerated 0 units: \n")


class VarlinkUsageTest(unittest.TestCase):
    STATS = {
        "monitord.units.active_units": 42,
        "monitord.varlink_usage.version": 1,
        "monitord.varlink_usage.system_state": 1,
        "monitord.varlink_usage.units": 1,
        "monitord.varlink_usage.networkd": 1,
        "monitord.varlink_usage.machines": 1,
        "monitord.varlink_usage.boot_blame": 1,
        "monitord.varlink_usage.verify": 1,
    }

    def test_extracts_gauges(self) -> None:
        usage = vit.varlink_usage(self.STATS)
        self.assertEqual(len(usage), len(vit.EXPECTED_VARLINK_COLLECTORS))
        self.assertEqual(usage["version"], 1)
        # Host machine enumeration goes over io.systemd.Machine.List too.
        self.assertEqual(usage["machines"], 1)

    def test_varlink_run_fully_adopted(self) -> None:
        # Must not raise: every collector, enumeration included, on varlink.
        vit.assert_varlink_usage(
            {"varlink": dict(self.STATS), "dbus": self.dbus_stats()}
        )

    def test_varlink_fallback_fails_loudly(self) -> None:
        stats = dict(self.STATS, **{"monitord.varlink_usage.units": 0})
        with self.assertRaises(SystemExit) as caught:
            vit.assert_varlink_usage({"varlink": stats, "dbus": self.dbus_stats()})
        self.assertIn("units=0", str(caught.exception))

    def test_dbus_run_leaking_varlink_fails_loudly(self) -> None:
        stats = dict(self.dbus_stats(), **{"monitord.varlink_usage.units": 1})
        with self.assertRaises(SystemExit) as caught:
            vit.assert_varlink_usage({"varlink": dict(self.STATS), "dbus": stats})
        self.assertIn("units=1", str(caught.exception))

    def test_missing_gauge_fails_loudly(self) -> None:
        # A missing gauge would silently shrink Grafana's count() denominator.
        stats = {
            key: value for key, value in self.STATS.items() if "verify" not in key
        }
        with self.assertRaises(SystemExit) as caught:
            vit.assert_varlink_usage({"varlink": stats, "dbus": self.dbus_stats()})
        self.assertIn("missing", str(caught.exception))

    def test_unexpected_gauge_fails_loudly(self) -> None:
        stats = dict(self.STATS, **{"monitord.varlink_usage.dbus_stats": 0})
        with self.assertRaises(SystemExit) as caught:
            vit.assert_varlink_usage({"varlink": stats, "dbus": self.dbus_stats()})
        self.assertIn("unexpected", str(caught.exception))

    @staticmethod
    def dbus_stats() -> dict:
        return {
            key: 0
            for key in VarlinkUsageTest.STATS
            if key.startswith("monitord.varlink_usage.")
        }


class FindFallbacksTest(unittest.TestCase):
    @staticmethod
    def container_line(machine: str, collector: str) -> str:
        return (
            f"W0918 src/varlink_fallback.rs:66] Varlink container {machine} "
            f"{collector} failed, falling back to D-Bus: Os {{ code: 2 }}\n"
        )

    def test_host_fallback_line_detected(self) -> None:
        log = (
            "I0918 monitord: starting\n"
            "W0918 src/lib.rs:512] Varlink units stats failed, "
            "falling back to D-Bus: Os { code: 2 }\n"
        )
        self.assertEqual(len(vit.find_fallbacks(log)), 1)

    def test_expected_container_fallbacks_excluded(self) -> None:
        # The pinned systemd 259 machine has no Metrics socket and no networkd.
        log = "".join(
            self.container_line(machine, collector)
            for machine, collector in vit.EXPECTED_CONTAINER_FALLBACKS
        )
        self.assertEqual(vit.find_fallbacks(log), [])
        self.assertEqual(vit.container_fallbacks(log), vit.EXPECTED_CONTAINER_FALLBACKS)

    def test_unexpected_container_fallback_detected(self) -> None:
        # The current-systemd machine must never fall back.
        log = self.container_line(vit.MACHINE_CURRENT_NAME, "units")
        self.assertEqual(len(vit.find_fallbacks(log)), 1)

    def test_container_fallback_collector_names_normalized(self) -> None:
        log = self.container_line("demo", "system state")
        self.assertEqual(vit.container_fallbacks(log), {("demo", "system_state")})

    def test_missing_expected_container_fallback_fails_loudly(self) -> None:
        with self.assertRaises(SystemExit):
            vit.assert_no_varlink_fallback("I0918 monitord: starting\n")

    def test_clean_log_has_no_fallbacks(self) -> None:
        self.assertEqual(vit.find_fallbacks("I0918 monitord: starting\n"), [])


class MachineVarlinkUsageTest(unittest.TestCase):
    @staticmethod
    def stats(usage: dict[str, dict[str, int]]) -> dict:
        return {
            f"monitord.machines.{machine}.varlink_usage.{collector}": value
            for machine, collectors in usage.items()
            for collector, value in collectors.items()
        }

    def test_expected_usage_passes(self) -> None:
        vit.assert_machine_varlink_usage(
            {
                path: self.stats(expected)
                for path, expected in vit.EXPECTED_MACHINE_VARLINK_USAGE.items()
            }
        )

    def test_current_machine_falling_back_fails_loudly(self) -> None:
        usage = {
            machine: dict(collectors)
            for machine, collectors in vit.EXPECTED_MACHINE_VARLINK_USAGE["varlink"].items()
        }
        usage[vit.MACHINE_CURRENT_NAME]["units"] = 0
        with self.assertRaises(SystemExit) as caught:
            vit.check_machine_varlink_usage(
                "varlink", self.stats(usage), vit.EXPECTED_MACHINE_VARLINK_USAGE["varlink"]
            )
        self.assertIn(vit.MACHINE_CURRENT_NAME, str(caught.exception))

    def test_uncollected_machine_fails_loudly(self) -> None:
        with self.assertRaises(SystemExit):
            vit.check_machine_varlink_usage(
                "varlink", {}, vit.EXPECTED_MACHINE_VARLINK_USAGE["varlink"]
            )


class ShippedUnitPropertiesTest(unittest.TestCase):
    def test_reproduces_hardening_without_identity(self) -> None:
        from pathlib import Path

        props = vit.shipped_unit_properties(Path(__file__).resolve().parent)
        values = props[1::2]
        self.assertEqual(props[0::2], ["-p"] * len(values))
        self.assertIn("NoNewPrivileges=yes", values)
        # Each capability run sets these itself; commented lines never leak.
        for key in ("User=", "Group=", "ExecStart=", "Type=", "#", "AmbientCapabilities="):
            self.assertFalse(any(v.startswith(key) for v in values), key)

    def test_machines_drop_ins_match_readme(self) -> None:
        from pathlib import Path

        readme = (Path(__file__).resolve().parent / "README.md").read_text()
        for caps, relaxed in vit.MACHINES_DROP_IN.items():
            if not caps:
                continue
            block = "\n".join(
                [
                    "[Service]",
                    f"AmbientCapabilities={caps}",
                    f"CapabilityBoundingSet={caps}",
                    *relaxed,
                    "```",
                ]
            )
            self.assertIn(block, readme, caps)


class ReportSocketTest(unittest.TestCase):
    SERVICE = """\
[Service]
Type=oneshot
ExecStart=/usr/bin/monitord -c /etc/monitord.conf
User=monitord
Group=monitord
ProtectSystem=strict
"""

    def test_report_conf_switches_daemon_and_report_on(self) -> None:
        conf = vit.build_report_conf(
            "[monitord]\ndaemon = false\ndaemon_stats_refresh_secs = 60\n"
            "[report]\nenabled = false\n"
        )
        self.assertIn("daemon = true", conf)
        self.assertIn("daemon_stats_refresh_secs = 2", conf)
        self.assertIn("[report]\nenabled = true", conf)

    def test_report_conf_missing_section_fails_loudly(self) -> None:
        with self.assertRaises(SystemExit):
            vit.build_report_conf("[monitord]\ndaemon = false\ndaemon_stats_refresh_secs = 60\n")

    def test_report_service_keeps_hardening(self) -> None:
        unit = vit.build_report_service(self.SERVICE, "/ctarget/monitord", "/run/c.conf", "ci")
        self.assertIn("Type=exec", unit)
        self.assertIn("ExecStart=/ctarget/monitord -c /run/c.conf -l debug", unit)
        self.assertIn("User=ci\nGroup=ci", unit)
        self.assertIn("ProtectSystem=strict", unit)

    def test_report_service_drift_fails_loudly(self) -> None:
        with self.assertRaises(SystemExit):
            vit.build_report_service(
                self.SERVICE.replace("Type=oneshot", "Type=simple"), "b", "c", "u"
            )

    def test_parse_json_seq(self) -> None:
        records = vit.parse_json_seq('\x1e{"name": "a"}\n\x1e{"name": "b"}\n')
        self.assertEqual(records, [{"name": "a"}, {"name": "b"}])

    def healthy_metrics(self) -> list[dict]:
        metrics = [{"name": name, "value": 0} for name in vit.REPORT_FAMILIES]
        for metric in metrics:
            if metric["name"] in ("io.monitord.healthy", "io.monitord.collectorSuccess"):
                metric["value"] = 1
        return metrics

    def test_healthy_reply_passes(self) -> None:
        self.assertEqual(vit.check_report_metrics(self.healthy_metrics()), [])

    def test_unhealthy_and_missing_reported(self) -> None:
        metrics = [
            m for m in self.healthy_metrics() if m["name"] != "io.monitord.varlinkUsage"
        ]
        for metric in metrics:
            if metric["name"] == "io.monitord.healthy":
                metric["value"] = 0
        metrics.append(
            {"name": "io.monitord.collectorSuccess", "object": "units", "value": 0}
        )
        metrics.append({"name": "monitord.stray", "value": 1})
        problems = vit.check_report_metrics(metrics)
        self.assertEqual(len(problems), 4, problems)


class CheckReportStatsTest(unittest.TestCase):
    SOURCE = "io.systemd.Basic"
    SOURCE_METRICS = [
        {"name": "io.systemd.Basic.Hostname", "value": "box"},
        # Not compared: numbers move between calls, objects need fields
        {"name": "io.systemd.Basic.Uptime", "value": 69},
        {"name": "io.systemd.Basic.Cpu", "object": "cpu0", "value": "x"},
    ]

    def stats(self) -> dict:
        return {
            "monitord.report.io.systemd.Basic.up": 1,
            "monitord.report.io.systemd.Basic.dropped_metrics": 0,
            "monitord.report.io.systemd.Basic.colliding_metrics": 0,
            "monitord.report.io.systemd.Basic.metrics.Hostname": "box",
            "monitord.report.io.systemd.Basic.metrics.Uptime": 70,
        }

    def check(self, stats: dict, metrics=None) -> list:
        return vit.check_report_stats(
            stats, self.SOURCE, self.SOURCE_METRICS if metrics is None else metrics
        )

    def test_matching_stats_pass(self) -> None:
        self.assertEqual(self.check(self.stats()), [])

    def test_source_down_fails(self) -> None:
        stats = self.stats()
        stats["monitord.report.io.systemd.Basic.up"] = 0
        self.assertEqual(len(self.check(stats)), 1)

    def test_dropped_metrics_fail(self) -> None:
        stats = self.stats()
        stats["monitord.report.io.systemd.Basic.dropped_metrics"] = 2
        self.assertEqual(len(self.check(stats)), 1)

    def test_colliding_metrics_fail(self) -> None:
        stats = self.stats()
        stats["monitord.report.io.systemd.Basic.colliding_metrics"] = 1
        self.assertEqual(len(self.check(stats)), 1)

    def test_string_mismatch_fails(self) -> None:
        stats = self.stats()
        stats["monitord.report.io.systemd.Basic.metrics.Hostname"] = "other"
        self.assertEqual(len(self.check(stats)), 1)

    def test_missing_source_fails_loudly(self) -> None:
        self.assertGreaterEqual(len(self.check({})), 3)

    BLOCKED_METRICS = SOURCE_METRICS + [
        {"name": "io.systemd.Basic.MachineID", "value": "7000"},
        {"name": "io.systemd.Basic.SMBIOS.SystemVendor", "value": "acme"},
    ]
    BLOCKLIST = ["io.systemd.Basic.MachineID", "io.systemd.Basic.SMBIOS"]

    def check_blocked(self, stats: dict) -> list:
        return vit.check_report_stats(
            stats, self.SOURCE, self.BLOCKED_METRICS, self.BLOCKLIST
        )

    def test_blocked_metrics_absent_pass(self) -> None:
        self.assertEqual(self.check_blocked(self.stats()), [])

    def test_blocked_metric_collected_fails(self) -> None:
        stats = self.stats()
        stats["monitord.report.io.systemd.Basic.metrics.SMBIOS.SystemVendor"] = "acme"
        self.assertEqual(len(self.check_blocked(stats)), 1)

    def test_blocklist_unproven_fails(self) -> None:
        # The source served none of the blocked names: the denylist is untested
        problems = vit.check_report_stats(
            self.stats(), self.SOURCE, self.SOURCE_METRICS, self.BLOCKLIST
        )
        self.assertEqual(len(problems), 1, problems)

    def test_cgroup_and_signer_must_be_skipped(self) -> None:
        stats = self.stats()
        stats["monitord.report.io.systemd.CGroup.up"] = 1
        stats["monitord.report.io.systemd.Report.SignPlain.up"] = 1
        self.assertEqual(len(self.check(stats)), 2)

    def test_metric_is_blocked_dot_boundary(self) -> None:
        self.assertTrue(vit.metric_is_blocked("io.systemd.Basic.SMBIOS.X", self.BLOCKLIST))
        self.assertTrue(vit.metric_is_blocked("IO.systemd.basic.machineid", self.BLOCKLIST))
        self.assertFalse(vit.metric_is_blocked("io.systemd.Basic.SMBIOSish", self.BLOCKLIST))

    def test_stock_conf_ships_identifier_denylist(self) -> None:
        with open("monitord.conf") as conf:
            entries = vit.stock_metric_blocklist(conf.read())
        self.assertIn("io.systemd.Basic.MachineID", entries)
        self.assertIn("io.systemd.Basic.SMBIOS", entries)

    def test_stock_blocklist_missing_fails_loudly(self) -> None:
        with self.assertRaises(SystemExit):
            vit.stock_metric_blocklist("[report]\ncollect = false\n")

    def test_no_comparable_metric_fails_loudly(self) -> None:
        metrics = [{"name": "io.systemd.Basic.Uptime", "value": 69}]
        self.assertEqual(len(self.check(self.stats(), metrics)), 1)

    def test_skipped_source_collected_fails(self) -> None:
        stats = self.stats()
        stats["monitord.report.io.systemd.Manager.up"] = 1
        self.assertEqual(len(self.check(stats)), 1)


if __name__ == "__main__":
    unittest.main()

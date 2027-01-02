"""Focused tests for the daemon numeric observation decoder."""

import json
import re
import tempfile
import unittest
from pathlib import Path

import decode_observations

SCOPE = [1, 2, 3, 4]
DAEMON = [9, 9, 9, 9]
SCOPE_HEX = "".join(f"{word:016x}" for word in SCOPE)


def row(call, section, index, values, available=True, scope=SCOPE):
    return json.dumps(
        {
            "layerfs_observation": 1,
            "call": call,
            "slot": 0,
            "scope": scope,
            "daemon": DAEMON,
            "section": section,
            "index": index,
            "available": available,
            "values": values if available else [],
        },
        separators=(",", ":"),
    )


def group(call, scope=SCOPE):
    return [
        row(call, 0, 4, [2, 18, 65536], scope=scope),
        row(call, 2, 1, list(range(17)), scope=scope),
        row(call, 14, -2, [0] * 55, scope=scope),
        row(call, 16, 0, list(range(42)), scope=scope),
        row(call, 12, 0, [], available=False, scope=scope),
        row(call, 99, 0, [5, 117, 1], scope=scope),
    ]


class DecoderTests(unittest.TestCase):
    def test_operation_codes_match_the_daemon_and_keep_retired_ids(self):
        root = Path(__file__).resolve().parents[1]
        source = root / "engine/crates/layerfs-daemon/src/application/observed/records.rs"
        match_body = source.read_text(encoding="utf-8").split("fn operation_code(", 1)[1].split("\n}", 1)[0]
        pairs = re.findall(r"Request::(\w+).*?=> (\d+),", match_body)
        self.assertEqual(len(pairs), match_body.count("Request::"))
        active = {int(code): name for name, code in pairs}
        self.assertEqual(len(active), len(pairs), "active requests must use distinct codes")
        retired = {
            1: "Mount",
            4: "Unmount",
            5: "Fork",
            6: "History",
            9: "Attach",
            10: "Locate",
            11: "ForceUnmount",
            13: "Cleanup",
            14: "Branches",
            16: "MountNamed",
            17: "MountPlaced",
            18: "MountNamedPlaced (or legacy AttachNamed)",
            19: "AttachWith",
            21: "AttachNamed",
            27: "ForceUnmount",
            31: "ReleaseUnattached",
        }
        self.assertTrue(active.keys().isdisjoint(retired))
        self.assertEqual(decode_observations.OPERATIONS, active | retired)

    def test_old_and_new_operation_records(self):
        for code, expected in [
            (1, "Mount"),
            (2, "Commit"),
            (4, "Unmount"),
            (5, "Fork"),
            (9, "Attach"),
            (10, "Locate"),
            (11, "ForceUnmount"),
            (13, "Cleanup"),
            (16, "MountNamed"),
            (17, "MountPlaced"),
            (18, "MountNamedPlaced (or legacy AttachNamed)"),
            (19, "AttachWith"),
            (20, "Drain"),
            (21, "AttachNamed"),
            (27, "ForceUnmount"),
            (28, 28),
            (29, "DetachRevoked"),
            (30, "RevokeForUnmount"),
            (31, "ReleaseUnattached"),
            (32, "ResumeRelease"),
            (33, "Mount"),
            (999, 999),
        ]:
            [decoded] = decode_observations.decode([row(1, 0, 0, [code, 0, 0])], {})
            self.assertEqual(decoded["operation"], expected)

    def test_names_sections_and_values_from_the_source_order(self):
        lines = ["daemon starting", *group(3), "unrelated text"]
        [decoded] = list(decode_observations.decode(lines, {}))
        self.assertEqual(decoded["scope"], SCOPE_HEX)
        self.assertEqual(decoded["call"], 3)
        self.assertTrue(decoded["complete"])
        self.assertEqual(decoded["operation"], "Commit")
        sections = decoded["sections"]
        self.assertEqual(sections["operation"]["namespace"], 4)
        self.assertEqual(sections["sql_foreground.begin"]["elapsed_ns"], 16)
        self.assertEqual(sections["reader_sql.closed_sum"]["commit_drop_statement_wall_ns"], 0)
        self.assertEqual(sections["commit_storage"]["forced_seals"], 41)
        self.assertIsNone(sections["kernel_mount"], "unavailable stays null, never zero")
        self.assertEqual(sections["footer"], {"records": 5, "numbers": 117, "unavailable": 1})
        self.assertNotIn("trace", decoded)

    def test_footer_counts_rows_before_repeated_section_names_collapse(self):
        rows = [row(1, 33, 0, [0]), row(1, 33, 0, [1])]
        [intact] = decode_observations.decode([*rows, row(1, 99, 0, [2, 2, 0])], {})
        self.assertTrue(intact["complete"])
        [short] = decode_observations.decode([*rows, row(1, 99, 0, [1, 1, 0])], {})
        self.assertFalse(short["complete"])

    def test_footer_must_match_the_rows_of_its_own_call(self):
        head = row(1, 0, 0, [2, 18, 65536])
        unavailable = row(1, 12, 0, [], available=False)
        footer = row(1, 99, 0, [2, 3, 1])
        # A missing section must not affect another call with the same id.
        other = group(1, scope=[9, 8, 7, 6])
        partial, intact = decode_observations.decode([head, *other, footer], {})
        self.assertFalse(partial["complete"])
        self.assertEqual(partial["operation"], "Commit")
        self.assertEqual(partial["sections"]["footer"]["records"], 2)
        self.assertTrue(intact["complete"])

        for label, tail in [
            ("record count", [row(1, 99, 0, [3, 3, 1])]),
            ("value count", [row(1, 99, 0, [2, 4, 1])]),
            ("unavailable count", [row(1, 99, 0, [2, 3, 0])]),
            ("short footer", [row(1, 99, 0, [2, 3])]),
            ("extra footer value", [row(1, 99, 0, [2, 3, 1, 0])]),
            ("unavailable footer", [row(1, 99, 0, [], available=False)]),
            ("duplicate footer", [footer, footer]),
            ("late row", [footer, row(1, 17, 0, [42])]),
        ]:
            with self.subTest(label=label):
                [decoded] = decode_observations.decode([head, unavailable, *tail], {})
                self.assertFalse(decoded["complete"])
                self.assertIsNone(decoded["sections"]["kernel_mount"])

    def test_joins_traced_calls_by_scope_and_leaves_others_unjoined(self):
        other = [5, 6, 7, 8]
        lines = [*group(1), *group(2), *group(1, scope=other)[:-1]]
        with tempfile.TemporaryDirectory() as directory:
            trace = Path(directory) / "trace.jsonl"
            trace.write_text(
                json.dumps({"layerfs_trace": 1, "id": "ab12cd34-7", "scope": SCOPE_HEX}) + "\n" + "not json\n",
                encoding="utf-8",
            )
            decoded = list(decode_observations.decode(lines, decode_observations.trace_scopes(trace)))
        self.assertEqual(
            [(g["call"], g.get("trace")) for g in decoded], [(1, "ab12cd34-7"), (2, "ab12cd34-7"), (1, None)]
        )
        self.assertFalse(decoded[2]["complete"], "no footer means incomplete")

    def test_every_named_section_matches_its_source_width(self):
        widths = {1: 15, 2: 17, 13: 61, 15: 48, 16: 42, 22: 20, 26: 47, 28: 28, 29: 42, 30: 34, 32: 8, 40: 40}
        for section, width in widths.items():
            self.assertEqual(len(decode_observations.SECTIONS[section][1]), width, section)

    def test_open_state_names_both_widths_and_refuses_others(self):
        # Before #469 the row had 11 values with file_reads, lookup_owners
        # and generation_waits; since, 8. Each width keeps its own names.
        old = [3, 2, 1, 0, 0, 4, 1, 0, 1, 2, 7]
        new = [3, 2, 1, 4, 1, 1, 2, 7]

        def open_state(call, values):
            return [row(call, 32, 0, values), row(call, 99, 0, [1, len(values), 0])]

        lines = [*open_state(5, old), *open_state(6, new)]
        decoded = {g["call"]: g for g in decode_observations.decode(lines, {})}
        common = {
            "kernel_entries": 3,
            "directory_parents": 2,
            "file_handles": 1,
            "file_custody": 4,
            "orphan_files": 1,
            "mounts": 1,
            "directory_handles": 2,
            "cookie_pages": 7,
        }
        self.assertEqual(
            decoded[5]["sections"]["open_state"],
            common | {"file_reads": 0, "lookup_owners": 0, "generation_waits": 0},
        )
        self.assertEqual(decoded[6]["sections"]["open_state"], common)
        self.assertTrue(decoded[5]["complete"])
        self.assertTrue(decoded[6]["complete"])
        for width in (7, 9, 10, 12):
            values = list(range(width))
            [refused] = decode_observations.decode(open_state(7, values), {})
            self.assertEqual(refused["sections"]["open_state"], {"unsupported_width": width, "values": values})
            self.assertFalse(refused["complete"], width)

    def test_kernel_opcodes_decodes_old_and_current_lengths(self):
        # The 45-value layout predates lookup_missing/served_ns (#359); both
        # stay decodable, with old records simply lacking the two new names.
        old = list(range(45))
        new = list(range(47))
        lines = [*group(5), row(5, 26, 0, old), *group(6), row(6, 26, 0, new)]
        decoded = {g["call"]: g["sections"]["kernel_opcodes"] for g in decode_observations.decode(lines, {})}
        self.assertEqual(decoded[5]["store_units"], 44)
        self.assertNotIn("lookup_missing", decoded[5])
        self.assertNotIn("served_ns", decoded[5])
        self.assertEqual(decoded[6]["lookup_missing"], 45)
        self.assertEqual(decoded[6]["served_ns"], 46)

    def test_commit_namespace_decodes_old_and_current_lengths(self):
        # The 31-value layout predates window_jobs and the phase times, the
        # 35-value one the values and update splits (#352 record 033), the
        # 47-value one the whole-file chunk wall (#343); all stay decodable,
        # older records lacking the newer names.
        old = list(range(31))
        new = list(range(35))
        split = list(range(47))
        current = list(range(48))
        lines = [
            *group(7),
            row(7, 15, 0, old),
            *group(8),
            row(8, 15, 0, new),
            *group(9),
            row(9, 15, 0, split),
            *group(13),
            row(13, 15, 0, current),
        ]
        decoded = {g["call"]: g["sections"]["commit_namespace"] for g in decode_observations.decode(lines, {})}
        self.assertEqual(decoded[7]["fresh_points"], 30)
        for name in ["window_jobs", "normalize_ns", "values_ns", "update_ns"]:
            self.assertNotIn(name, decoded[7])
        self.assertNotIn("unnamed", decoded[7])
        self.assertEqual(decoded[8]["fresh_points"], 30)
        self.assertEqual(decoded[8]["window_jobs"], 31)
        self.assertEqual(decoded[8]["update_ns"], 34)
        self.assertNotIn("inode_page_ns", decoded[8])
        self.assertNotIn("unnamed", decoded[8])
        self.assertEqual(decoded[9]["inode_page_ns"], 35)
        self.assertEqual(decoded[9]["backing_ns"], 46)
        self.assertNotIn("file_chunk_ns", decoded[9])
        self.assertNotIn("unnamed", decoded[9])
        self.assertEqual(decoded[13]["file_chunk_ns"], 47)
        self.assertNotIn("unnamed", decoded[13])

    def test_commit_save_decodes_its_forty_named_values(self):
        lines = [*group(20), row(20, 40, 0, list(range(40))), *group(21), row(21, 40, 0, [], available=False)]
        decoded = {g["call"]: g["sections"]["commit_save"] for g in decode_observations.decode(lines, {})}
        self.assertEqual(len(decoded[20]), 40)
        for name, value in [
            ("begin_calls", 0),
            ("finish_close_wall_ns", 17),
            ("handoff_accept_ns", 18),
            ("off_thread_published", 33),
            ("group_read_ns", 39),
        ]:
            self.assertEqual(decoded[20][name], value, name)
        self.assertNotIn("unnamed", decoded[20])
        self.assertIsNone(decoded[21], "unavailable stays null, never zero")

    def test_immutable_cache_decodes_old_and_current_lengths(self):
        # The 10-value layout predates Lane A counters (#288 A0); both stay
        # decodable with older records lacking the 4 trailing names.
        old = list(range(10))
        new = list(range(14))
        batches = list(range(15))
        current = list(range(17))
        lines = [
            *group(10),
            row(10, 10, 0, old),
            *group(11),
            row(11, 10, 0, new),
            *group(12),
            row(12, 10, 0, batches),
            *group(13),
            row(13, 10, 0, current),
        ]
        decoded = {g["call"]: g["sections"]["immutable_cache"] for g in decode_observations.decode(lines, {})}
        self.assertEqual(decoded[10]["seeded_lengths"], 9)
        for name in ["payload_batches", "payload_bytes", "speculative_unused_evictions", "metadata_redemands"]:
            self.assertNotIn(name, decoded[10])
        self.assertEqual(decoded[11]["payload_batches"], 10)
        self.assertEqual(decoded[11]["payload_bytes"], 11)
        self.assertEqual(decoded[11]["speculative_unused_evictions"], 12)
        self.assertEqual(decoded[11]["metadata_redemands"], 13)
        self.assertNotIn("metadata_batches", decoded[11])
        self.assertEqual(decoded[12]["metadata_batches"], 14)
        self.assertNotIn("read_ahead_failures", decoded[12])
        self.assertEqual(decoded[13]["background_read_aheads"], 15)
        self.assertEqual(decoded[13]["read_ahead_failures"], 16)

    def test_empty_operation_header_marks_incomplete_without_crashing(self):
        lines = [row(1, 0, 0, []), row(1, 99, 0, [1, 0, 0])]
        [decoded] = decode_observations.decode(lines, {})
        self.assertFalse(decoded["complete"])
        self.assertNotIn("operation", decoded)
        self.assertEqual(decoded["sections"]["operation"], {"unsupported_width": 0, "values": []})

    def test_skips_malformed_rows_and_trace_entries(self):
        base = {
            "layerfs_observation": 1,
            "call": 1,
            "slot": 0,
            "scope": SCOPE,
            "daemon": DAEMON,
            "section": 17,
            "index": 0,
            "available": True,
            "values": [1],
        }
        bad = [
            "[]",
            json.dumps(base | {"layerfs_observation": 2}),
            json.dumps(base | {"layerfs_observation": True}),
            json.dumps(base | {"daemon": [1, 2, 3]}),
            json.dumps(base | {"scope": [1, 2, 3, 2**64]}),
            json.dumps(base | {"scope": [True, 2, 3, 4]}),
            json.dumps(base | {"call": True}),
            json.dumps(base | {"slot": "0"}),
            json.dumps(base | {"available": 1}),
            json.dumps(base | {"values": [True]}),
            json.dumps(base | {"available": False, "values": [1]}),
            json.dumps(base | {"call": -1}),
            json.dumps(base | {"call": 2**64}),
            json.dumps(base | {"slot": -1}),
            json.dumps(base | {"slot": 2**64}),
            json.dumps(base | {"section": -1}),
            json.dumps(base | {"section": 65536}),
            json.dumps(base | {"index": 2**63}),
            json.dumps(base | {"values": [-1]}),
            json.dumps(base | {"values": [2**64]}),
        ]
        self.assertEqual(list(decode_observations.decode(bad, {})), [])
        ok_bounds = json.dumps(
            base | {"daemon": [0, 0, 0, 2**64 - 1], "scope": [2**64 - 1, 0, 0, 0], "index": -2, "values": [2**64 - 1]}
        )
        [parsed] = list(decode_observations.decode([ok_bounds], {}))
        self.assertEqual(parsed["sections"]["content_objects"], {"objects_read": 2**64 - 1})
        with tempfile.TemporaryDirectory() as directory:
            trace = Path(directory) / "trace.jsonl"
            trace.write_text(
                "[]\n"
                + json.dumps({"scope": "abc"})
                + "\n"
                + json.dumps({"scope": "s1", "id": ""})
                + "\n"
                + json.dumps({"scope": 123, "id": "x"})
                + "\n"
                + json.dumps({"scope": SCOPE_HEX, "id": "ok-1"})
                + "\n",
                encoding="utf-8",
            )
            self.assertEqual(decode_observations.trace_scopes(trace), {SCOPE_HEX: "ok-1"})

    def test_footer_requires_index_zero_and_keeps_first_on_duplicate(self):
        head = row(1, 0, 0, [2, 18, 65536])
        [nonzero] = decode_observations.decode([head, row(1, 99, 1, [1, 3, 0])], {})
        self.assertFalse(nonzero["complete"])
        [dup] = decode_observations.decode([head, row(1, 99, 0, [1, 3, 0]), row(1, 99, 0, [9, 9, 9])], {})
        self.assertFalse(dup["complete"])
        self.assertEqual(dup["sections"]["footer"], {"records": 1, "numbers": 3, "unavailable": 0})


if __name__ == "__main__":
    unittest.main()

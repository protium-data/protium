"""Row filters work with the same projections and ranges as ordinary Arrow reads."""

import math
import struct
from datetime import date, datetime, timezone
from decimal import Decimal

import numpy as np
import pytest

import pyprotium as pt

pa = pytest.importorskip("pyarrow")


def check_reads(path, filters, expected, **options):
    actual = pt.read_table(path, filters=filters, threads=2, **options)
    assert actual.equals(expected)
    batches = list(pt.iter_batches(path, filters=filters, batch_size=3, **options))
    assert all(0 < batch.num_rows <= 3 for batch in batches)
    assert pa.Table.from_batches(batches, schema=actual.schema).equals(expected)


@pytest.mark.parametrize(("op", "value", "rows"), [
    ("==", 2, [2, 4]),
    ("!=", 2, [0, 3, 5]),
    ("<", 2, [0, 3]),
    ("<=", 2, [0, 2, 3, 4]),
    (">", 2, [5]),
    (">=", 2, [2, 4, 5]),
    ("in", [2, -1, 2], [0, 2, 4]),
    ("not in", (2, -1), [3, 5]),
    ("in", [], []),
    ("not in", [], [0, 2, 3, 4, 5]),
    ("is null", None, [1]),
    ("is not null", None, [0, 2, 3, 4, 5]),
])
def test_comparisons_and_nulls(tmp_path, op, value, rows):
    path = tmp_path / "numbers.protium"
    data = pa.table({"x": [-1, None, 2, 1, 2, 3], "row": range(6)})
    pt.write_table(path, data, stripe_rows=2)
    check_reads(path, [("x", op, value)], data.take(pa.array(rows, pa.int64())))


def test_disjunction_preserves_order_and_does_not_duplicate_rows(tmp_path):
    path = tmp_path / "network.protium"
    data = pa.table({
        "city": pa.array(["A", "B", None, "A", "B", "A", None, "A"]).dictionary_encode(),
        "level": [-2, 0, None, -1, 4, -2, 5, None],
        "row": range(8),
        "items": [[1], None, [], [2, 3], None, [4], None, [5]],
    })
    pt.write_table(path, data, stripe_rows=3)
    whole = pt.read_table(path)
    filters = [
        [("city", "in", ["A", "C"]), ("level", "<", 0)],
        [("items", "is null"), ("level", ">=", 4)],
        [("level", "==", -2)],
    ]
    columns = ["items", "row"]
    for options, rows in [
        ({}, [0, 3, 4, 5, 6]),
        ({"row_range": (1, 6)}, [3, 4, 5]),
        ({"stripe_range": (1, 3)}, [3, 4, 5, 6]),
    ]:
        check_reads(path, filters, whole.select(columns).take(rows), columns=columns, **options)
    check_reads(path, [("city", "is not null")], whole.take([0, 1, 3, 4, 5, 7]))
    assert pt.read_table(path, filters=filters, columns=[]).num_rows == 5
    assert sum(b.num_rows for b in pt.iter_batches(path, filters=filters, columns=[])) == 5


def test_empty_results_keep_the_projected_schema(tmp_path):
    path = tmp_path / "empty.protium"
    for ids in ([], [1]):
        data = pa.table({"id": pa.array(ids, type=pa.int32())})
        pt.write_table(path, data)
        check_reads(path, [("id", "==", 2)], data.slice(0, 0))
        check_reads(path, [("id", "==", 1)], data)
        assert not list(pt.iter_batches(path, filters=[("id", "==", 2)]))


def test_long_text_binary_bool_and_unsigned_bounds(tmp_path):
    path = tmp_path / "values.protium"
    long = "界" * 100
    data = pa.table({
        "name": ["a", long + "b", long + "a", long + "z", None],
        "tag": [b"x", b"\xff", b"\xff", b"y", b"y"],
        "ok": [True, False, True, True, None],
        "key": pa.array([0, 1, 2**64 - 1, 2**63, 2], type=pa.uint64()),
    })
    pt.write_table(path, data, stripe_rows=3)
    filters = [("name", ">=", long + "a"), ("tag", "==", b"\xff"),
               ("ok", "==", True), ("key", "in", [2**63, 2**64 - 1])]
    check_reads(path, filters, data.take([2]))
    check_reads(path, [("name", ">", long + "a")], data.take([1, 3]))


@pytest.mark.parametrize("kind", [pa.float16(), pa.float32(), pa.float64()])
def test_floats_keep_both_zeroes_and_do_not_order_nan(tmp_path, kind):
    path = tmp_path / "floats.protium"
    values = np.array([-0., -0., 0., 0., math.nan, math.inf, -math.inf, 1.5],
                      dtype=kind.to_pandas_dtype())
    data = pa.table({"x": values, "row": range(len(values))})
    pt.write_table(path, data, stripe_rows=2)
    for op, value, rows in [
        ("==", 0, [0, 1, 2, 3]),
        ("in", [-0., 1.5], [0, 1, 2, 3, 7]),
        (">", 1., [5, 7]),
        ("<=", -0., [0, 1, 2, 3, 6]),
        ("!=", 0, [4, 5, 6, 7]),
    ]:
        check_reads(path, [("x", op, value)], data.select(["row"]).take(rows), columns=["row"])


def test_time_and_decimal_literals(tmp_path):
    path = tmp_path / "semantic.protium"
    t = datetime(2026, 1, 1, tzinfo=timezone.utc)
    data = pa.table({"day": [date(2025, 1, 1), t.date(), t.date()],
                     "time": [None, t, t], "price": [Decimal("3.00"), Decimal("2.30"), Decimal("2.31")]})
    pt.write_table(path, data)
    check_reads(path, [("day", ">=", t.date()), ("time", "==", t),
                       ("price", "in", [Decimal("2.31")])], data.take([2]))


def test_filter_values_are_checked_before_reading(tmp_path):
    path = tmp_path / "bad.protium"
    data = pa.table({"id": pa.array([1], pa.uint8()), "items": [[1]]})
    pt.write_table(path, data)
    for filters in [
        [], [[]], "id > 0", [("id",)], [("id", "??", 1)], [("missing", "==", 0)],
        [("id", "==", None)], [("id", "==", True)], [("id", "==", 1.1)],
        [("id", "==", 256)], [("id", "in", [-1])], [("id", "in", [None])],
        [("id", "in", "12")], [("id", "is null", 1)], [("items", "==", [1])],
        [[("id", "==", 0)], []], [("id", ">", 0), [("id", "<", 5)]],
    ]:
        for read in (pt.read_table, pt.iter_batches):
            with pytest.raises(ValueError, match="filter"):
                read(path, filters=filters, row_range=(0, 0))


def test_filter_matches_a_full_scan_across_pages(tmp_path):
    path = tmp_path / "large.protium"
    ids = np.arange(140_000)
    data = pa.table({"id": ids, "value": ids % 7, "text": ["a", "b"] * 70_000})
    pt.write_table(path, data, stripe_rows=70_000)
    page = pt.read_metadata(path)["page_rows"]
    matches = [0, page - 1, page, 65_535, 65_536, 69_999, 70_000, 139_999]
    for filters, mask in [
        ([("id", "in", matches)], np.isin(ids, matches)),
        ([("value", ">=", 3)], ids % 7 >= 3),
    ]:
        expected = data.filter(mask)
        assert pt.read_table(path, filters=filters).equals(expected)
        batches = list(pt.iter_batches(path, filters=filters, batch_size=32_768))
        assert pa.Table.from_batches(batches).equals(expected)


def test_lazy_filters_skip_empty_batches_and_keep_the_original_file(tmp_path):
    path = tmp_path / "replace.protium"
    data = pa.table({"id": np.arange(12)})
    pt.write_table(path, data, stripe_rows=6)
    keys = [2, 9]
    reader = pt.iter_batches(path, batch_size=2, filters=[("id", "in", keys)])
    keys.clear()
    assert next(reader).column(0).to_pylist() == [2]
    pt.write_table(path, pa.table({"id": [99]}))
    assert next(reader).column(0).to_pylist() == [9]
    assert list(reader) == []


def layout(path):
    for module in ("blake3", "crc32c", "lz4.block", "snappy", "zstandard"):
        pytest.importorskip(module)
    from format_reader import File
    return File(path)


def damage_page(path, column, stripe=0, page=0):
    file = layout(path)
    _, leaves = file.locations[column][stripe]
    # The null flags may be shared with another column. Corrupt only the values.
    location = leaves[-1][1][page]
    assert location.length > 0
    data = bytearray(path.read_bytes())
    data[file.body + location.offset] ^= 1
    path.write_bytes(data)
    with pytest.raises(ValueError):
        pt.verify(path)


@pytest.mark.parametrize("kind", ["bounds", "distinct", "bloom"])
def test_pruning_skips_the_filter_column_itself(tmp_path, kind):
    path = tmp_path / "prune.protium"
    if kind == "bounds":
        values, key = np.arange(1024), 1024
    elif kind == "distinct":
        values, key = np.arange(1024) % 2 * 2, 1
    else:
        values, key = np.arange(1024) * 2, 1
    data = pa.table({"key": np.append(values, key), "row": np.arange(1025)})
    pt.write_table(path, data, stripe_rows=1024, optimize=False,
                   bloom_filters=["key"] if kind == "bloom" else None)
    damage_page(path, 0)
    check_reads(path, [("key", "in", [key])], data.slice(1024))
    with pytest.raises(ValueError):
        pt.read_table(path, filters=[("key", "==", 2)])


def test_skips_unused_output_pages_and_checks_possible_matches(tmp_path):
    path = tmp_path / "pages.protium"
    ids = np.arange(120_000)
    data = pa.table({"key": ids, "value": ids * 7 + 4})
    pt.write_table(path, data, stripe_rows=0, optimize=False)
    damage_page(path, 1, page=1)
    first = pt.read_table(path, columns=["value"], filters=[("key", "<", 3)])
    assert first.equals(data.select(["value"]).slice(0, 3))
    assert pt.read_table(path, filters=[("key", ">", 5), ("key", "<", 6)]).num_rows == 0
    reader = pt.iter_batches(path, batch_size=pt.read_metadata(path)["page_rows"],
                             filters=[("key", ">=", 0)])
    assert next(reader).num_rows > 0
    with pytest.raises(ValueError, match="pages.protium"):
        next(reader)
    assert list(reader) == []


def test_missing_statistics_cannot_rule_out_a_match(tmp_path):
    path = tmp_path / "without-stats.protium"
    data = pa.table({"x": [None, -1, 0, 5, 6, None], "id": range(6)})
    pt.write_table(path, data, stripe_rows=2)
    layout(path)
    import crc32c
    from format_reader import Source, STATISTICS

    # Give the optional statistics block an unknown kind. The format lets
    # readers ignore it, which leaves this file without any usable bounds.
    raw = bytearray(path.read_bytes())
    length = struct.unpack_from("<Q", raw, len(raw) - 21)[0]
    footer = memoryview(raw)[-21 - length:-21]
    source = Source(footer)
    source.u32()
    source.section()
    source.varint()
    for _ in range(source.varint()):
        source.varint()
    for _ in range(source.varint()):
        if source.u8() == STATISTICS:
            footer[source.at - 1] = 127
        for _ in range(3):
            source.varint()
        source.u32()
    struct.pack_into("<I", raw, len(raw) - 13, crc32c.crc32c(bytes(footer)))
    path.write_bytes(raw)
    assert pt.read_metadata(path)["columns"]["x"]["null_count"] is None
    check_reads(path, [("x", ">=", 0)], data.take([2, 3, 4]))
    check_reads(path, [("x", "is null")], data.take([0, 5]))


def test_float_filters_never_round_integers_or_comparison_values(tmp_path):
    path = tmp_path / "precise.protium"
    data = pa.table({"x": np.array([0.1, 0.2, 2**63], np.float32), "row": range(3)})
    pt.write_table(path, data, stripe_rows=1)
    for value in [np.uint64(2**63 + 1), np.int64(2**63 - 1), 2**63 + 1]:
        with pytest.raises(ValueError, match="filter.*x"):
            pt.read_table(path, filters=[("x", "==", value)])
    check_reads(path, [("x", "==", np.uint64(2**63))], data.take([2]))
    check_reads(path, [("x", "==", 0.1)], data.slice(0, 0))
    check_reads(path, [("x", ">", 0.1)], data)
    check_reads(path, [("x", "==", np.float32(0.1))], data.take([0]))


def test_null_union_variants_are_not_hidden_by_outer_statistics(tmp_path):
    path = tmp_path / "union.protium"
    union = pa.UnionArray.from_dense(
        pa.array([0, 1, 1, 0, 1], pa.int8()),
        pa.array([0, 0, 1, 1, 2], pa.int32()),
        [pa.array([1, None]), pa.array(["x", None, "y"])],
        ["number", "text"],
    )
    data = pa.table({"value": union, "row": range(5)})
    pt.write_table(path, data, optimize=False)
    assert pt.read_table(path)["value"].to_pylist() == [1, "x", None, None, "y"]
    for op, rows in [("is null", [2, 3]), ("is not null", [0, 1, 4])]:
        check_reads(path, [("value", op)], data.select(["row"]).take(rows), columns=["row"])


@pytest.mark.parametrize("kind", [
    pa.date32(), pa.date64(), pa.timestamp("ms", tz="UTC"), pa.time32("s"),
    pa.time64("us"), pa.duration("us"), pa.decimal128(20, 2), pa.decimal256(44, 2),
])
def test_semantic_bounds_skip_unrelated_stripes(tmp_path, kind):
    path = tmp_path / "measurements.protium"
    if pa.types.is_decimal(kind):
        values = [Decimal(i - 4).scaleb(-2) for i in range(8)]
    elif pa.types.is_date64(kind):
        values = [i * 86_400_000 for i in range(8)]
    else:
        values = list(range(8))
    key = pa.array(values, type=kind)
    data = pa.table({"key": key, "row": np.arange(8) + 10})
    pt.write_table(path, data, stripe_rows=4, optimize=False)
    damage_page(path, 0)
    check_reads(path, [("key", ">=", key[5].as_py())], data.slice(5))

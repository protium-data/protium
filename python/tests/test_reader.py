"""Inspect files, check every column and read bounded Arrow batches."""

import subprocess
import sys

import numpy as np
import pytest

import pyprotium as pt


def test_metadata_and_verify_without_arrow(tmp_path):
    path = tmp_path / "signals.protium"
    pt.write_protium(path, {"id": np.arange(5), "city": ["Oslo", "Doha", "Rome", "Oslo", "Rome"]})
    # NumPy-only installations must be able to inspect and check files.
    subprocess.run([sys.executable, "-c", """
import sys
sys.modules["pyarrow"] = None
sys.modules["pandas"] = None
import pyprotium as pt

info = pt.read_metadata(sys.argv[1])
assert info["num_rows"] == 5
assert info["num_columns"] == 2
assert info["num_stripes"] == 1
assert info["stripe_row_counts"] == [5]
assert info["format_version"] == "v1"
assert info["written_by"].startswith("protium ")
assert info["page_rows"] > 0
assert info["header_bytes"] + info["body_bytes"] + info["footer_bytes"] == info["size_bytes"]
assert list(info["columns"]) == ["id", "city"]
assert info["columns"]["id"]["encoded_bytes"] > 0
assert info["columns"]["id"]["min"] == 0
assert info["columns"]["id"]["max"] == 4
assert info["columns"]["city"]["min"] == "Doha"
assert pt.verify(sys.argv[1]) is None
""", str(path)], check=True)
    assert pt.read_metadata(path)["size_bytes"] == path.stat().st_size


def test_metadata_uses_only_exact_statistics(tmp_path):
    pa = pytest.importorskip("pyarrow")
    table = pa.table({
        "number": [None, None, 17, -4, 21],
        "noise": [1.5, 2.0, float("inf"), 5.0, 7.0],
        "text": ["a", "b", "c", "z" * 300, None],
        "items": [[None, 1], None, [], [2], None],
        "empty": pa.nulls(5, pa.int32()),
    })
    path = tmp_path / "stats.protium"
    pt.write_table(path, table, stripe_rows=2)
    info = pt.read_metadata(path)
    assert info["stripe_row_counts"] == [2, 2, 1]
    columns = info["columns"]
    assert columns["number"]["null_count"] == 2
    assert (columns["number"]["min"], columns["number"]["max"]) == (-4, 21)
    assert columns["items"]["null_count"] == 2
    assert columns["empty"]["null_count"] == 5
    for name in ("noise", "items", "empty"):
        assert columns[name]["min"] is None
        assert columns[name]["max"] is None
    assert columns["text"]["max"] is None


def test_metadata_preserves_binary_and_unsigned_bounds(tmp_path):
    path = tmp_path / "values.protium"
    pt.write_protium(path, {
        "id": np.array([2**64 - 1, 2**63], dtype=np.uint64),
        "tag": [b"\xff\x00", b"\x00\x80"],
    })
    columns = pt.read_metadata(path)["columns"]
    assert columns["id"]["max"] == 2**64 - 1
    assert columns["tag"]["min"] == b"\x00\x80"
    assert columns["tag"]["max"] == b"\xff\x00"


def test_schema_matches_the_decoded_table(tmp_path):
    pa = pytest.importorskip("pyarrow")
    path = tmp_path / "nested.protium"
    table = pa.table({
        "x": pa.array(["a", "b", "a", None]).dictionary_encode(),
        "items": [[1, None], [], None, [2]],
        "time": pa.array([1, 2, 3, 4], type=pa.timestamp("us", tz="UTC")),
    })
    pt.write_table(path, table, stripe_rows=2)
    schema = pt.read_schema(path)
    assert isinstance(schema, pa.Schema)
    assert schema == pt.read_table(path).schema
    assert schema.field("x").type == pa.string()


def test_verification_finds_damage_without_reading_data_for_metadata(tmp_path):
    pa = pytest.importorskip("pyarrow")
    path = tmp_path / "damaged.protium"
    pt.write_table(path, pa.table({"a": [1, 2, 3], "b": [4, 5, 6]}), optimize=False)
    info = pt.read_metadata(path)
    schema = pt.read_schema(path)
    data = bytearray(path.read_bytes())
    data[info["header_bytes"] + info["body_bytes"] - 1] ^= 1
    path.write_bytes(data)
    assert pt.read_metadata(path) == info
    assert pt.read_schema(path) == schema
    assert next(pt.iter_batches(path, columns=["a"])).column(0).to_pylist() == [1, 2, 3]
    with pytest.raises(ValueError, match="damaged.protium"):
        pt.verify(path)


def test_batches_match_the_selected_rows_and_schema(tmp_path):
    pa = pytest.importorskip("pyarrow")
    path = tmp_path / "rows.protium"
    table = pa.table({
        "id": np.arange(23),
        "other": ["unused"] * 23,
        "values": [[i, None] if i % 3 else None for i in range(23)],
    })
    pt.write_table(path, table, stripe_rows=7)
    for selection in ({}, {"stripe_range": (1, 3)}, {"row_range": (5, 19)}):
        columns = ["values", "id"]
        expected = pt.read_table(path, columns=columns, **selection)
        reader = pt.iter_batches(path, batch_size=3, columns=columns, **selection)
        assert iter(reader) is reader
        batches = list(reader)
        assert all(isinstance(batch, pa.RecordBatch) for batch in batches)
        assert all(0 < batch.num_rows <= 3 for batch in batches)
        assert pa.Table.from_batches(batches).equals(expected)
        assert list(reader) == []
    batches = pt.iter_batches(path, columns=[], batch_size=4, row_range=(2, 12))
    assert sum(batch.num_rows for batch in batches) == 10


def test_batches_split_a_large_stripe_without_losing_rows(tmp_path):
    pa = pytest.importorskip("pyarrow")
    path = tmp_path / "pages.protium"
    table = pa.table({"x": np.arange(70_000), "s": ["a", "b", None, "a"] * 17_500})
    pt.write_table(path, table, stripe_rows=0)
    batches = list(pt.iter_batches(path))
    assert [batch.num_rows for batch in batches] == [65_536, 4_464]
    assert pa.Table.from_batches(batches).equals(table)


def test_batches_are_lazy_and_stop_on_damage(tmp_path):
    pa = pytest.importorskip("pyarrow")
    path = tmp_path / "later.protium"
    pt.write_table(path, pa.table({"x": np.arange(20)}), stripe_rows=10, optimize=False)
    info = pt.read_metadata(path)
    data = bytearray(path.read_bytes())
    data[info["header_bytes"] + info["body_bytes"] - 1] ^= 1
    path.write_bytes(data)
    reader = pt.iter_batches(path)
    assert next(reader).column(0).to_pylist() == list(range(10))
    with pytest.raises(ValueError, match="later.protium"):
        next(reader)
    assert list(reader) == []


def test_batches_keep_the_original_file_open(tmp_path):
    pa = pytest.importorskip("pyarrow")
    path = tmp_path / "replace.protium"
    pt.write_table(path, pa.table({"id": [1, 2, 3, 4]}))
    reader = pt.iter_batches(path, batch_size=2)
    assert next(reader).column(0).to_pylist() == [1, 2]
    pt.write_table(path, pa.table({"id": [5, 6, 7, 8]}))
    assert next(reader).column(0).to_pylist() == [3, 4]
    reader = pt.iter_batches(path, batch_size=1)
    reader.close()
    assert list(reader) == []


def test_batches_validate_ranges_and_skip_empty_selections(tmp_path):
    pa = pytest.importorskip("pyarrow")
    path = tmp_path / "empty.protium"
    pt.write_table(path, pa.table({"id": pa.array([], pa.int64())}))
    assert list(pt.iter_batches(path)) == []
    assert pt.read_metadata(path)["num_rows"] == 0
    assert pt.read_schema(path) == pt.read_table(path).schema
    pt.verify(path)
    pt.write_table(path, pa.table({"id": [1, 2]}))
    assert list(pt.iter_batches(path, row_range=(1, 1))) == []
    assert list(pt.iter_batches(path, stripe_range=(0, 0))) == []
    for options in [
        {"batch_size": 0}, {"batch_size": -1}, {"columns": ["missing"]},
        {"row_range": (0, 3)}, {"stripe_range": (1, 0)},
        {"row_range": (0, 1), "stripe_range": (0, 1)},
    ]:
        with pytest.raises(ValueError):
            pt.iter_batches(path, **options)


def test_reader_errors_name_the_path(tmp_path):
    path = tmp_path / "missing.protium"
    for read in (pt.read_schema, pt.read_metadata, pt.verify, pt.iter_batches):
        with pytest.raises(ValueError, match="missing.protium"):
            read(path)

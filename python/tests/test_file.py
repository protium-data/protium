"""Tests for pyprotium.write_protium / pyprotium.read_protium round-trips, and for how files
are created and replaced."""
import os
import stat
import subprocess
import sys
import tempfile
from concurrent.futures import ThreadPoolExecutor

import numpy as np
import pytest

import pyprotium


# ---------------------------------------------------------------------------
# Basic 3-column flat dataset
# ---------------------------------------------------------------------------

def test_write_read_roundtrip(tmp_path):
    data = {
        "id": np.arange(100, dtype=np.int64),
        "score": np.random.rand(100).astype(np.float64),
        "label": [f"row-{i}" for i in range(100)],
    }
    path = str(tmp_path / "test.protium")
    pyprotium.write_protium(path, data)

    out = pyprotium.read_protium(path)

    np.testing.assert_array_equal(data["id"], out["id"])
    np.testing.assert_array_equal(data["score"], out["score"])
    assert data["label"] == out["label"]


# ---------------------------------------------------------------------------
# All numeric dtypes in a single file
# ---------------------------------------------------------------------------

def test_all_numeric_dtypes(tmp_path):
    # All columns must have the same row count within a single stripe.
    N = 50
    rng = np.random.default_rng(7)
    data = {
        "col_i8":  np.arange(N, dtype=np.int8),
        "col_i16": np.arange(N, dtype=np.int16),
        "col_i32": np.arange(N, dtype=np.int32),
        "col_i64": np.arange(N, dtype=np.int64),
        "col_u8":  np.arange(N, dtype=np.uint8),
        "col_u16": np.arange(N, dtype=np.uint16),
        "col_u32": np.arange(N, dtype=np.uint32),
        "col_u64": np.arange(N, dtype=np.uint64),
        "col_f32": rng.random(N).astype(np.float32),
        "col_f64": rng.random(N).astype(np.float64),
    }
    path = str(tmp_path / "all_dtypes.protium")
    pyprotium.write_protium(path, data)
    out = pyprotium.read_protium(path)

    for name, arr in data.items():
        assert name in out, f"missing column {name}"
        np.testing.assert_array_equal(arr, out[name], err_msg=f"mismatch in {name}")
        assert out[name].dtype == arr.dtype, f"dtype mismatch in {name}"


def test_bool_column(tmp_path):
    flags = np.arange(3000) % 7 == 0
    path = str(tmp_path / "bool.protium")
    # Every second value, so the array is not contiguous.
    pyprotium.write_protium(path, {"flag": flags, "half": np.repeat(flags, 2)[::2]})
    out = pyprotium.read_protium(path)
    for name in ["flag", "half"]:
        assert out[name].dtype == np.bool_
        np.testing.assert_array_equal(out[name], flags)


# ---------------------------------------------------------------------------
# String (Utf8) column
# ---------------------------------------------------------------------------

def test_utf8_column_roundtrip(tmp_path):
    strings = ["hello", "world", "foo", "bar", "", "unicode: 中文"]
    data = {"text": strings}
    path = str(tmp_path / "utf8.protium")
    pyprotium.write_protium(path, data)
    out = pyprotium.read_protium(path)
    assert out["text"] == strings


# ---------------------------------------------------------------------------
# Binary column
# ---------------------------------------------------------------------------

def test_binary_column_roundtrip(tmp_path):
    blobs = [b"hello", b"\x00\x01\x02", b"", b"\xff" * 100]
    data = {"raw": blobs}
    path = str(tmp_path / "binary.protium")
    pyprotium.write_protium(path, data)
    out = pyprotium.read_protium(path)
    # read_protium returns list of bytes objects
    result = out["raw"]
    assert len(result) == len(blobs)
    for expected, actual in zip(blobs, result):
        assert bytes(actual) == expected


# ---------------------------------------------------------------------------
# File is actually created
# ---------------------------------------------------------------------------

def test_file_is_created(tmp_path):
    path = str(tmp_path / "created.protium")
    assert not os.path.exists(path)
    pyprotium.write_protium(path, {"x": np.array([1, 2, 3], dtype=np.int32)})
    assert os.path.exists(path)
    assert os.path.getsize(path) > 0


# ---------------------------------------------------------------------------
# Empty column (zero rows) round-trip
# ---------------------------------------------------------------------------

def test_empty_column(tmp_path):
    data = {"empty": np.array([], dtype=np.int64)}
    path = str(tmp_path / "empty.protium")
    pyprotium.write_protium(path, data)
    out = pyprotium.read_protium(path)
    np.testing.assert_array_equal(data["empty"], out["empty"])


# ---------------------------------------------------------------------------
# Overwrite existing file
# ---------------------------------------------------------------------------

def test_overwrite(tmp_path):
    path = str(tmp_path / "overwrite.protium")
    pyprotium.write_protium(path, {"a": np.array([1, 2, 3], dtype=np.int64)})
    pyprotium.write_protium(path, {"b": np.array([9, 8, 7], dtype=np.int64)})
    out = pyprotium.read_protium(path)
    assert "b" in out
    assert "a" not in out


# ---------------------------------------------------------------------------
# Order of the columns
# ---------------------------------------------------------------------------

def test_columns_come_back_in_the_order_of_the_file(tmp_path):
    path = str(tmp_path / "order.protium")
    data = {f"column {i * 7 % 30}": np.arange(3) for i in range(30)}
    pyprotium.write_protium(path, data)
    assert list(pyprotium.read_protium(path)) == list(data)


# ---------------------------------------------------------------------------
# Creating and replacing files
# ---------------------------------------------------------------------------

DATA = {"x": np.arange(1000)}


def test_paths_can_be_path_objects(tmp_path):
    pa = pytest.importorskip("pyarrow")
    path = tmp_path / "x.protium"
    pyprotium.write_protium(path, DATA)
    assert list(pyprotium.read_protium(path)) == ["x"]
    pyprotium.write_table(path, pa.table({"y": [1]}))
    assert pyprotium.read_table(path).column_names == ["y"]


def fail_in_write_protium(path):
    # The first column is written before the second is found to be longer.
    pyprotium.write_protium(path, {"x": np.arange(3), "y": np.arange(4)})


def fail_in_write_table(path):
    pa = pytest.importorskip("pyarrow")
    pyprotium.write_table(path, pa.table({"x": [1, 2, 3]}), bloom_filters=["y"])


@pytest.mark.parametrize("fail", [fail_in_write_protium, fail_in_write_table])
def test_a_failed_write_changes_nothing(tmp_path, fail):
    path = tmp_path / "x.protium"
    with pytest.raises(ValueError):
        fail(str(path))
    assert os.listdir(tmp_path) == []

    path.write_bytes(b"")
    with pytest.raises(ValueError):
        fail(str(path))
    assert path.read_bytes() == b""

    pyprotium.write_protium(str(path), DATA)
    before = path.read_bytes()
    with pytest.raises(ValueError):
        fail(str(path))
    assert path.read_bytes() == before
    assert os.listdir(tmp_path) == ["x.protium"]


WRITE_OFTEN = """
import sys
import numpy as np
import pyprotium

for _ in range(50):
    pyprotium.write_protium(sys.argv[1], {"x": np.full(20_000, int(sys.argv[2]))})
"""


def test_readers_see_whole_files_while_threads_and_processes_replace_them(tmp_path):
    pa = pytest.importorskip("pyarrow")
    path = str(tmp_path / "x.protium")
    schema = pa.schema([pa.field("x", pa.int64(), nullable=False)])

    def write_often(value):
        for _ in range(50):
            pyprotium.write_table(path, pa.table({"x": np.full(20_000, value)}, schema=schema))

    write_often(0)
    with ThreadPoolExecutor() as pool:
        threads = [pool.submit(write_often, value) for value in [1, 2]]
        command = [sys.executable, "-c", WRITE_OFTEN, path]
        processes = [subprocess.Popen(command + [value]) for value in "34"]
        while not all(t.done() for t in threads) or any(p.poll() is None for p in processes):
            values = pyprotium.read_protium(path)["x"]
            assert len(values) == 20_000 and (values == values[0]).all()
    assert [t.result() for t in threads] == [None, None]
    assert [p.returncode for p in processes] == [0, 0]
    assert os.listdir(tmp_path) == ["x.protium"]


def test_files_of_other_writers_stay(tmp_path):
    """A writer in another container can have the same process ID."""
    other = tmp_path / f".pyprotium-{os.getpid()}-0.tmp"
    other.write_bytes(b"other")
    pyprotium.write_protium(str(tmp_path / "x.protium"), DATA)
    assert other.read_bytes() == b"other"
    assert sorted(os.listdir(tmp_path)) == [other.name, "x.protium"]


def test_links_stay(tmp_path):
    (tmp_path / "data").mkdir()
    pyprotium.write_protium(str(tmp_path / "data" / "old.protium"), {"y": np.arange(3)})
    (tmp_path / "old").symlink_to("data/old.protium")
    # Two links to a file that does not exist yet.
    (tmp_path / "data" / "link").symlink_to("new.protium")
    (tmp_path / "new").symlink_to(tmp_path / "data" / "link")
    for name in ["old", "new"]:
        pyprotium.write_protium(str(tmp_path / name), DATA)
        assert (tmp_path / name).is_symlink()
        assert not (tmp_path / "data" / f"{name}.protium").is_symlink()
        assert list(pyprotium.read_protium(str(tmp_path / "data" / f"{name}.protium"))) == ["x"]
    assert (tmp_path / "data" / "link").is_symlink()
    assert sorted(os.listdir(tmp_path)) == ["data", "new", "old"]
    assert sorted(os.listdir(tmp_path / "data")) == ["link", "new.protium", "old.protium"]


def test_pipes_devices_and_files_without_a_name_are_written_to(tmp_path):
    pyprotium.write_protium(str(tmp_path / "file"), DATA)
    expected = (tmp_path / "file").read_bytes()
    os.mkfifo(tmp_path / "pipe")
    with subprocess.Popen(["cat", tmp_path / "pipe"], stdout=subprocess.PIPE) as reader:
        pyprotium.write_protium(str(tmp_path / "pipe"), DATA)
        assert reader.stdout.read() == expected
    pyprotium.write_protium("/dev/null", DATA)
    assert stat.S_ISCHR(os.stat("/dev/null").st_mode)
    with tempfile.TemporaryFile() as file:
        pyprotium.write_protium(f"/dev/fd/{file.fileno()}", DATA)
        file.seek(0)
        assert file.read() == expected
    assert sorted(os.listdir(tmp_path)) == ["file", "pipe"]


def test_an_open_file_without_content_is_written_to():
    with tempfile.NamedTemporaryFile() as file:
        pyprotium.write_protium(file.name, DATA)
        written = file.read()
        assert len(written) == os.path.getsize(file.name) > 0


def test_permissions_of_new_and_replaced_files(tmp_path):
    new, old = tmp_path / "new.protium", tmp_path / "old.protium"
    old.write_bytes(b"old")
    old.chmod(0o604)
    group = max(os.getgroups() + [os.getegid()])
    os.chown(old, -1, group)
    umask = os.umask(0o027)
    try:
        for path in [new, old]:
            pyprotium.write_protium(str(path), DATA)
    finally:
        os.umask(umask)
    assert stat.S_IMODE(new.stat().st_mode) == 0o640
    assert stat.S_IMODE(old.stat().st_mode) == 0o604
    assert old.stat().st_gid == group


@pytest.mark.skipif(os.geteuid() == 0, reason="root may write to all files")
def test_write_protected_files_stay(tmp_path):
    path = tmp_path / "x.protium"
    path.write_bytes(b"old")
    path.chmod(0o444)
    with pytest.raises(RuntimeError, match="x.protium.*Permission denied"):
        pyprotium.write_protium(str(path), DATA)
    assert path.read_bytes() == b"old"
    assert os.listdir(tmp_path) == ["x.protium"]


def test_the_longest_file_name(tmp_path):
    path = tmp_path / ("x" * 255)
    for _ in range(2):
        pyprotium.write_protium(str(path), DATA)
    assert os.listdir(tmp_path) == [path.name]

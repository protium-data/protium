"""Tests for error paths in pyprotium."""
from pathlib import Path

import numpy as np
import pytest

import pyprotium


# ---------------------------------------------------------------------------
# compress() error paths
# ---------------------------------------------------------------------------

def test_compress_list_without_dtype_raises():
    """A plain Python list without dtype raises TypeError."""
    with pytest.raises(TypeError, match="dtype argument required"):
        pyprotium.compress([1, 2, 3])


def test_compress_unsupported_dtype_str_raises():
    """An unrecognised dtype string raises TypeError."""
    with pytest.raises(TypeError):
        pyprotium.compress([1, 2, 3], dtype="complex128")


def test_compress_unsupported_numpy_dtype_raises():
    """A numpy array with an unsupported dtype (e.g. complex) raises TypeError."""
    arr = np.array([1 + 2j, 3 + 4j], dtype=np.complex128)
    with pytest.raises(TypeError):
        pyprotium.compress(arr)


def test_compress_non_array_non_list_raises():
    """Passing a plain int raises TypeError."""
    with pytest.raises(TypeError):
        pyprotium.compress(42)


# ---------------------------------------------------------------------------
# decompress() error paths
# ---------------------------------------------------------------------------

def test_decompress_empty_bytes_raises():
    """Empty bytes should raise ValueError (not a valid PTC0 stream)."""
    with pytest.raises(ValueError):
        pyprotium.decompress(b"")


def test_decompress_garbage_raises():
    """Random bytes that are not PTC0 should raise ValueError."""
    with pytest.raises(ValueError):
        pyprotium.decompress(b"NOT_PTC0_DATA_AT_ALL\xff\xfe")


def test_decompress_truncated_raises():
    """A valid PTC0 header but truncated body should raise ValueError."""
    arr = np.arange(1000, dtype=np.int64)
    buf = pyprotium.compress(arr)
    # Truncate to first 8 bytes (just magic, no payload)
    with pytest.raises(ValueError):
        pyprotium.decompress(buf[:8])


# ---------------------------------------------------------------------------
# write_protium() error paths
# ---------------------------------------------------------------------------

def test_write_protium_bad_path_raises():
    """Writing to a non-existent directory raises an error."""
    with pytest.raises(Exception):  # RuntimeError or ValueError
        pyprotium.write_protium("/nonexistent_dir_xyz/file.protium", {"x": np.array([1], dtype=np.int32)})


def test_write_protium_unsupported_value_type_raises(tmp_path):
    """Passing a dict value that is neither ndarray nor list raises TypeError."""
    with pytest.raises(TypeError):
        pyprotium.write_protium(str(tmp_path / "ignored.protium"), {"x": 42})


def test_write_protium_list_with_wrong_element_type_raises(tmp_path):
    """A list of integers (not str or bytes) should raise TypeError."""
    with pytest.raises(TypeError):
        pyprotium.write_protium(str(tmp_path / "ignored.protium"), {"x": [1, 2, 3]})


# ---------------------------------------------------------------------------
# read_protium() and read_table() error paths
# ---------------------------------------------------------------------------

READERS = [pyprotium.read_protium, pyprotium.read_table]


@pytest.mark.parametrize("read", READERS)
def test_read_missing_file_raises(read):
    """Reading a file that does not exist raises ValueError, which names the file."""
    with pytest.raises(ValueError, match="'/nonexistent_file_xyz.protium': No such file"):
        read("/nonexistent_file_xyz.protium")


@pytest.mark.parametrize("read", READERS)
def test_read_file_with_its_schema_in_a_catalog_raises(read):
    path = Path(__file__).parents[2] / "tests" / "fixtures" / "archive" / "catalog.protium"
    with pytest.raises(ValueError, match="schema is in a catalog, which pyprotium cannot read"):
        read(str(path))


def test_read_protium_corrupt_file_raises(tmp_path):
    """Reading a file with garbage content raises ValueError."""
    path = str(tmp_path / "corrupt.protium")
    with open(path, "wb") as f:
        f.write(b"\x00" * 64)
    with pytest.raises(ValueError):
        pyprotium.read_protium(path)


def test_masked_values_are_not_stored_as_numbers(tmp_path):
    values = np.ma.array([1, 2], mask=[False, True])
    with pytest.raises(TypeError, match="mask"):
        pyprotium.compress(values)
    for dtype in [int, bool]:
        with pytest.raises(TypeError, match="mask"):
            pyprotium.write_protium(tmp_path / "x.protium", {"v": values.astype(dtype)})

#!/usr/bin/env python3
"""The bytes of every column of a CSV file, as Parquet and as Protium.

Both files have the same rows in one row group and one stripe, zstd level 3 and the default
encodings. Prints a table in Markdown, which is "Column by column" in docs/PERFORMANCE.md.

Usage:
  scripts/column_sizes.py <DoNext-dir>/H-Bahn/cell_data.csv [N_rows=100000]
"""
import json
import os
import subprocess
import sys
import tempfile

import pyarrow.csv as pacsv
import pyarrow.parquet as pq

from donext_format_comparison import PROTIUM, head_rows, normalize_null_columns, sniff_delimiter

KINDS = {
    "time": ["timestamp"],
    "position and motion": [
        "latitude", "longitude", "altitude", "location_accuracy", "velocity",
        "velocity_accuracy", "bearing", "bearing_accuracy",
    ],
    "radio signal": [
        "rsrp", "rsrq", "rssi", "sinr", "ta", "cqi", "lte_mcs", "lte_ri", "nr_mcs", "nr_ri",
        "tx_power", "ss_rsrp", "ss_rsrq", "ss_sinr",
    ],
}


def parquet_columns(csv, delimiter, rows, work):
    table = pacsv.read_csv(csv, parse_options=pacsv.ParseOptions(delimiter=delimiter))
    path = os.path.join(work, "data.parquet")
    pq.write_table(normalize_null_columns(table), path, compression="zstd", compression_level=3,
                   row_group_size=rows, data_page_version="1.0")
    group = pq.ParquetFile(path).metadata.row_group(0)
    columns = [group.column(i) for i in range(group.num_columns)]
    return {c.path_in_schema: c.total_compressed_size for c in columns}


def protium_columns(csv, delimiter, work):
    path = os.path.join(work, "data.protium")
    subprocess.run([PROTIUM, "convert", csv, "-o", path, "--delimiter", delimiter],
                   check=True, stdout=subprocess.DEVNULL)
    stats = subprocess.run([PROTIUM, "stats", path, "--json"], check=True, capture_output=True)
    return {c["name"]: c["bytes"] for c in json.loads(stats.stdout)["columns"]}


def main():
    if len(sys.argv) < 2:
        sys.exit(__doc__)
    source, rows = sys.argv[1], int(sys.argv[2]) if len(sys.argv) > 2 else 100_000
    with tempfile.TemporaryDirectory() as work:
        csv = os.path.join(work, "data.csv")
        head_rows(source, csv, rows)
        delimiter = sniff_delimiter(csv)
        parquet = parquet_columns(csv, delimiter, rows, work)
        protium = protium_columns(csv, delimiter, work)

    kind_of = {name: kind for kind, names in KINDS.items() for name in names}
    groups = [*KINDS, "cell and device"]
    names = sorted(parquet, key=lambda n: (groups.index(kind_of.get(n, groups[-1])), -parquet[n]))
    print("| kind | column | Parquet, bytes | Protium, bytes |")
    print("|---|---|---:|---:|")
    for name in names:
        print(f"| {kind_of.get(name, groups[-1])} | `{name}` "
              f"| {parquet[name]:,} | {protium[name]:,} |")


if __name__ == "__main__":
    main()

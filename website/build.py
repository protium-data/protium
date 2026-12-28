#!/usr/bin/env python3
"""Build the web page.

Usage:
  website/build.py [output directory]        (default: website/build)

The first page takes its numbers from the tables in docs/PERFORMANCE.md. The guides are the files
of docs/, made into pages by mdBook, which must be installed: https://rust-lang.github.io/mdBook/
"""
import html
import re
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent
CODE = "https://github.com/protium-data/protium/blob/main/"
FILES = ["style.css", "figures.js", "icon.svg", "fonts"]

# The queries of the ClickBench figure: how the report writes them, and in full.
QUERIES = {
    "SELECT count(*) FROM hits": "SELECT count(*) FROM hits",
    "SELECT max(EventTime), min(EventTime) FROM hits":
        "SELECT max(EventTime), min(EventTime) FROM hits",
    "SELECT WatchID, EventTime FROM hits LIMIT 5": "SELECT WatchID, EventTime FROM hits LIMIT 5",
    "… count(*) … WHERE RegionID = 229": "SELECT count(*) FROM hits WHERE RegionID = 229",
    "SELECT * … WHERE WatchID = <one row>": "SELECT * FROM hits WHERE WatchID = <one row>",
}


def tables(report, heading):
    """The tables below a heading, up to the next one. Each is a list of rows, the head first."""
    lines = report.splitlines()
    start = lines.index(heading) + 1
    end = next((i for i in range(start, len(lines)) if lines[i].startswith("#")), len(lines))
    found, rows = [], []
    for line in [*lines[start:end], ""]:
        if line.startswith("|"):
            rows.append([cell.strip().strip("*`").strip() for cell in line.strip("|").split("|")])
        elif rows:
            found.append([rows[0], *rows[2:]])
            rows = []
    return found


def as_html(rows, caption, attributes=""):
    head, *body = [[html.escape(cell) for cell in row] for row in rows]
    lines = [f"<div class=\"scroll\"><table{attributes}>", f"<caption>{caption}</caption>"]
    lines.append("<thead><tr>" + "".join(f"<th>{cell}</th>" for cell in head) + "</tr></thead>")
    lines.append("<tbody>")
    lines += ["<tr>" + "".join(f"<td>{cell}</td>" for cell in row) + "</tr>" for row in body]
    return "\n".join([*lines, "</tbody>", "</table></div>"])


def first_page(report):
    """The parts of index.html that come from the report."""
    [columns] = tables(report, "### Column by column")
    name = "H-Bahn/cell_data"
    head, *files = tables(report, "## Against csv.zst, Avro and ORC")[0]
    size = dict(zip(head, next(row for row in files if row[0] == name)))
    csv, parquet, protium = size["csv.zst"], size["parquet"], size["protium default"]

    sizes = tables(report, "## Against Parquet")[0]
    drive_tests = tables(report, "## Drive tests from four other sources")[0]
    donext = [row for row in sizes[1:] if not row[0].startswith("ClickBench")]
    savings = sorted((int(row[3].split()[0]), row[0]) for row in donext)
    if savings[len(savings) // 2][1] != name:
        sys.exit(f"{name} is not the table in the middle any more: change the first figure")
    sizes += [[row[0], *row[2:]] for row in drive_tests[1:]]
    every = [int(row[column].split()[0]) for row in sizes[1:] for column in (3, 6, 9)]
    if min(every) <= 0:
        sys.exit("Protium is not smaller for all tables: change the text of the first page")

    speed = tables(report, "### Speed")[0]
    times = {row[0]: row for row in tables(report, "## SQL queries")[0][1:]}
    queries = []
    for i, (short, query) in enumerate(QUERIES.items()):
        _, milliseconds, *_, reads = times[short]
        checked = " checked" if i == len(QUERIES) - 1 else ""
        queries.append(
            f"<label><input type=\"radio\" name=\"query\"{checked}><code>{html.escape(query)}</code>"
            f"<span>{milliseconds} ms. Reads {reads.replace('`', '')}</span></label>")

    data = f' class="second" data-csv="{csv}" data-parquet="{parquet}" data-protium="{protium}"'
    return {
        "columns": as_html(columns, "H-Bahn/cell_data, 100,000 rows, zstd level 3", data),
        "plate_label": f"CSV with zstd takes {csv} MB, Parquet {parquet} MB and Protium {protium} MB.",
        "smallest_saving": f"{savings[0][0]}",
        "largest_saving": f"{savings[-1][0]} %",
        "sizes": as_html(sizes, "Sizes in MB"),
        "speed": as_html(speed, "CPU time with one thread", ' class="second"'),
        "ratios_label": f"Protium files are {min(every)} to {max(every)} % smaller than Parquet files.",
        "queries": "\n".join(queries),
        "file_map": (ROOT / "docs/file-layout.svg").read_text().strip(),
        "clickbench": (HERE / "clickbench.json").read_text().strip(),
    }


def guides(output):
    """Make a book of docs/, in which links to other files of the repository lead to GitHub."""
    with tempfile.TemporaryDirectory() as work:
        book = Path(work)
        shutil.copytree(ROOT / "docs", book / "src")
        shutil.copy(HERE / "SUMMARY.md", book / "src")
        for name in ["book.toml", "book.css", "book.js"]:
            shutil.copy(HERE / name, book)
        (book / "theme").mkdir()
        shutil.copy(HERE / "icon.svg", book / "theme/favicon.svg")
        for page in (book / "src").glob("*.md"):
            page.write_text(re.sub(r"\]\(\.\./", f"]({CODE}", page.read_text()))
        page = book / "src/pco/format.md"
        page.write_text(page.read_text().replace("](LICENSE)", f"]({CODE}docs/pco/LICENSE)"))
        subprocess.run(["mdbook", "build", str(book), "--dest-dir", str(output)], check=True)


def main():
    output = Path(sys.argv[1] if len(sys.argv) > 1 else HERE / "build").resolve()
    output.mkdir(parents=True, exist_ok=True)
    page = (HERE / "index.html").read_text()
    for name, text in first_page((ROOT / "docs/PERFORMANCE.md").read_text()).items():
        assert "{{" + name + "}}" in page, name
        page = page.replace("{{" + name + "}}", text)
    assert "{{" not in page, page[page.index("{{"):][:80]
    (output / "index.html").write_text(page)
    for name in FILES:
        source = HERE / name
        if source.is_dir():
            shutil.copytree(source, output / name, dirs_exist_ok=True)
        else:
            shutil.copy(source, output)
    guides(output / "guide")


if __name__ == "__main__":
    main()

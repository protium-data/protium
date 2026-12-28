// Adds interaction to the figures. Without this script, the tables remain.
"use strict";

const number = (text) => Number(text.replace(/[^\d.]/g, ""));
const between = (a, b, part) => a + (b - a) * part;
const megabytes = (bytes) => `${(bytes / 1e6).toFixed(2)} MB`;
const size = (bytes) =>
  bytes < 1000 ? `${bytes} bytes` : bytes < 99500 ? `${(bytes / 1000).toFixed(1)} KB`
    : `${Math.round(bytes / 1000)} KB`;

function add(parent, name, attributes, text) {
  const node = document.createElementNS("http://www.w3.org/2000/svg", name);
  for (const [key, value] of Object.entries(attributes)) node.setAttribute(key, value);
  if (text !== undefined) node.textContent = text;
  parent.append(node);
  return node;
}

const hintOf = (box) => (matchMedia("(hover: none)").matches ? box.dataset.touch : box.dataset.hint);

/** Calls `draw` with an empty drawing, now and whenever its width changes. */
function drawing(box, draw) {
  let width = 0;
  new ResizeObserver(() => requestAnimationFrame(() => {
    if (box.clientWidth === width) return;
    width = box.clientWidth;
    const svg = document.createElementNS("http://www.w3.org/2000/svg", "svg");
    const height = draw(svg, width);
    svg.setAttribute("width", width);
    svg.setAttribute("height", height);
    box.replaceChildren(svg);
  })).observe(box);
}

/** Tells `pick` which item is under the pointer, or chosen with the arrow keys. */
function pointer(box, count, itemAt, pick) {
  let current = null;
  const choose = (item) => {
    if (item !== current) pick((current = item));
  };
  const follow = (event) => {
    const area = box.getBoundingClientRect();
    choose(itemAt(event.clientX - area.left, event.clientY - area.top));
  };
  box.addEventListener("pointerdown", follow);
  box.addEventListener("pointermove", follow);
  box.addEventListener("pointerleave", (event) => event.pointerType === "mouse" && choose(null));
  box.addEventListener("blur", () => choose(null));
  box.addEventListener("keydown", (event) => {
    const step = { ArrowRight: 1, ArrowDown: 1, ArrowLeft: -1, ArrowUp: -1 }[event.key];
    if (event.key === "Escape") choose(null);
    if (!step) return;
    event.preventDefault();
    choose(current === null ? (step > 0 ? 0 : count - 1) : (current + step + count) % count);
  });
}

/** The first figure: three files to scale, with a line for every column. */
function plate(figure) {
  const box = figure.querySelector(".drawing");
  const readout = figure.querySelector(".readout");
  const legend = figure.querySelector(".legend");
  const table = figure.querySelector("table");
  const kinds = [...legend.children].map((item) => item.dataset.kind);
  const files = { csv: +table.dataset.csv, parquet: +table.dataset.parquet, protium: +table.dataset.protium };
  const columns = [...table.tBodies[0].rows]
    .map((row) => [...row.cells].map((cell) => cell.textContent))
    .map(([kind, name, parquet, protium]) => ({ kind, name, parquet: number(parquet), protium: number(protium) }))
    .sort((a, b) => kinds.indexOf(a.kind) - kinds.indexOf(b.kind) || b.parquet - a.parquet);
  const total = (file, kind) =>
    columns.reduce((sum, column) => sum + (kind && column.kind !== kind ? 0 : column[file]), 0);

  for (const item of legend.children) {
    const name = item.textContent;
    const cells = [name, megabytes(total("parquet", name)), megabytes(total("protium", name))];
    item.replaceChildren(...cells.map((text) => Object.assign(document.createElement("span"), { textContent: text })));
  }
  const head = Object.assign(document.createElement("li"), { className: "head" });
  head.innerHTML = "<span></span><span>Parquet</span><span>Protium</span>";
  legend.prepend(head);

  let svg, parquet, protium, places;
  drawing(box, (drawn, width) => {
    svg = drawn;
    const strip = width < 640 ? 44 : 60;
    const free = width < 640 ? 76 : 116;
    const scale = width / files.csv;
    const label = (y, name, value) => {
      const text = add(svg, "text", { x: 0, y });
      add(text, "tspan", { "font-weight": 700 }, name);
      add(text, "tspan", { class: "value", dx: 10 }, `${value.toFixed(2)} MB`);
    };
    label(14, "CSV with zstd", files.csv);
    add(svg, "rect", { class: "csv", x: 0, y: 24, width, height: strip });
    for (let y = 30; y < 24 + strip; y += 6) add(svg, "path", { class: "row", d: `M0 ${y}H${width}` });
    parquet = 24 + strip + 44;
    protium = parquet + strip + free;
    label(parquet - 10, "Parquet", files.parquet);
    label(protium + strip + 24, "Protium", files.protium);

    const place = (file) => {
      let x = 0;
      return columns.map((column) => {
        const start = x;
        x += (column[file] / total(file)) * files[file] * scale;
        return [start, x];
      });
    };
    places = { parquet: place("parquet"), protium: place("protium") };
    const ray = (first, last, attributes) => {
      const [a, b] = [places.parquet[first][0], places.parquet[last][1]];
      const [c, d] = [places.protium[first][0], places.protium[last][1]];
      add(svg, "path", { ...attributes, d: `M${a} ${parquet + strip}H${b}L${d} ${protium}H${c}Z` });
    };
    for (const kind of kinds) {
      const of = columns.flatMap((column, i) => (column.kind === kind ? [i] : []));
      ray(of[0], of.at(-1), { class: "ray", "data-kind": kind });
    }
    columns.forEach((column, i) => {
      ray(i, i, { class: "one", "data-kind": column.kind, style: "fill: var(--kind)" });
      for (const [file, y] of [["parquet", parquet], ["protium", protium]]) {
        const [start, end] = places[file][i];
        const gap = Math.min(1.5, (end - start) / 4);
        add(svg, "rect", {
          class: "column", "data-kind": column.kind, "data-column": i,
          x: start, y, width: end - start - gap, height: strip,
        });
      }
    });
    legend.style.top = width < 640 ? "" : `${box.offsetTop + parquet + strip + 34}px`;
    return protium + strip + 34;
  });

  const hint = hintOf(box);
  readout.textContent = hint;
  const columnAt = (x, y) => {
    if (y < parquet - 30) return -1;
    const part = Math.min(1, Math.max(0, (y - parquet - 60) / (protium - parquet - 60)));
    let found = null;
    let nearest = 10;
    columns.forEach((_, i) => {
      const start = between(places.parquet[i][0], places.protium[i][0], part);
      const end = between(places.parquet[i][1], places.protium[i][1], part);
      const distance = Math.max(start - x, x - end, 0);
      if (distance < nearest) [nearest, found] = [distance, i];
    });
    return found;
  };
  pointer(box, columns.length, columnAt, (i) => {
    svg.classList.toggle("picked", i !== null && i >= 0);
    for (const node of svg.querySelectorAll(".on")) node.classList.remove("on");
    for (const node of svg.querySelectorAll(".one")) node.style.opacity = "";
    if (i === null) readout.textContent = hint;
    else if (i < 0) readout.textContent = "CSV stores one row after the other. To get one column, a program must read all of them.";
    else {
      const { name, parquet: a, protium: b } = columns[i];
      for (const node of svg.querySelectorAll(`[data-column="${i}"]`)) node.classList.add("on");
      svg.querySelectorAll(".one").forEach((node, at) => (node.style.opacity = at === i ? "" : 0));
      const change = Math.round(100 * (b / a - 1));
      const compared = change === 0 ? "as much" : `${Math.abs(change)} % ${change > 0 ? "more" : "less"}`;
      readout.replaceChildren(
        Object.assign(document.createElement("strong"), { textContent: name }),
        ` takes ${size(a)} in Parquet and ${size(b)} in Protium, ${compared}.`,
      );
    }
  });
}

/** The second figure: Protium divided by Parquet, a line for every table. */
function ratios(figure) {
  const box = figure.querySelector(".drawing");
  const readout = figure.querySelector(".readout");
  const [sizes, speed] = [...figure.querySelectorAll("table")].map((table) =>
    [...table.tBodies[0].rows].map((row) => [...row.cells].map((cell) => cell.textContent)));
  const ofSizes = (at) => sizes.map((row) => ({ table: row[0], a: number(row[at]), b: number(row[at + 1]), unit: "MB" }));
  const ofSpeed = (codec, at, unit) => speed.filter((row) => row[1] === codec)
    .map((row) => ({ table: row[0], a: number(row[at]), b: number(row[at + 3]), unit }));
  const bands = [
    ["Size", "zstd", ofSizes(1)],
    ["", "lz4", ofSizes(4)],
    ["", "zstd, smallest encodings", ofSizes(7)],
    ["Reading", "zstd", ofSpeed("zstd-3", 3, "ms")],
    ["", "lz4", ofSpeed("lz4", 3, "ms")],
    ["Writing", "zstd", ofSpeed("zstd-3", 4, "s")],
    ["", "lz4", ofSpeed("lz4", 4, "s")],
  ].map(([group, name, marks]) => ({ group, name, marks }));
  const marks = bands.flatMap((band) => band.marks.map((mark) => Object.assign(mark, { band })));

  let svg, x;
  const height = 30;
  drawing(box, (drawn, width) => {
    svg = drawn;
    const wide = width >= 640;
    const left = wide ? 290 : 0;
    x = (ratio) => left + (ratio / 2) * (width - left);
    let y = 30;
    const top = y;
    for (const band of bands) {
      if (band.group && band !== bands[0]) y += 18;
      const title = band.group && add(svg, "text", { x: 0, y: wide ? y + 20 : y + 14, "font-weight": 700 }, band.group);
      if (title && !wide) y += 22;
      add(svg, "text", { x: wide ? 96 : 0, y: wide ? y + 20 : y + 12, class: "value" }, band.name);
      if (!wide) y += 20;
      band.y = y;
      add(svg, "rect", { class: "band", x: left, y, width: width - left, height });
      y += height + (wide ? 6 : 10);
    }
    add(svg, "path", { class: "equal", d: `M${x(1)} ${top - 6}V${y}` });
    for (const [ratio, text, anchor] of [[0, "0", "start"], [0.5, "half", "middle"], [1, "as Parquet", "middle"], [2, "twice", "end"]]) {
      add(svg, "text", { class: "tick", x: x(ratio), y: 14, "text-anchor": anchor }, text);
    }
    for (const mark of marks) {
      const at = x(mark.b / mark.a);
      mark.node = add(svg, "path", { class: "mark", d: `M${at} ${mark.band.y}v${height}` });
      if (mark.unit === "MB" && mark.table.startsWith("ClickBench")) {
        add(svg, "text", { class: "tick label", x: at + 8, y: mark.band.y + 20 }, "ClickBench");
      }
    }
    return y;
  });

  const hint = hintOf(box);
  readout.textContent = hint;
  const base = (table) => table.replace(/_data$/, "").replace(/, half a million rows$/, "");
  const markAt = (px, py) => {
    const band = bands.find((band) => py >= band.y - 4 && py < band.y + height + 4);
    let found = null;
    let nearest = 14;
    marks.forEach((mark, i) => {
      const distance = Math.abs(x(mark.b / mark.a) - px);
      if (mark.band === band && distance < nearest) [nearest, found] = [distance, i];
    });
    return found;
  };
  pointer(box, marks.length, markAt, (i) => {
    svg.classList.toggle("picked", i !== null);
    for (const mark of marks) mark.node.classList.toggle("on", i !== null && base(mark.table) === base(marks[i].table));
    if (i === null) return void (readout.textContent = hint);
    const { table, a, b, unit, band } = marks[i];
    const what = unit === "MB" ? "" : unit === "ms" ? " to read" : " to write";
    readout.replaceChildren(
      Object.assign(document.createElement("strong"), { textContent: table }),
      ` takes ${b} ${unit}${what} with Protium and ${a} ${unit} with Parquet (${band.name}).`,
    );
  });
}

/** The guide uses the same SVG on its own. Here each part opens its example. */
function layout(figure) {
  const map = figure.querySelector(".file-map");
  map.setAttribute("role", "group");
  const parts = map.querySelectorAll("[data-part]");
  function select(part) {
    for (const other of parts) {
      other.setAttribute("aria-pressed", other === part);
      document.getElementById(other.getAttribute("aria-controls")).hidden = other !== part;
    }
  }
  for (const part of parts) {
    part.setAttribute("tabindex", "0");
    part.setAttribute("role", "button");
    part.setAttribute("aria-label", part.querySelector(".part").textContent);
    part.setAttribute("aria-controls", `detail-${part.dataset.part}`);
    part.onclick = () => select(part);
    part.onkeydown = (event) => {
      if (event.key === "Enter" || event.key === " ") {
        event.preventDefault();
        select(part);
      }
    };
  }
  select(map.querySelector('[data-part="body"]'));
  document.getElementById("pick-part").hidden = false;

  // The writer puts the two pages of a column together within each stripe.
  const cells = [];
  for (const stripe of figure.querySelectorAll(".weather tbody")) {
    const [first, second] = [...stripe.rows].map(row => row.querySelectorAll("td"));
    first.forEach((cell, i) => cells.push(cell, second[i]));
  }
  const pages = map.querySelectorAll(".pages path");
  // These weather readings are all below 128, so LEB128 takes one byte per value.
  const hex = cells.map((cell, i) => {
    const { x, y, width, height } = pages[i].getBBox();
    const bytes = cell.textContent.split(" ").map(value => Number(value).toString(16).padStart(2, "0"));
    return add(pages[i].parentNode, "text", { x: x + width / 2, y: y + height / 2 + 5 }, bytes.join(" "));
  });
  map.querySelector('[data-part="body"] > text:last-of-type').textContent = "Pages in hex";
  const buttons = figure.querySelectorAll(".examples button");
  const examples = figure.querySelectorAll(".example");
  function read(button) {
    const selected = button.dataset.pages.split(" ").map(Number);
    cells.forEach((cell, i) => {
      const readPage = selected.includes(i);
      cell.classList.toggle("read", readPage);
      pages[i].classList.toggle("read", readPage);
      hex[i].classList.toggle("selected", readPage);
    });
    buttons.forEach((other, i) => {
      other.setAttribute("aria-pressed", other === button);
      examples[i].hidden = other !== button;
    });
    figure.querySelector(".cost").textContent =
      `${selected.length} of 12 pages · ${selected.length * 2} of 24 body bytes`;
  }
  for (const button of buttons) button.onclick = () => read(button);
  figure.querySelector(".examples").hidden = false;
  read(buttons[0]);
}

/** The bytes in each column and what a query reads. */
function file(figure) {
  const box = figure.querySelector(".drawing");
  const { columns } = JSON.parse(document.getElementById("clickbench").textContent);
  const total = columns.reduce((sum, [, bytes]) => sum + bytes, 0);
  const stripes = Array.from({ length: 8 }, (_, i) => Math.min(131072, 1e6 - i * 131072));
  const inputs = [...figure.querySelectorAll("input")];
  // For every query: whole columns, and columns of which one page is read in some stripes.
  const reads = [
    { metadata: true },
    { metadata: true },
    { pages: ["WatchID", "EventTime"], stripes: [0], page: 0 },
    { whole: ["RegionID"] },
    { whole: ["WatchID"], pages: columns.map(([name]) => name), stripes: [4], page: 3 },
  ];

  drawing(box, (svg, width) => {
    const page = 4;
    const top = 26;
    let x = 0;
    const places = new Map(columns.map(([name, bytes]) => {
      const start = x;
      x += (bytes / total) * width;
      return [name, [start, x - start - Math.min(1, (x - start) / 4)]];
    }));
    let y = top;
    const bands = stripes.map((rows) => {
      const band = { y, height: (rows / 16384) * page };
      y += band.height + 7;
      return band;
    });
    const box_ = ([start, wide], from, height) => `M${start} ${from}h${wide}v${height}h${-wide}z`;
    add(svg, "path", {
      class: "unread",
      d: bands.flatMap((band) => [...places.values()].map((place) => box_(place, band.y, band.height))).join(""),
    });
    const metadata = { y: y + 6, height: 10 };
    add(svg, "rect", { class: "unread", x: 0, y: metadata.y, width, height: metadata.height });
    const read = add(svg, "path", { class: "read" });
    for (const band of bands) {
      for (let line = page; line < band.height - 0.5; line += page) {
        add(svg, "path", { class: "page", d: `M0 ${band.y + line}H${width}` });
      }
    }
    add(svg, "text", { class: "tick", x: 0, y: metadata.y + 28 }, "Statistics and footer: 86 KB, not to scale");
    const names = add(svg, "g", {});

    const show = () => {
      const query = reads[inputs.findIndex((input) => input.checked)];
      const parts = [];
      if (query.metadata) parts.push(box_([0, width], metadata.y, metadata.height));
      for (const name of query.whole ?? []) {
        for (const band of bands) parts.push(box_(places.get(name), band.y, band.height));
      }
      for (const name of query.pages ?? []) {
        for (const stripe of query.stripes) {
          parts.push(box_(places.get(name), bands[stripe].y + query.page * page, page));
        }
      }
      read.setAttribute("d", parts.join(""));
      const labels = query.whole ?? (query.pages ?? []);
      names.replaceChildren(...labels.map((name) =>
        add(names, "text", { class: "tick", x: places.get(name)[0], y: 14 }, name)));
    };
    for (const input of inputs) input.onchange = show;
    show();
    return metadata.y + 34;
  });
}

plate(document.getElementById("plate"));
ratios(document.getElementById("ratios"));
layout(document.querySelector(".layout"));
file(document.getElementById("file"));

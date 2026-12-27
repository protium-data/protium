// The title above a guide leads to the first page.
for (const title of document.querySelectorAll(".menu-title")) {
  const link = document.createElement("a");
  link.href = `${path_to_root}../`;
  link.append(...title.childNodes);
  title.append(link);
}

//! Check document links, contributor instructions and the test inventory.

use std::path::Path;

fn read(document: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(document);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

// --- Links and paths --------------------------------------------------------

/// The part of a link that GitHub makes from a heading.
fn anchor(heading: &str) -> String {
    let text = heading.trim().to_lowercase().replace(' ', "-");
    text.chars()
        .filter(|c| c.is_alphanumeric() || "-_".contains(*c))
        .collect()
}

/// The lines of a document that are not in a code block.
fn prose(document: &str) -> impl Iterator<Item = &str> {
    let mut code = false;
    document.lines().filter(move |line| {
        let fence = line.trim_start().starts_with("```");
        code ^= fence;
        !code && !fence
    })
}

#[test]
fn links_between_the_documents_point_to_a_file_and_a_heading() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    // The published package does not have all the files that the documents link to.
    if !root.join(".github").exists() {
        return;
    }
    let mut documents = Vec::new();
    for folder in [
        "", "docs", "docs/pco", "data", "duckdb", "python", "scripts",
    ] {
        for entry in std::fs::read_dir(root.join(folder)).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_some_and(|extension| extension == "md") {
                documents.push(path);
            }
        }
    }
    let mut broken = Vec::new();
    for path in documents {
        let document = std::fs::read_to_string(&path).unwrap();
        for link in prose(&document).flat_map(|line| line.split("](").skip(1)) {
            // A title can follow the address.
            let link = link.split([')', ' ']).next().unwrap();
            if link.contains("://") || link.starts_with("mailto:") {
                continue;
            }
            let (file, part) = link.split_once('#').unwrap_or((link, ""));
            let target = if file.is_empty() {
                path.clone()
            } else {
                path.with_file_name(file)
            };
            let found = target.exists()
                && (part.is_empty()
                    || std::fs::read_to_string(&target).is_ok_and(|text| {
                        prose(&text)
                            .filter(|line| line.starts_with('#'))
                            .any(|line| anchor(line.trim_start_matches('#')) == part)
                    }));
            if !found {
                let from = path.strip_prefix(root).unwrap().display();
                broken.push(format!("{from}: {link}"));
            }
        }
    }
    assert!(broken.is_empty(), "{broken:#?}");
}

/// The words in code blocks and between backticks.
fn words_in_code(document: &str) -> Vec<&str> {
    let mut words = Vec::new();
    for (index, part) in document.split("```").enumerate() {
        if index % 2 == 1 {
            words.extend(part.split_whitespace());
        } else {
            let marks = part.split('`').skip(1).step_by(2);
            words.extend(marks.flat_map(str::split_whitespace));
        }
    }
    words
}

#[test]
fn the_paths_in_the_instructions_for_contributors_exist() {
    /// What programs create, and names of branches.
    const OTHERS: [&str; 4] = [
        "target/",
        "fuzz/artifacts/",
        "fix/empty-stripes",
        "docs/python-examples",
    ];
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    // The published package does not have all of them.
    if !root.join(".github").exists() {
        return;
    }
    let mut missing = Vec::new();
    for document in ["AGENTS.md", "CONTRIBUTING.md"] {
        let text = read(document);
        let words = words_in_code(&text).into_iter();
        for path in words.map(|word| word.trim_matches(['(', ')', ',', ';'])) {
            let other = path.contains("://") || OTHERS.iter().any(|other| path.starts_with(other));
            if path.contains('/') && !other && !root.join(path).exists() {
                missing.push(format!("{document}: {path}"));
            }
        }
    }
    assert!(missing.is_empty(), "{missing:#?}");
}

// --- Tests ------------------------------------------------------------------

/// The tests in a file that `main.rs` does not name would never run.
#[test]
fn every_file_of_the_tests_belongs_to_a_program() {
    let mut forgotten = Vec::new();
    for folder in std::fs::read_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests")).unwrap() {
        let folder = folder.unwrap().path();
        let Ok(program) = std::fs::read_to_string(folder.join("main.rs")) else {
            continue;
        };
        for file in std::fs::read_dir(&folder).unwrap() {
            let file = file.unwrap().path();
            let name = file.file_stem().unwrap().to_str().unwrap();
            if name != "main" && !program.contains(&format!("\nmod {name};\n")) {
                forgotten.push(file);
            }
        }
    }
    assert!(forgotten.is_empty(), "{forgotten:#?}");
}

# Security

## Report a vulnerability

Please do not open a public issue. Use the
[form for private reports](https://github.com/protium-data/protium/security/advisories/new), which
only the maintainers can read. Say which version you use and what an attacker could do, and if you
can, add a small file or program that shows it.

## What is a vulnerability

- A file that makes Protium run foreign code, or return data from the memory of your program, is a
  vulnerability.
- A file that ends the program, makes it hang or needs too much memory is an ordinary error. So is
  a damaged file that gives wrong values. Please report these as
  [issues](https://github.com/protium-data/protium/issues).

If you are not sure, use the form.

Programs that read files from people you do not trust should have a limit for memory and time.

## SQL

A query is code. `COPY` can write and replace every file that your user can, and a query can need
any amount of memory and time. This is not a vulnerability, so do not run queries from people you do
not trust.

## Versions

Until 1.0, only the newest version gets fixes.

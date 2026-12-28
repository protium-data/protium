"""Build the CLI and test consumers with this checkout of the core library."""

import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import tomllib

ROOT = Path(__file__).resolve().parents[1]


def checkout(path, revision):
    url = f"https://github.com/protium-data/{path.name}.git"
    subprocess.run(["git", "init", "-q", path], check=True)
    subprocess.run(["git", "fetch", "-q", "--depth=1", url, revision], cwd=path, check=True)
    subprocess.run(["git", "checkout", "-q", "--detach", "FETCH_HEAD"], cwd=path, check=True)


def use_local_dependencies(manifest, provider):
    # A Cargo patch can silently go unused when the next library has a new minor
    # version. Point both normal and test dependencies in the temporary copies
    # at the local crates. Preserve features and optional dependencies.
    text = manifest.read_text()
    for name, path in (("protium", ROOT), ("protium-datafusion", provider)):
        def replace(match):
            dep = tomllib.loads(match[0])[name]
            for key in ("git", "rev", "version", "path"):
                dep.pop(key, None)
            dep["path"] = str(path)
            fields = ", ".join(f"{key} = {json.dumps(value)}" for key, value in dep.items())
            return f"{name} = {{ {fields} }}"

        text = re.sub(rf"^{name} *= *\{{.*\}} *$", replace, text, flags=re.MULTILINE)

    parsed = tomllib.loads(text)
    for section in ("dependencies", "dev-dependencies"):
        for name, path in (("protium", ROOT), ("protium-datafusion", provider)):
            dep = parsed.get(section, {}).get(name)
            if dep is not None and (not isinstance(dep, dict) or dep.get("path") != str(path)):
                sys.exit(f"Could not set {section}.{name} in {manifest} to {path}")
    if "protium" not in parsed["dependencies"]:
        sys.exit(f"Missing local dependency in {manifest}")
    manifest.write_text(text)


def cargo(project, command, *args, **kwargs):
    return subprocess.run(
        ["cargo", command, "--manifest-path", project / "Cargo.toml",
         "--target-dir", ROOT / "target", *args], check=True, **kwargs,
    )


def check_example(provider):
    # A new project resolves its own lock file, as a user of the library would.
    example = provider.parent / "example"
    (example / "src").mkdir(parents=True)
    readme = (provider / "README.md").read_text()

    def snippet(language):
        return readme.split("```" + language + "\n", 1)[1].split("```", 1)[0]

    manifest = example / "Cargo.toml"
    package = '[package]\nname = "provider-example"\nversion = "0.0.0"\nedition = "2024"\n'
    manifest.write_text(package + snippet("toml"))
    use_local_dependencies(manifest, provider)
    (example / "src/main.rs").write_text(snippet("rust"))
    table = cargo(example, "run", stdout=subprocess.PIPE, text=True).stdout
    rows = [line.strip("|").split("|") for line in table.splitlines() if line.startswith("|")]
    if [[cell.strip() for cell in row] for row in rows] != [
        ["State", "n"], ["failed", "1"], ["ok", "2"]
    ]:
        sys.exit(f"Unexpected SQL result:\n{table}")


def run(work, revision, args):
    cli = work / "protium-cli"
    provider = work / "protium-datafusion"
    checkout(cli, revision)
    benchmarks = {"--baseline": "refactor_baseline.py", "--clickbench": "clickbench.py"}
    if args and args[0] in benchmarks:
        # Use the data and the program from this checkout, even though the
        # measurement scripts belong to the CLI.
        env = os.environ.copy()
        env.setdefault("PROTIUM_BIN", str(ROOT / "target/release/protium"))
        script = cli / "scripts" / benchmarks[args[0]]
        result = subprocess.run([sys.executable, script, *args[1:]], cwd=ROOT, env=env)
        sys.exit(result.returncode)

    manifest = cli / "Cargo.toml"
    dependency = tomllib.loads(manifest.read_text())["dependencies"]["protium-datafusion"]
    checkout(provider, dependency["rev"])
    use_local_dependencies(provider / "Cargo.toml", provider)
    use_local_dependencies(manifest, provider)
    if args == ["--check-downstream"]:
        cargo(provider, "test", "--all-features")
        cargo(cli, "test", "--no-default-features")
        cargo(cli, "test", "--all-features")
        check_example(provider)
    elif args == ["--check-readme"]:
        shutil.copy(ROOT / "README.md", cli)
        cargo(cli, "test", "--test", "documents", "--",
              "the_examples_of_the_readme_print_what_it_shows", "--exact")
    else:
        cargo(cli, "build", "--release", *args)


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as work:
        run(Path(work), sys.argv[1], sys.argv[2:])

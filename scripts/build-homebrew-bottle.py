import json
import re
import shutil
import subprocess
import sys
import tomllib
from pathlib import Path


def run(*args, cwd=None):
    subprocess.run(args, cwd=cwd, check=True)


def build(tap, source_sha, output):
    if not re.fullmatch(r"[0-9a-f]{40}", source_sha):
        raise ValueError("Select the source by its full Git SHA")
    manifest = subprocess.check_output(["git", "show", f"{source_sha}:Cargo.toml"], text=True)
    version = tomllib.loads(manifest)["package"]["version"]

    formula = tap / "Formula/btpipe.rb"
    recipe = formula.read_text()
    pin = re.search(r'^      revision: "([0-9a-f]{40})"$', recipe, re.MULTILINE)
    package = re.search(r'^  version "([^"]+)"\n(?:  revision (\d+)\n)?', recipe, re.MULTILINE)
    bottle = re.search(r"^  bottle do\n(.*?)^  end\n\n", recipe, re.MULTILINE | re.DOTALL)
    if pin is None or package is None or bottle is None:
        raise ValueError("Expected a Git pin, version and bottle block in the tap's btpipe formula")
    old_sha, = pin.groups()
    if old_sha == source_sha:
        print(f"The tap already packages {source_sha}")
        return
    old_version, old_revision = package.groups()
    revision = int(old_revision or 0) + 1 if version == old_version else 0
    package_version = f"{version}_{revision}" if revision else version
    version_lines = f'  version "{version}"\n'
    if revision:
        version_lines += f"  revision {revision}\n"
    root_url, = (line for line in bottle[1].splitlines() if line.startswith("    root_url "))
    recipe = recipe.replace(pin[0], f'      revision: "{source_sha}"', 1)
    recipe = recipe.replace(package[0], version_lines, 1)
    formula.write_text(recipe.replace(bottle[0], "", 1))
    run(
        "git", "-C", tap, "-c", "user.name=github-actions[bot]", "-c",
        "user.email=41898282+github-actions[bot]@users.noreply.github.com",
        "commit", "-m", f"Stage btpipe {package_version} for bottling", "--", "Formula/btpipe.rb",
    )

    formula_name = "situ2001/tap/btpipe"
    run("brew", "tap", "situ2001/tap", tap)
    run("brew", "install", "--build-bottle", formula_name)
    output.mkdir()
    run("brew", "bottle", "--no-rebuild", "--json", formula_name, cwd=output)

    metadata_file, = output.glob("*.json")
    metadata = json.loads(metadata_file.read_text())[formula_name]
    if metadata["formula"]["pkg_version"] != package_version:
        raise ValueError("The generated bottle does not match the staged formula version")
    bottle_metadata = metadata["bottle"]
    bottle_lines = ["  bottle do", root_url]
    archives = output / "update/Bottles"
    archives.mkdir(parents=True)
    for tag, spec in bottle_metadata["tags"].items():
        cellar = spec.get("cellar") or bottle_metadata["cellar"]
        cellar = f":{cellar}" if cellar in ("any", "any_skip_relocation") else json.dumps(cellar)
        bottle_lines.append(f'    sha256 cellar: {cellar}, {tag}: "{spec["sha256"]}"')
        shutil.move(output / spec["local_filename"], archives / spec["filename"])
    bottle_lines.extend(["  end", "", ""])
    updated_formula = output / "update/Formula/btpipe.rb"
    updated_formula.parent.mkdir()
    updated_formula.write_text(recipe.replace(bottle[0], "\n".join(bottle_lines), 1))


if __name__ == "__main__":
    build(Path(sys.argv[1]).resolve(), sys.argv[2], Path(sys.argv[3]).resolve())

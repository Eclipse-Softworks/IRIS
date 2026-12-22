"""Validate the IRIS distribution matrix before creating a public release."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import tarfile
from zipfile import ZipFile

TARGETS = tuple(cpu + platform for cpu in ("x86_64", "aarch64")
                for platform in ("-unknown-linux-gnu", "-apple-darwin", "-pc-windows-msvc"))
INSTALLERS = {
    f"installer-{os_name}-{arch}-{kind}": extension
    for arch in ("x64", "arm64")
    for os_name, kind, extension in (
        ("linux", "deb", ".deb"), ("linux", "rpm", ".rpm"),
        ("macos", "pkg", ".pkg"), ("macos", "dmg", ".dmg"),
        ("windows", "portable", "-portable.zip"))
}
INSTALLERS["installer-windows-x64-installer"] = ".exe"
INSTALLERS["vsix"] = ".vsix"


def inspect_archive(path, target, light, llvm):
    suffix = ".exe" if "windows" in target else ""
    compiler = "bin/iris" + suffix
    clang = "toolchain/llvm/bin/clang" + suffix
    required = {compiler, "LICENSE", "LLVM_VERSION"}
    if not light:
        required.add(clang)
    seen = set()

    def check(name, size, read):
        name = name.removeprefix("./")
        if light and name.startswith("toolchain/"):
            raise ValueError(f"{path.name} contains a toolchain in a lightweight build")
        if name not in required:
            return
        if size <= 0 or name in seen:
            raise ValueError(f"{path.name} has an empty or duplicate {name}")
        if name == "LLVM_VERSION" and (size > 128 or read().decode().strip() != llvm):
            raise ValueError(f"{path.name} has a mismatched LLVM_VERSION")
        seen.add(name)

    if path.suffix == ".zip":
        with ZipFile(path) as z:
            for member in z.infolist():
                if not member.is_dir():
                    check(member.filename, member.file_size, lambda: z.read(member))
    else:
        with tarfile.open(path, "r|gz") as tar:
            for member in tar:
                if member.isfile():
                    check(member.name, member.size, lambda: tar.extractfile(member).read())
    if required - seen:
        raise ValueError(f"{path.name} missing {sorted(required-seen)}")


def collect(root, out, tag, llvm, revision):
    if not re.fullmatch(r"v[0-9][0-9A-Za-z.+-]*", tag):
        raise ValueError("expected a version tag")
    paths = {}
    for target in TARGETS:
        for label in ("", "-lightweight"):
            key = target + label
            ext = ".zip" if "windows" in target else ".tar.gz"
            path = root / key / ("iris-" + tag + "-" + key + ext)
            if not path.is_file() or list(path.parent.iterdir()) != [path]:
                raise ValueError(f"expected one archive at {path}")
            paths[key] = path
    for group, extension in INSTALLERS.items():
        files = list((root / group).glob("*"))
        if len(files) != 1 or not files[0].name.endswith(extension):
            raise ValueError(f"expected one {extension} in {group}")
        paths[group] = files[0]
    names = set()
    for group, path in paths.items():
        if (path.is_symlink() or not path.is_file() or path.stat().st_size == 0
                or not re.fullmatch(r"[A-Za-z0-9_+.~-]+", path.name)
                or path.name.casefold() in names):
            raise ValueError(f"empty, invalid or duplicate asset in {group}: {path.name}")
        names.add(path.name.casefold())
    for group, path in paths.items():
        if group not in INSTALLERS:
            inspect_archive(path, group.removesuffix("-lightweight"), group.endswith("-lightweight"), llvm)
    with ZipFile(paths["vsix"]) as vsix:
        package = json.loads(vsix.read("extension/package.json"))
        if package.get("name") != "iris-lang" or not package.get("version"):
            raise ValueError("unexpected VS Code extension")
    out.mkdir(exist_ok=False)
    assets = {}
    for group, path in paths.items():
        dest = out / path.name
        try:
            os.link(path, dest)
        except OSError:
            shutil.copyfile(path, dest)
        with dest.open("rb") as f:
            digest = hashlib.file_digest(f, "sha256").hexdigest()
        assets[group] = dict(name=path.name, bytes=dest.stat().st_size, sha256=digest)
    report = dict(tag=tag, commit=revision, llvm=llvm, extension_version=package["version"], assets=assets)
    manifest = out / "release-manifest.json"
    manifest.write_text(json.dumps(report, sort_keys=True, indent=2)+"\n", encoding="utf8")
    sums = {item["name"]: item["sha256"] for item in assets.values()}
    sums[manifest.name] = hashlib.sha256(manifest.read_bytes()).hexdigest()
    (out/"SHA256SUMS.txt").write_text("".join(f"{sums[name]}  {name}\n" for name in sorted(sums)),
                                    encoding="ascii", newline="\n")
    return report


def installer_table(report):
    for group in INSTALLERS:
        if group == "vsix":
            continue
        _, platform, arch, kind = group.split("-")
        name = report["assets"][group]["name"]
        label = {"linux": "Linux", "macos": "macOS", "windows": "Windows"}[platform]
        cpu = "ARM64" if arch == "arm64" else "x64"
        instructions = {
            "deb": f"`sudo dpkg -i {name}`",
            "rpm": f"`sudo rpm -i {name}`",
            "pkg": f"`sudo installer -pkg {name} -target /`",
            "dmg": "Mount and run the install script",
            "portable": "Extract and add to PATH",
            "installer": "Run the setup wizard",
        }
        yield f"| {label} {cpu} | `{name}` | {instructions[kind]} |"


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--installer-table", action="store_true", help="render a validated manifest")
    parser.add_argument("input", type=Path, help="artifacts directory or manifest")
    parser.add_argument("output", type=Path, nargs="?")
    args = parser.parse_args()
    if args.installer_table:
        for row in installer_table(json.loads(args.input.read_text(encoding="utf8"))):
            print(row)
    else:
        if args.output is None:
            parser.error("an output directory is required")
        manifest = collect(args.input, args.output, os.environ.get("IRIS_RELEASE_TAG") or os.environ["GITHUB_REF_NAME"],
                           Path("LLVM_VERSION").read_text().strip(), os.environ["GITHUB_SHA"])
        print(f"Validated {len(manifest['assets'])} distribution assets for {manifest['tag']}")

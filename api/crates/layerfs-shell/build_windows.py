"""Build an opt-in x64 Windows Shell companion in a fresh directory."""

import argparse
import json
import os
import shutil
import subprocess
from pathlib import Path

HERE = Path(__file__).resolve().parent
SOURCE = HERE / "src/native"
LIBS = [
    "ole32.lib",
    "oleaut32.lib",
    "shell32.lib",
    "shlwapi.lib",
    "uuid.lib",
    "user32.lib",
    "gdi32.lib",
    "comctl32.lib",
    "propsys.lib",
    "advapi32.lib",
]


def compile_native(compiler, work, output, inputs, manifest=None):
    dll = output.suffix == ".dll"
    flags = [
        "/nologo",
        "/EHsc",
        "/MT",
        "/W4",
        "/WX",
        "/O2",
        "/permissive-",
        "/std:c++20",
        "/utf-8",
        "/guard:cf",
        "/D_WIN32_WINNT=0x0a00",
        f"/I{SOURCE}",
        f"/Fe{output}",
    ]
    link = [
        "/link",
        "/MACHINE:X64",
        "/INCREMENTAL:NO",
        "/DYNAMICBASE",
        "/NXCOMPAT",
        "/guard:cf",
        *LIBS,
        "/MANIFEST:EMBED",
    ]
    if dll:
        flags.append("/LD")
        link.extend([f"/DEF:{SOURCE / 'exports.def'}", "/IMPLIB:LayerFSView.lib"])
    if manifest:
        link.append(f"/MANIFESTINPUT:{manifest}")
    subprocess.run([compiler, *flags, *inputs, *link], cwd=work, check=True)
    if not output.is_file():
        raise SystemExit(f"MSVC did not produce {output.name}")


def build_checks(compiler, work, output):
    compile_native(compiler, work, output / "viewcheck.exe", [HERE / "tests/viewcheck.cpp"], HERE / "component.xml")
    args = ["cargo", "build", "--locked", "--message-format=json", "-p", "layerfs-shell", "--example", "shellcheck"]
    compile_native(
        compiler, work, output / "registered-view.exe", [HERE / "tests/viewcheck.cpp"], HERE / "tests/registered.xml"
    )
    result = subprocess.run(args, cwd=HERE, check=True, stdout=subprocess.PIPE)
    messages = [json.loads(line) for line in result.stdout.splitlines()]
    executables = [
        Path(item["executable"])
        for item in messages
        if item["reason"] == "compiler-artifact" and item["target"]["name"] == "shellcheck" and item["executable"]
    ]
    if len(executables) != 1 or executables[0].name != "shellcheck.exe":
        raise SystemExit("Expected the Windows test controller from this Cargo build")
    shutil.copyfile(executables[0], output / "shellcheck.exe")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--out", required=True, type=Path, help="new directory in a trusted local parent")
    parser.add_argument("--tests", action="store_true", help="also build the noninteractive test hosts")
    options = parser.parse_args()
    compiler = shutil.which("cl.exe")
    if os.name != "nt" or not compiler or os.environ.get("VSCMD_ARG_TGT_ARCH") != "x64":
        raise SystemExit("Run from an x64 MSVC developer shell")
    folder = options.out.absolute()
    if folder.parent.resolve(strict=True) != folder.parent or folder.exists() or folder.is_symlink():
        raise SystemExit("Supply a new build path under an existing local directory")
    folder.mkdir()
    output, work = folder / "bin", folder / "obj"
    output.mkdir()
    work.mkdir()
    compile_native(compiler, work, output / "LayerFSView.dll", [SOURCE / "folder.cpp"])
    compile_native(
        compiler,
        work,
        output / "layerfs-shell.exe",
        [SOURCE / "server.cpp", SOURCE / "main.cpp"],
        HERE / "component.xml",
    )
    # The desktop opener has no private COM mapping. Shell namespace binding
    # must work with the current user's actual registered class.
    compile_native(compiler, work, output / "layerfs-explorer.exe", [SOURCE / "explorer.cpp"])
    if options.tests:
        checks = folder / "checks"
        checks.mkdir()
        for file in ("LayerFSView.dll", "layerfs-shell.exe", "layerfs-explorer.exe"):
            shutil.copyfile(output / file, checks / file)
        build_checks(compiler, work, checks)
    print(f"Built {output}")


if __name__ == "__main__":
    main()

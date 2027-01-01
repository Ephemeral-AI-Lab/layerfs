"""A tiny workspace for the tests: crates a and b, a procedural macro m, a program app, and d, a library only its documentation test
uses. Unit test, integration test, documentation test and a constant the lint evaluates all assert the values the source holds, so
output of any other source fails. The program prints the values it was built with.

They run `skills/develop-in-layerfs/examples/rust_build.py` for real, so they need Docker and two Stores, and leave their small
projects there. Environment: LAYERFS (the command), LAYERFS_CALLER, RB (the script), SOURCE_STORE, BUILD_STORE, IMAGE (with
cargo) and TOOLCHAIN. Stores of a scratch home are enough:

    layerfs store create source --machine docker; layerfs store create build --machine docker"""

import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time

L, RB = os.environ["LAYERFS"], os.environ["RB"]
SOURCE, BUILD = os.environ.get("SOURCE_STORE", "source"), os.environ.get("BUILD_STORE", "build")
IMAGE, TOOLCHAIN = os.environ.get("IMAGE", "rust:1.85.1-bookworm"), os.environ.get("TOOLCHAIN", "1.85.1")
TOML = '[workspace]\nmembers=["a","b","d","m","app"]\nresolver="2"\n'


def lfs(*a, stdin=None, ok=False):
    for wait in (1, 2, 4, 8, 0):
        p = subprocess.run([L, *a, "--json"], input=stdin, text=True, capture_output=True)
        if p.returncode == 0 or ok or "busy" not in p.stdout + p.stderr:
            break
        time.sleep(wait)
    if p.returncode and not ok:
        sys.exit("%s: %s" % (a[:5], (p.stdout + p.stderr)[-500:]))
    return p


def rb(*a):
    p = subprocess.run(["python3", RB, *a], text=True, capture_output=True)
    return p.returncode, p.stdout + p.stderr


def lib(c, v):
    if c == "d":
        return "pub fn v() -> u32 { %s }\n/// ```\n/// assert_eq!(d::v(), %s);\n/// ```\npub fn doc() {}\n" % (v, v)
    return (
        "pub fn v() -> u32 { %s }\n" % v + ('pub const N: &str = env!("N");\n' if c == "b" else "")
        if c != "m"
        else '#[proc_macro] pub fn v(_: proc_macro::TokenStream) -> proc_macro::TokenStream { "%s".parse().unwrap() }\n'
        % v
    )


COUNT = 'fn main(){ println!("cargo:rerun-if-changed=data"); println!("cargo:rustc-env=N={}", std::fs::read_dir("data").unwrap().count()); }\n'


def seal(a, b, m, n=1):
    return [
        (
            "/app/src/main.rs",
            'const _: () = assert!(m::v!() == %s);\nfn main(){ println!("vals {} {} {} {}", a::v(), b::v(), m::v!(), b::N); }\n#[test] fn holds(){ assert_eq!((a::v(), b::v(), m::v!(), b::N), (%s, %s, %s, "%s")); }\n'
            % (m, a, b, m, n),
        ),
        (
            "/app/tests/whole.rs",
            '#[test] fn whole(){ assert_eq!((a::v(), b::v(), m::v!(), b::N), (%s, %s, %s, "%s")); }\n' % (a, b, m, n),
        ),
    ]


def project(name, check="check --locked --workspace --all-targets", slow=0):
    src, bld, D = SOURCE + "/" + name, BUILD + "/" + name, tempfile.mkdtemp()
    w = lambda f, x: (os.makedirs(os.path.dirname(D + f), exist_ok=True), open(D + f, "w").write(x))
    w("/Cargo.toml", TOML)
    lock = "version = 4\n"
    for c in ("a", "app", "b", "d", "m"):
        w(
            "/%s/Cargo.toml" % c,
            '[package]\nname="%s"\nversion="0.1.0"\nedition="2021"\n' % c
            + (
                "[lib]\nproc-macro=true\n"
                if c == "m"
                else '[dependencies]\na={path="../a"}\nb={path="../b"}\nm={path="../m"}\n'
                if c == "app"
                else "[features]\nx=[]\n"
                if c == "b"
                else '[features]\ndefault=["f"]\nf=[]\n[[test]]\nname="needs"\nrequired-features=["f"]\n'
                if c == "a"
                else ""
            ),
        )
        lock += '\n[[package]]\nname = "%s"\nversion = "0.1.0"\n' % c + (
            'dependencies = [\n "a",\n "b",\n "m",\n]\n' if c == "app" else ""
        )
        if c != "app":
            w("/%s/src/lib.rs" % c, lib(c, 1))
    w("/a/tests/needs.rs", "#[test] fn needs(){}")  # with a feature that is on by default
    w("/b/build.rs", COUNT)
    w("/b/data/keep", "")
    w("/Cargo.lock", lock)
    [w(*x) for x in seal(1, 1, 1)]
    if slow:
        w("/app/build.rs", "fn main(){ std::thread::sleep(std::time::Duration::from_secs(%d)); }\n" % slow)
    lfs("project", "init", src, D)
    shutil.rmtree(D)
    e = tempfile.mkdtemp()
    lfs("project", "init", bld, e)
    os.rmdir(e)
    rc, out = rb(
        "setup",
        bld,
        "--source",
        src,
        "--image",
        IMAGE,
        "--toolchain",
        TOOLCHAIN,
        "--limit",
        "20",
        "--check",
        check,
    )
    if rc:
        sys.exit(out)
    return src, bld


def text(src, b, path):
    return json.loads(lfs("file", "read", src, b, path).stdout)["text"]


def value(src, b, c):
    return re.search(r'[{"] ?(\d+)', text(src, b, "/%s/src/lib.rs" % c))[1]


def write(src, b, path, x):
    lfs("file", "write", src, b, path, "-m", "test", stdin=x)


def feature(src, b, on):
    """Crate b with its feature or without: Cargo keeps a library of each."""
    toml = text(src, b, "/app/Cargo.toml")
    return "/app/Cargo.toml", re.sub(r"b=.*", 'b={path="../b"%s}' % (',features=["x"]' if on else ""), toml)


def files(src, b):
    return [i["path"].rsplit("/", 1)[1] for i in json.loads(lfs("file", "list", src, b, "/b/data").stdout)["items"]]


def reseal(src, b):
    [write(src, b, *x) for x in seal(*(value(src, b, c) for c in "abm"), len(files(src, b)))]

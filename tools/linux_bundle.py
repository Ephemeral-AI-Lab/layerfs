"""Build and place the sealed Linux bundle (#533 O16), one bounded step per command.

`<build>/bundle/linux-<arch>/` holds what every VM, ssh host and `docker` on macOS
runs: the guest
`layerfs` (its worker, without the host-only machine layer), `layerfs-daemon`
(with PostgreSQL), `layerfs-sandbox-helper`, `sandbox-image.tar` (the Sandbox
image) and `runtime/`, the Sandbox runtime layer (R5). `bundle.json` names each
file's sha256, the image's config digest and the bundle hash a machine compares
before copying the bundle in again.

The runtime layer is what the daemon needs inside any image's root: `runtime/lib/`
holds the dynamic loader and every library `ldd layerfs-daemon` lists, copied out of
the build image the daemon was built in, so the ABIs match; `runtime/bin/` holds
that image's glibc `getent` and Debian's static `bash` and `busybox`
(`bash-static`, `busybox-static`, from the build image's own Debian release).
`seal` refuses when `ldd` lists a library it did not copy. `bundle.json` names it
in `sandbox_runtime` (its hash, loader, glibc version and the Debian source
packages it was built from), and `licenses/` holds the Debian copyright files of
every package it came from and `SOURCES`, the written source offer: each runtime
file's package, source package, version and snapshot.debian.org page.

The namespaces backend reads a docker-archive with uncompressed layers, named by
its config digest (#527). Docker with the containerd store saves gzip layers, so
`seal` rewrites `docker save`'s output into that shape, one layer at a time.

The binaries are built in Docker, in the build image (`--build-image`, Rust 1.85.1;
`rust:1.85.1-bookworm` by default), with the clone mounted read-only, a Linux
Cargo home in `target/linux-bundle/cargo-home/` and a Linux Cargo target in the
Docker volume `layerfs-linux-bundle-<clone hash>-target`: both private to the
clone and kept warm from build to build. Docker never pulls an image here: pull
the two images first. Each step is its own command, ended at its time limit (120 s
by default, 300 s at most), so no build runs long:

    python3 tools/linux_bundle.py fetch
    python3 tools/linux_bundle.py daemon
    python3 tools/linux_bundle.py worker
    python3 tools/linux_bundle.py helper
    python3 tools/linux_bundle.py runtime
    python3 tools/linux_bundle.py seal --dest <build>
    python3 tools/linux_bundle.py sources --dest <build>

`fetch` downloads the locked dependencies into that Cargo home (network); the
three build steps then run offline. A step ended by its time limit is run again:
Cargo keeps what it finished.

`<build>` is the build folder whose CLI uses the bundle (one root, builds beside
their CLI): a `layerfs` at `<build>/<bin>/layerfs` takes `<build>/bundle/linux-<arch>/`
(links resolved). For a cargo build that is the target folder (`<target>/debug/layerfs`
finds `<target>/bundle/`); for a release folder, the one holding `bin/`. `--dest` is
required: there is no default place (no cache), and a process that is no CLI names
the same folder with `LAYERFS_BUILD`.

`runtime` is the one step with network: it downloads the two static packages with
the build image's apt (over https, signatures checked by apt) into
`target/linux-bundle/runtime/`, once; it does not depend on the source. `sources` (network
too, after `seal`) downloads the exact Debian source packages `SOURCES` names into
`<build>/bundle/sources/`, to publish beside a release; it resumes
where a time limit ended it.

Each build step records the source inputs it built. `seal` refuses unless all three
built the inputs the tree has now; it exports the binaries, saves the image, writes
bundle.json and swaps the finished folder into place. Cargo runs with `--jobs`
(6 by default). Every build sets LAYERFS_BUILD_COMMIT and LAYERFS_BUILD_DIRTY: the
daemon's and the API's build.rs record them, and bundle.json's `source` names the
same. They come from the clone's git state, or, when the caller sets both, from the
caller, and git is not asked: a tree whose git is not its source (a LayerFS export,
a `git archive`) is built that way.
"""

import argparse
import gzip
import hashlib
import io
import json
import os
import re
import shutil
import signal
import subprocess
import sys
import tarfile
import time
import tomllib
import urllib.request
import uuid
from datetime import UTC, datetime
from pathlib import Path
from urllib.parse import quote

from cleanup_state import Refused

ROOT = Path(__file__).resolve().parents[1]
TOOLCHAIN = "1.85.1"
BUILD_IMAGE = "rust:1.85.1-bookworm"
SANDBOX_IMAGE = "node:24-bookworm"
JOBS = 6
# the source a build step built: `seal` refuses unless every step built what the clone has now
INPUTS = (
    ".cargo",
    "Cargo.toml",
    "Cargo.lock",
    "core/crates",
    "engine/crates",
    "control/crates",
    "api/crates",
    "api/node",
    "api/package.json",
)
# a host build setting that would replace the repository's ARMv8 profile (.cargo/config.toml)
OVERRIDES = ("RUSTFLAGS", "CARGO_ENCODED_RUSTFLAGS", "CARGO_BUILD_TARGET", "CARGO_BUILD_RUSTFLAGS", "RUSTC")
# names the clone that owns a Linux target volume
VOLUME_LABEL = "dev.layerfs.linux-bundle.clone"
ARCHIVE = "sandbox-image.tar"
BINARIES = ("layerfs", "layerfs-daemon", "layerfs-sandbox-helper")
STEPS = {
    # the daemon serves sqlite and PostgreSQL Stores in a Sandbox
    "daemon": ["-p", "layerfs-daemon", "--bin", "layerfs-daemon"],
    # the guest's `layerfs worker`: no machine adapter runs inside a machine;
    # it reads a PostgreSQL Store's schema binding in sandbox.create (#535 G3)
    "worker": ["-p", "layerfs-cli", "--no-default-features", "--bin", "layerfs"],
    # the namespaces Sandbox backend runs it beside the daemon
    "helper": ["-p", "layerfs-sandbox", "--bin", "layerfs-sandbox-helper"],
}
ARCHES = {"arm64": "aarch64", "aarch64": "aarch64", "amd64": "x86_64", "x86_64": "x86_64"}
# the Sandbox runtime layer (R5): the loader each architecture's glibc names as its
# binaries' interpreter, and the static programs (Debian package, path in it)
RUNTIME = "runtime"
LOADERS = {"aarch64": "ld-linux-aarch64.so.1", "x86_64": "ld-linux-x86-64.so.2"}
STATIC = {"bash": ("bash-static", "bin/bash-static"), "busybox": ("busybox-static", "bin/busybox")}
# a package the three binaries link into themselves, named in `licenses/SOURCES`
# instead of a runtime/ file
LINKED = "binaries/linked-into"
LICENSES = "licenses"
# the runtime layer's written source offer (GPL-2.0 §3(b), GPL-3.0 §6(b), LGPL-2.1 §6(c)):
# `licenses/SOURCES` names every Debian source package and version it was built from,
# and `sources` downloads exactly those, to publish beside the bundle
SOURCES = "SOURCES"
SNAPSHOT = "https://snapshot.debian.org"
OFFER = """The Sandbox runtime layer (runtime/) of this LayerFS bundle holds unmodified
binaries from Debian packages, and the bundle's layerfs, layerfs-daemon and
layerfs-sandbox-helper link OpenSSL into themselves from the build image's Debian
libssl-dev. Each entry below names its Debian package and the Debian source
package and version it was built from. Their licences are in this folder
(<package>.copyright); several are GPL or LGPL.

Written offer. For at least three years after this bundle was published, the LayerFS
maintainers will give anyone who asks a complete machine-readable copy of the
corresponding source of these binaries, the exact Debian source packages listed below,
for no more than the cost of physically performing the distribution. Ask through
https://github.com/Ephemeral-AI-Lab/layerfs/issues. The same sources are published
beside LayerFS releases, and Debian keeps every version at {snapshot}.
"""
LIMIT = 300


def setup(repo, build_image=BUILD_IMAGE, sandbox_image=SANDBOX_IMAGE, jobs=JOBS):
    """What a step works with: the clone, its private Linux state in
    `target/linux-bundle/` (Cargo home, step records, the fetched runtime
    programs, logs), the Docker volume of its Linux Cargo target, the two images
    and Cargo's job count."""
    repo = Path(repo).resolve()
    state = repo / "target" / "linux-bundle"
    clone = hashlib.sha256(os.fsencode(repo)).hexdigest()[:12]
    return {
        "repo": str(repo),
        "state": str(state),
        "target_volume": f"layerfs-linux-bundle-{clone}-target",
        "cargo_home": str(state / "cargo-home"),
        "images": {"build": build_image, "sandbox": sandbox_image},
        "jobs": jobs,
    }


def timestamp():
    return datetime.now(UTC).isoformat()


def write(path, value):
    path = Path(path)
    temp = path.with_name(path.name + ".new-" + uuid.uuid4().hex)
    temp.write_text(json.dumps(value, indent=2) + "\n")
    temp.replace(path)


def digest(path):
    h = hashlib.sha256()
    with Path(path).open("rb") as stream:
        for data in iter(lambda: stream.read(1024 * 1024), b""):
            h.update(data)
    return h.hexdigest()


def git(repo, *args):
    done = subprocess.run(["git", "-C", str(repo), *args], check=False, capture_output=True, text=True)
    if done.returncode:
        raise Refused(f"git {args[0]} in {repo}: {done.stderr.strip()}")
    return done.stdout.strip()


def operation(record, name):
    """A new folder for one step's log and receipt."""
    path = Path(record["state"]) / "logs" / (name + "-" + uuid.uuid4().hex)
    path.mkdir(mode=0o700, parents=True)
    return path


def given_identity():
    """The caller's build identity, `(commit, dirty)`, when it sets LAYERFS_BUILD_COMMIT;
    else None. Checked as the daemon's and the API's build.rs check it: a full 40-hex
    commit, and LAYERFS_BUILD_DIRTY `true` or `false` beside it."""
    if "LAYERFS_BUILD_COMMIT" not in os.environ:
        return None
    commit, dirty = os.environ["LAYERFS_BUILD_COMMIT"], os.environ.get("LAYERFS_BUILD_DIRTY")
    if not re.fullmatch(r"[0-9a-fA-F]{40}", commit):
        raise Refused(f"LAYERFS_BUILD_COMMIT must be a full 40-hex commit, not {commit!r}")
    if dirty not in ("true", "false"):
        raise Refused("LAYERFS_BUILD_DIRTY must be true or false beside LAYERFS_BUILD_COMMIT")
    return commit, dirty == "true"


def identity(record):
    """The build identity the daemon's and the API's build.rs record: the caller's,
    else the clone's git HEAD and whether anything in the clone differs from it."""
    for name in OVERRIDES:
        if os.environ.get(name):
            raise Refused(f"unset {name}: the build uses the repository's ARMv8 profile (.cargo/config.toml)")
    commit, dirty = given_identity() or (
        git(record["repo"], "rev-parse", "HEAD"),
        bool(git(record["repo"], "status", "--porcelain")),
    )
    return {"LAYERFS_BUILD_COMMIT": commit, "LAYERFS_BUILD_DIRTY": str(dirty).lower()}


def target_volume(record):
    """The clone's Linux Cargo target, made on first use and owned by this user.
    A Docker volume, not a folder in the clone: a Docker Desktop bind mount keeps
    only whole seconds of a file time a program sets, so Cargo's dep-info files
    look older than the build-script outputs beside them and every run rebuilds
    those crates and all that depend on them (measured 2026-12-20, #1344)."""
    name = record["target_volume"]
    found = subprocess.run(
        ["docker", "volume", "inspect", name], check=False, capture_output=True, text=True, timeout=30
    )
    if found.returncode == 0:
        owner = (json.loads(found.stdout)[0].get("Labels") or {}).get(VOLUME_LABEL)
        if owner != record["repo"]:
            raise Refused(f"the Docker volume {name} belongs to {owner!r}, not to this clone")
        return name
    create = ["docker", "volume", "create", "--label", f"{VOLUME_LABEL}={record['repo']}", name]
    subprocess.run(create, check=True, capture_output=True, timeout=30)
    own = ["docker", "run", "--rm", "--pull", "never", "--network", "none", "--mount", f"type=volume,src={name},dst=/t"]
    own += ["--entrypoint", "chown", record["images"]["build"], f"{os.getuid()}:{os.getgid()}", "/t"]
    subprocess.run(own, check=True, capture_output=True, timeout=60)
    return name


def docker_build(record, command, extra=(), network="none", root=False, env=None):
    """`command` in the build image: the clone read-only at /work, its Linux target
    at /work/target and its Cargo home at /cargo-home. Cargo runs as this user, so
    what it writes in the clone is the user's; `root` is for apt and dpkg."""
    Path(record["cargo_home"]).mkdir(parents=True, exist_ok=True)
    volume = target_volume(record)
    env = {
        **identity(record),
        "CARGO_HOME": "/cargo-home",
        "CARGO_TARGET_DIR": "/work/target",
        **(env or {}),
    }
    user = [] if root else ["--user", f"{os.getuid()}:{os.getgid()}", "-e", "HOME=/tmp"]
    return [
        "docker",
        "run",
        "--rm",
        "--pull",
        "never",
        "--network",
        network,
        "--mount",
        f"type=bind,src={record['repo']},dst=/work,readonly",
        "--mount",
        f"type=volume,src={volume},dst=/work/target",
        "--mount",
        f"type=bind,src={record['cargo_home']},dst=/cargo-home",
        # an anonymous volume (ext4 in the Docker VM, removed with the container):
        # a Store opened under the temp folder needs a filesystem LayerFS
        # supports, and the image's own /tmp is overlayfs
        "--mount",
        "type=volume,dst=/tmp",
        *[v for k, value in env.items() for v in ("-e", k + "=" + value)],
        *user,
        *extra,
        "-w",
        "/work",
        "--entrypoint",
        command[0],
        record["images"]["build"],
        *command[1:],
    ]


def execute(command, cwd, timeout=None, log=None):
    """Runs one command into its log (never buffered in memory), ended at its time
    limit. A `docker run` gets a name, so the limit stops the container and not
    only its client; it is removed either way, and its log stays."""
    name = None
    if command[:2] == ["docker", "run"]:
        name = "layerfs-linux-bundle-" + uuid.uuid4().hex[:12]
        command = [*command[:2], "--name", name, *command[2:]]
    try:
        with Path(log).open("wb") if log else open(os.devnull, "wb") as stream:
            process = subprocess.Popen(
                command, cwd=cwd, stdout=stream, stderr=subprocess.STDOUT, start_new_session=True
            )
            try:
                status = process.wait(timeout=timeout)
            except BaseException as error:
                os.killpg(process.pid, signal.SIGKILL)
                process.wait()
                if isinstance(error, subprocess.TimeoutExpired):
                    raise Refused(f"the step's time limit ({timeout} s) ended it; run it again to go on ({log})")
                raise
    finally:
        if name:
            subprocess.run(["docker", "rm", "--force", "--volumes", name], check=False, capture_output=True, timeout=30)
    if status:
        raise Refused(f"the command exited {status}; read {log}")


def inputs(record):
    """The build's source: every input file's sha256, their hash, and the commit
    and whether the inputs differ from it: the caller's identity, else git's."""
    root = Path(record["repo"])
    result = {}
    for relative in INPUTS:
        source = root / relative
        paths = []
        if source.is_file():
            paths.append(source)
        else:
            for base, dirs, files in os.walk(source):
                if any((Path(base) / d).is_symlink() for d in dirs):
                    raise Refused("source folder links need explicit handling: " + base)
                dirs[:] = [
                    d for d in dirs if not d.startswith("target") and d not in {"node_modules", ".git", "__pycache__"}
                ]
                paths.extend(Path(base) / name for name in sorted(files))
        for path in paths:
            if path.is_symlink():
                raise Refused("build inputs need explicit handling of source links: " + str(path))
            result[str(path.relative_to(root))] = digest(path)
    encoded = json.dumps(result, sort_keys=True).encode()
    head, dirty = given_identity() or (
        git(root, "rev-parse", "HEAD"),
        bool(git(root, "status", "--porcelain", "--", *INPUTS)),
    )
    return {
        "head": head,
        "dirty": dirty,
        "files": result,
        "sha256": hashlib.sha256(encoded).hexdigest(),
    }


def bundle_root(dest):
    """`<dest>/bundle/`, where a CLI of the build folder `dest` finds its bundle."""
    return Path(dest) / "bundle"


def version(repo):
    manifest = tomllib.loads((Path(repo) / "Cargo.toml").read_text())
    return manifest["workspace"]["package"]["version"]


def protocol(repo):
    source = Path(repo) / "control/crates/layerfs-machine/src/route/guest/hello.rs"
    match = re.search(r"pub const PROTOCOL: i64 = (\d+);", source.read_text())
    if not match:
        raise Refused("the worker protocol constant could not be read")
    return int(match[1])


def arch(image):
    out = subprocess.run(
        ["docker", "image", "inspect", image, "--format", "{{.Architecture}}"],
        check=True,
        capture_output=True,
        text=True,
        timeout=30,
    ).stdout.strip()
    if out not in ARCHES:
        raise Refused(f"the build image's architecture {out!r} has no bundle name")
    return ARCHES[out]


def cargo_command(step, profile, job_count):
    command = ["cargo", "+" + TOOLCHAIN, "build", "--manifest-path", "Cargo.toml", "--locked", "--offline"]
    command += STEPS[step] + ["-j", str(job_count)]
    if profile == "release":
        command.append("--release")
    return command


def steps_file(record, profile):
    return Path(record["state"]) / "steps" / (profile + ".json")


def read_steps(record, profile):
    path = steps_file(record, profile)
    return json.loads(path.read_text()) if path.exists() else {}


def fetch(record, timeout):
    """Downloads the locked dependencies into the clone's Linux Cargo home, so the
    build steps run offline; run again, it fetches only what is missing."""
    command = ["cargo", "+" + TOOLCHAIN, "fetch", "--manifest-path", "Cargo.toml", "--locked"]
    receipt = operation(record, "fetch")
    started = time.monotonic()
    fetch = docker_build(record, command, network="bridge")
    execute(fetch, record["repo"], timeout=timeout, log=receipt / "output.log")
    seconds = round(time.monotonic() - started, 1)
    write(receipt / "receipt.json", {"status": "fetched", "command": command, "seconds": seconds, "at": timestamp()})
    print(f"fetch: dependencies in {record['cargo_home']} in {seconds} s ({receipt})")


def build(record, step, profile, timeout):
    """One package, in the clone's Linux target; records the inputs it built."""
    if not (Path(record["cargo_home"]) / "registry").is_dir():
        raise Refused("fetch the dependencies first: python3 tools/linux_bundle.py fetch")
    # OpenSSL (`native-tls` on Linux) is linked into the three binaries only in
    # this build, whose image's Debian `libssl-dev` archives stand alone: a
    # process start then loads none of it. A build on a host links the system
    # OpenSSL as before (Debian 13's archives need zlib; Fedora's live elsewhere).
    static_openssl = {
        "OPENSSL_STATIC": "1",
        "X86_64_UNKNOWN_LINUX_GNU_OPENSSL_LIB_DIR": "/usr/lib/x86_64-linux-gnu",
        "X86_64_UNKNOWN_LINUX_GNU_OPENSSL_INCLUDE_DIR": "/usr/include",
        "AARCH64_UNKNOWN_LINUX_GNU_OPENSSL_LIB_DIR": "/usr/lib/aarch64-linux-gnu",
        "AARCH64_UNKNOWN_LINUX_GNU_OPENSSL_INCLUDE_DIR": "/usr/include",
    }
    before = inputs(record)
    command = cargo_command(step, profile, record["jobs"])
    receipt = operation(record, "bundle-" + step)
    started = time.monotonic()
    execute(
        docker_build(record, command, env=static_openssl),
        record["repo"],
        timeout=timeout,
        log=receipt / "output.log",
    )
    seconds = round(time.monotonic() - started, 1)
    if inputs(record) != before:
        raise Refused(f"the source changed while {step} built; build it again")
    path = steps_file(record, profile)
    path.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
    steps = read_steps(record, profile)
    source = {"head": before["head"], "dirty": before["dirty"], "sha256": before["sha256"]}
    steps[step] = {"source": source, "command": command, "seconds": seconds, "at": timestamp()}
    write(path, steps)
    write(receipt / "receipt.json", {"status": "built", "step": step, **steps[step]})
    print(f"{step}: built in {seconds} s ({receipt})")


def runtime_dir(record):
    return Path(record["state"]) / RUNTIME


FETCH = r"""set -eu
uid=$1; gid=$2; shift 2
# apt over https: the signatures are checked either way, and https passes proxies
for f in /etc/apt/sources.list.d/*.sources /etc/apt/sources.list; do
  if [ -f "$f" ]; then sed -i 's,http://deb.debian.org,https://deb.debian.org,g' "$f"; fi
done
apt-get -o Acquire::Retries=3 -qq update
mkdir -p /out/debs /out/x
cd /out/debs
apt-get -o Acquire::Retries=3 -qq download "$@"
for deb in *.deb; do
  printf '%s\t%s\t%s\t%s\n' "$(dpkg-deb -f "$deb" Package)" "$(dpkg-deb -f "$deb" Version)" \
    "$(sha256sum "$deb" | cut -d' ' -f1)" "$(dpkg-deb -f "$deb" Source)"
  dpkg-deb -x "$deb" /out/x
done > /out/packages
chown -R "$uid:$gid" /out
"""


def fetch_runtime(record, timeout):
    """Downloads the runtime layer's static programs with the build image's apt
    into the clone's state: `target/linux-bundle/runtime/{bash,busybox}`
    and `runtime.json` naming each package's version and .deb sha256."""
    out = runtime_dir(record)
    stage = out.with_name("." + RUNTIME + ".partial-" + uuid.uuid4().hex)
    stage.mkdir(mode=0o700, parents=True)
    try:
        receipt = operation(record, "bundle-runtime")
        packages = [package for package, _ in STATIC.values()]
        command = ["sh", "-c", FETCH, "sh", str(os.getuid()), str(os.getgid()), *packages]
        fetch = docker_build(
            record, command, ["--mount", f"type=bind,src={stage},dst=/out"], network="bridge", root=True
        )
        execute(fetch, record["repo"], timeout=timeout, log=receipt / "output.log")
        versions = {}
        for line in (stage / "packages").read_text().splitlines():
            package, version, sha, field = (line.split("\t") + [""])[:4]
            source, source_version = source_of(field, package, version)
            versions[package] = {"version": version, "deb": sha, "source": source, "source_version": source_version}
        meta = {"image": record["images"]["build"], "packages": versions, "files": {}, "at": timestamp()}
        for name, (package, path) in STATIC.items():
            if package not in versions:
                raise Refused(f"apt did not download {package}")
            source = stage / "x" / path
            if interpreter(source) is not False:
                raise Refused(f"{package}'s {path} is not a static executable")
            shutil.copyfile(source, stage / name)
            (stage / name).chmod(0o755)
            meta["files"][name] = digest(stage / name)
        for package, _ in STATIC.values():
            notice = stage / "x/usr/share/doc" / package / "copyright"
            if notice.is_file():
                shutil.copyfile(notice, stage / (package + ".copyright"))
        shutil.rmtree(stage / "x")
        shutil.rmtree(stage / "debs")
        (stage / "packages").unlink()
        write(stage / "runtime.json", meta)
        place(stage, out)
    except BaseException:
        shutil.rmtree(stage, ignore_errors=True)
        raise
    write(receipt / "receipt.json", {"status": "fetched", **meta})
    named = ", ".join(package + " " + value["version"] for package, value in versions.items())
    print(f"runtime: {named} ({out})")


def source_of(field, package, version):
    """A binary package's Debian source package and version from its `Source`
    field: empty means the package's own name and version, `name (version)` names
    the source version (a binNMU's binary version has a `+bN` the source lacks)."""
    field = field.strip()
    if not field:
        return package, version
    match = re.fullmatch(r"(\S+)(?:\s+\((\S+)\))?", field)
    if not match:
        raise Refused(f"{package}'s Source field {field!r} is not `name` or `name (version)`")
    return match.group(1), match.group(2) or version


def snapshot_url(source, version):
    """The snapshot.debian.org page of one source package version."""
    return f"{SNAPSHOT}/package/{quote(source, safe='')}/{quote(version, safe='')}/"


def sources_text(by_source):
    """`licenses/SOURCES`: the offer, then each source package, its version, the
    binary packages and runtime files built from it, and its snapshot page."""
    lines = [OFFER.format(snapshot=SNAPSHOT)]
    for (source, version), binaries in sorted(by_source.items()):
        lines.append(f"{source} {version}")
        lines.append(f"  {snapshot_url(source, version)}")
        for package, files in sorted(binaries.items()):
            if files == [LINKED]:
                lines.append(f"  {package}: linked into " + ", ".join(BINARIES))
            else:
                lines.append(f"  {package}: " + ", ".join(sorted(files)))
        lines.append("")
    return "\n".join(lines)


def upstream_version(version):
    """A Debian version's upstream part: the epoch and the Debian revision out."""
    version = version.split(":", 1)[-1]
    return version.rsplit("-", 1)[0]


def interpreter(path):
    """An ELF executable's `PT_INTERP` (its loader) as text, `False` for a static
    one; refuses a file that is not a 64-bit little-endian ELF."""
    with Path(path).open("rb") as elf:
        head = elf.read(64)
        if head[:4] != b"\x7fELF" or head[4] != 2 or head[5] != 1:
            raise Refused(f"{path} is not a 64-bit little-endian ELF file")
        phoff = int.from_bytes(head[32:40], "little")
        size, count = int.from_bytes(head[54:56], "little"), int.from_bytes(head[56:58], "little")
        for index in range(count):
            elf.seek(phoff + index * size)
            entry = elf.read(size)
            if int.from_bytes(entry[0:4], "little") == 3:  # PT_INTERP
                offset, length = int.from_bytes(entry[8:16], "little"), int.from_bytes(entry[32:40], "little")
                elf.seek(offset)
                return elf.read(length).rstrip(b"\0").decode()
    return False


# Runs in the build image, offline, beside the binaries' export: copies the loader and
# every library `ldd` lists for the daemon and `getent` (by the name `ldd` gives, the
# file it resolves to), `getent` itself and the copyright files of the packages that
# own them, and leaves `ldd`'s own output, each file's package (`.files`) and each
# package's source package and version (`.sources`) for `runtime_layer`.
COLLECT = r"""set -eu
p=$1; u=$2; g=$3
lib=/export/runtime/lib; bin=/export/runtime/bin
mkdir -p "$lib" "$bin" /export/licenses
{ ldd "/work/target/$p/layerfs-daemon"; ldd /usr/bin/getent; } > /export/.ldd
awk '$2 == "=>" && $3 ~ /^\// { print $1, $3 } $1 ~ /^\// { n = split($1, a, "/"); print a[n], $1 }' /export/.ldd |
  sort -u | while read -r name path; do
    real=$(readlink -f "$path"); cp "$real" "$lib/$name"
    owner=$({ dpkg -S "$path" 2>/dev/null || dpkg -S "$real" 2>/dev/null || true; } | head -n 1 | cut -d: -f1)
    echo "$owner" >> /export/.owners; printf 'lib/%s\t%s\n' "$name" "$owner" >> /export/.files
  done
cp /usr/bin/getent "$bin/getent"
owner=$(dpkg -S "$(readlink -f /usr/bin/getent)" | head -n 1 | cut -d: -f1)
echo "$owner" >> /export/.owners; printf 'bin/getent\t%s\n' "$owner" >> /export/.files
# OpenSSL is linked into the three binaries (the build sets OPENSSL_STATIC):
# the package that owns the archives is part of the bundle, its licence and
# version with it. A build without a static archive records none.
for archive in /usr/lib/*-linux-gnu/libssl.a; do
  [ -f "$archive" ] || continue
  owner=$(dpkg -S "$archive" 2>/dev/null | head -n 1 | cut -d: -f1)
  [ -n "$owner" ] || continue
  echo "$owner" >> /export/.owners; printf 'binaries/linked-into\t%s\n' "$owner" >> /export/.files
done
for pkg in $(sort -u /export/.owners); do
  cp "/usr/share/doc/$pkg/copyright" "/export/licenses/$pkg.copyright"
  dpkg-query -W -f='${Package}\t${Version}\t${source:Package}\t${source:Version}\n' "$pkg" >> /export/.sources
done
getconf GNU_LIBC_VERSION | cut -d' ' -f2 > /export/.glibc
chown -R "$u:$g" /export/runtime /export/licenses /export/.ldd /export/.glibc /export/.owners /export/.files /export/.sources
"""


def runtime_layer(stage, arch_name, fetched):
    """Completes and checks the runtime layer `COLLECT` started in `stage`: adds the
    static programs from `fetched` (the `runtime` step's folder) and their copyright
    files, refuses a library `ldd` listed that was not copied (or one it did not
    find), and answers bundle.json's `sandbox_runtime` and the files to list."""
    meta = fetched / "runtime.json"
    if not meta.is_file():
        raise Refused("fetch the runtime layer's static programs first: python3 tools/linux_bundle.py runtime")
    fetched_record = json.loads(meta.read_text())
    lib, bin_ = stage / RUNTIME / "lib", stage / RUNTIME / "bin"
    loader = LOADERS.get(arch_name)
    if loader is None:
        raise Refused(f"no Sandbox runtime layer for {arch_name}")
    listed = (stage / ".ldd").read_text()
    for line in listed.splitlines():
        words = line.split()
        if not words or words[0].startswith("linux-vdso") or words[0].startswith("linux-gate"):
            continue
        if "not found" in line:
            raise Refused(f"ldd found no library for {words[0]}")
        name = Path(words[0]).name if words[0].startswith("/") else words[0]
        if not (lib / name).is_file():
            raise Refused(f"ldd lists {name}, which the runtime layer did not copy")
    if not (lib / loader).is_file():
        raise Refused(f"the runtime layer has no loader {loader}")
    for name in STATIC:
        source = fetched / name
        if digest(source) != fetched_record["files"][name]:
            raise Refused(f"the fetched {name} does not match its record; fetch it again")
        shutil.copyfile(source, bin_ / name)
    for package, _ in STATIC.values():
        notice = fetched / (package + ".copyright")
        if notice.is_file():
            shutil.copyfile(notice, stage / LICENSES / (package + ".copyright"))
    for path in lib.iterdir():
        # the loader runs as a program: it starts the daemon and `getent`
        path.chmod(0o755 if path.name == loader else 0o644)
    for path in bin_.iterdir():
        path.chmod(0o755)
    for path in (stage / LICENSES).iterdir():
        path.chmod(0o644)
    glibc = (stage / ".glibc").read_text().strip()
    # every runtime file's binary package, and every package's source and version
    owners = {}
    for line in (stage / ".files").read_text().splitlines():
        path, package = line.split("\t")
        owners[path] = package
    built = {}
    for line in (stage / ".sources").read_text().splitlines():
        package, version, source, source_version = line.split("\t")
        built[package] = (source or package, source_version or version)
    for name, (package, _) in STATIC.items():
        value = fetched_record["packages"].get(package, {})
        if "source" not in value:
            raise Refused(
                "the fetched runtime layer predates source records; fetch it again: python3 tools/linux_bundle.py runtime"
            )
        owners[f"bin/{name}"] = package
        built[package] = (value["source"], value["source_version"])
    by_source = {}
    for path in sorted(p.relative_to(stage / RUNTIME).as_posix() for p in (stage / RUNTIME).rglob("*") if p.is_file()):
        package = owners.get(path)
        if not package or package not in built:
            raise Refused(f"runtime/{path} has no Debian package and source on record")
        by_source.setdefault(built[package], {}).setdefault(package, []).append(path)
    # packages linked into the binaries themselves (static OpenSSL from the
    # build image): their licences and sources travel with the bundle though
    # no runtime/ file belongs to them
    linked = {}
    for path, package in sorted(owners.items()):
        if path.startswith(RUNTIME + "/") or path.startswith("bin/") or not path.startswith("binaries/"):
            continue
        if package not in built:
            raise Refused(f"{path} has no Debian package and source on record")
        source, version = built[package]
        linked[package] = {
            "source": source,
            "source_version": version,
            "upstream": upstream_version(version),
            "linked_into": list(BINARIES),
        }
        by_source.setdefault((source, version), {}).setdefault(package, []).append(path)
    versions = {}
    for source, version in by_source:
        if versions.setdefault(source, version) != version:
            raise Refused(f"the runtime layer holds two versions of the source package {source}")
    (stage / LICENSES / SOURCES).write_text(sources_text(by_source))
    for scratch in (".ldd", ".glibc", ".owners", ".files", ".sources"):
        (stage / scratch).unlink(missing_ok=True)
    files = {
        p.relative_to(stage).as_posix(): digest(p)
        for top in (RUNTIME, LICENSES)
        for p in sorted((stage / top).rglob("*"))
        if p.is_file()
    }
    layer = {f: h for f, h in files.items() if f.startswith(RUNTIME + "/")}
    sandbox_runtime = {
        "hash": bundle_hash(layer),
        "loader": f"lib/{loader}",
        "glibc": glibc,
        "packages": {p: v["version"] for p, v in fetched_record["packages"].items()},
        "sources": dict(sorted(versions.items())),
    }
    return sandbox_runtime, files, linked


def bundle_hash(files):
    return hashlib.sha256(json.dumps(files, sort_keys=True).encode()).hexdigest()


def place(stage, final):
    """Swaps the finished folder in; the bundle it replaces is removed after."""
    old = None
    if final.exists():
        old = final.with_name("." + final.name + ".old-" + uuid.uuid4().hex)
        final.rename(old)
    stage.rename(final)
    if old:
        shutil.rmtree(old)


def seal(record, profile, image, dest, timeout):
    steps = read_steps(record, profile)
    missing = [s for s in STEPS if s not in steps]
    if missing:
        raise Refused("build these steps first: " + ", ".join(missing))
    now = inputs(record)
    stale = [s for s in STEPS if steps[s]["source"]["sha256"] != now["sha256"]]
    if stale:
        raise Refused("the source changed since these steps built; build them again: " + ", ".join(stale))
    # the binaries carry the identity they were built with: bundle.json must name that one
    built_as = {s: (steps[s]["source"].get("head"), steps[s]["source"].get("dirty")) for s in STEPS}
    other = [s for s in STEPS if built_as[s] != (now["head"], now["dirty"])]
    if other:
        raise Refused(
            "these steps were built as another commit or dirty state than the source's now"
            " (LAYERFS_BUILD_COMMIT, LAYERFS_BUILD_DIRTY or git); build them again: " + ", ".join(other)
        )
    image = image or record["images"]["sandbox"]
    name = "linux-" + arch(record["images"]["build"])
    parent = bundle_root(dest)
    parent.mkdir(parents=True, exist_ok=True)
    stage = parent / ("." + name + ".partial-" + uuid.uuid4().hex)
    stage.mkdir(mode=0o755)
    try:
        receipt = operation(record, "bundle-seal")
        script = 'set -eu; p=$1; u=$2; g=$3; shift 3; for f in "$@"; do cp "/work/target/$p/$f" "/export/$f"; '
        script += 'chown "$u:$g" "/export/$f"; done'
        export = docker_build(
            record,
            ["sh", "-c", script, "sh", profile, str(os.getuid()), str(os.getgid()), *BINARIES],
            ["--mount", f"type=bind,src={stage},dst=/export"],
            root=True,
        )
        execute(export, record["repo"], timeout=timeout, log=receipt / "export.log")
        collect = docker_build(
            record,
            ["sh", "-c", COLLECT, "sh", profile, str(os.getuid()), str(os.getgid())],
            ["--mount", f"type=bind,src={stage},dst=/export"],
            root=True,
        )
        execute(collect, record["repo"], timeout=timeout, log=receipt / "runtime.log")
        saved = stage / ".saved.tar"
        save = ["docker", "save", "-o", str(saved), image]
        execute(save, record["repo"], timeout=timeout, log=receipt / "save.log")
        config = docker_archive(saved, stage / ARCHIVE, stage)
        saved.unlink()
        # a guest and the docker worker read it as root through a mount
        (stage / ARCHIVE).chmod(0o644)
        sandbox_runtime, layer, linked = runtime_layer(
            stage, name.removeprefix("linux-"), runtime_dir(record)
        )
        files = {f: digest(stage / f) for f in (*BINARIES, ARCHIVE)}
        files.update(layer)
        manifest = {
            "hash": bundle_hash(files),
            "version": version(record["repo"]),
            "platform": name,
            "profile": profile,
            "image": config,
            "protocol": protocol(record["repo"]),
            "runtime": bundle_hash({f: files[f] for f in BINARIES}),
            "sandbox_runtime": sandbox_runtime,
            "linked": linked,
            "saved_from": image,
            "source": {"head": now["head"], "dirty": now["dirty"], "sha256": now["sha256"]},
            "toolchain": TOOLCHAIN,
            "files": files,
            "at": timestamp(),
        }
        write(stage / "bundle.json", manifest)
        final = parent / name
        place(stage, final)
    except BaseException:
        shutil.rmtree(stage, ignore_errors=True)
        raise
    write(receipt / "receipt.json", {"status": "sealed", "bundle": str(final), **manifest})
    print(f"sealed {final} (hash {manifest['hash']})")
    return final


def fetch_sources(record, dest, timeout):
    """Downloads the exact Debian source packages a sealed bundle's runtime layer
    names (`sandbox_runtime.sources`) from snapshot.debian.org into
    `<dest>/bundle/sources/<source>_<version>/`, each file checked against the
    sha1 snapshot names it by, and lists them in `sources/sources.json`. A file
    already there and intact is kept, so a step ended by its time limit resumes."""
    parent = bundle_root(dest)
    sealed = parent / ("linux-" + arch(record["images"]["build"])) / "bundle.json"
    if not sealed.is_file():
        raise Refused(f"seal the bundle first: no {sealed}")
    wanted = json.loads(sealed.read_text()).get("sandbox_runtime", {}).get("sources")
    if not wanted:
        raise Refused("the sealed bundle names no runtime sources; seal it again with this tool")
    out = parent / "sources"
    out.mkdir(parents=True, exist_ok=True)
    listing = out / "sources.json"
    known = json.loads(listing.read_text()) if listing.is_file() else {}
    deadline = time.monotonic() + timeout
    for source, source_version in sorted(wanted.items()):
        if known.get(source, {}).get("version") == source_version:
            continue
        answer = snapshot_json(
            f"{SNAPSHOT}/mr/package/{quote(source, safe='')}/{quote(source_version, safe='')}/srcfiles?fileinfo=1"
        )
        # Debian's own file names leave the epoch out
        folder = out / f"{source}_{source_version.split(':', 1)[-1]}"
        folder.mkdir(exist_ok=True)
        files = {}
        for item in answer["result"]:
            sha1 = item["hash"]
            name = answer["fileinfo"][sha1][0]["name"]
            if "/" in name or name.startswith("."):
                raise Refused(f"snapshot.debian.org names a file {name!r}")
            target = folder / name
            if not (target.is_file() and file_sha1(target) == sha1):
                snapshot_file(f"{SNAPSHOT}/file/{sha1}", target, sha1, deadline)
            files[name] = digest(target)
        known[source] = {"version": source_version, "page": snapshot_url(source, source_version), "files": files}
        write(listing, known)
        print(f"sources: {source} {source_version} ({len(files)} files)")
    print(f"sources: {len(wanted)} source packages in {out}")
    return out


def snapshot_json(url):
    request = urllib.request.Request(url, headers={"User-Agent": "layerfs-bundle"})
    with urllib.request.urlopen(request, timeout=60) as answer:
        return json.load(answer)


def snapshot_file(url, target, sha1, deadline):
    """Downloads one file to `target` through a partial file, refusing at the
    step's deadline (the next run resumes with the files already kept) or when
    its sha1 is not the one snapshot names it by."""
    partial = target.with_name("." + target.name + ".partial")
    check = hashlib.sha1()
    request = urllib.request.Request(url, headers={"User-Agent": "layerfs-bundle"})
    try:
        with urllib.request.urlopen(request, timeout=60) as answer, partial.open("wb") as sink:
            while block := answer.read(1 << 20):
                if time.monotonic() > deadline:
                    raise Refused("the step's time limit ended a download; run sources again to continue")
                check.update(block)
                sink.write(block)
        if check.hexdigest() != sha1:
            raise Refused(f"{target.name} from snapshot.debian.org does not hash to {sha1}")
        partial.rename(target)
    finally:
        partial.unlink(missing_ok=True)


def file_sha1(path):
    check = hashlib.sha1()
    with Path(path).open("rb") as source:
        while block := source.read(1 << 20):
            check.update(block)
    return check.hexdigest()


def docker_archive(saved, out, scratch):
    """Rewrites a `docker save` archive holding one image as a docker-archive
    whose layers are uncompressed (`<n>/layer.tar`) and whose config is
    `<config hex>.json`: the shape the namespaces backend reads. Answers the
    config digest. Each layer is decompressed to a scratch file, added, removed."""
    with tarfile.open(saved) as source:
        entries = json.load(source.extractfile("manifest.json"))
        if len(entries) != 1:
            raise Refused(f"the saved image archive holds {len(entries)} images, not one")
        entry = entries[0]
        config_name = entry["Config"]
        hexes = Path(config_name).name.removesuffix(".json")
        if len(hexes) != 64 or any(c not in "0123456789abcdef" for c in hexes):
            raise Refused(f"the saved archive names its config {config_name!r}, not by its digest")
        with tarfile.open(out, "w", format=tarfile.PAX_FORMAT) as archive:
            data = source.extractfile(config_name).read()
            if hashlib.sha256(data).hexdigest() != hexes:
                raise Refused("the saved archive's config does not hash to its name")
            info = tarfile.TarInfo(hexes + ".json")
            info.size, info.mode = len(data), 0o644
            archive.addfile(info, io.BytesIO(data))
            layers = []
            for n, name in enumerate(entry["Layers"]):
                plain = scratch / f".layer-{n}.tar"
                with source.extractfile(name) as blob, plain.open("wb") as sink:
                    head = blob.read(2)
                    blob.seek(0)
                    stream = gzip.GzipFile(fileobj=blob) if head == b"\x1f\x8b" else blob
                    shutil.copyfileobj(stream, sink, 1 << 20)
                with plain.open("rb") as check:
                    block = check.read(512)
                    # an empty layer is a tar of zero blocks
                    if block[257:262] != b"ustar" and block.strip(b"\0"):
                        raise Refused(f"the saved layer {name} is not a tar once decompressed")
                info = tarfile.TarInfo(f"{n}/layer.tar")
                info.size, info.mode = plain.stat().st_size, 0o644
                with plain.open("rb") as layer:
                    archive.addfile(info, layer)
                plain.unlink()
                layers.append(f"{n}/layer.tar")
            listing = json.dumps([{"Config": hexes + ".json", "RepoTags": None, "Layers": layers}]).encode()
            info = tarfile.TarInfo("manifest.json")
            info.size, info.mode = len(listing), 0o644
            archive.addfile(info, io.BytesIO(listing))
    return "sha256:" + hexes


def main(argv=None):
    cli = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    cli.add_argument("step", choices=["fetch", *STEPS, RUNTIME, "seal", "sources"])
    cli.add_argument(
        "--build-image",
        default=BUILD_IMAGE,
        help=f"the local Debian image with Rust {TOOLCHAIN} the binaries are built in; its architecture "
        "names the bundle (default: %(default)s)",
    )
    cli.add_argument(
        "--sandbox-image",
        default=SANDBOX_IMAGE,
        help="the local image saved into the bundle as the root Sandbox commands see (seal; default: %(default)s)",
    )
    cli.add_argument("--jobs", type=int, default=JOBS, help="Cargo's job count (default: %(default)s)")
    cli.add_argument("--profile", choices=["debug", "release"], default="debug")
    cli.add_argument(
        "--dest",
        default=None,
        help="the build folder (seal, sources): the bundle goes to <dest>/bundle/linux-<arch>/, beside "
        "<dest>/<bin>/layerfs as its lookup finds it (a cargo target folder, or a release folder)",
    )
    cli.add_argument("--timeout", type=int, default=120, help=f"this step's time limit in seconds (at most {LIMIT})")
    args = cli.parse_args(argv)
    try:
        if not 0 < args.timeout <= LIMIT:
            raise Refused(f"a step's time limit is in (0, {LIMIT}] seconds")
        if args.step in ("seal", "sources") and not args.dest:
            raise Refused(
                f"{args.step} needs --dest <build folder>: the bundle goes to <dest>/bundle/, beside the build's CLI"
            )
        if args.jobs < 1:
            raise Refused("--jobs is 1 or more")
        record = setup(ROOT, args.build_image, args.sandbox_image, args.jobs)
        if args.step == "fetch":
            fetch(record, args.timeout)
        elif args.step == "seal":
            seal(record, args.profile, None, args.dest, args.timeout)
        elif args.step == RUNTIME:
            fetch_runtime(record, args.timeout)
        elif args.step == "sources":
            fetch_sources(record, args.dest, args.timeout)
        else:
            build(record, args.step, args.profile, args.timeout)
    except Refused as error:
        print(f"refused: {error}", file=sys.stderr)
        return 2
    except (OSError, subprocess.CalledProcessError) as error:
        # A missing docker, or a docker command that failed outside a build step.
        print(f"refused: {error}", file=sys.stderr)
        return 2
    return 0


if __name__ == "__main__":
    sys.exit(main())

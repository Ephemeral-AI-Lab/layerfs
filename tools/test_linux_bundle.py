"""The sealed Linux bundle builder (#533 O16): per-package steps, the source check
before sealing, bundle.json and placement. Docker and Cargo are stubbed."""

import gzip
import hashlib
import io
import json
import shutil
import subprocess
import tarfile
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

import linux_bundle as bundle
from cleanup_state import Refused

# the real ones, before setUp stubs them
DOCKER_BUILD, EXECUTE, SOURCE = bundle.docker_build, bundle.execute, bundle.inputs
IDENTITY = ("LAYERFS_BUILD_COMMIT", "LAYERFS_BUILD_DIRTY")
CONFIG = b'{"architecture":"arm64","os":"linux"}'
LDD = """\tlinux-vdso.so.1 (0x0000ffff925ed000)
\tlibssl.so.3 => /lib/aarch64-linux-gnu/libssl.so.3 (0x0000ffff91a00000)
\tlibc.so.6 => /lib/aarch64-linux-gnu/libc.so.6 (0x0000ffff91310000)
\t/lib/ld-linux-aarch64.so.1 (0x0000ffff925a0000)
"""
LIBRARIES = ("libssl.so.3", "libc.so.6", "ld-linux-aarch64.so.1")


def elf(interpreter=None):
    """A minimal 64-bit little-endian ELF header with one program header: a
    `PT_INTERP` naming `interpreter`, else a `PT_LOAD` (a static executable)."""
    head = bytearray(64)
    head[:6] = b"\x7fELF\x02\x01"
    head[32:40] = (64).to_bytes(8, "little")
    head[54:56] = (56).to_bytes(2, "little")
    head[56:58] = (1).to_bytes(2, "little")
    entry = bytearray(56)
    path = (interpreter or "").encode() + b"\0"
    entry[0:4] = (3 if interpreter else 1).to_bytes(4, "little")
    entry[8:16] = (120).to_bytes(8, "little")
    entry[32:40] = len(path).to_bytes(8, "little")
    return bytes(head + entry + path)


CONFIG_HEX = hashlib.sha256(CONFIG).hexdigest()


def layer_tar():
    """One small layer: a tar holding /hello."""
    data = io.BytesIO()
    with tarfile.open(fileobj=data, mode="w", format=tarfile.USTAR_FORMAT) as tar:
        info = tarfile.TarInfo("hello")
        info.size = 5
        tar.addfile(info, io.BytesIO(b"hello"))
    return data.getvalue()


def saved_archive(path):
    """What `docker save` writes with the containerd store: OCI blobs, one
    gzip layer and one empty layer (1024 zero bytes, gzipped)."""
    blobs = {
        CONFIG_HEX: CONFIG,
        "aa" * 32: gzip.compress(layer_tar()),
        "bb" * 32: gzip.compress(b"\0" * 1024),
    }
    listing = [
        {
            "Config": f"blobs/sha256/{CONFIG_HEX}",
            "RepoTags": [],
            "Layers": [f"blobs/sha256/{h}" for h in ("aa" * 32, "bb" * 32)],
        }
    ]
    with tarfile.open(path, "w") as tar:
        for name, data in [
            *((f"blobs/sha256/{h}", b) for h, b in blobs.items()),
            ("manifest.json", json.dumps(listing).encode()),
        ]:
            info = tarfile.TarInfo(name)
            info.size = len(data)
            tar.addfile(info, io.BytesIO(data))
    path.chmod(0o600)


class LinuxBundleTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name).resolve()
        self.repo = self.root / "checkout"
        self.repo.mkdir()
        subprocess.run(["git", "init", "-q", str(self.repo)], check=True)
        (self.repo / "Cargo.toml").write_text('[workspace.package]\nversion = "9.8.7"\n')
        self.record = bundle.setup(self.repo, "sha256:b", "sha256:s")
        self.state = Path(self.record["state"])
        # what `fetch` leaves: the build steps run offline on it
        (Path(self.record["cargo_home"]) / "registry").mkdir(parents=True)
        self.source = {"head": "abc", "dirty": False, "sha256": "src1", "files": {}}
        self.commands = []
        # a package linked into the binaries (static OpenSSL), which the fake
        # COLLECT records only when a test asks for it
        self.linked_package = None
        protocol = self.repo / "control/crates/layerfs-machine/src/route/guest/hello.rs"
        protocol.parent.mkdir(parents=True)
        protocol.write_text("pub const PROTOCOL: i64 = 3;\n")
        patches = [
            patch.object(bundle, "inputs", lambda record: dict(self.source)),
            patch.object(
                bundle,
                "docker_build",
                lambda record, command, extra=(), network="none", root=False, env=None: [
                    "docker-run",
                    *extra,
                    *command,
                ],
            ),
            patch.object(bundle, "execute", self.execute),
            patch.object(bundle, "arch", lambda image: "aarch64"),
        ]
        for p in patches:
            p.start()
            self.addCleanup(p.stop)

        self.ldd = LDD
        self.copied = LIBRARIES

    def fetched(self):
        """What the `runtime` step leaves in the clone's state."""
        out = bundle.runtime_dir(self.record)
        out.mkdir(parents=True)
        files = {}
        for name in bundle.STATIC:
            (out / name).write_bytes(elf())
            files[name] = hashlib.sha256(elf()).hexdigest()
        (out / "bash-static.copyright").write_text("GPL-3+")
        packages = {
            "bash-static": {"version": "5.2-2+b1", "deb": "d1", "source": "bash", "source_version": "5.2-2"},
            "busybox-static": {"version": "1:1.35-4", "deb": "d2", "source": "busybox", "source_version": "1:1.35-4"},
        }
        (out / "runtime.json").write_text(json.dumps({"packages": packages, "files": files}))

    def execute(self, command, cwd, timeout=None, log=None):
        self.commands.append((command, timeout))
        if command[:1] == ["docker-run"] and "sh" in command:
            export = Path(command[command.index("--mount") + 1].split("src=")[1].split(",")[0])
            if bundle.COLLECT in command:
                for directory in ("runtime/lib", "runtime/bin", "licenses"):
                    (export / directory).mkdir(parents=True, exist_ok=True)
                # static OpenSSL (linked into the binaries) is no ldd library
                copied = [
                    n
                    for n in self.copied
                    if not (self.linked_package and n.startswith("libssl"))
                ]
                for name in copied:
                    (export / "runtime/lib" / name).write_bytes(name.encode())
                (export / "runtime/bin/getent").write_bytes(b"getent")
                (export / "licenses/libc6.copyright").write_text("LGPL-2.1+")
                ldd = "\n".join(
                    line
                    for line in self.ldd.splitlines()
                    if not (self.linked_package and "libssl" in line)
                )
                (export / ".ldd").write_text(ldd + "\n")
                (export / ".glibc").write_text("2.36\n")
                (export / ".owners").write_text("libssl3\nlibc6\nlibc6\nlibc-bin\n")
                owners = {"libssl.so.3": "libssl3", "libc.so.6": "libc6", "ld-linux-aarch64.so.1": "libc6"}
                files = "".join(f"lib/{n}\t{owners.get(n, 'libc6')}\n" for n in copied) + "bin/getent\tlibc-bin\n"
                (export / ".files").write_text(files)
                (export / ".sources").write_text(
                    "libssl3\t3.0.15-1\topenssl\t3.0.15-1\nlibc6\t2.36-9\tglibc\t2.36-9\nlibc-bin\t2.36-9\tglibc\t2.36-9\n"
                )
                if self.linked_package:
                    with (export / ".files").open("a") as sink:
                        sink.write(f"{bundle.LINKED}\t{self.linked_package}\n")
                    with (export / ".owners").open("a") as sink:
                        sink.write(f"{self.linked_package}\n")
                    with (export / ".sources").open("a") as sink:
                        sink.write(f"{self.linked_package}\t1:3.0.22-1~deb12u1\topenssl\t1:3.0.22-1~deb12u1\n")
                return
            for name in bundle.BINARIES:
                (export / name).write_bytes(name.encode())
        if command[:2] == ["docker", "save"]:
            saved_archive(Path(command[3]))

    def test_each_package_is_its_own_bounded_step(self):
        for step in ("daemon", "worker", "helper"):
            bundle.build(self.record, step, "debug", 120)
        cargo = [c for c, _ in self.commands]
        self.assertEqual([c[c.index("-p") + 1] for c in cargo], ["layerfs-daemon", "layerfs-cli", "layerfs-sandbox"])
        self.assertNotIn("--features", cargo[0])
        self.assertIn("--no-default-features", cargo[1])
        self.assertTrue(all(t == 120 for _, t in self.commands))
        self.assertTrue(all(c[c.index("-j") + 1] == "6" for c in cargo))
        steps = json.loads((self.state / "steps/debug.json").read_text())
        self.assertEqual(steps["worker"]["source"], {"head": "abc", "dirty": False, "sha256": "src1"})

    def test_the_bundle_build_links_openssl_statically(self):
        # the static link is the bundle build's alone: a host build stays dynamic
        seen = {}

        def capture(record, command, extra=(), network="none", root=False, env=None):
            seen["env"] = dict(env or {})
            return ["docker-run", *extra, *command]

        with patch.object(bundle, "docker_build", capture):
            bundle.build(self.record, "daemon", "debug", 120)
        self.assertEqual(seen["env"]["OPENSSL_STATIC"], "1")
        self.assertEqual(
            seen["env"]["X86_64_UNKNOWN_LINUX_GNU_OPENSSL_LIB_DIR"],
            "/usr/lib/x86_64-linux-gnu",
        )
        self.assertEqual(
            seen["env"]["AARCH64_UNKNOWN_LINUX_GNU_OPENSSL_INCLUDE_DIR"],
            "/usr/include",
        )

    def test_the_job_count_is_an_option(self):
        record = bundle.setup(self.repo, "sha256:b", "sha256:s", jobs=2)
        bundle.build(record, "daemon", "debug", 120)
        command = self.commands[-1][0]
        self.assertEqual(command[command.index("-j") + 1], "2")
        self.assertEqual(bundle.main(["daemon", "--jobs", "0"]), 2)

    def test_the_state_is_private_to_the_clone(self):
        record = bundle.setup(self.repo)
        self.assertEqual(Path(record["state"]), self.repo / "target/linux-bundle")
        self.assertRegex(record["target_volume"], r"^layerfs-linux-bundle-[0-9a-f]{12}-target$")
        self.assertNotEqual(record["target_volume"], bundle.setup(self.root / "other")["target_volume"])
        self.assertEqual(Path(record["cargo_home"]), self.repo / "target/linux-bundle/cargo-home")
        self.assertEqual(record["images"], {"build": "rust:1.95.0-bookworm", "sandbox": "node:24-bookworm"})

    def test_fetch_comes_first_and_has_the_network(self):
        shutil.rmtree(Path(self.record["cargo_home"]) / "registry")
        with self.assertRaisesRegex(Refused, "linux_bundle.py fetch"):
            bundle.build(self.record, "daemon", "debug", 120)
        self.assertEqual(self.commands, [])
        networks = []
        with patch.object(
            bundle,
            "docker_build",
            lambda record, command, extra=(), network="none", root=False, env=None: (
                networks.append(network) or ["docker-run", *command]
            ),
        ):
            bundle.fetch(self.record, 120)
        command = self.commands[0][0]
        self.assertEqual(command[1:5], ["cargo", "+" + bundle.TOOLCHAIN, "fetch", "--manifest-path"])
        self.assertIn("--locked", command)
        self.assertEqual(networks, ["bridge"])

    def test_a_build_runs_offline_with_the_clone_s_identity_and_private_folders(self):
        subprocess.run(["git", "-C", str(self.repo), "add", "Cargo.toml"], check=True)
        subprocess.run(
            ["git", "-C", str(self.repo), "-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "c"],
            check=True,
        )
        head = subprocess.run(
            ["git", "-C", str(self.repo), "rev-parse", "HEAD"], check=True, capture_output=True, text=True
        ).stdout.strip()
        with (
            patch.dict(bundle.os.environ, {}, clear=False),
            patch.object(bundle, "target_volume", lambda record: "vol"),
        ):
            for name in (*bundle.OVERRIDES, *IDENTITY):
                bundle.os.environ.pop(name, None)
            command = DOCKER_BUILD(self.record, ["cargo", "build"])
            env = dict(command[i + 1].split("=", 1) for i, word in enumerate(command) if word == "-e")
            self.assertEqual(env["LAYERFS_BUILD_COMMIT"], head)
            # the protocol file is untracked: the clone differs from HEAD
            self.assertEqual(env["LAYERFS_BUILD_DIRTY"], "true")
            self.assertEqual((env["CARGO_HOME"], env["CARGO_TARGET_DIR"]), ("/cargo-home", "/work/target"))
            self.assertEqual(command[command.index("--network") + 1], "none")
            self.assertEqual(command[command.index("--user") + 1], f"{bundle.os.getuid()}:{bundle.os.getgid()}")
            mounts = [command[i + 1] for i, word in enumerate(command) if word == "--mount"]
            self.assertIn(f"type=bind,src={self.repo},dst=/work,readonly", mounts)
            self.assertIn("type=volume,src=vol,dst=/work/target", mounts)
            self.assertIn(f"type=bind,src={self.record['cargo_home']},dst=/cargo-home", mounts)
            self.assertEqual(command[-2:], ["sha256:b", "build"])
            self.assertNotIn("--user", DOCKER_BUILD(self.record, ["sh"], root=True))
            # a host RUSTFLAGS would replace the repository's ARMv8 profile
            bundle.os.environ["RUSTFLAGS"] = "-C opt-level=0"
            with self.assertRaisesRegex(Refused, "RUSTFLAGS"):
                DOCKER_BUILD(self.record, ["cargo", "build"])

    def test_the_caller_s_identity_replaces_git_s(self):
        # a tree whose git is not its source: git would answer another commit, or none
        commit = "8840f7eb4a89e6e1f1748b024a239e5cd4c8f44e"

        def no_git(repo, *args):
            raise AssertionError("git asked: " + " ".join(args))

        with (
            patch.dict(bundle.os.environ, {"LAYERFS_BUILD_COMMIT": commit, "LAYERFS_BUILD_DIRTY": "false"}),
            patch.object(bundle, "git", no_git),
            patch.object(bundle, "target_volume", lambda record: "vol"),
        ):
            for name in bundle.OVERRIDES:
                bundle.os.environ.pop(name, None)
            command = DOCKER_BUILD(self.record, ["cargo", "build"])
            env = dict(command[i + 1].split("=", 1) for i, word in enumerate(command) if word == "-e")
            self.assertEqual((env["LAYERFS_BUILD_COMMIT"], env["LAYERFS_BUILD_DIRTY"]), (commit, "false"))
            source = SOURCE(self.record)
            self.assertEqual((source["head"], source["dirty"]), (commit, False))
            bundle.os.environ["LAYERFS_BUILD_DIRTY"] = "true"
            self.assertIs(SOURCE(self.record)["dirty"], True)

    def test_a_caller_s_identity_is_checked_as_build_rs_checks_it(self):
        commit = "8840f7eb4a89e6e1f1748b024a239e5cd4c8f44e"
        for given, refusal in (
            ({"LAYERFS_BUILD_COMMIT": commit[:12], "LAYERFS_BUILD_DIRTY": "false"}, "full 40-hex"),
            ({"LAYERFS_BUILD_COMMIT": "", "LAYERFS_BUILD_DIRTY": "false"}, "full 40-hex"),
            ({"LAYERFS_BUILD_COMMIT": commit}, "true or false"),
            ({"LAYERFS_BUILD_COMMIT": commit, "LAYERFS_BUILD_DIRTY": "no"}, "true or false"),
        ):
            with self.subTest(given=given), patch.dict(bundle.os.environ, given):
                if "LAYERFS_BUILD_DIRTY" not in given:
                    bundle.os.environ.pop("LAYERFS_BUILD_DIRTY", None)
                with self.assertRaisesRegex(Refused, refusal):
                    bundle.identity(self.record)
                with self.assertRaisesRegex(Refused, refusal):
                    SOURCE(self.record)

    def test_a_time_limit_stops_the_command_and_says_so(self):
        log = self.root / "out.log"
        with self.assertRaisesRegex(Refused, "time limit"):
            EXECUTE(["sleep", "5"], self.root, timeout=0.2, log=log)
        with self.assertRaisesRegex(Refused, "exited 3"):
            EXECUTE(["sh", "-c", "echo said; exit 3"], self.root, timeout=5, log=log)
        self.assertEqual(log.read_text(), "said\n")

    def test_a_target_volume_of_another_clone_is_refused(self):
        owner = {"name": str(self.repo)}

        def run(command, **kwargs):
            labels = {bundle.VOLUME_LABEL: owner["name"]}
            return subprocess.CompletedProcess(command, 0, json.dumps([{"Labels": labels}]), "")

        with patch.object(bundle.subprocess, "run", run):
            self.assertEqual(bundle.target_volume(self.record), self.record["target_volume"])
            owner["name"] = "/elsewhere"
            with self.assertRaisesRegex(Refused, "belongs to '/elsewhere'"):
                bundle.target_volume(self.record)

    def test_seal_refuses_missing_or_stale_steps(self):
        dest = self.root / "build"
        bundle.build(self.record, "daemon", "debug", 120)
        with self.assertRaisesRegex(Refused, "worker, helper"):
            bundle.seal(self.record, "debug", None, dest, 120)
        bundle.build(self.record, "worker", "debug", 120)
        bundle.build(self.record, "helper", "debug", 120)
        self.source = {"head": "abc", "dirty": False, "sha256": "src2", "files": {}}
        with self.assertRaisesRegex(Refused, "daemon, worker, helper"):
            bundle.seal(self.record, "debug", None, dest, 120)
        self.assertFalse(dest.exists() and any(dest.rglob("*")), "nothing placed")

    def test_seal_refuses_steps_built_as_another_identity(self):
        # the same files, sealed as another commit or dirty state than the binaries carry
        dest = self.root / "build"
        for step in ("daemon", "worker", "helper"):
            bundle.build(self.record, step, "debug", 120)
        self.fetched()
        for head, dirty in (("def", False), ("abc", True)):
            self.source = {"head": head, "dirty": dirty, "sha256": "src1", "files": {}}
            with self.subTest(head=head, dirty=dirty), self.assertRaisesRegex(Refused, "daemon, worker, helper"):
                bundle.seal(self.record, "debug", None, dest, 120)
        self.assertFalse(dest.exists() and any(dest.rglob("*")), "nothing placed")
        self.source = {"head": "abc", "dirty": False, "sha256": "src1", "files": {}}
        self.assertTrue((bundle.seal(self.record, "debug", None, dest, 120) / "bundle.json").is_file())

    def test_seal_places_the_bundle_and_replaces_an_old_one(self):
        dest = self.root / "build"
        for step in ("daemon", "worker", "helper"):
            bundle.build(self.record, step, "debug", 120)
        self.fetched()
        old = dest / "bundle/linux-aarch64"
        old.mkdir(parents=True)
        (old / "stale").write_text("x")
        final = bundle.seal(self.record, "debug", None, dest, 120)
        self.assertEqual(final, old)
        names = sorted(p.name for p in final.iterdir())
        self.assertEqual(names, sorted([*bundle.BINARIES, bundle.ARCHIVE, "bundle.json", "licenses", "runtime"]))
        manifest = json.loads((final / "bundle.json").read_text())
        files = {n: hashlib.sha256(n.encode()).hexdigest() for n in bundle.BINARIES}
        files[bundle.ARCHIVE] = hashlib.sha256((final / bundle.ARCHIVE).read_bytes()).hexdigest()
        layer = {f"runtime/lib/{n}": hashlib.sha256(n.encode()).hexdigest() for n in LIBRARIES}
        layer["runtime/bin/getent"] = hashlib.sha256(b"getent").hexdigest()
        for name in bundle.STATIC:
            layer[f"runtime/bin/{name}"] = hashlib.sha256(elf()).hexdigest()
        files.update(layer)
        files["licenses/libc6.copyright"] = hashlib.sha256(b"LGPL-2.1+").hexdigest()
        files["licenses/bash-static.copyright"] = hashlib.sha256(b"GPL-3+").hexdigest()
        offer = (final / "licenses/SOURCES").read_text()
        files["licenses/SOURCES"] = hashlib.sha256(offer.encode()).hexdigest()
        self.assertEqual(manifest["files"], files)
        # the written source offer: every runtime file under its source package and version
        self.assertIn("Written offer.", offer)
        self.assertIn("glibc 2.36-9\n  https://snapshot.debian.org/package/glibc/2.36-9/\n", offer)
        self.assertIn("  libc-bin: bin/getent\n  libc6: lib/ld-linux-aarch64.so.1, lib/libc.so.6\n", offer)
        self.assertIn("busybox 1:1.35-4\n  https://snapshot.debian.org/package/busybox/1%3A1.35-4/\n", offer)
        self.assertIn("bash 5.2-2\n", offer)
        self.assertIn(
            "openssl 3.0.15-1\n  https://snapshot.debian.org/package/openssl/3.0.15-1/\n  libssl3: lib/libssl.so.3\n",
            offer,
        )
        # R5: the runtime layer, its own hash, loader and glibc
        self.assertEqual(
            manifest["sandbox_runtime"],
            {
                "hash": bundle.bundle_hash(layer),
                "loader": "lib/ld-linux-aarch64.so.1",
                "glibc": "2.36",
                "packages": {"bash-static": "5.2-2+b1", "busybox-static": "1:1.35-4"},
                "sources": {"bash": "5.2-2", "busybox": "1:1.35-4", "glibc": "2.36-9", "openssl": "3.0.15-1"},
            },
        )
        self.assertEqual((final / "runtime/bin/bash").stat().st_mode & 0o777, 0o755)
        self.assertEqual((final / "runtime/lib/libc.so.6").stat().st_mode & 0o777, 0o644)
        self.assertEqual((final / "runtime/lib/ld-linux-aarch64.so.1").stat().st_mode & 0o777, 0o755)
        self.assertEqual(sorted(p.name for p in final.iterdir() if p.name.startswith(".")), [])
        self.assertEqual(manifest["protocol"], 3)
        self.assertEqual(manifest["source"], {"head": "abc", "dirty": False, "sha256": "src1"})
        self.assertEqual(manifest["runtime"], bundle.bundle_hash({n: files[n] for n in bundle.BINARIES}))
        # the namespaces backend's shape: uncompressed layers, config named by its digest
        with tarfile.open(final / bundle.ARCHIVE) as tar:
            listing = json.load(tar.extractfile("manifest.json"))
            self.assertEqual(
                listing, [{"Config": CONFIG_HEX + ".json", "RepoTags": None, "Layers": ["0/layer.tar", "1/layer.tar"]}]
            )
            self.assertEqual(tar.extractfile(CONFIG_HEX + ".json").read(), CONFIG)
            self.assertEqual(tar.extractfile("0/layer.tar").read(), layer_tar())
            self.assertEqual(tar.extractfile("1/layer.tar").read(), b"\0" * 1024)
        self.assertEqual(manifest["image"], "sha256:" + CONFIG_HEX)
        self.assertEqual(manifest["hash"], hashlib.sha256(json.dumps(files, sort_keys=True).encode()).hexdigest())
        self.assertEqual((manifest["saved_from"], manifest["platform"]), ("sha256:s", "linux-aarch64"))
        self.assertEqual(sorted(p.name for p in final.parent.iterdir()), ["linux-aarch64"], "no partial or old left")
        self.assertEqual((final / bundle.ARCHIVE).stat().st_mode & 0o777, 0o644)
        save = [c for c, _ in self.commands if c[:2] == ["docker", "save"]]
        self.assertEqual(save[0][-1], "sha256:s")

    def test_seal_refuses_a_runtime_layer_missing_a_library(self):
        dest = self.root / "build"
        for step in ("daemon", "worker", "helper"):
            bundle.build(self.record, step, "debug", 120)
        with self.assertRaisesRegex(Refused, "linux_bundle.py runtime"):
            bundle.seal(self.record, "debug", None, dest, 120)
        self.fetched()
        self.copied = ("libc.so.6", "ld-linux-aarch64.so.1")
        with self.assertRaisesRegex(Refused, "libssl.so.3"):
            bundle.seal(self.record, "debug", None, dest, 120)
        self.copied = LIBRARIES
        self.ldd = LDD + "\tlibmissing.so.1 => not found\n"
        with self.assertRaisesRegex(Refused, "libmissing"):
            bundle.seal(self.record, "debug", None, dest, 120)
        self.assertEqual(list((dest / "bundle").iterdir()), [], "nothing placed")

    def test_a_runtime_file_without_a_package_or_an_old_fetch_is_refused(self):
        dest = self.root / "build"
        for step in ("daemon", "worker", "helper"):
            bundle.build(self.record, step, "debug", 120)
        self.fetched()
        meta = bundle.runtime_dir(self.record) / "runtime.json"
        record = json.loads(meta.read_text())
        for value in record["packages"].values():
            del value["source"], value["source_version"]
        meta.write_text(json.dumps(record))
        with self.assertRaisesRegex(Refused, "predates source records"):
            bundle.seal(self.record, "debug", None, dest, 120)
        for value in record["packages"].values():
            value.update(source="x", source_version="1")
        meta.write_text(json.dumps(record))
        self.copied = (*LIBRARIES, "libextra.so.1")
        real = self.execute

        def unowned(command, cwd, timeout=None, log=None):
            real(command, cwd, timeout, log)
            if command[:1] == ["docker-run"] and bundle.COLLECT in command:
                export = Path(command[command.index("--mount") + 1].split("src=")[1].split(",")[0])
                lines = (export / ".files").read_text().replace("lib/libextra.so.1\tlibc6\n", "")
                (export / ".files").write_text(lines)

        with (
            patch.object(bundle, "execute", unowned),
            self.assertRaisesRegex(Refused, "libextra.so.1 has no Debian package"),
        ):
            bundle.seal(self.record, "debug", None, dest, 120)
        self.assertEqual(list((dest / "bundle").iterdir()), [], "nothing placed")

    def test_the_source_field_names_the_source_package_and_version(self):
        self.assertEqual(bundle.source_of("", "busybox-static", "1:1.35-4"), ("busybox-static", "1:1.35-4"))
        self.assertEqual(bundle.source_of("busybox", "busybox-static", "1:1.35-4"), ("busybox", "1:1.35-4"))
        self.assertEqual(bundle.source_of("bash (5.2.15-2)", "bash-static", "5.2.15-2+b13"), ("bash", "5.2.15-2"))
        with self.assertRaises(Refused):
            bundle.source_of("a b c", "p", "1")

    def test_sources_downloads_each_named_source_once_and_checks_it(self):
        dest = self.root / "build"
        sealed = dest / "bundle/linux-aarch64"
        sealed.mkdir(parents=True)
        (sealed / "bundle.json").write_text(json.dumps({"sandbox_runtime": {"sources": {"busybox": "1:1.35-4"}}}))
        blobs = {"busybox_1.35-4.dsc": b"dsc", "busybox_1.35.orig.tar.bz2": b"orig"}
        by_sha1 = {hashlib.sha1(b).hexdigest(): (n, b) for n, b in blobs.items()}
        asked = []

        class Answer(io.BytesIO):
            def __enter__(self):
                return self

            def __exit__(self, *exc):
                return False

        def urlopen(request, timeout=None):
            url = request.full_url
            asked.append(url)
            if "/mr/package/" in url:
                self.assertIn("/mr/package/busybox/1%3A1.35-4/srcfiles?fileinfo=1", url)
                body = {
                    "result": [{"hash": h} for h in by_sha1],
                    "fileinfo": {h: [{"name": n}] for h, (n, _) in by_sha1.items()},
                }
                return Answer(json.dumps(body).encode())
            sha1 = url.rsplit("/", 1)[1]
            return Answer(self.served(by_sha1[sha1][1]))

        self.served = lambda data: data
        with patch.object(bundle.urllib.request, "urlopen", urlopen):
            out = bundle.fetch_sources(self.record, dest, 120)
            self.assertEqual(out, dest / "bundle/sources")
            for name, data in blobs.items():
                self.assertEqual((out / "busybox_1.35-4" / name).read_bytes(), data)
            listing = json.loads((out / "sources.json").read_text())
            self.assertEqual(listing["busybox"]["version"], "1:1.35-4")
            self.assertEqual(sorted(listing["busybox"]["files"]), sorted(blobs))
            # a second run asks for nothing it already has
            count = len(asked)
            bundle.fetch_sources(self.record, dest, 120)
            self.assertEqual(len(asked), count)
            # a file that does not hash to its name is refused and not kept
            del listing["busybox"]
            (out / "sources.json").write_text(json.dumps(listing))
            (out / "busybox_1.35-4/busybox_1.35-4.dsc").unlink()
            self.served = lambda data: b"tampered"
            with self.assertRaisesRegex(Refused, "does not hash"):
                bundle.fetch_sources(self.record, dest, 120)
            self.assertFalse((out / "busybox_1.35-4/busybox_1.35-4.dsc").exists())
            self.assertEqual([p.name for p in (out / "busybox_1.35-4").iterdir() if p.name.startswith(".")], [])

    def test_sources_needs_a_sealed_bundle(self):
        with self.assertRaisesRegex(Refused, "seal the bundle first"):
            bundle.fetch_sources(self.record, self.root / "build", 120)

    def test_the_interpreter_tells_a_static_executable(self):
        static, dynamic, text = self.root / "static", self.root / "dynamic", self.root / "text"
        static.write_bytes(elf())
        dynamic.write_bytes(elf("/lib/ld-linux-aarch64.so.1"))
        text.write_text("#!/bin/sh\n")
        self.assertIs(bundle.interpreter(static), False)
        self.assertEqual(bundle.interpreter(dynamic), "/lib/ld-linux-aarch64.so.1")
        with self.assertRaises(Refused):
            bundle.interpreter(text)

    def test_a_failed_seal_leaves_no_partial_folder(self):
        dest = self.root / "build"
        for step in ("daemon", "worker", "helper"):
            bundle.build(self.record, step, "debug", 120)

        def failing(command, cwd, timeout=None, log=None):
            if command[:2] == ["docker", "save"]:
                raise Refused("Command exited 1")
            self.execute(command, cwd, timeout, log)

        with patch.object(bundle, "execute", failing), self.assertRaises(Refused):
            bundle.seal(self.record, "debug", None, dest, 120)
        self.assertEqual(list((dest / "bundle").iterdir()), [])

    def test_image_archive_is_identical_across_seals(self):
        saved = self.root / "saved.tar"
        saved_archive(saved)
        first, second = self.root / "first.tar", self.root / "second.tar"
        bundle.docker_archive(saved, first, self.root)
        # Temporary layer timestamps must not leak into the archive identity.
        import os

        real_open = Path.open

        def opened(path, *args, **kwargs):
            stream = real_open(path, *args, **kwargs)
            if path.name.startswith(".layer-") and args and args[0] == "rb":
                os.utime(path, (2000000000, 2000000000))
            return stream

        with patch.object(Path, "open", opened):
            bundle.docker_archive(saved, second, self.root)
        self.assertEqual(first.read_bytes(), second.read_bytes())

    def test_a_step_s_time_limit_is_bounded(self):
        self.assertEqual(bundle.main(["daemon", "--timeout", "301"]), 2)
        self.assertEqual(bundle.main(["daemon", "--timeout", "0"]), 2)
        self.assertEqual(self.commands, [])

    def test_a_linked_package_is_in_the_source_offer_and_the_manifest(self):
        # OpenSSL is linked into the binaries: no runtime/ file is its own, yet
        # its licence, source package and version travel with the bundle (F7)
        dest = self.root / "build"
        for step in ("daemon", "worker", "helper"):
            bundle.build(self.record, step, "debug", 120)
        self.fetched()
        self.linked_package = "libssl-dev"
        final = bundle.seal(self.record, "debug", None, dest, 120)
        offer = (final / "licenses/SOURCES").read_text()
        self.assertIn("openssl 1:3.0.22-1~deb12u1\n", offer)
        self.assertIn(
            "  libssl-dev: linked into layerfs, layerfs-daemon, layerfs-sandbox-helper\n",
            offer,
        )
        manifest = json.loads((final / "bundle.json").read_text())
        self.assertEqual(
            manifest["linked"],
            {
                "libssl-dev": {
                    "source": "openssl",
                    "source_version": "1:3.0.22-1~deb12u1",
                    "upstream": "3.0.22",
                    "linked_into": list(bundle.BINARIES),
                }
            },
        )

    def test_seal_and_sources_need_the_build_folder(self):
        # no default place (no cache): the bundle goes beside the build's CLI
        for step in ("seal", "sources"):
            self.assertEqual(bundle.main([step]), 2)
        self.assertEqual(self.commands, [])
        self.assertEqual(bundle.bundle_root(self.root / "target"), self.root / "target/bundle")


if __name__ == "__main__":
    unittest.main()
